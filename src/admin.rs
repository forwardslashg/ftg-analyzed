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
}

pub async fn delete_chat(cfg: &Config, db: &Db, channel_id: &str) -> Result<DeleteReport> {
    let mut rep = DeleteReport { channel_id: channel_id.to_string(), ..Default::default() };
    // Qdrant first: if it is unreachable we stop before touching SQLite, so
    // the chat can be deleted again once Qdrant is back.
    for kind in ["messages", "windows"] {
        Qdrant::from_config(cfg, kind).delete_channel(channel_id).await?;
    }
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
    for p in paths {
        let p = std::path::Path::new(&p);
        if p.starts_with(cfg.summaries_dir()) || p.canonicalize().ok().zip(cfg.summaries_dir().canonicalize().ok()).map(|(a, b)| a.starts_with(b)).unwrap_or(false) {
            if std::fs::remove_file(p).is_ok() {
                rep.summary_files += 1;
            }
            if let Some(d) = p.parent().and_then(|l| l.parent()) {
                for sub in ["day", "week", "month"] {
                    let _ = std::fs::remove_dir(d.join(sub));
                }
                let _ = std::fs::remove_dir(d);
            }
        }
    }
    // Reclaim pages so deleted text doesn't linger in the SQLite file.
    let c = db.conn()?;
    c.execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('optimize'); PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")?;
    Ok(rep)
}
