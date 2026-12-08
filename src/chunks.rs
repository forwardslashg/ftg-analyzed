//! Chunking for embeddings (chunker v2, per Beatrice's research notes).
//!
//! Two kinds of points, each in its own Qdrant collection:
//! * `message`: one point per non-system message with text or an attachment.
//!   Replies get `↩ parent-author: parent text` (cut to ~200 chars) in front,
//!   so a bare "yes!" still carries what it answered.
//! * `window`: per channel, messages are split into sessions at gaps over
//!   `window_gap_secs` (30 min); each session is cut into windows of up to
//!   `window_max_messages` (10) messages or `window_max_chars` (~400 tokens),
//!   overlapping the previous window by `window_overlap` (2) messages. A reply
//!   whose parent is outside the window gets the parent prepended.
//!
//! Every message is covered by its own point and by at least one window, so a
//! semantic hit always maps back to concrete messages.

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;

use crate::config::EmbeddingCfg;

pub const CHUNKER_VERSION: i64 = 2;

/// DiscordChatExporter message types that are real user messages.
pub fn is_user_message(kind: &str) -> bool {
    matches!(kind, "" | "Default" | "Reply" | "ThreadStarterMessage" | "ChatInputCommand" | "ContextMenuCommand")
}

#[derive(Debug, Clone)]
pub struct Row {
    pub rowid: i64,
    pub id: String,
    pub ts: i64,
    pub author_id: String,
    pub author: String,
    pub is_bot: bool,
    pub content: String,
    pub has_att: bool,
    pub has_embeds: bool,
    pub kind: String,
    pub reply_to: Option<String>,
    pub parent: Option<(String, String)>,
}

pub fn line_for(author: &str, content: &str, has_att: bool) -> String {
    let mut s = format!("{author}: {}", content.replace('\n', " "));
    if has_att {
        s.push_str(" [attachment]");
    }
    s
}

fn parent_line(p: &(String, String), max: usize) -> String {
    let t: String = p.1.replace('\n', " ").chars().take(max).collect();
    format!("↩ {}: {}", p.0, t)
}

fn cap(s: String, max: usize) -> String {
    if s.chars().count() <= max { s } else { s.chars().take(max).collect() }
}

#[derive(Debug, Default, serde::Serialize)]
pub struct ChunkReport {
    pub channels_rebuilt: usize,
    pub channels_appended: usize,
    pub chunks_created: usize,
    pub stale_channels: Vec<String>,
}

struct Chunk<'a> {
    kind: &'static str,
    rows: Vec<&'a Row>,
    text: String,
}

fn insert(tx: &rusqlite::Transaction, ch: &str, guild: &str, c: &Chunk) -> Result<()> {
    let ids: Vec<i64> = c.rows.iter().map(|r| r.rowid).collect();
    let mids: Vec<&str> = c.rows.iter().map(|r| r.id.as_str()).collect();
    let mut authors: Vec<&str> = c.rows.iter().map(|r| r.author_id.as_str()).collect();
    authors.sort();
    authors.dedup();
    let reply_to = if c.kind == "message" { c.rows[0].reply_to.clone() } else { None };
    tx.prepare_cached(
        "INSERT INTO chunks(kind,channel_id,guild_id,first_rowid,last_rowid,first_ts,last_ts,message_rowids,message_ids,author_ids,
           is_bot,reply_to,has_attachment,has_embeds,text,chunker_version)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
    )?
    .execute(params![
        c.kind,
        ch,
        guild,
        ids[0],
        *ids.last().unwrap(),
        c.rows[0].ts,
        c.rows.last().unwrap().ts,
        serde_json::to_string(&ids)?,
        serde_json::to_string(&mids)?,
        serde_json::to_string(&authors)?,
        c.rows.iter().all(|r| r.is_bot) as i64,
        reply_to,
        c.rows.iter().any(|r| r.has_att) as i64,
        c.rows.iter().any(|r| r.has_embeds) as i64,
        c.text,
        CHUNKER_VERSION
    ])?;
    Ok(())
}

/// Build message + window chunks for a run of rows (one channel, ts order).
fn build<'a>(rows: &'a [Row], cfg: &EmbeddingCfg) -> Vec<Chunk<'a>> {
    let mut out = vec![];
    let usable: Vec<&Row> = rows.iter().filter(|r| is_user_message(&r.kind) && (!r.content.trim().is_empty() || r.has_att)).collect();
    for r in &usable {
        let mut t = String::new();
        if let Some(p) = &r.parent {
            t.push_str(&parent_line(p, cfg.reply_parent_chars));
            t.push('\n');
        }
        t.push_str(&line_for(&r.author, &r.content, r.has_att));
        out.push(Chunk { kind: "message", rows: vec![*r], text: cap(t, cfg.max_text_chars) });
    }
    // Sessions.
    let mut sessions: Vec<Vec<&Row>> = vec![];
    for r in usable {
        match sessions.last_mut() {
            Some(s) if (r.ts - s.last().unwrap().ts) / 1000 <= cfg.window_gap_secs => s.push(r),
            _ => sessions.push(vec![r]),
        }
    }
    let maxm = cfg.window_max_messages.max(1);
    let overlap = cfg.window_overlap.min(maxm.saturating_sub(1));
    for s in sessions {
        let mut start = 0usize;
        while start < s.len() {
            let mut end = start;
            let mut chars = 0usize;
            while end < s.len() && end - start < maxm {
                let len = s[end].content.len() + s[end].author.len() + 2;
                if end > start && chars + len > cfg.window_max_chars {
                    break;
                }
                chars += len;
                end += 1;
            }
            let win: Vec<&Row> = s[start..end].to_vec();
            let in_win: HashSet<&str> = win.iter().map(|r| r.id.as_str()).collect();
            let mut text = String::new();
            for r in &win {
                if let (Some(pid), Some(p)) = (&r.reply_to, &r.parent) {
                    if !in_win.contains(pid.as_str()) {
                        text.push_str(&parent_line(p, cfg.reply_parent_chars));
                        text.push('\n');
                    }
                }
                text.push_str(&line_for(&r.author, &r.content, r.has_att));
                text.push('\n');
            }
            out.push(Chunk { kind: "window", rows: win, text: cap(text.trim_end().to_string(), cfg.max_text_chars) });
            if end >= s.len() {
                break;
            }
            start = (end - overlap).max(start + 1);
        }
    }
    out
}

fn load_rows(tx: &Connection, ch: &str, after_ts: Option<i64>) -> Result<Vec<Row>> {
    let mut st = tx.prepare_cached(
        "SELECT m.rowid, m.id, m.ts, m.author_id, COALESCE(a.nickname, a.name, m.author_id), COALESCE(a.is_bot,0), m.content,
                m.has_attachment, m.embeds_json IS NOT NULL, COALESCE(m.type,''), m.reply_to,
                COALESCE(pa.nickname, pa.name), p.content
         FROM messages m LEFT JOIN authors a ON a.id=m.author_id
         LEFT JOIN messages p ON p.id=m.reply_to AND p.channel_id=m.channel_id LEFT JOIN authors pa ON pa.id=p.author_id
         WHERE m.channel_id=?1 AND m.ts>?2 ORDER BY m.ts, m.rowid",
    )?;
    let it = st.query_map(params![ch, after_ts.unwrap_or(i64::MIN)], |r| {
        let pa: Option<String> = r.get(11)?;
        let pc: Option<String> = r.get(12)?;
        Ok(Row {
            rowid: r.get(0)?,
            id: r.get(1)?,
            ts: r.get(2)?,
            author_id: r.get(3)?,
            author: r.get(4)?,
            is_bot: r.get::<_, i64>(5)? != 0,
            content: r.get(6)?,
            has_att: r.get::<_, i64>(7)? != 0,
            has_embeds: r.get::<_, i64>(8)? != 0,
            kind: r.get(9)?,
            reply_to: r.get(10)?,
            parent: match (pa, pc) {
                (Some(a), Some(c)) => Some((a, c)),
                _ => None,
            },
        })
    })?;
    Ok(it.collect::<Result<_, _>>()?)
}

/// Bring chunks up to date with messages. Channels whose old chunks were
/// thrown away are returned in `stale_channels` (delete their Qdrant points).
pub fn sync_chunks(c: &mut Connection, cfg: &EmbeddingCfg) -> Result<ChunkReport> {
    let mut rep = ChunkReport::default();
    // Chunker or window settings changed: rebuild everything.
    let sig = format!("v{CHUNKER_VERSION}:{}:{}:{}:{}:{}", cfg.window_gap_secs, cfg.window_max_messages, cfg.window_max_chars, cfg.window_overlap, cfg.reply_parent_chars);
    if crate::db::meta_get(c, "chunker_sig")?.as_deref() != Some(sig.as_str()) {
        let chans: Vec<String> = c.prepare("SELECT DISTINCT channel_id FROM chunks")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        c.execute_batch("DELETE FROM chunks; DELETE FROM chunk_state;")?;
        rep.stale_channels.extend(chans);
        crate::db::meta_set(c, "chunker_sig", &sig)?;
    }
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
                // Append-only if nothing changed up to `last`.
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
        let rows = load_rows(&tx, &ch, from_ts)?;
        let chunks = build(&rows, cfg);
        for ck in &chunks {
            insert(&tx, &ch, &guild, ck)?;
        }
        rep.chunks_created += chunks.len();
        tx.execute(
            "INSERT INTO chunk_state(channel_id,msg_count,last_ts) VALUES(?1,?2,?3)
             ON CONFLICT(channel_id) DO UPDATE SET msg_count=excluded.msg_count,last_ts=excluded.last_ts",
            params![ch, count, max_ts],
        )?;
        tx.commit()?;
    }
    rep.stale_channels.sort();
    rep.stale_channels.dedup();
    Ok(rep)
}
