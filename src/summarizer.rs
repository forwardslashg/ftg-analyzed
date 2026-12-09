//! Summarizer: hierarchical map-reduce, structured JSON, concurrent,
//! cached and restart-safe.
//!
//! * Pipeline per chat: a day is split into sessions (gaps in time), small
//!   sessions are batched into one request and big ones split; each piece is
//!   summarized (map), then merged into the day (reduce). Weeks reduce days,
//!   months reduce weeks. A day with one piece needs no reduce, a week or
//!   month with one active child reuses it, trivial days ("ok", "lol") get a
//!   deterministic summary without the model.
//! * Output is JSON (overview, topics, key events, who said what, notable
//!   quotes with message refs, tone), requested with Ollama's `format`
//!   schema, validated (refs must exist in the input, quotes are checked
//!   against the real message), with one retry and a plain-text fallback.
//!   Markdown is rendered from it for files, full-text search and RAG.
//! * Every model call is cached by sha256(prompt version + model + prompt),
//!   so unchanged data is never redone, also after a crash mid-day.
//! * Jobs and their dependencies live in SQLite (`summary_jobs`, `job_deps`);
//!   jobs left `running` by a crash go back to `pending` on start-up.
//! * `concurrency` model calls run at once (match OLLAMA_NUM_PARALLEL), across
//!   jobs and inside one day. Pause (persisted), resume, cancel (aborts the
//!   requests in flight and pauses), per-chat hold, and a queue order.
//! * Local by default. A chat is summarized by a cloud provider only when
//!   `summarizer.use_cloud`, `cloud.enabled` and that chat's opt-in are all on.

use anyhow::Result;
use chrono::{Datelike, NaiveDate};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

tokio::task_local! {
    /// Model calls made by the summary job running in this task (cache hits
    /// and model-free days don't count), so a job that did no model work can
    /// be left out of the ETA average.
    static JOB_MODEL_CALLS: std::cell::Cell<u64>;
}

tokio::task_local! {
    /// Loop escalation level of the summary job in this task: 0 = normal,
    /// 1 = changed sampling (repeat_penalty, temperature, num_predict),
    /// 2+ = also smaller input pieces.
    static JOB_ESCALATION: std::cell::Cell<i64>;
    /// Set when a model call of this job failed with the repeat-limit error.
    static JOB_REPEAT_LIMIT: std::cell::Cell<bool>;
}

pub fn job_escalation() -> i64 {
    JOB_ESCALATION.try_with(|c| c.get()).unwrap_or(0)
}

/// Ollama's loop guard: HTTP 500 "prediction aborted, token repeat limit reached".
pub fn is_repeat_limit(e: &anyhow::Error) -> bool {
    let m = format!("{e:#}").to_lowercase();
    m.contains("repeat limit") || (m.contains("prediction aborted") && m.contains("repeat"))
}

/// Escalation for a job: only what repeat-limit errors stored on it
/// (`summary_jobs.escalation`). Attempts that failed for other reasons
/// (timeouts, "model runner has unexpectedly stopped") do not escalate.
pub fn escalation_for(_attempts: i64, carried: i64) -> i64 {
    carried.max(0)
}

/// max_input_chars for this job: from escalation 2 on, divided by
/// loop_split_divisor per level (2: halved, 3: a quarter, ...), floor 1000.
fn escalated_input_chars(scfg: &crate::config::SummarizerCfg) -> usize {
    escalated_input_chars_at(scfg, job_escalation())
}

fn escalated_input_chars_at(scfg: &crate::config::SummarizerCfg, esc: i64) -> usize {
    let base = scfg.max_input_chars.max(1000);
    if esc < 2 {
        return base;
    }
    let div = scfg.loop_split_divisor.max(2) as f64;
    ((base as f64) / div.powi((esc - 1) as i32)).round().max(1000.0) as usize
}

fn escalation_desc(esc: i64, sc: &crate::config::SummarizerCfg) -> String {
    let mut d = format!(
        "repeat_penalty {}, temperature {:.2}, num_predict {}",
        sc.loop_repeat_penalty,
        (0.2 + sc.loop_temperature_boost).min(sc.loop_temperature_max),
        sc.loop_num_predict.max(64)
    );
    if esc >= 2 {
        d.push_str(&format!(", input pieces of at most {} chars (max_input_chars {})", escalated_input_chars_at(sc, esc), sc.max_input_chars));
    }
    d
}

fn note_model_call() {
    let _ = JOB_MODEL_CALLS.try_with(|c| c.set(c.get() + 1));
}

use crate::cancel::Cancel;
use crate::config::Config;
use crate::db::{now_ms, Db};
use crate::llm::ollama::{ChatOpts, Ollama};
use crate::llm::{ChatMsg, LlmError, Provider};
use crate::tz::TzSpec;

pub const WORKER: &str = "summarizer";
/// Part of every cache key: bump when prompts or the schema change.
pub const PROMPT_VERSION: &str = "sum-v2.1";
const CANCEL_KEY: &str = "summarizer.cancel_request";

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct PlanReport {
    pub day_jobs: usize,
    pub week_jobs: usize,
    pub month_jobs: usize,
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct SumStatus {
    pub running: bool,
    pub paused: bool,
    pub current: Option<String>,
    /// Jobs in flight right now ("channel level period").
    pub in_flight: Vec<String>,
    pub processed_this_run: u64,
    pub last_error: Option<String>,
    pub counts: BTreeMap<String, i64>,
}

/// Counters since start (for the UI, tests and the benchmark).
#[derive(Debug, Default)]
pub struct SumStats {
    pub llm_calls: AtomicU64,
    pub cache_hits: AtomicU64,
    pub trivial: AtomicU64,
    pub reused: AtomicU64,
    pub fallbacks: AtomicU64,
    pub retries: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct Job {
    pub id: i64,
    pub channel_id: String,
    pub level: String,
    pub period: String,
    pub start: i64,
    pub end: i64,
    /// Attempts so far, including this one (claim increments it).
    pub attempts: i64,
    /// Loop escalation carried from earlier attempts or runs (v11).
    pub escalation: i64,
}

// ---------- structured output ----------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Topic {
    pub title: String,
    #[serde(default)]
    pub detail: String,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub what: String,
    /// Message rowid the event is cited to.
    #[serde(default)]
    pub msg: Option<i64>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Person {
    pub name: String,
    #[serde(default)]
    pub said: String,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Quote {
    pub msg: i64,
    pub author: String,
    pub text: String,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SumData {
    pub overview: String,
    #[serde(default)]
    pub topics: Vec<Topic>,
    #[serde(default)]
    pub events: Vec<Event>,
    #[serde(default)]
    pub people: Vec<Person>,
    #[serde(default)]
    pub quotes: Vec<Quote>,
    #[serde(default)]
    pub tone: String,
    /// The model never returned valid JSON; `overview` holds its raw text.
    #[serde(default)]
    pub fallback: bool,
    /// Too little content to summarize; built without the model.
    #[serde(default)]
    pub trivial: bool,
    #[serde(default)]
    pub messages: usize,
}

/// JSON schema passed to Ollama's `format`.
pub fn schema() -> Value {
    let s = json!({"type": "string"});
    json!({
        "type": "object",
        "properties": {
            "overview": s,
            "topics": {"type": "array", "items": {"type": "object", "properties": {"title": s, "detail": s}, "required": ["title", "detail"]}},
            "events": {"type": "array", "items": {"type": "object", "properties": {"ref": s, "what": s}, "required": ["ref", "what"]}},
            "people": {"type": "array", "items": {"type": "object", "properties": {"name": s, "said": s}, "required": ["name", "said"]}},
            "quotes": {"type": "array", "items": {"type": "object", "properties": {"ref": s, "author": s, "text": s}, "required": ["ref", "author", "text"]}},
            "tone": s
        },
        "required": ["overview", "topics", "events", "people", "quotes", "tone"]
    })
}

const SCHEMA_HINT: &str = r#"Reply with ONLY this JSON object:
{"overview": "one sentence", "topics": [{"title": "2-5 words", "detail": "one short line"}], "events": [{"ref": "m123", "what": "what happened or was decided"}], "people": [{"name": "as written", "said": "what they mostly said or did"}], "quotes": [{"ref": "m123", "author": "name", "text": "exact words"}], "tone": "2-4 words"}"#;

const SYSTEM_MAP: &str = "You extract a summary of a Discord chat log for its owner. Every log line starts with a message ref (m123), then the time and the author. \
Rules: only what the log says; never invent people, events or refs; names exactly as written; short plain phrases; no filler like \"the conversation covered\"; skip greetings and small talk unless that is all there is. \
topics: the 1-5 real subjects. events: concrete things that happened, were planned or decided, each with the ref of the message that shows it. \
people: the most active people (max 6) and what they said or did. quotes: up to 3 short, memorable or important lines copied exactly, with their ref. tone: 2-4 words.";

const SYSTEM_REDUCE: &str = "You merge summaries of consecutive parts of one Discord chat into one summary of the whole period, for its owner. \
Rules: use only the input; keep refs (m123) exactly as given and never invent new ones; merge duplicate topics and people; keep the 3-6 most important topics, \
events in time order (max 8), people with what they mostly talked about (max 8), the best 4 quotes; one-sentence overview of the whole period; no filler.";

fn clip(s: &str, n: usize) -> String {
    let t = s.trim();
    if t.chars().count() <= n {
        t.to_string()
    } else {
        let mut o: String = t.chars().take(n.saturating_sub(1)).collect();
        o.push('…');
        o
    }
}

/// Extract the JSON object from a model reply (code fences, prose around it).
pub fn parse_lenient(raw: &str) -> Option<Value> {
    let t = raw.trim().trim_start_matches("```json").trim_start_matches("```").trim_end_matches("```").trim();
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        if v.is_object() {
            return Some(v);
        }
    }
    let (a, b) = (t.find('{')?, t.rfind('}')?);
    if b <= a {
        return None;
    }
    serde_json::from_str::<Value>(&t[a..=b]).ok().filter(|v| v.is_object())
}

fn parse_ref(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().trim_start_matches('[').trim_end_matches(']').trim_start_matches(['m', 'M', '#']).parse().ok(),
        _ => None,
    }
}

/// Messages a summary may cite: rowid -> (author, text).
pub type Allowed = HashMap<i64, (String, String)>;

fn norm(s: &str) -> String {
    s.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ").trim_matches(|c: char| c == '"' || c == '\'' || c == '“' || c == '”').to_string()
}

/// Turn a model reply into a valid `SumData`: caps every list, keeps only
/// refs that exist in `allowed`, and replaces quote text that is not in the
/// cited message with the real message text.
pub fn validate(v: &Value, allowed: &Allowed) -> SumData {
    let st = |x: Option<&Value>, n: usize| x.and_then(|s| s.as_str()).map(|s| clip(s, n)).unwrap_or_default();
    let arr = |k: &str| v.get(k).and_then(|a| a.as_array()).cloned().unwrap_or_default();
    let mut d = SumData { overview: st(v.get("overview"), 400), tone: st(v.get("tone"), 60), ..Default::default() };
    for t in arr("topics").iter().take(6) {
        let title = st(t.get("title"), 80);
        if !title.is_empty() {
            d.topics.push(Topic { title, detail: st(t.get("detail"), 240) });
        }
    }
    for e in arr("events").iter().take(8) {
        let what = st(e.get("what"), 240);
        if !what.is_empty() {
            d.events.push(Event { what, msg: parse_ref(e.get("ref").or(e.get("msg"))).filter(|r| allowed.contains_key(r)) });
        }
    }
    for p in arr("people").iter().take(8) {
        let name = st(p.get("name"), 60);
        if !name.is_empty() {
            d.people.push(Person { name, said: st(p.get("said"), 200) });
        }
    }
    for q in arr("quotes").iter() {
        if d.quotes.len() >= 4 {
            break;
        }
        let Some(r) = parse_ref(q.get("ref").or(q.get("msg"))) else { continue };
        let Some((author, real)) = allowed.get(&r) else { continue };
        if d.quotes.iter().any(|x| x.msg == r) {
            continue;
        }
        let said = st(q.get("text"), 240);
        let text = if !said.is_empty() && norm(real).contains(&norm(&said)) { said } else { clip(real, 240) };
        if text.is_empty() {
            continue;
        }
        d.quotes.push(Quote { msg: r, author: author.clone(), text });
    }
    if d.overview.is_empty() {
        d.overview = d.topics.iter().map(|t| t.title.clone()).collect::<Vec<_>>().join(", ");
    }
    d
}

/// Markdown body for files, FTS and RAG.
pub fn to_markdown(d: &SumData) -> String {
    let mut o = String::new();
    o.push_str(d.overview.trim());
    o.push('\n');
    if !d.topics.is_empty() {
        o.push_str("\n## Topics\n");
        for t in &d.topics {
            if t.detail.is_empty() { o.push_str(&format!("- **{}**\n", t.title)) } else { o.push_str(&format!("- **{}**: {}\n", t.title, t.detail)) }
        }
    }
    if !d.events.is_empty() {
        o.push_str("\n## Key events\n");
        for e in &d.events {
            match e.msg {
                Some(m) => o.push_str(&format!("- {} (m{m})\n", e.what)),
                None => o.push_str(&format!("- {}\n", e.what)),
            }
        }
    }
    if !d.people.is_empty() {
        o.push_str("\n## Who said what\n");
        for p in &d.people {
            o.push_str(&format!("- **{}**: {}\n", p.name, p.said));
        }
    }
    if !d.quotes.is_empty() {
        o.push_str("\n## Notable quotes\n");
        for q in &d.quotes {
            o.push_str(&format!("> \"{}\" — {} (m{})\n\n", q.text, q.author, q.msg));
        }
    }
    if !d.tone.is_empty() {
        o.push_str(&format!("\nTone: {}\n", d.tone));
    }
    o
}

/// Compact form of a child summary for a reduce prompt.
fn compact(d: &SumData, max: usize) -> String {
    let v = json!({
        "overview": d.overview,
        "topics": d.topics.iter().map(|t| json!({"title": t.title, "detail": t.detail})).collect::<Vec<_>>(),
        "events": d.events.iter().map(|e| json!({"ref": e.msg.map(|m| format!("m{m}")).unwrap_or_default(), "what": e.what})).collect::<Vec<_>>(),
        "people": d.people.iter().map(|p| json!({"name": p.name, "said": p.said})).collect::<Vec<_>>(),
        "quotes": d.quotes.iter().map(|q| json!({"ref": format!("m{}", q.msg), "author": q.author, "text": q.text})).collect::<Vec<_>>(),
        "tone": d.tone,
    });
    clip(&v.to_string(), max)
}

/// Which provider summarizes `channel`: local unless the summarizer cloud
/// switch, the cloud master switch and the chat's opt-in are ALL on.
pub fn provider_for(cfg: &Config, c: &Connection, channel: &str) -> Provider {
    if cfg.summarizer.use_cloud && cfg.cloud.enabled {
        let opted = crate::privacy::opted_in(c).unwrap_or_default();
        if opted.iter().any(|x| x == channel) {
            if let Ok(p) = crate::llm::resolve_provider(cfg, Some("cloud")) {
                return p;
            }
        }
    }
    Provider::Ollama(Ollama::from_config(cfg))
}

fn h(s: &str) -> String {
    hex::encode(&Sha256::digest(s.as_bytes())[..8])
}

fn upsert_job(c: &Connection, ch: &str, level: &str, period: &str, start: i64, end: i64, sig: &str) -> Result<i64> {
    Ok(c.query_row(
        "INSERT INTO summary_jobs(channel_id,level,period,period_start,period_end,status,input_sig,updated_at)
         VALUES(?1,?2,?3,?4,?5,'pending',?6,?7)
         ON CONFLICT(channel_id,level,period) DO UPDATE SET
           status=CASE WHEN summary_jobs.input_sig IS NOT excluded.input_sig THEN 'pending' ELSE summary_jobs.status END,
           attempts=CASE WHEN summary_jobs.input_sig IS NOT excluded.input_sig THEN 0 ELSE summary_jobs.attempts END,
           input_sig=excluded.input_sig
         RETURNING id",
        params![ch, level, period, start, end, sig, now_ms()],
        |r| r.get(0),
    )?)
}

/// `plan`, but refuses to mix day boundaries: if jobs exist that were planned
/// in another timezone than the effective one (e.g. config.toml was edited),
/// planning is skipped and a warning is logged until the user rebuilds the
/// summaries in Settings (or `discord-analyzer summarize --rebuild-tz`).
pub fn plan_checked(cfg: &Config, c: &mut Connection) -> Result<PlanReport> {
    let tz = crate::tz::effective(cfg, c);
    let planned = crate::settings::summaries_tz(cfg, c);
    let jobs: i64 = c.query_row("SELECT COUNT(*) FROM summary_jobs", [], |r| r.get(0))?;
    if jobs > 0 && planned != tz.name() {
        tracing::warn!("summaries were planned in {planned} but the timezone is now {}; not planning new jobs. Rebuild summaries in Settings.", tz.name());
        return Ok(PlanReport::default());
    }
    let r = plan(c, tz)?;
    crate::settings::record_summaries_tz(c, tz)?;
    Ok(r)
}

/// Create/refresh jobs for every chat. Cheap enough to run after each import.
pub fn plan(c: &mut Connection, tz: TzSpec) -> Result<PlanReport> {
    tz.register(c)?;
    let mut rep = PlanReport::default();
    let channels: Vec<String> = c.prepare("SELECT DISTINCT channel_id FROM messages")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    for ch in channels {
        let days: Vec<(String, i64, i64)> = c
            .prepare(&format!(
                "SELECT date(da_local(ts), 'unixepoch') d, COUNT(*), MAX(rowid) FROM messages WHERE channel_id=?1 GROUP BY d ORDER BY d"
            ))?
            .query_map([&ch], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        let tx = c.transaction()?;
        // week key -> (start date, [(day job id, sig)])
        let mut weeks: BTreeMap<String, (NaiveDate, Vec<(i64, String)>)> = BTreeMap::new();
        for (d, n, maxr) in &days {
            let Ok(date) = NaiveDate::parse_from_str(d, "%Y-%m-%d") else { continue };
            let sig = format!("{n}:{maxr}");
            let start = tz.midnight_ms(date);
            // DST-safe: the day ends at the next local midnight (23 or 25 h long on change days).
            let id = upsert_job(&tx, &ch, "day", d, start, tz.midnight_ms(date + chrono::Duration::days(1)), &sig)?;
            rep.day_jobs += 1;
            let iw = date.iso_week();
            let wk = format!("{}-W{:02}", iw.year(), iw.week());
            let monday = date - chrono::Duration::days(date.weekday().num_days_from_monday() as i64);
            weeks.entry(wk).or_insert((monday, vec![])).1.push((id, sig));
        }
        // month key -> (first day, [(week job id, sig)])
        let mut months: BTreeMap<String, (NaiveDate, Vec<(i64, String)>)> = BTreeMap::new();
        for (wk, (monday, kids)) in &weeks {
            let sig = h(&kids.iter().map(|k| k.1.as_str()).collect::<Vec<_>>().join(","));
            let start = tz.midnight_ms(*monday);
            let id = upsert_job(&tx, &ch, "week", wk, start, tz.midnight_ms(*monday + chrono::Duration::days(7)), &sig)?;
            rep.week_jobs += 1;
            tx.execute("DELETE FROM job_deps WHERE job_id=?1", [id])?;
            for (kid, _) in kids {
                tx.execute("INSERT OR IGNORE INTO job_deps(job_id,dep_id) VALUES(?1,?2)", [id, *kid])?;
            }
            // A week feeds every month it overlaps.
            let sunday = *monday + chrono::Duration::days(6);
            for d in [*monday, sunday] {
                let mk = format!("{:04}-{:02}", d.year(), d.month());
                let first = NaiveDate::from_ymd_opt(d.year(), d.month(), 1).unwrap();
                let e = months.entry(mk).or_insert((first, vec![]));
                if !e.1.iter().any(|x| x.0 == id) {
                    e.1.push((id, sig.clone()));
                }
            }
        }
        for (mk, (first, kids)) in &months {
            // Only months that actually have days with messages.
            if !days.iter().any(|(d, _, _)| d.starts_with(mk.as_str())) {
                continue;
            }
            let next = if first.month() == 12 {
                NaiveDate::from_ymd_opt(first.year() + 1, 1, 1).unwrap()
            } else {
                NaiveDate::from_ymd_opt(first.year(), first.month() + 1, 1).unwrap()
            };
            let sig = h(&kids.iter().map(|k| k.1.as_str()).collect::<Vec<_>>().join(","));
            let id = upsert_job(&tx, &ch, "month", mk, tz.midnight_ms(*first), tz.midnight_ms(next), &sig)?;
            rep.month_jobs += 1;
            tx.execute("DELETE FROM job_deps WHERE job_id=?1", [id])?;
            for (kid, _) in kids {
                tx.execute("INSERT OR IGNORE INTO job_deps(job_id,dep_id) VALUES(?1,?2)", [id, *kid])?;
            }
        }
        tx.commit()?;
    }
    Ok(rep)
}


/// A running job whose heartbeat is older than this is treated as abandoned
/// (its owner crashed without the pid disappearing, e.g. pid reuse).
pub const LEASE_STALE_MS: i64 = 120_000;

/// Is a process with this pid alive on this machine? Unknown platforms: yes
/// (then only the heartbeat decides).
fn pid_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    if cfg!(target_os = "linux") {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    } else {
        true
    }
}

/// Re-queues jobs left `running` by a process that is gone: no owner, owner
/// pid not alive, or heartbeat older than `LEASE_STALE_MS`. Jobs a live
/// process is still working on (a running `serve`) are left alone, so a CLI
/// `summarize` or a refused second `serve` never makes work run twice.
pub fn recover(c: &Connection) -> Result<usize> {
    let now = now_ms();
    let running: Vec<(i64, Option<i64>, Option<i64>)> = c
        .prepare("SELECT id, owner_pid, heartbeat_ms FROM summary_jobs WHERE status='running'")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let me = std::process::id() as i64;
    let mut n = 0;
    for (id, pid, hb) in running {
        let stale = hb.map(|h| now - h > LEASE_STALE_MS).unwrap_or(true);
        let owner_gone = match pid {
            Some(p) if p == me => false,
            Some(p) => !pid_alive(p),
            None => true,
        };
        if owner_gone || stale {
            n += c.execute(
                "UPDATE summary_jobs SET status='pending', owner_pid=NULL, heartbeat_ms=NULL WHERE id=?1 AND status='running'",
                [id],
            )?;
        }
    }
    Ok(n)
}

/// Refresh the lease of the running jobs this process owns.
pub fn heartbeat(c: &Connection) -> Result<usize> {
    Ok(c.execute("UPDATE summary_jobs SET heartbeat_ms=?1 WHERE status='running' AND owner_pid=?2", params![now_ms(), std::process::id() as i64])?)
}

/// Next runnable job: dependencies done, chat not held; queued chats first in
/// queue order, then everything else; oldest periods first within a chat.
pub fn claim(c: &Connection, max_attempts: i64) -> Result<Option<Job>> {
    Ok(c.query_row(
        "UPDATE summary_jobs SET status='running', attempts=attempts+1, started_at=?1, updated_at=?1, owner_pid=?3, heartbeat_ms=?1 WHERE id = (
           SELECT s.id FROM summary_jobs s LEFT JOIN summary_queue q ON q.channel_id=s.channel_id
           WHERE s.status='pending' AND COALESCE(q.held,0)=0 AND NOT EXISTS (
             SELECT 1 FROM job_deps d JOIN summary_jobs j ON j.id=d.dep_id
             WHERE d.job_id=s.id AND NOT (j.status='done' OR (j.status='error' AND j.attempts>=?2)))
           ORDER BY (q.position IS NULL), q.position, s.period_end, CASE s.level WHEN 'day' THEN 0 WHEN 'week' THEN 1 ELSE 2 END, s.id LIMIT 1)
         RETURNING id, channel_id, level, period, period_start, period_end, attempts, escalation",
        params![now_ms(), max_attempts, std::process::id() as i64],
        |r| Ok(Job { id: r.get(0)?, channel_id: r.get(1)?, level: r.get(2)?, period: r.get(3)?, start: r.get(4)?, end: r.get(5)?, attempts: r.get(6)?, escalation: r.get(7)? }),
    )
    .optional()?)
}

pub fn is_paused(c: &Connection) -> Result<bool> {
    Ok(c.query_row("SELECT paused FROM worker_state WHERE name=?1", [WORKER], |r| r.get::<_, i64>(0))
        .optional()?
        .unwrap_or(0)
        != 0)
}
pub fn set_paused(c: &Connection, paused: bool) -> Result<()> {
    c.execute(
        "INSERT INTO worker_state(name,paused,updated_at) VALUES(?1,?2,?3) ON CONFLICT(name) DO UPDATE SET paused=excluded.paused, updated_at=excluded.updated_at",
        params![WORKER, paused as i64, now_ms()],
    )?;
    Ok(())
}

pub const CANCELLED_KEY: &str = "summarizer.cancelled";

/// Was the last stop a Cancel (shown as "Cancelled" rather than "Paused")?
pub fn is_cancelled(c: &Connection) -> Result<bool> {
    Ok(crate::db::meta_get(c, CANCELLED_KEY)?.as_deref() == Some("1"))
}

pub fn set_cancelled(c: &Connection, v: bool) -> Result<()> {
    crate::db::meta_set(c, CANCELLED_KEY, if v { "1" } else { "0" })
}

/// Ask whichever process runs the summarizer (serve or the CLI) to cancel
/// the requests in flight now; it also pauses, so nothing restarts.
pub fn request_cancel(c: &Connection) -> Result<()> {
    set_paused(c, true)?;
    set_cancelled(c, true)?;
    crate::db::meta_set(c, CANCEL_KEY, &now_ms().to_string())
}
fn take_cancel_request(c: &Connection) -> Result<bool> {
    let n = c.execute("DELETE FROM meta WHERE key=?1", [CANCEL_KEY])?;
    Ok(n > 0)
}

pub fn counts(c: &Connection) -> Result<BTreeMap<String, i64>> {
    let mut m = BTreeMap::new();
    let mut st = c.prepare("SELECT level || ':' || status, COUNT(*) FROM summary_jobs GROUP BY 1")?;
    for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
        let (k, v) = r?;
        m.insert(k, v);
    }
    Ok(m)
}

// ---------- queue ----------

#[derive(Debug, Clone, Serialize)]
pub struct QueueRow {
    pub channel_id: String,
    pub channel_name: String,
    pub guild_name: String,
    pub position: Option<i64>,
    pub held: bool,
    pub total: i64,
    pub done: i64,
    pub pending: i64,
    pub running: i64,
    pub errors: i64,
    pub eta_secs: Option<i64>,
}

/// Average seconds per job over recent finished ones (model work only).
pub fn avg_job_secs(c: &Connection) -> Result<Option<f64>> {
    Ok(c.query_row(
        "SELECT AVG(duration_ms) FROM (SELECT duration_ms FROM summary_jobs WHERE status='done' AND duration_ms IS NOT NULL ORDER BY updated_at DESC LIMIT 200)",
        [],
        |r| r.get::<_, Option<f64>>(0),
    )?
    .map(|ms| ms / 1000.0))
}

/// Every chat with summary jobs, in the order the worker takes them, with
/// progress and an ETA (remaining jobs x recent average / concurrency,
/// counting the chats ahead of it).
pub fn queue(c: &Connection, concurrency: usize) -> Result<Vec<QueueRow>> {
    let mut st = c.prepare(
        "SELECT j.channel_id, COALESCE(ch.name, j.channel_id), COALESCE(g.name, ''), q.position, COALESCE(q.held,0),
                COUNT(*), SUM(j.status='done'), SUM(j.status='pending'), SUM(j.status='running'), SUM(j.status='error'), MAX(ch_last.last)
         FROM summary_jobs j LEFT JOIN channels ch ON ch.id=j.channel_id LEFT JOIN guilds g ON g.id=ch.guild_id
         LEFT JOIN summary_queue q ON q.channel_id=j.channel_id
         LEFT JOIN (SELECT channel_id, MAX(period_end) last FROM summary_jobs GROUP BY channel_id) ch_last ON ch_last.channel_id=j.channel_id
         GROUP BY j.channel_id
         ORDER BY (q.position IS NULL), q.position, MIN(CASE WHEN j.status IN ('pending','running') THEN j.period_end END), j.channel_id",
    )?;
    let mut rows: Vec<QueueRow> = st
        .query_map([], |r| {
            Ok(QueueRow {
                channel_id: r.get(0)?,
                channel_name: r.get(1)?,
                guild_name: r.get(2)?,
                position: r.get(3)?,
                held: r.get::<_, i64>(4)? != 0,
                total: r.get(5)?,
                done: r.get(6)?,
                pending: r.get(7)?,
                running: r.get(8)?,
                errors: r.get(9)?,
                eta_secs: None,
            })
        })?
        .collect::<Result<_, _>>()?;
    if let Some(avg) = avg_job_secs(c)? {
        let conc = concurrency.max(1) as f64;
        let mut ahead = 0.0;
        for r in rows.iter_mut() {
            if r.held {
                continue;
            }
            let left = (r.pending + r.running) as f64;
            if left > 0.0 {
                ahead += left;
                r.eta_secs = Some((ahead * avg / conc).ceil() as i64);
            }
        }
    }
    Ok(rows)
}

/// "Summarize every chat": every chat with jobs joins the queue (chats
/// already queued keep their place; new ones go after, most recent activity
/// first), nothing is held, and the worker is resumed.
pub fn queue_all(c: &Connection) -> Result<usize> {
    let max: i64 = c.query_row("SELECT COALESCE(MAX(position), -1) FROM summary_queue", [], |r| r.get(0))?;
    let chans: Vec<String> = c
        .prepare(
            "SELECT j.channel_id FROM summary_jobs j WHERE j.channel_id NOT IN (SELECT channel_id FROM summary_queue)
             GROUP BY j.channel_id
             ORDER BY (SELECT MAX(m.ts) FROM messages m WHERE m.channel_id=j.channel_id) DESC, MAX(j.period_end) DESC, j.channel_id",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for (i, ch) in chans.iter().enumerate() {
        c.execute("INSERT INTO summary_queue(channel_id, position, held, added_at) VALUES(?1,?2,0,?3)", params![ch, max + 1 + i as i64, now_ms()])?;
    }
    c.execute("UPDATE summary_queue SET held=0", [])?;
    set_paused(c, false)?;
    set_cancelled(c, false)?;
    Ok(chans.len())
}

/// Put the given chats first, in this order; the rest keep their relative order after them.
pub fn queue_order(c: &Connection, first: &[String]) -> Result<()> {
    let current: Vec<String> = queue(c, 1)?.into_iter().map(|r| r.channel_id).collect();
    let mut order: Vec<String> = first.iter().filter(|x| current.contains(x)).cloned().collect();
    for ch in current {
        if !order.contains(&ch) {
            order.push(ch);
        }
    }
    let tx = c.unchecked_transaction()?;
    for (i, ch) in order.iter().enumerate() {
        tx.execute(
            "INSERT INTO summary_queue(channel_id, position, held, added_at) VALUES(?1,?2,0,?3)
             ON CONFLICT(channel_id) DO UPDATE SET position=excluded.position",
            params![ch, i as i64, now_ms()],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Hold (skip) or release one chat.
pub fn set_held(c: &Connection, channel: &str, held: bool) -> Result<()> {
    let max: i64 = c.query_row("SELECT COALESCE(MAX(position), -1) FROM summary_queue", [], |r| r.get(0))?;
    c.execute(
        "INSERT INTO summary_queue(channel_id, position, held, added_at) VALUES(?1,?2,?3,?4)
         ON CONFLICT(channel_id) DO UPDATE SET held=excluded.held",
        params![channel, max + 1, held as i64, now_ms()],
    )?;
    Ok(())
}

/// Re-queue finished jobs whose summary is in the old Markdown-only format
/// (no structured data), so they are regenerated with the new pipeline.
/// "Retry failed": jobs that ended in `error` go back to `pending` with
/// attempts reset to 0. A loop escalation stored on the job is kept, so the
/// retries start with the escalated settings. Only `error` rows are touched:
/// `running` jobs (possibly owned by a live serve) are left alone.
pub fn retry_failed(c: &Connection) -> Result<usize> {
    Ok(c.execute(
        "UPDATE summary_jobs SET status='pending', attempts=0, owner_pid=NULL, heartbeat_ms=NULL, updated_at=?1 WHERE status='error'",
        [now_ms()],
    )?)
}

pub fn upgrade_old(c: &Connection) -> Result<usize> {
    Ok(c.execute(
        "UPDATE summary_jobs SET status='pending', attempts=0 WHERE status='done' AND EXISTS (
           SELECT 1 FROM summaries s WHERE s.channel_id=summary_jobs.channel_id AND s.level=summary_jobs.level AND s.period=summary_jobs.period AND s.data_json IS NULL)",
        [],
    )?)
}

pub(crate) fn slug(s: &str) -> String {
    let s: String = s.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() { "chat".into() } else { s.chars().take(60).collect() }
}

struct Line {
    rowid: i64,
    ts: i64,
    author: String,
    content: String,
    att: bool,
}

/// Days with nothing to summarize: very few, very short messages.
fn is_trivial(lines: &[Line], cfg: &crate::config::SummarizerCfg) -> bool {
    let chars: usize = lines.iter().map(|l| l.content.trim().chars().count()).sum();
    lines.len() <= cfg.trivial_max_messages && chars < cfg.trivial_max_chars
}

#[derive(Clone)]
pub struct Summarizer {
    pub cfg: Config,
    pub db: Db,
    pub status: Arc<Mutex<SumStatus>>,
    /// Stop after the jobs in flight (Ctrl-C, shutdown).
    pub stop: Arc<AtomicBool>,
    pub embedding_active: Arc<AtomicBool>,
    /// Local Smart Ask runs in progress; the summarizer yields to them.
    pub smart_active: Arc<std::sync::atomic::AtomicUsize>,
    pub stats: Arc<SumStats>,
    cancel: Arc<Mutex<Cancel>>,
    slots: Arc<Mutex<Option<(usize, Arc<tokio::sync::Semaphore>)>>>,
}

impl Summarizer {
    pub fn new(cfg: Config, db: Db, embedding_active: Arc<AtomicBool>) -> Self {
        Self {
            cfg,
            db,
            status: Default::default(),
            stop: Default::default(),
            embedding_active,
            smart_active: Default::default(),
            stats: Default::default(),
            cancel: Default::default(),
            slots: Default::default(),
        }
    }

    /// Config with the user's Settings overrides (chat model, ...).
    fn cfg_now(&self) -> Config {
        match self.db.conn() {
            Ok(c) => crate::settings::effective(&self.cfg, &c),
            Err(_) => self.cfg.clone(),
        }
    }

    fn concurrency(&self) -> usize {
        self.cfg.summarizer.concurrency.clamp(1, 8)
    }

    /// One semaphore of `concurrency` permits shared by every model call.
    fn slots(&self) -> Arc<tokio::sync::Semaphore> {
        let n = self.concurrency();
        let mut g = self.slots.lock().unwrap();
        match &*g {
            Some((k, s)) if *k == n => s.clone(),
            _ => {
                let s = Arc::new(tokio::sync::Semaphore::new(n));
                *g = Some((n, s.clone()));
                s
            }
        }
    }

    /// Cancel the model requests in flight now (they are closed, so Ollama
    /// stops) and pause. Interrupted jobs go back to pending; finished
    /// pieces stay cached.
    pub fn cancel_now(&self) -> Result<()> {
        let c = self.db.conn()?;
        set_paused(&c, true)?;
        set_cancelled(&c, true)?;
        self.cancel.lock().unwrap().cancel();
        Ok(())
    }

    /// Abort the requests in flight without pausing (Ctrl-C on the CLI:
    /// the next run continues where this one stopped).
    pub fn cancel_in_flight(&self) {
        self.cancel.lock().unwrap().cancel();
    }

    fn current_cancel(&self) -> Cancel {
        self.cancel.lock().unwrap().clone()
    }

    fn cache_key(model: &str, system: &str, user: &str) -> String {
        let mut h = Sha256::new();
        for p in [PROMPT_VERSION, model, system, user] {
            h.update(p.as_bytes());
            h.update([0u8]);
        }
        hex::encode(h.finalize())
    }

    /// One structured model call, through the cache, a concurrency slot and
    /// the cancel token; validated; one retry on invalid JSON, then a
    /// plain-text fallback.
    async fn llm_json(&self, prov: &Provider, system: &str, user: String, allowed: &Allowed) -> Result<SumData> {
        let cfg = self.cfg_now();
        let model = match prov {
            Provider::Ollama(_) => cfg.summarizer_model(),
            Provider::Cloud(c) => format!("cloud:{}:{}", c.name, c.model),
        };
        let key = Self::cache_key(&model, system, &user);
        if let Some(j) = self.db.conn()?.query_row("SELECT data_json FROM summary_cache WHERE key=?1", [&key], |r| r.get::<_, String>(0)).optional()? {
            if let Ok(d) = serde_json::from_str::<SumData>(&j) {
                self.stats.cache_hits.fetch_add(1, Ordering::SeqCst);
                return Ok(d);
            }
        }
        let cancel = self.current_cancel();
        let slots = self.slots();
        let _permit = tokio::select! {
            p = slots.acquire_owned() => p.map_err(|e| anyhow::anyhow!("{e}"))?,
            _ = cancel.cancelled() => return Err(LlmError::Cancelled.into()),
        };
        let esc = job_escalation();
        let mut opts = ChatOpts {
            model: Some(cfg.summarizer_model()),
            format: Some(schema()),
            think: Some(false),
            temperature: Some(0.2),
            // Always capped, so a looping model can't generate forever.
            num_predict: Some(cfg.summarizer.max_output_tokens),
            ..Default::default()
        };
        if esc >= 1 {
            let sc = &cfg.summarizer;
            opts.repeat_penalty = Some(sc.loop_repeat_penalty);
            opts.temperature = Some((0.2 + sc.loop_temperature_boost).min(sc.loop_temperature_max));
            opts.num_predict = Some(sc.loop_num_predict.max(64));
        }
        let mut msgs = vec![ChatMsg::system(format!("{system}\n\n{SCHEMA_HINT}")), ChatMsg::user(user)];
        let mut last_raw = String::new();
        for attempt in 0..2 {
            if attempt == 1 {
                self.stats.retries.fetch_add(1, Ordering::SeqCst);
                msgs.push(ChatMsg { role: "assistant".into(), content: last_raw.clone() });
                msgs.push(ChatMsg::user("That was not valid JSON. Reply with only the JSON object, nothing else."));
            }
            self.stats.llm_calls.fetch_add(1, Ordering::SeqCst);
            note_model_call();
            let out = match cancel.run(prov.chat_with(&msgs, &opts)).await {
                Ok(o) => o,
                Err(e) => {
                    let e = anyhow::Error::new(e);
                    if is_repeat_limit(&e) {
                        let _ = JOB_REPEAT_LIMIT.try_with(|c| c.set(true));
                    }
                    return Err(e);
                }
            };
            last_raw = out.content;
            if let Some(v) = parse_lenient(&last_raw) {
                let d = validate(&v, allowed);
                if !d.overview.is_empty() || !d.topics.is_empty() {
                    if let Ok(j) = serde_json::to_string(&d) {
                        self.db.conn()?.execute(
                            "INSERT OR REPLACE INTO summary_cache(key, data_json, model, created_at) VALUES(?1,?2,?3,?4)",
                            params![key, j, model, now_ms()],
                        )?;
                    }
                    return Ok(d);
                }
            }
        }
        self.stats.fallbacks.fetch_add(1, Ordering::SeqCst);
        Ok(SumData { overview: clip(&last_raw, 1500), fallback: true, ..Default::default() })
    }

    fn load_day(&self, job: &Job) -> Result<Vec<Line>> {
        let c = self.db.conn()?;
        let mut st = c.prepare(
            "SELECT m.rowid, m.ts, COALESCE(a.nickname,a.name,m.author_id), m.content, m.has_attachment FROM messages m
             LEFT JOIN authors a ON a.id=m.author_id WHERE m.channel_id=?1 AND m.ts>=?2 AND m.ts<?3 ORDER BY m.ts, m.rowid",
        )?;
        let rows = st.query_map(params![job.channel_id, job.start, job.end], |r| {
            Ok(Line { rowid: r.get(0)?, ts: r.get(1)?, author: r.get(2)?, content: r.get(3)?, att: r.get::<_, i64>(4)? != 0 })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    async fn summarize_day(&self, job: &Job, chname: &str, prov: &Provider) -> Result<SumData> {
        let lines = self.load_day(job)?;
        let n = lines.len();
        let scfg = &self.cfg.summarizer;
        if lines.is_empty() || is_trivial(&lines, scfg) {
            self.stats.trivial.fetch_add(1, Ordering::SeqCst);
            let mut people: Vec<Person> = vec![];
            for l in &lines {
                if !people.iter().any(|p| p.name == l.author) {
                    people.push(Person { name: l.author.clone(), said: String::new() });
                }
            }
            let words: Vec<String> = lines.iter().map(|l| l.content.trim().to_string()).filter(|t| !t.is_empty()).collect();
            return Ok(SumData {
                overview: if words.is_empty() { format!("{n} messages without text") } else { format!("Only short messages: {}", clip(&words.join(" · "), 160)) },
                people,
                trivial: true,
                messages: n,
                ..Default::default()
            });
        }
        let tz = crate::tz::effective_db(&self.cfg, &self.db);
        let fmt = |ts: i64| chrono::DateTime::from_timestamp_millis(ts + tz.offset_at(ts) * 1000).map(|d| d.format("%H:%M").to_string()).unwrap_or_default();
        let allowed: Allowed = lines.iter().map(|l| (l.rowid, (l.author.clone(), l.content.clone()))).collect();
        // Sessions by gaps in time.
        let gap = scfg.session_gap_secs.max(60) * 1000;
        let mut sessions: Vec<Vec<&Line>> = vec![];
        for l in &lines {
            match sessions.last_mut() {
                Some(s) if l.ts - s.last().unwrap().ts <= gap => s.push(l),
                _ => sessions.push(vec![l]),
            }
        }
        // Pieces: small sessions batched together, big ones split, each under max_input_chars.
        let max = escalated_input_chars(scfg);
        let mut pieces: Vec<(String, String)> = vec![]; // (label, log)
        let mut cur = String::new();
        let mut cur_from: Option<i64> = None;
        let mut cur_to = 0i64;
        let flush = |pieces: &mut Vec<(String, String)>, cur: &mut String, from: &mut Option<i64>, to: i64| {
            if !cur.is_empty() {
                pieces.push((format!("{}–{}", fmt(from.unwrap_or(to)), fmt(to)), std::mem::take(cur)));
            }
            *from = None;
        };
        for s in &sessions {
            if !cur.is_empty() {
                cur.push_str("---\n");
            }
            for l in s {
                let mut t = format!("m{} {} {}: {}", l.rowid, fmt(l.ts), l.author, l.content.replace('\n', " / "));
                if l.att {
                    t.push_str(" [attachment]");
                }
                let t = clip(&t, max / 2);
                if cur.len() + t.len() + 1 > max {
                    flush(&mut pieces, &mut cur, &mut cur_from, cur_to);
                }
                if cur_from.is_none() {
                    cur_from = Some(l.ts);
                }
                cur_to = l.ts;
                cur.push_str(&t);
                cur.push('\n');
            }
            if cur.len() >= scfg.batch_min_chars {
                flush(&mut pieces, &mut cur, &mut cur_from, cur_to);
            }
        }
        flush(&mut pieces, &mut cur, &mut cur_from, cur_to);
        let total = pieces.len();
        let futs = pieces.iter().enumerate().map(|(i, (label, log))| {
            let user = if total == 1 {
                format!("Chat: #{chname}\nDay: {}\n\nLog:\n{log}\nSummarize this day.", job.period)
            } else {
                format!("Chat: #{chname}\nDay: {}, part {}/{total} ({label})\n\nLog:\n{log}\nSummarize this part.", job.period, i + 1)
            };
            self.llm_json(prov, SYSTEM_MAP, user, &allowed)
        });
        let parts: Vec<SumData> = futures_util::future::join_all(futs).await.into_iter().collect::<Result<_>>()?;
        let mut d = if parts.len() == 1 {
            parts.into_iter().next().unwrap()
        } else {
            let per = (max / parts.len()).max(600);
            let body = parts.iter().zip(&pieces).map(|(p, (label, _))| format!("### part {label}\n{}", compact(p, per))).collect::<Vec<_>>().join("\n\n");
            let user = format!("Chat: #{chname}\nDay: {}\n\nSummaries of each part of the day, in order:\n\n{body}\n\nMerge them into one summary of the day.", job.period);
            self.llm_json(prov, SYSTEM_REDUCE, user, &allowed).await?
        };
        d.messages = n;
        Ok(d)
    }

    async fn summarize_rollup(&self, job: &Job, chname: &str, child: &str, prov: &Provider) -> Result<(SumData, usize)> {
        let kids: Vec<(String, String, Option<String>)> = {
            let c = self.db.conn()?;
            let mut st = c.prepare(
                "SELECT period, content, data_json FROM summaries WHERE channel_id=?1 AND level=?2 AND period_start<?4 AND period_end>?3 ORDER BY period_start",
            )?;
            st.query_map(params![job.channel_id, child, job.start, job.end], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?
        };
        if kids.is_empty() {
            return Ok((SumData { overview: "_No messages summarized for this period._".into(), trivial: true, ..Default::default() }, 0));
        }
        let datas: Vec<(String, Option<SumData>, String)> =
            kids.iter().map(|(p, md, j)| (p.clone(), j.as_deref().and_then(|j| serde_json::from_str::<SumData>(j).ok()), md.clone())).collect();
        let messages: usize = datas.iter().filter_map(|(_, d, _)| d.as_ref().map(|d| d.messages)).sum();
        let active: Vec<&(String, Option<SumData>, String)> = datas.iter().filter(|(_, d, _)| !d.as_ref().map(|d| d.trivial).unwrap_or(false)).collect();
        if active.is_empty() {
            self.stats.trivial.fetch_add(1, Ordering::SeqCst);
            let mut people: Vec<Person> = vec![];
            for (_, d, _) in &datas {
                for p in d.as_ref().map(|d| d.people.clone()).unwrap_or_default() {
                    if !people.iter().any(|x| x.name == p.name) {
                        people.push(p);
                    }
                }
            }
            return Ok((SumData { overview: "Only short messages in this period".into(), people, trivial: true, messages, ..Default::default() }, kids.len()));
        }
        if active.len() == 1 {
            if let Some(d) = &active[0].1 {
                // One active child: its summary is this period's summary.
                self.stats.reused.fetch_add(1, Ordering::SeqCst);
                let mut d = d.clone();
                d.messages = messages;
                return Ok((d, kids.len()));
            }
        }
        let max = escalated_input_chars(&self.cfg.summarizer);
        let per = (max / active.len()).max(500);
        let mut allowed: Allowed = HashMap::new();
        for (_, d, _) in &datas {
            if let Some(d) = d {
                for q in &d.quotes {
                    allowed.insert(q.msg, (q.author.clone(), q.text.clone()));
                }
                for e in &d.events {
                    if let Some(m) = e.msg {
                        allowed.entry(m).or_insert((String::new(), e.what.clone()));
                    }
                }
            }
        }
        let body: String = active
            .iter()
            .map(|(p, d, md)| match d {
                Some(d) => format!("### {child} {p}\n{}", compact(d, per)),
                None => format!("### {child} {p}\n{}", clip(md, per)),
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let what = if job.level == "week" { "week" } else { "month" };
        let user = format!("Chat: #{chname}\n{what}: {}\n\nSummaries of each {child} in this {what}, in order:\n\n{body}\n\nMerge them into one summary of the whole {what}: main threads, how they developed, key moments and people.", job.period);
        let mut d = self.llm_json(prov, SYSTEM_REDUCE, user, &allowed).await?;
        d.messages = messages;
        Ok((d, kids.len()))
    }

    pub fn summary_path(&self, guild: &str, chname: &str, ch: &str, level: &str, period: &str) -> PathBuf {
        self.cfg
            .summaries_dir()
            .join(slug(guild))
            .join(format!("{}-{}", slug(chname), slug(ch)))
            .join(level)
            .join(format!("{}.md", slug(period)))
    }

    pub async fn run_job(&self, job: &Job) -> Result<()> {
        let t0 = std::time::Instant::now();
        let (chname, guild): (String, String) = {
            let c = self.db.conn()?;
            c.query_row(
                "SELECT ch.name, COALESCE(g.name, ch.guild_id) FROM channels ch LEFT JOIN guilds g ON g.id=ch.guild_id WHERE ch.id=?1",
                [&job.channel_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or_else(|| (job.channel_id.clone(), "unknown".into()))
        };
        let cfg = self.cfg_now();
        let prov = provider_for(&cfg, &self.db.conn()?, &job.channel_id);
        let (data, n) = match job.level.as_str() {
            "day" => {
                let d = self.summarize_day(job, &chname, &prov).await?;
                let n = d.messages;
                (d, n)
            }
            "week" => self.summarize_rollup(job, &chname, "day", &prov).await?,
            _ => self.summarize_rollup(job, &chname, "week", &prov).await?,
        };
        let model = match &prov {
            Provider::Ollama(_) => cfg.summarizer_model(),
            Provider::Cloud(c) => format!("cloud:{}:{}", c.name, c.model),
        };
        let unit = if job.level == "day" { "messages" } else if job.level == "week" { "daily summaries" } else { "weekly summaries" };
        let md = format!(
            "# #{chname} — {} ({})\n\n_{guild} · {n} {unit} · model `{model}` · generated {}_\n\n{}\n",
            job.period,
            job.level,
            chrono::Utc::now().format("%Y-%m-%d %H:%M UTC"),
            to_markdown(&data).trim()
        );
        let path = self.summary_path(&guild, &chname, &job.channel_id, &job.level, &job.period);
        let root = self.cfg.summaries_dir();
        crate::db::make_private_dir(&root)?;
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
            // I4: every summary subfolder 700, files 600.
            let mut cur = d.to_path_buf();
            while cur.starts_with(&root) {
                crate::db::make_private_dir(&cur)?;
                if cur == root || !cur.pop() {
                    break;
                }
            }
        }
        let tmp = path.with_extension("md.tmp");
        std::fs::write(&tmp, &md)?;
        crate::db::make_private_file(&tmp)?;
        std::fs::rename(&tmp, &path)?;
        crate::db::make_private_file(&path)?;
        let data_json = serde_json::to_string(&data)?;
        let mut c = self.db.conn()?;
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO summaries(channel_id,level,period,period_start,period_end,path,content,model,created_at,data_json) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
             ON CONFLICT(channel_id,level,period) DO UPDATE SET path=excluded.path, content=excluded.content, model=excluded.model, created_at=excluded.created_at,
               period_start=excluded.period_start, period_end=excluded.period_end, data_json=excluded.data_json",
            params![job.channel_id, job.level, job.period, job.start, job.end, path.to_string_lossy(), md, model, now_ms(), data_json],
        )?;
        tx.execute("DELETE FROM summaries_fts WHERE channel_id=?1 AND level=?2 AND period=?3", params![job.channel_id, job.level, job.period])?;
        tx.execute("INSERT INTO summaries_fts(content,channel_id,level,period) VALUES(?1,?2,?3,?4)", params![md, job.channel_id, job.level, job.period])?;
        tx.execute(
            "UPDATE summary_jobs SET status='done', error=NULL, updated_at=?2, duration_ms=CASE WHEN ?4 > 0 THEN ?3 ELSE duration_ms END, owner_pid=NULL, heartbeat_ms=NULL WHERE id=?1",
            params![job.id, now_ms(), t0.elapsed().as_millis() as i64, JOB_MODEL_CALLS.try_with(|c| c.get()).unwrap_or(1) as i64],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Call once per process before starting workers: re-queues jobs a
    /// crash left `running`, then plans jobs for new messages.
    pub fn startup(&self) -> Result<(usize, PlanReport)> {
        let n = recover(&self.db.conn()?)?;
        let _ = take_cancel_request(&self.db.conn()?);
        let p = plan_checked(&self.cfg, &mut self.db.conn()?)?;
        Ok((n, p))
    }

    /// Plan jobs for new messages without recovering running jobs and without
    /// clearing a pending cancel request (CLI `--plan-only`).
    pub fn plan_only(&self) -> Result<PlanReport> {
        plan_checked(&self.cfg, &mut self.db.conn()?)
    }

    fn finish(&self, job: &Job, r: &Result<()>, repeat_limit: bool) -> Result<bool> {
        let c = self.db.conn()?;
        match r {
            Ok(()) => Ok(true),
            Err(e) if e.downcast_ref::<LlmError>().map(|l| matches!(l, LlmError::Cancelled)).unwrap_or(false) => {
                // Cancelled: not a failure; back in the queue, attempt not counted.
                c.execute("UPDATE summary_jobs SET status='pending', attempts=MAX(attempts-1,0), updated_at=?2 WHERE id=?1", params![job.id, now_ms()])?;
                Ok(false)
            }
            Err(e) => {
                let msg = format!("{e:#}");
                tracing::warn!("summary job {} failed: {msg}", job.id);
                if repeat_limit || is_repeat_limit(e) {
                    // Remember that this job loops, so its next attempt (also
                    // after "Retry failed", which resets attempts) escalates.
                    let used = escalation_for(job.attempts, job.escalation);
                    let next = used + 1;
                    c.execute("UPDATE summary_jobs SET escalation=MAX(escalation,?2) WHERE id=?1", params![job.id, next])?;
                    tracing::warn!(
                        "summary job {} hit Ollama's repeat-limit abort; next attempt uses loop escalation level {next}: {}",
                        job.id, escalation_desc(next, &self.cfg.summarizer)
                    );
                }
                c.execute(
                    "UPDATE summary_jobs SET status=CASE WHEN attempts>=?3 THEN 'error' ELSE 'pending' END, error=?2, updated_at=?4, owner_pid=NULL, heartbeat_ms=NULL WHERE id=?1",
                    params![job.id, msg, self.cfg.summarizer.max_attempts, now_ms()],
                )?;
                self.status.lock().unwrap().last_error = Some(msg);
                Ok(false)
            }
        }
    }

    /// Worker loop: up to `concurrency` jobs at once (their model calls share
    /// `concurrency` slots). `until_idle`: return when no runnable job is
    /// left (CLI); otherwise poll forever (server). `max_jobs`: test hook.
    pub async fn run(&self, until_idle: bool, max_jobs: Option<u64>) -> Result<u64> {
        let mut done = 0u64;
        let mut claimed = 0u64;
        *self.cancel.lock().unwrap() = Cancel::new();
        self.status.lock().unwrap().running = true;
        let mut set: tokio::task::JoinSet<(Job, Result<()>, u64, bool)> = tokio::task::JoinSet::new();
        let mut failed_recently = false;
        loop {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            {
                let c = self.db.conn()?;
                if take_cancel_request(&c)? {
                    self.current_cancel().cancel();
                }
            }
            if self.current_cancel().is_cancelled() {
                break;
            }
            let _ = heartbeat(&self.db.conn()?);
            let paused = is_paused(&self.db.conn()?)?;
            self.status.lock().unwrap().paused = paused;
            let yielding = (self.cfg.summarizer.yield_to_embedding && self.embedding_active.load(Ordering::SeqCst))
                || (self.cfg.ask.pause_summarizer_for_smart && self.smart_active.load(Ordering::SeqCst) > 0);
            let limit_hit = max_jobs.map(|m| claimed >= m).unwrap_or(false);
            if !paused && !yielding && !limit_hit {
                while set.len() < self.concurrency() {
                    let Some(job) = claim(&self.db.conn()?, self.cfg.summarizer.max_attempts)? else { break };
                    claimed += 1;
                    self.status.lock().unwrap().in_flight.push(format!("{} {} {}", job.channel_id, job.level, job.period));
                    let me = self.clone();
                    let esc = escalation_for(job.attempts, job.escalation);
                    if esc > 0 {
                        tracing::warn!(
                            "summary job {} ({} {} {}): attempt {}, loop escalation level {esc}: {}",
                            job.id, job.channel_id, job.level, job.period, job.attempts, escalation_desc(esc, &self.cfg.summarizer)
                        );
                    }
                    set.spawn(async move {
                        let (r, calls, repeat) = JOB_ESCALATION
                            .scope(std::cell::Cell::new(esc), JOB_REPEAT_LIMIT.scope(std::cell::Cell::new(false), JOB_MODEL_CALLS
                            .scope(std::cell::Cell::new(0), async {
                                let r = me.run_job(&job).await;
                                (r, JOB_MODEL_CALLS.with(|c| c.get()), JOB_REPEAT_LIMIT.with(|c| c.get()))
                            })))
                            .await;
                        (job, r, calls, repeat)
                    });
                    if max_jobs.map(|m| claimed >= m).unwrap_or(false) {
                        break;
                    }
                }
            }
            if set.is_empty() {
                if limit_hit || (until_idle && !paused && !yielding) {
                    break;
                }
                let wait = if paused || yielding { 500 } else { 10_000 };
                let cancel = self.current_cancel();
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_millis(wait)) => {}
                    _ = cancel.cancelled() => {}
                }
                if !paused && !yielding && !until_idle {
                    // Pick up newly imported messages.
                    plan_checked(&self.cfg, &mut self.db.conn()?)?;
                }
                continue;
            }
            let next = tokio::select! {
                r = set.join_next() => r,
                _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => None,
            };
            if let Some(r) = next {
                let (job, res, _calls, repeat) = r.map_err(|e| anyhow::anyhow!("summary task: {e}"))?;
                self.status.lock().unwrap().in_flight.retain(|x| x != &format!("{} {} {}", job.channel_id, job.level, job.period));
                if self.finish(&job, &res, repeat)? {
                    done += 1;
                    self.status.lock().unwrap().processed_this_run = done;
                } else if res.is_err() && !self.current_cancel().is_cancelled() {
                    failed_recently = true;
                }
            }
            if failed_recently {
                failed_recently = false;
                // Back off after a failure (Ollama down, etc.).
                tokio::time::sleep(std::time::Duration::from_millis(self.cfg.summarizer.delay_ms.max(300) * 3)).await;
            }
            if self.cfg.summarizer.delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.cfg.summarizer.delay_ms)).await;
            }
        }
        // Jobs in flight: on cancel they end at once (requests dropped).
        while let Some(r) = set.join_next().await {
            let (job, res, _calls, repeat) = r.map_err(|e| anyhow::anyhow!("summary task: {e}"))?;
            if self.finish(&job, &res, repeat)? {
                done += 1;
            }
        }
        let mut s = self.status.lock().unwrap();
        s.running = false;
        s.in_flight.clear();
        s.processed_this_run = done;
        Ok(done)
    }
}

/// A local Smart Ask run needs the GPU: stop the summary requests in flight
/// (their jobs go back to pending, finished pieces stay cached) and hold
/// new ones until it ends.
impl crate::agent::GpuGuard for Summarizer {
    fn smart_start(&self) {
        self.smart_active.fetch_add(1, Ordering::SeqCst);
        if self.cfg.ask.pause_summarizer_for_smart && self.status.lock().map(|s| !s.in_flight.is_empty()).unwrap_or(false) {
            self.cancel_in_flight();
        }
    }
    fn smart_end(&self) {
        self.smart_active.fetch_sub(1, Ordering::SeqCst);
    }
}
