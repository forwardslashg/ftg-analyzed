//! Hybrid search: SQLite FTS5 (BM25) + Qdrant (semantic), fused with
//! Reciprocal Rank Fusion (k = 60). Semantic hits are windows of messages;
//! a keyword hit inside a returned window boosts that window instead of
//! appearing twice. If Ollama or Qdrant is down, search degrades to
//! keyword-only and says so in `warnings`.

use anyhow::Result;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::config::Config;
use crate::db::{Db, Filters};
use crate::llm::ollama::Ollama;
use crate::messages::{by_rowids, MessageView};
use crate::qdrant::Qdrant;

pub const RRF_K: f64 = 60.0;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SearchRequest {
    pub q: String,
    #[serde(flatten)]
    pub filters: Filters,
    /// hybrid (default) | keyword | semantic
    pub mode: Option<String>,
    #[serde(default, deserialize_with = "crate::db::lenient::opt_i64")]
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchHit {
    pub score: f64,
    pub matched_by: Vec<String>,
    pub chunk_id: Option<i64>,
    pub anchor: MessageView,
    /// For semantic hits: the surrounding window (anchor included).
    pub context: Vec<MessageView>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct SearchResponse {
    pub hits: Vec<SearchHit>,
    pub warnings: Vec<String>,
    pub keyword_count: usize,
    pub semantic_count: usize,
}

/// Turn free text into a safe FTS5 query. Quoted phrases are kept, every
/// other token is quoted so FTS operators in user text can't break the query.
pub fn fts_query(q: &str, op: &str) -> Option<String> {
    let mut terms = vec![];
    let mut rest = q;
    while let Some(start) = rest.find('"') {
        let (before, after) = rest.split_at(start);
        terms.extend(tokens(before));
        let after = &after[1..];
        match after.find('"') {
            Some(end) => {
                let phrase = &after[..end];
                let toks = tokens(phrase);
                if !toks.is_empty() {
                    terms.push(toks.join(" "));
                }
                rest = &after[end + 1..];
            }
            None => {
                terms.extend(tokens(after));
                rest = "";
            }
        }
    }
    terms.extend(tokens(rest));
    if terms.is_empty() {
        return None;
    }
    Some(terms.iter().map(|t| format!("\"{}\"", t.replace('"', "\"\""))).collect::<Vec<_>>().join(&format!(" {op} ")))
}

fn tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '\''))
        .map(|t| t.trim_matches('\''))
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase())
        .collect()
}

pub fn keyword_search(c: &Connection, q: &str, f: &Filters, limit: usize) -> Result<Vec<(i64, f64)>> {
    let run = |fq: &str| -> Result<Vec<(i64, f64)>> {
        let (w, mut p) = f.sql();
        let sql = format!(
            "SELECT m.rowid, bm25(messages_fts) AS s FROM messages_fts JOIN messages m ON m.rowid=messages_fts.rowid
             WHERE messages_fts MATCH ? AND {w} ORDER BY s LIMIT {limit}"
        );
        p.insert(0, fq.to_string().into());
        let mut st = c.prepare_cached(&sql)?;
        let rows = st.query_map(rusqlite::params_from_iter(p), |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    };
    let Some(and_q) = fts_query(q, "AND") else { return Ok(vec![]) };
    let hits = run(&and_q)?;
    if hits.is_empty() {
        if let Some(or_q) = fts_query(q, "OR") {
            if or_q != and_q {
                return run(&or_q);
            }
        }
    }
    Ok(hits)
}

struct Group {
    score: f64,
    matched: Vec<String>,
    chunk_id: Option<i64>,
    anchor: i64,
    context: Vec<i64>,
    keyword_anchor: bool,
}

fn message_matches(c: &Connection, rowids: &[i64], f: &Filters) -> Result<Vec<i64>> {
    if rowids.is_empty() {
        return Ok(vec![]);
    }
    let (w, p) = f.sql();
    let list = rowids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    let mut st = c.prepare(&format!("SELECT m.rowid FROM messages m WHERE m.rowid IN ({list}) AND {w} ORDER BY m.ts"))?;
    let rows = st.query_map(rusqlite::params_from_iter(p), |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Semantic hits from both collections: (window chunk ids, message chunk ids).
/// The query is embedded with the configured model and checked against the
/// index dimension, so a model mismatch errors instead of returning noise.
pub async fn semantic_chunks(cfg: &Config, q: &str, f: &Filters, limit: usize) -> Result<(Vec<(i64, f32)>, Vec<(i64, f32)>)> {
    let ol = Ollama::from_config(cfg);
    let v = ol
        .embed(&[format!("{}{}", cfg.embedding.query_prefix, q)])
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .into_iter()
        .next()
        .unwrap_or_default();
    let qw = Qdrant::from_config(cfg, "windows");
    let qm = Qdrant::from_config(cfg, "messages");
    let mut out = (vec![], vec![]);
    for (q, slot) in [(&qw, 0), (&qm, 1)] {
        let Some(dim) = q.dim().await? else { continue };
        anyhow::ensure!(dim == v.len(), "index {} has dim {dim} but the query embedding has {}; re-embed with `embed --rebuild`", q.collection, v.len());
        let hits: Vec<(i64, f32)> = q.search(v.clone(), f, limit).await?.into_iter().map(|h| (h.id as i64, h.score)).collect();
        if slot == 0 { out.0 = hits } else { out.1 = hits }
    }
    if out.0.is_empty() && out.1.is_empty() && !qw.exists().await? && !qm.exists().await? {
        anyhow::bail!("nothing embedded yet (run ./run.sh embed)");
    }
    Ok(out)
}

pub async fn search(cfg: &Config, db: &Db, req: &SearchRequest) -> Result<SearchResponse> {
    let limit = req.limit.unwrap_or(25).clamp(1, 100) as usize;
    let mode = req.mode.as_deref().unwrap_or("hybrid");
    let mut resp = SearchResponse::default();
    let kw = if mode != "semantic" {
        let c = db.conn()?;
        keyword_search(&c, &req.q, &req.filters, limit * 2)?
    } else {
        vec![]
    };
    resp.keyword_count = kw.len();
    let (sem_w, sem_m) = if mode != "keyword" && !req.q.trim().is_empty() {
        match semantic_chunks(cfg, &req.q, &req.filters, limit * 2).await {
            Ok(s) => s,
            Err(e) => {
                resp.warnings.push(format!("semantic search unavailable, showing keyword results only ({e})"));
                (vec![], vec![])
            }
        }
    } else {
        (vec![], vec![])
    };
    resp.semantic_count = sem_w.len() + sem_m.len();
    let c = db.conn()?;
    let qtoks = tokens(&req.q);
    let mut groups: Vec<Group> = vec![];
    let mut rowid_to_group: HashMap<i64, usize> = HashMap::new();
    let chunk_rowids = |id: i64| -> Result<Option<Vec<i64>>> {
        let ids: Option<String> =
            rusqlite::OptionalExtension::optional(c.query_row("SELECT message_rowids FROM chunks WHERE id=?1", [id], |r| r.get(0)))?;
        Ok(ids.map(|s| serde_json::from_str(&s).unwrap_or_default()))
    };
    for (rank, (chunk_id, _score)) in sem_w.iter().enumerate() {
        let Some(ids) = chunk_rowids(*chunk_id)? else { continue };
        let matching = message_matches(&c, &ids, &req.filters)?;
        if matching.is_empty() {
            continue;
        }
        // Anchor: the matching message sharing the most query terms.
        let msgs = by_rowids(&c, &matching)?;
        let anchor = msgs
            .iter()
            .max_by_key(|m| {
                let lc = m.content.to_lowercase();
                (qtoks.iter().filter(|t| lc.contains(t.as_str())).count(), std::cmp::Reverse(m.ts))
            })
            .map(|m| m.rowid)
            .unwrap_or(matching[0]);
        let gi = groups.len();
        for id in &ids {
            rowid_to_group.entry(*id).or_insert(gi);
        }
        groups.push(Group {
            score: 1.0 / (RRF_K + rank as f64 + 1.0),
            matched: vec!["semantic".into()],
            chunk_id: Some(*chunk_id),
            anchor,
            context: ids,
            keyword_anchor: false,
        });
    }
    // Per-message semantic hits, then keyword hits: each either boosts the
    // window that already contains it or becomes its own group.
    let mut msg_hits = vec![];
    for (chunk_id, _) in &sem_m {
        if let Some(ids) = chunk_rowids(*chunk_id)? {
            if let Some(r) = ids.first() {
                if !message_matches(&c, &[*r], &req.filters)?.is_empty() {
                    msg_hits.push(*r);
                }
            }
        }
    }
    let kw_hits: Vec<i64> = kw.iter().map(|k| k.0).collect();
    for (label, list) in [("semantic", msg_hits), ("keyword", kw_hits)] {
        for (rank, rowid) in list.iter().enumerate() {
            let s = 1.0 / (RRF_K + rank as f64 + 1.0);
            if let Some(&gi) = rowid_to_group.get(rowid) {
                let g = &mut groups[gi];
                g.score += s;
                if !g.matched.iter().any(|m| m == label) {
                    g.matched.push(label.into());
                }
                if !g.keyword_anchor {
                    g.anchor = *rowid;
                    g.keyword_anchor = true;
                }
            } else {
                let gi = groups.len();
                rowid_to_group.insert(*rowid, gi);
                groups.push(Group { score: s, matched: vec![label.into()], chunk_id: None, anchor: *rowid, context: vec![], keyword_anchor: true });
            }
        }
    }
    groups.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap());
    groups.truncate(limit);
    for g in groups {
        let anchor = by_rowids(&c, &[g.anchor])?.into_iter().next();
        let Some(anchor) = anchor else { continue };
        let context = if g.context.is_empty() { vec![] } else { by_rowids(&c, &g.context)? };
        resp.hits.push(SearchHit { score: g.score, matched_by: g.matched, chunk_id: g.chunk_id, anchor, context });
    }
    Ok(resp)
}
