//! Fixes for Emilia's round 9 QA notes: leases on running summary jobs
//! (BUG-1), ETA after cache-hit runs (BUG-2), Stop keeps the partial answer
//! (BUG-3), missing ids are 404 (BUG-4), failed Ask does not duplicate the
//! question (O-3), queue order by real recency, mock-ollama loopback.
mod common;
use common::*;
use discord_analyzer::{mock_ollama, mock_ollama::MockOptions, server, summarizer::{self, Summarizer}, embed::EmbedHandle};
use serde_json::{json, Value};
use std::sync::Arc;

async fn serve_with(o: MockOptions) -> (tempfile::TempDir, String, discord_analyzer::db::Db) {
    let (d, mut cfg, db) = setup();
    let (addr, _) = mock_ollama::spawn_with("127.0.0.1:0", o).await.unwrap();
    cfg.ollama.url = format!("http://{addr}");
    cfg.qdrant.url = "http://127.0.0.1:1".into();
    cfg.server.frontend_dir = d.path().join("dist");
    std::fs::create_dir_all(&cfg.server.frontend_dir).unwrap();
    std::fs::write(cfg.server.frontend_dir.join("index.html"), "<html>app</html>").unwrap();
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let embed = EmbedHandle::default();
    let st = server::AppState { base: Arc::new(cfg.clone()), db: db.clone(), summ: Summarizer::new(cfg, db.clone(), embed.active.clone()), embed };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, server::router(st)).await.unwrap() });
    (d, format!("http://{addr}"), db)
}

async fn post(base: &str, path: &str, body: Value) -> reqwest::Response {
    reqwest::Client::new().post(format!("{base}{path}")).header("x-da-client", "1").json(&body).send().await.unwrap()
}

async fn sse(mut r: reqwest::Response) -> Vec<(String, Value)> {
    let mut buf = String::new();
    while let Some(c) = r.chunk().await.unwrap() {
        buf.push_str(&String::from_utf8_lossy(&c));
    }
    let mut ev = vec![];
    for block in buf.split("\n\n") {
        let mut name = String::new();
        let mut data = String::new();
        for line in block.lines() {
            if let Some(x) = line.strip_prefix("event:") { name = x.trim().into(); }
            if let Some(x) = line.strip_prefix("data:") { data.push_str(x.trim()); }
        }
        if !data.is_empty() { ev.push((name, serde_json::from_str(&data).unwrap())); }
    }
    ev
}

// ---------- BUG-1 ----------

fn plan(db: &discord_analyzer::db::Db, cfg: &discord_analyzer::config::Config) {
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
}

fn job_status(db: &discord_analyzer::db::Db, id: i64) -> String {
    db.conn().unwrap().query_row("SELECT status FROM summary_jobs WHERE id=?1", [id], |r| r.get(0)).unwrap()
}

#[test]
fn recover_leaves_jobs_of_a_live_owner_alone_and_requeues_dead_ones() {
    let (_d, cfg, db) = setup();
    import_paths(&db, &[fixtures().join("tiny.json")]);
    plan(&db, &cfg);
    let c = db.conn().unwrap();
    let ids: Vec<i64> = c.prepare("SELECT id FROM summary_jobs ORDER BY id LIMIT 3").unwrap().query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
    let now = discord_analyzer::db::now_ms();
    // Job 0: owned by this (live) process, fresh heartbeat.
    c.execute("UPDATE summary_jobs SET status='running', owner_pid=?2, heartbeat_ms=?3 WHERE id=?1", rusqlite::params![ids[0], std::process::id() as i64, now]).unwrap();
    // Job 1: owned by a dead pid (pid 2^22 is above the default pid_max range on Linux... use a very large one).
    c.execute("UPDATE summary_jobs SET status='running', owner_pid=4194303, heartbeat_ms=?2 WHERE id=?1", rusqlite::params![ids[1], now]).unwrap();
    // Job 2: live pid but heartbeat long stale.
    c.execute("UPDATE summary_jobs SET status='running', owner_pid=?2, heartbeat_ms=?3 WHERE id=?1", rusqlite::params![ids[2], std::process::id() as i64, now - summarizer::LEASE_STALE_MS - 1000]).unwrap();
    let n = summarizer::recover(&c).unwrap();
    assert_eq!(n, 2);
    assert_eq!(job_status(&db, ids[0]), "running", "live owner's job untouched");
    assert_eq!(job_status(&db, ids[1]), "pending");
    assert_eq!(job_status(&db, ids[2]), "pending");
}

#[test]
fn plan_only_never_touches_running_jobs() {
    let (_d, cfg, db) = setup();
    import_paths(&db, &[fixtures().join("tiny.json")]);
    plan(&db, &cfg);
    let c = db.conn().unwrap();
    // A dead owner's job: plan-only still must not re-queue it.
    c.execute("UPDATE summary_jobs SET status='running', owner_pid=4194303, heartbeat_ms=0 WHERE id=(SELECT MIN(id) FROM summary_jobs)", []).unwrap();
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.plan_only().unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM summary_jobs WHERE status='running'"), 1);
}

#[tokio::test]
async fn claimed_jobs_carry_the_owner_pid() {
    let (_d, cfg, db, _cnt) = {
        let (d, mut cfg, db) = setup();
        let (addr, counters) = mock_ollama::spawn("127.0.0.1:0").await.unwrap();
        cfg.ollama.url = format!("http://{addr}");
        (d, cfg, db, counters)
    };
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    s.run(true, Some(1)).await.unwrap();
    let owners: Vec<Option<i64>> = db.conn().unwrap().prepare("SELECT owner_pid FROM summary_jobs WHERE status='done'").unwrap().query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
    assert!(!owners.is_empty());
    assert!(owners.iter().all(|o| o.is_none()), "finished jobs release the lease");
}

// ---------- BUG-2 ----------

#[tokio::test]
async fn eta_ignores_jobs_that_made_no_model_calls() {
    let (_d, mut cfg, db) = setup();
    let (addr, _) = mock_ollama::spawn_with("127.0.0.1:0", MockOptions { latency_ms: 30, ..Default::default() }).await.unwrap();
    cfg.ollama.url = format!("http://{addr}");
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let s = Summarizer::new(cfg.clone(), db.clone(), Default::default());
    s.startup().unwrap();
    s.run(true, None).await.unwrap();
    let c = db.conn().unwrap();
    let avg1 = summarizer::avg_job_secs(&c).unwrap().expect("real jobs recorded");
    assert!(avg1 > 0.02, "{avg1}");
    // Re-run everything from the cache: durations must not be overwritten.
    c.execute("UPDATE summary_jobs SET status='pending'", []).unwrap();
    c.execute("DELETE FROM summaries", []).unwrap();
    s.run(true, None).await.unwrap();
    let avg2 = summarizer::avg_job_secs(&c).unwrap().expect("kept");
    assert!((avg2 - avg1).abs() < 1e-9, "cache-hit re-run changed the average: {avg1} -> {avg2}");
}

// ---------- BUG-3 ----------

async fn stop_after_tokens(mode: &str) -> (Vec<(String, Value)>, String, i64) {
    let (_d, base, db) = serve_with(MockOptions { token_ms: 150.0, output_tokens: Some(40), ..Default::default() }).await;
    let mut resp = post(&base, "/api/ask/stream", json!({"question": "ramen", "mode": mode})).await;
    let run = resp.headers()["x-da-run"].to_str().unwrap().to_string();
    let conv: i64 = resp.headers()["x-da-conversation"].to_str().unwrap().parse().unwrap();
    let mut buf = String::new();
    let mut tokens = 0;
    while let Some(c) = resp.chunk().await.unwrap() {
        buf.push_str(&String::from_utf8_lossy(&c));
        tokens = buf.matches("event: token").count();
        if tokens >= 2 { break; }
    }
    post(&base, &format!("/api/ask/cancel/{run}"), json!({})).await;
    while let Some(c) = resp.chunk().await.unwrap() {
        buf.push_str(&String::from_utf8_lossy(&c));
    }
    let mut ev = vec![];
    for block in buf.split("\n\n") {
        let mut name = String::new();
        let mut data = String::new();
        for line in block.lines() {
            if let Some(x) = line.strip_prefix("event:") { name = x.trim().into(); }
            if let Some(x) = line.strip_prefix("data:") { data.push_str(x.trim()); }
        }
        if !data.is_empty() { ev.push((name, serde_json::from_str(&data).unwrap())); }
    }
    let stored: String = db.conn().unwrap().query_row("SELECT content FROM conv_messages WHERE conversation_id=?1 AND role='assistant' ORDER BY id DESC LIMIT 1", [conv], |r| r.get(0)).unwrap_or_default();
    (ev, stored, tokens as i64)
}

#[tokio::test]
async fn stop_keeps_the_partial_answer_fast_and_smart() {
    for mode in ["fast", "smart"] {
        let (ev, stored, _) = stop_after_tokens(mode).await;
        let streamed: String = ev.iter().filter(|(n, _)| n == "token").map(|(_, d)| d["text"].as_str().unwrap_or("").to_string()).collect();
        assert!(!streamed.trim().is_empty(), "{mode}: some tokens streamed");
        let done = ev.iter().find(|(n, _)| n == "done").map(|(_, d)| d.clone()).expect("done event");
        assert_eq!(done["stopped"], true);
        assert!(!done["answer"].as_str().unwrap().trim().is_empty(), "{mode}: done.answer kept: {done}");
        assert!(streamed.starts_with(done["answer"].as_str().unwrap().trim_end()) || done["answer"].as_str().unwrap().starts_with(streamed.trim_end()), "{mode}");
        assert!(!done["sources"].as_array().unwrap().is_empty(), "{mode}: sources kept");
        assert!(!stored.trim().is_empty(), "{mode}: stored partial answer");
    }
}

// ---------- BUG-4 ----------

#[tokio::test]
async fn missing_ids_are_404() {
    let (_d, base, _db) = serve_with(MockOptions::default()).await;
    let r = reqwest::get(format!("{base}/api/messages/999999")).await.unwrap();
    assert_eq!(r.status(), 404, "{}", r.text().await.unwrap());
    let r = post(&base, "/api/ask/stream", json!({"question": "", "regenerate": true, "conversation_id": 99999})).await;
    assert_eq!(r.status(), 404);
    let r = reqwest::get(format!("{base}/api/conversations/99999")).await.unwrap();
    assert_eq!(r.status(), 404);
    let r = reqwest::get(format!("{base}/api/summaries/item?channel=500&level=day&period=1999-01-01")).await.unwrap();
    assert_eq!(r.status(), 404);
}

// ---------- O-3 ----------

#[tokio::test]
async fn failed_ask_does_not_leave_or_duplicate_the_question() {
    let (_d, mut cfg, db) = setup();
    // Ollama that is down: connection refused.
    cfg.ollama.url = "http://127.0.0.1:1".into();
    cfg.qdrant.url = "http://127.0.0.1:1".into();
    cfg.server.frontend_dir = std::env::temp_dir();
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let embed = EmbedHandle::default();
    let st = server::AppState { base: Arc::new(cfg.clone()), db: db.clone(), summ: Summarizer::new(cfg, db.clone(), embed.active.clone()), embed };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, server::router(st)).await.unwrap() });
    let mut conv: Option<i64> = None;
    for _ in 0..3 {
        // Retry in the same conversation (as the UI does).
        let resp = post(&base, "/api/ask/stream", json!({"question": "ramen?", "mode": "fast", "conversation_id": conv})).await;
        conv = resp.headers().get("x-da-conversation").and_then(|v| v.to_str().ok()).and_then(|s| s.parse::<i64>().ok()).or(conv);
        let ev = sse(resp).await;
        assert!(ev.iter().any(|(n, _)| n == "error"), "{ev:?}");
    }
    assert_eq!(count(&db, "SELECT COUNT(*) FROM conv_messages WHERE role='user'"), 0, "no unanswered duplicate questions");
}

// ---------- UI nits: Cancel shows "Cancelled", Pause shows "Paused" ----------

#[tokio::test]
async fn cancel_marks_the_summarizer_cancelled_until_resumed() {
    let (_d, base, _db) = serve_with(MockOptions::default()).await;
    let st = |b: &str| { let b = b.to_string(); async move { reqwest::get(format!("{b}/api/summarizer/status")).await.unwrap().json::<Value>().await.unwrap() } };
    post(&base, "/api/summarizer/pause", json!({})).await;
    let s = st(&base).await;
    assert_eq!((s["status"]["paused"].as_bool(), s["cancelled"].as_bool()), (Some(true), Some(false)));
    post(&base, "/api/summarizer/cancel", json!({})).await;
    let s = st(&base).await;
    assert_eq!((s["status"]["paused"].as_bool(), s["cancelled"].as_bool()), (Some(true), Some(true)));
    post(&base, "/api/summarizer/resume", json!({})).await;
    let s = st(&base).await;
    assert_eq!((s["status"]["paused"].as_bool(), s["cancelled"].as_bool()), (Some(false), Some(false)));
}

// ---------- NEW-1: a failed regenerate keeps the previous answer ----------

async fn conv_rows(base: &str, conv: i64) -> Vec<Value> {
    let c: Value = reqwest::get(format!("{base}/api/conversations/{conv}")).await.unwrap().json().await.unwrap();
    c["messages"].as_array().cloned().unwrap_or_default()
}

/// A server whose local mock works and whose cloud endpoint is unreachable.
async fn serve_cloud_down() -> (tempfile::TempDir, String, discord_analyzer::db::Db) {
    let (d, mut cfg, db) = setup();
    let (addr, _) = mock_ollama::spawn_with("127.0.0.1:0", MockOptions::default()).await.unwrap();
    cfg.ollama.url = format!("http://{addr}");
    cfg.qdrant.url = "http://127.0.0.1:1".into();
    cfg.server.frontend_dir = d.path().join("dist");
    std::fs::create_dir_all(&cfg.server.frontend_dir).unwrap();
    std::fs::write(cfg.server.frontend_dir.join("index.html"), "<html>app</html>").unwrap();
    cfg.cloud.enabled = true;
    for pr in cfg.cloud.providers.values_mut() {
        pr.base_url = "http://127.0.0.1:1".into();
    }
    cfg.cloud.keys.insert("featherless".into(), discord_analyzer::llm::secret::Secret::new("fl-test-key".into()));
    import_paths(&db, &[fixtures().join("tiny.json")]);
    {
        let c = db.conn().unwrap();
        let ids: Vec<String> = c.prepare("SELECT id FROM channels").unwrap().query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
        for id in ids {
            discord_analyzer::privacy::set_opt_in(&c, &id, true).unwrap();
        }
    }
    let embed = EmbedHandle::default();
    let st = server::AppState { base: Arc::new(cfg.clone()), db: db.clone(), summ: Summarizer::new(cfg, db.clone(), embed.active.clone()), embed };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, server::router(st)).await.unwrap() });
    (d, base, db)
}

#[tokio::test]
async fn failed_regenerate_keeps_the_previous_answer() {
    let (_d, base, _db) = serve_cloud_down().await;
    let resp = post(&base, "/api/ask/stream", json!({"question": "ramen?", "mode": "fast"})).await;
    let conv: i64 = resp.headers()["x-da-conversation"].to_str().unwrap().parse().unwrap();
    let ev = sse(resp).await;
    assert!(ev.iter().any(|(n, _)| n == "done"), "{ev:?}");
    let before = conv_rows(&base, conv).await;
    assert_eq!(before.len(), 2, "{before:?}");
    let ev = sse(post(&base, "/api/ask/stream", json!({"question": "", "mode": "fast", "provider": "cloud", "confirm_cloud": true, "regenerate": true, "conversation_id": conv})).await).await;
    assert!(ev.iter().any(|(n, _)| n == "error"), "{ev:?}");
    let after = conv_rows(&base, conv).await;
    assert_eq!(after, before, "the old answer stays exactly as it was");
}

#[tokio::test]
async fn stopped_regenerate_keeps_the_partial_as_the_new_answer() {
    let (_d, base, db) = serve_with(MockOptions { token_ms: 150.0, output_tokens: Some(40), ..Default::default() }).await;
    let resp = post(&base, "/api/ask/stream", json!({"question": "ramen?", "mode": "fast"})).await;
    let conv: i64 = resp.headers()["x-da-conversation"].to_str().unwrap().parse().unwrap();
    sse(resp).await;
    db.conn().unwrap().execute("UPDATE conv_messages SET content='OLD ANSWER' WHERE conversation_id=?1 AND role='assistant'", [conv]).unwrap();
    let mut resp = post(&base, "/api/ask/stream", json!({"question": "", "mode": "fast", "regenerate": true, "conversation_id": conv})).await;
    let run = resp.headers()["x-da-run"].to_str().unwrap().to_string();
    let mut buf = String::new();
    while let Some(c) = resp.chunk().await.unwrap() {
        buf.push_str(&String::from_utf8_lossy(&c));
        if buf.matches("event: token").count() >= 2 { break; }
    }
    post(&base, &format!("/api/ask/cancel/{run}"), json!({})).await;
    while let Some(c) = resp.chunk().await.unwrap() {
        buf.push_str(&String::from_utf8_lossy(&c));
    }
    let rows = conv_rows(&base, conv).await;
    assert_eq!(rows.len(), 2, "one question, one answer: {rows:?}");
    let a = &rows[1];
    assert_eq!(a["role"], "assistant");
    assert_eq!(a["stopped"], true);
    let text = a["content"].as_str().unwrap();
    assert!(!text.trim().is_empty() && text != "OLD ANSWER", "{text}");
}

#[tokio::test]
async fn successful_regenerate_replaces_the_old_answer() {
    let (_d, base, _db) = serve_with(MockOptions::default()).await;
    let resp = post(&base, "/api/ask/stream", json!({"question": "ramen?", "mode": "fast"})).await;
    let conv: i64 = resp.headers()["x-da-conversation"].to_str().unwrap().parse().unwrap();
    sse(resp).await;
    let old_id = conv_rows(&base, conv).await[1]["id"].as_i64().unwrap();
    let ev = sse(post(&base, "/api/ask/stream", json!({"question": "", "mode": "fast", "regenerate": true, "conversation_id": conv})).await).await;
    assert!(ev.iter().any(|(n, _)| n == "done"), "{ev:?}");
    let rows = conv_rows(&base, conv).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[1]["id"].as_i64(), Some(old_id), "the new answer takes the old row's place");
}

// ---------- N-2: consistent missing-id handling ----------

#[tokio::test]
async fn missing_id_codes_and_messages_are_consistent() {
    let (_d, base, db) = serve_with(MockOptions::default()).await;
    let r = reqwest::get(format!("{base}/api/summaries/item?channel=500&level=day&period=1999-01-01")).await.unwrap();
    assert_eq!(r.status(), 404);
    let t = r.text().await.unwrap();
    assert!(!t.contains("Query returned no rows"), "{t}");
    let r = reqwest::get(format!("{base}/api/media/999999/0")).await.unwrap();
    assert_eq!(r.status(), 404);
    let t = r.text().await.unwrap();
    assert!(!t.contains("Query returned no rows"), "{t}");
    let cl = reqwest::Client::new();
    let r = cl.post(format!("{base}/api/conversations/99999")).header("x-da-client", "1").json(&json!({"title": "x"})).send().await.unwrap();
    assert_eq!(r.status(), 404);
    let r = cl.post(format!("{base}/api/conversations/messages/999999/feedback")).header("x-da-client", "1").json(&json!({"value": 1})).send().await.unwrap();
    assert_eq!(r.status(), 404, "{}", r.text().await.unwrap());
    // Delete stays idempotent (see conv_delete).
    let r = cl.delete(format!("{base}/api/conversations/99999")).header("x-da-client", "1").send().await.unwrap();
    assert_eq!(r.status(), 200);
    // Existing conversation without an answer.
    let resp = post(&base, "/api/ask/stream", json!({"question": "ramen?", "mode": "fast"})).await;
    let conv: i64 = resp.headers()["x-da-conversation"].to_str().unwrap().parse().unwrap();
    sse(resp).await;
    db.conn().unwrap().execute("DELETE FROM conv_messages WHERE conversation_id=?1 AND role='assistant'", [conv]).unwrap();
    let r = post(&base, "/api/ask/stream", json!({"question": "", "regenerate": true, "conversation_id": conv})).await;
    assert_eq!(r.status(), 409);
    assert!(r.text().await.unwrap().contains("Nothing to regenerate"));
}

#[tokio::test]
async fn smart_plan_is_saved_and_returned_in_history() {
    let (_d, base, _db) = serve_with(MockOptions::default()).await;
    let resp = post(&base, "/api/ask/stream", json!({"question": "ramen?", "mode": "smart"})).await;
    let conv: i64 = resp.headers()["x-da-conversation"].to_str().unwrap().parse().unwrap();
    let ev = sse(resp).await;
    let plan = ev.iter().find(|(n, _)| n == "plan").map(|(_, d)| d["text"].as_str().unwrap_or("").to_string());
    let rows = conv_rows(&base, conv).await;
    let a = rows.iter().find(|m| m["role"] == "assistant").unwrap();
    assert!(plan.as_deref().is_some_and(|p| !p.trim().is_empty()), "smart run sent a plan: {ev:?}");
    assert_eq!(a["plan"].as_str().map(|s| s.to_string()), plan, "{rows:?}");
}
