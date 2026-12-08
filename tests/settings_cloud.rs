//! Slash's decisions: Featherless AI as the default cloud provider (OpenAI
//! compatible, catalog from /v1/models, key in FEATHERLESS_API_KEY or
//! config.local.toml, everything through privacy::gate); defaults
//! qwen3.5:4b and 768-dim embeddings; America/Chicago day boundaries with a
//! timezone setting that warns/rebuilds summaries. Mock servers only.
mod common;
use axum::{routing::get, Json, Router};
use common::*;
use discord_analyzer::{
    config::Config,
    db::Filters,
    embed::EmbedHandle,
    llm::{catalog, secret::Secret, LlmError},
    privacy, rag, server, settings,
    summarizer::{self, Summarizer},
    tz::{TzSpec, DEFAULT_TZ},
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const FKEY: &str = "fl-test-NEVERLOGME-abcdef123456";

/// Mock OpenAI-compatible cloud + Featherless-style /v1/models (paged).
async fn mock_featherless() -> (String, Arc<AtomicU64>, Arc<std::sync::Mutex<Vec<Value>>>) {
    let hits = Arc::new(AtomicU64::new(0));
    let seen = Arc::new(std::sync::Mutex::new(vec![]));
    let (h, s) = (hits.clone(), seen.clone());
    let chat = move |headers: axum::http::HeaderMap, Json(b): Json<Value>| {
        let (h, s) = (h.clone(), s.clone());
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            let auth = headers.get("authorization").map(|v| v.to_str().unwrap().to_string());
            s.lock().unwrap().push(json!({"auth": auth, "body": b}));
            Json(json!({"choices": [{"message": {"content": "featherless says hi [1]"}}]}))
        }
    };
    let (h2, s2) = (hits.clone(), seen.clone());
    let models = move |uri: axum::http::Uri| {
        let (h, s) = (h2.clone(), s2.clone());
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            s.lock().unwrap().push(json!({"models_query": uri.query().unwrap_or("")}));
            let page: i64 = uri
                .query()
                .unwrap_or("")
                .split('&')
                .find_map(|kv| kv.strip_prefix("page="))
                .and_then(|p| p.parse().ok())
                .unwrap_or(1);
            let data = match page {
                1 => json!([{"id": "Qwen/Qwen3-8B", "context_length": 32768}, {"id": "deepseek-ai/DeepSeek-V3", "context_length": 65536}]),
                _ => json!([{"id": "meta-llama/Llama-3.1-8B-Instruct", "context_length": 131072}, {"id": "Qwen/Qwen3-8B"}]),
            };
            Json(json!({"data": data, "pagination": {"current_page": page, "total_pages": 2}}))
        }
    };
    let app = Router::new().route("/v1/chat/completions", axum::routing::post(chat)).route("/v1/models", get(models));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}/v1"), hits, seen)
}

async fn spawn(cfg: Config, db: discord_analyzer::db::Db) -> String {
    let embed = EmbedHandle::default();
    let st = server::AppState { base: Arc::new(cfg.clone()), db: db.clone(), summ: Summarizer::new(cfg, db.clone(), embed.active.clone()), embed };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, server::router(st)).await.unwrap() });
    format!("http://{addr}")
}

#[test]
fn defaults_are_featherless_4b_768_chicago() {
    let cfg = Config::default();
    assert_eq!(cfg.cloud.default_provider, "featherless");
    let f = &cfg.cloud.providers["featherless"];
    assert_eq!(f.kind, "openai");
    assert_eq!(f.base_url, "https://api.featherless.ai/v1");
    assert_eq!(f.api_key_env, "FEATHERLESS_API_KEY");
    for other in ["openai", "anthropic", "gemini", "xai", "openrouter"] {
        assert!(cfg.cloud.providers.contains_key(other), "{other} kept");
    }
    assert!(!cfg.cloud.enabled);
    assert_eq!(cfg.ollama.chat_model, "qwen3.5:4b");
    assert_eq!(cfg.ollama.embed_dimensions, Some(768));
    // The collection/progress tag records the dimension.
    assert!(cfg.collection("messages").ends_with("_d768_messages"), "{}", cfg.collection("messages"));
    assert_eq!(TzSpec::parse(DEFAULT_TZ).unwrap().name(), "America/Chicago");
}

#[tokio::test]
async fn featherless_goes_through_the_gate_and_uses_openai_shape() {
    let (base, hits, seen) = mock_featherless().await;
    let (_d, mut cfg, db) = setup();
    cfg.ollama.url = "http://127.0.0.1:1".into();
    cfg.qdrant.url = "http://127.0.0.1:1".into();
    cfg.cloud.providers.get_mut("featherless").unwrap().base_url = base;
    cfg.cloud.keys.insert("featherless".into(), Secret::new(FKEY.into()));
    import_paths(&db, &[fixtures().join("tiny.json"), fixtures().join("set")]);
    let ask = |confirm: bool| rag::AskRequest {
        question: "ramen".into(),
        provider: Some("cloud".into()), // bare "cloud" = default provider
        confirm_cloud: confirm,
        filters: Filters { channel: Some("500".into()), ..Default::default() },
        ..Default::default()
    };
    // Cloud off by default.
    assert!(matches!(rag::ask(&cfg, &db, ask(true)).await, Err(rag::AskError::Llm(LlmError::CloudDisabled))));
    cfg.cloud.enabled = true;
    assert!(matches!(rag::ask(&cfg, &db, ask(false)).await, Err(rag::AskError::Llm(LlmError::NotConfirmed))));
    assert!(matches!(rag::ask(&cfg, &db, ask(true)).await, Err(rag::AskError::Llm(LlmError::NotOptedIn(_)))));
    assert_eq!(hits.load(Ordering::SeqCst), 0, "gate must stop every unconfirmed/not-opted request");
    privacy::set_opt_in(&db.conn().unwrap(), "500", true).unwrap();
    let r = rag::ask(&cfg, &db, ask(true)).await.unwrap();
    assert!(r.left_machine);
    assert!(r.provider.starts_with("cloud:featherless:"), "{}", r.provider);
    let s = seen.lock().unwrap().clone();
    assert_eq!(s[0]["auth"], format!("Bearer {FKEY}"));
    assert_eq!(s[0]["body"]["model"], "Qwen/Qwen3-8B");
    assert!(!format!("{r:?}").contains(FKEY));
}

#[test]
fn featherless_key_from_local_file_and_never_in_debug() {
    let d = tempfile::tempdir().unwrap();
    let local = d.path().join("config.local.toml");
    std::fs::write(&local, format!("[cloud.keys]\nfeatherless = \"{FKEY}\"\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let cfg = Config::load(Some(&d.path().join("config.toml"))).unwrap();
    let k = cfg.provider_key("featherless").expect("key from config.local.toml");
    assert_eq!(k.expose(), FKEY);
    assert!(!format!("{k:?}").contains(FKEY));
    assert!(!format!("{cfg:?}").contains(FKEY), "Config debug must not print keys");
}

#[tokio::test]
async fn catalog_is_paged_cached_and_only_fetched_when_cloud_enabled() {
    let (base, hits, seen) = mock_featherless().await;
    let (_d, mut cfg, db) = setup();
    cfg.cloud.providers.get_mut("featherless").unwrap().base_url = base;
    let srv = spawn(cfg.clone(), db.clone()).await;
    let c = reqwest::Client::new();
    // Cloud off: refresh refused, nothing leaves the machine.
    let r: Value = c.get(format!("{srv}/api/cloud/models?refresh=true")).send().await.unwrap().json().await.unwrap();
    assert_eq!(r["provider"], "featherless");
    assert_eq!(r["source"], "none");
    assert!(r["note"].as_str().unwrap().contains("Cloud AI is off"));
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    // Enabled: fetch + page through + cache.
    cfg.cloud.enabled = true;
    let srv = spawn(cfg.clone(), db.clone()).await;
    let r: Value = c.get(format!("{srv}/api/cloud/models?refresh=true")).send().await.unwrap().json().await.unwrap();
    assert_eq!(r["source"], "network", "{r}");
    assert_eq!(r["total"], 3, "deduped across pages: {r}");
    let qs: Vec<String> = seen.lock().unwrap().iter().map(|v| v["models_query"].as_str().unwrap_or("").to_string()).collect();
    assert!(qs.iter().any(|q| q.contains("all=true")), "{qs:?}");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    // Cached: no new request, searchable.
    let r: Value = c.get(format!("{srv}/api/cloud/models?q=llama")).send().await.unwrap().json().await.unwrap();
    assert_eq!(r["source"], "cache");
    assert_eq!(r["models"].as_array().unwrap().len(), 1);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let cached = catalog::read_cache(&cfg, "featherless").unwrap();
    assert_eq!(cached.models.len(), 3);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let p = cfg.data_dir.join("cache").join("models-featherless.json");
        assert_eq!(std::fs::metadata(p).unwrap().permissions().mode() & 0o777, 0o600);
    }
}

#[tokio::test]
async fn settings_switch_models_dims_and_default_cloud_provider() {
    let (_d, mut cfg, db) = setup();
    cfg.tz_offset_minutes = None;
    let srv = spawn(cfg.clone(), db.clone()).await;
    let c = reqwest::Client::new();
    let r: Value = c.get(format!("{srv}/api/settings")).send().await.unwrap().json().await.unwrap();
    assert_eq!(r["chat_model"]["value"], "qwen3.5:4b");
    assert_eq!(r["embed"]["dimensions"], 768);
    assert_eq!(r["timezone"]["value"], "America/Chicago");
    assert_eq!(r["cloud"]["default_provider"], "featherless");
    let body = json!({"chat_model": "qwen3.5:9b", "embed_dimensions": "512", "cloud_default_provider": "openrouter", "cloud_models": {"featherless": "meta-llama/Llama-3.1-8B-Instruct"}});
    let r = c.post(format!("{srv}/api/settings")).header("x-da-client", "1").json(&body).send().await.unwrap();
    let st = r.status();
    let v: Value = r.json().await.unwrap();
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["chat_model"]["value"], "qwen3.5:9b");
    assert_eq!(v["embed"]["dimensions"], 512);
    assert_eq!(v["cloud"]["default_provider"], "openrouter");
    let fl = v["cloud"]["providers"].as_array().unwrap().iter().find(|p| p["name"] == "featherless").unwrap();
    assert_eq!(fl["model"], "meta-llama/Llama-3.1-8B-Instruct");
    // Effective config used by the app reflects the overrides.
    let e = settings::effective(&cfg, &db.conn().unwrap());
    assert_eq!(e.ollama.chat_model, "qwen3.5:9b");
    assert!(e.collection("windows").ends_with("_d512_windows"));
    // Bad values are rejected with a readable error.
    let r = c.post(format!("{srv}/api/settings")).header("x-da-client", "1").json(&json!({"timezone": "Mars/Base"})).send().await.unwrap();
    assert_eq!(r.status(), 400);
    let e: Value = r.json().await.unwrap();
    assert!(e["error"].as_str().unwrap().contains("Unknown timezone"), "{e}");
}

#[test]
fn chicago_day_boundaries_follow_dst() {
    let chi = TzSpec::parse("America/Chicago").unwrap();
    // 2024-03-10 05:30 UTC = 23:30 CST on Mar 9; 06:30 UTC = 01:30 CDT on Mar 10.
    let t1 = chrono::DateTime::parse_from_rfc3339("2024-03-10T05:30:00Z").unwrap().timestamp_millis();
    let t2 = chrono::DateTime::parse_from_rfc3339("2024-03-10T06:30:00Z").unwrap().timestamp_millis();
    assert_eq!(chi.local_date(t1).to_string(), "2024-03-09");
    assert_eq!(chi.local_date(t2).to_string(), "2024-03-10");
    // Midnight Mar 10 CST = 06:00 UTC; Mar 11 CDT = 05:00 UTC (a 23-hour day).
    let d = |s: &str| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
    let m10 = chi.midnight_ms(d("2024-03-10"));
    let m11 = chi.midnight_ms(d("2024-03-11"));
    assert_eq!(m10, chrono::DateTime::parse_from_rfc3339("2024-03-10T06:00:00Z").unwrap().timestamp_millis());
    assert_eq!(m11 - m10, 23 * 3_600_000);
    // Fall back (Nov 3 2024): a 25-hour day.
    let n3 = chi.midnight_ms(d("2024-11-03"));
    let n4 = chi.midnight_ms(d("2024-11-04"));
    assert_eq!(n4 - n3, 25 * 3_600_000);
    // Fixed offsets round-trip through name()/parse().
    let f = TzSpec::Fixed(-6 * 3600);
    assert_eq!(TzSpec::parse(&f.name()), Some(f));
    assert_eq!(TzSpec::parse("UTC+05:30"), Some(TzSpec::Fixed(5 * 3600 + 1800)));
}

async fn insert_edge_messages(db: &discord_analyzer::db::Db) {
    let c = db.conn().unwrap();
    c.execute("INSERT OR IGNORE INTO guilds(id,name) VALUES('g','G')", []).unwrap();
    c.execute("INSERT OR IGNORE INTO channels(id,guild_id,name,type) VALUES('c1','g','edges','GuildTextChat')", []).unwrap();
    // 04:30 UTC Jan 2 2024 = 22:30 CST Jan 1; 05:30 UTC = 23:30 CST Jan 1; 06:30 UTC = 00:30 CST Jan 2.
    for (i, t) in ["2024-01-02T04:30:00Z", "2024-01-02T05:30:00Z", "2024-01-02T06:30:00Z"].iter().enumerate() {
        let ts = chrono::DateTime::parse_from_rfc3339(t).unwrap().timestamp_millis();
        c.execute(
            "INSERT INTO messages(id,channel_id,author_id,ts,content,type) VALUES(?1,'c1','a',?2,'hello','Default')",
            rusqlite::params![format!("m{i}"), ts],
        )
        .unwrap();
    }
}

fn day_periods(db: &discord_analyzer::db::Db) -> Vec<String> {
    db.conn()
        .unwrap()
        .prepare("SELECT period FROM summary_jobs WHERE level='day' ORDER BY period")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[tokio::test]
async fn summary_jobs_use_chicago_days_and_tz_change_warns_then_rebuilds() {
    let (_d, mut cfg, db) = setup();
    cfg.tz_offset_minutes = None;
    insert_edge_messages(&db).await;
    summarizer::plan_checked(&cfg, &mut db.conn().unwrap()).unwrap();
    assert_eq!(day_periods(&db), vec!["2024-01-01", "2024-01-02"], "Chicago: 04:30Z and 05:30Z are still Jan 1");
    // Mark the jobs done and add summary rows + files, as the worker would.
    let dir = cfg.summaries_dir().join("g").join("edges-c1").join("day");
    std::fs::create_dir_all(&dir).unwrap();
    for p in ["2024-01-01", "2024-01-02"] {
        let f = dir.join(format!("{p}.md"));
        std::fs::write(&f, "# s").unwrap();
        db.conn()
            .unwrap()
            .execute(
                "INSERT INTO summaries(channel_id,level,period,period_start,period_end,path,content,model,created_at)
                 SELECT channel_id, level, period, period_start, period_end, ?2, 'x', 'm', 0 FROM summary_jobs WHERE level='day' AND period=?1",
                rusqlite::params![p, f.to_string_lossy()],
            )
            .unwrap();
    }
    db.conn().unwrap().execute("UPDATE summary_jobs SET status='done'", []).unwrap();

    let srv = spawn(cfg.clone(), db.clone()).await;
    let c = reqwest::Client::new();
    // Switching to UTC moves the 05:30Z message to Jan 2 → warn, change nothing.
    let r = c.post(format!("{srv}/api/settings")).header("x-da-client", "1").json(&json!({"timezone": "UTC"})).send().await.unwrap();
    assert_eq!(r.status(), 409, "confirmation handshake is a conflict, not bad input");
    let e: Value = r.json().await.unwrap();
    assert_eq!(e["code"], "needs_rebuild", "{e}");
    assert!(e["error"].as_str().unwrap().contains("rebuild summaries"), "{e}");
    assert_eq!(day_periods(&db), vec!["2024-01-01", "2024-01-02"]);
    let v: Value = c.get(format!("{srv}/api/settings")).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["timezone"]["value"], "America/Chicago");
    // Confirmed rebuild: re-planned in UTC, old summaries removed.
    let r = c.post(format!("{srv}/api/settings")).header("x-da-client", "1").json(&json!({"timezone": "UTC", "rebuild_summaries": true})).send().await.unwrap();
    let st = r.status();
    let v: Value = r.json().await.unwrap();
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["timezone_change"]["rebuilt"], true, "{v}");
    assert_eq!(v["summaries_timezone"], "UTC");
    let jobs: Vec<(String, String)> = db
        .conn()
        .unwrap()
        .prepare("SELECT period, status FROM summary_jobs WHERE level='day' ORDER BY period")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(jobs, vec![("2024-01-02".to_string(), "pending".to_string())], "UTC: all three are Jan 2, re-queued");
    let n: i64 = db.conn().unwrap().query_row("SELECT COUNT(*) FROM summaries", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 0);
    assert!(!dir.join("2024-01-01.md").exists(), "orphan summary file removed");
    // Import/planner won't re-mix boundaries afterwards.
    summarizer::plan_checked(&cfg, &mut db.conn().unwrap()).unwrap();
    assert_eq!(day_periods(&db), vec!["2024-01-02"]);
}

#[tokio::test]
async fn tz_change_without_boundary_change_needs_no_rebuild() {
    let (_d, mut cfg, db) = setup();
    cfg.tz_offset_minutes = None;
    insert_edge_messages(&db).await;
    summarizer::plan_checked(&cfg, &mut db.conn().unwrap()).unwrap();
    let srv = spawn(cfg.clone(), db.clone()).await;
    // UTC-6 fixed == Chicago in January (CST): no day moves.
    let r = reqwest::Client::new().post(format!("{srv}/api/settings")).header("x-da-client", "1").json(&json!({"timezone": "UTC-06:00"})).send().await.unwrap();
    let st = r.status();
    let v: Value = r.json().await.unwrap();
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["timezone"]["value"], "UTC-06:00");
}

#[cfg(unix)]
#[tokio::test]
async fn catalog_cache_write_is_atomic_private_and_does_not_follow_symlinks() {
    use std::os::unix::fs::PermissionsExt;
    let (base, _hits, _seen) = mock_featherless().await;
    let (d, mut cfg, db) = setup();
    cfg.cloud.enabled = true;
    cfg.cloud.providers.get_mut("featherless").unwrap().base_url = base;
    let cache = cfg.data_dir.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    // A symlink planted at the cache path, pointing at a victim file.
    let victim = d.path().join("victim.txt");
    std::fs::write(&victim, "do not overwrite").unwrap();
    let target = cache.join("models-featherless.json");
    std::os::unix::fs::symlink(&victim, &target).unwrap();
    let srv = spawn(cfg.clone(), db.clone()).await;
    let r: Value = reqwest::Client::new().get(format!("{srv}/api/cloud/models?refresh=true")).send().await.unwrap().json().await.unwrap();
    assert_eq!(r["source"], "network", "{r}");
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "do not overwrite", "symlink target must not be written");
    let meta = std::fs::symlink_metadata(&target).unwrap();
    assert!(meta.file_type().is_file(), "cache path is now a regular file");
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    let leftovers: Vec<_> = std::fs::read_dir(&cache).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
    assert!(leftovers.is_empty(), "no temp files left");
}
