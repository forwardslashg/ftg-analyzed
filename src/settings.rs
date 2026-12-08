//! Runtime settings the user can change in Settings. Overrides live in the
//! SQLite `meta` table (`settings.*`) and win over config.toml.
//!
//! * Local chat model (and the summarizer, when config.toml doesn't pin one).
//! * Embedding dimensions (Matryoshka truncation). Vectors of a different
//!   size live in their own Qdrant collection and carry their own progress
//!   tag (`model@dim`), so switching never mixes dimensions.
//! * Day/week/month timezone for stats and summaries (see `tz`). A change is
//!   only applied after the summary jobs are re-planned for the new
//!   boundaries, in the same transaction.
//! * Default cloud provider and per-provider cloud model. These never enable
//!   the cloud: `privacy::gate` still requires `cloud.enabled`, a key, a
//!   per-chat opt-in and a confirm on every request.

use anyhow::{anyhow, Result};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::config::Config;
use crate::tz::TzSpec;

pub const CHAT_MODEL: &str = "settings.chat_model";
pub const EMBED_DIMS: &str = "settings.embed_dimensions";
pub const CLOUD_DEFAULT: &str = "settings.cloud_default_provider";
pub const CLOUD_MODEL_PREFIX: &str = "settings.cloud_model.";
pub const SUMMARIES_TZ: &str = "summaries.timezone";

pub fn effective(cfg: &Config, c: &Connection) -> Config {
    let mut e = cfg.clone();
    if let Ok(Some(m)) = crate::db::meta_get(c, CHAT_MODEL) {
        if !m.trim().is_empty() {
            e.ollama.chat_model = m;
        }
    }
    if let Ok(Some(d)) = crate::db::meta_get(c, EMBED_DIMS) {
        match d.trim() {
            "native" => e.ollama.embed_dimensions = None,
            s => {
                if let Ok(n) = s.parse::<usize>() {
                    if n > 0 {
                        e.ollama.embed_dimensions = Some(n);
                    }
                }
            }
        }
    }
    if let Ok(Some(p)) = crate::db::meta_get(c, CLOUD_DEFAULT) {
        if e.cloud.providers.contains_key(&p) {
            e.cloud.default_provider = p;
        }
    }
    let rows: Vec<(String, String)> = c
        .prepare("SELECT key, value FROM meta WHERE key LIKE ?1")
        .and_then(|mut s| s.query_map([format!("{CLOUD_MODEL_PREFIX}%")], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
        .unwrap_or_default();
    for (k, v) in rows {
        let name = &k[CLOUD_MODEL_PREFIX.len()..];
        if let Some(p) = e.cloud.providers.get_mut(name) {
            if !v.trim().is_empty() {
                p.model = v;
            }
        }
    }
    e
}

pub fn meta_del(c: &Connection, key: &str) -> Result<()> {
    c.execute("DELETE FROM meta WHERE key=?1", [key])?;
    Ok(())
}

fn valid_model_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 200 && s.chars().all(|ch| !ch.is_control() && !ch.is_whitespace())
}

fn default_tz_without_override(cfg: &Config, c: &Connection) -> TzSpec {
    // Same precedence as tz::effective, but without the UI override.
    if let Some(t) = cfg.timezone.as_deref().and_then(TzSpec::parse) {
        return t;
    }
    let _ = c;
    if let Some(m) = cfg.tz_offset_minutes {
        return TzSpec::Fixed(m as i64 * 60);
    }
    TzSpec::Named(chrono_tz::America::Chicago)
}

/// Timezone the existing summary jobs/summaries were planned for. Unrecorded
/// (databases from before this setting) = the configured default.
pub fn summaries_tz(cfg: &Config, c: &Connection) -> String {
    if let Ok(Some(v)) = crate::db::meta_get(c, SUMMARIES_TZ) {
        return v;
    }
    default_tz_without_override(cfg, c).name()
}

pub fn record_summaries_tz(c: &Connection, tz: TzSpec) -> Result<()> {
    crate::db::meta_set(c, SUMMARIES_TZ, &tz.name())?;
    Ok(())
}

/// What a timezone rebuild would change: (jobs whose boundaries change,
/// summaries that would be removed).
fn tz_diff(c: &Connection, old: TzSpec, new: TzSpec) -> Result<(usize, usize)> {
    old.register(c)?;
    let q_old = "SELECT channel_id, date(da_local(ts), 'unixepoch') FROM messages GROUP BY 1, 2";
    let a: std::collections::BTreeSet<(String, String)> = c.prepare(q_old)?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    new.register(c)?;
    let b: std::collections::BTreeSet<(String, String)> = c.prepare(q_old)?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    let changed = a.symmetric_difference(&b).count();
    let summ: i64 = if changed > 0 { c.query_row("SELECT COUNT(*) FROM summaries", [], |r| r.get(0))? } else { 0 };
    Ok((changed, summ as usize))
}

/// Re-plan every summary job for `tz` from scratch. Jobs/summaries for
/// periods that no longer contain messages (a period key that moved) are
/// removed, including their .md files; surviving periods are re-queued so
/// their text is regenerated with the new boundaries.
pub fn replan_summaries(cfg: &Config, c: &mut Connection, tz: TzSpec) -> Result<(usize, usize, usize)> {
    let tx = c.transaction()?;
    tx.execute("DELETE FROM job_deps", [])?;
    tx.execute("DELETE FROM summary_jobs", [])?;
    tx.commit()?;
    crate::summarizer::plan(c, tz)?;
    let tx = c.transaction()?;
    let mut removed_files = 0;
    let summaries_root = cfg.summaries_dir();
    let orphans: Vec<(String, String, String, String)> = tx
        .prepare(
            "SELECT s.channel_id, s.level, s.period, s.path FROM summaries s
             WHERE NOT EXISTS (SELECT 1 FROM summary_jobs j WHERE j.channel_id=s.channel_id AND j.level=s.level AND j.period=s.period
                               AND j.period_start=s.period_start AND j.period_end=s.period_end)",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    for (ch, level, period, path) in &orphans {
        tx.execute("DELETE FROM summaries WHERE channel_id=?1 AND level=?2 AND period=?3", params![ch, level, period])?;
        tx.execute("DELETE FROM summaries_fts WHERE channel_id=?1 AND level=?2 AND period=?3", params![ch, level, period])?;
        let p = std::path::PathBuf::from(path);
        if p.starts_with(&summaries_root) && std::fs::remove_file(&p).is_ok() {
            removed_files += 1;
        }
    }
    // Roll-ups (week/month) are rebuilt from day summaries anyway; re-queue everything.
    let jobs = tx.execute("UPDATE summary_jobs SET status='pending', attempts=0, error=NULL", [])?;
    record_summaries_tz(&tx, tz)?;
    tx.commit()?;
    Ok((jobs, orphans.len(), removed_files))
}

/// Build the settings payload for the UI.
pub fn view(cfg: &Config, c: &Connection) -> Result<Value> {
    let e = effective(cfg, c);
    let tz = crate::tz::effective(cfg, c);
    let stz = summaries_tz(cfg, c);
    let tz_source = if crate::db::meta_get(c, crate::tz::META_KEY)?.is_some() {
        "settings"
    } else if cfg.timezone.is_some() {
        "config.toml"
    } else if cfg.tz_offset_minutes.is_some() {
        "config.toml tz_offset_minutes"
    } else {
        "default"
    };
    let providers: Vec<Value> = e
        .cloud
        .providers
        .iter()
        .map(|(n, p)| json!({"name": n, "kind": p.kind, "model": p.model, "base_url": p.base_url, "api_key_env": p.api_key_env, "key_configured": e.provider_key(n).is_some()}))
        .collect();
    Ok(json!({
        "timezone": {"value": tz.name(), "source": tz_source, "default": crate::tz::DEFAULT_TZ},
        "summaries_timezone": stz,
        "summaries_timezone_mismatch": stz != tz.name(),
        "chat_model": {"value": e.ollama.chat_model, "config": cfg.ollama.chat_model, "options": ["qwen3.5:4b", "qwen3.5:9b"]},
        "embed": {"model": e.ollama.embed_model, "dimensions": e.ollama.embed_dimensions, "config_dimensions": cfg.ollama.embed_dimensions, "tag": e.embed_model_tag()},
        "cloud": {"enabled": e.cloud.enabled, "default_provider": e.cloud.default_provider, "providers": providers},
    }))
}

/// The timezone change needs an explicit "rebuild summaries" confirmation.
/// Answered with HTTP 409 (a conflict with existing summaries), not 400, so
/// clients can tell it apart from invalid input.
#[derive(Debug)]
pub struct NeedsRebuild {
    pub target: String,
    pub planned: String,
    pub day_groups_changed: usize,
}
impl std::fmt::Display for NeedsRebuild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Changing the timezone to {} would make the existing day/week/month summaries (planned in {}) use different day boundaries. Confirm \"rebuild summaries\" to re-plan them, or keep {}.",
            self.target, self.planned, self.planned
        )
    }
}
impl std::error::Error for NeedsRebuild {}

#[derive(Debug, Default, serde::Deserialize)]
pub struct SettingsPatch {
    pub timezone: Option<String>,
    /// When changing the timezone would invalidate summaries, rebuild them
    /// for the new boundaries (requires this flag).
    #[serde(default)]
    pub rebuild_summaries: bool,
    pub chat_model: Option<String>,
    /// A number, "native", or "" to go back to config.toml.
    pub embed_dimensions: Option<String>,
    pub cloud_default_provider: Option<String>,
    pub cloud_models: Option<std::collections::BTreeMap<String, String>>,
}

pub fn apply(cfg: &Config, c: &mut Connection, p: &SettingsPatch) -> Result<Value> {
    // Validate everything first so a rejected patch changes nothing.
    let new_tz = match p.timezone.as_deref().map(str::trim) {
        None => None,
        Some("") => Some(None),
        Some(s) => Some(Some(TzSpec::parse(s).ok_or_else(|| anyhow!("Unknown timezone {s:?}. Use an IANA name such as America/Chicago."))?)),
    };
    if let Some(m) = &p.chat_model {
        if !m.trim().is_empty() && !valid_model_id(m.trim()) {
            anyhow::bail!("Invalid chat model id");
        }
    }
    if let Some(d) = &p.embed_dimensions {
        let d = d.trim();
        if !(d.is_empty() || d == "native" || d.parse::<usize>().map(|n| (64..=8192).contains(&n)).unwrap_or(false)) {
            anyhow::bail!("Embedding dimensions must be a number between 64 and 8192, \"native\", or empty for the config default");
        }
    }
    if let Some(dp) = &p.cloud_default_provider {
        if !cfg.cloud.providers.contains_key(dp) {
            anyhow::bail!("Unknown cloud provider {dp:?}");
        }
    }
    if let Some(ms) = &p.cloud_models {
        for (n, m) in ms {
            if !cfg.cloud.providers.contains_key(n) {
                anyhow::bail!("Unknown cloud provider {n:?}");
            }
            if !m.trim().is_empty() && !valid_model_id(m.trim()) {
                anyhow::bail!("Invalid model id for {n}");
            }
        }
    }

    let mut tz_report = Value::Null;
    if let Some(t) = new_tz {
        let target = t.unwrap_or_else(|| default_tz_without_override(cfg, c));
        let planned = summaries_tz(cfg, c);
        let has_jobs: i64 = c.query_row("SELECT COUNT(*) FROM summary_jobs", [], |r| r.get(0))?;
        let (days_changed, _) = if target.name() != planned { tz_diff(c, TzSpec::parse(&planned).unwrap_or_else(|| TzSpec::Named(chrono_tz::America::Chicago)), target)? } else { (0, 0) };
        if target.name() != planned && has_jobs > 0 && days_changed > 0 && !p.rebuild_summaries {
            return Err(NeedsRebuild { target: target.name(), planned, day_groups_changed: days_changed }.into());
        }
        match t {
            Some(t) => crate::db::meta_set(c, crate::tz::META_KEY, &t.name())?,
            None => meta_del(c, crate::tz::META_KEY)?,
        }
        if target.name() != planned && (days_changed > 0 || has_jobs == 0) {
            let (j, s, f) = replan_summaries(cfg, c, target)?;
            tz_report = json!({"rebuilt": true, "jobs_changed": j, "summaries_removed": s, "files_removed": f});
        } else {
            record_summaries_tz(c, target)?;
        }
    }
    if let Some(m) = &p.chat_model {
        if m.trim().is_empty() {
            meta_del(c, CHAT_MODEL)?;
        } else {
            crate::db::meta_set(c, CHAT_MODEL, m.trim())?;
        }
    }
    if let Some(d) = &p.embed_dimensions {
        if d.trim().is_empty() {
            meta_del(c, EMBED_DIMS)?;
        } else {
            crate::db::meta_set(c, EMBED_DIMS, d.trim())?;
        }
    }
    if let Some(dp) = &p.cloud_default_provider {
        crate::db::meta_set(c, CLOUD_DEFAULT, dp)?;
    }
    if let Some(ms) = &p.cloud_models {
        for (n, m) in ms {
            let k = format!("{CLOUD_MODEL_PREFIX}{n}");
            if m.trim().is_empty() {
                meta_del(c, &k)?;
            } else {
                crate::db::meta_set(c, &k, m.trim())?;
            }
        }
    }
    let mut v = view(cfg, c)?;
    v["timezone_change"] = tz_report;
    Ok(v)
}
