#![allow(dead_code)]
use discord_analyzer::{config::Config, db::Db, import};
use std::path::{Path, PathBuf};

pub fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

pub fn setup() -> (tempfile::TempDir, Config, Db) {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.data_dir = dir.path().join("data");
    cfg.tz_offset_minutes = Some(0);
    cfg.summarizer.delay_ms = 0;
    let db = Db::open(&cfg.db_path()).unwrap();
    (dir, cfg, db)
}

pub fn import_paths(db: &Db, paths: &[PathBuf]) -> Vec<import::FileReport> {
    import::import_paths(db, paths, &import::ImportOptions::default(), |_, _| {}).unwrap()
}

pub fn count(db: &Db, sql: &str) -> i64 {
    db.conn().unwrap().query_row(sql, [], |r| r.get(0)).unwrap()
}

/// In-memory stand-in for Qdrant's REST API: collections with dim and a set of
/// point ids (-> payload). Enough for `embed::run_embedding` and `count`.
pub type FakeQdrantStore = std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, (usize, std::collections::BTreeMap<u64, serde_json::Value>)>>>;

pub async fn fake_qdrant_store() -> (String, FakeQdrantStore) {
    let (u, s, _) = fake_qdrant_with_status("green").await;
    (u, s)
}

/// Like `fake_qdrant_store`, but every collection reports `status` (shared,
/// so a test can change it). An empty `optimizers_config` PATCH (the
/// "trigger optimization" call) turns "grey" into "green", as in Qdrant.
pub async fn fake_qdrant_with_status(status: &str) -> (String, FakeQdrantStore, std::sync::Arc<std::sync::Mutex<String>>) {
    use serde_json::json;
    let store: FakeQdrantStore = Default::default();
    let status = std::sync::Arc::new(std::sync::Mutex::new(status.to_string()));
    let status2 = status.clone();
    let st = store.clone();
    let app = axum::Router::new().fallback(move |method: axum::http::Method, uri: axum::http::Uri, body: String| {
        let st = st.clone();
        let status = status2.clone();
        async move {
            let p = uri.path().to_string();
            let ok = |v: serde_json::Value| (axum::http::StatusCode::OK, axum::Json(v));
            if p == "/collections" {
                let names: Vec<_> = st.lock().unwrap().keys().map(|n| json!({"name": n})).collect();
                return ok(json!({"result": {"collections": names}}));
            }
            let rest = p.trim_start_matches("/collections/");
            let (name, tail) = match rest.split_once('/') {
                Some((n, t)) => (n.to_string(), format!("/{t}")),
                None => (rest.to_string(), String::new()),
            };
            let body: serde_json::Value = serde_json::from_str(&body).unwrap_or(json!({}));
            let mut g = st.lock().unwrap();
            match (method.as_str(), tail.as_str()) {
                ("GET", "") => match g.get(&name) {
                    Some((dim, _)) => ok(json!({"result": {"status": status.lock().unwrap().clone(), "config": {"params": {"vectors": {"size": dim}}}}})),
                    None => (axum::http::StatusCode::NOT_FOUND, axum::Json(json!({"status": {"error": "not found"}}))),
                },
                ("PUT", "") => {
                    let dim = body.pointer("/vectors/size").and_then(|d| d.as_u64()).unwrap_or(0) as usize;
                    g.entry(name).or_insert((dim, Default::default()));
                    ok(json!({"result": true}))
                }
                ("DELETE", "") => {
                    g.remove(&name);
                    ok(json!({"result": true}))
                }
                ("PUT", "/points") => {
                    if let Some((_, pts)) = g.get_mut(&name) {
                        for pt in body["points"].as_array().cloned().unwrap_or_default() {
                            pts.insert(pt["id"].as_u64().unwrap(), pt["payload"].clone());
                        }
                    }
                    ok(json!({"result": {"status": "completed"}}))
                }
                ("POST", "/points/count") => {
                    let n = g.get(&name).map(|(_, p)| p.len()).unwrap_or(0);
                    ok(json!({"result": {"count": n}}))
                }
                ("POST", "/points/delete") => {
                    if let (Some((_, pts)), Some(ch)) = (g.get_mut(&name), body.pointer("/filter/must/0/match/value").and_then(|v| v.as_str())) {
                        pts.retain(|_, pl| pl["channel_id"].as_str() != Some(ch));
                    }
                    ok(json!({"result": {"status": "completed"}}))
                }
                ("PATCH", "") => {
                    if body.get("optimizers_config") == Some(&json!({})) {
                        let mut s = status.lock().unwrap();
                        if *s == "grey" {
                            *s = "green".into();
                        }
                    }
                    ok(json!({"result": true}))
                }
                _ => ok(json!({"result": {}})), // index creation
            }
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}"), store, status)
}

/// Every point id stored across the fake's collections.
pub fn fake_point_ids(store: &FakeQdrantStore) -> std::collections::BTreeSet<u64> {
    store.lock().unwrap().values().flat_map(|(_, p)| p.keys().copied()).collect()
}
