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

pub fn collection_kind(chunk_kind: &str) -> &'static str {
    if chunk_kind == "message" { "messages" } else { "windows" }
}

struct Pending {
    id: i64,
    kind: String,
    channel_id: String,
    channel_name: String,
    parent_channel: Option<String>,
    guild_id: String,
    guild_name: String,
    first_ts: i64,
    last_ts: i64,
    message_rowids: String,
    message_ids: String,
    author_ids: String,
    is_bot: bool,
    reply_to: Option<String>,
    has_att: bool,
    has_embeds: bool,
    text: String,
}

fn pending_batch(db: &Db, model: &str, n: usize) -> Result<Vec<Pending>> {
    let c = db.conn()?;
    // Length-sorted within a kind so a batch has similar-size inputs.
    let mut st = c.prepare(
        "SELECT k.id, k.kind, k.channel_id, COALESCE(ch.name,''), ch.category, k.guild_id, COALESCE(g.name,''), k.first_ts, k.last_ts,
                k.message_rowids, k.message_ids, k.author_ids, k.is_bot, k.reply_to, k.has_attachment, k.has_embeds, k.text
         FROM chunks k LEFT JOIN channels ch ON ch.id=k.channel_id LEFT JOIN guilds g ON g.id=k.guild_id
         WHERE k.embed_model IS NULL OR k.embed_model<>?1
         ORDER BY k.kind, length(k.text), k.id LIMIT ?2",
    )?;
    let rows = st.query_map(rusqlite::params![model, n as i64], |r| {
        Ok(Pending {
            id: r.get(0)?,
            kind: r.get(1)?,
            channel_id: r.get(2)?,
            channel_name: r.get(3)?,
            parent_channel: r.get(4)?,
            guild_id: r.get(5)?,
            guild_name: r.get(6)?,
            first_ts: r.get(7)?,
            last_ts: r.get(8)?,
            message_rowids: r.get(9)?,
            message_ids: r.get(10)?,
            author_ids: r.get(11)?,
            is_bot: r.get::<_, i64>(12)? != 0,
            reply_to: r.get(13)?,
            has_att: r.get::<_, i64>(14)? != 0,
            has_embeds: r.get::<_, i64>(15)? != 0,
            text: r.get(16)?,
        })
    })?;
    let mut v: Vec<Pending> = rows.collect::<Result<_, _>>()?;
    // One collection per call.
    if let Some(k) = v.first().map(|p| p.kind.clone()) {
        v.retain(|p| p.kind == k);
    }
    Ok(v)
}

pub async fn run_embedding(cfg: &Config, db: &Db, h: &EmbedHandle, rebuild: bool, max_batches: Option<usize>) -> Result<EmbedStatus> {
    if h.active.swap(true, Ordering::SeqCst) {
        anyhow::bail!("embedding already running");
    }
    let _guard = scopeguard(h.active.clone());
    let model = cfg.embed_model_tag();
    let qm = Qdrant::from_config(cfg, "messages");
    let qw = Qdrant::from_config(cfg, "windows");
    let ol = Ollama::from_config(cfg);
    {
        let mut s = h.status.lock().unwrap();
        s.running = true;
        s.last_error = None;
        s.model = model.clone();
        s.collection = format!("{} + {}", qm.collection, qw.collection);
    }
    let res = async {
        if rebuild {
            qm.drop_collection().await?;
            qw.drop_collection().await?;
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
            qm.delete_channel(ch).await?;
            qw.delete_channel(ch).await?;
        }
        for (q, kind) in [(&qm, "message"), (&qw, "window")] {
            if !q.exists().await? {
                // Qdrant storage was wiped (or first run): that kind is pending.
                db.conn()?.execute("UPDATE chunks SET embed_model=NULL WHERE embed_model=?1 AND kind=?2", rusqlite::params![model, kind])?;
            }
        }
        let (total, done0) = counts(db, &model)?;
        let bulk = total - done0 > 2000;
        let mut bulk_set = [false, false];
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
            let batch = pending_batch(db, &model, cfg.embedding.batch_size.clamp(1, 1000))?;
            if batch.is_empty() {
                break;
            }
            let kind = batch[0].kind.clone();
            let (q, qi) = if kind == "message" { (&qm, 0) } else { (&qw, 1) };
            let max = cfg.embedding.max_text_chars;
            let inputs: Vec<String> = batch
                .iter()
                .map(|b| {
                    let t: String = b.text.chars().take(max).collect();
                    format!("{}{}", cfg.embedding.doc_prefix, t)
                })
                .collect();
            let vecs = ol.embed(&inputs).await.map_err(|e| anyhow::anyhow!("{e}"))?;
            let dim = vecs[0].len();
            q.ensure_collection(dim).await?;
            if bulk && !bulk_set[qi] {
                q.set_indexing_threshold(0).await?;
                bulk_set[qi] = true;
            }
            let points = batch
                .iter()
                .zip(vecs)
                .map(|(b, v)| {
                    let authors: serde_json::Value = serde_json::from_str(&b.author_ids).unwrap_or(json!([]));
                    let mids: serde_json::Value = serde_json::from_str(&b.message_ids).unwrap_or(json!([]));
                    let rids: serde_json::Value = serde_json::from_str(&b.message_rowids).unwrap_or(json!([]));
                    (
                        b.id as u64,
                        v,
                        json!({
                            "kind": b.kind, "message_ids": mids, "message_rowids": rids,
                            "guild_id": b.guild_id, "guild_name": b.guild_name,
                            "channel_id": b.channel_id, "channel_name": b.channel_name, "parent_channel": b.parent_channel,
                            "author_ids": authors, "is_bot": b.is_bot,
                            "ts": b.first_ts, "ts_start": b.first_ts, "ts_end": b.last_ts,
                            "reply_to": b.reply_to, "has_attachments": b.has_att, "has_embeds": b.has_embeds,
                            "text": b.text, "embed_model": model, "dim": dim, "chunker_version": crate::chunks::CHUNKER_VERSION
                        }),
                    )
                })
                .collect();
            q.upsert(points).await?;
            {
                let c = db.conn()?;
                let ids: Vec<String> = batch.iter().map(|b| b.id.to_string()).collect();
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
                tracing::info!("embedded {d}/{t} points");
            }
            if cfg.embedding.batch_delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(cfg.embedding.batch_delay_ms)).await;
            }
        }
        // Leave bulk mode (also repairs a threshold left at 0 by a crash).
        for q in [&qm, &qw] {
            if q.exists().await? {
                q.set_indexing_threshold(10000).await?;
                if bulk {
                    q.wait_green(std::time::Duration::from_secs(600)).await?;
                }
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
