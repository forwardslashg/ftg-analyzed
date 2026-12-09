//! Embedding never aborts on one bad input (413 / context length), and a
//! rerun resumes from what is already in Qdrant. Synthetic data only; Ollama
//! and Qdrant are in-process fakes.
mod common;
use common::*;
use discord_analyzer::embed::{self, estimate_tokens, fit_input, is_length_error};
use discord_analyzer::mock_ollama::{self, MockOptions};
use serde_json::json;
use std::sync::atomic::Ordering;

/// A channel of `n` messages 40 minutes apart (one window each). Messages
/// whose index is in `long` get `long_len` characters of `filler`.
fn export(path: &std::path::Path, n: usize, long: &[(usize, String)]) {
    let msgs: Vec<_> = (0..n)
        .map(|i| {
            let content = long.iter().find(|(k, _)| *k == i).map(|(_, t)| t.clone()).unwrap_or_else(|| format!("message number {i} about ramen and tea"));
            json!({"id": format!("{}", 7000 + i), "timestamp": format!("2024-03-01T{:02}:{:02}:00+00:00", (i * 40) / 60 % 24, (i * 40) % 60), "author": {"id": "1", "name": "ann"}, "content": content})
        })
        .collect();
    std::fs::write(path, json!({"guild": {"id": "70", "name": "G"}, "channel": {"id": "880", "name": "c"}, "messages": msgs}).to_string()).unwrap();
}

async fn rig(opts: MockOptions) -> (tempfile::TempDir, discord_analyzer::config::Config, discord_analyzer::db::Db, std::sync::Arc<mock_ollama::Counters>, FakeQdrantStore) {
    let (d, mut cfg, db) = setup();
    let (addr, counters) = mock_ollama::spawn_with("127.0.0.1:0", opts).await.unwrap();
    let (qurl, store) = fake_qdrant_store().await;
    cfg.ollama.url = format!("http://{addr}");
    cfg.qdrant.url = qurl;
    cfg.qdrant.collection_prefix = "t".into();
    cfg.embedding.batch_size = 8;
    (d, cfg, db, counters, store)
}

#[test]
fn fit_input_cuts_oversized_text_by_estimated_tokens() {
    let cfg = discord_analyzer::config::EmbeddingCfg::default();
    let prefix = "title: none | text: ";
    // Short text: untouched.
    let (s, cut) = fit_input(prefix, "hello world", &cfg, 1);
    assert_eq!((s.as_str(), cut), ("title: none | text: hello world", false));
    // Long ASCII: capped by characters.
    let (s, cut) = fit_input(prefix, &"a".repeat(20_000), &cfg, 1);
    assert!(cut && s.chars().count() <= cfg.max_input_chars, "{}", s.chars().count());
    // CJK / emoji cost a token (or two) each, so far fewer characters fit.
    let (s, cut) = fit_input(prefix, &"漢".repeat(5_000), &cfg, 1);
    assert!(cut && estimate_tokens(&s) <= cfg.context_tokens * 85 / 100 + 1, "{} tokens", estimate_tokens(&s));
    let (e, cut) = fit_input(prefix, &"😀".repeat(5_000), &cfg, 1);
    assert!(cut && estimate_tokens(&e) <= cfg.context_tokens * 85 / 100 + 1 && e.chars().count() < 1000);
    // Multi-byte text is cut on a char boundary (no panic, valid UTF-8 by type).
    assert!(s.starts_with(prefix));
    // `shrink` cuts harder.
    let (h, _) = fit_input(prefix, &"a".repeat(20_000), &cfg, 4);
    assert!(h.chars().count() <= cfg.max_input_chars / 4);
    // Even a tiny budget keeps something to embed.
    let mut tiny = cfg.clone();
    tiny.max_input_chars = 1;
    tiny.context_tokens = 1;
    assert!(!fit_input("", "abc", &tiny, 1).0.is_empty());
}

#[test]
fn length_errors_are_recognised() {
    assert!(is_length_error("ollama 413 Payload Too Large: the input length exceeds the context length"));
    assert!(is_length_error("ollama 400 Bad Request: input is too long for this model"));
    assert!(!is_length_error("ollama unreachable: connection refused"));
    assert!(!is_length_error("ollama 404 Not Found: model \"x\" not found"));
}

#[tokio::test]
async fn oversized_inputs_are_capped_before_sending_and_truncate_is_true() {
    // The mock refuses anything over 800 chars; the embedder must never send it.
    let (d, mut cfg, db, counters, store) = rig(MockOptions { max_input_chars: Some(800), reject_marker: None, ..Default::default() }).await;
    cfg.embedding.max_input_chars = 700;
    let p = d.path().join("a.json");
    export(&p, 20, &[(3, "ramen ".repeat(1500)), (9, "漢".repeat(3000))]);
    import_paths(&db, &[p]);
    let h = embed::EmbedHandle::default();
    let s = embed::run_embedding(&cfg, &db, &h, false, None).await.unwrap();
    assert_eq!(counters.embed_rejected.load(Ordering::SeqCst), 0, "nothing over the limit was sent");
    assert!(counters.embed_max_len.load(Ordering::SeqCst) <= 700);
    assert_eq!(counters.embed.load(Ordering::SeqCst), counters.embed_truncate_true.load(Ordering::SeqCst), "every request has truncate:true");
    assert_eq!(s.embedded_chunks, s.total_chunks);
    assert_eq!(s.skipped, 0);
    assert!(s.truncated >= 2, "the two long messages (and their windows) were cut: {}", s.truncated);
    assert_eq!(fake_point_ids(&store).len() as i64, s.total_chunks);
    // The stored chunk text is not cut.
    let full: i64 = count(&db, "SELECT MAX(length(text)) FROM chunks");
    assert!(full > 3000, "{full}");
}

#[tokio::test]
async fn batches_are_split_truncated_harder_and_poison_inputs_skipped() {
    // No pre-cap help (limits far above the mock's), so the mock's 413s drive
    // the recovery: batch split -> single input truncated harder -> skipped.
    let (d, mut cfg, db, counters, store) = rig(MockOptions { max_input_chars: Some(300), reject_marker: Some("POISON".into()), ..Default::default() }).await;
    cfg.embedding.max_input_chars = 1000;
    cfg.embedding.context_tokens = 100_000;
    cfg.embedding.window_max_chars = 100;
    let p = d.path().join("a.json");
    export(&p, 24, &[(5, "word ".repeat(200)), (11, format!("POISON {}", "x".repeat(40))), (17, "tea ".repeat(250))]);
    import_paths(&db, &[p]);
    let h = embed::EmbedHandle::default();
    let s = embed::run_embedding(&cfg, &db, &h, false, None).await.expect("one bad input must not abort the run");
    assert!(counters.embed_rejected.load(Ordering::SeqCst) > 0, "the mock did answer 413");
    // The poison message's chunk, and every window that contains it, is skipped.
    assert!(s.skipped >= 1, "{s:?}");
    assert!(s.truncated >= 2, "long messages were cut harder: {s:?}");
    let model = cfg.embed_model_tag();
    let skipped_ids: Vec<i64> = {
        let c = db.conn().unwrap();
        c.prepare("SELECT id FROM chunks WHERE embed_skip_model=?1").unwrap().query_map([&model], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
    };
    assert_eq!(skipped_ids.len() as i64, s.skipped);
    for id in &skipped_ids {
        assert!(!fake_point_ids(&store).contains(&(*id as u64)), "skipped chunk {id} has no point");
        let t: String = db.conn().unwrap().query_row("SELECT text FROM chunks WHERE id=?1", [id], |r| r.get(0)).unwrap();
        assert!(t.contains("POISON"));
    }
    // Everything else is embedded; nothing is left pending.
    assert_eq!(fake_point_ids(&store).len() as i64 + s.skipped, s.total_chunks);
    assert_eq!(s.embedded_chunks, s.total_chunks, "skipped chunks count as handled");
    assert_eq!(embed::skipped_total(&db, &model).unwrap(), s.skipped);
    // A rerun does not retry the skipped chunks.
    let before = counters.embed.load(Ordering::SeqCst);
    let s2 = embed::run_embedding(&cfg, &db, &h, false, None).await.unwrap();
    assert_eq!(counters.embed.load(Ordering::SeqCst), before);
    assert_eq!(s2.skipped, 0);
    // --retry-skipped puts them back in the queue (and they fail again, once).
    assert_eq!(embed::clear_skips(&db).unwrap() as i64, s.skipped);
    let s3 = embed::run_embedding(&cfg, &db, &h, false, None).await.unwrap();
    assert_eq!(s3.skipped, s.skipped);
}

#[tokio::test]
async fn a_non_length_error_still_stops_the_run_and_resumes() {
    let (d, mut cfg, db, _c, store) = rig(MockOptions::default()).await;
    let p = d.path().join("a.json");
    export(&p, 12, &[]);
    import_paths(&db, &[p]);
    let good = cfg.ollama.url.clone();
    cfg.ollama.url = "http://127.0.0.1:1".into(); // nothing listens
    let h = embed::EmbedHandle::default();
    assert!(embed::run_embedding(&cfg, &db, &h, false, None).await.is_err());
    assert_eq!(fake_point_ids(&store).len(), 0);
    cfg.ollama.url = good;
    let s = embed::run_embedding(&cfg, &db, &h, false, None).await.unwrap();
    assert_eq!(s.embedded_chunks, s.total_chunks);
}

/// Resume: what counts as done is `chunks.embed_model = current model`, set
/// only after the batch's points are in Qdrant. A rerun embeds only the rest.
#[tokio::test]
async fn rerun_resumes_without_reembedding_or_reimporting() {
    let (d, cfg, db, counters, store) = rig(MockOptions::default()).await;
    let p = d.path().join("a.json");
    export(&p, 40, &[]);
    import_paths(&db, &[p.clone()]);
    let h = embed::EmbedHandle::default();

    // "Crash" after 3 batches of 8.
    let s1 = embed::run_embedding(&cfg, &db, &h, false, Some(3)).await.unwrap();
    assert_eq!(s1.embedded_chunks, 24);
    let model = cfg.embed_model_tag();
    let done_ids: std::collections::BTreeSet<u64> = {
        let c = db.conn().unwrap();
        c.prepare("SELECT id FROM chunks WHERE embed_model=?1").unwrap().query_map([&model], |r| r.get::<_, i64>(0)).unwrap().map(|r| r.unwrap() as u64).collect()
    };
    assert_eq!(done_ids, fake_point_ids(&store), "the points written before the crash are the ones marked done");
    assert_eq!(counters.embed_inputs.load(Ordering::SeqCst), 24);

    // A fresh process: new DB handle, import run again (unchanged), then embed.
    drop(h);
    let db2 = discord_analyzer::db::Db::open(&cfg.db_path()).unwrap();
    let rep = import_paths(&db2, &[p]);
    assert_eq!(rep[0].status, "unchanged", "{rep:?}");
    let chunk_ids_before: Vec<i64> = db2.conn().unwrap().prepare("SELECT id FROM chunks ORDER BY id").unwrap().query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
    let h2 = embed::EmbedHandle::default();
    let s2 = embed::run_embedding(&cfg, &db2, &h2, false, None).await.unwrap();
    let total = s2.total_chunks;
    assert_eq!(s2.embedded_chunks, total);
    assert_eq!(total as usize, chunk_ids_before.len(), "chunks were not rebuilt");
    assert_eq!(counters.embed_inputs.load(Ordering::SeqCst) as i64, total, "each chunk embedded exactly once across both runs");
    assert_eq!(fake_point_ids(&store).len() as i64, total);

    // Third run: nothing to do.
    let before = counters.embed.load(Ordering::SeqCst);
    embed::run_embedding(&cfg, &db2, &h2, false, None).await.unwrap();
    assert_eq!(counters.embed.load(Ordering::SeqCst), before, "no request at all");

    // Crash between "points written" and "marked done": the batch is redone,
    // idempotently (same point ids), nothing else is.
    let redo: Vec<i64> = chunk_ids_before.iter().take(5).copied().collect();
    db2.conn().unwrap().execute(&format!("UPDATE chunks SET embed_model=NULL WHERE id IN ({})", redo.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",")), []).unwrap();
    let inputs_before = counters.embed_inputs.load(Ordering::SeqCst);
    embed::run_embedding(&cfg, &db2, &h2, false, None).await.unwrap();
    assert_eq!(counters.embed_inputs.load(Ordering::SeqCst) - inputs_before, 5);
    assert_eq!(fake_point_ids(&store).len() as i64, total, "same ids, no duplicates");
}
