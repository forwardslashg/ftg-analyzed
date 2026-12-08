//! Streaming, idempotent, resumable importer.
//!
//! * JSON is parsed with a serde visitor that hands each element of
//!   `messages[]` to a sink as soon as it is decoded, so memory stays flat no
//!   matter how big the file is.
//! * Rows are upserted by Discord message id, so re-importing is idempotent.
//! * Progress (`messages_done`) is committed together with each batch, so a
//!   killed import resumes where it stopped. A finished file whose fingerprint
//!   (size, mtime, head/tail hash) is unchanged is skipped entirely.

pub mod csv_import;
pub mod json;
pub mod scan;
pub mod writer;

use anyhow::{Context, Result};
use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::db::{now_ms, Db};

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct FileReport {
    pub path: String,
    pub status: String,
    pub messages: u64,
    pub skipped_resume: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ImportOptions {
    pub batch_size: usize,
    pub force: bool,
    /// Testing hook: stop after this many messages as if the process died.
    pub crash_after: Option<u64>,
    /// Refuse files bigger than this.
    pub max_file_bytes: u64,
    /// Largest single JSON message element kept in memory while streaming.
    pub max_message_bytes: usize,
}
impl Default for ImportOptions {
    fn default() -> Self {
        Self { batch_size: 2000, force: false, crash_after: None, max_file_bytes: 8 << 30, max_message_bytes: 8 << 20 }
    }
}

pub fn fingerprint(path: &Path) -> Result<String> {
    let meta = std::fs::metadata(path)?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 65536];
    let n = f.read(&mut buf)?;
    h.update(&buf[..n]);
    if meta.len() > 65536 {
        f.seek(SeekFrom::End(-(65536.min(meta.len() as i64))))?;
        let n = f.read(&mut buf)?;
        h.update(&buf[..n]);
    }
    Ok(format!("{}:{}:{}", meta.len(), mtime, hex::encode(&h.finalize()[..12])))
}

/// One export file plus the folder the user passed to `import` that it came
/// from (the "import root"). Media files are only served from inside a root.
#[derive(Debug, Clone)]
pub struct Input {
    pub path: PathBuf,
    pub root: PathBuf,
}

/// Expand directories into the .json/.csv files inside them (not recursing
/// into `*_Files` media folders). Every path is canonicalized and must stay
/// under the folder it was found in (or the file given), so a symlink cannot
/// pull in something outside the export folder.
///
/// The import root is the canonical folder the user passed; for a file passed
/// directly it is the file's canonical parent folder.
pub fn collect_inputs(paths: &[PathBuf]) -> Result<Vec<Input>> {
    let mut out = vec![];
    for p in paths {
        let p = &std::fs::canonicalize(p).with_context(|| format!("opening {}", p.display()))?;
        if p.is_dir() {
            let mut entries: Vec<_> = std::fs::read_dir(p)
                .with_context(|| format!("listing {}", p.display()))?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .collect();
            entries.sort();
            for e in entries {
                if e.is_dir() {
                    continue;
                }
                match e.extension().and_then(|x| x.to_str()).map(|s| s.to_ascii_lowercase()) {
                    Some(x) if x == "json" || x == "csv" => {
                        let real = std::fs::canonicalize(&e)?;
                        if !real.starts_with(p) {
                            anyhow::bail!("{} points outside {} (symlink?); refusing", e.display(), p.display());
                        }
                        out.push(Input { path: real, root: p.clone() })
                    }
                    _ => {}
                }
            }
        } else {
            let root = p.parent().map(Path::to_path_buf).unwrap_or_else(|| p.clone());
            out.push(Input { path: p.clone(), root });
        }
    }
    Ok(out)
}

pub fn import_paths(db: &Db, paths: &[PathBuf], opts: &ImportOptions, mut progress: impl FnMut(&str, u64)) -> Result<Vec<FileReport>> {
    let files = collect_inputs(paths)?;
    let mut reports = vec![];
    for Input { path: f, root } in files {
        let r = import_file_rooted(db, &f, Some(&root), opts, &mut progress);
        match r {
            Ok(rep) => reports.push(rep),
            Err(e) => {
                let msg = format!("{e:#}");
                let c = db.conn()?;
                // Only a file that never imported successfully becomes "error";
                // a failed re-import keeps the previous successful state.
                c.execute(
                    "UPDATE import_files SET status=CASE WHEN status='done' THEN 'done' ELSE 'error' END, error=?2 WHERE path=?1",
                    rusqlite::params![f.to_string_lossy(), msg],
                )?;
                reports.push(FileReport { path: f.to_string_lossy().into(), status: "error".into(), error: Some(msg), ..Default::default() });
            }
        }
    }
    // Round 7: drop author rows no message references any more (e.g. left
    // behind when a re-used message id changed author).
    if let Ok(c) = db.conn() {
        let _ = c.execute("DELETE FROM authors WHERE id NOT IN (SELECT DISTINCT author_id FROM messages)", []);
    }
    Ok(reports)
}

pub fn content_sha256(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

/// Media roots recorded for successful imports (canonical folders).
pub fn media_roots(c: &rusqlite::Connection) -> Result<Vec<PathBuf>> {
    media_roots_for_channel(c, None)
}

/// Media roots recorded for successful imports, optionally only those of one
/// channel. `/api/media` checks an attachment against the roots of the import
/// that brought in its own channel, not the union of all roots.
pub fn media_roots_for_channel(c: &rusqlite::Connection, channel: Option<&str>) -> Result<Vec<PathBuf>> {
    let mut st = c.prepare(
        "SELECT DISTINCT r.root FROM import_roots r JOIN import_files f ON f.path=r.path
         WHERE f.status='done' AND (?1 IS NULL OR f.channel_id=?1)",
    )?;
    let v = st.query_map([channel], |r| r.get::<_, String>(0))?.filter_map(|r| r.ok()).map(PathBuf::from).collect();
    Ok(v)
}

pub fn import_file(db: &Db, path: &Path, opts: &ImportOptions, progress: &mut dyn FnMut(&str, u64)) -> Result<FileReport> {
    import_file_rooted(db, path, None, opts, progress)
}

pub fn import_file_rooted(db: &Db, path: &Path, root: Option<&Path>, opts: &ImportOptions, progress: &mut dyn FnMut(&str, u64)) -> Result<FileReport> {
    let abs = std::fs::canonicalize(path).with_context(|| format!("opening {}", path.display()))?;
    let root = match root {
        Some(r) => r.to_path_buf(),
        None => abs.parent().map(Path::to_path_buf).unwrap_or_default(),
    };
    let key = abs.to_string_lossy().to_string();
    let size = std::fs::metadata(&abs)?.len();
    if size > opts.max_file_bytes {
        anyhow::bail!("{} is {} MB, over the {} MB limit", abs.display(), size >> 20, opts.max_file_bytes >> 20);
    }
    let fp = fingerprint(&abs)?;
    let mut conn = db.conn()?;
    let prev: Option<(String, String, i64)> = conn
        .query_row("SELECT fingerprint,status,messages_done FROM import_files WHERE path=?1", [&key], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    let sha = content_sha256(&abs)?;
    // Rows imported before content hashing have content_sha256 NULL. Fill them
    // in (lazy backfill) when the original file still exists at its recorded
    // path and has the same size, so copies of old imports are detected too.
    backfill_legacy_hashes(&conn, size)?;
    // Same content already imported (possibly from another path, or same path
    // with a new mtime): don't import again and don't add another row.
    if !opts.force {
        let dup: Option<(String, i64)> = conn
            .query_row(
                "SELECT path, messages_done FROM import_files WHERE content_sha256=?1 AND status='done' ORDER BY path=?2 DESC LIMIT 1",
                rusqlite::params![sha, key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((orig, done)) = dup {
            // Beatrice (round 2): a duplicate imported nothing, so its folder
            // must not become a media root. Re-importing the same path
            // ("unchanged") still records that path's own root, so old
            // databases without recorded roots recover their media.
            let status = if orig == key {
                record_root(&conn, &key, &root)?;
                "unchanged"
            } else {
                "duplicate"
            };
            return Ok(FileReport { path: key, status: status.into(), messages: done as u64, ..Default::default() });
        }
    }
    let mut resume_from = 0u64;
    if let Some((pfp, status, done)) = &prev {
        if !opts.force && pfp == &fp {
            if status == "done" {
                record_root(&conn, &key, &root)?;
                conn.execute("UPDATE import_files SET content_sha256=?2 WHERE path=?1 AND content_sha256 IS NULL", rusqlite::params![key, sha])?;
                return Ok(FileReport { path: key, status: "unchanged".into(), messages: *done as u64, ..Default::default() });
            }
            resume_from = *done as u64;
        }
    }
    conn.execute(
        "INSERT INTO import_files(path,fingerprint,status,messages_done,started_at) VALUES(?1,?2,'in_progress',?3,?4)
         ON CONFLICT(path) DO UPDATE SET fingerprint=excluded.fingerprint,status='in_progress',messages_done=excluded.messages_done,started_at=excluded.started_at,error=NULL",
        rusqlite::params![key, fp, resume_from as i64, now_ms()],
    )?;
    let is_csv = abs.extension().and_then(|x| x.to_str()).map(|s| s.eq_ignore_ascii_case("csv")).unwrap_or(false);
    let base_dir = abs.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut w = writer::Writer::new(&mut conn, &key, opts.batch_size, resume_from, opts.crash_after, base_dir)?;
    let n = if is_csv {
        csv_import::import_csv(&abs, &mut w, progress)?
    } else {
        json::import_json(&abs, &mut w, progress, &json::JsonOptions { max_message_bytes: opts.max_message_bytes })?
    };
    let channel = w.channel_id.clone();
    w.finish()?;
    record_root(&conn, &key, &root)?;
    conn.execute("UPDATE import_files SET content_sha256=?2 WHERE path=?1", rusqlite::params![key, sha])?;
    conn.execute(
        "UPDATE import_files SET status='done', messages_done=?2, channel_id=?3, finished_at=?4 WHERE path=?1",
        rusqlite::params![key, n as i64, channel, now_ms()],
    )?;
    Ok(FileReport { path: key, status: "imported".into(), messages: n, skipped_resume: resume_from, error: None })
}

/// Fill content_sha256 for finished imports recorded before hashing existed.
/// Only files that still exist at their recorded path with the same size are
/// hashed; missing or changed files stay NULL (they can't be compared).
fn backfill_legacy_hashes(conn: &rusqlite::Connection, incoming_size: u64) -> Result<usize> {
    let rows: Vec<(String, String)> = conn
        .prepare("SELECT path, fingerprint FROM import_files WHERE content_sha256 IS NULL AND status='done'")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut n = 0;
    for (path, fp) in rows {
        let recorded_size = fp.split(':').next().and_then(|s| s.parse::<u64>().ok());
        // A copy has the same size; skip legacy files of other sizes.
        if recorded_size != Some(incoming_size) {
            continue;
        }
        let p = Path::new(&path);
        match std::fs::metadata(p) {
            Ok(m) if m.is_file() && m.len() == incoming_size => {
                if let Ok(sha) = content_sha256(p) {
                    conn.execute("UPDATE import_files SET content_sha256=?2 WHERE path=?1", rusqlite::params![path, sha])?;
                    n += 1;
                }
            }
            _ => {}
        }
    }
    Ok(n)
}

fn record_root(c: &rusqlite::Connection, path: &str, root: &Path) -> Result<()> {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    c.execute("UPDATE import_files SET root=?2 WHERE path=?1", rusqlite::params![path, root.to_string_lossy()])?;
    // The v3 migration rebuilds import_roots once; later imports keep it in
    // sync here. Only sane roots (absolute, canonical, not "/") are recorded.
    let rs = root.to_string_lossy().to_string();
    if crate::db::valid_media_root(&rs) {
        c.execute("INSERT OR IGNORE INTO import_roots(path, root) VALUES(?1, ?2)", rusqlite::params![path, rs])?;
    }
    Ok(())
}
