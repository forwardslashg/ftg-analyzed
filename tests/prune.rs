//! Round 2 QA: drop old Qdrant collections (no _d768 suffix, or other models)
//! with a dry run first and a confirm before dropping.
mod common;
use common::*;
use serde_json::json;
use std::sync::{Arc, Mutex};

async fn fake_qdrant(collections: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
    let dropped = Arc::new(Mutex::new(Vec::new()));
    let d2 = dropped.clone();
    let app = axum::Router::new().fallback(move |method: axum::http::Method, uri: axum::http::Uri| {
        let d = d2.clone();
        let cols = collections.clone();
        async move {
            let p = uri.path().to_string();
            if p == "/collections" {
                return axum::Json(json!({"result": {"collections": cols.iter().map(|n| json!({"name": n})).collect::<Vec<_>>()}}));
            }
            if method == axum::http::Method::DELETE {
                d.lock().unwrap().push(p.trim_start_matches("/collections/").to_string());
            }
            axum::Json(json!({"result": true}))
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}"), dropped)
}

#[tokio::test]
async fn prune_lists_then_drops_only_this_apps_unused_collections() {
    let (_d, mut cfg, _db) = setup();
    let cur_m = cfg.collection("messages");
    let cur_w = cfg.collection("windows");
    assert!(cur_m.ends_with("_d768_messages"), "{cur_m}");
    let (qurl, dropped) = fake_qdrant(vec![
        cur_m.clone(),
        cur_w.clone(),
        "da_embeddinggemma_2_270m_messages".into(),
        "da_embeddinggemma_2_270m_windows".into(),
        "da_old_model_d512_windows".into(),
        "other_app_collection".into(),
        "da_something_else".into(),
    ])
    .await;
    cfg.qdrant.url = qurl;
    let r = discord_analyzer::admin::prune_collections(&cfg, false).await.unwrap();
    assert!(r.dry_run);
    assert_eq!(r.unused, vec!["da_embeddinggemma_2_270m_messages", "da_embeddinggemma_2_270m_windows", "da_old_model_d512_windows"]);
    assert!(dropped.lock().unwrap().is_empty(), "dry run drops nothing");
    let r = discord_analyzer::admin::prune_collections(&cfg, true).await.unwrap();
    assert_eq!(r.dropped.len(), 3);
    let mut d = dropped.lock().unwrap().clone();
    d.sort();
    assert_eq!(d, vec!["da_embeddinggemma_2_270m_messages", "da_embeddinggemma_2_270m_windows", "da_old_model_d512_windows"]);
}
