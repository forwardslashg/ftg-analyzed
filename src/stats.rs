//! Data-science style statistics, computed straight from SQLite with the
//! shared filters (guild, chat, author, date range, attachments).

use anyhow::Result;
use regex::Regex;
use rusqlite::Connection;
use serde::Serialize;
use std::collections::HashMap;

use crate::db::Filters;

#[derive(Debug, Serialize, Default)]
pub struct Totals {
    pub messages: i64,
    pub authors: i64,
    pub channels: i64,
    pub attachments: i64,
    pub first_ts: Option<i64>,
    pub last_ts: Option<i64>,
    pub avg_length: f64,
    pub active_days: i64,
}

#[derive(Debug, Serialize)]
pub struct Count {
    pub key: String,
    pub label: String,
    pub count: i64,
}

#[derive(Debug, Serialize)]
pub struct AuthorStat {
    pub id: String,
    pub name: String,
    pub messages: i64,
    pub avg_length: f64,
    pub attachments: i64,
    pub share: f64,
}

#[derive(Debug, Serialize)]
pub struct Pair {
    pub from_id: String,
    pub from: String,
    pub to_id: String,
    pub to: String,
    pub count: i64,
}

#[derive(Debug, Serialize, Default)]
pub struct ResponseTimes {
    /// Buckets: <1m, 1-5m, 5-15m, 15-60m, 1-6h (gaps over 6h are "new conversation").
    pub buckets: Vec<Count>,
    pub median_secs: Option<f64>,
    /// Per author median reply-to-someone-else time.
    pub by_author: Vec<AuthorLatency>,
    pub conversation_starts: Vec<Count>,
}

#[derive(Debug, Serialize)]
pub struct AuthorLatency {
    pub id: String,
    pub name: String,
    pub median_secs: f64,
    pub samples: i64,
}

#[derive(Debug, Serialize, Default)]
pub struct Stats {
    pub totals: Totals,
    pub bucket: String,
    pub activity: Vec<Count>,
    /// heatmap[weekday 0=Sun][hour] in the configured/requested offset.
    pub heatmap: Vec<Vec<i64>>,
    pub top_authors: Vec<AuthorStat>,
    pub top_channels: Vec<Count>,
    pub words: Vec<Count>,
    pub emojis: Vec<Count>,
    pub reaction_emojis: Vec<Count>,
    pub reply_pairs: Vec<Pair>,
    pub response_times: ResponseTimes,
}

const STOPWORDS: &str = "the a an and or but if then so to of in on at for with from by is are was were be been being it its it's this that these those i you he she we they me him her us them my your his our their im i'm you're dont don't do does did not no yes just like can could would should will what when where who why how there here all any some about as up out get got have has had really also too very much more one two lol lmao yeah oh ok okay gonna wanna thats that's its u ur";

pub fn bucket_expr(bucket: &str, off: i64) -> String {
    let t = format!("(m.ts/1000 + {off})");
    match bucket {
        "month" => format!("strftime('%Y-%m', {t}, 'unixepoch')"),
        "week" => format!("date({t}, 'unixepoch', 'weekday 0', '-6 days')"),
        "hour" => format!("strftime('%Y-%m-%d %H:00', {t}, 'unixepoch')"),
        _ => format!("date({t}, 'unixepoch')"),
    }
}

fn auto_bucket(c: &Connection, f: &Filters) -> Result<String> {
    let (w, p) = f.sql();
    let (a, b): (Option<i64>, Option<i64>) =
        c.query_row(&format!("SELECT MIN(m.ts), MAX(m.ts) FROM messages m WHERE {w}"), rusqlite::params_from_iter(p), |r| Ok((r.get(0)?, r.get(1)?)))?;
    let days = match (a, b) {
        (Some(a), Some(b)) => (b - a) / 86_400_000,
        _ => 0,
    };
    Ok(if days > 730 { "month" } else if days > 120 { "week" } else { "day" }.to_string())
}

pub fn compute(c: &Connection, f: &Filters, tz_offset_secs: i64, bucket: Option<&str>) -> Result<Stats> {
    let (w, p) = f.sql();
    let pp = || rusqlite::params_from_iter(p.clone());
    let off = tz_offset_secs;
    let mut s = Stats::default();

    s.totals = c.query_row(
        &format!(
            "SELECT COUNT(*), COUNT(DISTINCT m.author_id), COUNT(DISTINCT m.channel_id), SUM(m.has_attachment),
                    MIN(m.ts), MAX(m.ts), AVG(LENGTH(m.content)), COUNT(DISTINCT date(m.ts/1000 + {off}, 'unixepoch'))
             FROM messages m WHERE {w}"
        ),
        pp(),
        |r| {
            Ok(Totals {
                messages: r.get(0)?,
                authors: r.get(1)?,
                channels: r.get(2)?,
                attachments: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                first_ts: r.get(4)?,
                last_ts: r.get(5)?,
                avg_length: r.get::<_, Option<f64>>(6)?.unwrap_or(0.0),
                active_days: r.get(7)?,
            })
        },
    )?;

    let bucket = match bucket {
        Some(b) if ["day", "week", "month", "hour"].contains(&b) => b.to_string(),
        _ => auto_bucket(c, f)?,
    };
    let be = bucket_expr(&bucket, off);
    s.activity = c
        .prepare(&format!("SELECT {be} AS b, COUNT(*) FROM messages m WHERE {w} GROUP BY b ORDER BY b"))?
        .query_map(pp(), |r| Ok(Count { key: r.get(0)?, label: r.get(0)?, count: r.get(1)? }))?
        .collect::<Result<_, _>>()?;
    s.bucket = bucket;

    s.heatmap = vec![vec![0; 24]; 7];
    {
        let mut st = c.prepare(&format!(
            "SELECT CAST(strftime('%w', m.ts/1000 + {off}, 'unixepoch') AS INTEGER), CAST(strftime('%H', m.ts/1000 + {off}, 'unixepoch') AS INTEGER), COUNT(*)
             FROM messages m WHERE {w} GROUP BY 1, 2"
        ))?;
        let rows = st.query_map(pp(), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))?;
        for row in rows {
            let (d, h, n) = row?;
            if (0..7).contains(&d) && (0..24).contains(&h) {
                s.heatmap[d as usize][h as usize] = n;
            }
        }
    }

    let total = s.totals.messages.max(1) as f64;
    s.top_authors = c
        .prepare(&format!(
            "SELECT m.author_id, COALESCE(a.nickname, a.name, m.author_id), COUNT(*), AVG(LENGTH(m.content)), SUM(m.has_attachment)
             FROM messages m LEFT JOIN authors a ON a.id=m.author_id WHERE {w} GROUP BY m.author_id ORDER BY 3 DESC LIMIT 25"
        ))?
        .query_map(pp(), |r| {
            let n: i64 = r.get(2)?;
            Ok(AuthorStat {
                id: r.get(0)?,
                name: r.get(1)?,
                messages: n,
                avg_length: r.get::<_, Option<f64>>(3)?.unwrap_or(0.0),
                attachments: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                share: n as f64 / total,
            })
        })?
        .collect::<Result<_, _>>()?;

    s.top_channels = c
        .prepare(&format!(
            "SELECT m.channel_id, COALESCE(ch.name, m.channel_id), COUNT(*) FROM messages m LEFT JOIN channels ch ON ch.id=m.channel_id
             WHERE {w} GROUP BY m.channel_id ORDER BY 3 DESC LIMIT 20"
        ))?
        .query_map(pp(), |r| Ok(Count { key: r.get(0)?, label: r.get(1)?, count: r.get(2)? }))?
        .collect::<Result<_, _>>()?;

    // Words and emojis: one pass over content.
    let stop: std::collections::HashSet<&str> = STOPWORDS.split_whitespace().collect();
    let strip = Regex::new(r"https?://\S+|<a?:\w+:\d+>|<[@#][!&]?\d+>|```[\s\S]*?```").unwrap();
    let custom = Regex::new(r"<a?:(\w+):(\d+)>").unwrap();
    let uni = Regex::new(r"\p{Extended_Pictographic}(?:\u{FE0F})?(?:\u{200D}\p{Extended_Pictographic}(?:\u{FE0F})?)*").unwrap();
    let mut words: HashMap<String, i64> = HashMap::new();
    let mut emojis: HashMap<String, i64> = HashMap::new();
    {
        let mut st = c.prepare(&format!("SELECT m.content FROM messages m WHERE {w}"))?;
        let mut rows = st.query(pp())?;
        while let Some(r) = rows.next()? {
            let content: String = r.get(0)?;
            if content.is_empty() {
                continue;
            }
            for cap in custom.captures_iter(&content) {
                *emojis.entry(format!(":{}:", &cap[1])).or_default() += 1;
            }
            for m in uni.find_iter(&content) {
                *emojis.entry(m.as_str().to_string()).or_default() += 1;
            }
            let cleaned = strip.replace_all(&content, " ");
            for t in cleaned.split(|ch: char| !(ch.is_alphanumeric() || ch == '\'')) {
                let t = t.trim_matches('\'').to_lowercase();
                if t.chars().count() < 3 || t.chars().all(|c| c.is_numeric()) || stop.contains(t.as_str()) {
                    continue;
                }
                *words.entry(t).or_default() += 1;
            }
        }
    }
    let top = |m: HashMap<String, i64>, n: usize| -> Vec<Count> {
        let mut v: Vec<_> = m.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v.into_iter().take(n).map(|(k, c)| Count { label: k.clone(), key: k, count: c }).collect()
    };
    s.words = top(words, 60);
    s.emojis = top(emojis, 30);

    s.reaction_emojis = c
        .prepare(&format!(
            "SELECT r.emoji, SUM(r.count) FROM reactions r JOIN messages m ON m.rowid=r.message_rowid WHERE {w} GROUP BY r.emoji ORDER BY 2 DESC LIMIT 30"
        ))?
        .query_map(pp(), |r| Ok(Count { key: r.get(0)?, label: r.get(0)?, count: r.get(1)? }))?
        .collect::<Result<_, _>>()?;

    s.reply_pairs = c
        .prepare(&format!(
            "SELECT m.author_id, COALESCE(a.nickname,a.name,m.author_id), t.author_id, COALESCE(ta.nickname,ta.name,t.author_id), COUNT(*)
             FROM messages m JOIN messages t ON t.id=m.reply_to AND t.channel_id=m.channel_id
             LEFT JOIN authors a ON a.id=m.author_id LEFT JOIN authors ta ON ta.id=t.author_id
             WHERE {w} AND m.author_id<>t.author_id GROUP BY m.author_id, t.author_id ORDER BY 5 DESC LIMIT 20"
        ))?
        .query_map(pp(), |r| Ok(Pair { from_id: r.get(0)?, from: r.get(1)?, to_id: r.get(2)?, to: r.get(3)?, count: r.get(4)? }))?
        .collect::<Result<_, _>>()?;

    s.response_times = response_times(c, f)?;
    Ok(s)
}

/// Gap between a message and the previous message in the same channel by a
/// different author. Gaps over 6h count as starting a new conversation.
pub fn response_times(c: &Connection, f: &Filters) -> Result<ResponseTimes> {
    let (w, p) = f.sql();
    // LAG runs over the channel (only channel/guild filters inside) so an
    // author filter still sees who they were answering.
    let inner = Filters { guild: f.guild.clone(), channel: f.channel.clone(), channels_in: f.channels_in.clone(), ..Default::default() };
    let (wi, pi) = inner.sql();
    let sql = format!(
        "WITH seq AS (
           SELECT m.rowid AS rid, m.author_id, m.ts,
                  LAG(m.ts) OVER (PARTITION BY m.channel_id ORDER BY m.ts, m.rowid) AS pts,
                  LAG(m.author_id) OVER (PARTITION BY m.channel_id ORDER BY m.ts, m.rowid) AS pauthor
           FROM messages m WHERE {wi})
         SELECT s.author_id, COALESCE(a.nickname,a.name,s.author_id), (s.ts - s.pts)/1000.0
         FROM seq s JOIN messages m ON m.rowid=s.rid LEFT JOIN authors a ON a.id=s.author_id
         WHERE s.pts IS NOT NULL AND s.pauthor<>s.author_id AND {w}"
    );
    let mut params = pi;
    params.extend(p);
    let mut st = c.prepare(&sql)?;
    let mut rows = st.query(rusqlite::params_from_iter(params))?;
    let mut all = vec![];
    let mut per: HashMap<String, (String, Vec<f64>)> = HashMap::new();
    let mut starts: HashMap<String, (String, i64)> = HashMap::new();
    let mut b = [0i64; 5];
    while let Some(r) = rows.next()? {
        let id: String = r.get(0)?;
        let name: String = r.get(1)?;
        let gap: f64 = r.get(2)?;
        if gap > 6.0 * 3600.0 {
            let e = starts.entry(id).or_insert((name, 0));
            e.1 += 1;
            continue;
        }
        let idx = if gap < 60.0 { 0 } else if gap < 300.0 { 1 } else if gap < 900.0 { 2 } else if gap < 3600.0 { 3 } else { 4 };
        b[idx] += 1;
        all.push(gap);
        per.entry(id).or_insert((name, vec![])).1.push(gap);
    }
    fn median(v: &mut [f64]) -> Option<f64> {
        if v.is_empty() {
            return None;
        }
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let n = v.len();
        Some(if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 })
    }
    let labels = ["<1m", "1-5m", "5-15m", "15-60m", "1-6h"];
    let mut by_author: Vec<AuthorLatency> = per
        .into_iter()
        .filter(|(_, (_, v))| v.len() >= 3)
        .map(|(id, (name, mut v))| AuthorLatency { id, name, samples: v.len() as i64, median_secs: median(&mut v).unwrap_or(0.0) })
        .collect();
    by_author.sort_by(|a, b| b.samples.cmp(&a.samples));
    by_author.truncate(20);
    let mut cs: Vec<Count> = starts.into_iter().map(|(k, (l, n))| Count { key: k, label: l, count: n }).collect();
    cs.sort_by(|a, b| b.count.cmp(&a.count));
    cs.truncate(15);
    Ok(ResponseTimes {
        buckets: labels.iter().zip(b).map(|(l, n)| Count { key: l.to_string(), label: l.to_string(), count: n }).collect(),
        median_secs: median(&mut all),
        by_author,
        conversation_starts: cs,
    })
}

/// Compact text rendering of stats for an LLM narrative prompt.
pub fn digest(s: &Stats) -> String {
    let mut o = String::new();
    let t = &s.totals;
    o += &format!(
        "Totals: {} messages, {} authors, {} chats, {} attachments, {} active days, avg length {:.0} chars.\n",
        t.messages, t.authors, t.channels, t.attachments, t.active_days, t.avg_length
    );
    if let (Some(a), Some(b)) = (t.first_ts, t.last_ts) {
        let f = |x: i64| chrono::DateTime::from_timestamp_millis(x).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default();
        o += &format!("Range: {} to {}\n", f(a), f(b));
    }
    o += "Top authors: ";
    o += &s.top_authors.iter().take(10).map(|a| format!("{} ({}, {:.0}%)", a.name, a.messages, a.share * 100.0)).collect::<Vec<_>>().join(", ");
    o += "\nBusiest periods: ";
    let mut act: Vec<&Count> = s.activity.iter().collect();
    act.sort_by(|a, b| b.count.cmp(&a.count));
    o += &act.iter().take(5).map(|c| format!("{} ({})", c.label, c.count)).collect::<Vec<_>>().join(", ");
    let days = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let mut cells = vec![];
    for (d, row) in s.heatmap.iter().enumerate() {
        for (h, n) in row.iter().enumerate() {
            cells.push((*n, d, h));
        }
    }
    cells.sort_by(|a, b| b.0.cmp(&a.0));
    o += "\nPeak hours: ";
    o += &cells.iter().take(5).map(|(n, d, h)| format!("{} {:02}:00 ({})", days[*d], h, n)).collect::<Vec<_>>().join(", ");
    o += "\nTop words: ";
    o += &s.words.iter().take(25).map(|w| format!("{} ({})", w.label, w.count)).collect::<Vec<_>>().join(", ");
    o += "\nTop emojis: ";
    o += &s.emojis.iter().take(10).map(|w| format!("{} ({})", w.label, w.count)).collect::<Vec<_>>().join(", ");
    o += "\nReply pairs: ";
    o += &s.reply_pairs.iter().take(8).map(|p| format!("{} -> {} ({})", p.from, p.to, p.count)).collect::<Vec<_>>().join(", ");
    if let Some(m) = s.response_times.median_secs {
        o += &format!("\nMedian response time: {:.0}s", m);
    }
    o += "\nResponse time buckets: ";
    o += &s.response_times.buckets.iter().map(|b| format!("{} {}", b.label, b.count)).collect::<Vec<_>>().join(", ");
    o.push('\n');
    o
}
