//! Regression tests for Beatrice's info items: I2 (reply parents must be in
//! the same channel), I4 (summary file permissions), I5 (static symlink
//! escape), I7 (case-insensitive Host), swap (d) (provider api_key in
//! config.toml refused).
mod common;
use common::*;
use discord_analyzer::{config::Config, embed::EmbedHandle, server, summarizer::Summarizer};
use serde_json::json;
use std::sync::Arc;

async fn spawn(cfg: Config, db: discord_analyzer::db::Db) -> String {
    let embed = EmbedHandle::default();
    let st = server::AppState { base: Arc::new(cfg.clone()), db: db.clone(), summ: Summarizer::new(cfg, db.clone(), embed.active.clone()), embed };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, server::router(st)).await.unwrap() });
    format!("http://{addr}")
}

fn write_export(path: &std::path::Path, channel: &str, messages: serde_json::Value) {
    let doc = json!({"guild": {"id": "9", "name": "G"}, "channel": {"id": channel, "name": format!("c{channel}")}, "messages": messages});
    std::fs::write(path, doc.to_string()).unwrap();
}

#[tokio::test]
async fn reply_parent_in_another_channel_is_not_shown() {
    let (d, _cfg, db) = setup();
    // Channel A has the parent; channel B has a reply pointing at it.
    write_export(&d.path().join("a.json"), "1", json!([
        {"id": "100", "timestamp": "2024-01-01T10:00:00+00:00", "author": {"id": "1", "name": "ann"}, "content": "PARENT-IN-CHANNEL-A"}
    ]));
    write_export(&d.path().join("b.json"), "2", json!([
        {"id": "200", "timestamp": "2024-01-01T10:01:00+00:00", "author": {"id": "2", "name": "bob"}, "content": "reply from B",
         "reference": {"messageId": "100", "channelId": "1"}}
    ]));
    import_paths(&db, &[d.path().to_path_buf()]);
    let c = db.conn().unwrap();
    let reply: Option<String> = c
        .query_row(
            "SELECT p.content FROM messages m LEFT JOIN messages p ON p.id=m.reply_to AND p.channel_id=m.channel_id WHERE m.id='200'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    // Sanity: the message really does reference the other channel's message.
    let raw: Option<String> = c.query_row("SELECT reply_to FROM messages WHERE id='200'", [], |r| r.get(0)).unwrap();
    assert_eq!(raw.as_deref(), Some("100"));
    assert_eq!(reply, None, "cross-channel parent leaked");
    // chunks built for channel 2 must not contain channel A's text
    let mut c2 = db.conn().unwrap();
    discord_analyzer::chunks::sync_chunks(&mut c2, &Default::default()).unwrap();
    let leaked: i64 = c2.query_row("SELECT COUNT(*) FROM chunks WHERE channel_id='2' AND text LIKE '%PARENT-IN-CHANNEL-A%'", [], |r| r.get(0)).unwrap();
    assert_eq!(leaked, 0);
}

#[test]
fn host_check_is_case_insensitive_and_ignores_trailing_dot() {
    use server::host_ok;
    for ok in ["localhost", "LOCALHOST", "LocalHost:8484", "localhost.", "localhost.:8484", "127.0.0.1:8484", "[::1]:8484", "[::1]"] {
        assert!(host_ok(ok), "{ok}");
    }
    for bad in ["evil.example", "localhost.evil.com", "127.0.0.2", "[::1", "[::1]x", "localhost:abc", ""] {
        assert!(!host_ok(bad), "{bad}");
    }
}

#[tokio::test]
async fn static_files_do_not_follow_symlinks_out_of_dist() {
    let (d, mut cfg, db) = setup();
    let dist = d.path().join("dist");
    std::fs::create_dir_all(dist.join("assets")).unwrap();
    std::fs::write(dist.join("index.html"), "<html>app</html>").unwrap();
    std::fs::write(dist.join("assets/app.js"), "console.log(1)").unwrap();
    let secret = d.path().join("secret.txt");
    std::fs::write(&secret, "TOP-SECRET").unwrap();
    std::os::unix::fs::symlink(&secret, dist.join("leak.txt")).unwrap();
    std::os::unix::fs::symlink(d.path(), dist.join("outdir")).unwrap();
    cfg.server.frontend_dir = dist;
    let base = spawn(cfg, db).await;
    let c = reqwest::Client::new();
    assert_eq!(c.get(format!("{base}/assets/app.js")).send().await.unwrap().status(), 200);
    for p in ["/leak.txt", "/outdir/secret.txt", "/%2e%2e/secret.txt"] {
        let r = c.get(format!("{base}{p}")).send().await.unwrap();
        let st = r.status();
        let body = r.text().await.unwrap();
        assert!(!body.contains("TOP-SECRET"), "{p} leaked");
        assert!(st == 404 || body.contains("<html>app</html>"), "{p}: {st}");
    }
}

#[test]
fn provider_api_key_in_main_config_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let main = d.path().join("config.toml");
    std::fs::write(&main, "[cloud.providers.featherless]\nkind = \"openai\"\napi_key = \"fl-secret-123456\"\n").unwrap();
    let e = Config::load(Some(&main)).unwrap_err().to_string();
    assert!(e.contains("config.local.toml"), "{e}");
    assert!(!e.contains("fl-secret"), "{e}");
}
