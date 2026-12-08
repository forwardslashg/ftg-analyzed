//! Synthetic DiscordChatExporter data. No real export is ever needed to
//! build or test this project: everything is generated here.

use anyhow::Result;
use serde_json::json;
use std::io::{BufWriter, Write};
use std::path::Path;

pub struct Rng(u64);
impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407) | 1)
    }
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    pub fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len() as u64) as usize]
    }
    pub fn chance(&mut self, pct: u64) -> bool {
        self.below(100) < pct
    }
}

pub const PEOPLE: &[(&str, &str, &str)] = &[
    ("100000000000000001", "aurora", "Aurora"),
    ("100000000000000002", "basil", "Basil"),
    ("100000000000000003", "cobalt", "Cobalt"),
    ("100000000000000004", "dune", "Dune"),
    ("100000000000000005", "ember", "Ember"),
    // Round 6: (id >> 22) % 6 = 5 (pink), so the no-avatar fallback is visible.
    ("100000000020971526", "fable", "Fable"),
];

const TOPICS: &[&[&str]] = &[
    &["anyone up for a raid tonight", "the new patch nerfed my build", "we need a healer for the dungeon", "ranked queue is so slow", "that boss fight took forever", "gg everyone"],
    &["making ramen from scratch tonight", "the pizza place downtown closed", "best taco recipe ever", "I burned the garlic bread again", "sourdough starter is alive", "who wants to try that sushi spot"],
    &["the rust borrow checker hates me", "pushed the fix to the main branch", "the build is failing on CI again", "tests are green finally", "refactored the parser module", "deploying the server tonight"],
    &["new album dropped and it slaps", "concert tickets go on sale friday", "learning guitar chords", "that synth riff is amazing", "playlist for the road trip", "the drummer was incredible"],
    &["road trip to the mountains next week", "camping gear checklist", "flight got delayed again", "hiking trail was muddy", "booked the cabin for saturday", "beach weekend anyone"],
];

pub struct GenOptions<'a> {
    pub guild_id: &'a str,
    pub guild_name: &'a str,
    pub channel_id: &'a str,
    pub channel_name: &'a str,
    pub channel_type: &'a str,
    pub category: Option<&'a str>,
    pub messages: Option<u64>,
    /// Keep writing until at least this many bytes.
    pub min_bytes: Option<u64>,
    pub start_ms: i64,
    pub seed: u64,
    /// Put guild/channel after messages[] to exercise the two-pass path.
    pub header_last: bool,
    pub id_base: u64,
    /// Append a few messages dated yesterday/today with known, unknown and
    /// channel mentions and custom emoji (for UI checks).
    pub qa_tail: bool,
}

impl Default for GenOptions<'_> {
    fn default() -> Self {
        Self {
            guild_id: "900000000000000001",
            guild_name: "Synthetic Guild",
            channel_id: "910000000000000001",
            channel_name: "general",
            channel_type: "GuildTextChat",
            category: Some("Text Channels"),
            messages: Some(500),
            min_bytes: None,
            start_ms: 1_704_067_200_000, // 2024-01-01T00:00:00Z
            seed: 42,
            header_last: false,
            id_base: 1_200_000_000_000_000_000,
            qa_tail: false,
        }
    }
}

fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).unwrap().format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string()
}

pub fn author_json(i: usize) -> serde_json::Value {
    let (id, name, nick) = PEOPLE[i % PEOPLE.len()];
    json!({
        "id": id, "name": name, "discriminator": "0000", "nickname": nick,
        "color": (["#E91E63", "#3498DB", "#2ECC71", "#F1C40F", "#9B59B6", "#E67E22"][i % 6]),
        "isBot": false,
        "roles": roles_json(i % PEOPLE.len()),
        "avatarUrl": format!("https://cdn.discordapp.com/embed/avatars/{}.png", i % 6)
    })
}

/// Round 6: fable has no avatar URL at all, so the UI falls back to
/// Discord's (user_id >> 22) % 6 rule.
fn author_json_for(i: usize) -> serde_json::Value {
    let mut a = author_json(i);
    if i % PEOPLE.len() == 5 {
        a.as_object_mut().unwrap().remove("avatarUrl");
    }
    a
}

/// Round 5: a couple of extra roles so the member list groups by role.
/// aurora -> Admin, basil -> Moderator; everyone else only has "Member",
/// which is the member list's fallback group.
fn roles_json(i: usize) -> serde_json::Value {
    let member = json!({"id": "300000000000000001", "name": "Member", "color": null, "position": 1});
    match i {
        0 => json!([member, {"id": "300000000000000002", "name": "Admin", "color": "#E91E63", "position": 10}]),
        1 => json!([member, {"id": "300000000000000003", "name": "Moderator", "color": "#3498DB", "position": 5}]),
        _ => json!([member]),
    }
}

/// Writes one export file. Returns (messages, bytes).
pub fn generate(path: &Path, o: &GenOptions) -> Result<(u64, u64)> {
    let f = std::fs::File::create(path)?;
    let mut w = BufWriter::with_capacity(1 << 20, f);
    let mut rng = Rng::new(o.seed);
    let header = format!(
        "\"guild\":{},\"channel\":{}",
        json!({"id": o.guild_id, "name": o.guild_name, "iconUrl": "https://cdn.discordapp.com/embed/avatars/0.png"}),
        json!({"id": o.channel_id, "type": o.channel_type, "categoryId": o.category.map(|_| "920000000000000001"), "category": o.category, "name": o.channel_name, "topic": format!("synthetic #{}", o.channel_name)})
    );
    let mut bytes: u64 = 0;
    fn out(w: &mut BufWriter<std::fs::File>, bytes: &mut u64, s: &str) -> Result<()> {
        w.write_all(s.as_bytes())?;
        *bytes += s.len() as u64;
        Ok(())
    }
    out(&mut w, &mut bytes, "{")?;
    if !o.header_last {
        out(&mut w, &mut bytes, &header)?;
        out(&mut w, &mut bytes, &format!(",\"dateRange\":{{\"after\":null,\"before\":null}},\"exportedAt\":\"{}\",", iso(o.start_ms + 400 * 86_400_000)))?;
    }
    out(&mut w, &mut bytes, "\"messages\":[")?;
    let mut ts = o.start_ms;
    let mut n: u64 = 0;
    let mut topic = 0usize;
    let mut ids: Vec<u64> = vec![];
    let people = if o.channel_type.starts_with("Direct") { 2 } else { PEOPLE.len() };
    loop {
        if let Some(m) = o.messages {
            if n >= m {
                break;
            }
        }
        if let Some(b) = o.min_bytes {
            if o.messages.is_none() && bytes >= b {
                break;
            }
        }
        // Bursty timing: mostly seconds-minutes apart, sometimes hours/days.
        let gap = match rng.below(100) {
            0..=59 => 5 + rng.below(90),
            60..=89 => 120 + rng.below(1200),
            90..=97 => 3600 + rng.below(6 * 3600),
            _ => 86_400 + rng.below(2 * 86_400),
        } as i64;
        ts += gap * 1000;
        if gap > 3600 {
            topic = rng.below(TOPICS.len() as u64) as usize;
        }
        let ai = rng.below(people as u64) as usize;
        let id = o.id_base + n;
        let mut content = rng.pick(TOPICS[topic]).to_string();
        match rng.below(20) {
            0 => content.push_str(" 😂"),
            1 => content.push_str(" 🔥🔥"),
            2 => content.push_str(" <:pepega:500000000000000001>"),
            3 => content = format!("<@{}> {}", PEOPLE[(ai + 1) % people].0, content),
            4 => content = format!("check this https://example.com/{} {}", rng.below(1000), content),
            5 => content = format!("**{}**", content),
            _ => {}
        }
        if rng.chance(3) {
            content = format!("{content}\n```rust\nfn main() {{ println!(\"hi\"); }}\n```");
        }
        let attachments = if rng.chance(4) {
            json!([{"id": (id + 7).to_string(), "url": format!("https://cdn.discordapp.com/attachments/{}/{}/photo_{}.png", o.channel_id, id, n), "fileName": format!("photo_{n}.png"), "fileSizeBytes": 123456}])
        } else {
            json!([])
        };
        let embeds = if content.contains("https://example.com") {
            json!([{"title": "Example Domain", "url": "https://example.com", "timestamp": null, "description": "This domain is for use in examples.", "color": "#5865F2", "thumbnail": null, "images": [], "fields": []}])
        } else {
            json!([])
        };
        let reactions = if rng.chance(10) {
            json!([{"emoji": {"id": "", "name": "👍", "code": "thumbsup", "isAnimated": false, "imageUrl": "https://cdn.jsdelivr.net/gh/twitter/twemoji@latest/assets/svg/1f44d.svg"}, "count": 1 + rng.below(4), "users": []}])
        } else {
            json!([])
        };
        let reference = if !ids.is_empty() && rng.chance(12) {
            let back = rng.below(ids.len().min(10) as u64) as usize;
            Some(json!({"messageId": ids[ids.len() - 1 - back].to_string(), "channelId": o.channel_id, "guildId": o.guild_id}))
        } else {
            None
        };
        let mut m = json!({
            "id": id.to_string(),
            "type": if reference.is_some() { "Reply" } else { "Default" },
            "timestamp": iso(ts),
            "timestampEdited": if rng.chance(5) { serde_json::Value::String(iso(ts + 60_000)) } else { serde_json::Value::Null },
            "callEndedTimestamp": null,
            "isPinned": rng.chance(1),
            "content": content,
            "author": author_json_for(ai),
            "attachments": attachments,
            "embeds": embeds,
            "stickers": [],
            "reactions": reactions,
            "mentions": [],
            "inlineEmojis": []
        });
        if let Some(r) = reference {
            m["reference"] = r;
        }
        if n > 0 {
            out(&mut w, &mut bytes, ",")?;
        }
        out(&mut w, &mut bytes, &serde_json::to_string(&m)?)?;
        ids.push(id);
        if ids.len() > 50 {
            ids.remove(0);
        }
        n += 1;
    }
    if o.qa_tail {
        // Round 2 QA: a few recent messages so "Today at"/"Yesterday at",
        // unknown mentions and custom-emoji placeholders can be checked live.
        // Today/yesterday in America/Chicago (the app's default day boundary).
        // The fixture is a snapshot: the dates are fixed when gen-fixture runs,
        // so a fixture generated on an earlier day no longer shows
        // "Today at"/"Yesterday at". Regenerate it to refresh those dates.
        let chi = crate::tz::TzSpec::Named(chrono_tz::America::Chicago);
        let now = chrono::Utc::now().timestamp_millis();
        let today = chi.midnight_ms(chi.local_date(now));
        let yesterday = chi.midnight_ms(chi.local_date(now) - chrono::Duration::days(1));
        let hour = 3_600_000;
        // Keep "today" messages in the past even right after midnight.
        let today_a = (today + 9 * hour).min(now - 120_000).max(today);
        let today_b = (today + 10 * hour).min(now - 60_000).max(today);
        let tail: Vec<(i64, String)> = vec![
            (yesterday + 14 * hour, format!("yesterday: hey <@{}> did you see this? <:pog:600000000000000001>", PEOPLE[1].0)),
            (yesterday + 20 * hour, "replying to someone who left the server: <@999999999999999999> and <#999999999999999998>".to_string()),
            (today_a, format!("today: <@{}> ping <@999999999999999999> <:kappa:600000000000000002>", PEOPLE[2].0)),
            (today_b, "today (edited later): sources [1][2] [1, 2] [1-3]".to_string()),
        ];
        for (i, (t, content)) in tail.into_iter().enumerate() {
            if n > 0 || i > 0 {
                out(&mut w, &mut bytes, ",")?;
            }
            let m = json!({
                "id": (o.id_base + 900_000 + i as u64).to_string(),
                "type": "Default",
                "timestamp": iso(t),
                "timestampEdited": if i == 3 { serde_json::Value::String(iso(t + 60_000)) } else { serde_json::Value::Null },
                "callEndedTimestamp": null,
                "isPinned": false,
                "content": content,
                "author": author_json_for(i % people),
                "attachments": [], "embeds": [], "stickers": [], "reactions": [], "mentions": [], "inlineEmojis": []
            });
            out(&mut w, &mut bytes, &serde_json::to_string(&m)?)?;
            n += 1;
        }
    }
    out(&mut w, &mut bytes, "]")?;
    if o.header_last {
        out(&mut w, &mut bytes, ",")?;
        out(&mut w, &mut bytes, &header)?;
    }
    out(&mut w, &mut bytes, &format!(",\"messageCount\":{n}}}"))?;
    w.flush()?;
    Ok((n, bytes))
}

/// DiscordChatExporter-style CSV.
pub fn generate_csv(path: &Path, rows: u64, seed: u64, start_ms: i64) -> Result<u64> {
    let mut wtr = csv::Writer::from_path(path)?;
    wtr.write_record(["AuthorID", "Author", "Date", "Content", "Attachments", "Reactions"])?;
    let mut rng = Rng::new(seed);
    let mut ts = start_ms;
    for i in 0..rows {
        ts += (10 + rng.below(600)) as i64 * 1000;
        let (id, name, _) = PEOPLE[rng.below(3) as usize];
        let topic = TOPICS[(i / 40) as usize % TOPICS.len()];
        let att = if rng.chance(5) { format!("https://cdn.discordapp.com/attachments/1/2/file_{i}.png") } else { String::new() };
        let react = if rng.chance(10) { "👍 (2),❤️ (1)".to_string() } else { String::new() };
        wtr.write_record([id, name, &iso(ts), rng.pick(topic), &att, &react])?;
    }
    wtr.flush()?;
    Ok(rows)
}

/// The small fixture set used by tests and the tester checklist.
pub fn generate_set(dir: &Path, scale: u64) -> Result<Vec<std::path::PathBuf>> {
    std::fs::create_dir_all(dir)?;
    let mut out = vec![];
    let chans = [("910000000000000001", "general", 1u64), ("910000000000000002", "gaming", 2), ("910000000000000003", "dev-log", 3)];
    for (id, name, seed) in chans {
        let p = dir.join(format!("Synthetic Guild - Text Channels - {name} [{id}].json"));
        generate(&p, &GenOptions { channel_id: id, channel_name: name, messages: Some(300 * scale), seed, id_base: 1_200_000_000_000_000_000 + seed * 10_000_000, qa_tail: name == "general", ..Default::default() })?;
        out.push(p);
    }
    let p = dir.join("Direct Messages - Basil [930000000000000001].json");
    generate(
        &p,
        &GenOptions {
            guild_id: "0",
            guild_name: "Direct Messages",
            channel_id: "930000000000000001",
            channel_name: "Basil",
            channel_type: "DirectTextChat",
            category: None,
            messages: Some(150 * scale),
            seed: 9,
            header_last: true,
            id_base: 1_300_000_000_000_000_000,
            ..Default::default()
        },
    )?;
    out.push(p);
    let p = dir.join("Synthetic Guild - Text Channels - old-archive [910000000000000004].csv");
    generate_csv(&p, 120 * scale, 11, 1_704_067_200_000)?;
    out.push(p);
    Ok(out)
}
