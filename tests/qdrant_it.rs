//! Integration test against a real native Qdrant. Runs only when
//! DA_QDRANT_URL is set (and DA_QDRANT_KEY if the server has an API key):
//!   DA_QDRANT_URL=http://127.0.0.1:6333 DA_QDRANT_KEY=... cargo test --test qdrant_it
mod common;
use common::*;
use discord_analyzer::{admin, embed, llm::secret::Secret, mock_ollama, qdrant::Qdrant, search};
use std::sync::atomic::Ordering;

#[tokio::test]
async fn embed_resume_search_and_delete_against_real_qdrant() {
    let Ok(url) = std::env::var("DA_QDRANT_URL") else {
        eprintln!("skipping: DA_QDRANT_URL not set");
        return;
    };
    let (_d, mut cfg, db) = setup();
    let (addr, counters) = mock_ollama::spawn("127.0.0.1:0").await.unwrap();
    cfg.ollama.url = format!("http://{addr}");
    cfg.qdrant.url = url;
    cfg.qdrant.api_key = std::env::var("DA_QDRANT_KEY").ok().map(Secret::new);
    cfg.qdrant.ignore_env_api_key = true; // only DA_QDRANT_KEY counts in this test
    cfg.qdrant.collection_prefix = format!("datest{}", std::process::id());
    cfg.embedding.batch_size = 64;
    import_paths(&db, &[fixtures().join("tiny.json"), fixtures().join("set")]);

    // Wrong key is reported clearly.
    if cfg.qdrant.api_key.is_some() {
        let mut bad = cfg.clone();
        bad.qdrant.api_key = Some(Secret::new("wrong".into()));
        let e = Qdrant::from_config(&bad, "windows").exists().await.unwrap_err().to_string();
        assert!(e.contains("API key"), "{e}");
    }

    let h = embed::EmbedHandle::default();
    // "Crash" after 3 batches.
    let s1 = embed::run_embedding(&cfg, &db, &h, false, Some(3)).await.unwrap();
    assert_eq!(s1.embedded_chunks, 3 * 64);
    let s2 = embed::run_embedding(&cfg, &db, &h, false, None).await.unwrap();
    assert_eq!(s2.embedded_chunks, s2.total_chunks);
    // Nothing embedded twice.
    assert_eq!(counters.embed_inputs.load(Ordering::SeqCst) as i64, s2.total_chunks);
    let qm = Qdrant::from_config(&cfg, "messages");
    let qw = Qdrant::from_config(&cfg, "windows");
    let nm = qm.count().await.unwrap();
    let nw = qw.count().await.unwrap();
    assert_eq!((nm + nw) as i64, s2.total_chunks);
    assert_eq!(nm as i64, count(&db, "SELECT COUNT(*) FROM chunks WHERE kind='message'"));
    assert_eq!(qw.status().await.unwrap(), "green");

    // Semantic + hybrid search.
    let r = search::search(&cfg, &db, &search::SearchRequest { q: "ramen sounds great".into(), mode: Some("semantic".into()), ..Default::default() }).await.unwrap();
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert!(r.hits.iter().take(5).any(|h| h.anchor.content.contains("ramen")), "{:?}", r.hits.iter().map(|h| &h.anchor.content).collect::<Vec<_>>());
    let r = search::search(&cfg, &db, &search::SearchRequest { q: "ramen".into(), filters: discord_analyzer::db::Filters { channel: Some("500".into()), ..Default::default() }, ..Default::default() }).await.unwrap();
    assert!(r.hits.iter().all(|h| h.anchor.channel_id == "500"));
    assert!(r.hits.iter().any(|h| h.matched_by.len() == 2), "keyword+semantic fused");

    // Re-running is a no-op.
    let before = counters.embed_inputs.load(Ordering::SeqCst);
    embed::run_embedding(&cfg, &db, &h, false, None).await.unwrap();
    assert_eq!(counters.embed_inputs.load(Ordering::SeqCst), before);

    // Delete a chat: gone from both collections and SQLite.
    let rep = admin::delete_chat(&cfg, &db, "500").await.unwrap();
    assert_eq!(rep.messages, 10);
    assert_eq!(qm.count().await.unwrap(), nm - 10);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'ramen' AND rowid IN (SELECT rowid FROM messages WHERE channel_id='500')"), 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM chunks WHERE channel_id='500'"), 0);
    let r = search::search(&cfg, &db, &search::SearchRequest { q: "ramen sounds great".into(), ..Default::default() }).await.unwrap();
    assert!(r.hits.iter().all(|h| h.anchor.channel_id != "500"));

    qm.drop_collection().await.unwrap();
    qw.drop_collection().await.unwrap();
}

/// Beatrice (round 4): drop_collection reports a failed drop instead of
/// pretending it worked. 404 (already gone) is still fine.
#[tokio::test]
async fn drop_collection_checks_response_status() {
    use axum::{http::StatusCode, routing::delete, Router};
    async fn srv(status: StatusCode) -> String {
        let app = Router::new().route("/collections/{name}", delete(move || async move { status }));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        format!("http://{a}")
    }
    let q = Qdrant::new(&srv(StatusCode::INTERNAL_SERVER_ERROR).await, "c");
    assert!(q.drop_collection().await.is_err(), "500 must be an error");
    let q = Qdrant::new(&srv(StatusCode::NOT_FOUND).await, "c");
    assert!(q.drop_collection().await.is_ok(), "404 = already gone");
    let q = Qdrant::new(&srv(StatusCode::OK).await, "c");
    assert!(q.drop_collection().await.is_ok());
}
