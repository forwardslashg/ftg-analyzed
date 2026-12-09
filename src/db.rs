//! SQLite storage. One file, WAL mode, FTS5 external-content index over
//! message text. Connections are cheap; open one per blocking task.

use anyhow::Result;
use rusqlite::Connection;
use std::path::{Path, PathBuf};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT);
CREATE TABLE IF NOT EXISTS guilds(id TEXT PRIMARY KEY, name TEXT NOT NULL, icon_url TEXT);
CREATE TABLE IF NOT EXISTS channels(
  id TEXT PRIMARY KEY, guild_id TEXT NOT NULL, name TEXT NOT NULL, type TEXT,
  category TEXT, category_id TEXT, topic TEXT);
CREATE TABLE IF NOT EXISTS authors(
  id TEXT PRIMARY KEY, name TEXT NOT NULL, nickname TEXT, discriminator TEXT,
  color TEXT, is_bot INTEGER NOT NULL DEFAULT 0, avatar_url TEXT, roles_json TEXT);
CREATE TABLE IF NOT EXISTS messages(
  rowid INTEGER PRIMARY KEY,
  id TEXT NOT NULL UNIQUE,
  channel_id TEXT NOT NULL,
  author_id TEXT NOT NULL,
  ts INTEGER NOT NULL,
  ts_edited INTEGER,
  call_ended INTEGER,
  type TEXT,
  is_pinned INTEGER NOT NULL DEFAULT 0,
  content TEXT NOT NULL DEFAULT '',
  reply_to TEXT,
  has_attachment INTEGER NOT NULL DEFAULT 0,
  attachments_json TEXT, embeds_json TEXT, stickers_json TEXT,
  reactions_json TEXT, mentions_json TEXT, inline_emojis_json TEXT);
CREATE INDEX IF NOT EXISTS idx_msg_channel_ts ON messages(channel_id, ts);
CREATE INDEX IF NOT EXISTS idx_msg_author_ts ON messages(author_id, ts);
CREATE INDEX IF NOT EXISTS idx_msg_ts ON messages(ts);
CREATE INDEX IF NOT EXISTS idx_msg_reply ON messages(reply_to);

CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
  content, content='messages', content_rowid='rowid',
  tokenize='unicode61 remove_diacritics 2');
CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
  INSERT INTO messages_fts(rowid, content) VALUES (new.rowid, new.content);
END;
CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
  INSERT INTO messages_fts(messages_fts, rowid, content) VALUES('delete', old.rowid, old.content);
END;
CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE OF content ON messages BEGIN
  INSERT INTO messages_fts(messages_fts, rowid, content) VALUES('delete', old.rowid, old.content);
  INSERT INTO messages_fts(rowid, content) VALUES (new.rowid, new.content);
END;

CREATE TABLE IF NOT EXISTS reactions(
  message_rowid INTEGER NOT NULL, emoji TEXT NOT NULL, emoji_id TEXT, count INTEGER NOT NULL,
  PRIMARY KEY(message_rowid, emoji));

CREATE TABLE IF NOT EXISTS import_files(
  path TEXT PRIMARY KEY, fingerprint TEXT NOT NULL, status TEXT NOT NULL,
  messages_done INTEGER NOT NULL DEFAULT 0, channel_id TEXT,
  started_at INTEGER, finished_at INTEGER, error TEXT);

CREATE TABLE IF NOT EXISTS chunks(
  id INTEGER PRIMARY KEY, kind TEXT NOT NULL, channel_id TEXT NOT NULL, guild_id TEXT NOT NULL,
  first_rowid INTEGER NOT NULL, last_rowid INTEGER NOT NULL,
  first_ts INTEGER NOT NULL, last_ts INTEGER NOT NULL,
  message_rowids TEXT NOT NULL, message_ids TEXT NOT NULL, author_ids TEXT NOT NULL,
  is_bot INTEGER NOT NULL DEFAULT 0, reply_to TEXT,
  has_attachment INTEGER NOT NULL, has_embeds INTEGER NOT NULL DEFAULT 0, text TEXT NOT NULL,
  chunker_version INTEGER NOT NULL, embed_model TEXT);
CREATE INDEX IF NOT EXISTS idx_chunks_channel ON chunks(channel_id, first_ts);
CREATE INDEX IF NOT EXISTS idx_chunks_pending ON chunks(embed_model);
CREATE TABLE IF NOT EXISTS chunk_state(
  channel_id TEXT PRIMARY KEY, msg_count INTEGER NOT NULL, last_ts INTEGER NOT NULL);

CREATE TABLE IF NOT EXISTS summary_jobs(
  id INTEGER PRIMARY KEY, channel_id TEXT NOT NULL, level TEXT NOT NULL, period TEXT NOT NULL,
  period_start INTEGER NOT NULL, period_end INTEGER NOT NULL,
  status TEXT NOT NULL DEFAULT 'pending', attempts INTEGER NOT NULL DEFAULT 0,
  input_sig TEXT, error TEXT, updated_at INTEGER,
  UNIQUE(channel_id, level, period));
CREATE INDEX IF NOT EXISTS idx_jobs_status ON summary_jobs(status, level);
CREATE TABLE IF NOT EXISTS job_deps(job_id INTEGER NOT NULL, dep_id INTEGER NOT NULL, PRIMARY KEY(job_id, dep_id));
CREATE TABLE IF NOT EXISTS summaries(
  channel_id TEXT NOT NULL, level TEXT NOT NULL, period TEXT NOT NULL,
  period_start INTEGER NOT NULL, period_end INTEGER NOT NULL,
  path TEXT NOT NULL, content TEXT NOT NULL, model TEXT, created_at INTEGER,
  PRIMARY KEY(channel_id, level, period));
CREATE VIRTUAL TABLE IF NOT EXISTS summaries_fts USING fts5(
  content, channel_id UNINDEXED, level UNINDEXED, period UNINDEXED);

CREATE TABLE IF NOT EXISTS cloud_optin(channel_id TEXT PRIMARY KEY, enabled_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS worker_state(name TEXT PRIMARY KEY, paused INTEGER NOT NULL DEFAULT 0, updated_at INTEGER);
"#;

fn has_column(c: &Connection, table: &str, col: &str) -> Result<bool> {
    let mut st = c.prepare(&format!("PRAGMA table_info({table})"))?;
    let names: Vec<String> = st.query_map([], |r| r.get::<_, String>(1))?.collect::<Result<_, _>>()?;
    Ok(names.iter().any(|n| n == col))
}

fn schema_version(c: &Connection) -> i64 {
    meta_get(c, "schema_version").ok().flatten().and_then(|v| v.parse().ok()).unwrap_or(0)
}

fn set_schema_version(c: &Connection, v: i64) -> Result<()> {
    c.execute(
        "INSERT INTO meta(key,value) VALUES('schema_version',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [v.to_string()],
    )?;
    Ok(())
}

/// A media root is only trusted if it is absolute, contains no `..`, is not
/// the filesystem root, and (when it exists) is already canonical.
pub fn valid_media_root(root: &str) -> bool {
    let p = std::path::Path::new(root);
    if root.is_empty() || !p.is_absolute() {
        return false;
    }
    let comps: Vec<_> = p.components().collect();
    if comps.iter().any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir)) {
        return false;
    }
    if comps.len() <= 1 {
        return false; // "/"
    }
    // No trailing slash or doubled slashes: the stored text must be the
    // normalized form.
    let normalized: std::path::PathBuf = comps.iter().collect();
    if normalized.as_os_str() != p.as_os_str() {
        return false;
    }
    match std::fs::canonicalize(p) {
        Ok(c) => c.as_os_str() == p.as_os_str(),
        Err(_) => true, // missing folder: nothing can be served from it anyway
    }
}

/// Additive, versioned migrations for databases created by earlier drafts.
/// Each step runs once; the applied version is kept in meta.schema_version.
fn migrate(c: &Connection) -> Result<()> {
    let mut v = schema_version(c);
    // Fresh databases have the full schema already; treat them like v0 and run
    // every additive step (all steps are idempotent).
    // v2: remember the export folder the user passed (media root) and a full
    // content hash (dedupe the same export imported from another path).
    if !has_column(c, "import_files", "root")? {
        c.execute_batch("ALTER TABLE import_files ADD COLUMN root TEXT;")?;
    }
    if !has_column(c, "import_files", "content_sha256")? {
        c.execute_batch("ALTER TABLE import_files ADD COLUMN content_sha256 TEXT;")?;
    }
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS import_roots(
           path TEXT NOT NULL, root TEXT NOT NULL, PRIMARY KEY(path, root));
         CREATE INDEX IF NOT EXISTS idx_import_sha ON import_files(content_sha256);",
    )?;
    if v < 2 {
        v = 2;
        set_schema_version(c, v)?;
    }
    // v3 (Beatrice round 2): rebuild import_roots from scratch using the root
    // each successful import recorded (import_files.root), so stale rows left
    // by the a2e1f80 duplicate bug disappear. Only sane roots are kept.
    // messages.import_path ties each message to the import that wrote it, so
    // media is checked against that import's root only.
    if v < 3 {
        if !has_column(c, "messages", "import_path")? {
            c.execute_batch("ALTER TABLE messages ADD COLUMN import_path TEXT;")?;
        }
        rebuild_import_roots(c)?;
        backfill_message_import_path(c)?;
        v = 3;
        set_schema_version(c, v)?;
    }
    // v4: chunks that the embedder had to give up on (the model refused even a
    // heavily truncated input). Keyed by model so a model change retries them.
    if v < 4 {
        if !has_column(c, "chunks", "embed_skip_model")? {
            c.execute_batch("ALTER TABLE chunks ADD COLUMN embed_skip_model TEXT;")?;
        }
        v = 4;
        set_schema_version(c, v)?;
    }
    // v5: summarizer v2. Structured summaries, a cache of model outputs, the
    // chat queue, and job timing for the ETA. Existing summaries stay as they
    // are (Markdown only) until they are regenerated.
    if v < 5 {
        if !has_column(c, "summaries", "data_json")? {
            c.execute_batch("ALTER TABLE summaries ADD COLUMN data_json TEXT;")?;
        }
        if !has_column(c, "summary_jobs", "started_at")? {
            c.execute_batch("ALTER TABLE summary_jobs ADD COLUMN started_at INTEGER;")?;
        }
        if !has_column(c, "summary_jobs", "duration_ms")? {
            c.execute_batch("ALTER TABLE summary_jobs ADD COLUMN duration_ms INTEGER;")?;
        }
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS summary_cache(key TEXT PRIMARY KEY, data_json TEXT NOT NULL, model TEXT, created_at INTEGER);
             CREATE TABLE IF NOT EXISTS summary_queue(channel_id TEXT PRIMARY KEY, position INTEGER NOT NULL, held INTEGER NOT NULL DEFAULT 0, added_at INTEGER);",
        )?;
        v = 5;
        set_schema_version(c, v)?;
    }
    // v6: Ask conversation history.
    if v < 6 {
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS conversations(id INTEGER PRIMARY KEY, title TEXT NOT NULL, mode TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS conv_messages(id INTEGER PRIMARY KEY AUTOINCREMENT, conversation_id INTEGER NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
               role TEXT NOT NULL, content TEXT NOT NULL, mode TEXT, provider TEXT, sources_json TEXT, steps_json TEXT, thinking TEXT,
               feedback INTEGER, stopped INTEGER NOT NULL DEFAULT 0, elapsed_ms INTEGER, created_at INTEGER NOT NULL);
             CREATE INDEX IF NOT EXISTS idx_conv_messages ON conv_messages(conversation_id, id);",
        )?;
        v = 6;
        set_schema_version(c, v)?;
    }
    // v7: which chats an Ask answer could draw on (its scope), so a later cloud
    // run in the same conversation can leave out earlier turns that may quote
    // chats that are not opted in. NULL = unknown (older rows): left out.
    if v < 7 {
        if !has_column(c, "conv_messages", "scope_json")? {
            c.execute_batch("ALTER TABLE conv_messages ADD COLUMN scope_json TEXT;")?;
        }
        v = 7;
        set_schema_version(c, v)?;
    }
    // v8: leases on running summary jobs (owner pid + heartbeat), so another
    // process (a CLI `summarize`, a refused second `serve`) only re-queues
    // jobs whose owner is gone.
    if v < 8 {
        for col in ["owner_pid INTEGER", "heartbeat_ms INTEGER"] {
            let name = col.split(' ').next().unwrap();
            if !has_column(c, "summary_jobs", name)? {
                c.execute_batch(&format!("ALTER TABLE summary_jobs ADD COLUMN {col};"))?;
            }
        }
        v = 8;
        set_schema_version(c, v)?;
    }
    // v9: notices shown with an Ask answer (e.g. earlier turns left out of a
    // cloud answer), so they are still shown when the conversation is reopened.
    if v < 9 {
        if !has_column(c, "conv_messages", "warnings_json")? {
            c.execute_batch("ALTER TABLE conv_messages ADD COLUMN warnings_json TEXT;")?;
        }
        v = 9;
        set_schema_version(c, v)?;
    }
    // v10: the Smart "Plan:" line of an Ask answer, so it is shown again when
    // the conversation is reopened from history.
    if v < 10 {
        if !has_column(c, "conv_messages", "plan")? {
            c.execute_batch("ALTER TABLE conv_messages ADD COLUMN plan TEXT;")?;
        }
        v = 10;
        set_schema_version(c, v)?;
    }
    // v11: escalation level of a summary job after Ollama's "prediction
    // aborted, token repeat limit reached" (a looping model). Kept across
    // "Retry failed", so a re-queued job retries with the escalated settings.
    if v < 11 {
        if !has_column(c, "summary_jobs", "escalation")? {
            c.execute_batch("ALTER TABLE summary_jobs ADD COLUMN escalation INTEGER NOT NULL DEFAULT 0;")?;
        }
        // Jobs that already failed with the repeat-limit error (e.g. Slash's
        // day job 1882) start escalated when "Retry failed" re-queues them.
        c.execute(
            "UPDATE summary_jobs SET escalation=2 WHERE status='error' AND escalation=0 AND (error LIKE '%repeat limit%' OR error LIKE '%prediction aborted%')",
            [],
        )?;
        v = 11;
        set_schema_version(c, v)?;
    }
    Ok(())
}

/// Replace import_roots with exactly the roots recorded by successful imports.
pub fn rebuild_import_roots(c: &Connection) -> Result<()> {
    let rows: Vec<(String, String)> = c
        .prepare("SELECT path, root FROM import_files WHERE status='done' AND root IS NOT NULL")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let tx = c.unchecked_transaction()?;
    tx.execute("DELETE FROM import_roots", [])?;
    for (path, root) in rows {
        if valid_media_root(&root) {
            tx.execute("INSERT OR IGNORE INTO import_roots(path, root) VALUES(?1, ?2)", rusqlite::params![path, root])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Legacy messages (written before messages.import_path existed) are tied to
/// their import only when the channel has exactly one successful import; with
/// several imports per channel the writer is unknown and stays NULL.
pub fn backfill_message_import_path(c: &Connection) -> Result<()> {
    c.execute(
        "UPDATE messages SET import_path = (
           SELECT MIN(f.path) FROM import_files f WHERE f.status='done' AND f.channel_id = messages.channel_id)
         WHERE import_path IS NULL
           AND (SELECT COUNT(*) FROM import_files f WHERE f.status='done' AND f.channel_id = messages.channel_id) = 1",
        [],
    )?;
    Ok(())
}

/// Media roots for one message: the root of the import that wrote it.
/// Legacy messages without provenance fall back to the roots of the
/// successful imports of their channel.
pub fn media_roots_for_message(c: &Connection, import_path: Option<&str>, channel: &str) -> Result<Vec<PathBuf>> {
    if let Some(p) = import_path.filter(|p| !p.is_empty()) {
        let v: Vec<PathBuf> = c
            .prepare(
                "SELECT DISTINCT r.root FROM import_roots r JOIN import_files f ON f.path=r.path
                 WHERE f.status='done' AND r.path=?1",
            )?
            .query_map([p], |r| r.get::<_, String>(0))?
            .filter_map(|r| r.ok())
            .map(PathBuf::from)
            .collect();
        return Ok(v);
    }
    // Round 6 (Beatrice): with no provenance and several successful imports of
    // this channel, the writing import is unknown and one of them may be a
    // spoof: serve no local media. A single import is unambiguous.
    let n: i64 = c.query_row(
        "SELECT COUNT(*) FROM import_files WHERE status='done' AND channel_id=?1",
        [channel],
        |r| r.get(0),
    )?;
    if n > 1 {
        return Ok(vec![]);
    }
    crate::import::media_roots_for_channel(c, Some(channel))
}

#[derive(Clone, Debug)]
pub struct Db {
    pub path: PathBuf,
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        let db = Db { path: path.to_path_buf() };
        let c = db.conn()?;
        if let Some(dir) = path.parent() {
            make_private_dir(dir)?;
        }
        make_private_file(path)?;
        c.execute_batch(SCHEMA)?;
        migrate(&c)?;
        Ok(db)
    }

    pub fn conn(&self) -> Result<Connection> {
        let c = Connection::open(&self.path)?;
        c.busy_timeout(std::time::Duration::from_secs(30))?;
        c.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-65536;",
        )?;
        Ok(c)
    }
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn meta_get(c: &Connection, key: &str) -> Result<Option<String>> {
    use rusqlite::OptionalExtension;
    Ok(c.query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0)).optional()?)
}
pub fn meta_set(c: &Connection, key: &str, value: &str) -> Result<()> {
    c.execute(
        "INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [key, value],
    )?;
    Ok(())
}

/// Common message filters, shared by search, stats, RAG and Qdrant.
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
pub struct Filters {
    pub guild: Option<String>,
    pub channel: Option<String>,
    /// Restrict to a set of channels (used for cloud opt-in enforcement).
    #[serde(skip)]
    pub channels_in: Option<Vec<String>>,
    pub author: Option<String>,
    /// Unix ms, inclusive.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub from: Option<i64>,
    /// Unix ms, exclusive.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub to: Option<i64>,
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub has_attachment: Option<bool>,
}

/// Query strings carry every value as text, and `#[serde(flatten)]` hands
/// them to the inner struct as strings, so numbers and bools must accept
/// strings too (JSON bodies still send real numbers/bools).
pub mod lenient {
    use serde::{Deserialize, Deserializer};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Num {
        I(#[allow(dead_code)] i64),
        F(f64),
        S(String),
    }

    pub fn opt_i64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
        match Option::<Num>::deserialize(d)? {
            None => Ok(None),
            Some(Num::I(i)) => Ok(Some(i)),
            Some(Num::F(f)) if f.is_finite() && f.fract() == 0.0 => Ok(Some(f as i64)),
            Some(Num::F(_)) => Err(serde::de::Error::custom("expected a whole number of milliseconds")),
            Some(Num::S(s)) if s.trim().is_empty() => Ok(None),
            Some(Num::S(s)) => s.trim().parse::<i64>().map(Some).map_err(|_| serde::de::Error::custom(format!("expected a number, got {s:?}"))),
        }
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Bool {
        B(bool),
        S(String),
        I(#[allow(dead_code)] i64),
    }

    pub fn opt_bool<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
        match Option::<Bool>::deserialize(d)? {
            None => Ok(None),
            Some(Bool::B(b)) => Ok(Some(b)),
            Some(Bool::I(_)) => Err(serde::de::Error::custom("expected true or false")),
            Some(Bool::S(s)) => match s.trim().to_ascii_lowercase().as_str() {
                "" => Ok(None),
                "true" => Ok(Some(true)),
                "false" => Ok(Some(false)),
                _ => Err(serde::de::Error::custom(format!("expected true or false, got {s:?}"))),
            },
        }
    }
}

impl Filters {
    /// SQL fragment over alias `m` (messages) plus params.
    pub fn sql(&self) -> (String, Vec<rusqlite::types::Value>) {
        use rusqlite::types::Value;
        let mut w = vec!["1=1".to_string()];
        let mut p: Vec<Value> = vec![];
        if let Some(g) = &self.guild {
            w.push("m.channel_id IN (SELECT id FROM channels WHERE guild_id=?)".into());
            p.push(Value::Text(g.clone()));
        }
        if let Some(c) = &self.channel {
            w.push("m.channel_id=?".into());
            p.push(Value::Text(c.clone()));
        }
        if let Some(cs) = &self.channels_in {
            if cs.is_empty() {
                w.push("0".into());
            } else {
                w.push(format!("m.channel_id IN ({})", vec!["?"; cs.len()].join(",")));
                p.extend(cs.iter().map(|c| Value::Text(c.clone())));
            }
        }
        if let Some(a) = &self.author {
            w.push("m.author_id=?".into());
            p.push(Value::Text(a.clone()));
        }
        if let Some(f) = self.from {
            w.push("m.ts>=?".into());
            p.push(Value::Integer(f));
        }
        if let Some(t) = self.to {
            w.push("m.ts<?".into());
            p.push(Value::Integer(t));
        }
        if let Some(h) = self.has_attachment {
            w.push("m.has_attachment=?".into());
            p.push(Value::Integer(h as i64));
        }
        (w.join(" AND "), p)
    }
}

/// chmod 700 (data folders hold plaintext chat).
pub fn make_private_dir(dir: &Path) -> Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
pub fn make_private_file(p: &Path) -> Result<()> {
    #[cfg(unix)]
    if p.exists() {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}
