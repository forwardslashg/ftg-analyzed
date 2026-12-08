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

#[derive(Debug, Clone, Serialize)]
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

fn fmt_ts(ts: i64, tz: crate::tz::TzSpec) -> String {
    chrono::DateTime::from_timestamp_millis(ts + tz.offset_at(ts) * 1000).map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

fn render(msgs: &[MessageView], tz: crate::tz::TzSpec) -> String {
    msgs.iter()
        .map(|m| {
            let name = m.author.nickname.clone().unwrap_or(m.author.name.clone());
            format!("[{}] {}: {}", fmt_ts(m.ts, tz), name, m.content.replace('\n', " / "))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub async fn ask(cfg: &Config, db: &Db, req: AskRequest) -> Result<AskResponse, AskError> {
    let mut filters = req.filters.clone();
    let provider = {
        let c = db.conn()?;
        gate(cfg, &c, req.provider.as_deref(), req.confirm_cloud, &mut filters)?
    };
    let tz = crate::tz::effective_db(cfg, db);
    let k = req.k.unwrap_or(10).clamp(1, 30);
    let sr = search(cfg, db, &SearchRequest { q: req.question.clone(), filters: filters.clone(), mode: None, limit: Some(k as i64) }).await?;
    let mut warnings = sr.warnings.clone();
    let budget = ((cfg.ollama.num_ctx as usize) * 5 / 2).clamp(4000, 24000);
    let mut used = 0usize;
    let mut sources = vec![];
    let mut blocks = vec![];
    // Summaries first: they give the model the big picture cheaply.
    {
        let c = db.conn()?;
        if let Some(q) = fts_query(&req.question, "OR") {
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
            sql += " ORDER BY bm25(summaries_fts) LIMIT 4";
            let mut st = c.prepare(&sql)?;
            let rows = st.query_map(rusqlite::params_from_iter(p), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?, r.get::<_, String>(6)?))
            })?;
            for row in rows {
                let (ch, chname, level, period, a, b, content) = row?;
                let text: String = content.chars().take(budget / 6).collect();
                used += text.len();
                let n = sources.len() + 1;
                blocks.push(format!("[{n}] Summary of #{chname}, {level} {period}:\n{text}"));
                sources.push(Source {
                    n,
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
                });
            }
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
        let n = sources.len() + 1;
        blocks.push(format!("[{n}] #{} ({}):\n{}", hit.anchor.channel_name, fmt_ts(msgs.first().map(|m| m.ts).unwrap_or(hit.anchor.ts), tz), text));
        sources.push(Source {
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
    if sources.is_empty() {
        warnings.push("no matching messages or summaries found".into());
        return Ok(AskResponse {
            answer: "I couldn't find anything in the imported chats that matches this question.".into(),
            provider: provider.label(),
            left_machine: false,
            sources,
            warnings,
        });
    }
    let system = "You answer questions about the user's own Discord chat history using ONLY the numbered sources. \
Cite sources inline like [2] or [1][3] after each claim. If the sources don't answer the question, say so. Be concise.";
    let user = format!("Sources:\n\n{}\n\nQuestion: {}", blocks.join("\n\n"), req.question);
    let answer = provider.chat(&[ChatMsg::system(system), ChatMsg::user(user)]).await?;
    // Drop citations to sources that don't exist (e.g. [7] with 5 sources).
    let answer = crate::citations::clamp_citations(&answer, sources.len());
    Ok(AskResponse { answer, provider: provider.label(), left_machine: !provider.is_local(), sources, warnings })
}
