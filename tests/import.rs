mod common;
use common::*;
use discord_analyzer::{fixtures, import};

#[test]
fn imports_tiny_fixture_with_all_fields() {
    let (_d, _cfg, db) = setup();
    let r = import_paths(&db, &[fixtures().join("tiny.json")]);
    assert_eq!(r[0].status, "imported");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages"), 10);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM authors"), 2);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages WHERE reply_to='101'"), 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages WHERE has_attachment=1"), 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages WHERE is_pinned=1"), 1);
    assert_eq!(count(&db, "SELECT SUM(count) FROM reactions"), 3);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'ramen'"), 3);
    // Relative media path resolved against the export folder.
    let att: String = db.conn().unwrap().query_row("SELECT attachments_json FROM messages WHERE id='104'", [], |r| r.get(0)).unwrap();
    assert!(att.contains("localPath") && att.contains("menu_files/menu.png"), "{att}");
}

#[test]
fn reimport_is_idempotent_and_skips_unchanged() {
    let (_d, _cfg, db) = setup();
    let set = fixtures().join("set");
    let r1 = import_paths(&db, &[set.clone()]);
    assert_eq!(r1.len(), 5);
    assert!(r1.iter().all(|r| r.status == "imported"), "{r1:?}");
    let n = count(&db, "SELECT COUNT(*) FROM messages");
    let fts = count(&db, "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'tonight'");
    let r2 = import_paths(&db, &[set.clone()]);
    assert!(r2.iter().all(|r| r.status == "unchanged"));
    // Forced re-import upserts in place: same counts, FTS not duplicated.
    import::import_paths(&db, &[set], &import::ImportOptions { force: true, ..Default::default() }, |_, _| {}).unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages"), n);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'tonight'"), fts);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM reactions r LEFT JOIN messages m ON m.rowid=r.message_rowid WHERE m.rowid IS NULL"), 0);
}

#[test]
fn header_after_messages_and_csv() {
    let (_d, _cfg, db) = setup();
    import_paths(&db, &[fixtures().join("set")]);
    // DM file has guild/channel AFTER messages[] (two-pass path).
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages WHERE channel_id='930000000000000001'"), 150);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM channels WHERE id='930000000000000001' AND guild_id='0'"), 1);
    // CSV: channel id/name parsed from the exporter file name, joined to the JSON guild.
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages WHERE channel_id='910000000000000004'"), 120);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM channels WHERE id='910000000000000004' AND name='old-archive' AND guild_id='900000000000000001'"), 1);
    assert!(count(&db, "SELECT COUNT(*) FROM reactions r JOIN messages m ON m.rowid=r.message_rowid WHERE m.channel_id='910000000000000004'") > 0);
}

#[test]
fn csv_rows_duplicating_json_messages_are_skipped() {
    let (d, _cfg, db) = setup();
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let csv = d.path().join("Tiny Guild - Text - food [500].csv");
    std::fs::write(
        &csv,
        "AuthorID,Author,Date,Content,Attachments,Reactions\n1,alice,2024-03-04T10:00:00.000+00:00,Anyone want to grab ramen tonight? 🍜,,\n1,alice,2024-05-01T10:00:00.000+00:00,only in csv,,👍 (2)\n",
    )
    .unwrap();
    import_paths(&db, &[csv]);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages WHERE channel_id='500'"), 11);
}

#[test]
fn resumes_after_simulated_crash() {
    let (d, _cfg, db) = setup();
    let p = d.path().join("chan.json");
    fixtures::generate(&p, &fixtures::GenOptions { messages: Some(1000), ..Default::default() }).unwrap();
    let opts = import::ImportOptions { batch_size: 100, crash_after: Some(350), ..Default::default() };
    let err = import::import_file(&db, &p, &opts, &mut |_, _| {}).unwrap_err();
    assert!(err.to_string().contains("simulated crash"), "{err}");
    // Only whole committed batches are persisted.
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages"), 300);
    assert_eq!(count(&db, "SELECT messages_done FROM import_files"), 300);
    assert_eq!(db.conn().unwrap().query_row("SELECT status FROM import_files", [], |r| r.get::<_, String>(0)).unwrap(), "in_progress");
    let rep = import::import_file(&db, &p, &import::ImportOptions { batch_size: 100, ..Default::default() }, &mut |_, _| {}).unwrap();
    assert_eq!(rep.skipped_resume, 300);
    assert_eq!(rep.status, "imported");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages"), 1000);
    assert_eq!(count(&db, "SELECT messages_done FROM import_files"), 1000);
}

#[test]
fn changed_file_is_reimported() {
    let (d, _cfg, db) = setup();
    let p = d.path().join("chan.json");
    fixtures::generate(&p, &fixtures::GenOptions { messages: Some(100), ..Default::default() }).unwrap();
    import_paths(&db, &[p.clone()]);
    fixtures::generate(&p, &fixtures::GenOptions { messages: Some(140), ..Default::default() }).unwrap();
    let r = import_paths(&db, &[p]);
    assert_eq!(r[0].status, "imported");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages"), 140);
}

#[test]
fn malformed_file_reports_error_and_continues() {
    let (d, _cfg, db) = setup();
    let bad = d.path().join("a_bad.json");
    std::fs::write(&bad, "{\"guild\":{\"id\":\"1\",\"name\":\"g\"},\"channel\":{\"id\":\"2\",\"name\":\"c\"},\"messages\":[{\"id\":\"1\",\"timestamp\":\"2024-01-01T00:00:00+00:00\",\"author\":{\"id\":\"1\",\"name\":\"x\"},\"content\":\"ok\"},{oops").unwrap();
    let good = d.path().join("b_good.json");
    fixtures::generate(&good, &fixtures::GenOptions { messages: Some(10), ..Default::default() }).unwrap();
    let r = import_paths(&db, &[d.path().to_path_buf()]);
    assert_eq!(r.len(), 2);
    assert_eq!(r[0].status, "error");
    assert_eq!(r[1].status, "imported");
}

fn vm_hwm_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("VmHWM")).map(|l| l.split_whitespace().nth(1).unwrap().parse().unwrap()))
        .unwrap_or(0)
}

/// ~60 MB single file: proves the importer streams (peak RSS grows far less
/// than the file size) and handles big files end to end.
#[test]
fn large_file_streams_with_flat_memory() {
    let mb: u64 = std::env::var("DA_LARGE_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(60);
    let (d, _cfg, db) = setup();
    let p = d.path().join("big.json");
    let (n, bytes) = fixtures::generate(&p, &fixtures::GenOptions { messages: None, min_bytes: Some(mb * 1024 * 1024), ..Default::default() }).unwrap();
    assert!(bytes >= mb * 1024 * 1024);
    let before = vm_hwm_kb();
    let t = std::time::Instant::now();
    let r = import::import_file(&db, &p, &import::ImportOptions::default(), &mut |_, _| {}).unwrap();
    let grew_mb = (vm_hwm_kb().saturating_sub(before)) / 1024;
    eprintln!("large import: {n} messages, {:.1} MB, {:.1}s, peak RSS growth {grew_mb} MB", bytes as f64 / 1048576.0, t.elapsed().as_secs_f64());
    assert_eq!(r.messages, n);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages") as u64, n);
    // A whole-file parse into serde_json::Value would need several times the file size.
    assert!(grew_mb < mb, "peak RSS grew {grew_mb} MB for a {mb} MB file; importer is not streaming");
}

fn hwm_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status").unwrap().lines().find(|l| l.starts_with("VmHWM:")).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse().ok()).unwrap_or(0)
}

/// L5: one huge message must not be buffered whole. A 200 MB single-message
/// export is skipped with an 8 MB per-message cap; memory stays bounded.
#[test]
fn single_huge_message_is_capped_while_streaming() {
    let (d, _cfg, db) = setup();
    let p = d.path().join("huge.json");
    {
        use std::io::Write;
        let mut f = std::io::BufWriter::new(std::fs::File::create(&p).unwrap());
        write!(f, "{{\"guild\":{{\"id\":\"1\",\"name\":\"g\"}},\"channel\":{{\"id\":\"2\",\"name\":\"c\"}},\"messages\":[").unwrap();
        write!(f, "{{\"id\":\"1\",\"timestamp\":\"2024-01-01T00:00:00+00:00\",\"author\":{{\"id\":\"1\",\"name\":\"a\"}},\"content\":\"").unwrap();
        let block = "x".repeat(1 << 20);
        for _ in 0..200 {
            f.write_all(block.as_bytes()).unwrap();
        }
        write!(f, "\"}},{{\"id\":\"2\",\"timestamp\":\"2024-01-01T00:01:00+00:00\",\"author\":{{\"id\":\"1\",\"name\":\"a\"}},\"content\":\"small\"}}]}}").unwrap();
    }
    let before = hwm_kb();
    let r = import::import_paths(&db, &[p], &import::ImportOptions::default(), |_, _| {}).unwrap();
    let after = hwm_kb();
    assert_eq!(r[0].status, "imported", "{r:?}");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages"), 1, "only the small message is kept");
    let growth_mb = (after.saturating_sub(before)) / 1024;
    assert!(growth_mb < 100, "peak RSS grew {growth_mb} MB");
}

/// QA: the same export imported from another path (or copied, new mtime) must
/// not add another import_files row.
#[test]
fn same_content_from_another_path_is_deduped() {
    let (d, _cfg, db) = setup();
    let a = d.path().join("a");
    let b = d.path().join("b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::copy(fixtures().join("tiny.json"), a.join("tiny.json")).unwrap();
    std::fs::copy(fixtures().join("tiny.json"), b.join("copy-of-tiny.json")).unwrap();
    import_paths(&db, &[a]);
    let r = import_paths(&db, &[b]);
    assert_eq!(r[0].status, "duplicate", "{r:?}");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM import_files"), 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages"), 10);
    // Beatrice (round 2): the copy's folder is NOT a media root, because the
    // duplicate imported nothing.
    let roots = import::media_roots(&db.conn().unwrap()).unwrap();
    assert_eq!(roots.len(), 1, "{roots:?}");
    assert!(roots[0].ends_with("a"), "{roots:?}");
}

/// Round 2 QA: rows imported before content hashing have content_sha256 NULL,
/// so a copy at another path was imported again. The lazy backfill hashes
/// legacy rows whose file still exists, and an "unchanged" re-import of the
/// same path fills in its own hash.
#[test]
fn legacy_rows_without_content_hash_are_backfilled_for_dedupe() {
    let (d, _cfg, db) = setup();
    let a = d.path().join("a");
    let b = d.path().join("b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::copy(fixtures().join("tiny.json"), a.join("tiny.json")).unwrap();
    import_paths(&db, &[a.clone()]);
    // Simulate a pre-hash database.
    db.conn().unwrap().execute("UPDATE import_files SET content_sha256=NULL", []).unwrap();
    std::fs::copy(fixtures().join("tiny.json"), b.join("copy-of-tiny.json")).unwrap();
    let r = import_paths(&db, &[b]);
    assert_eq!(r[0].status, "duplicate", "{r:?}");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM import_files"), 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM import_files WHERE content_sha256 IS NULL"), 0, "legacy row backfilled");

    // Same path re-imported unchanged: its hash is filled in too.
    db.conn().unwrap().execute("UPDATE import_files SET content_sha256=NULL", []).unwrap();
    let r = import_paths(&db, &[a]);
    assert_eq!(r[0].status, "unchanged", "{r:?}");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM import_files WHERE content_sha256 IS NULL"), 0);
}

/// A legacy row whose original file is gone can't be hashed; importing the
/// copy must still work (no crash), and is treated as a new file.
#[test]
fn legacy_row_with_missing_file_is_skipped_by_backfill() {
    let (d, _cfg, db) = setup();
    let a = d.path().join("a");
    let b = d.path().join("b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::copy(fixtures().join("tiny.json"), a.join("tiny.json")).unwrap();
    import_paths(&db, &[a.clone()]);
    db.conn().unwrap().execute("UPDATE import_files SET content_sha256=NULL", []).unwrap();
    std::fs::remove_file(a.join("tiny.json")).unwrap();
    std::fs::copy(fixtures().join("tiny.json"), b.join("copy-of-tiny.json")).unwrap();
    let r = import_paths(&db, &[b]);
    assert_eq!(r[0].status, "imported", "{r:?}");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages"), 10, "message upserts stay idempotent");
}
