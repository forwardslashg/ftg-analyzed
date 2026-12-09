//! Loop escalation: Ollama 500 "prediction aborted, token repeat limit
//! reached". Retries change the request (sampling, then smaller pieces), and
//! "Retry failed" re-queues error jobs keeping their escalation.
mod common;
use common::*;
use discord_analyzer::{mock_ollama, mock_ollama::MockOptions, server, summarizer::{self, Summarizer}};
use serde_json::Value;
use std::sync::Arc;

const MARK: &str = "LOOPMARK";

/// One channel, one day, `n` messages; every message carries the marker when
/// `marked`, so every piece of the day is a "looping" input.
fn plant_day(db: &discord_analyzer::db::Db, ch: &str, n: usize, marked: bool) {
    let c = db.conn().unwrap();
    c.execute("INSERT OR IGNORE INTO guilds(id, name) VALUES('50','Synthetic Guild')", []).unwrap();
    c.execute("INSERT OR IGNORE INTO channels(id, guild_id, name, type) VALUES(?1,'50',?2,'GuildTextChat')", rusqlite::params![ch, format!("chan{ch}")]).unwrap();
    c.execute("INSERT OR IGNORE INTO authors(id, name) VALUES('1','alice')", []).unwrap();
    let base = 1_709_560_000_000i64;
    for i in 0..n {
        let tag = if marked { MARK } else { "ok" };
        c.execute(
            "INSERT INTO messages(id, channel_id, author_id, ts, content) VALUES(?1,?2,'1',?3,?4)",
            rusqlite::params![format!("{ch}-{i}"), ch, base + (i as i64) * 20_000, format!("{tag} message {i} about ramen and the parser, with some extra words to fill the line")],
        )
        .unwrap();
    }
}

async fn rig(o: MockOptions) -> (tempfile::TempDir, discord_analyzer::config::Config, discord_analyzer::db::Db, Arc<mock_ollama::Counters>) {
    let (d, mut cfg, db) = setup();
    let (addr, counters) = mock_ollama::spawn_with("127.0.0.1:0", o).await.unwrap();
    cfg.ollama.url = format!("http://{addr}");
    cfg.summarizer.max_input_chars = 12000;
    (d, cfg, db, counters)
}

fn bodies(c: &mock_ollama::Counters) -> Vec<Value> {
    c.chat_bodies.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect()
}

fn day_status(db: &discord_analyzer::db::Db, ch: &str) -> (String, i64, i64) {
    db.conn()
        .unwrap()
        .query_row("SELECT status, attempts, escalation FROM summary_jobs WHERE channel_id=?1 AND level='day'", [ch], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
}

fn penalty(b: &Value) -> f64 {
    b.pointer("/options/repeat_penalty").and_then(|v| v.as_f64()).unwrap_or(1.1)
}

#[tokio::test]
async fn attempt_two_changes_sampling_and_attempt_three_splits_the_input() {
    // The mock loops on marked input unless repeat_penalty > 1.5 (never
    // reached) and the input is at least 5000 chars: only smaller pieces pass.
    let (_d, cfg, db, ctr) = rig(MockOptions {
        repeat_limit_marker: Some(MARK.into()),
        repeat_limit_below_chars: 9000,
        ..Default::default()
    })
    .await;
    plant_day(&db, "700", 400, true);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    // Attempt 1 fails (repeat limit), attempt 2 fails (sampling changed, same
    // input), attempt 3 splits the input into pieces under 5000 chars: done.
    s.run(true, None).await.unwrap();
    let (st, attempts, esc) = day_status(&db, "700");
    assert_eq!(st, "done", "day recovered on attempt 3");
    assert_eq!(attempts, 3);
    assert!(esc >= 2, "escalation recorded: {esc}");
    let bs = bodies(&ctr);
    let marked: Vec<&Value> = bs.iter().filter(|b| b.to_string().contains(MARK)).collect();
    assert!(penalty(marked[0]) <= 1.1, "attempt 1 is the normal request: {}", marked[0]["options"]);
    let second = marked.iter().find(|b| penalty(b) > 1.1).expect("a retry with raised repeat_penalty");
    assert!((penalty(second) - 1.2).abs() < 1e-6, "{}", second["options"]);
    let t = second.pointer("/options/temperature").and_then(|v| v.as_f64()).unwrap();
    assert!((t - 0.4).abs() < 1e-6, "temperature raised: {t}");
    assert_eq!(second.pointer("/options/num_predict").and_then(|v| v.as_i64()), Some(900));
    // Normal requests are capped too.
    assert!(bs.iter().all(|b| b.pointer("/options/num_predict").and_then(|v| v.as_i64()).is_some()), "every request has a num_predict cap");
    // Attempt 3: several smaller map calls for the day.
    let parts = bs.iter().filter(|b| b.to_string().contains("part 1/")).count();
    assert!(parts >= 1, "the day was split into parts");
}

#[tokio::test]
async fn raised_repeat_penalty_alone_can_fix_the_loop_on_attempt_two() {
    let (_d, cfg, db, ctr) = rig(MockOptions {
        repeat_limit_marker: Some(MARK.into()),
        repeat_limit_penalty_above: 1.15,
        ..Default::default()
    })
    .await;
    plant_day(&db, "701", 60, true);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    s.run(true, None).await.unwrap();
    let (st, attempts, _) = day_status(&db, "701");
    assert_eq!((st.as_str(), attempts), ("done", 2));
    assert_eq!(ctr.repeat_limit_errors.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn normal_job_is_unaffected() {
    let (_d, cfg, db, ctr) = rig(MockOptions {
        repeat_limit_marker: Some(MARK.into()),
        repeat_limit_below_chars: 5000,
        ..Default::default()
    })
    .await;
    plant_day(&db, "702", 60, false);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    s.run(true, None).await.unwrap();
    let (st, attempts, esc) = day_status(&db, "702");
    assert_eq!((st.as_str(), attempts, esc), ("done", 1, 0));
    assert!(bodies(&ctr).iter().all(|b| b.pointer("/options/repeat_penalty").is_none()), "no repeat_penalty on normal requests");
    assert_eq!(ctr.repeat_limit_errors.load(std::sync::atomic::Ordering::SeqCst), 0);
}

async fn fail_day(cfg: &discord_analyzer::config::Config, db: &discord_analyzer::db::Db) {
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    s.run(true, None).await.unwrap();
}

#[tokio::test]
async fn retry_failed_requeues_error_jobs_with_the_escalation_kept_api_and_cli_path() {
    // Loops always (never fixed by penalty or size).
    let (_d, mut cfg, db, _ctr) = rig(MockOptions { repeat_limit_marker: Some(MARK.into()), ..Default::default() }).await;
    cfg.summarizer.max_attempts = 3;
    plant_day(&db, "703", 60, true);
    fail_day(&cfg, &db).await;
    let (st, attempts, esc) = day_status(&db, "703");
    assert_eq!((st.as_str(), attempts), ("error", 3));
    assert!(esc >= 2, "{esc}");
    // A running job owned by a live process must not be touched.
    db.conn().unwrap().execute("INSERT INTO summary_jobs(channel_id,level,period,period_start,period_end,status,owner_pid,heartbeat_ms) VALUES('703','week','live',0,1,'running',?1,?2)", rusqlite::params![std::process::id() as i64, discord_analyzer::db::now_ms()]).unwrap();

    // API path (UI button).
    cfg.server.frontend_dir = std::env::temp_dir();
    let embed = discord_analyzer::embed::EmbedHandle::default();
    let stt = server::AppState { base: Arc::new(cfg.clone()), db: db.clone(), summ: Summarizer::new(cfg.clone(), db.clone(), embed.active.clone()), embed };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, server::router(stt)).await.unwrap() });
    let r: Value = reqwest::Client::new().post(format!("{base}/api/summarizer/retry-failed")).header("x-da-client", "1").json(&serde_json::json!({})).send().await.unwrap().json().await.unwrap();
    assert!(r["requeued"].as_i64().unwrap() >= 1, "{r}");
    let (st, attempts, esc2) = day_status(&db, "703");
    assert_eq!((st.as_str(), attempts), ("pending", 0));
    assert_eq!(esc2, esc, "escalation kept across Retry failed");
    let live: String = db.conn().unwrap().query_row("SELECT status FROM summary_jobs WHERE period='live'", [], |r| r.get(0)).unwrap();
    assert_eq!(live, "running", "live running job untouched");

    // Next attempt uses the escalated settings right away.
    let before = bodies(&_ctr).len();
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.run(true, Some(1)).await.unwrap();
    let after = bodies(&_ctr);
    let new: Vec<&Value> = after[before..].iter().filter(|b| b.to_string().contains(MARK)).collect();
    assert!(!new.is_empty());
    assert!(new.iter().all(|b| penalty(b) > 1.1), "re-queued job starts escalated");
    assert!(new.iter().any(|b| b.to_string().contains("part ")), "and split: {:?}", new.len());

    // CLI path uses the same function.
    db.conn().unwrap().execute("UPDATE summary_jobs SET status='error', attempts=3 WHERE channel_id='703' AND level='day'", []).unwrap();
    let n = summarizer::retry_failed(&db.conn().unwrap()).unwrap();
    assert_eq!(n, 1);
    let (st, attempts, esc3) = day_status(&db, "703");
    assert_eq!((st.as_str(), attempts), ("pending", 0));
    assert!(esc3 >= esc2, "escalation kept (and may grow): {esc3} vs {esc2}");
}

#[test]
fn migration_v11_backfills_escalation_for_old_repeat_limit_errors() {
    let (_d, cfg, db) = setup();
    {
        let c = db.conn().unwrap();
        c.execute("INSERT INTO summary_jobs(channel_id,level,period,period_start,period_end,status,attempts,error) VALUES('700','day','d',0,1,'error',3,'ollama 500 Internal Server Error: prediction aborted, token repeat limit reached')", []).unwrap();
        c.execute("INSERT INTO summary_jobs(channel_id,level,period,period_start,period_end,status,attempts,error) VALUES('701','day','d',0,1,'error',3,'ollama unreachable')", []).unwrap();
        c.execute_batch("ALTER TABLE summary_jobs DROP COLUMN escalation; UPDATE meta SET value='10' WHERE key='schema_version';").unwrap();
    }
    let db = discord_analyzer::db::Db::open(&cfg.db_path()).unwrap();
    let c = db.conn().unwrap();
    let v: String = c.query_row("SELECT value FROM meta WHERE key='schema_version'", [], |r| r.get(0)).unwrap();
    assert_eq!(v, "11");
    let e = |ch: &str| c.query_row("SELECT escalation FROM summary_jobs WHERE channel_id=?1", [ch], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(e("700"), 2, "old repeat-limit error starts split+sampling");
    assert_eq!(e("701"), 0, "other errors don't escalate");
}

const RUNNER: &str = "model runner has unexpectedly stopped";

fn summary_bodies(c: &mock_ollama::Counters) -> Vec<Value> {
    bodies(c).into_iter().filter(|b| b.pointer("/format/properties/topics").is_some()).collect()
}

fn has_penalty(b: &Value) -> bool {
    b.pointer("/options/repeat_penalty").is_some()
}

#[tokio::test]
async fn non_repeat_errors_do_not_escalate() {
    let (_d, cfg, db, ctr) = rig(MockOptions { summary_error: Some(RUNNER.into()), ..Default::default() }).await;
    plant_day(&db, "704", 60, false);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    s.run(true, None).await.unwrap();
    let (st, attempts, esc) = day_status(&db, "704");
    assert_eq!((st.as_str(), attempts, esc), ("error", 3, 0), "three attempts, no escalation");
    let bs = summary_bodies(&ctr);
    assert!(bs.len() >= 3, "{}", bs.len());
    assert!(bs.iter().all(|b| !has_penalty(b)), "every attempt is the normal request");
    assert!(bs.iter().all(|b| !b.to_string().contains("part ")), "no split");
}

#[tokio::test]
async fn mixed_sequence_keeps_the_level_from_repeat_limit_errors_only() {
    // Job already escalated to 1 by an earlier repeat-limit error. Now the
    // runner crashes (non-repeat): level stays 1, the request keeps the
    // level-1 sampling, and nothing is split.
    let (_d, cfg, db, ctr) = rig(MockOptions { summary_error: Some(RUNNER.into()), ..Default::default() }).await;
    plant_day(&db, "705", 60, false);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    db.conn().unwrap().execute("UPDATE summary_jobs SET escalation=1 WHERE channel_id='705'", []).unwrap();
    s.run(true, None).await.unwrap();
    let (st, attempts, esc) = day_status(&db, "705");
    assert_eq!((st.as_str(), attempts, esc), ("error", 3, 1), "non-repeat failures keep the stored level");
    let bs = summary_bodies(&ctr);
    assert!(bs.iter().all(|b| (penalty(b) - 1.2).abs() < 1e-6), "level 1 sampling kept");
    assert!(bs.iter().all(|b| !b.to_string().contains("part ")), "no split at level 1");

    // A repeat-limit error then raises it.
    let (_d2, cfg2, db2, _c2) = rig(MockOptions { repeat_limit_marker: Some(MARK.into()), ..Default::default() }).await;
    plant_day(&db2, "706", 60, true);
    let s2 = Summarizer::new(cfg2.clone(), db2.clone(), Default::default());
    s2.startup().unwrap();
    db2.conn().unwrap().execute("UPDATE summary_jobs SET escalation=1 WHERE channel_id='706'", []).unwrap();
    s2.run(true, Some(1)).await.unwrap();
    let (_, _, esc2) = day_status(&db2, "706");
    assert_eq!(esc2, 2, "a repeat-limit error raises the level by one");
}

#[tokio::test]
async fn retry_failed_reports_paused() {
    let (_d, mut cfg, db, _c) = rig(MockOptions::default()).await;
    plant_day(&db, "707", 10, false);
    summarizer::plan(&mut db.conn().unwrap(), discord_analyzer::tz::TzSpec::Fixed(0)).unwrap();
    db.conn().unwrap().execute("UPDATE summary_jobs SET status='error', attempts=3", []).unwrap();
    summarizer::set_paused(&db.conn().unwrap(), true).unwrap();
    cfg.server.frontend_dir = std::env::temp_dir();
    let embed = discord_analyzer::embed::EmbedHandle::default();
    let st = server::AppState { base: Arc::new(cfg.clone()), db: db.clone(), summ: Summarizer::new(cfg.clone(), db.clone(), embed.active.clone()), embed };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, server::router(st)).await.unwrap() });
    let r: Value = reqwest::Client::new().post(format!("{base}/api/summarizer/retry-failed")).header("x-da-client", "1").json(&serde_json::json!({})).send().await.unwrap().json().await.unwrap();
    assert_eq!(r["paused"], true, "{r}");
    assert!(r["requeued"].as_i64().unwrap() >= 1);
    assert!(summarizer::is_paused(&db.conn().unwrap()).unwrap(), "still paused");
}
