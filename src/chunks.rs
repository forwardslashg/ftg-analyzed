//! Windowed chunking for embeddings.
//!
//! Most Discord messages are a handful of words, which embed poorly on their
//! own and would mean ~694k vectors. Instead, consecutive messages in one
//! channel are grouped into a window until: the gap to the next message
//! exceeds `window_gap_secs`, or the window reaches `window_max_messages` or
//! `window_max_chars`. Every message belongs to exactly one window, so every
//! message is searchable semantically, and a hit maps back to its messages.
//! Expect roughly 4-6x fewer vectors than messages.

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

use crate::config::EmbeddingCfg;

pub struct Row {
    rowid: i64,
    ts: i64,
    author_id: String,
    author: String,
    content: String,
    has_att: bool,
}

pub fn line_for(author: &str, content: &str, has_att: bool) -> String {
    let mut s = format!("{author}: {}", content.replace('\n', " "));
    if has_att {
        s.push_str(" [attachment]");
    }
    s
}

#[derive(Debug, Default, serde::Serialize)]
pub struct ChunkReport {
    pub channels_rebuilt: usize,
    pub channels_appended: usize,
    pub chunks_created: usize,
    pub stale_channels: Vec<String>,
}

/// Bring chunks up to date with messages. Returns channels whose old chunks
/// were thrown away (their Qdrant points must be deleted too).
pub fn sync_chunks(c: &mut Connection, cfg: &EmbeddingCfg) -> Result<ChunkReport> {
    let mut rep = ChunkReport::default();
    let channels: Vec<(String, String, i64, i64)> = {
        let mut st = c.prepare(
            "SELECT m.channel_id, ch.guild_id, COUNT(*), MAX(m.ts) FROM messages m JOIN channels ch ON ch.id=m.channel_id GROUP BY m.channel_id",
        )?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    for (ch, guild, count, max_ts) in channels {
        let state: Option<(i64, i64)> = c
            .query_row("SELECT msg_count,last_ts FROM chunk_state WHERE channel_id=?1", [&ch], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let (from_ts, rebuild) = match state {
            Some((n, _)) if n == count => continue,
            Some((n, last)) => {
                // Append-only if every message up to `last` is unchanged in number.
                let old: i64 = c.query_row("SELECT COUNT(*) FROM messages WHERE channel_id=?1 AND ts<=?2", params![ch, last], |r| r.get(0))?;
                if old == n { (Some(last), false) } else { (None, true) }
            }
            None => (None, false),
        };
        let tx = c.transaction()?;
        if rebuild {
            tx.execute("DELETE FROM chunks WHERE channel_id=?1", [&ch])?;
            rep.stale_channels.push(ch.clone());
            rep.channels_rebuilt += 1;
        } else if from_ts.is_some() {
            rep.channels_appended += 1;
        }
        let rows: Vec<Row> = {
            let mut st = tx.prepare(
                "SELECT m.rowid, m.ts, m.author_id, COALESCE(a.nickname, a.name, m.author_id), m.content, m.has_attachment
                 FROM messages m LEFT JOIN authors a ON a.id=m.author_id
                 WHERE m.channel_id=?1 AND m.ts>?2 ORDER BY m.ts, m.rowid",
            )?;
            let it = st.query_map(params![ch, from_ts.unwrap_or(i64::MIN)], |r| {
                Ok(Row { rowid: r.get(0)?, ts: r.get(1)?, author_id: r.get(2)?, author: r.get(3)?, content: r.get(4)?, has_att: r.get::<_, i64>(5)? != 0 })
            })?;
            it.collect::<Result<_, _>>()?
        };
        let mut win: Vec<Row> = vec![];
        let mut chars = 0usize;
        let mut n_new = 0usize;
        let flush = |tx: &rusqlite::Transaction, win: &mut Vec<Row>, n_new: &mut usize| -> Result<()> {
            if win.is_empty() {
                return Ok(());
            }
            let ids: Vec<i64> = win.iter().map(|r| r.rowid).collect();
            let mut authors: Vec<&str> = win.iter().map(|r| r.author_id.as_str()).collect();
            authors.sort();
            authors.dedup();
            let text: String = win.iter().map(|r| line_for(&r.author, &r.content, r.has_att)).collect::<Vec<_>>().join("\n");
            tx.execute(
                "INSERT INTO chunks(channel_id,guild_id,first_rowid,last_rowid,first_ts,last_ts,message_rowids,author_ids,has_attachment,text)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![
                    ch,
                    guild,
                    ids[0],
                    *ids.last().unwrap(),
                    win[0].ts,
                    win.last().unwrap().ts,
                    serde_json::to_string(&ids)?,
                    serde_json::to_string(&authors)?,
                    win.iter().any(|r| r.has_att) as i64,
                    text
                ],
            )?;
            *n_new += 1;
            win.clear();
            Ok(())
        };
        for r in rows {
            let len = r.content.len() + r.author.len() + 2;
            let gap = win.last().map(|l| (r.ts - l.ts) / 1000 > cfg.window_gap_secs).unwrap_or(false);
            if !win.is_empty() && (gap || win.len() >= cfg.window_max_messages || chars + len > cfg.window_max_chars) {
                flush(&tx, &mut win, &mut n_new)?;
                chars = 0;
            }
            chars += len;
            win.push(r);
        }
        flush(&tx, &mut win, &mut n_new)?;
        tx.execute(
            "INSERT INTO chunk_state(channel_id,msg_count,last_ts) VALUES(?1,?2,?3)
             ON CONFLICT(channel_id) DO UPDATE SET msg_count=excluded.msg_count,last_ts=excluded.last_ts",
            params![ch, count, max_ts],
        )?;
        tx.commit()?;
        rep.chunks_created += n_new;
    }
    Ok(rep)
}
