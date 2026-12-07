//! L3 / I1: delete-chat removes summary temp files and empty folders, and
//! clears the chat from every embedding model's Qdrant collections.
mod common;
use common::*;
use serde_json::json;
use std::sync::{Arc, Mutex};

/// Minimal fake Qdrant: lists collections, accepts deletes, records them.
async fn fake_qdrant(collections: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
    let deleted = Arc::new(Mutex::new(Vec::new()));
    let d2 = deleted.clone();
    let app = axum::Router::new().fallback(move |method: axum::http::Method, uri: axum::http::Uri, body: String| {
        let d = d2.clone();
        let cols = collections.clone();
        async move {
            let p = uri.path().to_string();
            if p == "/collections" {
                return axum::Json(json!({"result": {"collections": cols.iter().map(|n| json!({"name": n})).collect::<Vec<_>>()}}));
            }
            if p.ends_with("/points/delete") {
                let name = p.trim_start_matches("/collections/").trim_end_matches("/points/delete").to_string();
                d.lock().unwrap().push(format!("{name} {body}"));
                return axum::Json(json!({"result": {"status": "completed"}}));
            }
            let _ = method;
            axum::Json(json!({"result": {}}))
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}"), deleted)
}

#[tokio::test]
async fn delete_chat_removes_tmp_files_empty_dirs_and_old_collections() {
    let (_d, mut cfg, db) = setup();
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let (qurl, deleted) = fake_qdrant(vec![
        "da_embeddinggemma_2_270m_messages".into(),
        "da_embeddinggemma_2_270m_windows".into(),
        "da_old_model_messages".into(),
        "da_old_model_d512_windows".into(),
        "other_app_messages".into(),
    ])
    .await;
    cfg.qdrant.url = qurl;
    cfg.ollama.embed_model = "embeddinggemma-2:270m".into();
    let root = cfg.summaries_dir();
    let chat = root.join("tiny-guild").join("food-500");
    for (lvl, per) in [("day", "2024-03-01"), ("week", "2024-W09")] {
        std::fs::create_dir_all(chat.join(lvl)).unwrap();
        std::fs::write(chat.join(lvl).join(format!("{per}.md")), "summary").unwrap();
    }
    std::fs::write(chat.join("day").join("2024-03-02.md.tmp"), "crashed summary text").unwrap();
    std::fs::create_dir_all(chat.join("month")).unwrap();
    db.conn()
        .unwrap()
        .execute(
            "INSERT INTO summaries(channel_id,level,period,period_start,period_end,path,content) VALUES('500','day','2024-03-01',0,1,?1,'s'),('500','week','2024-W09',0,1,?2,'s')",
            [chat.join("day/2024-03-01.md").to_string_lossy(), chat.join("week/2024-W09.md").to_string_lossy()],
        )
        .unwrap();
    // Another chat's folder stays.
    let other = root.join("tiny-guild").join("other-999").join("day");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("x.md"), "keep").unwrap();

    let rep = discord_analyzer::admin::delete_chat(&cfg, &db, "500").await.unwrap();
    assert!(rep.qdrant_cleared);
    assert!(!chat.exists(), "chat summary folder removed");
    assert!(other.join("x.md").exists());
    let d = deleted.lock().unwrap().clone();
    let names: Vec<String> = d.iter().map(|s| s.split(' ').next().unwrap().to_string()).collect();
    for n in ["da_embeddinggemma_2_270m_messages", "da_embeddinggemma_2_270m_windows", "da_old_model_messages", "da_old_model_d512_windows"] {
        assert!(names.contains(&n.to_string()), "{n} not cleared: {names:?}");
    }
    assert!(!names.contains(&"other_app_messages".to_string()));
    assert!(d.iter().all(|s| s.contains("\"500\"")));
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages WHERE channel_id='500'"), 0);
}

#[tokio::test]
async fn delete_chat_finds_folder_without_summary_rows() {
    let (_d, mut cfg, db) = setup();
    import_paths(&db, &[fixtures().join("tiny.json")]);
    let (qurl, _) = fake_qdrant(vec![]).await;
    cfg.qdrant.url = qurl;
    let chat = cfg.summaries_dir().join("g").join("food-500");
    std::fs::create_dir_all(chat.join("day")).unwrap();
    std::fs::write(chat.join("day").join("2024-03-02.md.tmp"), "crashed").unwrap();
    let rep = discord_analyzer::admin::delete_chat(&cfg, &db, "500").await.unwrap();
    assert_eq!(rep.temp_files, 1);
    assert!(!chat.exists());
}
