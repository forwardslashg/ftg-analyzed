//! Deleting a chat removes every trace the app made of it: messages and the
//! FTS5 index, reactions, chunks, both Qdrant collections, summary files,
//! summary rows/index, jobs, import records and the cloud opt-in.

use anyhow::Result;
use rusqlite::params;

use crate::config::Config;
use crate::db::Db;
use crate::qdrant::Qdrant;

#[derive(Debug, Default, serde::Serialize)]
pub struct DeleteReport {
    pub channel_id: String,
    pub messages: usize,
    pub chunks: usize,
    pub summaries: usize,
    pub summary_files: usize,
    pub qdrant_cleared: bool,
    pub qdrant_collections: Vec<String>,
    pub temp_files: usize,
}

pub async fn delete_chat(cfg: &Config, db: &Db, channel_id: &str) -> Result<DeleteReport> {
    let mut rep = DeleteReport { channel_id: channel_id.to_string(), ..Default::default() };
    // Qdrant first: if it is unreachable we stop before touching SQLite, so
    // the chat can be deleted again once Qdrant is back.
    // Every collection this app made, including pairs from earlier embedding
    // models (named `{prefix}_{model}[_dN]_{messages|windows}`).
    let probe = Qdrant::from_config(cfg, "messages");
    let prefix = format!("{}_", cfg.qdrant.collection_prefix);
    let mut names: Vec<String> = probe
        .list_collections()
        .await?
        .into_iter()
        .filter(|n| n.starts_with(&prefix) && (n.ends_with("_messages") || n.ends_with("_windows")))
        .collect();
    for kind in ["messages", "windows"] {
        let n = cfg.collection(kind);
        if !names.contains(&n) {
            names.push(n);
        }
    }
    for n in &names {
        probe.with_collection(n).delete_channel(channel_id).await?;
    }
    rep.qdrant_collections = names;
    rep.qdrant_cleared = true;
    let mut c = db.conn()?;
    let paths: Vec<String> = c.prepare("SELECT path FROM summaries WHERE channel_id=?1")?.query_map([channel_id], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let tx = c.transaction()?;
    tx.execute("DELETE FROM reactions WHERE message_rowid IN (SELECT rowid FROM messages WHERE channel_id=?1)", [channel_id])?;
    rep.messages = tx.execute("DELETE FROM messages WHERE channel_id=?1", [channel_id])?; // FTS rows via trigger
    rep.chunks = tx.execute("DELETE FROM chunks WHERE channel_id=?1", [channel_id])?;
    tx.execute("DELETE FROM chunk_state WHERE channel_id=?1", [channel_id])?;
    rep.summaries = tx.execute("DELETE FROM summaries WHERE channel_id=?1", [channel_id])?;
    tx.execute("DELETE FROM summaries_fts WHERE channel_id=?1", [channel_id])?;
    tx.execute("DELETE FROM job_deps WHERE job_id IN (SELECT id FROM summary_jobs WHERE channel_id=?1) OR dep_id IN (SELECT id FROM summary_jobs WHERE channel_id=?1)", [channel_id])?;
    tx.execute("DELETE FROM summary_jobs WHERE channel_id=?1", [channel_id])?;
    tx.execute("DELETE FROM import_files WHERE channel_id=?1", [channel_id])?;
    tx.execute("DELETE FROM cloud_optin WHERE channel_id=?1", [channel_id])?;
    let guild: Option<String> = rusqlite::OptionalExtension::optional(tx.query_row("SELECT guild_id FROM channels WHERE id=?1", [channel_id], |r| r.get(0)))?;
    tx.execute("DELETE FROM channels WHERE id=?1", [channel_id])?;
    if let Some(g) = guild {
        tx.execute("DELETE FROM guilds WHERE id=?1 AND NOT EXISTS (SELECT 1 FROM channels WHERE guild_id=?1)", params![g])?;
    }
    tx.execute("DELETE FROM authors WHERE id NOT IN (SELECT DISTINCT author_id FROM messages)", [])?;
    tx.commit()?;
    let sum_root = cfg.summaries_dir();
    let root_real = sum_root.canonicalize().unwrap_or_else(|_| sum_root.clone());
    let inside = |p: &std::path::Path| p.starts_with(&sum_root) || p.canonicalize().ok().map(|a| a.starts_with(&root_real)).unwrap_or(false);
    let mut chat_dirs: Vec<std::path::PathBuf> = vec![];
    for p in &paths {
        let p = std::path::Path::new(p);
        if inside(p) {
            if std::fs::remove_file(p).is_ok() {
                rep.summary_files += 1;
            }
            // <chat dir>/<level>/<period>.md
            if let Some(d) = p.parent().and_then(|l| l.parent()) {
                chat_dirs.push(d.to_path_buf());
            }
        }
    }
    // Temp files left by a crash between write and rename (`<period>.md.tmp`)
    // hold summary text too. Also find chat folders (`<name>-<channel id>`)
    // even when no summary row points at them.
    if let Ok(guilds) = std::fs::read_dir(&sum_root) {
        let suffix = format!("-{}", slug_for_match(channel_id));
        for g in guilds.filter_map(|e| e.ok()) {
            if !g.path().is_dir() || g.file_type().map(|t| t.is_symlink()).unwrap_or(true) {
                continue;
            }
            if let Ok(chs) = std::fs::read_dir(g.path()) {
                for ch in chs.filter_map(|e| e.ok()) {
                    let name = ch.file_name().to_string_lossy().to_string();
                    if ch.path().is_dir() && !ch.file_type().map(|t| t.is_symlink()).unwrap_or(true) && name.ends_with(&suffix) {
                        chat_dirs.push(ch.path());
                    }
                }
            }
        }
    }
    chat_dirs.sort();
    chat_dirs.dedup();
    for d in &chat_dirs {
        if !inside(d) {
            continue;
        }
        for sub in ["day", "week", "month"] {
            let lvl = d.join(sub);
            if lvl.is_symlink() {
                continue;
            }
            if let Ok(files) = std::fs::read_dir(&lvl) {
                for f in files.filter_map(|e| e.ok()) {
                    let n = f.file_name().to_string_lossy().to_string();
                    if n.ends_with(".md.tmp") && f.file_type().map(|t| t.is_file() || t.is_symlink()).unwrap_or(false) {
                        if std::fs::remove_file(f.path()).is_ok() {
                            rep.temp_files += 1;
                        }
                    }
                }
            }
            let _ = std::fs::remove_dir(&lvl); // only if empty
        }
        let _ = std::fs::remove_dir(d);
        if let Some(g) = d.parent() {
            if g != sum_root && g.starts_with(&sum_root) {
                let _ = std::fs::remove_dir(g);
            }
        }
    }
    // Reclaim pages so deleted text doesn't linger in the SQLite file.
    let c = db.conn()?;
    c.execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('optimize'); PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")?;
    Ok(rep)
}

/// Same sanitising as the summarizer uses for folder names.
fn slug_for_match(s: &str) -> String {
    crate::summarizer::slug(s)
}

/// A Qdrant collection made by this app that the current embedding model and
/// dimension no longer use.
#[derive(Debug, serde::Serialize)]
pub struct PruneReport {
    pub current: Vec<String>,
    pub unused: Vec<String>,
    pub dropped: Vec<String>,
    pub dry_run: bool,
}

/// List (and with `confirm`, drop) this app's unused collections: names that
/// start with `{prefix}_` and end in `_messages`/`_windows`, except the pair
/// for the currently configured embedding model + dimension (Settings
/// overrides included). Collections from other apps (other prefixes) are
/// never touched. Dropping is irreversible for that index, but vectors can be
/// rebuilt with `embed`.
pub async fn prune_collections(cfg: &Config, confirm: bool) -> Result<PruneReport> {
    let q = Qdrant::from_config(cfg, "messages");
    let prefix = format!("{}_", cfg.qdrant.collection_prefix);
    let current = vec![cfg.collection("messages"), cfg.collection("windows")];
    let mut unused: Vec<String> = q
        .list_collections()
        .await?
        .into_iter()
        .filter(|n| n.starts_with(&prefix) && (n.ends_with("_messages") || n.ends_with("_windows")) && !current.contains(n))
        .collect();
    unused.sort();
    let mut dropped = vec![];
    if confirm {
        for n in &unused {
            q.with_collection(n).drop_collection().await?;
            dropped.push(n.clone());
        }
    }
    Ok(PruneReport { current, unused, dropped, dry_run: !confirm })
}
