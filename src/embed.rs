//! Batched, resumable embedding of chunks into Qdrant.
//!
//! Progress lives in `chunks.embed_model`: a chunk is done when it carries the
//! current model's name. Killing the process loses at most one batch, and a
//! re-run continues from the first chunk without it.

use anyhow::Result;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::chunks::sync_chunks;
use crate::config::Config;
use crate::db::Db;
use crate::llm::ollama::Ollama;
use crate::qdrant::Qdrant;

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct EmbedStatus {
    pub running: bool,
    pub total_chunks: i64,
    pub embedded_chunks: i64,
    pub last_error: Option<String>,
    pub model: String,
    pub collection: String,
}

#[derive(Clone, Default)]
pub struct EmbedHandle {
    pub status: Arc<Mutex<EmbedStatus>>,
    pub active: Arc<AtomicBool>,
    pub stop: Arc<AtomicBool>,
}

pub fn counts(db: &Db, model: &str) -> Result<(i64, i64)> {
    let c = db.conn()?;
    let total: i64 = c.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?;
    let done: i64 = c.query_row("SELECT COUNT(*) FROM chunks WHERE embed_model=?1", [model], |r| r.get(0))?;
    Ok((total, done))
}

pub async fn run_embedding(cfg: &Config, db: &Db, h: &EmbedHandle, rebuild: bool, max_batches: Option<usize>) -> Result<EmbedStatus> {
    if h.active.swap(true, Ordering::SeqCst) {
        anyhow::bail!("embedding already running");
    }
    let _guard = scopeguard(h.active.clone());
    let model = cfg.ollama.embed_model.clone();
    let q = Qdrant::new(&cfg.qdrant.url, &cfg.collection_name());
    let ol = Ollama::from_config(cfg);
    {
        let mut s = h.status.lock().unwrap();
        s.running = true;
        s.last_error = None;
        s.model = model.clone();
        s.collection = q.collection.clone();
    }
    let res = async {
        if rebuild {
            q.drop_collection().await?;
            db.conn()?.execute("UPDATE chunks SET embed_model=NULL", [])?;
        }
        let dbc = db.clone();
        let ecfg = cfg.embedding.clone();
        let rep = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut c = dbc.conn()?;
            sync_chunks(&mut c, &ecfg)
        })
        .await??;
        for ch in &rep.stale_channels {
            q.delete_channel(ch).await?;
        }
        if !q.exists().await? {
            // Qdrant storage was wiped (or first run): everything is pending.
            db.conn()?.execute("UPDATE chunks SET embed_model=NULL WHERE embed_model=?1", [&model])?;
        }
        let mut batches = 0usize;
        loop {
            if h.stop.load(Ordering::SeqCst) {
                break;
            }
            if let Some(m) = max_batches {
                if batches >= m {
                    break;
                }
            }
            let batch: Vec<(i64, String, String, String, i64, i64, String, bool)> = {
                let c = db.conn()?;
                let mut st = c.prepare(
                    "SELECT id, channel_id, guild_id, text, first_ts, last_ts, author_ids, has_attachment FROM chunks
                     WHERE embed_model IS NULL OR embed_model<>?1 ORDER BY id LIMIT ?2",
                )?;
                let rows = st.query_map(rusqlite::params![model, cfg.embedding.batch_size as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get::<_, i64>(7)? != 0))
                })?;
                rows.collect::<Result<_, _>>()?
            };
            if batch.is_empty() {
                break;
            }
            let inputs: Vec<String> = batch.iter().map(|b| format!("{}{}", cfg.embedding.doc_prefix, b.3)).collect();
            let vecs = ol.embed(&inputs).await.map_err(|e| anyhow::anyhow!("{e}"))?;
            q.ensure_collection(vecs[0].len()).await?;
            let points = batch
                .iter()
                .zip(vecs)
                .map(|(b, v)| {
                    let authors: serde_json::Value = serde_json::from_str(&b.6).unwrap_or(json!([]));
                    (b.0 as u64, v, json!({"channel_id": b.1, "guild_id": b.2, "first_ts": b.4, "last_ts": b.5, "author_ids": authors, "has_attachment": b.7}))
                })
                .collect();
            q.upsert(points).await?;
            {
                let c = db.conn()?;
                let ids: Vec<String> = batch.iter().map(|b| b.0.to_string()).collect();
                c.execute(&format!("UPDATE chunks SET embed_model=?1 WHERE id IN ({})", ids.join(",")), [&model])?;
            }
            batches += 1;
            let (t, d) = counts(db, &model)?;
            {
                let mut s = h.status.lock().unwrap();
                s.total_chunks = t;
                s.embedded_chunks = d;
            }
            if batches % 20 == 0 {
                tracing::info!("embedded {d}/{t} chunks");
            }
            if cfg.embedding.batch_delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(cfg.embedding.batch_delay_ms)).await;
            }
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let (t, d) = counts(db, &model).unwrap_or((0, 0));
    let mut s = h.status.lock().unwrap();
    s.running = false;
    s.total_chunks = t;
    s.embedded_chunks = d;
    if let Err(e) = &res {
        s.last_error = Some(format!("{e:#}"));
    }
    let out = s.clone();
    drop(s);
    res.map(|_| out)
}

struct Guard(Arc<AtomicBool>);
impl Drop for Guard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}
fn scopeguard(a: Arc<AtomicBool>) -> Guard {
    Guard(a)
}
