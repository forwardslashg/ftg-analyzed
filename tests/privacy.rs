mod common;
use axum::{routing::post, Json, Router};
use common::*;
use discord_analyzer::{
    config::Config,
    db::Filters,
    llm::{resolve_provider, secret::{redact, Secret}, ChatMsg, LlmError, Provider},
    privacy, rag,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const KEY: &str = "sk-test-SUPERSECRET-0123456789abcdef";

/// Fake cloud endpoint for all three API shapes. Counts every request.
async fn mock_cloud(fail_with_key_echo: bool) -> (String, Arc<AtomicU64>, Arc<std::sync::Mutex<Vec<Value>>>) {
    let hits = Arc::new(AtomicU64::new(0));
    let seen = Arc::new(std::sync::Mutex::new(vec![]));
    let (h, s) = (hits.clone(), seen.clone());
    let handler = move |headers: axum::http::HeaderMap, uri: axum::http::Uri, Json(b): Json<Value>| {
        let (h, s) = (h.clone(), s.clone());
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            let auth = headers.get("authorization").or(headers.get("x-api-key")).or(headers.get("x-goog-api-key")).map(|v| v.to_str().unwrap().to_string());
            s.lock().unwrap().push(json!({"path": uri.path(), "auth": auth, "body": b}));
            if fail_with_key_echo {
                return (axum::http::StatusCode::UNAUTHORIZED, Json(json!({"error": {"message": format!("Incorrect API key provided: {}", auth.unwrap_or_default())}})));
            }
            (
                axum::http::StatusCode::OK,
                Json(json!({
                    "choices": [{"message": {"content": "cloud says hi [1]"}}],
                    "content": [{"text": "claude says hi"}],
                    "candidates": [{"content": {"parts": [{"text": "gemini says hi"}]}}]
                })),
            )
        }
    };
    let app = Router::new().fallback(post(handler));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}"), hits, seen)
}

fn cloud_cfg(base: &str, enabled: bool) -> Config {
    let (_d, mut cfg, _db) = setup();
    cfg.cloud.enabled = enabled;
    for p in cfg.cloud.providers.values_mut() {
        p.base_url = base.to_string();
    }
    for name in ["openai", "anthropic", "gemini", "xai", "openrouter"] {
        cfg.cloud.keys.insert(name.into(), Secret::new(KEY.into()));
    }
    std::mem::forget(_d);
    cfg
}

#[test]
fn secret_never_prints() {
    let s = Secret::new(KEY.into());
    assert_eq!(format!("{s:?}"), "Secret([REDACTED])");
    assert_eq!(format!("{s}"), "[REDACTED]");
    let cfg = cloud_cfg("http://127.0.0.1:9", true);
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("SUPERSECRET"), "config Debug leaks key");
    let p = resolve_provider(&cfg, Some("cloud:openai")).unwrap();
    assert!(!format!("{p:?}").contains("SUPERSECRET"));
}

#[test]
fn redaction_covers_known_keys_and_patterns() {
    let keys = vec![Secret::new(KEY.into())];
    let text = format!("error: key {KEY} rejected; partial {}...{}", &KEY[..10], &KEY[KEY.len() - 6..]);
    let r = redact(&text, &keys);
    assert!(!r.contains("SUPERSECRET") && !r.contains(&KEY[KEY.len() - 6..]), "{r}");
    for (raw, leak) in [
        ("Authorization: Bearer abcdefghijklmnop", "abcdefghijklmnop"),
        ("sk-ant-api03-AAAAAAAAAAAAAAAA", "AAAAAAAAAAAAAAAA"),
        ("xai-ZZZZZZZZZZZZZZZZZZZZ", "ZZZZZZZZZZZZZZZZ"),
        ("AIzaSyA1234567890abcdefghijklmnop", "1234567890abcdef"),
        ("https://x/?key=qwertyuiopasdfgh", "qwertyuiopasdfgh"),
        ("sk-or-v1-0123456789abcdef", "0123456789abcdef"),
    ] {
        let r = redact(raw, &[]);
        assert!(!r.contains(leak), "{raw} -> {r}");
    }
}

#[test]
fn cloud_is_off_by_default() {
    let cfg = Config::default();
    assert!(!cfg.cloud.enabled);
    assert!(matches!(resolve_provider(&cfg, None), Ok(Provider::Ollama(_))));
    assert!(matches!(resolve_provider(&cfg, Some("cloud:openai")), Err(LlmError::CloudDisabled)));
}

#[tokio::test]
async fn default_config_makes_zero_outbound_cloud_calls() {
    let (base, hits, _) = mock_cloud(false).await;
    // Keys present, chat opted in, request confirmed, but cloud.enabled = false.
    let cfg = cloud_cfg(&base, false);
    let db = discord_analyzer::db::Db::open(&cfg.db_path()).unwrap();
    import_paths(&db, &[fixtures().join("tiny.json")]);
    privacy::set_opt_in(&db.conn().unwrap(), "500", true).unwrap();
    for p in ["openai", "anthropic", "gemini", "xai", "openrouter"] {
        let r = rag::ask(&cfg, &db, rag::AskRequest { question: "ramen".into(), provider: Some(format!("cloud:{p}")), confirm_cloud: true, ..Default::default() }).await;
        assert!(matches!(r, Err(rag::AskError::Llm(LlmError::CloudDisabled))), "{p}");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0, "no request may leave the machine by default");
}

#[tokio::test]
async fn cloud_needs_opt_in_and_per_request_confirmation() {
    let (base, hits, seen) = mock_cloud(false).await;
    let mut cfg = cloud_cfg(&base, true);
    cfg.ollama.url = "http://127.0.0.1:1".into(); // keyword-only retrieval
    cfg.qdrant.url = "http://127.0.0.1:1".into();
    let db = discord_analyzer::db::Db::open(&cfg.db_path()).unwrap();
    import_paths(&db, &[fixtures().join("tiny.json"), fixtures().join("set")]);
    let ask = |confirm: bool, channel: Option<&str>| rag::AskRequest {
        question: "ramen".into(),
        provider: Some("cloud:openai".into()),
        confirm_cloud: confirm,
        filters: Filters { channel: channel.map(String::from), ..Default::default() },
        ..Default::default()
    };
    assert!(matches!(rag::ask(&cfg, &db, ask(false, Some("500"))).await, Err(rag::AskError::Llm(LlmError::NotConfirmed))));
    assert!(matches!(rag::ask(&cfg, &db, ask(true, Some("500"))).await, Err(rag::AskError::Llm(LlmError::NotOptedIn(_)))));
    assert!(matches!(rag::ask(&cfg, &db, ask(true, None)).await, Err(rag::AskError::Llm(LlmError::NotOptedIn(_)))));
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    privacy::set_opt_in(&db.conn().unwrap(), "500", true).unwrap();
    let r = rag::ask(&cfg, &db, ask(true, None)).await.unwrap();
    assert!(r.left_machine);
    assert_eq!(r.answer, "cloud says hi [1]");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    // Retrieval for a cloud request only used opted-in chats.
    assert!(r.sources.iter().all(|s| s.channel_id == "500"), "{:?}", r.sources);
    let body = seen.lock().unwrap()[0]["body"].to_string();
    assert!(!body.contains("tonight") || body.contains("ramen tonight"), "only #food text sent");
    assert!(!body.contains("raid tonight") && !body.contains("borrow checker"), "text from non-opted chats leaked");
}

#[tokio::test]
async fn provider_request_shapes_and_redacted_errors() {
    let (base, _hits, seen) = mock_cloud(false).await;
    let cfg = cloud_cfg(&base, true);
    let msgs = [ChatMsg::system("sys"), ChatMsg::user("hello")];
    for (p, want) in [("openai", "cloud says hi [1]"), ("xai", "cloud says hi [1]"), ("openrouter", "cloud says hi [1]"), ("anthropic", "claude says hi"), ("gemini", "gemini says hi")] {
        let prov = resolve_provider(&cfg, Some(&format!("cloud:{p}"))).unwrap();
        assert_eq!(prov.chat(&msgs).await.unwrap(), want, "{p}");
    }
    let s = seen.lock().unwrap();
    assert_eq!(s[0]["path"], "/chat/completions");
    assert_eq!(s[0]["auth"], format!("Bearer {KEY}"));
    assert_eq!(s[3]["path"], "/messages");
    assert_eq!(s[3]["body"]["system"], "sys");
    assert!(s[4]["path"].as_str().unwrap().ends_with(":generateContent"));
    assert!(!s[4]["path"].as_str().unwrap().contains("key="), "gemini key must not be in the URL");
    drop(s);

    let (base, _h, _) = mock_cloud(true).await;
    let cfg = cloud_cfg(&base, true);
    for p in ["openai", "anthropic", "gemini"] {
        let prov = resolve_provider(&cfg, Some(&format!("cloud:{p}"))).unwrap();
        let e = prov.chat(&msgs).await.unwrap_err().to_string();
        assert!(e.contains("401"), "{e}");
        assert!(!e.contains("SUPERSECRET"), "key leaked in error: {e}");
    }
}

#[test]
fn keys_in_tracked_config_are_rejected_and_local_file_must_be_private() {
    let d = tempfile::tempdir().unwrap();
    let main = d.path().join("config.toml");
    std::fs::write(&main, "[cloud.keys]\nopenai = \"sk-abc\"\n").unwrap();
    let e = Config::load(Some(&main)).unwrap_err().to_string();
    assert!(e.contains("config.local.toml") && !e.contains("sk-abc"), "{e}");
    std::fs::write(&main, "").unwrap();
    let local = d.path().join("config.local.toml");
    std::fs::write(&local, "[cloud.keys]\nopenai = \"sk-abcdefghijklmnop\"\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o644)).unwrap();
    let e = Config::load(Some(&main)).unwrap_err().to_string();
    assert!(e.contains("chmod 600"), "{e}");
    std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o600)).unwrap();
    let cfg = Config::load(Some(&main)).unwrap();
    assert_eq!(cfg.provider_key("openai").unwrap().expose(), "sk-abcdefghijklmnop");
    // Broken TOML: error must not echo the file.
    std::fs::write(&local, "openai = \"sk-abcdefghijklmnop").unwrap();
    let e = Config::load(Some(&main)).unwrap_err().to_string();
    assert!(!e.contains("sk-abcdef"), "{e}");
}

#[tokio::test]
async fn remote_ollama_and_qdrant_are_refused_unless_allowed() {
    let mut cfg = Config::default();
    cfg.ollama.url = "http://192.168.1.50:11434".into();
    let ol = discord_analyzer::llm::ollama::Ollama::from_config(&cfg);
    let e = ol.embed(&["x".into()]).await.unwrap_err().to_string();
    assert!(e.contains("not on this machine"), "{e}");
    assert!(ol.chat(&[ChatMsg::user("x")], None).await.unwrap_err().to_string().contains("not on this machine"));
    cfg.qdrant.url = "http://10.0.0.2:6333".into();
    let q = discord_analyzer::qdrant::Qdrant::from_config(&cfg, "windows");
    assert!(q.exists().await.unwrap_err().to_string().contains("not on this machine"));
    assert!(discord_analyzer::config::is_loopback_url("http://127.0.0.1:11434"));
    assert!(discord_analyzer::config::is_loopback_url("http://localhost:6333/x"));
    assert!(discord_analyzer::config::is_loopback_url("http://[::1]:6333"));
    assert!(!discord_analyzer::config::is_loopback_url("http://127.0.0.1.evil.com:80"));
}
