//! Emilia QA: /api/search and /api/stats returned 400 for from/to/has_attachment
//! (`invalid type: string "1704434400000", expected i64`). Exercise the real
//! query strings the frontend's `qs()` builds.
mod common;
use common::*;
use discord_analyzer::{embed::EmbedHandle, server, summarizer::Summarizer};
use std::sync::Arc;

async fn spawn() -> (tempfile::TempDir, String, discord_analyzer::db::Db) {
    let (d, mut cfg, db) = setup();
    cfg.ollama.url = "http://127.0.0.1:1".into();
    cfg.qdrant.url = "http://127.0.0.1:1".into();
    import_paths(&db, &[fixtures().join("tiny.json"), fixtures().join("set")]);
    let embed = EmbedHandle::default();
    let st = server::AppState { base: Arc::new(cfg.clone()), db: db.clone(), summ: Summarizer::new(cfg, db.clone(), embed.active.clone()), embed };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, server::router(st)).await.unwrap() });
    (d, format!("http://{addr}"), db)
}

#[tokio::test]
async fn search_and_stats_accept_date_and_attachment_filters_from_query_string() {
    let (_d, base, db) = spawn().await;
    let c = reqwest::Client::new();
    // 2024-01-05 .. 2024-01-16 (exclusive) in UTC, as ms strings.
    let from = 1_704_412_800_000i64;
    let to = 1_705_363_200_000i64;
    for q in [
        format!("q=the&mode=keyword&from={from}&to={to}&has_attachment=true&limit=10"),
        format!("q=the&mode=keyword&from={from}&to={to}&has_attachment=false"),
        format!("q=the&from={from}"),
    ] {
        let r = c.get(format!("{base}/api/search?{q}")).send().await.unwrap();
        let st = r.status();
        let body = r.text().await.unwrap();
        assert_eq!(st, 200, "{q}: {body}");
    }
    for q in [format!("from={from}&to={to}&has_attachment=true&bucket=day&tz_offset_secs=-21600"), format!("bucket=week&has_attachment=false")] {
        let r = c.get(format!("{base}/api/stats?{q}")).send().await.unwrap();
        let st = r.status();
        let body: serde_json::Value = r.json().await.unwrap();
        assert_eq!(st, 200, "{q}: {body}");
    }
    // The filter actually filters: compare totals.
    let all: serde_json::Value = c.get(format!("{base}/api/stats")).send().await.unwrap().json().await.unwrap();
    let att: serde_json::Value = c.get(format!("{base}/api/stats?has_attachment=true")).send().await.unwrap().json().await.unwrap();
    let ranged: serde_json::Value = c.get(format!("{base}/api/stats?from={from}&to={to}")).send().await.unwrap().json().await.unwrap();
    let n = |v: &serde_json::Value| v["totals"]["messages"].as_i64().unwrap();
    let db_att = count(&db, "SELECT COUNT(*) FROM messages WHERE has_attachment=1");
    assert_eq!(n(&att), db_att);
    assert!(n(&att) < n(&all));
    let db_ranged = count(&db, &format!("SELECT COUNT(*) FROM messages WHERE ts>={from} AND ts<{to}"));
    assert_eq!(n(&ranged), db_ranged);
    assert!(db_ranged > 0 && db_ranged < n(&all));
}

#[tokio::test]
async fn bad_filter_values_get_a_friendly_json_error() {
    let (_d, base, _db) = spawn().await;
    let c = reqwest::Client::new();
    for url in ["/api/stats?from=yesterday", "/api/search?q=x&has_attachment=maybe"] {
        let r = c.get(format!("{base}{url}")).send().await.unwrap();
        assert_eq!(r.status(), 400);
        assert_eq!(r.headers()["content-type"].to_str().unwrap().split(';').next().unwrap(), "application/json");
        let v: serde_json::Value = r.json().await.unwrap();
        let e = v["error"].as_str().unwrap();
        assert!(e.starts_with("Could not read the request parameters"), "{e}");
        assert!(!e.contains("invalid type"), "{e}");
    }
    let r = c.post(format!("{base}/api/ask")).header("x-da-client", "1").header("content-type", "application/json").body("{bad").send().await.unwrap();
    assert_eq!(r.status(), 400);
    let v: serde_json::Value = r.json().await.unwrap();
    assert!(v["error"].as_str().unwrap().starts_with("Could not read the request body"), "{v}");
}

#[tokio::test]
async fn bad_ids_and_limits_are_friendly_json_and_bool_is_strict() {
    let (_d, base, _db) = spawn().await;
    let c = reqwest::Client::new();
    for url in ["/api/channels/500/messages?limit=abc", "/api/messages/abc", "/api/channels/500/messages?around=xyz"] {
        let r = c.get(format!("{base}{url}")).send().await.unwrap();
        assert_eq!(r.status(), 400, "{url}");
        assert_eq!(r.headers()["content-type"].to_str().unwrap().split(';').next().unwrap(), "application/json", "{url}");
        let v: serde_json::Value = r.json().await.unwrap();
        let e = v["error"].as_str().unwrap();
        assert!(!e.contains("invalid digit"), "{url}: {e}");
        assert!(e.to_lowercase().contains("number"), "{url}: {e}");
    }
    // has_attachment accepts only true/false.
    for (q, ok) in [("true", true), ("false", true), ("1", false), ("0", false), ("yes", false), ("no", false)] {
        let r = c.get(format!("{base}/api/stats?has_attachment={q}")).send().await.unwrap();
        assert_eq!(r.status() == 200, ok, "has_attachment={q}: {}", r.status());
    }
}
