//! Conversation history and the cloud gate: earlier local turns that may quote
//! chats not opted in to cloud must not be sent to the cloud (Fast, Smart,
//! regenerate). Local runs keep their full history.
mod common;
use axum::{routing::post as p, Json, Router};
use common::*;
use discord_analyzer::{embed::EmbedHandle, mock_ollama, mock_ollama::MockOptions, server, summarizer::Summarizer};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const CANARY: &str = "CANARYHIST_SECRET_900";

struct Rig {
    _d: tempfile::TempDir,
    base: String,
    db: discord_analyzer::db::Db,
    /// Every request body the mock cloud received.
    cloud: Arc<Mutex<Vec<String>>>,
    local: Arc<mock_ollama::Counters>,
}

async fn rig() -> Rig {
    let cloud = Arc::new(Mutex::new(Vec::<String>::new()));
    let c2 = cloud.clone();
    let app = Router::new().fallback(p(move |body: String| {
        let c = c2.clone();
        async move {
            let b: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            c.lock().unwrap().push(body.clone());
            let sys = b["messages"][0]["content"].as_str().unwrap_or("").to_string();
            let content = if sys.contains("research agent") {
                "{\"thought\": \"done\", \"action\": \"answer\", \"args\": {}}"
            } else {
                "Cloud answer [1]."
            };
            Json(json!({"choices": [{"message": {"role": "assistant", "content": content}}]}))
        }
    }));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cloud_base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let (d, mut cfg, db) = setup();
    let (addr, local) = mock_ollama::spawn_with("127.0.0.1:0", MockOptions::default()).await.unwrap();
    cfg.ollama.url = format!("http://{addr}");
    cfg.qdrant.url = "http://127.0.0.1:1".into();
    cfg.server.frontend_dir = d.path().join("dist");
    std::fs::create_dir_all(&cfg.server.frontend_dir).unwrap();
    std::fs::write(cfg.server.frontend_dir.join("index.html"), "<html>app</html>").unwrap();
    cfg.cloud.enabled = true;
    for pr in cfg.cloud.providers.values_mut() {
        pr.base_url = cloud_base.clone();
    }
    cfg.cloud.keys.insert("featherless".into(), discord_analyzer::llm::secret::Secret::new("fl-test-key".into()));
    import_paths(&db, &[fixtures().join("tiny.json")]);
    {
        // Chat 900 is never opted in; chat 500 (#food) is.
        let c = db.conn().unwrap();
        c.execute("INSERT INTO channels(id, guild_id, name, type) VALUES('900','50','secretchan','GuildTextChat')", []).unwrap();
        c.execute("INSERT INTO messages(id, channel_id, author_id, ts, content) VALUES('9001','900','1',1709550000000,'ramen CANARYHIST_SECRET_900')", []).unwrap();
        discord_analyzer::privacy::set_opt_in(&c, "500", true).unwrap();
    }
    let embed = EmbedHandle::default();
    let st = server::AppState { base: Arc::new(cfg.clone()), db: db.clone(), summ: Summarizer::new(cfg, db.clone(), embed.active.clone()), embed };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, server::router(st)).await.unwrap() });
    Rig { _d: d, base: format!("http://{addr}"), db, cloud, local }
}

async fn post(base: &str, path: &str, body: Value) -> reqwest::Response {
    reqwest::Client::new().post(format!("{base}{path}")).header("x-da-client", "1").json(&body).send().await.unwrap()
}

async fn ask(r: &Rig, body: Value) -> (Option<i64>, Vec<(String, Value)>) {
    let resp = post(&r.base, "/api/ask/stream", body).await;
    assert_eq!(resp.status(), 200);
    let conv = resp.headers().get("x-da-conversation").and_then(|v| v.to_str().ok()).and_then(|s| s.parse().ok());
    let text = resp.text().await.unwrap();
    let mut ev = vec![];
    for block in text.split("\n\n") {
        let mut name = String::new();
        let mut data = String::new();
        for line in block.lines() {
            if let Some(x) = line.strip_prefix("event:") { name = x.trim().into(); }
            if let Some(x) = line.strip_prefix("data:") { data.push_str(x.trim()); }
        }
        if !data.is_empty() { ev.push((name, serde_json::from_str(&data).unwrap())); }
    }
    (conv, ev)
}

fn cloud_bodies(r: &Rig) -> Vec<String> {
    r.cloud.lock().unwrap().clone()
}

fn warnings(ev: &[(String, Value)]) -> Vec<String> {
    ev.iter().filter(|(n, _)| n == "warning").map(|(_, d)| d["text"].as_str().unwrap_or("").to_string()).collect()
}

/// Rewrites the last saved answer of a conversation so that it quotes the
/// secret chat (what a local model could do), as if it were produced with
/// the given scope.
fn plant_canary(r: &Rig, conv: i64, scope: Option<&str>) {
    let c = r.db.conn().unwrap();
    let n = c
        .execute(
            "UPDATE conv_messages SET content = content || ' ' || ?2, scope_json = ?3
             WHERE id = (SELECT MAX(id) FROM conv_messages WHERE conversation_id = ?1 AND role = 'assistant')",
            rusqlite::params![conv, CANARY, scope],
        )
        .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn fast_cloud_follow_up_leaves_out_local_turn_with_secret_chat() {
    let r = rig().await;
    let (conv, _) = ask(&r, json!({"question": "ramen", "mode": "fast"})).await;
    let conv = conv.unwrap();
    plant_canary(&r, conv, Some("\"all\""));
    let (_, ev) = ask(&r, json!({"question": "and ramen again?", "mode": "fast", "provider": "cloud", "confirm_cloud": true, "conversation_id": conv, "filters": {"channel": "500"}})).await;
    let bodies = cloud_bodies(&r);
    assert!(!bodies.is_empty());
    assert!(bodies.iter().all(|b| !b.contains(CANARY)), "canary leaked to the cloud");
    assert!(warnings(&ev).iter().any(|w| w.contains("left out")), "{:?}", warnings(&ev));
}

#[tokio::test]
async fn smart_cloud_follow_up_leaves_out_local_turn_with_secret_chat() {
    let r = rig().await;
    let (conv, _) = ask(&r, json!({"question": "ramen", "mode": "smart"})).await;
    let conv = conv.unwrap();
    plant_canary(&r, conv, Some("\"all\""));
    let (_, ev) = ask(&r, json!({"question": "and ramen again?", "mode": "smart", "provider": "cloud", "confirm_cloud": true, "conversation_id": conv, "filters": {"channel": "500"}})).await;
    let bodies = cloud_bodies(&r);
    assert!(!bodies.is_empty());
    assert!(bodies.iter().all(|b| !b.contains(CANARY)), "canary leaked to the cloud");
    assert!(warnings(&ev).iter().any(|w| w.contains("left out")));
}

#[tokio::test]
async fn cloud_regenerate_leaves_out_local_turn_with_secret_chat() {
    let r = rig().await;
    let (conv, _) = ask(&r, json!({"question": "ramen", "mode": "fast"})).await;
    let conv = conv.unwrap();
    plant_canary(&r, conv, Some("\"all\""));
    ask(&r, json!({"question": "ramen again?", "mode": "fast", "provider": "cloud", "confirm_cloud": true, "conversation_id": conv, "filters": {"channel": "500"}})).await;
    r.cloud.lock().unwrap().clear();
    let (_, ev) = ask(&r, json!({"question": "", "mode": "fast", "provider": "cloud", "confirm_cloud": true, "conversation_id": conv, "regenerate": true, "filters": {"channel": "500"}})).await;
    let bodies = cloud_bodies(&r);
    assert!(!bodies.is_empty());
    assert!(bodies.iter().all(|b| !b.contains(CANARY)), "canary leaked to the cloud on regenerate");
    assert!(warnings(&ev).iter().any(|w| w.contains("left out")));
}

#[tokio::test]
async fn cloud_follow_up_keeps_local_turn_scoped_to_opted_in_chat_and_earlier_cloud_turns() {
    let r = rig().await;
    // Local turn scoped to chat 500 only.
    let (conv, _) = ask(&r, json!({"question": "ramen", "mode": "fast", "filters": {"channel": "500"}})).await;
    let conv = conv.unwrap();
    {
        let c = r.db.conn().unwrap();
        let scope: String = c.query_row("SELECT scope_json FROM conv_messages WHERE role='assistant' ORDER BY id DESC LIMIT 1", [], |x| x.get(0)).unwrap();
        assert_eq!(scope, "[\"500\"]", "a chat filter is stored as the scope");
        c.execute("UPDATE conv_messages SET content = content || ' KEEPLOCAL500' WHERE role='assistant'", []).unwrap();
    }
    ask(&r, json!({"question": "more ramen?", "mode": "fast", "provider": "cloud", "confirm_cloud": true, "conversation_id": conv, "filters": {"channel": "500"}})).await;
    let bodies = cloud_bodies(&r);
    assert!(bodies.iter().any(|b| b.contains("KEEPLOCAL500")), "a local turn limited to an opted-in chat is kept");
    assert!(bodies.iter().any(|b| b.contains("Earlier in this conversation")));
}

#[tokio::test]
async fn local_follow_up_keeps_full_history() {
    let r = rig().await;
    let (conv, _) = ask(&r, json!({"question": "ramen", "mode": "fast"})).await;
    let conv = conv.unwrap();
    plant_canary(&r, conv, Some("\"all\""));
    r.local.chat_bodies.lock().unwrap().clear();
    let (_, ev) = ask(&r, json!({"question": "and ramen again?", "mode": "smart", "conversation_id": conv})).await;
    assert!(!warnings(&ev).iter().any(|w| w.contains("left out")));
    let bodies = r.local.chat_bodies.lock().unwrap().clone();
    assert!(!bodies.is_empty());
    assert!(bodies.iter().any(|b| b.contains(CANARY) && b.contains("Earlier in this conversation")), "local runs keep the whole history");
}

#[tokio::test]
async fn old_rows_without_scope_are_left_out_of_cloud_runs() {
    let r = rig().await;
    let (conv, _) = ask(&r, json!({"question": "ramen", "mode": "fast"})).await;
    let conv = conv.unwrap();
    plant_canary(&r, conv, None); // saved before schema v7
    ask(&r, json!({"question": "again?", "mode": "fast", "provider": "cloud", "confirm_cloud": true, "conversation_id": conv})).await;
    assert!(cloud_bodies(&r).iter().all(|b| !b.contains(CANARY)));
}

#[test]
fn migration_v7_adds_scope_column_to_existing_v6() {
    let (_d, cfg, db) = setup();
    let path = cfg.db_path();
    {
        let c = db.conn().unwrap();
        c.execute_batch("ALTER TABLE conv_messages DROP COLUMN scope_json; UPDATE meta SET value='6' WHERE key='schema_version';").unwrap();
    }
    drop(db);
    let db = discord_analyzer::db::Db::open(&path).unwrap();
    let c = db.conn().unwrap();
    let v: String = c.query_row("SELECT value FROM meta WHERE key='schema_version'", [], |r| r.get(0)).unwrap();
    assert_eq!(v, "11");
    let cols: Vec<String> = c.prepare("PRAGMA table_info(conv_messages)").unwrap().query_map([], |r| r.get(1)).unwrap().collect::<Result<_, _>>().unwrap();
    assert!(cols.iter().any(|x| x == "scope_json"));
}

#[test]
fn step_argument_strings_are_capped() {
    let mut v = json!({"thought": "x".repeat(5000), "args": {"query": "q".repeat(200_000), "list": ["y".repeat(900)]}});
    discord_analyzer::agent::cap_strings(&mut v, discord_analyzer::agent::MAX_ARG_CHARS);
    assert_eq!(v["args"]["query"].as_str().unwrap().chars().count(), 500, "at most 500 including the ellipsis");
    assert_eq!(v["thought"].as_str().unwrap().chars().count(), 500);
    assert_eq!(v["args"]["list"][0].as_str().unwrap().chars().count(), 500);
    let mut e = json!("😀".repeat(20));
    discord_analyzer::agent::cap_strings(&mut e, 5);
    assert_eq!(e.as_str().unwrap(), "😀😀😀😀…");
}

#[tokio::test]
async fn stored_scope_matches_the_runs_reach() {
    let r = rig().await;
    let scopes = |r: &Rig| -> Vec<Option<String>> {
        let c = r.db.conn().unwrap();
        c.prepare("SELECT scope_json FROM conv_messages WHERE role='assistant' ORDER BY id").unwrap().query_map([], |x| x.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
    };
    ask(&r, json!({"question": "ramen", "mode": "fast"})).await; // local, no filter: every chat
    ask(&r, json!({"question": "ramen", "mode": "fast", "filters": {"guild": "50"}})).await; // local, one server
    ask(&r, json!({"question": "ramen", "mode": "fast", "provider": "cloud", "confirm_cloud": true})).await; // cloud: opted-in only
    assert_eq!(scopes(&r), vec![Some("\"all\"".into()), Some("[\"500\",\"900\"]".into()), Some("[\"500\"]".into())]);
}

#[tokio::test]
async fn client_cannot_raise_the_step_budget() {
    let r = rig().await;
    r.local.chat_bodies.lock().unwrap().clear();
    ask(&r, json!({"question": "ramen", "mode": "smart", "max_steps": 999})).await;
    // The mock agent answers at once, so count the configured budget in the prompt.
    let bodies = r.local.chat_bodies.lock().unwrap().clone();
    assert!(bodies.iter().any(|b| b.contains("at most 8 tool steps")), "{bodies:?}");
    assert!(!bodies.iter().any(|b| b.contains("at most 20 tool steps")));
}

fn opt(r: &Rig, ch: &str, on: bool) {
    discord_analyzer::privacy::set_opt_in(&r.db.conn().unwrap(), ch, on).unwrap();
}

fn last_scope(r: &Rig) -> String {
    r.db.conn().unwrap().query_row("SELECT scope_json FROM conv_messages WHERE role='assistant' ORDER BY id DESC LIMIT 1", [], |x| x.get(0)).unwrap()
}

fn scopes(r: &Rig) -> Vec<String> {
    let c = r.db.conn().unwrap();
    c.prepare("SELECT scope_json FROM conv_messages WHERE role='assistant' ORDER BY id").unwrap().query_map([], |x| x.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
}

const CLOUD_CANARY: &str = "CANARYCLOUDTURN";

/// A cloud answer made while 500 and 900 are both opted in, then 900 is opted out.
async fn cloud_turn_then_opt_out(mode: &str) -> (Rig, i64) {
    let r = rig().await;
    opt(&r, "900", true);
    let (conv, _) = ask(&r, json!({"question": "ramen", "mode": mode, "provider": "cloud", "confirm_cloud": true})).await;
    let conv = conv.unwrap();
    assert_eq!(last_scope(&r), "[\"500\",\"900\"]");
    plant_canary(&r, conv, Some("[\"500\",\"900\"]"));
    r.db.conn().unwrap().execute("UPDATE conv_messages SET content = content || ?1 WHERE role='assistant'", [CLOUD_CANARY]).unwrap();
    opt(&r, "900", false);
    r.cloud.lock().unwrap().clear();
    (r, conv)
}

#[tokio::test]
async fn opted_out_cloud_turn_is_dropped_from_later_cloud_runs_fast_smart() {
    for mode in ["fast", "smart"] {
        let (r, conv) = cloud_turn_then_opt_out(mode).await;
        let (_, ev) = ask(&r, json!({"question": "ramen again?", "mode": mode, "provider": "cloud", "confirm_cloud": true, "conversation_id": conv})).await;
        let bodies = cloud_bodies(&r);
        assert!(!bodies.is_empty());
        assert!(bodies.iter().all(|b| !b.contains(CLOUD_CANARY) && !b.contains(CANARY)), "{mode}: opted-out cloud turn re-sent");
        assert!(warnings(&ev).iter().any(|w| w == "1 earlier turn was left out of this cloud answer: it may quote chats that are not opted in to cloud."), "{mode}: {:?}", warnings(&ev));
        // The follow-up itself only reached chat 500.
        assert_eq!(last_scope(&r), "[\"500\"]");
    }
}

#[tokio::test]
async fn opted_out_cloud_turn_is_dropped_on_cloud_regenerate() {
    let (r, conv) = cloud_turn_then_opt_out("fast").await;
    // A cloud follow-up made after the opt-out (the earlier turn is dropped), then regenerated.
    ask(&r, json!({"question": "ramen again?", "mode": "fast", "provider": "cloud", "confirm_cloud": true, "conversation_id": conv})).await;
    r.cloud.lock().unwrap().clear();
    let (_, ev) = ask(&r, json!({"question": "", "mode": "fast", "provider": "cloud", "confirm_cloud": true, "conversation_id": conv, "regenerate": true})).await;
    let bodies = cloud_bodies(&r);
    assert!(!bodies.is_empty());
    assert!(bodies.iter().all(|b| !b.contains(CLOUD_CANARY) && !b.contains(CANARY)));
    assert!(warnings(&ev).iter().any(|w| w.contains("left out")));
}

#[tokio::test]
async fn scope_union_propagates_through_a_chain_of_narrow_turns() {
    for first_mode in ["fast", "smart"] {
        let r = rig().await;
        // T1: broad, local, quotes chat 900.
        let (conv, _) = ask(&r, json!({"question": "ramen", "mode": first_mode})).await;
        let conv = conv.unwrap();
        plant_canary(&r, conv, Some("\"all\""));
        // T2: narrow (chat 500), local, so it includes T1.
        ask(&r, json!({"question": "ramen please?", "mode": "fast", "conversation_id": conv, "filters": {"channel": "500"}})).await;
        assert_eq!(last_scope(&r), "\"all\"", "T2 included T1, so its stored scope is the union");
        // T3: cloud, chat 500. T2 is narrow by its own run but carries T1's text.
        r.cloud.lock().unwrap().clear();
        let (_, ev) = ask(&r, json!({"question": "ramen again?", "mode": "fast", "provider": "cloud", "confirm_cloud": true, "conversation_id": conv, "filters": {"channel": "500"}})).await;
        let bodies = cloud_bodies(&r);
        assert!(!bodies.is_empty());
        assert!(bodies.iter().all(|b| !b.contains(CANARY)), "chain leaked ({first_mode})");
        assert!(warnings(&ev).iter().any(|w| w.contains("earlier turns were left out")), "{:?}", warnings(&ev));
    }
}

#[tokio::test]
async fn cloud_regenerate_after_a_chain_drops_the_carried_turn() {
    let r = rig().await;
    let (conv, _) = ask(&r, json!({"question": "ramen", "mode": "fast"})).await;
    let conv = conv.unwrap();
    plant_canary(&r, conv, Some("\"all\""));
    ask(&r, json!({"question": "ramen please?", "mode": "fast", "conversation_id": conv, "filters": {"channel": "500"}})).await;
    ask(&r, json!({"question": "ramen again?", "mode": "fast", "provider": "cloud", "confirm_cloud": true, "conversation_id": conv, "filters": {"channel": "500"}})).await;
    r.cloud.lock().unwrap().clear();
    let (_, ev) = ask(&r, json!({"question": "", "mode": "fast", "provider": "cloud", "confirm_cloud": true, "conversation_id": conv, "regenerate": true, "filters": {"channel": "500"}})).await;
    let bodies = cloud_bodies(&r);
    assert!(!bodies.is_empty());
    assert!(bodies.iter().all(|b| !b.contains(CANARY)));
    assert!(warnings(&ev).iter().any(|w| w.contains("left out")));
}

#[test]
fn malformed_scope_json_is_unknown() {
    use discord_analyzer::conversations::parse_scope;
    assert_eq!(parse_scope(Some("[\"100\"]")), (Some(vec!["100".into()]), true));
    assert_eq!(parse_scope(Some("\"all\"")), (None, true));
    for bad in ["[900]", "[\"100\",900]", "[[\"900\"]]", "[null]", "{", "", "null", "{}", "5", "\"[\\\"900\\\"]\"", "\"ALL\""] {
        assert_eq!(parse_scope(Some(bad)), (None, false), "{bad}");
    }
    assert_eq!(parse_scope(None), (None, false));
}

#[tokio::test]
async fn malformed_scope_rows_are_left_out_of_cloud_runs() {
    for bad in ["[900]", "[\"100\",900]", "[[\"900\"]]"] {
        let r = rig().await;
        let (conv, _) = ask(&r, json!({"question": "ramen", "mode": "fast"})).await;
        let conv = conv.unwrap();
        plant_canary(&r, conv, Some(bad));
        ask(&r, json!({"question": "ramen again?", "mode": "fast", "provider": "cloud", "confirm_cloud": true, "conversation_id": conv, "filters": {"channel": "500"}})).await;
        assert!(cloud_bodies(&r).iter().all(|b| !b.contains(CANARY)), "{bad}");
    }
}

/// Broad cloud turn made while 900 was opted in (scope ["500","900"]), then a
/// narrow turn on chat 500 that includes it, then 900 is opted out: the narrow
/// turn must now be dropped from later cloud runs.
async fn broad_cloud_then_narrow(broad_mode: &str, narrow_mode: &str) -> (Rig, i64) {
    let r = rig().await;
    opt(&r, "900", true);
    let (conv, _) = ask(&r, json!({"question": "ramen", "mode": broad_mode, "provider": "cloud", "confirm_cloud": true})).await;
    let conv = conv.unwrap();
    plant_canary(&r, conv, Some("[\"500\",\"900\"]"));
    // Narrow T2 on chat 500 (local): includes T1 since T1's scope is within the opted chats.
    ask(&r, json!({"question": "ramen please?", "mode": narrow_mode, "conversation_id": conv, "filters": {"channel": "500"}})).await;
    assert_eq!(last_scope(&r), "[\"500\",\"900\"]", "T2 carries T1's scope");
    opt(&r, "900", false);
    r.cloud.lock().unwrap().clear();
    (r, conv)
}

#[tokio::test]
async fn opt_out_after_a_chain_drops_the_narrow_turn_fast_and_smart() {
    for (broad, narrow) in [("fast", "fast"), ("smart", "fast"), ("fast", "smart")] {
        let (r, conv) = broad_cloud_then_narrow(broad, narrow).await;
        let (_, ev) = ask(&r, json!({"question": "ramen again?", "mode": "smart", "provider": "cloud", "confirm_cloud": true, "conversation_id": conv, "filters": {"channel": "500"}})).await;
        let bodies = cloud_bodies(&r);
        assert!(!bodies.is_empty());
        assert!(bodies.iter().all(|b| !b.contains(CANARY)), "chain after opt-out leaked ({broad}, {narrow})");
        assert!(warnings(&ev).iter().any(|w| w.contains("left out")), "{:?}", warnings(&ev));
    }
}

#[tokio::test]
async fn opt_out_after_a_chain_drops_the_narrow_turn_on_regenerate() {
    let (r, conv) = broad_cloud_then_narrow("fast", "fast").await;
    ask(&r, json!({"question": "ramen again?", "mode": "fast", "provider": "cloud", "confirm_cloud": true, "conversation_id": conv, "filters": {"channel": "500"}})).await;
    r.cloud.lock().unwrap().clear();
    let (_, ev) = ask(&r, json!({"question": "", "mode": "fast", "provider": "cloud", "confirm_cloud": true, "conversation_id": conv, "regenerate": true, "filters": {"channel": "500"}})).await;
    let bodies = cloud_bodies(&r);
    assert!(!bodies.is_empty());
    assert!(bodies.iter().all(|b| !b.contains(CANARY)));
    assert!(warnings(&ev).iter().any(|w| w.contains("left out")));
}

#[tokio::test]
async fn left_out_notice_is_saved_with_the_answer() {
    let r = rig().await;
    let (conv, _) = ask(&r, json!({"question": "ramen", "mode": "fast"})).await;
    let conv = conv.unwrap();
    plant_canary(&r, conv, Some("\"all\""));
    let (_, ev) = ask(&r, json!({"question": "and ramen again?", "mode": "fast", "provider": "cloud", "confirm_cloud": true, "conversation_id": conv, "filters": {"channel": "500"}})).await;
    let live = warnings(&ev);
    assert!(live.iter().any(|w| w.contains("left out")), "{live:?}");
    // Reopen the conversation from history: the notice is still there, on the last answer.
    let c: Value = reqwest::get(format!("{}/api/conversations/{conv}", r.base)).await.unwrap().json().await.unwrap();
    let msgs = c["messages"].as_array().unwrap();
    let last = msgs.iter().rev().find(|m| m["role"] == "assistant").unwrap();
    let saved: Vec<String> = last["warnings"].as_array().unwrap().iter().map(|w| w.as_str().unwrap().to_string()).collect();
    assert!(saved.iter().any(|w| w.contains("left out")), "{c}");
}
