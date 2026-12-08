//! Batched upsert writer shared by the JSON and CSV importers.

use anyhow::{bail, Result};
use rusqlite::{params, Connection};
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;

use crate::model::{parse_ts, Channel, Guild, Message};

pub const MAX_CONTENT_BYTES: usize = 64 * 1024;
pub const MAX_ARRAY: usize = 200;

pub struct Writer<'a> {
    conn: &'a mut Connection,
    file_key: String,
    batch: usize,
    resume_from: u64,
    crash_after: Option<u64>,
    base_dir: PathBuf,
    pub index: u64,
    pub written: u64,
    in_tx: bool,
    pending: usize,
    seen_authors: HashSet<String>,
    pub channel_id: Option<String>,
}

#[derive(Debug, thiserror::Error)]
#[error("simulated crash after {0} messages")]
pub struct SimulatedCrash(pub u64);

impl<'a> Writer<'a> {
    pub fn new(conn: &'a mut Connection, file_key: &str, batch: usize, resume_from: u64, crash_after: Option<u64>, base_dir: PathBuf) -> Result<Self> {
        Ok(Self {
            conn,
            file_key: file_key.to_string(),
            batch: batch.max(1),
            resume_from,
            crash_after,
            base_dir,
            index: 0,
            written: 0,
            in_tx: false,
            pending: 0,
            seen_authors: HashSet::new(),
            channel_id: None,
        })
    }

    fn begin(&mut self) -> Result<()> {
        if !self.in_tx {
            self.conn.execute_batch("BEGIN IMMEDIATE")?;
            self.in_tx = true;
        }
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        if self.in_tx {
            self.conn.execute(
                "UPDATE import_files SET messages_done=?2, channel_id=?3 WHERE path=?1",
                params![self.file_key, self.index as i64, self.channel_id],
            )?;
            self.conn.execute_batch("COMMIT")?;
            self.in_tx = false;
            self.pending = 0;
        }
        Ok(())
    }

    pub fn set_header(&mut self, guild: &Guild, channel: &Channel) -> Result<()> {
        self.begin()?;
        self.conn.execute(
            "INSERT INTO guilds(id,name,icon_url) VALUES(?1,?2,?3)
             ON CONFLICT(id) DO UPDATE SET name=excluded.name, icon_url=COALESCE(excluded.icon_url, guilds.icon_url)",
            params![guild.id, guild.name, guild.icon_url],
        )?;
        self.conn.execute(
            "INSERT INTO channels(id,guild_id,name,type,category,category_id,topic) VALUES(?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(id) DO UPDATE SET guild_id=excluded.guild_id,name=excluded.name,type=excluded.type,
               category=excluded.category,category_id=excluded.category_id,topic=excluded.topic",
            params![channel.id, guild.id, channel.name, channel.kind, channel.category, channel.category_id, channel.topic],
        )?;
        self.channel_id = Some(channel.id.clone());
        Ok(())
    }

    pub fn find_guild_by_name(&self, name: &str) -> Result<Option<String>> {
        use rusqlite::OptionalExtension;
        Ok(self
            .conn
            .query_row("SELECT id FROM guilds WHERE name=?1 AND id NOT LIKE 'csvguild:%' LIMIT 1", [name], |r| r.get(0))
            .optional()?)
    }

    /// Does a non-CSV message with the same channel/author/minute already exist?
    pub fn exists_similar(&self, channel: &str, author_name: &str, ts: i64, content: &str) -> Result<bool> {
        let mut st = self.conn.prepare_cached(
            "SELECT 1 FROM messages m JOIN authors a ON a.id=m.author_id
             WHERE m.channel_id=?1 AND m.ts>=?2 AND m.ts<?3 AND m.id NOT LIKE 'csv:%'
               AND (a.name=?4 OR a.nickname=?4) AND m.content=?5 LIMIT 1",
        )?;
        let minute = ts - ts.rem_euclid(60_000);
        Ok(st.exists(params![channel, minute, minute + 60_000, author_name, content])?)
    }

    pub fn push(&mut self, mut m: Message) -> Result<()> {
        // Size limits on untrusted input (Discord's own max is 4000 chars).
        if m.content.len() > MAX_CONTENT_BYTES {
            let mut cut = MAX_CONTENT_BYTES;
            while !m.content.is_char_boundary(cut) {
                cut -= 1;
            }
            m.content.truncate(cut);
        }
        m.attachments.truncate(MAX_ARRAY);
        m.embeds.truncate(MAX_ARRAY);
        m.stickers.truncate(MAX_ARRAY);
        m.reactions.truncate(MAX_ARRAY);
        m.mentions.truncate(MAX_ARRAY);
        m.inline_emojis.truncate(MAX_ARRAY);
        let idx = self.index;
        self.index += 1;
        if idx < self.resume_from {
            return Ok(());
        }
        if let Some(c) = self.crash_after {
            if self.written >= c {
                // Drop the open batch, like a killed process would.
                if self.in_tx {
                    self.conn.execute_batch("ROLLBACK")?;
                    self.in_tx = false;
                }
                bail!(SimulatedCrash(c));
            }
        }
        let Some(channel_id) = self.channel_id.clone() else {
            bail!("message before channel header");
        };
        let Some(ts) = parse_ts(&m.timestamp) else {
            // Unparseable timestamp: skip but count, so resume offsets stay aligned.
            return Ok(());
        };
        self.begin()?;
        if m.author.id.is_empty() {
            return Ok(());
        }
        if self.seen_authors.insert(m.author.id.clone()) {
            let roles = serde_json::to_string(&m.author.roles)?;
            self.conn
                .prepare_cached(
                    "INSERT INTO authors(id,name,nickname,discriminator,color,is_bot,avatar_url,roles_json)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
                     ON CONFLICT(id) DO UPDATE SET name=excluded.name,
                       nickname=COALESCE(excluded.nickname,authors.nickname),
                       discriminator=COALESCE(excluded.discriminator,authors.discriminator),
                       color=COALESCE(excluded.color,authors.color), is_bot=excluded.is_bot,
                       avatar_url=COALESCE(excluded.avatar_url,authors.avatar_url),
                       roles_json=CASE WHEN excluded.roles_json='[]' THEN authors.roles_json ELSE excluded.roles_json END",
                )?
                .execute(params![
                    m.author.id,
                    m.author.name,
                    m.author.nickname,
                    m.author.discriminator,
                    m.author.color,
                    m.author.is_bot as i64,
                    m.author.avatar_url,
                    roles
                ])?;
        }
        let attachments: Vec<Value> = m.attachments.into_iter().map(|a| self.resolve_attachment(a)).collect();
        let has_att = !attachments.is_empty();
        let js = |v: &Vec<Value>| -> Option<String> { if v.is_empty() { None } else { serde_json::to_string(v).ok() } };
        let reactions_json = if m.reactions.is_empty() { None } else { serde_json::to_string(&m.reactions).ok() };
        let reply_to = m.reference.as_ref().and_then(|r| r.message_id.clone());
        let rowid: i64 = self
            .conn
            .prepare_cached(
                "INSERT INTO messages(id,channel_id,author_id,ts,ts_edited,call_ended,type,is_pinned,content,reply_to,
                   has_attachment,attachments_json,embeds_json,stickers_json,reactions_json,mentions_json,inline_emojis_json,import_path)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)
                 ON CONFLICT(id) DO UPDATE SET author_id=excluded.author_id, ts=excluded.ts,
                   -- Round 7: an existing message id keeps its channel; a crafted
                   -- export reusing the id cannot move it to another channel.
                   -- Beatrice: never change provenance of a message id that
                   -- already existed before this import (even a legacy NULL).
                   ts_edited=excluded.ts_edited, call_ended=excluded.call_ended, type=excluded.type, is_pinned=excluded.is_pinned,
                   content=excluded.content, reply_to=excluded.reply_to, has_attachment=excluded.has_attachment,
                   attachments_json=excluded.attachments_json, embeds_json=excluded.embeds_json, stickers_json=excluded.stickers_json,
                   reactions_json=excluded.reactions_json, mentions_json=excluded.mentions_json,
                   inline_emojis_json=excluded.inline_emojis_json
                 RETURNING rowid",
            )?
            .query_row(
                params![
                    m.id,
                    channel_id,
                    m.author.id,
                    ts,
                    m.timestamp_edited.as_deref().and_then(parse_ts),
                    m.call_ended_timestamp.as_deref().and_then(parse_ts),
                    m.kind,
                    m.is_pinned as i64,
                    m.content,
                    reply_to,
                    has_att as i64,
                    js(&attachments),
                    js(&m.embeds),
                    js(&m.stickers),
                    reactions_json,
                    js(&m.mentions),
                    js(&m.inline_emojis),
                    self.file_key,
                ],
                |r| r.get(0),
            )?;
        self.conn.prepare_cached("DELETE FROM reactions WHERE message_rowid=?1")?.execute([rowid])?;
        for r in &m.reactions {
            let key = if r.emoji.name.is_empty() { r.emoji.id.clone().unwrap_or_default() } else { r.emoji.name.clone() };
            self.conn
                .prepare_cached(
                    "INSERT INTO reactions(message_rowid,emoji,emoji_id,count) VALUES(?1,?2,?3,?4)
                     ON CONFLICT DO UPDATE SET count=reactions.count+excluded.count",
                )?
                .execute(params![rowid, key, r.emoji.id.as_deref().filter(|s| !s.is_empty()), r.count])?;
        }
        self.written += 1;
        self.pending += 1;
        if self.pending >= self.batch {
            self.commit()?;
        }
        Ok(())
    }

    /// DiscordChatExporter with `--media` writes relative paths. Resolve them
    /// against the export file's folder so the server can serve them locally.
    ///
    /// A `localPath` supplied by the export file itself is never trusted: it is
    /// removed first, and only the importer sets it, and only when `url` is a
    /// safe relative path (a remote http(s) url means a remote attachment).
    fn resolve_attachment(&self, mut a: Value) -> Value {
        if let Some(obj) = a.as_object_mut() {
            obj.remove("localPath");
        }
        if let Some(url) = a.get("url").and_then(|u| u.as_str()).map(str::to_string) {
            let lower = url.to_ascii_lowercase();
            let decoded = url.replace("%20", " ");
            let rel = std::path::Path::new(&decoded);
            let safe = rel.is_relative()
                && !decoded.starts_with('/')
                && !decoded.starts_with('\\')
                && !rel.components().any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::RootDir | std::path::Component::Prefix(_)));
            if !(lower.starts_with("http://") || lower.starts_with("https://")) && !url.is_empty() && safe {
                let p = self.base_dir.join(&decoded);
                if let Some(obj) = a.as_object_mut() {
                    obj.insert("localPath".into(), Value::String(p.to_string_lossy().into()));
                }
            }
        }
        a
    }

    /// Count a message that was skipped (e.g. oversized) so resume offsets
    /// stay aligned with positions in the file.
    pub fn skip_one(&mut self) {
        self.index += 1;
    }

    pub fn finish(mut self) -> Result<()> {
        self.commit()
    }
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        if self.in_tx {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}
