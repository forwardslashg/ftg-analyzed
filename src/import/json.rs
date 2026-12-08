//! Streaming DiscordChatExporter JSON reader.
//!
//! A small JSON scanner (`scan.rs`) walks the top-level object and hands out
//! one raw `messages[]` element at a time, capped at `max_message_bytes`, so
//! neither a huge file nor a single huge message is ever buffered whole. Each
//! element is then decoded with serde_json (depth limit 128).
//!
//! The exporter writes `guild`/`channel` before `messages`; if a file has
//! them after, a first pass reads only the header (skipping message bodies
//! without storing them) and a second pass imports.

use anyhow::{anyhow, Context, Result};
use std::fs::File;
use std::path::Path;

use super::scan::{Scanner, Tok};
use super::writer::Writer;
use crate::model::{Channel, Guild, Message};

#[derive(Default)]
struct Header {
    guild: Option<Guild>,
    channel: Option<Channel>,
}

pub struct JsonOptions {
    pub max_message_bytes: usize,
}

fn parse_header_value<T: serde::de::DeserializeOwned>(bytes: &[u8], what: &str, path: &Path) -> Result<T> {
    serde_json::from_slice(bytes).with_context(|| format!("{}: invalid {what} header", path.display()))
}

/// Walk the top-level object. `on_message` receives each raw message element
/// (or `None` if it exceeded the cap). If `import_messages` is false, message
/// bodies are skipped without being stored.
fn walk(
    path: &Path,
    cap: usize,
    import_messages: bool,
    header: &mut Header,
    mut on_message: impl FnMut(Option<&[u8]>, u64) -> Result<()>,
) -> Result<()> {
    let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut sc = Scanner::new(f);
    match sc.token()? {
        Tok::ObjOpen => {}
        _ => anyhow::bail!("{}: invalid export JSON: expected an object", path.display()),
    }
    loop {
        loop {
            match sc.peek_tok()? {
                Tok::ObjClose | Tok::Eof => return Ok(()),
                Tok::Comma => {
                    sc.token()?;
                }
                _ => break,
            }
        }
        let key = sc.string().map_err(|e| anyhow!("{}: invalid export JSON: {e}", path.display()))?;
        if sc.token()? != Tok::Colon {
            anyhow::bail!("{}: invalid export JSON: expected ':'", path.display());
        }
        match key.as_str() {
            "guild" => {
                let raw = sc.value(cap)?;
                if raw.too_large {
                    anyhow::bail!("{}: guild header too large", path.display());
                }
                if header.guild.is_none() {
                    header.guild = Some(parse_header_value(&raw.bytes, "guild", path)?);
                }
            }
            "channel" => {
                let raw = sc.value(cap)?;
                if raw.too_large {
                    anyhow::bail!("{}: channel header too large", path.display());
                }
                if header.channel.is_none() {
                    header.channel = Some(parse_header_value(&raw.bytes, "channel", path)?);
                }
            }
            "messages" => {
                if sc.token()? != Tok::ArrOpen {
                    anyhow::bail!("{}: invalid export JSON: messages is not an array", path.display());
                }
                loop {
                    match sc.peek_tok()? {
                        Tok::ArrClose => {
                            sc.token()?;
                            break;
                        }
                        Tok::Comma => {
                            sc.token()?;
                            continue;
                        }
                        Tok::Eof => anyhow::bail!("{}: invalid export JSON: unterminated messages array", path.display()),
                        _ => {}
                    }
                    let raw = sc.value(if import_messages { cap } else { 0 })?;
                    if import_messages {
                        on_message(if raw.too_large { None } else { Some(&raw.bytes) }, raw.size)?;
                    }
                }
            }
            _ => {
                sc.value(0)?;
            }
        }
    }
}

pub fn import_json(path: &Path, w: &mut Writer, progress: &mut dyn FnMut(&str, u64), opts: &JsonOptions) -> Result<u64> {
    let name = path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let cap = opts.max_message_bytes.max(1024);
    // Pass 1: header only (cheap; message bodies are skipped, not stored).
    let mut header = Header::default();
    walk(path, cap, false, &mut header, |_, _| Ok(()))?;
    let (Some(g), Some(c)) = (header.guild.clone(), header.channel.clone()) else {
        anyhow::bail!("{}: no guild/channel header found", path.display());
    };
    w.set_header(&g, &c)?;
    let mut count = 0u64;
    let mut oversized = 0u64;
    walk(path, cap, true, &mut header, |raw, size| {
        count += 1;
        match raw {
            Some(bytes) => {
                let m: Message = serde_json::from_slice(bytes)
                    .map_err(|e| anyhow!("{}: invalid message #{count}: {e}", path.display()))?;
                w.push(m)?;
            }
            None => {
                oversized += 1;
                tracing::warn!("{}: message #{count} is {size} bytes, over the {cap}-byte per-message limit; skipped", path.display());
                w.skip_one();
            }
        }
        if count % 5000 == 0 {
            progress(&name, count);
        }
        Ok(())
    })?;
    if oversized > 0 {
        tracing::warn!("{}: skipped {oversized} oversized messages", path.display());
    }
    progress(&name, count);
    Ok(w.index)
}
