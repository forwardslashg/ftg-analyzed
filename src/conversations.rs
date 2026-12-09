//! Ask history: conversations and their messages, in SQLite.

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::Value;

use crate::db::now_ms;

#[derive(Debug, Clone, Serialize)]
pub struct Conversation {
    pub id: i64,
    pub title: String,
    pub mode: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub messages: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConvMessage {
    pub id: i64,
    pub role: String,
    pub content: String,
    pub mode: Option<String>,
    pub provider: Option<String>,
    pub sources: Value,
    pub steps: Value,
    pub thinking: Option<String>,
    pub feedback: Option<i64>,
    pub stopped: bool,
    pub elapsed_ms: Option<i64>,
    pub created_at: i64,
}

pub fn title_from(q: &str) -> String {
    let t: String = q.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() > 60 {
        format!("{}…", t.chars().take(59).collect::<String>())
    } else if t.is_empty() {
        "New chat".into()
    } else {
        t
    }
}

pub fn create(c: &Connection, title: &str, mode: &str) -> Result<i64> {
    let now = now_ms();
    c.execute("INSERT INTO conversations(title, mode, created_at, updated_at) VALUES(?1,?2,?3,?3)", params![title, mode, now])?;
    Ok(c.last_insert_rowid())
}

pub fn exists(c: &Connection, id: i64) -> Result<bool> {
    Ok(c.query_row("SELECT 1 FROM conversations WHERE id=?1", [id], |_| Ok(())).optional()?.is_some())
}

pub fn list(c: &Connection) -> Result<Vec<Conversation>> {
    let mut st = c.prepare(
        "SELECT c.id, c.title, c.mode, c.created_at, c.updated_at, (SELECT COUNT(*) FROM conv_messages m WHERE m.conversation_id=c.id)
         FROM conversations c ORDER BY c.updated_at DESC, c.id DESC LIMIT 500",
    )?;
    let v = st
        .query_map([], |r| Ok(Conversation { id: r.get(0)?, title: r.get(1)?, mode: r.get(2)?, created_at: r.get(3)?, updated_at: r.get(4)?, messages: r.get(5)? }))?
        .collect::<Result<_, _>>()?;
    Ok(v)
}

pub fn messages(c: &Connection, id: i64) -> Result<Vec<ConvMessage>> {
    let mut st = c.prepare(
        "SELECT id, role, content, mode, provider, sources_json, steps_json, thinking, feedback, stopped, elapsed_ms, created_at
         FROM conv_messages WHERE conversation_id=?1 ORDER BY id",
    )?;
    let js = |s: Option<String>| s.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Array(vec![]));
    let v = st
        .query_map([id], |r| {
            Ok(ConvMessage {
                id: r.get(0)?,
                role: r.get(1)?,
                content: r.get(2)?,
                mode: r.get(3)?,
                provider: r.get(4)?,
                sources: js(r.get(5)?),
                steps: js(r.get(6)?),
                thinking: r.get(7)?,
                feedback: r.get(8)?,
                stopped: r.get::<_, i64>(9)? != 0,
                elapsed_ms: r.get(10)?,
                created_at: r.get(11)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(v)
}

/// (question, answer) pairs so far, for follow-up questions.
pub fn history(c: &Connection, id: i64) -> Result<Vec<(String, String)>> {
    let msgs = messages(c, id)?;
    let mut out = vec![];
    let mut q: Option<String> = None;
    for m in msgs {
        match m.role.as_str() {
            "user" => q = Some(m.content),
            "assistant" => {
                if let Some(q) = q.take() {
                    out.push((q, m.content));
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

pub fn add_user(c: &Connection, conv: i64, content: &str, mode: &str) -> Result<i64> {
    c.execute(
        "INSERT INTO conv_messages(conversation_id, role, content, mode, created_at) VALUES(?1,'user',?2,?3,?4)",
        params![conv, content, mode, now_ms()],
    )?;
    let id = c.last_insert_rowid();
    c.execute("UPDATE conversations SET updated_at=?2 WHERE id=?1", params![conv, now_ms()])?;
    Ok(id)
}

#[allow(clippy::too_many_arguments)]
pub fn add_assistant(c: &Connection, conv: i64, content: &str, mode: &str, provider: &str, sources: &Value, steps: &Value, thinking: &str, stopped: bool, elapsed_ms: u64) -> Result<i64> {
    c.execute(
        "INSERT INTO conv_messages(conversation_id, role, content, mode, provider, sources_json, steps_json, thinking, stopped, elapsed_ms, created_at)
         VALUES(?1,'assistant',?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![conv, content, mode, provider, sources.to_string(), steps.to_string(), thinking, stopped as i64, elapsed_ms as i64, now_ms()],
    )?;
    let id = c.last_insert_rowid();
    c.execute("UPDATE conversations SET updated_at=?2 WHERE id=?1", params![conv, now_ms()])?;
    Ok(id)
}

/// For "regenerate": drop the last answer; returns the question it answered.
pub fn pop_last_answer(c: &Connection, conv: i64) -> Result<Option<String>> {
    let last: Option<(i64, String)> = c
        .query_row("SELECT id, role FROM conv_messages WHERE conversation_id=?1 ORDER BY id DESC LIMIT 1", [conv], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    if let Some((id, role)) = last {
        if role == "assistant" {
            c.execute("DELETE FROM conv_messages WHERE id=?1", [id])?;
        }
    }
    Ok(c.query_row("SELECT content FROM conv_messages WHERE conversation_id=?1 AND role='user' ORDER BY id DESC LIMIT 1", [conv], |r| r.get(0)).optional()?)
}

pub fn rename(c: &Connection, id: i64, title: &str) -> Result<bool> {
    let t = title.trim();
    let t: String = if t.is_empty() { "New chat".into() } else { t.chars().take(120).collect() };
    Ok(c.execute("UPDATE conversations SET title=?2 WHERE id=?1", params![id, t])? > 0)
}

pub fn delete(c: &Connection, id: i64) -> Result<bool> {
    c.execute("DELETE FROM conv_messages WHERE conversation_id=?1", [id])?;
    Ok(c.execute("DELETE FROM conversations WHERE id=?1", [id])? > 0)
}

/// 1 = good, -1 = bad, 0 = clear.
pub fn feedback(c: &Connection, msg: i64, value: i64) -> Result<bool> {
    let v = if value == 0 { None } else { Some(value.signum()) };
    Ok(c.execute("UPDATE conv_messages SET feedback=?2 WHERE id=?1 AND role='assistant'", params![msg, v])? > 0)
}
