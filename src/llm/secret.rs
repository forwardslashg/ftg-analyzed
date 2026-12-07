//! A string that never prints itself.

use serde::{Deserialize, Deserializer};
use std::fmt;

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: String) -> Self {
        Secret(s)
    }
    /// The only way to get at the value. Grep for `expose(` to audit uses.
    pub fn expose(&self) -> &str {
        &self.0
    }
}
impl Drop for Secret {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.0.zeroize();
    }
}
impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([REDACTED])")
    }
}
impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}
impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Secret(String::deserialize(d)?))
    }
}

/// Strip anything key-shaped from text that might be logged or returned.
pub fn redact(text: &str, keys: &[Secret]) -> String {
    let mut out = text.to_string();
    for k in keys {
        let k = k.expose();
        if k.len() >= 6 {
            out = out.replace(k, "[REDACTED]");
            // Providers sometimes echo a key truncated ("sk-abc...wxyz").
            if k.len() > 12 {
                out = out.replace(&k[..10], "[REDACTED]");
                out = out.replace(&k[k.len() - 6..], "[REDACTED]");
            }
        }
    }
    static PATTERNS: once_cell::sync::Lazy<Vec<regex::Regex>> = once_cell::sync::Lazy::new(|| {
        [
            r"sk-ant-[A-Za-z0-9_\-]{8,}",
            r"sk-or-[A-Za-z0-9_\-]{8,}",
            r"sk-[A-Za-z0-9_\-]{12,}",
            r"xai-[A-Za-z0-9_\-]{12,}",
            r"AIza[0-9A-Za-z_\-]{20,}",
            r"(?i)(bearer\s+)[A-Za-z0-9._\-]{8,}",
            r"(?i)((?:api[_-]?key|x-api-key|x-goog-api-key|key)\s*[=:]\s*)[A-Za-z0-9._\-]{8,}",
        ]
        .iter()
        .map(|p| regex::Regex::new(p).unwrap())
        .collect()
    });
    for re in PATTERNS.iter() {
        out = re
            .replace_all(&out, |c: &regex::Captures| match c.get(1) {
                Some(prefix) => format!("{}[REDACTED]", prefix.as_str()),
                None => "[REDACTED]".to_string(),
            })
            .into_owned();
    }
    out
}
