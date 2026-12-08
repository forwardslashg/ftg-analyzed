//! Message read models used by the channel view, search and citations.

use anyhow::Result;
use rusqlite::{types::Value as SqlValue, Connection};
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Serialize)]
pub struct AuthorView {
    pub id: String,
    pub name: String,
    pub nickname: Option<String>,
    pub color: Option<String>,
    pub avatar_url: Option<String>,
    pub is_bot: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplyPreview {
    pub id: String,
    pub rowid: i64,
    pub author_name: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageView {
    pub rowid: i64,
    pub id: String,
    pub channel_id: String,
    pub channel_name: String,
    pub guild_id: String,
    pub author: AuthorView,
    pub ts: i64,
    pub ts_edited: Option<i64>,
    pub kind: Option<String>,
    pub is_pinned: bool,
    pub content: String,
    pub reply_to: Option<ReplyPreview>,
    pub reply_to_id: Option<String>,
    pub attachments: Value,
    pub embeds: Value,
    pub stickers: Value,
    pub reactions: Value,
    pub mentions: Value,
    pub inline_emojis: Value,
}

const SELECT: &str = "SELECT m.rowid, m.id, m.channel_id, COALESCE(ch.name,''), COALESCE(ch.guild_id,''),
  m.author_id, COALESCE(a.name, m.author_id), a.nickname, a.color, a.avatar_url, COALESCE(a.is_bot,0),
  m.ts, m.ts_edited, m.type, m.is_pinned, m.content, m.reply_to,
  m.attachments_json, m.embeds_json, m.stickers_json, m.reactions_json, m.mentions_json, m.inline_emojis_json,
  r.rowid, COALESCE(ra.nickname, ra.name), substr(r.content, 1, 200)
FROM messages m
LEFT JOIN channels ch ON ch.id=m.channel_id
LEFT JOIN authors a ON a.id=m.author_id
LEFT JOIN messages r ON r.id=m.reply_to AND r.channel_id=m.channel_id
LEFT JOIN authors ra ON ra.id=r.author_id";

fn j(s: Option<String>) -> Value {
    s.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Array(vec![]))
}

fn map_row(r: &rusqlite::Row) -> rusqlite::Result<MessageView> {
    let reply_rowid: Option<i64> = r.get(23)?;
    let reply_to_id: Option<String> = r.get(16)?;
    Ok(MessageView {
        rowid: r.get(0)?,
        id: r.get(1)?,
        channel_id: r.get(2)?,
        channel_name: r.get(3)?,
        guild_id: r.get(4)?,
        author: AuthorView {
            id: r.get(5)?,
            name: r.get(6)?,
            nickname: r.get(7)?,
            color: r.get(8)?,
            avatar_url: r.get(9)?,
            is_bot: r.get::<_, i64>(10)? != 0,
        },
        ts: r.get(11)?,
        ts_edited: r.get(12)?,
        kind: r.get(13)?,
        is_pinned: r.get::<_, i64>(14)? != 0,
        content: r.get(15)?,
        reply_to: match (reply_rowid, &reply_to_id) {
            (Some(rowid), Some(id)) => Some(ReplyPreview {
                id: id.clone(),
                rowid,
                author_name: r.get::<_, Option<String>>(24)?.unwrap_or_default(),
                content: r.get::<_, Option<String>>(25)?.unwrap_or_default(),
            }),
            _ => None,
        },
        reply_to_id,
        attachments: j(r.get(17)?),
        embeds: j(r.get(18)?),
        stickers: j(r.get(19)?),
        reactions: j(r.get(20)?),
        mentions: j(r.get(21)?),
        inline_emojis: j(r.get(22)?),
    })
}

pub fn query(c: &Connection, where_sql: &str, params: Vec<SqlValue>, order_limit: &str) -> Result<Vec<MessageView>> {
    let sql = format!("{SELECT} WHERE {where_sql} {order_limit}");
    let mut st = c.prepare_cached(&sql)?;
    let rows = st.query_map(rusqlite::params_from_iter(params), map_row)?;
    let mut v: Vec<MessageView> = rows.collect::<Result<_, _>>()?;
    resolve_mentions(c, &mut v)?;
    Ok(v)
}

static MENTION_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"<@(!|&)?(\d+)>|<#(\d+)>").unwrap());

static EMOJI_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"<(a?):(\w+):(\d+)>").unwrap());

fn is_empty_array(v: &Value) -> bool {
    !v.is_array() || v.as_array().map(|a| a.is_empty()).unwrap_or(true)
}

fn lookup_names(c: &Connection, sql: &str, ids: &std::collections::HashSet<String>) -> Result<std::collections::HashMap<String, String>> {
    let mut names = std::collections::HashMap::new();
    if ids.is_empty() {
        return Ok(names);
    }
    // ids come from \d+ in the content, so they are safe to inline.
    let list = ids.iter().map(|i| format!("'{i}'")).collect::<Vec<_>>().join(",");
    let mut st = c.prepare(&format!("{sql} IN ({list})"))?;
    for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (id, n) = r?;
        names.insert(id, n);
    }
    Ok(names)
}

/// Fill `mentions` for messages whose export left it empty: DiscordChatExporter
/// only lists mentions when the export was made with that option, but the
/// content still has `<@id>` / `<@!id>` / `<@&role>` / `<#channel>` tokens.
/// Each entry is `{"id", "name", "kind": "user"|"role"|"channel"}`; `name` is
/// null when unknown.
/// Also fill `inline_emojis` from `<:name:id>` / `<a:name:id>` tokens:
/// `{"id", "name", "animated", "code"}`.
fn resolve_mentions(c: &Connection, msgs: &mut [MessageView]) -> Result<()> {
    use serde_json::json;
    let mut need_m: Vec<usize> = vec![];
    let mut need_e: Vec<usize> = vec![];
    let mut user_ids: std::collections::HashSet<String> = Default::default();
    let mut chan_ids: std::collections::HashSet<String> = Default::default();
    for (i, m) in msgs.iter().enumerate() {
        if is_empty_array(&m.mentions) && (m.content.contains("<@") || m.content.contains("<#")) {
            need_m.push(i);
            for cap in MENTION_RE.captures_iter(&m.content) {
                if let Some(ch) = cap.get(3) {
                    chan_ids.insert(ch.as_str().to_string());
                } else if cap.get(1).map(|x| x.as_str()) != Some("&") {
                    user_ids.insert(cap[2].to_string());
                }
            }
        }
        if is_empty_array(&m.inline_emojis) && (m.content.contains("<:") || m.content.contains("<a:")) {
            need_e.push(i);
        }
    }
    if !need_m.is_empty() {
        let users = lookup_names(c, "SELECT id, COALESCE(NULLIF(nickname,''), name) FROM authors WHERE id", &user_ids)?;
        let chans = lookup_names(c, "SELECT id, name FROM channels WHERE id", &chan_ids)?;
        for i in need_m {
            let m = &mut msgs[i];
            let mut out = vec![];
            let mut seen = std::collections::HashSet::new();
            for cap in MENTION_RE.captures_iter(&m.content) {
                let (kind, id) = if let Some(ch) = cap.get(3) {
                    ("channel", ch.as_str().to_string())
                } else if cap.get(1).map(|x| x.as_str()) == Some("&") {
                    ("role", cap[2].to_string())
                } else {
                    ("user", cap[2].to_string())
                };
                if !seen.insert((kind, id.clone())) {
                    continue;
                }
                let name = match kind {
                    "user" => users.get(&id).cloned(),
                    "channel" => chans.get(&id).cloned(),
                    _ => None,
                };
                out.push(json!({"id": id, "name": name, "kind": kind}));
            }
            if !out.is_empty() {
                m.mentions = Value::Array(out);
            }
        }
    }
    for i in need_e {
        let m = &mut msgs[i];
        let mut out = vec![];
        let mut seen = std::collections::HashSet::new();
        for cap in EMOJI_RE.captures_iter(&m.content) {
            let id = cap[3].to_string();
            if !seen.insert(id.clone()) {
                continue;
            }
            out.push(json!({"id": id, "name": &cap[2], "animated": &cap[1] == "a", "code": &cap[0]}));
        }
        if !out.is_empty() {
            m.inline_emojis = Value::Array(out);
        }
    }
    Ok(())
}

pub fn by_rowids(c: &Connection, ids: &[i64]) -> Result<Vec<MessageView>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let list = ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    let mut v = query(c, &format!("m.rowid IN ({list})"), vec![], "")?;
    let pos: std::collections::HashMap<i64, usize> = ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    v.sort_by_key(|m| pos.get(&m.rowid).copied().unwrap_or(usize::MAX));
    Ok(v)
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct PageQuery {
    /// Messages strictly older than this (ts, rowid) cursor.
    #[serde(default, deserialize_with = "crate::db::lenient::opt_i64")]
    pub before_ts: Option<i64>,
    #[serde(default, deserialize_with = "crate::db::lenient::opt_i64")]
    pub before_rowid: Option<i64>,
    #[serde(default, deserialize_with = "crate::db::lenient::opt_i64")]
    pub after_ts: Option<i64>,
    #[serde(default, deserialize_with = "crate::db::lenient::opt_i64")]
    pub after_rowid: Option<i64>,
    /// Center the page on this message rowid.
    #[serde(default, deserialize_with = "crate::db::lenient::opt_i64")]
    pub around: Option<i64>,
    #[serde(default, deserialize_with = "crate::db::lenient::opt_i64")]
    pub limit: Option<i64>,
}

/// One page of a channel, oldest first.
pub fn channel_page(c: &Connection, channel: &str, q: &PageQuery) -> Result<Vec<MessageView>> {
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let ch = SqlValue::Text(channel.to_string());
    if let Some(around) = q.around {
        let (ts, rid): (i64, i64) = c.query_row("SELECT ts, rowid FROM messages WHERE rowid=?1", [around], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut older = query(
            c,
            "m.channel_id=? AND (m.ts<? OR (m.ts=? AND m.rowid<?))",
            vec![ch.clone(), ts.into(), ts.into(), rid.into()],
            &format!("ORDER BY m.ts DESC, m.rowid DESC LIMIT {}", limit / 2),
        )?;
        older.reverse();
        let newer = query(
            c,
            "m.channel_id=? AND (m.ts>? OR (m.ts=? AND m.rowid>=?))",
            vec![ch, ts.into(), ts.into(), rid.into()],
            &format!("ORDER BY m.ts ASC, m.rowid ASC LIMIT {}", limit - limit / 2),
        )?;
        older.extend(newer);
        return Ok(older);
    }
    if let (Some(ts), Some(rid)) = (q.after_ts, q.after_rowid) {
        return query(
            c,
            "m.channel_id=? AND (m.ts>? OR (m.ts=? AND m.rowid>?))",
            vec![ch, ts.into(), ts.into(), rid.into()],
            &format!("ORDER BY m.ts ASC, m.rowid ASC LIMIT {limit}"),
        );
    }
    let mut v = if let (Some(ts), Some(rid)) = (q.before_ts, q.before_rowid) {
        query(
            c,
            "m.channel_id=? AND (m.ts<? OR (m.ts=? AND m.rowid<?))",
            vec![ch, ts.into(), ts.into(), rid.into()],
            &format!("ORDER BY m.ts DESC, m.rowid DESC LIMIT {limit}"),
        )?
    } else {
        query(c, "m.channel_id=?", vec![ch], &format!("ORDER BY m.ts DESC, m.rowid DESC LIMIT {limit}"))?
    };
    v.reverse();
    Ok(v)
}
