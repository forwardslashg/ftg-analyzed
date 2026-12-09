//! Q&A over the chats: hybrid retrieval (FTS5 + Qdrant) plus matching
//! summaries, a numbered-source prompt, and citations back to messages.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::db::{Db, Filters};
use crate::llm::{ChatMsg, LlmError};
use crate::messages::{channel_page, MessageView, PageQuery};
use crate::privacy::gate;
use crate::search::{fts_query, search, SearchRequest};

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AskRequest {
    pub question: String,
    #[serde(default)]
    pub filters: Filters,
    pub provider: Option<String>,
    #[serde(default)]
    pub confirm_cloud: bool,
    pub k: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Source {
    pub n: usize,
    pub kind: String,
    pub channel_id: String,
    pub channel_name: String,
    pub ts_from: i64,
    pub ts_to: i64,
    pub anchor_rowid: Option<i64>,
    pub message_rowids: Vec<i64>,
    pub level: Option<String>,
    pub period: Option<String>,
    pub preview: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AskResponse {
    pub answer: String,
    pub provider: String,
    pub left_machine: bool,
    pub sources: Vec<Source>,
    pub warnings: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum AskError {
    #[error(transparent)]
    Llm(#[from] LlmError),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
}

pub fn fmt_ts(ts: i64, tz: crate::tz::TzSpec) -> String {
    chrono::DateTime::from_timestamp_millis(ts + tz.offset_at(ts) * 1000).map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

pub fn render(msgs: &[MessageView], tz: crate::tz::TzSpec) -> String {
    msgs.iter()
        .map(|m| {
            let name = m.author.nickname.clone().unwrap_or(m.author.name.clone());
            format!("[{}] {}: {}", fmt_ts(m.ts, tz), name, m.content.replace('\n', " / "))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Numbered context blocks for the model plus the matching sources.
#[derive(Debug, Clone, Default)]
pub struct Retrieved {
    pub blocks: Vec<String>,
    pub sources: Vec<Source>,
    pub warnings: Vec<String>,
}

pub const ANSWER_SYSTEM: &str = "You answer questions about the user's own Discord chat history using ONLY the numbered sources. \
Cite sources inline like [2] or [1][3] after each claim. If the sources don't answer the question, say so. Be concise.";

pub const NOTHING_FOUND: &str = "I couldn't find anything in the imported chats that matches this question.";

/// Summaries (big picture) then hybrid message hits, numbered from `first`.
pub async fn retrieve(cfg: &Config, db: &Db, question: &str, filters: &Filters, k: usize, first: usize, budget: usize, max_summaries: usize) -> Result<Retrieved, AskError> {
    let tz = crate::tz::effective_db(cfg, db);
    let sr = search(cfg, db, &SearchRequest { q: question.to_string(), filters: filters.clone(), mode: None, limit: Some(k as i64) }).await?;
    let mut out = Retrieved { warnings: sr.warnings.clone(), ..Default::default() };
    let mut used = 0usize;
    if max_summaries > 0 {
        for (s, content) in summary_hits(db, question, filters, None, max_summaries)? {
            let text: String = content.chars().take(budget / 6).collect();
            used += text.len();
            let n = first + out.sources.len();
            out.blocks.push(format!("[{n}] Summary of #{}, {} {}:\n{text}", s.channel_name, s.level.clone().unwrap_or_default(), s.period.clone().unwrap_or_default()));
            out.sources.push(Source { n, ..s });
        }
    }
    for hit in &sr.hits {
        let msgs: Vec<MessageView> = if !hit.context.is_empty() {
            hit.context.clone()
        } else {
            let c = db.conn()?;
            channel_page(&c, &hit.anchor.channel_id, &PageQuery { around: Some(hit.anchor.rowid), limit: Some(7), ..Default::default() })?
        };
        let text = render(&msgs, tz);
        if used + text.len() > budget {
            break;
        }
        used += text.len();
        let n = first + out.sources.len();
        out.blocks.push(format!("[{n}] #{} ({}):\n{}", hit.anchor.channel_name, fmt_ts(msgs.first().map(|m| m.ts).unwrap_or(hit.anchor.ts), tz), text));
        out.sources.push(Source {
            n,
            kind: "messages".into(),
            channel_id: hit.anchor.channel_id.clone(),
            channel_name: hit.anchor.channel_name.clone(),
            ts_from: msgs.first().map(|m| m.ts).unwrap_or(hit.anchor.ts),
            ts_to: msgs.last().map(|m| m.ts).unwrap_or(hit.anchor.ts),
            anchor_rowid: Some(hit.anchor.rowid),
            message_rowids: msgs.iter().map(|m| m.rowid).collect(),
            level: None,
            period: None,
            preview: hit.anchor.content.chars().take(200).collect(),
        });
    }
    Ok(out)
}

/// Full-text matches in the summaries within the filters (n is left 0).
pub fn summary_hits(db: &Db, question: &str, filters: &Filters, level: Option<&str>, limit: usize) -> Result<Vec<(Source, String)>, AskError> {
    let c = db.conn()?;
    let Some(q) = fts_query(question, "OR") else { return Ok(vec![]) };
    let mut sql = "SELECT s.channel_id, COALESCE(ch.name,''), s.level, s.period, s.period_start, s.period_end, s.content
         FROM summaries_fts f JOIN summaries s ON s.channel_id=f.channel_id AND s.level=f.level AND s.period=f.period
         LEFT JOIN channels ch ON ch.id=s.channel_id WHERE summaries_fts MATCH ?"
        .to_string();
    let mut p: Vec<rusqlite::types::Value> = vec![q.into()];
    if let Some(ch) = &filters.channel {
        sql += " AND s.channel_id=?";
        p.push(ch.clone().into());
    }
    if let Some(cs) = &filters.channels_in {
        sql += &format!(" AND s.channel_id IN ({})", vec!["?"; cs.len().max(1)].join(","));
        p.extend(cs.iter().map(|x| x.clone().into()));
    }
    if let Some(g) = &filters.guild {
        sql += " AND ch.guild_id=?";
        p.push(g.clone().into());
    }
    if let Some(from) = filters.from {
        sql += " AND s.period_end>?";
        p.push(from.into());
    }
    if let Some(to) = filters.to {
        sql += " AND s.period_start<?";
        p.push(to.into());
    }
    if let Some(l) = level {
        sql += " AND s.level=?";
        p.push(l.to_string().into());
    }
    sql += &format!(" ORDER BY bm25(summaries_fts) LIMIT {}", limit.clamp(1, 20));
    let mut st = c.prepare(&sql)?;
    let rows = st.query_map(rusqlite::params_from_iter(p), |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?, r.get::<_, String>(6)?))
    })?;
    let mut out = vec![];
    for row in rows {
        let (ch, chname, level, period, a, b, content) = row?;
        out.push((
            Source {
                n: 0,
                kind: "summary".into(),
                channel_id: ch,
                channel_name: chname,
                ts_from: a,
                ts_to: b,
                anchor_rowid: None,
                message_rowids: vec![],
                level: Some(level),
                period: Some(period),
                preview: content.chars().take(200).collect(),
            },
            content,
        ));
    }
    Ok(out)
}

pub fn answer_budget(cfg: &Config) -> usize {
    ((cfg.ollama.num_ctx as usize) * 5 / 2).clamp(4000, 24000)
}

pub async fn ask(cfg: &Config, db: &Db, req: AskRequest) -> Result<AskResponse, AskError> {
    let mut filters = req.filters.clone();
    let provider = {
        let c = db.conn()?;
        gate(cfg, &c, req.provider.as_deref(), req.confirm_cloud, &mut filters)?
    };
    let k = req.k.unwrap_or(10).clamp(1, 30);
    let r = retrieve(cfg, db, &req.question, &filters, k, 1, answer_budget(cfg), 4).await?;
    let (blocks, sources, mut warnings) = (r.blocks, r.sources, r.warnings);
    if sources.is_empty() {
        warnings.push("no matching messages or summaries found".into());
        return Ok(AskResponse { answer: NOTHING_FOUND.into(), provider: provider.label(), left_machine: false, sources, warnings });
    }
    let user = format!("Sources:\n\n{}\n\nQuestion: {}", blocks.join("\n\n"), req.question);
    let answer = provider.chat(&[ChatMsg::system(ANSWER_SYSTEM), ChatMsg::user(user)]).await?;
    // Drop citations to sources that don't exist (e.g. [7] with 5 sources).
    let answer = crate::citations::clamp_citations(&answer, sources.len());
    Ok(AskResponse { answer, provider: provider.label(), left_machine: !provider.is_local(), sources, warnings })
}
