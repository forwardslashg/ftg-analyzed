//! The one gate every AI request passes through.
//!
//! Local (Ollama) is the default and needs nothing. A cloud provider needs
//! ALL of: `cloud.enabled = true`, a key, the chat(s) opted in, and
//! `confirm_cloud = true` on that specific request (the UI asks every time).
//! Retrieval for a cloud request is restricted to opted-in chats.

use anyhow::Result;
use rusqlite::Connection;

use crate::config::Config;
use crate::db::{now_ms, Filters};
use crate::llm::{resolve_provider, LlmError, Provider};

pub fn opted_in(c: &Connection) -> Result<Vec<String>> {
    Ok(c.prepare("SELECT channel_id FROM cloud_optin ORDER BY channel_id")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)
}

pub fn set_opt_in(c: &Connection, channel: &str, on: bool) -> Result<()> {
    if on {
        c.execute("INSERT OR REPLACE INTO cloud_optin(channel_id,enabled_at) VALUES(?1,?2)", rusqlite::params![channel, now_ms()])?;
    } else {
        c.execute("DELETE FROM cloud_optin WHERE channel_id=?1", [channel])?;
    }
    Ok(())
}

pub fn gate(cfg: &Config, c: &Connection, which: Option<&str>, confirm: bool, f: &mut Filters) -> Result<Provider, LlmError> {
    let p = resolve_provider(cfg, which)?;
    if p.is_local() {
        return Ok(p);
    }
    if !confirm {
        return Err(LlmError::NotConfirmed);
    }
    let opted = opted_in(c).map_err(|e| LlmError::Request(e.to_string()))?;
    if let Some(ch) = &f.channel {
        if !opted.contains(ch) {
            return Err(LlmError::NotOptedIn(ch.clone()));
        }
    } else {
        let mut allowed = opted;
        if let Some(g) = &f.guild {
            let in_guild: Vec<String> = c
                .prepare("SELECT id FROM channels WHERE guild_id=?1")
                .and_then(|mut s| s.query_map([g], |r| r.get(0))?.collect())
                .map_err(|e| LlmError::Request(e.to_string()))?;
            allowed.retain(|x| in_guild.contains(x));
        }
        if allowed.is_empty() {
            return Err(LlmError::NotOptedIn("(no opted-in chats in scope)".into()));
        }
        f.channels_in = Some(allowed);
    }
    Ok(p)
}
