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

/// Simulate an old database that stored an export-supplied localPath.
fn set_local_path(db: &discord_analyzer::db::Db, channel: &str, local: &Path) {
    let c = db.conn().unwrap();
    let att: String = c.query_row("SELECT attachments_json FROM messages WHERE channel_id=?1", [channel], |r| r.get(0)).unwrap();
    let mut v: serde_json::Value = serde_json::from_str(&att).unwrap();
    v[0]["localPath"] = json!(local.to_string_lossy());
    c.execute("UPDATE messages SET attachments_json=?2 WHERE channel_id=?1", rusqlite::params![channel, v.to_string()]).unwrap();
}

#[tokio::test]
async fn duplicate_import_from_another_folder_does_not_add_a_media_root() {
    let (d, cfg, db) = setup();
    let exports = d.path().join("exports");
    let home = d.path().join("home");
    export(&exports.join("a.json"), "710", json!([{"url": "a_files/pic.png", "fileName": "pic.png"}]));
    import_paths(&db, std::slice::from_ref(&exports));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::copy(exports.join("a.json"), home.join("copy.json")).unwrap();
    png(&home.join("private.png"), b"PRIVATE-HOME");
    let r = import_paths(&db, std::slice::from_ref(&home));
    assert_eq!(r[0].status, "duplicate", "{r:?}");
    let roots = import::media_roots(&db.conn().unwrap()).unwrap();
    assert!(roots.iter().all(|r| !r.ends_with("home")), "{roots:?}");
    set_local_path(&db, "710", &home.join("private.png"));
    let base = spawn(cfg, db.clone()).await;
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "710"))).await.unwrap();
    assert_eq!(r.status(), 404);

    // Same, but the original row is a legacy row without a content hash: the
    // lazy backfill detects the duplicate, and still adds no root.
    db.conn().unwrap().execute("UPDATE import_files SET content_sha256=NULL", []).unwrap();
    let home2 = d.path().join("home2");
    std::fs::create_dir_all(&home2).unwrap();
    std::fs::copy(exports.join("a.json"), home2.join("copy.json")).unwrap();
    png(&home2.join("private.png"), b"PRIVATE-HOME2");
    let r = import_paths(&db, std::slice::from_ref(&home2));
    assert_eq!(r[0].status, "duplicate", "{r:?}");
    let roots = import::media_roots(&db.conn().unwrap()).unwrap();
    assert!(roots.iter().all(|r| !r.ends_with("home2") && !r.ends_with("home")), "{roots:?}");
    set_local_path(&db, "710", &home2.join("private.png"));
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "710"))).await.unwrap();
    assert_eq!(r.status(), 404);
}

/// A root recorded for another channel's import must not let that channel's
/// folder serve media for this message.
#[tokio::test]
async fn media_is_checked_against_its_own_channels_import_root() {
    let (d, cfg, db) = setup();
    let a = d.path().join("a-exports");
    let b = d.path().join("b-exports");
    export(&a.join("a.json"), "720", json!([{"url": "x.png", "fileName": "x.png"}]));
    export(&b.join("b.json"), "721", json!([{"url": "y.png", "fileName": "y.png"}]));
    png(&b.join("y.png"), b"B-FILE");
    import_paths(&db, std::slice::from_ref(&a));
    import_paths(&db, std::slice::from_ref(&b));
    // Message of channel 720 with a stored localPath into b's root.
    set_local_path(&db, "720", &b.join("y.png"));
    let base = spawn(cfg, db.clone()).await;
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "720"))).await.unwrap();
    assert_eq!(r.status(), 404, "other channel's root must not apply");
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "721"))).await.unwrap();
    assert_eq!(r.status(), 200, "own root still works");
}

#[tokio::test]
async fn prefix_sibling_encoded_dotdot_windows_and_unc_paths_are_refused() {
    let (d, cfg, db) = setup();
    let root = d.path().join("exports");
    let sibling = d.path().join("exports-evil");
    std::fs::create_dir_all(&sibling).unwrap();
    png(&sibling.join("s.png"), b"SIBLING");
    let outside = d.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    png(&outside.join("o.png"), b"OUTSIDE");
    let chans = ["730", "731", "732", "733", "734", "735"];
    for ch in chans {
        export(&root.join(format!("{ch}.json")), ch, json!([{"url": "p.png", "fileName": "p.png"}]));
    }
    import_paths(&db, std::slice::from_ref(&root));
    set_local_path(&db, "730", &sibling.join("s.png")); // prefix sibling
    set_local_path(&db, "731", &root.join("..%2foutside%2fo.png")); // encoded ..
    set_local_path(&db, "732", &root.join("%2e%2e/outside/o.png"));
    set_local_path(&db, "733", Path::new("C:\\outside\\o.png")); // Windows drive path
    set_local_path(&db, "734", Path::new("\\\\server\\share\\o.png")); // UNC
    set_local_path(&db, "735", &root.join("../outside/o.png")); // plain ..
    let base = spawn(cfg, db.clone()).await;
    for ch in chans {
        let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, ch))).await.unwrap();
        assert_eq!(r.status(), 404, "channel {ch}");
    }
}

/// Beatrice (round 2): old databases get import_roots backfilled from the
/// root each successful import recorded; rows that never recorded one stay
/// without (media fails closed).
#[test]
fn migration_backfills_import_roots_from_recorded_roots_only() {
    let (d, cfg, db) = setup();
    let root = d.path().join("exports");
    export(&root.join("a.json"), "740", json!([]));
    import_paths(&db, std::slice::from_ref(&root));
    let c = db.conn().unwrap();
    c.execute("DELETE FROM import_roots", []).unwrap();
    c.execute("UPDATE meta SET value='2' WHERE key='schema_version'", []).unwrap(); // a v2 database
    // A failed/older row without a recorded root.
    c.execute("INSERT INTO import_files(path,fingerprint,status,root) VALUES('/nowhere/x.json','fp','done',NULL)", []).unwrap();
    drop(c);
    let db2 = discord_analyzer::db::Db::open(&cfg.db_path()).unwrap();
    let roots = import::media_roots(&db2.conn().unwrap()).unwrap();
    assert_eq!(roots.len(), 1, "{roots:?}");
    assert!(roots[0].ends_with("exports"), "{roots:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_directory_inside_root_pointing_outside_is_refused() {
    let (d, cfg, db) = setup();
    let root = d.path().join("exports");
    let outside = d.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    png(&outside.join("o.png"), b"OUTSIDE-DIR");
    export(&root.join("a.json"), "750", json!([{"url": "link/o.png", "fileName": "o.png"}]));
    std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
    import_paths(&db, std::slice::from_ref(&root));
    let base = spawn(cfg, db.clone()).await;
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "750"))).await.unwrap();
    assert_eq!(r.status(), 404);
}

/// Old databases without recorded roots: re-importing the same path
/// ("unchanged") records that path's own root, so media works again.
#[tokio::test]
async fn unchanged_reimport_of_same_path_records_its_root() {
    let (d, cfg, db) = setup();
    let root = d.path().join("exports");
    export(&root.join("a.json"), "760", json!([{"url": "a_files/pic.png", "fileName": "pic.png"}]));
    std::fs::create_dir_all(root.join("a_files")).unwrap();
    png(&root.join("a_files/pic.png"), b"inside");
    import_paths(&db, std::slice::from_ref(&root));
    let c = db.conn().unwrap();
    c.execute("DELETE FROM import_roots", []).unwrap();
    c.execute("UPDATE import_files SET root=NULL", []).unwrap();
    c.execute("UPDATE messages SET import_path=NULL", []).unwrap();
    drop(c);
    let base = spawn(cfg, db.clone()).await;
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "760"))).await.unwrap();
    assert_eq!(r.status(), 404, "no recorded root: fails closed");
    let r = import_paths(&db, std::slice::from_ref(&root));
    assert_eq!(r[0].status, "unchanged", "{r:?}");
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "760"))).await.unwrap();
    assert_eq!(r.status(), 200, "same-path re-import records the root");
}

fn roots_rows(db: &discord_analyzer::db::Db) -> Vec<(String, String)> {
    let c = db.conn().unwrap();
    c.prepare("SELECT path, root FROM import_roots ORDER BY path, root").unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap()
}

fn set_version(db: &discord_analyzer::db::Db, v: i64) {
    db.conn().unwrap().execute("UPDATE meta SET value=?1 WHERE key='schema_version'", [v.to_string()]).unwrap();
}

/// Beatrice (round 4): a stale import_roots row left by the a2e1f80 duplicate
/// bug is removed by the one-time v3 rebuild; bad roots ("/", relative, "..",
/// non-canonical) recorded in import_files are not copied.
#[tokio::test]
async fn v3_migration_removes_stale_roots_and_skips_bad_roots() {
    let (d, cfg, db) = setup();
    let root = d.path().join("jan-export");
    let home = d.path().join("home");
    export(&root.join("a.json"), "770", json!([{"url": "a_files/pic.png", "fileName": "pic.png"}]));
    std::fs::create_dir_all(root.join("a_files")).unwrap();
    png(&root.join("a_files/pic.png"), b"inside");
    std::fs::create_dir_all(&home).unwrap();
    png(&home.join("private.png"), b"SECRET");
    import_paths(&db, std::slice::from_ref(&root));
    let c = db.conn().unwrap();
    // Plant the a2e1f80 leftover: a duplicate's folder recorded as a root.
    let jan_path: String = c.query_row("SELECT path FROM import_files WHERE status='done'", [], |r| r.get(0)).unwrap();
    c.execute("INSERT INTO import_roots(path, root) VALUES(?1, ?2)", rusqlite::params![jan_path, home.to_string_lossy()]).unwrap();
    c.execute("INSERT INTO import_roots(path, root) VALUES(?1, '/')", rusqlite::params![jan_path]).unwrap();
    // Bad roots recorded on done import rows.
    for (i, bad) in ["/", "relative/dir", "", "/tmp/../etc"].iter().enumerate() {
        c.execute("INSERT INTO import_files(path,fingerprint,status,root) VALUES(?1,'fp','done',?2)", rusqlite::params![format!("/bad/{i}.json"), bad]).unwrap();
    }
    // Simulate a v2 database.
    set_version(&db, 2);
    drop(c);
    set_local_path(&db, "770", &home.join("private.png"));
    let base = spawn(cfg.clone(), db.clone()).await;
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "770"))).await.unwrap();
    assert_eq!(r.status(), 200, "planted stale root serves home/ before the migration");

    let db2 = discord_analyzer::db::Db::open(&cfg.db_path()).unwrap();
    let rows = roots_rows(&db2);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].1.ends_with("jan-export"), "{rows:?}");
    let v: String = db2.conn().unwrap().query_row("SELECT value FROM meta WHERE key='schema_version'", [], |r| r.get(0)).unwrap();
    assert_eq!(v, "3");
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "770"))).await.unwrap();
    assert_eq!(r.status(), 404, "stale root removed");
    set_local_path(&db, "770", &root.join("a_files/pic.png"));
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "770"))).await.unwrap();
    assert_eq!(r.status(), 200, "legit root kept");
}

/// The v3 rebuild runs once: a root deleted by hand afterwards stays deleted
/// across Db::open.
#[test]
fn v3_migration_runs_once() {
    let (d, cfg, db) = setup();
    let root = d.path().join("exports");
    export(&root.join("a.json"), "780", json!([]));
    import_paths(&db, std::slice::from_ref(&root));
    assert_eq!(roots_rows(&db).len(), 1);
    db.conn().unwrap().execute("DELETE FROM import_roots", []).unwrap();
    let db2 = discord_analyzer::db::Db::open(&cfg.db_path()).unwrap();
    assert_eq!(roots_rows(&db2).len(), 0, "migration must not re-add roots on every open");
}

#[test]
fn valid_media_root_rules() {
    use discord_analyzer::db::valid_media_root;
    assert!(!valid_media_root("/"));
    assert!(!valid_media_root(""));
    assert!(!valid_media_root("relative/dir"));
    assert!(!valid_media_root("/tmp/../etc"));
    assert!(!valid_media_root("/tmp/./x"));
    let d = tempfile::tempdir().unwrap();
    let p = std::fs::canonicalize(d.path()).unwrap();
    assert!(valid_media_root(p.to_str().unwrap()));
    assert!(!valid_media_root(&format!("{}/", p.display())), "trailing slash is not canonical");
    #[cfg(unix)]
    {
        let link = p.parent().unwrap().join(format!("da-link-{}", std::process::id()));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&p, &link).unwrap();
        assert!(!valid_media_root(link.to_str().unwrap()), "symlink is not canonical");
        std::fs::remove_file(&link).unwrap();
    }
    assert!(valid_media_root("/nonexistent/folder/for/test"), "missing absolute folder is harmless");
}

/// Beatrice (round 4, optional): a different export that claims an existing
/// channel id adds its folder only for the messages it wrote.
#[tokio::test]
async fn attachment_is_checked_against_the_root_of_the_import_that_wrote_it() {
    let (d, cfg, db) = setup();
    let jan = d.path().join("jan-export");
    let home = d.path().join("home");
    let doc = |path: &Path, msgs: serde_json::Value| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, json!({"guild": {"id": "70", "name": "G"}, "channel": {"id": "820", "name": "c"}, "messages": msgs}).to_string()).unwrap();
    };
    doc(&jan.join("a.json"), json!([{"id": "j1", "timestamp": "2024-01-01T00:00:00+00:00", "author": {"id": "1", "name": "ann"}, "content": "pic",
        "attachments": [{"url": "pic.png", "fileName": "pic.png"}]}]));
    png(&jan.join("pic.png"), b"JAN");
    doc(&home.join("b.json"), json!([{"id": "h1", "timestamp": "2024-02-01T00:00:00+00:00", "author": {"id": "1", "name": "ann"}, "content": "other",
        "attachments": [{"url": "private.png", "fileName": "private.png"}]}]));
    png(&home.join("private.png"), b"SECRET");
    import_paths(&db, std::slice::from_ref(&jan));
    let r = import_paths(&db, std::slice::from_ref(&home));
    assert_eq!(r[0].status, "imported", "{r:?}");
    let c = db.conn().unwrap();
    let j1: i64 = c.query_row("SELECT rowid FROM messages WHERE id='j1'", [], |r| r.get(0)).unwrap();
    let h1: i64 = c.query_row("SELECT rowid FROM messages WHERE id='h1'", [], |r| r.get(0)).unwrap();
    // January's message with a stored localPath pointing into home/.
    let att = json!([{"url": "pic.png", "fileName": "pic.png", "localPath": home.join("private.png").to_string_lossy()}]).to_string();
    c.execute("UPDATE messages SET attachments_json=?1 WHERE rowid=?2", rusqlite::params![att, j1]).unwrap();
    drop(c);
    let base = spawn(cfg, db.clone()).await;
    let r = reqwest::get(format!("{base}/api/media/{j1}/0")).await.unwrap();
    assert_eq!(r.status(), 404, "jan message must not use home's root");
    let r = reqwest::get(format!("{base}/api/media/{h1}/0")).await.unwrap();
    assert_eq!(r.status(), 200, "home's own message uses home's root");
}

/// Emilia (round 4): the messages API returns resolved mentions instead of []
/// when the export left `mentions` empty but the content has <@id> tokens.
#[test]
fn messages_api_resolves_mentions_from_content() {
    let (d, _cfg, db) = setup();
    let p = d.path().join("m.json");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, json!({"guild": {"id": "70", "name": "G"}, "channel": {"id": "830", "name": "c"}, "messages": [
        {"id": "a1", "timestamp": "2024-01-01T00:00:00+00:00", "author": {"id": "1", "name": "ann"}, "content": "hi", "mentions": []},
        {"id": "a2", "timestamp": "2024-01-01T00:01:00+00:00", "author": {"id": "2", "name": "bob", "nickname": "Bobby"}, "content": "hello", "mentions": []},
        {"id": "a3", "timestamp": "2024-01-01T00:02:00+00:00", "author": {"id": "1", "name": "ann"},
         "content": "<@2> and <@!2> and <@999999999999999999> and <@&5>", "mentions": []}
    ]}).to_string()).unwrap();
    import_paths(&db, std::slice::from_ref(&p));
    let c = db.conn().unwrap();
    let v = discord_analyzer::messages::query(&c, "m.id='a3'", vec![], "").unwrap();
    assert_eq!(v[0].mentions, json!([
        {"id": "2", "name": "Bobby", "kind": "user"},
        {"id": "999999999999999999", "name": null, "kind": "user"},
        {"id": "5", "name": null, "kind": "role"}
    ]));
    let v = discord_analyzer::messages::query(&c, "m.id='a1'", vec![], "").unwrap();
    assert_eq!(v[0].mentions, json!([]));
}

#[test]
fn catalog_tmp_files_are_cleaned_on_startup() {
    let (d, mut cfg, _db) = setup();
    cfg.data_dir = d.path().join("data");
    let cache = cfg.data_dir.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join(".models-123-featherless-456.tmp"), b"x").unwrap();
    std::fs::write(cache.join("models-featherless.json"), b"{}").unwrap();
    std::fs::create_dir_all(cache.join(".models-dir.tmp")).unwrap();
    assert_eq!(discord_analyzer::llm::catalog::cleanup_tmp(&cfg), 1);
    assert!(!cache.join(".models-123-featherless-456.tmp").exists());
    assert!(cache.join("models-featherless.json").exists());
    assert!(cache.join(".models-dir.tmp").exists());
}

fn set_msg_local_path(db: &discord_analyzer::db::Db, id: &str, local: &Path) -> i64 {
    let c = db.conn().unwrap();
    let (rowid, att): (i64, String) = c.query_row("SELECT rowid, attachments_json FROM messages WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    let mut v: serde_json::Value = serde_json::from_str(&att).unwrap();
    v[0]["localPath"] = json!(local.to_string_lossy());
    c.execute("UPDATE messages SET attachments_json=?1 WHERE rowid=?2", rusqlite::params![v.to_string(), rowid]).unwrap();
    rowid
}

/// Beatrice (round 3, b): legacy messages (import_path NULL) in a channel
/// imported from several folders fell back to all channel roots, so a stored
/// localPath into a spoofing export's folder was served (200). Now the stored
/// localPath must also be the attachment's own relative url.
#[tokio::test]
async fn legacy_spoof_in_multi_import_channel_is_refused() {
    let (d, cfg, db) = setup();
    let jan = d.path().join("jan-export");
    let home = d.path().join("home");
    let doc = |path: &Path, msgs: serde_json::Value| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, json!({"guild": {"id": "70", "name": "G"}, "channel": {"id": "820", "name": "c"}, "messages": msgs}).to_string()).unwrap();
    };
    doc(&jan.join("a.json"), json!([{"id": "j1", "timestamp": "2024-01-01T00:00:00+00:00", "author": {"id": "1", "name": "ann"}, "content": "pic",
        "attachments": [{"url": "pic.png", "fileName": "pic.png"}]}]));
    png(&jan.join("pic.png"), b"JAN");
    doc(&home.join("b.json"), json!([{"id": "h1", "timestamp": "2024-02-01T00:00:00+00:00", "author": {"id": "1", "name": "ann"}, "content": "other",
        "attachments": [{"url": "private.png", "fileName": "private.png"}]}]));
    png(&home.join("private.png"), b"SECRET");
    import_paths(&db, std::slice::from_ref(&jan));
    import_paths(&db, std::slice::from_ref(&home));
    // Legacy state: provenance unknown for both, as after migrating a DB where
    // both imports predate import_path.
    db.conn().unwrap().execute("UPDATE messages SET import_path=NULL", []).unwrap();
    let j1 = set_msg_local_path(&db, "j1", &home.join("private.png"));
    let base = spawn(cfg, db.clone()).await;
    let r = reqwest::get(format!("{base}/api/media/{j1}/0")).await.unwrap();
    assert_eq!(r.status(), 404, "legacy spoofed localPath must be refused");
    // Round 6: even the legitimate legacy attachment is refused while the
    // channel has several successful imports and the message has no provenance.
    let j1b = set_msg_local_path(&db, "j1", &jan.join("pic.png"));
    let r = reqwest::get(format!("{base}/api/media/{j1b}/0")).await.unwrap();
    assert_eq!(r.status(), 404, "legacy + multi-import channel: no local media");
}

/// Round 6: a legacy message (NULL import_path) whose channel has exactly one
/// successful import is still served from that import's root.
#[tokio::test]
async fn legacy_message_with_single_import_channel_is_served() {
    let (d, cfg, db) = setup();
    let root = d.path().join("exports");
    export(&root.join("a.json"), "840", json!([{"url": "a_files/pic.png", "fileName": "pic.png"}]));
    std::fs::create_dir_all(root.join("a_files")).unwrap();
    png(&root.join("a_files/pic.png"), b"inside");
    import_paths(&db, std::slice::from_ref(&root));
    db.conn().unwrap().execute("UPDATE messages SET import_path=NULL", []).unwrap();
    let base = spawn(cfg, db.clone()).await;
    let r = reqwest::get(format!("{base}/api/media/{}/0", rowid_for(&db, "840"))).await.unwrap();
    assert_eq!(r.status(), 200);
}

/// Round 6: a legacy message (NULL import_path) that already existed is not
/// given provenance by a later import that reuses its message id.
#[test]
fn later_import_does_not_fill_legacy_null_import_path() {
    let (d, _cfg, db) = setup();
    let jan = d.path().join("jan-export");
    let home = d.path().join("home");
    let doc = |path: &Path, content: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, json!({"guild": {"id": "70", "name": "G"}, "channel": {"id": "820", "name": "c"}, "messages": [
            {"id": "j1", "timestamp": "2024-01-01T00:00:00+00:00", "author": {"id": "1", "name": "ann"}, "content": content}]}).to_string()).unwrap();
    };
    doc(&jan.join("a.json"), "original");
    doc(&home.join("b.json"), "crafted");
    import_paths(&db, std::slice::from_ref(&jan));
    db.conn().unwrap().execute("UPDATE messages SET import_path=NULL WHERE id='j1'", []).unwrap();
    let r = import_paths(&db, std::slice::from_ref(&home));
    assert_eq!(r[0].status, "imported", "{r:?}");
    let after: Option<String> = db.conn().unwrap().query_row("SELECT import_path FROM messages WHERE id='j1'", [], |r| r.get(0)).unwrap();
    assert_eq!(after, None, "legacy NULL provenance must stay NULL");
}

/// Beatrice (round 3, a): importing an export that reuses an existing message
/// id must not move that message's provenance to the new import.
#[test]
fn import_never_overwrites_existing_import_path() {
    let (d, _cfg, db) = setup();
    let jan = d.path().join("jan-export");
    let home = d.path().join("home");
    let doc = |path: &Path, content: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, json!({"guild": {"id": "70", "name": "G"}, "channel": {"id": "820", "name": "c"}, "messages": [
            {"id": "j1", "timestamp": "2024-01-01T00:00:00+00:00", "author": {"id": "1", "name": "ann"}, "content": content}]}).to_string()).unwrap();
    };
    doc(&jan.join("a.json"), "original");
    doc(&home.join("b.json"), "crafted");
    import_paths(&db, std::slice::from_ref(&jan));
    let c = db.conn().unwrap();
    let before: String = c.query_row("SELECT import_path FROM messages WHERE id='j1'", [], |r| r.get(0)).unwrap();
    assert!(before.ends_with("jan-export/a.json"), "{before}");
    drop(c);
    let r = import_paths(&db, std::slice::from_ref(&home));
    assert_eq!(r[0].status, "imported", "{r:?}");
    let after: String = db.conn().unwrap().query_row("SELECT import_path FROM messages WHERE id='j1'", [], |r| r.get(0)).unwrap();
    assert_eq!(after, before, "provenance must stay with the first import");
}

#[test]
fn messages_api_resolves_channel_mentions_and_inline_emojis() {
    let (d, _cfg, db) = setup();
    let p = d.path().join("m.json");
    std::fs::write(&p, json!({"guild": {"id": "70", "name": "G"}, "channel": {"id": "830", "name": "general"}, "messages": [
        {"id": "c1", "timestamp": "2024-01-01T00:00:00+00:00", "author": {"id": "1", "name": "ann"},
         "content": "see <#830> and <#123> hi <@1> <:pog:600000000000000001> <a:dance:600000000000000002> <:pog:600000000000000001>", "mentions": [], "inlineEmojis": []}
    ]}).to_string()).unwrap();
    import_paths(&db, std::slice::from_ref(&p));
    let c = db.conn().unwrap();
    let v = discord_analyzer::messages::query(&c, "m.id='c1'", vec![], "").unwrap();
    assert_eq!(v[0].mentions, json!([
        {"id": "830", "name": "general", "kind": "channel"},
        {"id": "123", "name": null, "kind": "channel"},
        {"id": "1", "name": "ann", "kind": "user"}
    ]));
    assert_eq!(v[0].inline_emojis, json!([
        {"id": "600000000000000001", "name": "pog", "animated": false, "code": "<:pog:600000000000000001>"},
        {"id": "600000000000000002", "name": "dance", "animated": true, "code": "<a:dance:600000000000000002>"}
    ]));
}

#[cfg(unix)]
#[test]
fn cache_cleanup_refuses_symlinked_cache_dir() {
    let (d, mut cfg, _db) = setup();
    cfg.data_dir = d.path().join("data");
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let target = d.path().join("elsewhere");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join(".models-1-x-2.tmp"), b"x").unwrap();
    std::os::unix::fs::symlink(&target, cfg.data_dir.join("cache")).unwrap();
    assert_eq!(discord_analyzer::llm::catalog::cleanup_tmp(&cfg), 0);
    assert!(target.join(".models-1-x-2.tmp").exists());
}

/// Round 7: import_path '' is treated like NULL by the legacy suffix check:
/// in a single-import channel a legacy attachment whose url is pic.png must
/// not serve other.png.
#[tokio::test]
async fn legacy_empty_import_path_suffix_check_blocks_other_file() {
    let (d, cfg, db) = setup();
    let root = d.path().join("exports");
    export(&root.join("a.json"), "850", json!([{"url": "pic.png", "fileName": "pic.png"}]));
    png(&root.join("pic.png"), b"PIC");
    png(&root.join("other.png"), b"OTHER");
    import_paths(&db, std::slice::from_ref(&root));
    let base = spawn(cfg, db.clone()).await;
    let rowid = rowid_for(&db, "850");
    for legacy in ["", "NULL"] {
        let sql = if legacy == "NULL" { "UPDATE messages SET import_path=NULL" } else { "UPDATE messages SET import_path=''" };
        db.conn().unwrap().execute(sql, []).unwrap();
        set_local_path(&db, "850", &root.join("pic.png"));
        let r = reqwest::get(format!("{base}/api/media/{rowid}/0")).await.unwrap();
        assert_eq!(r.status(), 200, "own file, import_path {legacy:?}");
        set_local_path(&db, "850", &root.join("other.png"));
        let r = reqwest::get(format!("{base}/api/media/{rowid}/0")).await.unwrap();
        assert_eq!(r.status(), 404, "other.png with url pic.png, import_path {legacy:?}");
    }
}

/// Round 7: a crafted export claiming channel 999 that reuses a legacy
/// message id must not move that message to channel 999, and its media stays 404.
#[tokio::test]
async fn crafted_export_cannot_move_existing_message_to_another_channel() {
    let (d, cfg, db) = setup();
    let jan = d.path().join("jan-export");
    let evil = d.path().join("evil");
    let doc = |path: &Path, channel: &str, att: serde_json::Value| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, json!({"guild": {"id": "70", "name": "G"}, "channel": {"id": channel, "name": "c"}, "messages": [
            {"id": "j1", "timestamp": "2024-01-01T00:00:00+00:00", "author": {"id": "1", "name": "ann"}, "content": "pic", "attachments": att}]}).to_string()).unwrap();
    };
    doc(&jan.join("a.json"), "820", json!([{"url": "pic.png", "fileName": "pic.png"}]));
    png(&jan.join("pic.png"), b"JAN");
    import_paths(&db, std::slice::from_ref(&jan));
    db.conn().unwrap().execute("UPDATE messages SET import_path=NULL", []).unwrap();
    doc(&evil.join("b.json"), "999", json!([{"url": "secret.png", "fileName": "secret.png"}]));
    png(&evil.join("secret.png"), b"SECRET");
    let r = import_paths(&db, std::slice::from_ref(&evil));
    assert_eq!(r[0].status, "imported", "{r:?}");
    let c = db.conn().unwrap();
    let (rowid, ch, ip): (i64, String, Option<String>) = c
        .query_row("SELECT rowid, channel_id, import_path FROM messages WHERE id='j1'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap();
    assert_eq!(ch, "820", "existing message keeps its channel");
    assert_eq!(ip, None, "legacy provenance stays NULL");
    drop(c);
    let base = spawn(cfg, db.clone()).await;
    let r = reqwest::get(format!("{base}/api/media/{rowid}/0")).await.unwrap();
    assert_eq!(r.status(), 404, "crafted attachment must not be served");
}

#[test]
fn import_prunes_orphan_authors() {
    let (d, _cfg, db) = setup();
    let jan = d.path().join("jan-export");
    let other = d.path().join("other");
    let doc = |path: &Path, author: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, json!({"guild": {"id": "70", "name": "G"}, "channel": {"id": "820", "name": "c"}, "messages": [
            {"id": "j1", "timestamp": "2024-01-01T00:00:00+00:00", "author": {"id": author, "name": author}, "content": "x"}]}).to_string()).unwrap();
    };
    doc(&jan.join("a.json"), "ann");
    doc(&other.join("b.json"), "bob");
    import_paths(&db, std::slice::from_ref(&jan));
    import_paths(&db, std::slice::from_ref(&other));
    let ids: Vec<String> = db.conn().unwrap().prepare("SELECT id FROM authors ORDER BY id").unwrap()
        .query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(ids, vec!["bob".to_string()], "ann no longer authors any message");
}
