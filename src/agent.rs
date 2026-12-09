//! Ask, streamed. Fast mode: one hybrid retrieval, the chat model answers
//! with citations. Smart mode: a research loop. The model plans, then picks
//! tools step by step (hybrid search with its own rewrites and filters,
//! the day/week/month summaries, stats, the context around a message) until
//! it has enough or the step budget runs out, then answers with citations.
//!
//! Everything is reported as structured events (plan, step, thinking,
//! token, sources, done) for the UI. A `Cancel` stops the loop and closes
//! the Ollama request in flight, so the model stops generating.
//!
//! Cloud is used only through `privacy::gate`: cloud enabled, the chat(s)
//! opted in, and the request confirmed. Otherwise everything is local.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::cancel::Cancel;
use crate::citations::clamp_citations;
use crate::config::Config;
use crate::db::{Db, Filters};
use crate::llm::ollama::{ChatOpts, Ollama, StreamEv};
use crate::llm::{ChatMsg, LlmError, Provider};
use crate::messages::{channel_page, PageQuery};
use crate::privacy::gate;
use crate::rag::{fmt_ts, render, retrieve, summary_hits, AskError, Source, ANSWER_SYSTEM, NOTHING_FOUND};

#[derive(Debug, Clone, Default, Deserialize)]
pub struct StreamRequest {
    pub question: String,
    /// "fast" (default) or "smart".
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub filters: Filters,
    pub provider: Option<String>,
    #[serde(default)]
    pub confirm_cloud: bool,
    /// Continue this conversation (history is saved in SQLite).
    pub conversation_id: Option<i64>,
    /// Replace the last answer in the conversation instead of adding a question.
    #[serde(default)]
    pub regenerate: bool,
    /// Override the step budget (clamped to 1..=20).
    pub max_steps: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Step {
    pub n: usize,
    pub action: String,
    /// Human text for the UI, e.g. "Searching 'ramen' in #food".
    pub label: String,
    pub args: Value,
    #[serde(default)]
    pub thought: String,
    /// What the tool found, short.
    #[serde(default)]
    pub result: String,
    #[serde(default)]
    pub done: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Meta { mode: String, provider: String, left_machine: bool, model: String, conversation_id: Option<i64>, run_id: String },
    Plan { text: String },
    Step { step: Step },
    Thinking { text: String },
    Token { text: String },
    Sources { sources: Vec<Source> },
    Warning { text: String },
    Done { answer: String, sources: Vec<Source>, steps: Vec<Step>, elapsed_ms: u64, message_id: Option<i64>, stopped: bool },
    Error { message: String },
}

pub type Sink = tokio::sync::mpsc::UnboundedSender<Event>;

/// What a finished (or stopped) run produced.
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub answer: String,
    pub thinking: String,
    pub sources: Vec<Source>,
    pub steps: Vec<Step>,
    pub provider: String,
    pub stopped: bool,
    /// Chats this run could draw on (JSON list, or `"all"`), stored with the
    /// answer so later cloud runs know whether it may be reused as history.
    pub scope: Value,
    /// Notices sent to the UI as warning events, stored with the answer.
    pub warnings: Vec<String>,
    /// The Smart plan (first thought), stored so history shows it again.
    pub plan: Option<String>,
}

fn emit(tx: &Sink, e: Event) {
    let _ = tx.send(e);
}

/// Hooks around a local Smart run (the server pauses the summarizer so
/// the bigger model has the GPU).
pub trait GpuGuard: Send + Sync {
    fn smart_start(&self);
    fn smart_end(&self);
}
pub struct NoGuard;
impl GpuGuard for NoGuard {
    fn smart_start(&self) {}
    fn smart_end(&self) {}
}

pub const STEP_SYSTEM: &str = "You are a research agent answering a question about the user's own Discord chat history. \
You cannot see the chats; you look things up with tools, one step at a time, then answer.\n\
Tools (put the arguments in \"args\"):\n\
- search: hybrid keyword+meaning search of messages. args: query (rewrite the question into likely words people used), optional author, channel, from, to (YYYY-MM-DD), has_attachment.\n\
- summaries: read day/week/month summaries matching words. args: query, optional level (day|week|month), channel, from, to.\n\
- stats: counts. args: kind (top_posters | activity | totals), optional author, channel, from, to, bucket (day|week|month).\n\
- context: read the messages around one message. args: rowid (from a search result).\n\
- answer: you have enough to answer. args: {}.\n\
Rules: on the first step write a short plan in \"thought\". Try different wordings if a search finds nothing. Use filters when the question names a person, chat or time. \
Stop as soon as the results answer the question. Never invent results. Reply with ONLY a JSON object: {\"thought\": \"...\", \"action\": \"search|summaries|stats|context|answer\", \"args\": {...}}";

pub fn step_schema() -> Value {
    let s = json!({"type": "string"});
    json!({
        "type": "object",
        "properties": {
            "thought": s,
            "action": {"type": "string", "enum": ["search", "summaries", "stats", "context", "answer"]},
            "args": {"type": "object", "properties": {
                "query": s, "author": s, "channel": s, "from": s, "to": s, "level": s, "kind": s, "bucket": s,
                "rowid": {"type": "integer"}, "has_attachment": {"type": "boolean"}
            }}
        },
        "required": ["thought", "action", "args"]
    })
}

/// Pulls `<think>…</think>` out of a reply (cloud models put it in the text).
pub fn split_think(s: &str) -> (String, String) {
    if let (Some(a), Some(b)) = (s.find("<think>"), s.find("</think>")) {
        if b > a {
            let think = s[a + 7..b].trim().to_string();
            let rest = format!("{}{}", &s[..a], &s[b + 8..]);
            return (think, rest.trim().to_string());
        }
    }
    (String::new(), s.to_string())
}

fn parse_day(tz: crate::tz::TzSpec, s: &str, end: bool) -> Option<i64> {
    let s = s.trim();
    let d = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .ok()
        .or_else(|| chrono::NaiveDate::parse_from_str(&format!("{s}-01"), "%Y-%m-%d").ok())?;
    let d = if end {
        if s.len() == 7 {
            let (y, m) = (d.format("%Y").to_string().parse::<i32>().ok()?, d.format("%m").to_string().parse::<u32>().ok()?);
            if m == 12 { chrono::NaiveDate::from_ymd_opt(y + 1, 1, 1)? } else { chrono::NaiveDate::from_ymd_opt(y, m + 1, 1)? }
        } else {
            d.succ_opt()?
        }
    } else {
        d
    };
    let utc = d.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis();
    Some(utc - tz.offset_at(utc) * 1000)
}

/// Narrow `base` with a tool step's filters. Never widens: a chat outside
/// the allowed scope (`channels_in`, `channel`, `guild`) gives no access.
fn step_filters(db: &Db, base: &Filters, args: &Value, tz: crate::tz::TzSpec, warn: &mut Vec<String>) -> Filters {
    let mut f = base.clone();
    let c = match db.conn() {
        Ok(c) => c,
        Err(_) => return f,
    };
    if let Some(a) = args.get("author").and_then(|v| v.as_str()).map(|s| s.trim().trim_start_matches('@')).filter(|s| !s.is_empty()) {
        let id: Option<String> = c
            .query_row(
                "SELECT a.id FROM authors a JOIN messages m ON m.author_id=a.id WHERE lower(a.name)=lower(?1) OR lower(a.nickname)=lower(?1) OR a.id=?1
                 OR lower(a.name) LIKE lower(?2) OR lower(a.nickname) LIKE lower(?2) GROUP BY a.id ORDER BY (lower(a.name)=lower(?1) OR lower(a.nickname)=lower(?1)) DESC, COUNT(*) DESC LIMIT 1",
                rusqlite::params![a, format!("%{a}%")],
                |r| r.get(0),
            )
            .ok();
        match id {
            Some(id) => f.author = Some(id),
            None => warn.push(format!("no person named {a}")),
        }
    }
    if let Some(ch) = args.get("channel").and_then(|v| v.as_str()).map(|s| s.trim().trim_start_matches('#')).filter(|s| !s.is_empty()) {
        let ids: Vec<String> = c
            .prepare("SELECT id FROM channels WHERE lower(name)=lower(?1) OR id=?1 OR lower(name) LIKE lower(?2) ORDER BY lower(name)=lower(?1) DESC LIMIT 5")
            .and_then(|mut st| st.query_map(rusqlite::params![ch, format!("%{ch}%")], |r| r.get::<_, String>(0))?.collect())
            .unwrap_or_default();
        let ids: Vec<String> = ids
            .into_iter()
            .filter(|id| base.channel.as_ref().map(|b| b == id).unwrap_or(true) && base.channels_in.as_ref().map(|s| s.contains(id)).unwrap_or(true))
            .collect();
        match ids.first() {
            Some(id) if base.channel.is_none() => f.channel = Some(id.clone()),
            Some(_) => {}
            None => warn.push(format!("no chat named #{ch} in scope")),
        }
    }
    if let Some(t) = args.get("from").and_then(|v| v.as_str()).and_then(|s| parse_day(tz, s, false)) {
        f.from = Some(base.from.map(|b| b.max(t)).unwrap_or(t));
    }
    if let Some(t) = args.get("to").and_then(|v| v.as_str()).and_then(|s| parse_day(tz, s, true)) {
        f.to = Some(base.to.map(|b| b.min(t)).unwrap_or(t));
    }
    if let Some(b) = args.get("has_attachment").and_then(|v| v.as_bool()) {
        if b {
            f.has_attachment = Some(true);
        }
    }
    f
}

fn chan_name(db: &Db, id: &str) -> String {
    db.conn().ok().and_then(|c| c.query_row("SELECT name FROM channels WHERE id=?1", [id], |r| r.get::<_, String>(0)).ok()).unwrap_or_else(|| id.to_string())
}

fn label_for(db: &Db, action: &str, args: &Value, f: &Filters) -> String {
    let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("").trim();
    let mut scope = vec![];
    if let Some(ch) = &f.channel {
        scope.push(format!("in #{}", chan_name(db, ch)));
    }
    if let Some(a) = args.get("author").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        scope.push(format!("from {a}"));
    }
    if let Some(a) = args.get("from").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        scope.push(format!("after {a}"));
    }
    if let Some(a) = args.get("to").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        scope.push(format!("before {a}"));
    }
    let scope = if scope.is_empty() { String::new() } else { format!(" {}", scope.join(" ")) };
    match action {
        "search" => format!("Searching '{q}'{scope}"),
        "summaries" => format!("Reading summaries about '{q}'{scope}"),
        "stats" => format!("Counting {}{scope}", args.get("kind").and_then(|v| v.as_str()).unwrap_or("messages").replace('_', " ")),
        "context" => format!("Opening the messages around m{}", args.get("rowid").and_then(|v| v.as_i64()).unwrap_or(0)),
        "answer" => "Writing the answer".into(),
        other => format!("Unknown step '{other}'"),
    }
}

struct Ctx<'a> {
    cfg: &'a Config,
    db: &'a Db,
    tz: crate::tz::TzSpec,
    scope: Filters,
    sources: Vec<Source>,
    blocks: Vec<String>,
    used: usize,
    budget: usize,
}

impl Ctx<'_> {
    fn add(&mut self, mut s: Source, block: String) -> Option<usize> {
        // Same message window or summary already cited: reuse its number.
        if let Some(e) = self.sources.iter().find(|x| {
            (x.kind == s.kind && x.anchor_rowid.is_some() && x.anchor_rowid == s.anchor_rowid) || (s.kind == "summary" && x.kind == "summary" && x.channel_id == s.channel_id && x.level == s.level && x.period == s.period)
        }) {
            return Some(e.n);
        }
        if self.used + block.len() > self.budget {
            return None;
        }
        let n = self.sources.len() + 1;
        s.n = n;
        self.used += block.len();
        self.blocks.push(block.replacen("[#]", &format!("[{n}]"), 1));
        self.sources.push(s);
        Some(n)
    }

    /// Runs one tool and returns (text for the model, short result for the UI).
    async fn tool(&mut self, action: &str, args: &Value) -> Result<(String, String), AskError> {
        let mut warn = vec![];
        let f = step_filters(self.db, &self.scope, args, self.tz, &mut warn);
        let warn_txt = if warn.is_empty() { String::new() } else { format!("Note: {}.\n", warn.join("; ")) };
        match action {
            "search" => {
                let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                if q.is_empty() {
                    return Ok((format!("{warn_txt}search needs a query."), "no query".into()));
                }
                let r = retrieve(self.cfg, self.db, &q, &f, 6, 1, self.budget, 0).await?;
                let mut lines = vec![];
                for (s, b) in r.sources.into_iter().zip(r.blocks) {
                    let body = b.split_once('\n').map(|x| x.1.to_string()).unwrap_or_default();
                    let anchor = s.anchor_rowid.unwrap_or(0);
                    let head = format!("#{} {}", s.channel_name, fmt_ts(s.ts_from, self.tz));
                    let block = format!("[#] {head}:\n{body}");
                    if let Some(n) = self.add(s, block) {
                        lines.push(format!("[{n}] rowid={anchor} {head}:\n{body}"));
                    }
                }
                let found = lines.len();
                let text = if lines.is_empty() { format!("{warn_txt}No messages found for '{q}'.") } else { format!("{warn_txt}{}", lines.join("\n\n")) };
                Ok((text, format!("{found} matches")))
            }
            "summaries" => {
                let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                let level = args.get("level").and_then(|v| v.as_str()).filter(|l| matches!(*l, "day" | "week" | "month"));
                let hits = summary_hits(self.db, &q, &f, level, 4)?;
                let mut lines = vec![];
                for (s, content) in hits {
                    let text: String = content.chars().take(1500).collect();
                    let head = format!("Summary of #{}, {} {}", s.channel_name, s.level.clone().unwrap_or_default(), s.period.clone().unwrap_or_default());
                    if let Some(n) = self.add(s, format!("[#] {head}:\n{text}")) {
                        lines.push(format!("[{n}] {head}:\n{text}"));
                    }
                }
                let found = lines.len();
                let text = if lines.is_empty() { format!("{warn_txt}No summaries match '{q}' (the summarizer may not have reached them).") } else { format!("{warn_txt}{}", lines.join("\n\n")) };
                Ok((text, format!("{found} summaries")))
            }
            "stats" => {
                let kind = args.get("kind").and_then(|v| v.as_str()).unwrap_or("totals").to_string();
                let bucket = args.get("bucket").and_then(|v| v.as_str()).filter(|b| matches!(*b, "day" | "week" | "month")).unwrap_or("month").to_string();
                let c = self.db.conn()?;
                let st = crate::stats::compute(&c, &f, self.tz, Some(&bucket))?;
                let t = &st.totals;
                let mut out = format!(
                    "{warn_txt}Totals: {} messages, {} people, {} chats, {} attachments, first {}, last {}.",
                    t.messages,
                    t.authors,
                    t.channels,
                    t.attachments,
                    t.first_ts.map(|x| fmt_ts(x, self.tz)).unwrap_or("-".into()),
                    t.last_ts.map(|x| fmt_ts(x, self.tz)).unwrap_or("-".into())
                );
                if kind != "totals" {
                    out.push_str("\nTop posters: ");
                    out.push_str(&st.top_authors.iter().take(10).map(|a| format!("{} {} ({:.0}%)", a.name, a.messages, a.share * 100.0)).collect::<Vec<_>>().join(", "));
                }
                if kind == "activity" {
                    out.push_str(&format!("\nMessages per {bucket}: "));
                    let n = st.activity.len();
                    out.push_str(&st.activity.iter().skip(n.saturating_sub(36)).map(|a| format!("{} {}", a.label, a.count)).collect::<Vec<_>>().join(", "));
                }
                Ok((out, format!("{} messages counted", t.messages)))
            }
            "context" => {
                let Some(rowid) = args.get("rowid").and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim_start_matches('m').parse().ok()))) else {
                    return Ok(("context needs a rowid from a search result.".into(), "no rowid".into()));
                };
                let c = self.db.conn()?;
                let ch: Option<String> = c.query_row("SELECT channel_id FROM messages WHERE rowid=?1", [rowid], |r| r.get(0)).ok();
                let allowed = ch.as_ref().map(|ch| {
                    self.scope.channel.as_ref().map(|b| b == ch).unwrap_or(true) && self.scope.channels_in.as_ref().map(|s| s.contains(ch)).unwrap_or(true)
                });
                let Some(ch) = ch.filter(|_| allowed == Some(true)) else {
                    return Ok((format!("No message m{rowid} in scope."), "not found".into()));
                };
                let msgs = channel_page(&c, &ch, &PageQuery { around: Some(rowid), limit: Some(16), ..Default::default() })?;
                drop(c);
                let body = render(&msgs, self.tz);
                let name = msgs.first().map(|m| m.channel_name.clone()).unwrap_or_default();
                let head = format!("#{name} around {}", msgs.iter().find(|m| m.rowid == rowid).map(|m| fmt_ts(m.ts, self.tz)).unwrap_or_default());
                let s = Source {
                    n: 0,
                    kind: "messages".into(),
                    channel_id: ch,
                    channel_name: name,
                    ts_from: msgs.first().map(|m| m.ts).unwrap_or(0),
                    ts_to: msgs.last().map(|m| m.ts).unwrap_or(0),
                    anchor_rowid: Some(rowid),
                    message_rowids: msgs.iter().map(|m| m.rowid).collect(),
                    level: None,
                    period: None,
                    preview: msgs.iter().find(|m| m.rowid == rowid).map(|m| m.content.chars().take(200).collect()).unwrap_or_default(),
                };
                match self.add(s, format!("[#] {head}:\n{body}")) {
                    Some(n) => Ok((format!("[{n}] {head}:\n{body}"), format!("{} messages", msgs.len()))),
                    None => Ok(("Context budget is full; answer with what you have.".into(), "budget full".into())),
                }
            }
            other => Ok((format!("Unknown tool '{other}'. Use search, summaries, stats, context or answer."), "unknown tool".into())),
        }
    }
}

/// The chats a cloud run may send: the chat filter, or the opted-in list the
/// privacy gate put in `channels_in`.
fn cloud_allowed(f: &Filters) -> Vec<String> {
    match (&f.channel, &f.channels_in) {
        (Some(ch), _) => vec![ch.clone()],
        (None, Some(list)) => list.clone(),
        (None, None) => vec![],
    }
}

/// Earlier turns a cloud run may see: turns that ran on the cloud themselves,
/// or local turns whose whole scope is inside this run's allowed chats.
/// Turns with an unknown scope (saved before schema v7) or an "all chats"
/// scope are left out unless every chat is allowed.
pub fn filter_history_for_cloud(history: &[crate::conversations::HistoryTurn], f: &Filters) -> (Vec<crate::conversations::HistoryTurn>, usize) {
    let allowed = cloud_allowed(f);
    let mut kept = vec![];
    let mut dropped = 0;
    for t in history {
        // Cloud and local turns alike: only a known scope inside the allowed chats.
        let ok = t.scope_known && t.scope.as_ref().map(|s| s.iter().all(|c| allowed.contains(c))).unwrap_or(false);
        if ok {
            kept.push(t.clone());
        } else {
            dropped += 1;
        }
    }
    (kept, dropped)
}

/// How many earlier question/answer pairs go into a prompt.
pub const HISTORY_TURNS: usize = 3;

/// Longest string a model's step may carry in `thought` or any argument.
/// Bounds what is echoed back into the prompt and into tool messages.
pub const MAX_ARG_CHARS: usize = 500;

/// Truncate every string inside `v` to `max` characters (char-safe).
pub fn cap_strings(v: &mut Value, max: usize) {
    match v {
        Value::String(s) => {
            if s.chars().count() > max {
                // At most `max` characters including the ellipsis.
                *s = s.chars().take(max.saturating_sub(1)).collect::<String>() + "…";
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| cap_strings(x, max)),
        Value::Object(o) => o.values_mut().for_each(|x| cap_strings(x, max)),
        _ => {}
    }
}

fn history_block(history: &[crate::conversations::HistoryTurn]) -> String {
    if history.is_empty() {
        return String::new();
    }
    let mut o = String::from("Earlier in this conversation:\n");
    for t in history.iter().rev().take(HISTORY_TURNS).rev() {
        let (q, a) = (&t.question, &t.answer);
        o.push_str(&format!("User: {}\nAssistant: {}\n", q.chars().take(400).collect::<String>(), a.chars().take(600).collect::<String>()));
    }
    o.push('\n');
    o
}

fn scope_text(db: &Db, f: &Filters, tz: crate::tz::TzSpec) -> String {
    let mut s = vec![];
    if let Some(ch) = &f.channel {
        s.push(format!("only chat #{}", chan_name(db, ch)));
    }
    if let Some(a) = &f.author {
        s.push(format!("only author id {a}"));
    }
    if let Some(t) = f.from {
        s.push(format!("from {}", fmt_ts(t, tz)));
    }
    if let Some(t) = f.to {
        s.push(format!("until {}", fmt_ts(t, tz)));
    }
    if s.is_empty() { String::new() } else { format!("Scope set by the user: {}.\n", s.join(", ")) }
}

/// Answer text streamed to the client so far, kept outside the streaming
/// future so a Stop (which drops that future) can still return it.
pub type PartialText = std::sync::Arc<std::sync::Mutex<String>>;

fn note_partial(p: &PartialText, t: &str) {
    p.lock().unwrap().push_str(t);
}

/// Streams the final answer over `blocks`; returns (answer, thinking).
async fn stream_answer(prov: &Provider, opts: &ChatOpts, cancel: &Cancel, tx: &Sink, question: &str, history: &[crate::conversations::HistoryTurn], blocks: &[String], partial: &PartialText) -> Result<(String, String), LlmError> {
    let user = format!("{}Sources:\n\n{}\n\nQuestion: {question}", history_block(history), blocks.join("\n\n"));
    let msgs = [ChatMsg::system(ANSWER_SYSTEM), ChatMsg::user(user)];
    let tx2 = tx.clone();
    // Some (cloud) models write "<think>…</think>" into the text: route it
    // to the thinking block, not the answer.
    let mut in_think = false;
    let mut pending = String::new();
    let part2 = partial.clone();
    let mut on = move |e: StreamEv<'_>| match e {
        StreamEv::Thinking(t) => emit(&tx2, Event::Thinking { text: t.to_string() }),
        StreamEv::Content(t) => {
            pending.push_str(t);
            loop {
                if in_think {
                    if let Some(i) = pending.find("</think>") {
                        let th: String = pending.drain(..i + 8).collect();
                        let th = th.trim_end_matches("</think>");
                        if !th.is_empty() {
                            emit(&tx2, Event::Thinking { text: th.to_string() });
                        }
                        in_think = false;
                        continue;
                    }
                    if pending.len() > 16 {
                        let cut = pending.len() - 8;
                        let cut = (0..=cut).rev().find(|i| pending.is_char_boundary(*i)).unwrap_or(0);
                        let th: String = pending.drain(..cut).collect();
                        emit(&tx2, Event::Thinking { text: th });
                    }
                    break;
                }
                if let Some(i) = pending.find("<think>") {
                    let before: String = pending.drain(..i).collect();
                    if !before.trim().is_empty() {
                        note_partial(&part2, &before);
                        emit(&tx2, Event::Token { text: before });
                    }
                    pending.drain(..7);
                    in_think = true;
                    continue;
                }
                // Hold back a possible partial "<think" at the end.
                let keep = (1..7).rev().find(|k| pending.len() >= *k && pending.is_char_boundary(pending.len() - k) && "<think>".starts_with(&pending[pending.len() - k..])).unwrap_or(0);
                let cut = pending.len() - keep;
                if cut > 0 && pending.is_char_boundary(cut) {
                    let out: String = pending.drain(..cut).collect();
                    note_partial(&part2, &out);
                    emit(&tx2, Event::Token { text: out });
                }
                break;
            }
        }
    };
    let r = cancel.run(prov.chat_stream(&msgs, opts, &mut on)).await;
    drop(on);
    let out = match r {
        Ok(o) => o,
        Err(e) => return Err(e),
    };
    let (t2, content) = split_think(&out.content);
    let thinking = if out.thinking.is_empty() { t2 } else { out.thinking };
    Ok((content, thinking))
}

pub struct Run<'a> {
    pub cfg: &'a Config,
    pub db: &'a Db,
    pub cancel: Cancel,
    pub tx: Sink,
    pub guard: &'a dyn GpuGuard,
    /// Answer text streamed so far (for Stop).
    pub partial_text: PartialText,
}

impl Run<'_> {
    /// Resolve the provider through the privacy gate.
    fn provider(&self, req: &StreamRequest, filters: &mut Filters) -> Result<Provider, LlmError> {
        let c = self.db.conn().map_err(|e| LlmError::Request(e.to_string()))?;
        gate(self.cfg, &c, req.provider.as_deref(), req.confirm_cloud, filters)
    }

    pub async fn fast(&self, req: &StreamRequest, history: &[crate::conversations::HistoryTurn], filters: Filters, prov: &Provider, out: &mut Outcome) -> Result<(), AskError> {
        let k = self.cfg.ask.fast_k.clamp(1, 30);
        let step = Step { n: 1, action: "search".into(), label: label_for(self.db, "search", &json!({"query": req.question}), &filters), args: json!({"query": req.question}), thought: String::new(), result: String::new(), done: false };
        emit(&self.tx, Event::Step { step: step.clone() });
        let r = tokio::select! {
            r = retrieve(self.cfg, self.db, &req.question, &filters, k, 1, crate::rag::answer_budget(self.cfg), 4) => r?,
            _ = self.cancel.cancelled() => return Err(LlmError::Cancelled.into()),
        };
        for w in &r.warnings {
            emit(&self.tx, Event::Warning { text: w.clone() });
        }
        let step = Step { done: true, result: format!("{} sources", r.sources.len()), ..step };
        emit(&self.tx, Event::Step { step: step.clone() });
        out.steps.push(step);
        out.sources = r.sources.clone();
        emit(&self.tx, Event::Sources { sources: out.sources.clone() });
        if r.sources.is_empty() {
            out.answer = NOTHING_FOUND.into();
            emit(&self.tx, Event::Token { text: out.answer.clone() });
            return Ok(());
        }
        let opts = ChatOpts { think: Some(false), ..Default::default() };
        let (a, t) = stream_answer(prov, &opts, &self.cancel, &self.tx, &req.question, history, &r.blocks, &self.partial_text).await?;
        out.answer = clamp_citations(&a, out.sources.len());
        out.thinking = t;
        Ok(())
    }

    pub async fn smart(&self, req: &StreamRequest, history: &[crate::conversations::HistoryTurn], filters: Filters, prov: &Provider, partial: &mut Outcome) -> Result<(), AskError> {
        let cfg = self.cfg;
        let tz = crate::tz::effective_db(cfg, self.db);
        // The client may lower the budget, never raise it above the configured one.
        let cfg_steps = cfg.ask.smart_max_steps.clamp(1, 20);
        let max_steps = req.max_steps.unwrap_or(cfg_steps).clamp(1, cfg_steps);
        let local = prov.is_local();
        let opts = ChatOpts {
            model: local.then(|| cfg.ask.smart_model.clone()),
            think: Some(local && cfg.ask.smart_think),
            num_ctx: local.then_some(cfg.ask.smart_num_ctx),
            temperature: Some(0.3),
            ..Default::default()
        };
        let step_opts = ChatOpts { format: Some(step_schema()), num_predict: Some(1500), ..opts.clone() };
        let budget = ((cfg.ask.smart_num_ctx as usize) * 2).clamp(6000, 40000);
        let mut ctx = Ctx { cfg, db: self.db, tz, scope: filters.clone(), sources: vec![], blocks: vec![], used: 0, budget };
        let today = chrono::Utc::now().format("%Y-%m-%d");
        let mut msgs = vec![
            ChatMsg::system(STEP_SYSTEM),
            ChatMsg::user(format!(
                "{}{}Today is {today}. You have at most {max_steps} tool steps.\nQuestion: {}",
                history_block(history),
                scope_text(self.db, &filters, tz),
                req.question
            )),
        ];
        let mut planned = false;
        for n in 1..=max_steps {
            if !partial.thinking.trim().is_empty() {
                emit(&self.tx, Event::Thinking { text: "\n\n".into() });
            }
            let tx2 = self.tx.clone();
            let mut on = move |e: StreamEv<'_>| {
                if let StreamEv::Thinking(t) = e {
                    emit(&tx2, Event::Thinking { text: t.to_string() });
                }
            };
            let r = self.cancel.run(prov.chat_stream(&msgs, &step_opts, &mut on)).await?;
            let (t2, content) = split_think(&r.content);
            if r.thinking.is_empty() && !t2.is_empty() {
                emit(&self.tx, Event::Thinking { text: t2.clone() });
            }
            let t = if r.thinking.is_empty() { &t2 } else { &r.thinking };
            if !t.trim().is_empty() {
                if !partial.thinking.is_empty() {
                    partial.thinking.push_str("\n\n");
                }
                partial.thinking.push_str(t.trim());
            }
            let mut v = crate::summarizer::parse_lenient(&content).unwrap_or_else(|| json!({"thought": "", "action": "answer", "args": {}}));
            cap_strings(&mut v, MAX_ARG_CHARS);
            let thought = v.get("thought").and_then(|t| t.as_str()).unwrap_or("").trim().to_string();
            let action = v.get("action").and_then(|t| t.as_str()).unwrap_or("answer").trim().to_lowercase();
            let args = v.get("args").cloned().filter(|a| a.is_object()).unwrap_or(json!({}));
            if !planned && !thought.is_empty() {
                emit(&self.tx, Event::Plan { text: thought.clone() });
                partial.plan = Some(thought.clone());
                planned = true;
            }
            if action == "answer" {
                break;
            }
            let mut warn = vec![];
            let label = label_for(self.db, &action, &args, &step_filters(self.db, &filters, &args, tz, &mut warn));
            let mut step = Step { n, action: action.clone(), label, args: args.clone(), thought, result: String::new(), done: false };
            emit(&self.tx, Event::Step { step: step.clone() });
            let (text, short) = tokio::select! {
                r = ctx.tool(&action, &args) => r?,
                _ = self.cancel.cancelled() => return Err(LlmError::Cancelled.into()),
            };
            step.result = short;
            step.done = true;
            emit(&self.tx, Event::Step { step: step.clone() });
            partial.steps.push(step);
            partial.sources = ctx.sources.clone();
            msgs.push(ChatMsg { role: "assistant".into(), content: v.to_string() });
            let left = max_steps - n;
            msgs.push(ChatMsg::user(format!("Tool result (step {n}, {left} left):\n{}", text.chars().take(budget / 2).collect::<String>())));
        }
        if partial.steps.len() >= max_steps {
            emit(&self.tx, Event::Warning { text: format!("step budget of {max_steps} reached; answering with what was found") });
        }
        emit(&self.tx, Event::Sources { sources: ctx.sources.clone() });
        partial.sources = ctx.sources.clone();
        if ctx.sources.is_empty() {
            partial.answer = NOTHING_FOUND.into();
            emit(&self.tx, Event::Token { text: partial.answer.clone() });
            return Ok(());
        }
        let step = Step { n: partial.steps.len() + 1, action: "answer".into(), label: "Writing the answer".into(), args: json!({}), thought: String::new(), result: String::new(), done: false };
        emit(&self.tx, Event::Step { step: step.clone() });
        let ans_opts = ChatOpts { num_predict: Some(2000), ..opts };
        let (a, t) = stream_answer(prov, &ans_opts, &self.cancel, &self.tx, &req.question, history, &ctx.blocks, &self.partial_text).await?;
        if !t.trim().is_empty() {
            if !partial.thinking.is_empty() {
                partial.thinking.push_str("\n\n");
            }
            partial.thinking.push_str(t.trim());
        }
        partial.answer = clamp_citations(&a, ctx.sources.len());
        let step = Step { done: true, result: format!("{} sources", ctx.sources.len()), ..step };
        emit(&self.tx, Event::Step { step: step.clone() });
        partial.steps.push(step);
        Ok(())
    }

    /// Runs one question to the end (or until cancelled) and returns what
    /// was produced; the caller saves it and sends `Done`.
    pub async fn go(&self, req: &StreamRequest, history: &[crate::conversations::HistoryTurn], conv: Option<i64>, run_id: &str) -> Result<Outcome, (AskError, Outcome)> {
        let mut filters = req.filters.clone();
        let prov = self.provider(req, &mut filters).map_err(|e| (e.into(), Outcome::default()))?;
        let smart = req.mode.as_deref() == Some("smart");
        let model = match (&prov, smart) {
            (Provider::Ollama(_), true) => self.cfg.ask.smart_model.clone(),
            (Provider::Ollama(o), false) => o.chat_model.clone(),
            (Provider::Cloud(c), _) => c.model.clone(),
        };
        // The label names the model that actually answers (the smart model in Smart mode).
        let label = if smart && prov.is_local() { format!("local:{}", self.cfg.ask.smart_model) } else { prov.label() };
        emit(&self.tx, Event::Meta { mode: if smart { "smart" } else { "fast" }.into(), provider: label.clone(), left_machine: !prov.is_local(), model, conversation_id: conv, run_id: run_id.to_string() });
        let scope = crate::conversations::scope_of(&self.db.conn().map_err(|e| (AskError::from(LlmError::Request(e.to_string())), Outcome::default()))?, &filters)
            .unwrap_or(Value::Null);
        // Cloud runs: earlier turns (cloud or local) only if their stored scope
        // is known and within the chats this run may send.
        let mut warnings_out: Vec<String> = vec![];
        let (kept, dropped) = if prov.is_local() { (history.to_vec(), 0) } else { filter_history_for_cloud(history, &filters) };
        if dropped > 0 {
            let text = if dropped == 1 {
                "1 earlier turn was left out of this cloud answer: it may quote chats that are not opted in to cloud.".to_string()
            } else {
                format!("{dropped} earlier turns were left out of this cloud answer: they may quote chats that are not opted in to cloud.")
            };
            warnings_out.push(text.clone());
            emit(&self.tx, Event::Warning { text });
        }
        // The saved scope covers what this run could reach and every earlier
        // turn that went into its prompt (the last HISTORY_TURNS of the kept ones).
        let included = &kept[kept.len().saturating_sub(HISTORY_TURNS)..];
        let scope = crate::conversations::union_scope(&scope, included);
        let history = kept.as_slice();
        if !smart {
            let mut out = Outcome { provider: prov.label(), scope, warnings: warnings_out, ..Default::default() };
            return self.fast(req, history, filters, &prov, &mut out).await.map(|()| out.clone()).map_err(|e| (e, out));
        }
        let local = prov.is_local();
        if local {
            self.guard.smart_start();
            if self.cfg.ask.unload_chat_model_for_smart && self.cfg.ask.smart_model != self.cfg.ollama.chat_model {
                // 8 GB: the 4b chat/summary model and the 9b don't fit together.
                let o = Ollama::from_config(self.cfg);
                for m in [self.cfg.ollama.chat_model.clone(), self.cfg.summarizer_model()] {
                    if m != self.cfg.ask.smart_model {
                        let _ = o.unload(&m).await;
                    }
                }
            }
        }
        let mut partial = Outcome { provider: label, scope, warnings: warnings_out, ..Default::default() };
        let r = self.smart(req, history, filters, &prov, &mut partial).await;
        if local {
            self.guard.smart_end();
        }
        match r {
            Ok(()) => Ok(partial),
            Err(e) => Err((e, partial)),
        }
    }
}

pub fn is_cancel(e: &AskError) -> bool {
    matches!(e, AskError::Llm(LlmError::Cancelled))
}

/// Counts of local Smart runs in progress (the summarizer yields to them).
pub fn active(flag: &std::sync::atomic::AtomicUsize) -> bool {
    flag.load(Ordering::SeqCst) > 0
}

pub fn elapsed_ms(t: Instant) -> u64 {
    t.elapsed().as_millis() as u64
}
