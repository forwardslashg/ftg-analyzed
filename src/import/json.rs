//! Streaming DiscordChatExporter JSON reader.
//!
//! The top-level object is walked with a serde `Visitor`; `messages` is
//! consumed through `SeqAccess` one element at a time, so a 60 MB (or 6 GB)
//! file never sits in memory. The exporter writes `guild`/`channel` before
//! `messages`; if a file has them after, a cheap first pass reads only the
//! header (skipping messages with `IgnoredAny`) and a second pass imports.

use anyhow::{anyhow, Result};
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::cell::RefCell;
use std::fmt;
use std::io::BufReader;
use std::path::Path;

use super::writer::Writer;
use crate::model::{Channel, Guild, Message};

struct State<'w, 'c> {
    writer: Option<&'w mut Writer<'c>>,
    guild: Option<Guild>,
    channel: Option<Channel>,
    header_written: bool,
    preset: bool,
    count: u64,
    error: Option<anyhow::Error>,
    progress: &'w mut dyn FnMut(&str, u64),
    name: String,
}

struct Top<'a, 'w, 'c>(&'a RefCell<State<'w, 'c>>);
struct Msgs<'a, 'w, 'c>(&'a RefCell<State<'w, 'c>>);

#[derive(Debug)]
struct HeaderMissing;

impl<'de> DeserializeSeed<'de> for Top<'_, '_, '_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Top<'_, '_, '_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a DiscordChatExporter JSON object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "guild" => {
                    let g: Guild = map.next_value()?;
                    let mut s = self.0.borrow_mut();
                    if !s.preset {
                        s.guild = Some(g);
                    }
                }
                "channel" => {
                    let c: Channel = map.next_value()?;
                    let mut s = self.0.borrow_mut();
                    if !s.preset {
                        s.channel = Some(c);
                    }
                }
                "messages" => {
                    let has_writer = self.0.borrow().writer.is_some();
                    if has_writer {
                        map.next_value_seed(Msgs(self.0))?;
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(())
    }
}

impl<'de> DeserializeSeed<'de> for Msgs<'_, '_, '_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Msgs<'_, '_, '_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an array of messages")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        {
            let mut s = self.0.borrow_mut();
            if !s.header_written {
                let (Some(g), Some(c)) = (s.guild.clone(), s.channel.clone()) else {
                    return Err(serde::de::Error::custom("__header_missing__"));
                };
                let w = s.writer.as_mut().unwrap();
                if let Err(e) = w.set_header(&g, &c) {
                    s.error = Some(e);
                    return Err(serde::de::Error::custom("writer error"));
                }
                s.header_written = true;
            }
        }
        while let Some(m) = seq.next_element::<Message>()? {
            let mut s = self.0.borrow_mut();
            let s = &mut *s;
            if let Err(e) = s.writer.as_mut().unwrap().push(m) {
                s.error = Some(e);
                return Err(serde::de::Error::custom("writer error"));
            }
            s.count += 1;
            if s.count % 5000 == 0 {
                (s.progress)(&s.name, s.count);
            }
        }
        Ok(())
    }
}

fn run(path: &Path, state: &RefCell<State>) -> Result<(), serde_json::Error> {
    let f = std::fs::File::open(path).map_err(serde_json::Error::io)?;
    let mut de = serde_json::Deserializer::from_reader(BufReader::with_capacity(1 << 20, f));
    Top(state).deserialize(&mut de)?;
    de.end()
}

pub fn import_json(path: &Path, w: &mut Writer, progress: &mut dyn FnMut(&str, u64)) -> Result<u64> {
    let name = path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let state = RefCell::new(State {
        writer: Some(w),
        guild: None,
        channel: None,
        header_written: false,
        preset: false,
        count: 0,
        error: None,
        progress,
        name,
    });
    let res = run(path, &state);
    let mut s = state.into_inner();
    if let Some(e) = s.error.take() {
        return Err(e);
    }
    match res {
        Ok(()) => {
            if !s.header_written {
                // File had no messages array; still record the channel.
                if let (Some(g), Some(c)) = (&s.guild, &s.channel) {
                    s.writer.as_mut().unwrap().set_header(g, c)?;
                }
            }
            (s.progress)(&s.name, s.count);
            Ok(s.writer.unwrap().index)
        }
        Err(e) if e.to_string().contains("__header_missing__") => {
            // Header after messages: pass 1 reads just the header.
            let _ = HeaderMissing;
            let mut noop = |_: &str, _: u64| {};
            let hdr = RefCell::new(State {
                writer: None,
                guild: None,
                channel: None,
                header_written: false,
                preset: false,
                count: 0,
                error: None,
                progress: &mut noop,
                name: String::new(),
            });
            run(path, &hdr).map_err(|e| anyhow!("{}: {e}", path.display()))?;
            let h = hdr.into_inner();
            let (Some(g), Some(c)) = (h.guild, h.channel) else {
                return Err(anyhow!("{}: no guild/channel header found", path.display()));
            };
            let w = s.writer.take().unwrap();
            w.set_header(&g, &c)?;
            let state = RefCell::new(State {
                writer: Some(w),
                guild: Some(g),
                channel: Some(c),
                header_written: true,
                preset: true,
                count: 0,
                error: None,
                progress: s.progress,
                name: s.name,
            });
            let res = run(path, &state);
            let mut s = state.into_inner();
            if let Some(e) = s.error.take() {
                return Err(e);
            }
            res.map_err(|e| anyhow!("{}: {e}", path.display()))?;
            (s.progress)(&s.name, s.count);
            Ok(s.writer.unwrap().index)
        }
        Err(e) => Err(anyhow!("{}: invalid export JSON: {e}", path.display())),
    }
}
