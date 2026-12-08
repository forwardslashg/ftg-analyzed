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
    drop(s1);

    // "Restart": a new summarizer re-queues the interrupted job and finishes.
    let s2 = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    let (recovered, _) = s2.startup().unwrap();
    assert_eq!(recovered, 1);
    let n2 = s2.run(true, None).await.unwrap();
    assert_eq!(n1 + n2, 9, "4 days + 3 weeks + 2 months");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summary_jobs WHERE status='done'"), 9);
    // No job ran twice: exactly one LLM call per job.
    assert_eq!(counters.chat.load(Ordering::SeqCst), 9);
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
    assert_eq!(counters.chat.load(Ordering::SeqCst), 9);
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
    assert_eq!(counters.chat.load(Ordering::SeqCst) - before, 3);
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
            Ok(summarizer::Job { id: r.get(0)?, channel_id: r.get(1)?, level: r.get(2)?, period: r.get(3)?, start: r.get(4)?, end: r.get(5)? })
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
