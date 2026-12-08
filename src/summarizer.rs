//! Slow, resumable, throttled summarizer: day -> week -> month per chat.
//!
//! * Jobs and their dependencies live in SQLite (`summary_jobs`, `job_deps`),
//!   so progress survives restarts. Jobs left `running` by a crash are put
//!   back to `pending` on start-up.
//! * A day job's input signature is `count:max_rowid`; when an import adds
//!   messages to a day, that day (and through signatures its week and month)
//!   goes back to `pending` on the next plan.
//! * Throttling: `concurrency` workers (default 1), `delay_ms` between jobs,
//!   a persisted pause flag, and it yields while embedding is running.
//! * Always local (Ollama). Background jobs never use cloud providers.

use anyhow::Result;
use chrono::{Datelike, NaiveDate};
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::config::Config;
use crate::tz::TzSpec;
use crate::db::{now_ms, Db};
use crate::llm::ollama::Ollama;
use crate::llm::ChatMsg;

pub const WORKER: &str = "summarizer";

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
    pub processed_this_run: u64,
    pub last_error: Option<String>,
    pub counts: BTreeMap<String, i64>,
}

#[derive(Debug, Clone)]
pub struct Job {
    pub id: i64,
    pub channel_id: String,
    pub level: String,
    pub period: String,
    pub start: i64,
    pub end: i64,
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

pub fn recover(c: &Connection) -> Result<usize> {
    Ok(c.execute("UPDATE summary_jobs SET status='pending' WHERE status='running'", [])?)
}

pub fn claim(c: &Connection, max_attempts: i64) -> Result<Option<Job>> {
    Ok(c.query_row(
        "UPDATE summary_jobs SET status='running', attempts=attempts+1, updated_at=?1 WHERE id = (
           SELECT s.id FROM summary_jobs s WHERE s.status='pending' AND NOT EXISTS (
             SELECT 1 FROM job_deps d JOIN summary_jobs j ON j.id=d.dep_id
             WHERE d.job_id=s.id AND NOT (j.status='done' OR (j.status='error' AND j.attempts>=?2)))
           ORDER BY s.period_end, CASE s.level WHEN 'day' THEN 0 WHEN 'week' THEN 1 ELSE 2 END, s.id LIMIT 1)
         RETURNING id, channel_id, level, period, period_start, period_end",
        params![now_ms(), max_attempts],
        |r| Ok(Job { id: r.get(0)?, channel_id: r.get(1)?, level: r.get(2)?, period: r.get(3)?, start: r.get(4)?, end: r.get(5)? }),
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

pub fn counts(c: &Connection) -> Result<BTreeMap<String, i64>> {
    let mut m = BTreeMap::new();
    let mut st = c.prepare("SELECT level || ':' || status, COUNT(*) FROM summary_jobs GROUP BY 1")?;
    for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
        let (k, v) = r?;
        m.insert(k, v);
    }
    Ok(m)
}

pub(crate) fn slug(s: &str) -> String {
    let s: String = s.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() { "chat".into() } else { s.chars().take(60).collect() }
}

const SYSTEM: &str = "You summarize Discord chat logs for the person who owns them. Write concise Markdown: a one-line overview, then bullet points of topics, decisions, plans, notable moments and who was involved. Use people's names as shown. Only state what the log supports; never invent. No preamble.";

#[derive(Clone)]
pub struct Summarizer {
    pub cfg: Config,
    pub db: Db,
    pub status: Arc<Mutex<SumStatus>>,
    pub stop: Arc<AtomicBool>,
    pub embedding_active: Arc<AtomicBool>,
}

impl Summarizer {
    pub fn new(cfg: Config, db: Db, embedding_active: Arc<AtomicBool>) -> Self {
        Self { cfg, db, status: Default::default(), stop: Default::default(), embedding_active }
    }

    /// Config with the user's Settings overrides (chat model, ...).
    fn cfg_now(&self) -> Config {
        match self.db.conn() {
            Ok(c) => crate::settings::effective(&self.cfg, &c),
            Err(_) => self.cfg.clone(),
        }
    }


    async fn llm(&self, user: String) -> Result<String> {
        let cfg = self.cfg_now();
        let model = cfg.summarizer_model();
        Ollama::from_config(&cfg)
            .chat(&[ChatMsg::system(SYSTEM), ChatMsg::user(user)], Some(&model))
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    fn fmt_time(&self, ts: i64) -> String {
        let tz = crate::tz::effective_db(&self.cfg, &self.db);
        chrono::DateTime::from_timestamp_millis(ts + tz.offset_at(ts) * 1000).map(|d| d.format("%H:%M").to_string()).unwrap_or_default()
    }

    async fn summarize_day(&self, job: &Job, chname: &str) -> Result<(String, usize)> {
        let lines: Vec<String> = {
            let c = self.db.conn()?;
            let mut st = c.prepare(
                "SELECT m.ts, COALESCE(a.nickname,a.name,m.author_id), m.content, m.has_attachment FROM messages m
                 LEFT JOIN authors a ON a.id=m.author_id WHERE m.channel_id=?1 AND m.ts>=?2 AND m.ts<?3 ORDER BY m.ts, m.rowid",
            )?;
            let rows = st.query_map(params![job.channel_id, job.start, job.end], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)? != 0))
            })?;
            let mut v = vec![];
            for r in rows {
                let (ts, a, content, att) = r?;
                let mut l = format!("[{}] {}: {}", self.fmt_time(ts), a, content.replace('\n', " / "));
                if att {
                    l.push_str(" [attachment]");
                }
                v.push(l);
            }
            v
        };
        let n = lines.len();
        let max = self.cfg.summarizer.max_input_chars.max(1000);
        let mut parts: Vec<String> = vec![String::new()];
        for l in lines {
            let l: String = l.chars().take(max / 2).collect();
            if parts.last().unwrap().len() + l.len() + 1 > max {
                parts.push(String::new());
            }
            let p = parts.last_mut().unwrap();
            p.push_str(&l);
            p.push('\n');
        }
        if parts.len() == 1 {
            let s = self.llm(format!("Chat: #{chname}\nDay: {}\n\nLog:\n{}\nSummarize this day.", job.period, parts[0])).await?;
            return Ok((s, n));
        }
        // Map-reduce for very busy days.
        let mut partials = vec![];
        let total = parts.len();
        for (i, p) in parts.iter().enumerate() {
            if self.stop.load(Ordering::SeqCst) {
                anyhow::bail!("stopped");
            }
            partials.push(self.llm(format!("Chat: #{chname}\nDay: {} (part {}/{})\n\nLog:\n{}\nSummarize this part.", job.period, i + 1, total, p)).await?);
        }
        let s = self
            .llm(format!(
                "Chat: #{chname}\nDay: {}\n\nPartial summaries of the day in order:\n\n{}\n\nMerge them into one summary of the day.",
                job.period,
                partials.join("\n\n---\n\n")
            ))
            .await?;
        Ok((s, n))
    }

    async fn summarize_rollup(&self, job: &Job, chname: &str, child: &str) -> Result<(String, usize)> {
        let kids: Vec<(String, String)> = {
            let c = self.db.conn()?;
            let mut st = c.prepare(
                "SELECT period, content FROM summaries WHERE channel_id=?1 AND level=?2 AND period_start<?4 AND period_end>?3 ORDER BY period_start",
            )?;
            st.query_map(params![job.channel_id, child, job.start, job.end], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?
        };
        if kids.is_empty() {
            return Ok(("_No messages summarized for this period._".into(), 0));
        }
        let max = self.cfg.summarizer.max_input_chars.max(1000);
        let per = (max / kids.len()).max(400);
        let body: String = kids
            .iter()
            .map(|(p, c)| format!("## {child} {p}\n{}", c.chars().take(per).collect::<String>()))
            .collect::<Vec<_>>()
            .join("\n\n");
        let what = if job.level == "week" { "week" } else { "month" };
        let s = self
            .llm(format!(
                "Chat: #{chname}\n{what}: {}\n\nSummaries of each {child} in this {what}:\n\n{body}\n\nWrite one summary of the whole {what}: main threads, how they developed, key moments and people."
            , job.period))
            .await?;
        Ok((s, kids.len()))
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
        let (body, n) = match job.level.as_str() {
            "day" => self.summarize_day(job, &chname).await?,
            "week" => self.summarize_rollup(job, &chname, "day").await?,
            _ => self.summarize_rollup(job, &chname, "week").await?,
        };
        let model = self.cfg_now().summarizer_model();
        let unit = if job.level == "day" { "messages" } else if job.level == "week" { "daily summaries" } else { "weekly summaries" };
        let md = format!(
            "# #{chname} — {} ({})\n\n_{guild} · {n} {unit} · model `{model}` · generated {}_\n\n{}\n",
            job.period,
            job.level,
            chrono::Utc::now().format("%Y-%m-%d %H:%M UTC"),
            body.trim()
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
        let mut c = self.db.conn()?;
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO summaries(channel_id,level,period,period_start,period_end,path,content,model,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(channel_id,level,period) DO UPDATE SET path=excluded.path, content=excluded.content, model=excluded.model, created_at=excluded.created_at,
               period_start=excluded.period_start, period_end=excluded.period_end",
            params![job.channel_id, job.level, job.period, job.start, job.end, path.to_string_lossy(), md, model, now_ms()],
        )?;
        tx.execute("DELETE FROM summaries_fts WHERE channel_id=?1 AND level=?2 AND period=?3", params![job.channel_id, job.level, job.period])?;
        tx.execute("INSERT INTO summaries_fts(content,channel_id,level,period) VALUES(?1,?2,?3,?4)", params![md, job.channel_id, job.level, job.period])?;
        tx.execute("UPDATE summary_jobs SET status='done', error=NULL, updated_at=?2 WHERE id=?1", params![job.id, now_ms()])?;
        tx.commit()?;
        Ok(())
    }

    /// Call once per process before starting workers: re-queues jobs a
    /// crash left `running`, then plans jobs for new messages.
    pub fn startup(&self) -> Result<(usize, PlanReport)> {
        let n = recover(&self.db.conn()?)?;
        let p = plan_checked(&self.cfg, &mut self.db.conn()?)?;
        Ok((n, p))
    }

    /// Worker loop. `until_idle`: return when no runnable job is left (CLI);
    /// otherwise poll forever (server). `max_jobs`: test hook.
    pub async fn run(&self, until_idle: bool, max_jobs: Option<u64>) -> Result<u64> {
        let mut done = 0u64;
        self.status.lock().unwrap().running = true;
        loop {
            if self.stop.load(Ordering::SeqCst) || max_jobs.map(|m| done >= m).unwrap_or(false) {
                break;
            }
            let paused = is_paused(&self.db.conn()?)?;
            self.status.lock().unwrap().paused = paused;
            if paused {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                continue;
            }
            if self.cfg.summarizer.yield_to_embedding && self.embedding_active.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                continue;
            }
            let job = claim(&self.db.conn()?, self.cfg.summarizer.max_attempts)?;
            let Some(job) = job else {
                if until_idle {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                // Pick up newly imported messages.
                plan_checked(&self.cfg, &mut self.db.conn()?)?;
                continue;
            };
            self.status.lock().unwrap().current = Some(format!("{} {} {}", job.channel_id, job.level, job.period));
            match self.run_job(&job).await {
                Ok(()) => {
                    done += 1;
                    let mut s = self.status.lock().unwrap();
                    s.processed_this_run = done;
                    s.current = None;
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    tracing::warn!("summary job {} failed: {msg}", job.id);
                    let c = self.db.conn()?;
                    c.execute(
                        "UPDATE summary_jobs SET status=CASE WHEN attempts>=?3 THEN 'error' ELSE 'pending' END, error=?2, updated_at=?4 WHERE id=?1",
                        params![job.id, msg, self.cfg.summarizer.max_attempts, now_ms()],
                    )?;
                    self.status.lock().unwrap().last_error = Some(msg);
                    if self.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    // Back off harder after a failure (Ollama down, etc.).
                    tokio::time::sleep(std::time::Duration::from_millis(self.cfg.summarizer.delay_ms.max(1000) * 3)).await;
                }
            }
            if self.cfg.summarizer.delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.cfg.summarizer.delay_ms)).await;
            }
        }
        self.status.lock().unwrap().running = false;
        Ok(done)
    }
}
