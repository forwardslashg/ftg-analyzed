//! Batched, resumable embedding of chunks into Qdrant.
//!
//! Progress lives in `chunks.embed_model`: a chunk is done when it carries the
//! current model's name. The column is written only after the batch's points
//! are in Qdrant (point id = chunk id, so a re-written point is idempotent).
//! Killing the process, or a crash, loses at most the one batch in flight, and
//! a re-run continues with the chunks that do not carry the model's name yet.
//!
//! Every input is cut to the model's context before it is sent. If Ollama
//! still refuses a batch (413 / "context length"), the batch is split in half
//! and retried; a single input that keeps failing is truncated harder, and as
//! a last resort skipped (`chunks.embed_skip_model`, logged with its chunk and
//! message ids). One bad input never aborts the run.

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
    /// Inputs cut to fit the model's context during this run.
    pub truncated: i64,
    /// Inputs given up on during this run (see `chunks.embed_skip_model`).
    pub skipped: i64,
    /// "embedding" while chunks are sent, "indexing" while waiting for Qdrant
    /// after the last batch, "done" at the end.
    pub phase: String,
    pub model: String,
    pub collection: String,
}

#[derive(Clone, Default)]
pub struct EmbedHandle {
    pub status: Arc<Mutex<EmbedStatus>>,
    pub active: Arc<AtomicBool>,
    pub stop: Arc<AtomicBool>,
}

/// (total chunks, chunks that need no more work): embedded for this model, or
/// skipped for it.
pub fn counts(db: &Db, model: &str) -> Result<(i64, i64)> {
    let c = db.conn()?;
    let total: i64 = c.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?;
    let done: i64 = c.query_row("SELECT COUNT(*) FROM chunks WHERE embed_model=?1 OR embed_skip_model=?1", [model], |r| r.get(0))?;
    Ok((total, done))
}

/// Chunks given up on for this model (persisted across runs).
pub fn skipped_total(db: &Db, model: &str) -> Result<i64> {
    Ok(db.conn()?.query_row("SELECT COUNT(*) FROM chunks WHERE embed_skip_model=?1 AND (embed_model IS NULL OR embed_model<>?1)", [model], |r| r.get(0))?)
}

/// Forget skipped chunks so the next run tries them again.
pub fn clear_skips(db: &Db) -> Result<usize> {
    Ok(db.conn()?.execute("UPDATE chunks SET embed_skip_model=NULL WHERE embed_skip_model IS NOT NULL", [])?)
}

/// Estimated tokens for `s`, in thousandths. There is no tokenizer for the
/// embedding model on this machine, so this errs high: plain letters and
/// spaces cost 0.3 token, digits/punctuation (URLs, ids, code) 0.7, any
/// non-ASCII character (CJK, accents, emoji) 1.0, characters outside the BMP
/// (most emoji) 2.0.
fn cost_milli(c: char) -> usize {
    if c.is_ascii_alphabetic() || c == ' ' || c == '\n' {
        300
    } else if c.is_ascii() {
        700
    } else if (c as u32) > 0xFFFF {
        2000
    } else {
        1000
    }
}

pub fn estimate_tokens(s: &str) -> usize {
    s.chars().map(cost_milli).sum::<usize>().div_ceil(1000)
}

/// Cut `text` (to which `prefix` is prepended) so the whole input fits the
/// model's context: at most `max_input_chars` characters and an estimated
/// 85% of `context_tokens`. `shrink` > 1 divides both limits (used when the
/// model still refused the input). Returns the input and whether text was cut.
pub fn fit_input(prefix: &str, text: &str, cfg: &crate::config::EmbeddingCfg, shrink: usize) -> (String, bool) {
    let shrink = shrink.max(1);
    let max_chars = (cfg.max_input_chars / shrink).max(16);
    let budget_milli = (cfg.context_tokens * 850 / shrink).max(16_000);
    let used: usize = prefix.chars().map(cost_milli).sum();
    let mut budget = budget_milli.saturating_sub(used);
    let char_room = max_chars.saturating_sub(prefix.chars().count()).max(1);
    budget = budget.max(1000);
    let mut out = String::with_capacity(prefix.len() + text.len().min(char_room * 4));
    out.push_str(prefix);
    let mut cost = 0usize;
    let mut n = 0usize;
    let mut cut = false;
    for ch in text.chars() {
        cost += cost_milli(ch);
        n += 1;
        if n > char_room || cost > budget {
            cut = true;
            break;
        }
        out.push(ch);
    }
    (out, cut)
}

/// Did Ollama refuse because the input is too long for the model?
pub fn is_length_error(e: &str) -> bool {
    let l = e.to_lowercase();
    l.contains("413") || l.contains("payload too large") || l.contains("context length") || l.contains("too large") || l.contains("too long") || l.contains("exceeds the")
}

/// One input of a batch with the knobs needed to re-fit it.
pub struct EmbedItem {
    pub id: i64,
    pub label: String,
    pub prefix: String,
    pub text: String,
}

#[derive(Default, Debug, Clone)]
pub struct EmbedStats {
    pub truncated: i64,
    pub skipped: i64,
    pub splits: i64,
}

type Vecs = Vec<Option<Vec<f32>>>;

/// Embed `idx` of `items` (indexes into `inputs`/`items`), splitting on length
/// errors. `Err` only for errors that are not about input length (Ollama
/// down, bad model, ...): those are worth stopping for, and the run resumes.
fn embed_group<'a>(
    ol: &'a Ollama,
    cfg: &'a crate::config::EmbeddingCfg,
    items: &'a [EmbedItem],
    inputs: &'a mut Vec<String>,
    idx: Vec<usize>,
    out: &'a mut Vecs,
    stats: &'a mut EmbedStats,
    truncated_flags: &'a mut Vec<bool>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        if idx.is_empty() {
            return Ok(());
        }
        let batch: Vec<String> = idx.iter().map(|&i| inputs[i].clone()).collect();
        match ol.embed(&batch).await {
            Ok(v) => {
                for (k, vec) in idx.iter().zip(v) {
                    out[*k] = Some(vec);
                }
                Ok(())
            }
            Err(e) => {
                let msg = e.to_string();
                if !is_length_error(&msg) {
                    return Err(anyhow::anyhow!("{msg}"));
                }
                if idx.len() > 1 {
                    stats.splits += 1;
                    let right = idx[idx.len() / 2..].to_vec();
                    let left = idx[..idx.len() / 2].to_vec();
                    embed_group(ol, cfg, items, inputs, left, out, stats, truncated_flags).await?;
                    return embed_group(ol, cfg, items, inputs, right, out, stats, truncated_flags).await;
                }
                // A single input: cut it harder (half, then a quarter).
                let i = idx[0];
                for shrink in [2usize, 4] {
                    // Strictly shorter every time: the harder limit, or half of
                    // what was just sent, whichever is smaller (the prefix stays).
                    let plen = items[i].prefix.chars().count();
                    let (t, _) = fit_input(&items[i].prefix, &items[i].text, cfg, shrink);
                    let cur_text = inputs[i].chars().count().saturating_sub(plen);
                    let take = (t.chars().count().saturating_sub(plen)).min(cur_text / 2).max(1);
                    let t: String = items[i].prefix.chars().chain(items[i].text.chars().take(take)).collect();
                    truncated_flags[i] = true;
                    inputs[i] = t;
                    match ol.embed(std::slice::from_ref(&inputs[i])).await {
                        Ok(mut v) => {
                            out[i] = v.pop();
                            return Ok(());
                        }
                        Err(e2) if is_length_error(&e2.to_string()) => continue,
                        Err(e2) => return Err(anyhow::anyhow!("{e2}")),
                    }
                }
                tracing::warn!("skipping {} (the embedding model refused it even truncated to {} chars): {msg}", items[i].label, inputs[i].chars().count());
                stats.skipped += 1;
                Ok(())
            }
        }
    })
}

/// Embed every item; `None` marks an item that was skipped.
pub async fn embed_resilient(ol: &Ollama, cfg: &crate::config::EmbeddingCfg, items: &[EmbedItem], stats: &mut EmbedStats) -> Result<Vecs> {
    let mut inputs: Vec<String> = Vec::with_capacity(items.len());
    let mut flags: Vec<bool> = Vec::with_capacity(items.len());
    for it in items {
        let (t, cut) = fit_input(&it.prefix, &it.text, cfg, 1);
        inputs.push(t);
        flags.push(cut);
    }
    let mut out: Vecs = vec![None; items.len()];
    embed_group(ol, cfg, items, &mut inputs, (0..items.len()).collect(), &mut out, stats, &mut flags).await?;
    stats.truncated += flags.iter().filter(|f| **f).count() as i64;
    Ok(out)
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
         WHERE (k.embed_model IS NULL OR k.embed_model<>?1) AND (k.embed_skip_model IS NULL OR k.embed_skip_model<>?1)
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
        s.truncated = 0;
        s.skipped = 0;
        s.phase = "embedding".into();
        s.model = model.clone();
        s.collection = format!("{} + {}", qm.collection, qw.collection);
    }
    let res = async {
        if rebuild {
            qm.drop_collection().await?;
            qw.drop_collection().await?;
            db.conn()?.execute("UPDATE chunks SET embed_model=NULL, embed_skip_model=NULL", [])?;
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
        let mut totals = EmbedStats::default();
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
            let items: Vec<EmbedItem> = batch
                .iter()
                .map(|b| EmbedItem {
                    id: b.id,
                    label: format!("{} chunk {} (message ids {})", b.kind, b.id, b.message_ids.chars().take(120).collect::<String>()),
                    prefix: cfg.embedding.doc_prefix.clone(),
                    text: b.text.clone(),
                })
                .collect();
            let mut bs = EmbedStats::default();
            let vecs = embed_resilient(&ol, &cfg.embedding, &items, &mut bs).await?;
            totals.truncated += bs.truncated;
            totals.skipped += bs.skipped;
            if bs.truncated > 0 || bs.skipped > 0 || bs.splits > 0 {
                tracing::debug!("batch of {}: {} truncated, {} skipped, {} splits", items.len(), bs.truncated, bs.skipped, bs.splits);
            }
            if let Some(dim) = vecs.iter().flatten().next().map(|v| v.len()) {
                q.ensure_collection(dim).await?;
                if bulk && !bulk_set[qi] {
                    q.set_indexing_threshold(0).await?;
                    bulk_set[qi] = true;
                }
                let points = batch
                    .iter()
                    .zip(vecs.iter())
                    .filter_map(|(b, v)| v.as_ref().map(|v| (b, v.clone())))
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
            }
            {
                // Only now, with the points in Qdrant, do the chunks count as done.
                let c = db.conn()?;
                let done: Vec<String> = batch.iter().zip(vecs.iter()).filter(|(_, v)| v.is_some()).map(|(b, _)| b.id.to_string()).collect();
                let skip: Vec<String> = batch.iter().zip(vecs.iter()).filter(|(_, v)| v.is_none()).map(|(b, _)| b.id.to_string()).collect();
                if !done.is_empty() {
                    c.execute(&format!("UPDATE chunks SET embed_model=?1, embed_skip_model=NULL WHERE id IN ({})", done.join(",")), [&model])?;
                }
                if !skip.is_empty() {
                    c.execute(&format!("UPDATE chunks SET embed_skip_model=?1 WHERE id IN ({})", skip.join(",")), [&model])?;
                }
            }
            batches += 1;
            let (t, d) = counts(db, &model)?;
            {
                let mut s = h.status.lock().unwrap();
                s.total_chunks = t;
                s.embedded_chunks = d;
                s.truncated = totals.truncated;
                s.skipped = totals.skipped;
            }
            if batches % 20 == 0 {
                tracing::info!("embedded {d}/{t} points");
            }
            if cfg.embedding.batch_delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(cfg.embedding.batch_delay_ms)).await;
            }
        }
        if totals.truncated > 0 || totals.skipped > 0 {
            tracing::warn!("embedding finished: {} inputs truncated to fit the model's context, {} skipped", totals.truncated, totals.skipped);
        }
        {
            let mut s = h.status.lock().unwrap();
            s.truncated = totals.truncated;
            s.skipped = totals.skipped;
            s.phase = "indexing".into();
        }
        // Leave bulk mode (also repairs a threshold left at 0 by a crash).
        for q in [&qm, &qw] {
            if q.exists().await? {
                q.set_indexing_threshold(10000).await?;
                if bulk {
                    let st = q.wait_green(std::time::Duration::from_secs(cfg.embedding.index_wait_secs)).await?;
                    if st != "green" {
                        tracing::info!("{} is still indexing in Qdrant (status {st}); that continues in the background and search works meanwhile", q.collection);
                    }
                }
            }
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let (t, d) = counts(db, &model).unwrap_or((0, 0));
    let mut s = h.status.lock().unwrap();
    s.running = false;
    s.phase = "done".into();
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
