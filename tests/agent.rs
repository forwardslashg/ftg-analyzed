//! Ask streaming: Fast and Smart (agent loop) modes against the mock Ollama.
mod common;
use common::*;
use discord_analyzer::{embed::EmbedHandle, mock_ollama, mock_ollama::MockOptions, server, summarizer::Summarizer};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;

struct Rig {
    _d: tempfile::TempDir,
    base: String,
    db: discord_analyzer::db::Db,
    counters: Arc<mock_ollama::Counters>,
}

async fn rig_with(o: MockOptions, tweak: impl FnOnce(&mut discord_analyzer::config::Config)) -> Rig {
    let (d, mut cfg, db) = setup();
    let (addr, counters) = mock_ollama::spawn_with("127.0.0.1:0", o).await.unwrap();
    cfg.ollama.url = format!("http://{addr}");
    cfg.qdrant.url = "http://127.0.0.1:1".into(); // keyword-only search
    cfg.server.frontend_dir = d.path().join("dist");
    std::fs::create_dir_all(&cfg.server.frontend_dir).unwrap();
    std::fs::write(cfg.server.frontend_dir.join("index.html"), "<html>app</html>").unwrap();
    tweak(&mut cfg);
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let embed = EmbedHandle::default();
    let st = server::AppState { base: Arc::new(cfg.clone()), db: db.clone(), summ: Summarizer::new(cfg, db.clone(), embed.active.clone()), embed };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, server::router(st)).await.unwrap() });
    Rig { _d: d, base: format!("http://{addr}"), db, counters }
}

async fn rig() -> Rig {
    rig_with(MockOptions::default(), |_| {}).await
}

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

async fn post(base: &str, path: &str, body: Value) -> reqwest::Response {
    client().post(format!("{base}{path}")).header("x-da-client", "1").json(&body).send().await.unwrap()
}

/// Reads a whole SSE response into (event, data) pairs.
async fn events(mut r: reqwest::Response) -> Vec<(String, Value)> {
    let mut buf = String::new();
    while let Some(c) = r.chunk().await.unwrap() {
        buf.push_str(&String::from_utf8_lossy(&c));
    }
    parse(&buf)
}

fn parse(buf: &str) -> Vec<(String, Value)> {
    let mut out = vec![];
    for block in buf.split("\n\n") {
        let mut ev = String::new();
        let mut data = String::new();
        for line in block.lines() {
            if let Some(x) = line.strip_prefix("event:") {
                ev = x.trim().to_string();
            } else if let Some(x) = line.strip_prefix("data:") {
                data.push_str(x.trim_start());
            }
        }
        if !ev.is_empty() {
            out.push((ev, serde_json::from_str(&data).unwrap_or(Value::Null)));
        }
    }
    out
}

fn of<'a>(ev: &'a [(String, Value)], name: &str) -> Vec<&'a Value> {
    ev.iter().filter(|(e, _)| e == name).map(|(_, v)| v).collect()
}

fn check_citations(db: &discord_analyzer::db::Db, answer: &str, sources: &[Value]) {
    let re = regex::Regex::new(r"\[(\d+)").unwrap();
    for c in re.captures_iter(answer) {
        let n: usize = c[1].parse().unwrap();
        assert!(n >= 1 && n <= sources.len(), "citation [{n}] with {} sources: {answer}", sources.len());
    }
    for (i, s) in sources.iter().enumerate() {
        assert_eq!(s["n"].as_u64().unwrap() as usize, i + 1, "sources are numbered 1..n in order");
        if let Some(r) = s["anchor_rowid"].as_i64() {
            assert_eq!(count(db, &format!("SELECT COUNT(*) FROM messages WHERE rowid={r}")), 1);
            assert!(s["message_rowids"].as_array().unwrap().iter().any(|x| x.as_i64() == Some(r)));
        }
    }
}

#[tokio::test]
async fn fast_mode_streams_tokens_with_valid_citations() {
    let r = rig().await;
    let resp = post(&r.base, "/api/ask/stream", json!({"question": "ramen", "mode": "fast"})).await;
    assert_eq!(resp.status(), 200);
    assert!(resp.headers()["content-type"].to_str().unwrap().starts_with("text/event-stream"));
    let ev = events(resp).await;
    assert_eq!(ev[0].0, "meta");
    assert_eq!(ev[0].1["mode"], "fast");
    assert_eq!(ev[0].1["left_machine"], false);
    let tokens = of(&ev, "token");
    assert!(tokens.len() > 1, "streamed in pieces: {}", tokens.len());
    let done = of(&ev, "done")[0];
    let streamed: String = tokens.iter().map(|t| t["text"].as_str().unwrap()).collect();
    assert!(streamed.contains("Mock answer"), "{streamed}");
    let sources = done["sources"].as_array().unwrap();
    assert!(!sources.is_empty());
    check_citations(&r.db, done["answer"].as_str().unwrap(), sources);
    assert!(r.counters.chat_stream.load(Ordering::SeqCst) >= 1);
    assert_eq!(r.counters.agent_steps.load(Ordering::SeqCst), 0, "fast mode has no agent steps");
    // Saved: one conversation with the question and the answer.
    assert_eq!(count(&r.db, "SELECT COUNT(*) FROM conversations"), 1);
    assert_eq!(count(&r.db, "SELECT COUNT(*) FROM conv_messages"), 2);
}

#[tokio::test]
async fn smart_mode_runs_tools_streams_thinking_and_cites() {
    let r = rig().await;
    let resp = post(&r.base, "/api/ask/stream", json!({"question": "ramen", "mode": "smart"})).await;
    assert_eq!(resp.status(), 200);
    let ev = events(resp).await;
    let meta = &ev[0].1;
    assert_eq!(meta["mode"], "smart");
    assert_eq!(meta["model"], "qwen3.5:9b");
    assert_eq!(meta["provider"], "local:qwen3.5:9b", "the label names the smart model");
    assert_eq!(of(&ev, "plan").len(), 1);
    let steps: Vec<&Value> = of(&ev, "step").into_iter().filter(|s| s["step"]["done"] == true).collect();
    let actions: Vec<&str> = steps.iter().map(|s| s["step"]["action"].as_str().unwrap()).collect();
    assert_eq!(actions, ["search", "summaries", "stats", "context", "answer"], "{actions:?}");
    assert!(steps[0]["step"]["label"].as_str().unwrap().starts_with("Searching 'ramen'"));
    assert!(!of(&ev, "thinking").is_empty(), "thinking is streamed");
    assert!(!of(&ev, "token").is_empty());
    let done = of(&ev, "done")[0];
    check_citations(&r.db, done["answer"].as_str().unwrap(), done["sources"].as_array().unwrap());
    assert_eq!(r.counters.agent_steps.load(Ordering::SeqCst), 5);
    // The 9b was used with thinking; the 4b chat model was unloaded first (8 GB).
    assert!(r.counters.unloads.load(Ordering::SeqCst) >= 1);
    assert!(r.counters.models.lock().unwrap().iter().any(|m| m == "qwen3.5:9b"));
    // Saved with steps and thinking.
    let (steps_json, thinking): (String, String) = r
        .db
        .conn()
        .unwrap()
        .query_row("SELECT steps_json, thinking FROM conv_messages WHERE role='assistant'", [], |x| Ok((x.get(0)?, x.get(1)?)))
        .unwrap();
    assert!(steps_json.contains("\"context\""));
    assert!(thinking.contains("Mock thinking"));
    assert!(thinking.contains("\n\n"), "steps' thinking is separated");
}

#[tokio::test]
async fn smart_mode_respects_the_step_budget() {
    let r = rig_with(MockOptions { agent_never_answers: true, ..Default::default() }, |c| c.ask.smart_max_steps = 3).await;
    let ev = events(post(&r.base, "/api/ask/stream", json!({"question": "ramen", "mode": "smart"})).await).await;
    let tool_steps = of(&ev, "step").into_iter().filter(|s| s["step"]["done"] == true && s["step"]["action"] != "answer").count();
    assert_eq!(tool_steps, 3);
    assert_eq!(r.counters.agent_steps.load(Ordering::SeqCst), 3);
    assert!(of(&ev, "warning").iter().any(|w| w["text"].as_str().unwrap().contains("step budget")));
    assert!(!of(&ev, "done").is_empty(), "still answers");
    // A per-request budget is clamped too.
    let r2 = rig_with(MockOptions { agent_never_answers: true, ..Default::default() }, |_| {}).await;
    events(post(&r2.base, "/api/ask/stream", json!({"question": "ramen", "mode": "smart", "max_steps": 2})).await).await;
    assert_eq!(r2.counters.agent_steps.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn stop_cancels_the_loop_and_the_ollama_request() {
    let r = rig_with(MockOptions { latency_ms: 3000, slots: 2, ..Default::default() }, |_| {}).await;
    let mut resp = post(&r.base, "/api/ask/stream", json!({"question": "ramen", "mode": "smart"})).await;
    let run = resp.headers()["x-da-run"].to_str().unwrap().to_string();
    let conv: i64 = resp.headers()["x-da-conversation"].to_str().unwrap().parse().unwrap();
    // Wait until the first model request is in flight.
    for _ in 0..100 {
        if r.counters.active.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let t = std::time::Instant::now();
    let c: Value = post(&r.base, &format!("/api/ask/cancel/{run}"), json!({})).await.json().await.unwrap();
    assert_eq!(c["cancelled"], true);
    let mut buf = String::new();
    while let Some(c) = resp.chunk().await.unwrap() {
        buf.push_str(&String::from_utf8_lossy(&c));
    }
    assert!(t.elapsed() < std::time::Duration::from_millis(1500), "stopped without waiting for the model");
    let ev = parse(&buf);
    let done = of(&ev, "done")[0];
    assert_eq!(done["stopped"], true);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(r.counters.aborted.load(Ordering::SeqCst) >= 1, "the Ollama request was closed");
    assert!(r.counters.agent_steps.load(Ordering::SeqCst) <= 1);
    let stopped = count(&r.db, &format!("SELECT COUNT(*) FROM conv_messages WHERE conversation_id={conv} AND role='assistant' AND stopped=1"));
    assert_eq!(stopped, 1);
    // Unknown run: nothing to cancel.
    let c: Value = post(&r.base, "/api/ask/cancel/nope", json!({})).await.json().await.unwrap();
    assert_eq!(c["cancelled"], false);
}

#[tokio::test]
async fn closing_the_stream_cancels_too() {
    let r = rig_with(MockOptions { latency_ms: 3000, slots: 2, ..Default::default() }, |_| {}).await;
    let resp = post(&r.base, "/api/ask/stream", json!({"question": "ramen", "mode": "fast"})).await;
    for _ in 0..100 {
        if r.counters.active.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    drop(resp);
    for _ in 0..100 {
        if r.counters.aborted.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(r.counters.aborted.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn cloud_needs_enabled_opt_in_and_confirm() {
    use axum::{routing::post as p, Json, Router};
    let hits = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let h2 = hits.clone();
    let app = Router::new().fallback(p(move |Json(b): Json<Value>| {
        let h = h2.clone();
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            let sys = b["messages"][0]["content"].as_str().unwrap_or("").to_string();
            let content = if sys.contains("research agent") {
                "<think>plan it</think>{\"thought\": \"done\", \"action\": \"answer\", \"args\": {}}".to_string()
            } else {
                "Cloud answer [1].".to_string()
            };
            Json(json!({"choices": [{"message": {"role": "assistant", "content": content}}]}))
        }
    }));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let cloud_base = format!("http://{addr}");
    let setup_cloud = |enabled: bool| {
        let cb = cloud_base.clone();
        move |c: &mut discord_analyzer::config::Config| {
            c.cloud.enabled = enabled;
            for p in c.cloud.providers.values_mut() {
                p.base_url = cb.clone();
            }
            c.cloud.keys.insert("featherless".into(), discord_analyzer::llm::secret::Secret::new("fl-test-key".into()));
        }
    };
    // Off by default.
    let r = rig().await;
    let resp = post(&r.base, "/api/ask/stream", json!({"question": "ramen", "mode": "smart", "provider": "cloud", "confirm_cloud": true})).await;
    assert_eq!(resp.status(), 403);
    // Enabled but the chat is not opted in.
    let r = rig_with(MockOptions::default(), setup_cloud(true)).await;
    let body = json!({"question": "ramen", "mode": "smart", "provider": "cloud", "confirm_cloud": true, "filters": {"channel": "500"}});
    assert_eq!(post(&r.base, "/api/ask/stream", body.clone()).await.status(), 403);
    // Opted in but not confirmed.
    discord_analyzer::privacy::set_opt_in(&r.db.conn().unwrap(), "500", true).unwrap();
    let mut nc = body.clone();
    nc["confirm_cloud"] = json!(false);
    assert_eq!(post(&r.base, "/api/ask/stream", nc).await.status(), 403);
    assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing left the machine");
    assert_eq!(count(&r.db, "SELECT COUNT(*) FROM conversations"), 0, "refused requests are not saved");
    // All three: goes to the cloud, nothing to Ollama, marked as having left the machine.
    let ev = events(post(&r.base, "/api/ask/stream", body).await).await;
    assert_eq!(ev[0].1["left_machine"], true);
    assert!(ev[0].1["provider"].as_str().unwrap().starts_with("cloud:featherless"));
    assert!(hits.load(Ordering::SeqCst) >= 1);
    assert_eq!(r.counters.chat.load(Ordering::SeqCst), 0);
    assert_eq!(r.counters.unloads.load(Ordering::SeqCst), 0, "no local model juggling for cloud runs");
    assert!(of(&ev, "thinking").iter().any(|t| t["text"] == "plan it"), "<think> from a cloud model is shown as thinking");
    let done = of(&ev, "done")[0];
    assert!(!done["answer"].as_str().unwrap().contains("<think>"));
}

#[tokio::test]
async fn conversations_history_rename_delete_feedback_regenerate() {
    let r = rig().await;
    let resp = post(&r.base, "/api/ask/stream", json!({"question": "ramen place", "mode": "fast"})).await;
    let conv: i64 = resp.headers()["x-da-conversation"].to_str().unwrap().parse().unwrap();
    events(resp).await;
    // Follow-up in the same conversation sees the earlier exchange.
    events(post(&r.base, "/api/ask/stream", json!({"question": "and the CI?", "mode": "fast", "conversation_id": conv})).await).await;
    let list: Value = client().get(format!("{}/api/conversations", r.base)).send().await.unwrap().json().await.unwrap();
    assert_eq!(list["conversations"][0]["title"], "ramen place");
    assert_eq!(list["conversations"][0]["messages"], 4);
    let got: Value = client().get(format!("{}/api/conversations/{conv}", r.base)).send().await.unwrap().json().await.unwrap();
    let msgs = got["messages"].as_array().unwrap();
    assert_eq!(msgs.iter().map(|m| m["role"].as_str().unwrap()).collect::<Vec<_>>(), ["user", "assistant", "user", "assistant"]);
    let last_answer = msgs[3]["id"].as_i64().unwrap();
    // Feedback.
    assert_eq!(post(&r.base, &format!("/api/conversations/messages/{last_answer}/feedback"), json!({"value": -1})).await.status(), 200);
    assert_eq!(count(&r.db, &format!("SELECT feedback FROM conv_messages WHERE id={last_answer}")), -1);
    // Regenerate replaces the last answer, keeps the question.
    events(post(&r.base, "/api/ask/stream", json!({"question": "", "mode": "fast", "conversation_id": conv, "regenerate": true})).await).await;
    assert_eq!(count(&r.db, &format!("SELECT COUNT(*) FROM conv_messages WHERE conversation_id={conv}")), 4);
    // The new answer takes the old row's id (atomic swap, NEW-1).
    assert_eq!(count(&r.db, &format!("SELECT COUNT(*) FROM conv_messages WHERE id={last_answer} AND role='assistant'")), 1);
    // Rename and delete need the write header like every write.
    let no_header = client().post(format!("{}/api/conversations/{conv}", r.base)).json(&json!({"title": "x"})).send().await.unwrap();
    assert_eq!(no_header.status(), 403);
    assert_eq!(post(&r.base, &format!("/api/conversations/{conv}"), json!({"title": "Food talk"})).await.status(), 200);
    let list: Value = client().get(format!("{}/api/conversations", r.base)).send().await.unwrap().json().await.unwrap();
    assert_eq!(list["conversations"][0]["title"], "Food talk");
    let del = client().delete(format!("{}/api/conversations/{conv}", r.base)).header("x-da-client", "1").send().await.unwrap();
    assert_eq!(del.status(), 200);
    assert_eq!(count(&r.db, "SELECT COUNT(*) FROM conv_messages"), 0);
    assert_eq!(client().get(format!("{}/api/conversations/{conv}", r.base)).send().await.unwrap().status(), 404);
    // The stream endpoint is a write too.
    let r2 = client().post(format!("{}/api/ask/stream", r.base)).json(&json!({"question": "x"})).send().await.unwrap();
    assert_eq!(r2.status(), 403);
}

#[test]
fn split_think_separates_reasoning() {
    let (t, a) = discord_analyzer::agent::split_think("<think>hmm</think>\nAnswer [1]");
    assert_eq!((t.as_str(), a.as_str()), ("hmm", "Answer [1]"));
    let (t, a) = discord_analyzer::agent::split_think("plain");
    assert_eq!((t.as_str(), a.as_str()), ("", "plain"));
}
