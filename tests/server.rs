mod common;
use common::*;
use discord_analyzer::{embed::EmbedHandle, server, summarizer::Summarizer};
use std::sync::Arc;

async fn spawn() -> (tempfile::TempDir, String, discord_analyzer::db::Db) {
    let (d, mut cfg, db) = setup();
    cfg.ollama.url = "http://127.0.0.1:1".into();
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

#[tokio::test]
async fn api_basics_and_security_headers() {
    let (_d, base, _db) = spawn().await;
    let c = reqwest::Client::new();
    let r = c.get(format!("{base}/api/guilds")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let csp = r.headers()["content-security-policy"].to_str().unwrap().to_string();
    assert!(csp.contains("img-src 'self' data:") && csp.contains("connect-src 'self'"), "{csp}");
    assert!(r.headers().get("access-control-allow-origin").is_none());
    let g: serde_json::Value = r.json().await.unwrap();
    assert_eq!(g[0]["channels"][0]["message_count"], 10);
    let m: serde_json::Value = c.get(format!("{base}/api/channels/500/messages?limit=5")).send().await.unwrap().json().await.unwrap();
    assert_eq!(m.as_array().unwrap().len(), 5);
    let s: serde_json::Value = c.get(format!("{base}/api/search?q=ramen&channel=500")).send().await.unwrap().json().await.unwrap();
    assert_eq!(s["hits"].as_array().unwrap().len(), 3);
    let st: serde_json::Value = c.get(format!("{base}/api/stats?channel=500&tz_offset_secs=0")).send().await.unwrap().json().await.unwrap();
    assert_eq!(st["totals"]["messages"], 10);
    // SPA fallback.
    assert_eq!(c.get(format!("{base}/some/route")).send().await.unwrap().text().await.unwrap(), "<html>app</html>");
}

#[tokio::test]
async fn dns_rebinding_and_csrf_are_blocked() {
    let (_d, base, _db) = spawn().await;
    let c = reqwest::Client::new();
    let r = c.get(format!("{base}/api/guilds")).header("host", "evil.example:8484").send().await.unwrap();
    assert_eq!(r.status(), 421);
    // Write without the client header.
    let r = c.post(format!("{base}/api/summarizer/pause")).send().await.unwrap();
    assert_eq!(r.status(), 403);
    // Cross-origin write even with the header.
    let r = c.post(format!("{base}/api/summarizer/pause")).header("x-da-client", "1").header("origin", "https://evil.example").send().await.unwrap();
    assert_eq!(r.status(), 403);
    let host = base.trim_start_matches("http://").to_string();
    let r = c.post(format!("{base}/api/summarizer/pause")).header("x-da-client", "1").header("origin", format!("http://{host}")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    // Cloud gating surfaces as 403 through the API.
    let r = c
        .post(format!("{base}/api/ask"))
        .header("x-da-client", "1")
        .json(&serde_json::json!({"question": "ramen", "provider": "cloud:openai", "confirm_cloud": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    // Oversized body.
    let big = "x".repeat(2 << 20);
    let r = c.post(format!("{base}/api/ask")).header("x-da-client", "1").header("content-type", "application/json").body(format!("{{\"question\":\"{big}\"}}")).send().await.unwrap();
    assert_eq!(r.status(), 413);
}

#[tokio::test]
async fn delete_chat_removes_everything_local() {
    let (_d, base, db) = spawn().await;
    // Qdrant unreachable in this test -> delete refuses rather than half-deleting.
    let c = reqwest::Client::new();
    let r = c.delete(format!("{base}/api/channels/500")).header("x-da-client", "1").send().await.unwrap();
    assert_eq!(r.status(), 500);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages"), 10);
}
