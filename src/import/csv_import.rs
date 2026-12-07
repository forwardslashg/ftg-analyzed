//! DiscordChatExporter CSV: AuthorID, Author, Date, Content, Attachments, Reactions.
//!
//! CSV carries no message or channel ids, so:
//! * channel/guild come from the exporter's default file name
//!   `Guild - Channel [123].csv` (falls back to the file stem);
//! * message ids are synthesized deterministically (`csv:<channel>:<hash>`),
//!   which keeps re-imports idempotent;
//! * rows that duplicate a JSON-imported message (same channel, author,
//!   minute and text) are skipped.

use anyhow::{Context, Result};
use regex::Regex;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::path::Path;

use super::writer::Writer;
use crate::model::{parse_ts, Author, Channel, Emoji, Guild, Message, Reaction};

fn short_hash(s: &str) -> String {
    let h = Sha256::digest(s.as_bytes());
    hex::encode(&h[..8])
}

pub fn header_from_filename(path: &Path) -> (Guild, Channel) {
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "csv".into());
    let re = Regex::new(r"^(?P<guild>.*?) - (?P<rest>.*) \[(?P<id>\d+)\]$").unwrap();
    if let Some(c) = re.captures(&stem) {
        let guild = c["guild"].to_string();
        let rest = c["rest"].to_string();
        // "Category - channel" when the exporter included a category.
        let (category, name) = match rest.rsplit_once(" - ") {
            Some((cat, n)) => (Some(cat.to_string()), n.to_string()),
            None => (None, rest),
        };
        let gid = if guild == "Direct Messages" { "0".to_string() } else { format!("csvguild:{}", short_hash(&guild)) };
        (
            Guild { id: gid, name: guild, icon_url: None },
            Channel { id: c["id"].to_string(), kind: if category.is_none() { "GuildTextChat".into() } else { "GuildTextChat".into() }, category, name, ..Default::default() },
        )
    } else {
        (
            Guild { id: "csvguild:imported".into(), name: "Imported CSV".into(), icon_url: None },
            Channel { id: format!("csv:{}", short_hash(&stem)), kind: "GuildTextChat".into(), name: stem, ..Default::default() },
        )
    }
}

fn parse_reactions(s: &str) -> Vec<Reaction> {
    // "👍 (3),❤️ (1)" (newer) or "👍 (3), ❤️ (1)"
    let re = Regex::new(r"\s*([^,(]+?)\s*\((\d+)\)\s*,?").unwrap();
    re.captures_iter(s)
        .map(|c| Reaction { emoji: Emoji { name: c[1].to_string(), ..Default::default() }, count: c[2].parse().unwrap_or(1) })
        .collect()
}

pub fn import_csv(path: &Path, w: &mut Writer, progress: &mut dyn FnMut(&str, u64)) -> Result<u64> {
    let (mut guild, channel) = header_from_filename(path);
    // Re-use a JSON-imported guild with the same name so the channel lands in
    // the right server in the UI.
    if let Some(id) = w.find_guild_by_name(&guild.name)? {
        guild.id = id;
    }
    w.set_header(&guild, &channel)?;
    let mut rdr = csv::ReaderBuilder::new()
        .flexible(true)
        .from_path(path)
        .with_context(|| format!("opening {}", path.display()))?;
    let headers = rdr.headers()?.clone();
    let col = |n: &str| headers.iter().position(|h| h.trim().trim_start_matches('\u{feff}').eq_ignore_ascii_case(n));
    let (ci_aid, ci_author, ci_date, ci_content, ci_att, ci_react) =
        (col("AuthorID"), col("Author"), col("Date"), col("Content"), col("Attachments"), col("Reactions"));
    let name = path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let mut n = 0u64;
    let mut rec = csv::StringRecord::new();
    while rdr.read_record(&mut rec)? {
        n += 1;
        let get = |i: Option<usize>| i.and_then(|i| rec.get(i)).unwrap_or("").to_string();
        let date = get(ci_date);
        let author_full = get(ci_author);
        // Older exports write "name#1234".
        let author_name = match author_full.rsplit_once('#') {
            Some((n, d)) if d.len() == 4 && d.chars().all(|c| c.is_ascii_digit()) => n.to_string(),
            _ => author_full.clone(),
        };
        let author_id = {
            let a = get(ci_aid);
            if a.is_empty() { format!("csvauthor:{}", short_hash(&author_full)) } else { a }
        };
        let content = get(ci_content);
        let ts = parse_ts(&date);
        if let Some(t) = ts {
            if w.exists_similar(&channel.id, &author_name, t, &content)? {
                w.index += 1; // keep resume offsets aligned
                continue;
            }
        }
        let attachments: Vec<serde_json::Value> = get(ci_att)
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|u| json!({"url": u, "fileName": u.rsplit('/').next().unwrap_or(u)}))
            .collect();
        let id = format!("csv:{}:{}", channel.id, short_hash(&format!("{date}\u{1}{author_id}\u{1}{content}\u{1}{n}")));
        let m = Message {
            id,
            kind: "Default".into(),
            timestamp: ts.map(|t| chrono::DateTime::from_timestamp_millis(t).unwrap().to_rfc3339()).unwrap_or_default(),
            content,
            author: Author { id: author_id, name: author_name, ..Default::default() },
            attachments,
            reactions: parse_reactions(&get(ci_react)),
            ..Default::default()
        };
        w.push(m)?;
        if n % 5000 == 0 {
            progress(&name, n);
        }
    }
    progress(&name, n);
    Ok(w.index)
}
