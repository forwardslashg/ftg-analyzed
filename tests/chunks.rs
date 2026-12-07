mod common;
use common::*;
use discord_analyzer::chunks::sync_chunks;

#[test]
fn messages_and_overlapping_windows() {
    let (_d, cfg, db) = setup();
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let mut c = db.conn().unwrap();
    let rep = sync_chunks(&mut c, &cfg.embedding).unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM chunks WHERE kind='message'"), 10);
    // Sessions (30 min gap): [101,102,103], [104], [105,106,107], [108,109], [110].
    assert_eq!(count(&db, "SELECT COUNT(*) FROM chunks WHERE kind='window'"), 5);
    assert_eq!(rep.chunks_created, 15);
    // Reply context: a reply's own point carries its parent.
    let t: String = c.query_row("SELECT text FROM chunks k JOIN messages m ON m.rowid=k.first_rowid WHERE k.kind='message' AND m.id='102'", [], |r| r.get(0)).unwrap();
    assert!(t.starts_with("↩ Alice: Anyone want to grab ramen"), "{t}");
    // Every message is in at least one window.
    let uncovered: i64 = c
        .query_row("SELECT COUNT(*) FROM messages m WHERE NOT EXISTS (SELECT 1 FROM chunks k, json_each(k.message_rowids) j WHERE k.kind='window' AND j.value=m.rowid)", [], |r| r.get(0))
        .unwrap();
    assert_eq!(uncovered, 0);
    // Idempotent.
    assert_eq!(sync_chunks(&mut c, &cfg.embedding).unwrap().chunks_created, 0);
}

#[test]
fn long_sessions_overlap_by_two() {
    let (d, mut cfg, db) = setup();
    cfg.embedding.window_max_chars = 100_000;
    let p = d.path().join("burst.json");
    discord_analyzer::fixtures::generate(&p, &discord_analyzer::fixtures::GenOptions { messages: Some(400), ..Default::default() }).unwrap();
    import_paths(&db, &[p]);
    let mut c = db.conn().unwrap();
    sync_chunks(&mut c, &cfg.embedding).unwrap();
    let wins: Vec<Vec<i64>> = c
        .prepare("SELECT message_rowids FROM chunks WHERE kind='window' ORDER BY first_ts, id")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|s| serde_json::from_str(&s.unwrap()).unwrap())
        .collect();
    assert!(wins.iter().all(|w| w.len() <= 10));
    let overlaps = wins.windows(2).filter(|p| p[0].len() == 10 && p[1].starts_with(&p[0][8..])).count();
    assert!(overlaps > 5, "consecutive full windows share 2 messages");
}

#[test]
fn append_only_import_extends_chunks() {
    let (d, cfg, db) = setup();
    let p = d.path().join("c.json");
    discord_analyzer::fixtures::generate(&p, &discord_analyzer::fixtures::GenOptions { messages: Some(100), ..Default::default() }).unwrap();
    import_paths(&db, &[p.clone()]);
    let mut c = db.conn().unwrap();
    sync_chunks(&mut c, &cfg.embedding).unwrap();
    let before = count(&db, "SELECT COUNT(*) FROM chunks");
    let max_before = count(&db, "SELECT MAX(id) FROM chunks");
    discord_analyzer::fixtures::generate(&p, &discord_analyzer::fixtures::GenOptions { messages: Some(150), ..Default::default() }).unwrap();
    import_paths(&db, &[p]);
    let rep = sync_chunks(&mut c, &cfg.embedding).unwrap();
    assert_eq!(rep.channels_appended, 1);
    assert!(rep.stale_channels.is_empty());
    // Old chunks (and their embeddings) are kept; only new ones are added.
    assert_eq!(count(&db, &format!("SELECT COUNT(*) FROM chunks WHERE id<={max_before}")), before);
    assert!(count(&db, "SELECT COUNT(*) FROM chunks") > before);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM chunks WHERE kind='message'"), count(&db, "SELECT COUNT(*) FROM messages WHERE content<>'' OR has_attachment=1"));
}
