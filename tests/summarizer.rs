mod common;
use common::*;
use discord_analyzer::tz::TzSpec;
use discord_analyzer::{mock_ollama, summarizer::{self, Summarizer}};
use std::sync::atomic::Ordering;

async fn with_mock() -> (tempfile::TempDir, discord_analyzer::config::Config, discord_analyzer::db::Db, std::sync::Arc<mock_ollama::Counters>) {
    let (d, mut cfg, db) = setup();
    let (addr, counters) = mock_ollama::spawn("127.0.0.1:0").await.unwrap();
    cfg.ollama.url = format!("http://{addr}");
    (d, cfg, db, counters)
}

#[tokio::test]
async fn plans_day_week_month_with_dependencies() {
    let (_d, cfg, db, _c) = with_mock().await;
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let p = summarizer::plan(&mut db.conn().unwrap(), TzSpec::Fixed(0)).unwrap();
    // Days: 03-04, 03-05, 03-11, 04-01. ISO weeks: W10, W11, W14. Months: 03, 04.
    assert_eq!((p.day_jobs, p.week_jobs, p.month_jobs), (4, 3, 2));
    let c = db.conn().unwrap();
    // Nothing but days is runnable at first.
    let j = summarizer::claim(&c, 3).unwrap().unwrap();
    assert_eq!(j.level, "day");
    let _ = cfg;
}

#[tokio::test]
async fn writes_markdown_and_resumes_after_restart() {
    let (_d, cfg, db, counters) = with_mock().await;
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let s1 = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s1.startup().unwrap();
    let n1 = s1.run(true, Some(3)).await.unwrap();
    assert_eq!(n1, 3);
    // Simulate a crash in the middle of a job: it is left 'running'.
    let c = db.conn().unwrap();
    let crashed = summarizer::claim(&c, 3).unwrap().unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summary_jobs WHERE status='running'"), 1);
    // The crashed process is gone: give the job a dead owner pid (pid 2^22 is
    // above pid_max, so it cannot be alive).
    c.execute("UPDATE summary_jobs SET owner_pid=4194304 WHERE id=?1", [crashed.id]).unwrap();
    drop(s1);

    // "Restart": a new summarizer re-queues the interrupted job and finishes.
    let s2 = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    let (recovered, _) = s2.startup().unwrap();
    assert_eq!(recovered, 1);
    let n2 = s2.run(true, None).await.unwrap();
    assert_eq!(n1 + n2, 9, "4 days + 3 weeks + 2 months");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summary_jobs WHERE status='done'"), 9);
    // No job ran twice. Since summarizer v2 a week/month with a single active
    // child reuses that child's summary without a model call: 4 days +
    // W10 (2 days) + 2024-03 (2 weeks) = 6 calls; W11, W14 and 2024-04 reuse.
    assert_eq!(counters.chat.load(Ordering::SeqCst), 6);
    // Files on disk, rolled up in order.
    let path: String = c.query_row("SELECT path FROM summaries WHERE level='month' AND period='2024-03'", [], |r| r.get(0)).unwrap();
    let md = std::fs::read_to_string(&path).unwrap();
    assert!(md.starts_with("# #food — 2024-03 (month)"), "{md}");
    assert!(md.contains("weekly summaries"));
    let day: String = c.query_row("SELECT content FROM summaries WHERE level='day' AND period=?1", [&crashed.period], |r| r.get(0)).unwrap();
    assert!(day.contains("Mock summary"));
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summaries_fts"), 9);

    // Nothing left: another restart does no work.
    let s3 = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s3.startup().unwrap();
    assert_eq!(s3.run(true, None).await.unwrap(), 0);
    assert_eq!(counters.chat.load(Ordering::SeqCst), 6);
}

#[tokio::test]
async fn new_messages_requeue_only_affected_periods() {
    let (d, cfg, db, counters) = with_mock().await;
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    s.run(true, None).await.unwrap();
    let before = counters.chat.load(Ordering::SeqCst);
    // A later export adds one message on 2024-04-01.
    let mut v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(fixtures().join("tiny.json")).unwrap()).unwrap();
    let mut extra = v["messages"][9].clone();
    extra["id"] = "111".into();
    extra["timestamp"] = "2024-04-01T09:00:00.000+00:00".into();
    extra["content"] = "one more".into();
    v["messages"].as_array_mut().unwrap().push(extra);
    let p = d.path().join("tiny2.json");
    std::fs::write(&p, serde_json::to_string(&v).unwrap()).unwrap();
    import_paths(&db, &[p]);
    s.startup().unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summary_jobs WHERE status='pending'"), 3, "day 04-01, W14, month 04");
    s.run(true, None).await.unwrap();
    // Only the changed day calls the model; W14 and 2024-04 have that one
    // active child and reuse its summary (summarizer v2).
    assert_eq!(counters.chat.load(Ordering::SeqCst) - before, 1);
    let m: String = db.conn().unwrap().query_row("SELECT data_json FROM summaries WHERE level='month' AND period='2024-04'", [], |r| r.get(0)).unwrap();
    assert!(m.contains("\"messages\":2"), "month reflects the new day: {m}");
}

#[tokio::test]
async fn pause_is_persisted_and_respected() {
    let (_d, cfg, db, counters) = with_mock().await;
    import_paths(&db, &[fixtures().join("tiny.json")]);
    summarizer::set_paused(&db.conn().unwrap(), true).unwrap();
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    let r = tokio::time::timeout(std::time::Duration::from_millis(1500), s.run(true, None)).await;
    assert!(r.is_err(), "paused worker must not finish");
    assert_eq!(counters.chat.load(Ordering::SeqCst), 0);
    summarizer::set_paused(&db.conn().unwrap(), false).unwrap();
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    assert_eq!(s.run(true, None).await.unwrap(), 9);
}

#[tokio::test]
async fn failures_mark_error_without_blocking_rollups() {
    let (_d, mut cfg, db) = setup();
    cfg.ollama.url = "http://127.0.0.1:1".into(); // Ollama "down"
    cfg.summarizer.max_attempts = 1;
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let s = Summarizer::new(cfg, db.clone(), Default::default());
    s.startup().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(60), s.run(true, None)).await.unwrap().unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summary_jobs WHERE level='day' AND status='error'"), 4);
    let err: String = db.conn().unwrap().query_row("SELECT error FROM summary_jobs WHERE level='day' LIMIT 1", [], |r| r.get(0)).unwrap();
    assert!(err.contains("ollama unreachable"), "{err}");
    // Rollups still complete (with a "nothing summarized" note) instead of hanging forever.
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summary_jobs WHERE level='week' AND status='done'"), 3);
    // Months have (placeholder) weekly input, call the LLM, and fail cleanly too.
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summary_jobs WHERE status IN ('pending','running')"), 0);
}

#[tokio::test]
async fn busy_day_uses_map_reduce() {
    let (_d, mut cfg, db, counters) = with_mock().await;
    cfg.summarizer.max_input_chars = 1000;
    import_paths(&db, &[fixtures().join("set").join("Synthetic Guild - Text Channels - general [910000000000000001].json")]);
    let c = db.conn().unwrap();
    let (day, n): (String, i64) = c
        .query_row("SELECT date(ts/1000,'unixepoch') d, COUNT(*) FROM messages GROUP BY d ORDER BY 2 DESC LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert!(n > 40);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    let job = c
        .query_row("SELECT id, channel_id, level, period, period_start, period_end FROM summary_jobs WHERE level='day' AND period=?1", [&day], |r| {
            Ok(summarizer::Job { id: r.get(0)?, channel_id: r.get(1)?, level: r.get(2)?, period: r.get(3)?, start: r.get(4)?, end: r.get(5)?, attempts: 1, escalation: 0 })
        })
        .unwrap();
    s.run_job(&job).await.unwrap();
    assert!(counters.chat.load(Ordering::SeqCst) >= 3, "parts + merge");
}

#[cfg(unix)]
#[tokio::test]
async fn summary_files_and_folders_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let (_d, _cfg, db, _cnt) = with_mock().await;
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let s = Summarizer::new(_cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    s.run(true, None).await.unwrap();
    let root = _cfg.summaries_dir();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let mut files = 0;
    let mut stack = vec![root.clone()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().filter_map(|e| e.ok()) {
            let p = e.path();
            if p.is_dir() {
                assert_eq!(mode(&p), 0o700, "{}", p.display());
                stack.push(p);
            } else {
                files += 1;
                assert_eq!(mode(&p), 0o600, "{}", p.display());
            }
        }
    }
    assert!(files > 0);
}


// ---------------- summarizer v2 ----------------

use discord_analyzer::mock_ollama::MockOptions;

async fn with_mock_opts(o: MockOptions) -> (tempfile::TempDir, discord_analyzer::config::Config, discord_analyzer::db::Db, std::sync::Arc<mock_ollama::Counters>) {
    let (d, mut cfg, db) = setup();
    let (addr, counters) = mock_ollama::spawn_with("127.0.0.1:0", o).await.unwrap();
    cfg.ollama.url = format!("http://{addr}");
    (d, cfg, db, counters)
}

fn general() -> std::path::PathBuf {
    fixtures().join("set").join("Synthetic Guild - Text Channels - general [910000000000000001].json")
}

fn job_for(db: &discord_analyzer::db::Db, sql_where: &str) -> summarizer::Job {
    db.conn()
        .unwrap()
        .query_row(&format!("SELECT id, channel_id, level, period, period_start, period_end FROM summary_jobs WHERE {sql_where} LIMIT 1"), [], |r| {
            Ok(summarizer::Job { id: r.get(0)?, channel_id: r.get(1)?, level: r.get(2)?, period: r.get(3)?, start: r.get(4)?, end: r.get(5)?, attempts: 1, escalation: 0 })
        })
        .unwrap()
}

#[tokio::test]
async fn structured_summary_with_valid_citations() {
    let (_d, cfg, db, counters) = with_mock().await;
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    s.run(true, None).await.unwrap();
    assert!(counters.chat_json.load(Ordering::SeqCst) >= 6, "every call asks for the JSON schema");
    let c = db.conn().unwrap();
    let j: String = c.query_row("SELECT data_json FROM summaries WHERE level='day' AND period='2024-03-04'", [], |r| r.get(0)).unwrap();
    let d: summarizer::SumData = serde_json::from_str(&j).unwrap();
    assert!(!d.fallback && !d.trivial);
    assert_eq!(d.messages, 4);
    assert!(!d.topics.is_empty() && !d.quotes.is_empty(), "{d:?}");
    // Every cited message exists, in this chat and day, and the quote is its text.
    for q in &d.quotes {
        let (content, day): (String, String) = c
            .query_row("SELECT content, date(ts/1000,'unixepoch') FROM messages WHERE rowid=?1", [q.msg], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(day, "2024-03-04");
        assert!(content.to_lowercase().contains(&q.text.to_lowercase()), "{q:?} vs {content}");
    }
    let md: String = c.query_row("SELECT content FROM summaries WHERE level='day' AND period='2024-03-04'", [], |r| r.get(0)).unwrap();
    assert!(md.contains("## Topics") && md.contains("## Notable quotes"), "{md}");
    // Month rollup keeps quote refs from its children.
    let mj: String = c.query_row("SELECT data_json FROM summaries WHERE level='month' AND period='2024-03'", [], |r| r.get(0)).unwrap();
    let m: summarizer::SumData = serde_json::from_str(&mj).unwrap();
    assert_eq!(m.messages, 9);
    for q in &m.quotes {
        assert_eq!(count(&db, &format!("SELECT COUNT(*) FROM messages WHERE rowid={}", q.msg)), 1);
    }
}

#[test]
fn validate_drops_invented_refs_and_fixes_quotes() {
    let mut allowed = summarizer::Allowed::new();
    allowed.insert(5, ("alice".into(), "tests are green now, thanks bob".into()));
    let v = serde_json::json!({
        "overview": "CI fixed",
        "topics": [{"title": "CI", "detail": "fixed"}, {"title": "", "detail": "x"}],
        "events": [{"ref": "m5", "what": "tests pass"}, {"ref": "m999", "what": "invented"}],
        "people": [{"name": "alice", "said": "thanks"}],
        "quotes": [{"ref": "m5", "author": "x", "text": "Tests are green now"}, {"ref": "m6", "author": "bob", "text": "made up"}, {"ref": "m5", "author": "alice", "text": "dup"}],
        "tone": "relieved"
    });
    let d = summarizer::validate(&v, &allowed);
    assert_eq!(d.topics.len(), 1);
    assert_eq!(d.events[0].msg, Some(5));
    assert_eq!(d.events[1].msg, None, "unknown ref is dropped, the event kept");
    assert_eq!(d.quotes.len(), 1);
    assert_eq!(d.quotes[0].author, "alice", "author comes from the message");
    assert_eq!(d.quotes[0].text, "Tests are green now");
    let v2 = serde_json::json!({"quotes": [{"ref": 5, "author": "alice", "text": "something she never said"}]});
    assert_eq!(summarizer::validate(&v2, &allowed).quotes[0].text, "tests are green now, thanks bob");
    assert!(summarizer::parse_lenient("```json\n{\"overview\": \"a\"}\n```").is_some());
    assert!(summarizer::parse_lenient("Sure: {\"overview\": \"a\"} hope that helps").is_some());
    assert!(summarizer::parse_lenient("no json here").is_none());
}

#[tokio::test]
async fn invalid_json_retries_once_then_falls_back_uncached() {
    let (_d, cfg, db, counters) = with_mock_opts(MockOptions { bad_json: true, ..Default::default() }).await;
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    let job = job_for(&db, "level='day' AND period='2024-03-05'");
    s.run_job(&job).await.unwrap();
    assert_eq!(counters.chat.load(Ordering::SeqCst), 2, "first try + one retry");
    let j: String = db.conn().unwrap().query_row("SELECT data_json FROM summaries WHERE level='day' AND period='2024-03-05'", [], |r| r.get(0)).unwrap();
    let d: summarizer::SumData = serde_json::from_str(&j).unwrap();
    assert!(d.fallback && d.overview.contains("topics were fun"), "{d:?}");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summary_cache"), 0, "fallbacks are not cached");
    assert_eq!(s.stats.fallbacks.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn trivial_days_skip_the_model() {
    let (d, cfg, db, counters) = with_mock().await;
    let mut v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(fixtures().join("tiny.json")).unwrap()).unwrap();
    let mut m = v["messages"][0].clone();
    m["id"] = "4242".into();
    m["timestamp"] = "2024-05-02T09:00:00.000+00:00".into();
    m["content"] = "ok".into();
    v["messages"] = serde_json::json!([m]);
    let p = d.path().join("trivial.json");
    std::fs::write(&p, serde_json::to_string(&v).unwrap()).unwrap();
    import_paths(&db, &[p]);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    assert_eq!(s.run(true, None).await.unwrap(), 3, "day, week, month");
    assert_eq!(counters.chat.load(Ordering::SeqCst), 0);
    let j: String = db.conn().unwrap().query_row("SELECT data_json FROM summaries WHERE level='month'", [], |r| r.get(0)).unwrap();
    assert!(j.contains("\"trivial\":true"), "{j}");
}

#[tokio::test]
async fn cache_makes_reruns_free() {
    let (_d, mut cfg, db, counters) = with_mock().await;
    cfg.summarizer.max_input_chars = 1500;
    import_paths(&db, &[general()]);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    s.run(true, None).await.unwrap();
    let calls = counters.chat.load(Ordering::SeqCst);
    assert!(calls > 5);
    // Lose every summary and re-queue everything (as if the process died
    // after the model answered but before results were written).
    db.conn().unwrap().execute_batch("DELETE FROM summaries; DELETE FROM summaries_fts; UPDATE summary_jobs SET status='pending', attempts=0;").unwrap();
    let s2 = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s2.startup().unwrap();
    s2.run(true, None).await.unwrap();
    assert_eq!(counters.chat.load(Ordering::SeqCst), calls, "all from cache");
    assert!(s2.stats.cache_hits.load(Ordering::SeqCst) > 0);
    // A different model is a different cache key.
    let mut cfg3 = cfg.clone();
    cfg3.summarizer.model = Some("other-model:1b".into());
    db.conn().unwrap().execute_batch("UPDATE summary_jobs SET status='pending', attempts=0 WHERE level='day';").unwrap();
    let s3 = Summarizer::new(cfg3, db.clone(), Default::default());
    s3.startup().unwrap();
    s3.run(true, None).await.unwrap();
    assert!(counters.chat.load(Ordering::SeqCst) > calls);
}

#[tokio::test]
async fn concurrency_is_bounded_and_used() {
    let (_d, mut cfg, db, counters) = with_mock_opts(MockOptions { latency_ms: 60, slots: 8, ..Default::default() }).await;
    cfg.summarizer.concurrency = 2;
    cfg.summarizer.max_input_chars = 1500;
    import_paths(&db, &[general()]);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    s.run(true, None).await.unwrap();
    assert_eq!(counters.max_active.load(Ordering::SeqCst), 2, "uses both slots, never more");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summary_jobs WHERE status!='done'"), 0);
}

#[tokio::test]
async fn cancel_aborts_in_flight_and_resume_finishes_without_redoing() {
    let (_d, mut cfg, db, counters) = with_mock_opts(MockOptions { latency_ms: 400, slots: 2, ..Default::default() }).await;
    cfg.summarizer.concurrency = 2;
    cfg.summarizer.max_input_chars = 1500;
    import_paths(&db, &[general()]);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    let r = s.clone();
    let h = tokio::spawn(async move { r.run(true, None).await });
    // Let a few calls finish, then cancel while others are in flight.
    for _ in 0..200 {
        if s.stats.llm_calls.load(Ordering::SeqCst) >= 4 && counters.active.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let t = std::time::Instant::now();
    s.cancel_now().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), h).await.expect("run ends quickly").unwrap().unwrap();
    assert!(t.elapsed() < std::time::Duration::from_millis(1500), "did not wait for the slow requests");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(counters.aborted.load(Ordering::SeqCst) >= 1, "request was closed, so Ollama stops");
    assert!(summarizer::is_paused(&db.conn().unwrap()).unwrap(), "cancel pauses");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summary_jobs WHERE status IN ('running','error')"), 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summary_jobs WHERE attempts>1"), 0, "a cancel is not a failed attempt");
    let cached = count(&db, "SELECT COUNT(*) FROM summary_cache");
    assert!(cached > 0);
    let done_before = count(&db, "SELECT COUNT(*) FROM summary_jobs WHERE status='done'");
    let pending = count(&db, "SELECT COUNT(*) FROM summary_jobs WHERE status='pending'");
    assert!(pending > 0);

    // Resume in a fresh process: finishes, finished pieces come from the cache.
    summarizer::set_paused(&db.conn().unwrap(), false).unwrap();
    let mut fast = cfg.clone();
    fast.ollama.url = cfg.ollama.url.clone();
    let s2 = Summarizer::new(fast, db.clone(), Default::default());
    s2.startup().unwrap();
    let n = s2.run(true, None).await.unwrap();
    assert_eq!(n as i64, pending);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summary_jobs WHERE status='done'"), done_before + pending);
}

#[tokio::test]
async fn cli_cancel_request_reaches_a_running_worker() {
    let (_d, mut cfg, db, counters) = with_mock_opts(MockOptions { latency_ms: 2000, slots: 2, ..Default::default() }).await;
    cfg.summarizer.max_input_chars = 1500;
    import_paths(&db, &[general()]);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    let r = s.clone();
    let h = tokio::spawn(async move { r.run(true, None).await });
    for _ in 0..100 {
        if counters.active.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // Another process (`summarize --cancel`) only has the database.
    summarizer::request_cancel(&db.conn().unwrap()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), h).await.expect("worker saw the request").unwrap().unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summary_jobs WHERE status='running'"), 0);
    assert!(summarizer::is_paused(&db.conn().unwrap()).unwrap());
}

#[tokio::test]
async fn queue_order_hold_and_eta() {
    let (_d, cfg, db, _c) = with_mock().await;
    import_paths(&db, &[fixtures().join("tiny.json"), general()]);
    let c = db.conn().unwrap();
    summarizer::plan_checked(&cfg, &mut db.conn().unwrap()).unwrap();
    let tiny: String = c.query_row("SELECT channel_id FROM messages WHERE content LIKE '%ramen tonight%'", [], |r| r.get(0)).unwrap();
    let genl = "910000000000000001".to_string();
    // Default: oldest periods first, so tiny (2024) goes before general.
    let added = summarizer::queue_all(&c).unwrap();
    assert_eq!(added, 2);
    let q = summarizer::queue(&c, 2).unwrap();
    assert_eq!(q.len(), 2);
    summarizer::queue_order(&c, &[genl.clone()]).unwrap();
    let q = summarizer::queue(&c, 2).unwrap();
    assert_eq!(q[0].channel_id, genl);
    assert_eq!(q[1].channel_id, tiny);
    let j = summarizer::claim(&c, 3).unwrap().unwrap();
    assert_eq!(j.channel_id, genl, "claim follows the queue order");
    c.execute("UPDATE summary_jobs SET status='pending', attempts=0", []).unwrap();
    summarizer::set_held(&c, &genl, true).unwrap();
    let j = summarizer::claim(&c, 3).unwrap().unwrap();
    assert_eq!(j.channel_id, tiny, "held chats are skipped");
    c.execute("UPDATE summary_jobs SET status='pending', attempts=0", []).unwrap();
    summarizer::queue_order(&c, &[tiny.clone(), genl.clone()]).unwrap();
    // queue_all releases holds and resumes.
    summarizer::set_paused(&c, true).unwrap();
    summarizer::queue_all(&c).unwrap();
    assert!(!summarizer::is_paused(&c).unwrap());
    assert!(summarizer::queue(&c, 2).unwrap().iter().all(|r| !r.held));
    // ETA appears once there is timing data.
    assert!(summarizer::queue(&c, 2).unwrap()[0].eta_secs.is_none());
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.run(true, Some(4)).await.unwrap();
    let q = summarizer::queue(&c, 2).unwrap();
    assert_eq!(q[0].channel_id, tiny);
    assert_eq!(q[0].done, 4, "the first chat in the queue went first");
    assert!(q.iter().filter(|r| r.pending > 0).all(|r| r.eta_secs.is_some()), "{q:?}");
}

#[tokio::test]
async fn upgrade_requeues_old_markdown_summaries() {
    let (_d, cfg, db, _c) = with_mock().await;
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    s.run(true, None).await.unwrap();
    // Pretend two were made by the old (Markdown only) summarizer.
    db.conn().unwrap().execute("UPDATE summaries SET data_json=NULL WHERE level='day' AND period IN ('2024-03-04','2024-03-05')", []).unwrap();
    // Nothing is redone automatically...
    s.startup().unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summary_jobs WHERE status='pending'"), 0);
    // ...only when asked.
    assert_eq!(summarizer::upgrade_old(&db.conn().unwrap()).unwrap(), 2);
    s.run(true, None).await.unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summaries WHERE data_json IS NULL"), 0);
}

#[tokio::test]
async fn cloud_only_with_switch_master_and_opt_in() {
    use axum::{routing::post, Json, Router};
    use std::sync::atomic::AtomicU64;
    let hits = std::sync::Arc::new(AtomicU64::new(0));
    let h2 = hits.clone();
    let app = Router::new().fallback(post(move || {
        let h = h2.clone();
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            let content = serde_json::json!({"overview": "cloud summary", "topics": [{"title": "t", "detail": "d"}], "events": [], "people": [], "quotes": [], "tone": "calm"}).to_string();
            Json(serde_json::json!({"choices": [{"message": {"role": "assistant", "content": content}}]}))
        }
    }));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let (_d, mut cfg, db, counters) = with_mock().await;
    for p in cfg.cloud.providers.values_mut() {
        p.base_url = format!("http://{addr}");
    }
    cfg.cloud.keys.insert("featherless".into(), discord_analyzer::llm::secret::Secret::new("fl-test-key".into()));
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let c = db.conn().unwrap();
    let ch: String = c.query_row("SELECT channel_id FROM messages LIMIT 1", [], |r| r.get(0)).unwrap();
    let is_cloud = |cfg: &discord_analyzer::config::Config| matches!(summarizer::provider_for(cfg, &c, &ch), discord_analyzer::llm::Provider::Cloud(_));
    // Default: off.
    assert!(!cfg.summarizer.use_cloud);
    assert!(!is_cloud(&cfg));
    // Any one or two of the three switches is not enough.
    for (sw, master, opt) in [(true, false, false), (true, true, false), (true, false, true), (false, true, true)] {
        let mut c2 = cfg.clone();
        c2.summarizer.use_cloud = sw;
        c2.cloud.enabled = master;
        discord_analyzer::privacy::set_opt_in(&c, &ch, opt).unwrap();
        assert!(!is_cloud(&c2), "{sw} {master} {opt}");
    }
    let mut on = cfg.clone();
    on.summarizer.use_cloud = true;
    on.cloud.enabled = true;
    discord_analyzer::privacy::set_opt_in(&c, &ch, true).unwrap();
    assert!(is_cloud(&on));
    // End to end: the opted-in chat goes to the cloud, nothing to Ollama.
    let s = Summarizer::new(on, db.clone(), Default::default());
    s.startup().unwrap();
    s.run(true, None).await.unwrap();
    assert!(hits.load(Ordering::SeqCst) >= 1);
    assert_eq!(counters.chat.load(Ordering::SeqCst), 0);
    let model: String = c.query_row("SELECT model FROM summaries WHERE level='day' LIMIT 1", [], |r| r.get(0)).unwrap();
    assert!(model.starts_with("cloud:featherless"), "{model}");
}

#[tokio::test]
async fn summarizer_yields_to_a_local_smart_run() {
    use discord_analyzer::agent::GpuGuard;
    let (_d, cfg, db, counters) = with_mock().await;
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    s.smart_start();
    let r = tokio::time::timeout(std::time::Duration::from_millis(800), s.run(true, None)).await;
    assert!(r.is_err(), "holds while the smart model has the GPU");
    assert_eq!(counters.chat.load(Ordering::SeqCst), 0);
    s.smart_end();
    let s2 = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s2.startup().unwrap();
    assert_eq!(s2.run(true, None).await.unwrap(), 9);
}
