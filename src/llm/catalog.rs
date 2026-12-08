//! Cloud model catalogs (Featherless AI `GET /v1/models`).
//!
//! Listing models is a network call to a cloud service, but it sends no chat
//! text. Still, it only happens when the cloud is enabled *and* the UI asks
//! for it (Settings → "Load model list" / search). Results are cached on disk
//! (`data/cache/models-<provider>.json`, mode 600) for 24 h.
//!
//! Featherless: no query = the 50 most trending models; `all=true` = every
//! active model; `q=` searches the whole catalogue. Paging: `page`,
//! `per_page` (max 1000). Any model id works for completions, listed or not,
//! so the UI always offers a manual model-id field.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;
use crate::llm::{local_http_client, secret::redact, LlmError};

const TTL_MS: i64 = 24 * 3600 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogModel {
    pub id: String,
    pub name: Option<String>,
    pub context_length: Option<i64>,
    pub model_class: Option<String>,
    pub available_on_current_plan: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Catalog {
    pub provider: String,
    pub fetched_at: i64,
    pub models: Vec<CatalogModel>,
}

fn cache_path(cfg: &Config, provider: &str) -> PathBuf {
    let safe: String = provider.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    cfg.data_dir.join("cache").join(format!("models-{safe}.json"))
}

pub fn read_cache(cfg: &Config, provider: &str) -> Option<Catalog> {
    let s = std::fs::read_to_string(cache_path(cfg, provider)).ok()?;
    serde_json::from_str(&s).ok()
}

/// Atomic, private write: a fresh temp file created with `create_new` (so an
/// existing file or symlink at the temp name is never opened or followed) and
/// mode 600 from the start, then renamed over the cache path (rename replaces
/// a symlink at the destination instead of writing through it).
fn write_cache(cfg: &Config, cat: &Catalog) {
    use std::io::Write;
    let p = cache_path(cfg, &cat.provider);
    let Some(dir) = p.parent() else { return };
    let _ = crate::db::make_private_dir(dir);
    let Ok(s) = serde_json::to_string(cat) else { return };
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = dir.join(format!(".models-{}-{}-{nonce}.tmp", std::process::id(), cat.provider.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let Ok(mut f) = opts.open(&tmp) else { return };
    if f.write_all(s.as_bytes()).and_then(|_| f.sync_all()).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    drop(f);
    if std::fs::rename(&tmp, &p).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn parse_models(v: &Value) -> Vec<CatalogModel> {
    v.get("data")
        .and_then(|d| d.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(|x| x.as_str())?.to_string();
                    Some(CatalogModel {
                        id,
                        name: m.get("name").and_then(|x| x.as_str()).map(String::from),
                        context_length: m.get("context_length").and_then(|x| x.as_i64()),
                        model_class: m.get("model_class").and_then(|x| x.as_str()).map(String::from),
                        available_on_current_plan: m.get("available_on_current_plan").and_then(|x| x.as_bool()),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Fetch the full active catalogue (paged, 1000 per page) from an
/// OpenAI-compatible `/models`.
pub async fn fetch(cfg: &Config, provider: &str) -> Result<Catalog, LlmError> {
    let p = cfg.cloud.providers.get(provider).ok_or_else(|| LlmError::UnknownProvider(provider.to_string()))?;
    let keys = cfg.all_keys();
    let key = cfg.provider_key(provider);
    let client = local_http_client(std::time::Duration::from_secs(60));
    let base = p.base_url.trim_end_matches('/');
    let mut models = Vec::new();
    for page in 1..=30 {
        let mut u = url::Url::parse(&format!("{base}/models")).map_err(|e| LlmError::Request(format!("bad provider base_url: {e}")))?;
        u.query_pairs_mut().append_pair("all", "true").append_pair("per_page", "1000").append_pair("page", &page.to_string());
        let mut req = client.get(u);
        if let Some(k) = &key {
            req = req.bearer_auth(k.expose());
        }
        let r = req.send().await.map_err(|e| LlmError::Request(format!("{provider} model list: {}", redact(&e.to_string(), &keys))))?;
        let status = r.status();
        let text = r.text().await.map_err(|e| LlmError::Request(redact(&e.to_string(), &keys)))?;
        if !status.is_success() {
            let snip: String = text.chars().take(300).collect();
            return Err(LlmError::Request(format!("{provider} model list: HTTP {status}: {}", redact(&snip, &keys))));
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| LlmError::Request(e.to_string()))?;
        let batch = parse_models(&v);
        let n = batch.len();
        models.extend(batch);
        let total_pages = v.pointer("/pagination/total_pages").and_then(|x| x.as_i64()).unwrap_or(1);
        if n == 0 || page as i64 >= total_pages {
            break;
        }
    }
    models.sort_by(|a, b| a.id.to_lowercase().cmp(&b.id.to_lowercase()));
    models.dedup_by(|a, b| a.id == b.id);
    let cat = Catalog { provider: provider.to_string(), fetched_at: crate::db::now_ms(), models };
    write_cache(cfg, &cat);
    Ok(cat)
}

pub fn stale(cat: &Catalog) -> bool {
    crate::db::now_ms() - cat.fetched_at > TTL_MS
}

/// Filter a cached catalogue locally (case-insensitive substring on id/name).
pub fn search<'a>(cat: &'a Catalog, q: &str) -> Vec<&'a CatalogModel> {
    let q = q.trim().to_lowercase();
    cat.models.iter().filter(|m| q.is_empty() || m.id.to_lowercase().contains(&q) || m.name.as_deref().map(|n| n.to_lowercase().contains(&q)).unwrap_or(false)).collect()
}

/// Remove `.models-*.tmp` files left in `data/cache` by a crash between the
/// temp write and the rename. Only regular files with that exact name shape
/// are removed (symlinks and directories are left alone).
pub fn cleanup_tmp(cfg: &Config) -> usize {
    let dir = cfg.data_dir.join("cache");
    // If data/cache itself is a symlink, don't clean inside its target.
    match std::fs::symlink_metadata(&dir) {
        Ok(md) if md.is_dir() => {}
        _ => return 0,
    }
    let Ok(rd) = std::fs::read_dir(&dir) else { return 0 };
    let mut n = 0;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !(name.starts_with(".models-") && name.ends_with(".tmp")) {
            continue;
        }
        let Ok(md) = std::fs::symlink_metadata(e.path()) else { continue };
        if !md.is_file() {
            continue;
        }
        if std::fs::remove_file(e.path()).is_ok() {
            n += 1;
        }
    }
    n
}
