//! M1: /api/media must only serve files inside a folder the user imported
//! successfully. Synthetic data only.
mod common;
use common::*;
use discord_analyzer::{embed::EmbedHandle, import, server, summarizer::Summarizer};
use serde_json::json;
use std::path::Path;
use std::sync::Arc;

async fn spawn(cfg: discord_analyzer::config::Config, db: discord_analyzer::db::Db) -> String {
    let embed = EmbedHandle::default();
    let st = server::AppState { base: Arc::new(cfg.clone()), db: db.clone(), summ: Summarizer::new(cfg, db.clone(), embed.active.clone()), embed };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, server::router(st)).await.unwrap() });
    format!("http://{addr}")
}

fn export(path: &Path, channel: &str, attachments: serde_json::Value) {
    let doc = json!({
        "guild": {"id": "70", "name": "Media Guild"},
        "channel": {"id": channel, "name": "pics", "type": "GuildTextChat"},
        "messages": [{
            "id": format!("m{channel}"), "type": "Default", "timestamp": "2024-01-01T00:00:00+00:00",
            "author": {"id": "1", "name": "ann"}, "content": "pic", "attachments": attachments
        }]
    });
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, doc.to_string()).unwrap();
}

fn rowid_for(db: &discord_analyzer::db::Db, channel: &str) -> i64 {
    db.conn().unwrap().query_row("SELECT rowid FROM messages WHERE channel_id=?1", [channel], |r| r.get(0)).unwrap()
}

fn png(p: &Path, tag: &[u8]) {
    let mut b = b"\x89PNG\r\n\x1a\n".to_vec();
    b.extend_from_slice(tag);
    std::fs::write(p, b).unwrap();
}

#[tokio::test]
async fn media_serves_local_attachment_inside_import_root() {
    let (d, cfg, db) = setup();
    let root = d.path().join("exports");
    export(&root.join("a.json"), "700", json!([{"url": "a_files/pic.png", "fileName": "pic.png"}]));
    std::fs::create_dir_all(root.join("a_files")).unwrap();
    png(&root.join("a_files/pic.png"), b"inside");
    import_paths(&db, &[root]);
    let base = spawn(cfg, db.clone()).await;
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "700"))).await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "image/png");
    assert_eq!(r.headers()["content-disposition"], "inline");
    assert!(r.bytes().await.unwrap().ends_with(b"inside"));
}

#[tokio::test]
async fn crafted_local_path_outside_root_is_refused_even_with_remote_url() {
    let (d, cfg, db) = setup();
    let outside = d.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    png(&outside.join("secret.png"), b"SECRET-OUTSIDE");
    let root = d.path().join("exports");
    // 1) remote url + crafted localPath -> remote, never served
    export(&root.join("a.json"), "701", json!([{"url": "https://cdn.discordapp.com/attachments/1/2/x.png", "fileName": "x.png",
        "localPath": outside.join("secret.png").to_string_lossy()}]));
    // 2) relative url that escapes with .., plus crafted localPath
    export(&root.join("b.json"), "702", json!([{"url": "../outside/secret.png", "fileName": "secret.png",
        "localPath": outside.join("secret.png").to_string_lossy()}]));
    import_paths(&db, &[root]);
    let base = spawn(cfg, db.clone()).await;
    for ch in ["701", "702"] {
        let att: String = db.conn().unwrap().query_row("SELECT attachments_json FROM messages WHERE channel_id=?1", [ch], |r| r.get(0)).unwrap();
        assert!(!att.contains("localPath"), "export-supplied localPath must be dropped at import: {att}");
        let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, ch))).await.unwrap();
        assert_eq!(r.status(), 404, "channel {ch}");
    }
    // 3) Old databases may still hold a crafted localPath: simulate by writing it back.
    db.conn()
        .unwrap()
        .execute(
            "UPDATE messages SET attachments_json=?1 WHERE channel_id='701'",
            [json!([{"url": "https://cdn.discordapp.com/x.png", "localPath": outside.join("secret.png").to_string_lossy()}]).to_string()],
        )
        .unwrap();
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "701"))).await.unwrap();
    assert_eq!(r.status(), 404, "stored localPath with remote url is remote");
    db.conn()
        .unwrap()
        .execute(
            "UPDATE messages SET attachments_json=?1 WHERE channel_id='702'",
            [json!([{"url": "secret.png", "localPath": outside.join("secret.png").to_string_lossy()}]).to_string()],
        )
        .unwrap();
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "702"))).await.unwrap();
    assert_eq!(r.status(), 404, "stored localPath outside the root");
    assert!(!r.bytes().await.unwrap().windows(6).any(|w| w == b"SECRET"));
}

#[tokio::test]
async fn symlink_escape_from_export_folder_is_refused() {
    let (d, cfg, db) = setup();
    let outside = d.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    png(&outside.join("secret.png"), b"SECRET-SYMLINK");
    let root = d.path().join("exports");
    export(&root.join("a.json"), "703", json!([{"url": "a_files/link.png", "fileName": "link.png"}]));
    std::fs::create_dir_all(root.join("a_files")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret.png"), root.join("a_files/link.png")).unwrap();
    import_paths(&db, &[root]);
    let base = spawn(cfg, db.clone()).await;
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "703"))).await.unwrap();
    assert_eq!(r.status(), 404);
}

#[tokio::test]
async fn failed_import_does_not_make_its_folder_a_media_root() {
    let (d, cfg, db) = setup();
    // Good export in exports/ with a local attachment.
    let root = d.path().join("exports");
    export(&root.join("a.json"), "704", json!([{"url": "a_files/pic.png", "fileName": "pic.png"}]));
    std::fs::create_dir_all(root.join("a_files")).unwrap();
    png(&root.join("a_files/pic.png"), b"ok");
    import_paths(&db, &[root.clone()]);
    // A broken file elsewhere fails; its folder must not become a root.
    let other = d.path().join("elsewhere");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("deep.json"), "{not json").unwrap();
    png(&other.join("leak.png"), b"SECRET-FAILED-ROOT");
    let reps = import::import_paths(&db, &[other.join("deep.json")], &import::ImportOptions::default(), |_, _| {}).unwrap();
    assert_eq!(reps[0].status, "error");
    let roots = import::media_roots(&db.conn().unwrap()).unwrap();
    assert_eq!(roots, vec![std::fs::canonicalize(&root).unwrap()], "{roots:?}");
    // Simulate an old row whose stored localPath points into the failed folder.
    db.conn()
        .unwrap()
        .execute(
            "UPDATE messages SET attachments_json=?1 WHERE channel_id='704'",
            [json!([{"url": "leak.png", "localPath": other.join("leak.png").to_string_lossy()}]).to_string()],
        )
        .unwrap();
    let base = spawn(cfg, db.clone()).await;
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "704"))).await.unwrap();
    assert_eq!(r.status(), 404);
}

#[tokio::test]
async fn non_media_files_are_not_served() {
    let (d, cfg, db) = setup();
    let root = d.path().join("exports");
    export(&root.join("a.json"), "705", json!([{"url": "a_files/page.html", "fileName": "page.html"}]));
    std::fs::create_dir_all(root.join("a_files")).unwrap();
    std::fs::write(root.join("a_files/page.html"), "<script>alert(1)</script>").unwrap();
    import_paths(&db, &[root]);
    let base = spawn(cfg, db.clone()).await;
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "705"))).await.unwrap();
    assert_eq!(r.status(), 404);
}
