//! Ask history: conversations and their messages, in SQLite.

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};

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
    /// Notices shown with this answer (e.g. earlier turns left out).
    pub warnings: Vec<String>,
    /// Smart plan line.
    pub plan: Option<String>,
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
        "SELECT id, role, content, mode, provider, sources_json, steps_json, thinking, feedback, stopped, elapsed_ms, created_at, warnings_json, plan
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
                warnings: r.get::<_, Option<String>>(12)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
                plan: r.get(13)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(v)
}

/// One earlier question and its answer, with what the answer could draw on.
#[derive(Debug, Clone, Default)]
pub struct HistoryTurn {
    pub question: String,
    pub answer: String,
    /// Provider label of the answer: `local:…` or `cloud:…`.
    pub provider: String,
    /// Chats the answer could draw on: `Some(list)`, or `None` for every chat
    /// (a local run without a chat or server filter). Missing for rows saved
    /// before schema v7, which is also `None` here plus `scope_known = false`.
    pub scope: Option<Vec<String>>,
    pub scope_known: bool,
}

/// Stored scope of one answer: `Some(list)` of chat ids, or `None` for every
/// chat, and whether it is known at all. Only a JSON array of strings, or the
/// string `"all"`, is known. Anything else (NULL, malformed JSON, another
/// string, an object, a number, an array with a non-string item) is unknown,
/// so a cloud run leaves the turn out.
pub fn parse_scope(raw: Option<&str>) -> (Option<Vec<String>>, bool) {
    let Some(v) = raw.and_then(|s| serde_json::from_str::<Value>(s).ok()) else { return (None, false) };
    match v {
        Value::String(s) if s == "all" => (None, true),
        Value::Array(a) => {
            let mut ids = Vec::with_capacity(a.len());
            for x in &a {
                match x.as_str() {
                    Some(id) => ids.push(id.to_string()),
                    None => return (None, false),
                }
            }
            (Some(ids), true)
        }
        _ => (None, false),
    }
}

/// The scope to store for a new answer: the union of the run's own scope and
/// the scopes of the earlier turns that went into its prompt. If any of them
/// is every chat or unknown, the result is `"all"`.
pub fn union_scope(own: &Value, included: &[HistoryTurn]) -> Value {
    let (own_scope, own_known) = parse_scope(Some(&own.to_string()));
    let (Some(mut ids), true) = (own_scope, own_known) else { return json!("all") };
    for t in included {
        match (&t.scope, t.scope_known) {
            (Some(s), true) => ids.extend(s.iter().cloned()),
            _ => return json!("all"),
        }
    }
    ids.sort();
    ids.dedup();
    json!(ids)
}

/// (question, answer) pairs so far, for follow-up questions.
pub fn history(c: &Connection, id: i64) -> Result<Vec<HistoryTurn>> {
    let mut st = c.prepare("SELECT role, content, provider, scope_json FROM conv_messages WHERE conversation_id=?1 ORDER BY id")?;
    let rows: Vec<(String, String, Option<String>, Option<String>)> = st
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    let mut out: Vec<HistoryTurn> = vec![];
    let mut q: Option<String> = None;
    for (role, content, provider, scope) in rows {
        match role.as_str() {
            "user" => q = Some(content),
            "assistant" => {
                if let Some(q) = q.take() {
                    let (scope, scope_known) = parse_scope(scope.as_deref());
                    out.push(HistoryTurn { question: q, answer: content, provider: provider.unwrap_or_default(), scope, scope_known });
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

/// The chats a run could draw on, as stored in `scope_json`: a JSON list, or
/// `"all"`. A chat filter wins; otherwise the cloud allow-list, otherwise
/// every chat of the filtered server, otherwise every chat.
pub fn scope_of(c: &Connection, f: &crate::db::Filters) -> Result<Value> {
    if let Some(ch) = &f.channel {
        return Ok(serde_json::json!([ch]));
    }
    if let Some(list) = &f.channels_in {
        return Ok(serde_json::json!(list));
    }
    if let Some(g) = &f.guild {
        let ids: Vec<String> = c.prepare("SELECT id FROM channels WHERE guild_id=?1")?.query_map([g], |r| r.get(0))?.collect::<Result<_, _>>()?;
        return Ok(serde_json::json!(ids));
    }
    Ok(serde_json::json!("all"))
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
pub fn add_assistant(c: &Connection, conv: i64, content: &str, mode: &str, provider: &str, sources: &Value, steps: &Value, thinking: &str, stopped: bool, elapsed_ms: u64, scope: &Value, warnings: &[String], plan: Option<&str>) -> Result<i64> {
    let id = insert_assistant(c, conv, content, mode, provider, sources, steps, thinking, stopped, elapsed_ms, scope, warnings, plan)?;
    c.execute("UPDATE conversations SET updated_at=?2 WHERE id=?1", params![conv, now_ms()])?;
    Ok(id)
}

fn insert_assistant(c: &Connection, conv: i64, content: &str, mode: &str, provider: &str, sources: &Value, steps: &Value, thinking: &str, stopped: bool, elapsed_ms: u64, scope: &Value, warnings: &[String], plan: Option<&str>) -> Result<i64> {
    c.execute(
        "INSERT INTO conv_messages(conversation_id, role, content, mode, provider, sources_json, steps_json, thinking, stopped, elapsed_ms, created_at, scope_json, warnings_json, plan)
         VALUES(?1,'assistant',?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
        params![conv, content, mode, provider, sources.to_string(), steps.to_string(), thinking, stopped as i64, elapsed_ms as i64, now_ms(), scope.to_string(), serde_json::to_string(warnings).unwrap_or_else(|_| "[]".into()), plan],
    )?;
    Ok(c.last_insert_rowid())
}

/// For "regenerate": drop the last answer; returns the question it answered.
/// Regenerate: the last answered question and the id of its current answer.
/// Nothing is deleted here; the old answer stays until the new one is saved
/// (see `swap_answer`), so a failed regenerate loses nothing.
pub fn last_answered(c: &Connection, conv: i64) -> Result<Option<(String, i64)>> {
    let last: Option<(i64, String)> = c
        .query_row("SELECT id, role FROM conv_messages WHERE conversation_id=?1 ORDER BY id DESC LIMIT 1", [conv], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((aid, role)) = last else { return Ok(None) };
    if role != "assistant" {
        return Ok(None);
    }
    let q: Option<String> = c
        .query_row("SELECT content FROM conv_messages WHERE conversation_id=?1 AND role='user' AND id<?2 ORDER BY id DESC LIMIT 1", params![conv, aid], |r| r.get(0))
        .optional()?;
    Ok(q.map(|q| (q, aid)))
}

/// Replace the old answer `old_id` with a new one, in one transaction: the
/// new row takes the old row's id, so ids and their order stay as they were.
/// If the old row is gone meanwhile, the new answer is appended.
pub fn swap_answer(c: &mut Connection, conv: i64, old_id: i64, content: &str, mode: &str, provider: &str, sources: &Value, steps: &Value, thinking: &str, stopped: bool, elapsed_ms: u64, scope: &Value, warnings: &[String], plan: Option<&str>) -> Result<i64> {
    let tx = c.transaction()?;
    let n = tx.execute("DELETE FROM conv_messages WHERE id=?1 AND conversation_id=?2 AND role='assistant'", params![old_id, conv])?;
    let id = if n == 1 {
        tx.execute(
            "INSERT INTO conv_messages(id, conversation_id, role, content, mode, provider, sources_json, steps_json, thinking, stopped, elapsed_ms, created_at, scope_json, warnings_json, plan)
             VALUES(?1,?2,'assistant',?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            params![old_id, conv, content, mode, provider, sources.to_string(), steps.to_string(), thinking, stopped as i64, elapsed_ms as i64, now_ms(), scope.to_string(), serde_json::to_string(warnings).unwrap_or_else(|_| "[]".into()), plan],
        )?;
        old_id
    } else {
        insert_assistant(&tx, conv, content, mode, provider, sources, steps, thinking, stopped, elapsed_ms, scope, warnings, plan)?
    };
    tx.execute("UPDATE conversations SET updated_at=?2 WHERE id=?1", params![conv, now_ms()])?;
    tx.commit()?;
    Ok(id)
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
