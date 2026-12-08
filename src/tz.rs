//! Timezone for day/week/month boundaries (stats and summaries).
//!
//! Default: America/Chicago (Slash's choice), with daylight saving handled by
//! the IANA database (chrono-tz). A fixed `tz_offset_minutes` in config.toml
//! still works for people who want a constant offset. The UI can override the
//! timezone; the override is stored in SQLite `meta` (`settings.timezone`).

use chrono::{DateTime, NaiveDate, Offset, TimeZone, Utc};
use rusqlite::{functions::FunctionFlags, Connection};

use crate::config::Config;

pub const DEFAULT_TZ: &str = "America/Chicago";
pub const META_KEY: &str = "settings.timezone";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TzSpec {
    Named(chrono_tz::Tz),
    Fixed(i64),
}

impl TzSpec {
    pub fn parse(s: &str) -> Option<TzSpec> {
        let s = s.trim();
        if let Ok(t) = s.parse::<chrono_tz::Tz>() {
            return Some(TzSpec::Named(t));
        }
        // Fixed offsets as produced by `name()`: UTC+05:30, UTC-06:00, UTC.
        let rest = s.strip_prefix("UTC")?;
        if rest.is_empty() {
            return Some(TzSpec::Fixed(0));
        }
        let sign = match rest.as_bytes()[0] {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let (h, m) = rest[1..].split_once(':')?;
        let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
        if h > 14 || m > 59 {
            return None;
        }
        Some(TzSpec::Fixed(sign * (h * 3600 + m * 60)))
    }

    pub fn name(&self) -> String {
        match self {
            TzSpec::Named(t) => t.name().to_string(),
            TzSpec::Fixed(o) => format!("UTC{:+03}:{:02}", o / 3600, (o.abs() % 3600) / 60),
        }
    }

    /// Offset east of UTC, in seconds, at the given instant.
    pub fn offset_at(&self, utc_ms: i64) -> i64 {
        match self {
            TzSpec::Fixed(o) => *o,
            TzSpec::Named(tz) => {
                let dt: DateTime<Utc> = DateTime::from_timestamp_millis(utc_ms).unwrap_or_default();
                tz.offset_from_utc_datetime(&dt.naive_utc()).fix().local_minus_utc() as i64
            }
        }
    }

    /// Local calendar date of an instant.
    pub fn local_date(&self, utc_ms: i64) -> NaiveDate {
        let shifted = utc_ms + self.offset_at(utc_ms) * 1000;
        DateTime::from_timestamp_millis(shifted).unwrap_or_default().date_naive()
    }

    /// UTC instant of local midnight at the start of `d`. Around DST changes
    /// midnight can be skipped or repeated; take the earliest valid instant.
    pub fn midnight_ms(&self, d: NaiveDate) -> i64 {
        let naive = d.and_hms_opt(0, 0, 0).unwrap();
        match self {
            TzSpec::Fixed(o) => Utc.from_utc_datetime(&naive).timestamp_millis() - o * 1000,
            TzSpec::Named(tz) => match tz.from_local_datetime(&naive) {
                chrono::LocalResult::Single(t) => t.timestamp_millis(),
                chrono::LocalResult::Ambiguous(a, b) => a.min(b).timestamp_millis(),
                chrono::LocalResult::None => {
                    // Skipped hour: step forward to the next valid local time.
                    let mut n = naive;
                    for _ in 0..8 {
                        n += chrono::Duration::minutes(30);
                        if let Some(t) = tz.from_local_datetime(&n).earliest() {
                            return t.timestamp_millis();
                        }
                    }
                    Utc.from_utc_datetime(&naive).timestamp_millis()
                }
            },
        }
    }

    /// Register `da_local(ts_ms)` -> local wall-clock seconds (for SQLite
    /// date()/strftime()).
    pub fn register(&self, c: &Connection) -> rusqlite::Result<()> {
        let tz = *self;
        c.create_scalar_function("da_local", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, move |ctx| {
            let ms: i64 = ctx.get(0)?;
            Ok(ms / 1000 + tz.offset_at(ms))
        })
    }
}

/// Effective timezone: UI override (meta) > config `timezone` > legacy
/// `tz_offset_minutes` > America/Chicago.
pub fn effective(cfg: &Config, c: &Connection) -> TzSpec {
    if let Ok(Some(v)) = crate::db::meta_get(c, META_KEY) {
        if let Some(t) = TzSpec::parse(&v) {
            return t;
        }
    }
    if let Some(t) = cfg.timezone.as_deref().and_then(TzSpec::parse) {
        return t;
    }
    if let Some(m) = cfg.tz_offset_minutes {
        return TzSpec::Fixed(m as i64 * 60);
    }
    TzSpec::Named(chrono_tz::America::Chicago)
}

pub fn effective_db(cfg: &Config, db: &crate::db::Db) -> TzSpec {
    match db.conn() {
        Ok(c) => effective(cfg, &c),
        Err(_) => TzSpec::Named(chrono_tz::America::Chicago),
    }
}
