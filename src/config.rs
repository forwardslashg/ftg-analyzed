//! Configuration. Loaded from `config.toml` (tracked defaults are in
//! `config.example.toml`) and then `config.local.toml` (git-ignored, the only
//! file that may hold API keys). Environment variables override API keys.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::llm::secret::Secret;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub data_dir: PathBuf,
    pub server: ServerCfg,
    pub qdrant: QdrantCfg,
    pub ollama: OllamaCfg,
    pub embedding: EmbeddingCfg,
    pub summarizer: SummarizerCfg,
    pub cloud: CloudCfg,
    pub media: MediaCfg,
    pub ask: AskCfg,
    /// IANA timezone for day buckets, heatmaps and day/week/month summaries
    /// (default "America/Chicago"; can be changed in Settings).
    pub timezone: Option<String>,
    /// Legacy fixed offset (minutes east of UTC). Used only if `timezone` is
    /// unset and there is no Settings override.
    pub tz_offset_minutes: Option<i32>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ServerCfg {
    pub bind: String,
    pub frontend_dir: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct QdrantCfg {
    pub url: String,
    /// The model name is appended, so switching embedding models never mixes
    /// vectors of different spaces in one collection.
    pub collection_prefix: String,
    /// API key for Qdrant (`QDRANT__SERVICE__API_KEY`). Env QDRANT_API_KEY wins.
    pub api_key: Option<Secret>,
    pub allow_remote: bool,
    /// Tests only: ignore the QDRANT_API_KEY environment variable.
    #[serde(skip)]
    pub ignore_env_api_key: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct OllamaCfg {
    pub url: String,
    /// PROVISIONAL default; Beatrice's picks go here.
    pub chat_model: String,
    /// PROVISIONAL default; Beatrice's picks go here.
    pub embed_model: String,
    /// Matryoshka truncation (EmbeddingGemma 2 supports 768/512/256/128).
    /// None = the model's native size.
    pub embed_dimensions: Option<usize>,
    pub num_ctx: u32,
    /// Send `"think": false` so thinking-capable models answer directly.
    pub think: bool,
    /// Ollama must be on loopback unless this is set: a remote Ollama means
    /// chat text leaves the machine.
    pub allow_remote: bool,
    pub keep_alive: String,
    pub temperature: f32,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct EmbeddingCfg {
    pub batch_size: usize,
    /// Window chunking: consecutive messages in one channel are grouped until
    /// one of these limits is hit. Windows overlap by `window_overlap`.
    pub window_max_chars: usize,
    pub window_max_messages: usize,
    pub window_gap_secs: i64,
    pub window_overlap: usize,
    /// Characters of a reply's parent prepended when it is outside the window.
    pub reply_parent_chars: usize,
    /// Hard cap on one chunk's text at chunking time.
    pub max_text_chars: usize,
    /// Hard cap on the characters of one input sent to /api/embed (after the
    /// chunk is built; the stored chunk text is untouched). Env:
    /// DA_EMBED_MAX_CHARS.
    pub max_input_chars: usize,
    /// The embedding model's context window in tokens. Every input is cut so
    /// its *estimated* token count (no tokenizer is available locally, so a
    /// conservative per-character estimate) stays under 85% of this. Env:
    /// DA_EMBED_CONTEXT_TOKENS.
    pub context_tokens: usize,
    /// After a bulk load, how long `embed` waits for Qdrant to finish
    /// building the index before it exits (indexing continues in Qdrant
    /// either way; search works meanwhile). Env: DA_EMBED_INDEX_WAIT_SECS.
    pub index_wait_secs: u64,
    /// Prefixes some embedding models expect (nomic-embed-text does).
    pub doc_prefix: String,
    pub query_prefix: String,
    /// Pause between batches, to leave the GPU some air.
    pub batch_delay_ms: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SummarizerCfg {
    /// Start the worker inside `serve`.
    pub autostart: bool,
    pub concurrency: usize,
    pub delay_ms: u64,
    pub max_input_chars: usize,
    pub max_attempts: i64,
    /// Defaults to ollama.chat_model.
    pub model: Option<String>,
    pub yield_to_embedding: bool,
    /// New sessions start after this much quiet (seconds).
    pub session_gap_secs: i64,
    /// Small sessions are batched into one request until it holds this many chars.
    pub batch_min_chars: usize,
    /// A day with at most this many messages and fewer than `trivial_max_chars`
    /// characters in total is summarized without the model.
    pub trivial_max_messages: usize,
    pub trivial_max_chars: usize,
    /// Cap on generated tokens per call.
    pub max_output_tokens: i64,
    /// Summarize opted-in chats with the cloud provider. OFF by default and
    /// only effective when cloud.enabled is on AND the chat is opted in.
    pub use_cloud: bool,
    /// Loop escalation (Ollama 500 "prediction aborted, token repeat limit
    /// reached"): from the 2nd attempt after such an error, repeat_penalty.
    pub loop_repeat_penalty: f32,
    /// Temperature added from the 2nd attempt after a repeat-limit error.
    pub loop_temperature_boost: f32,
    /// Temperature is never raised above this.
    pub loop_temperature_max: f32,
    /// num_predict used from the 2nd attempt after a repeat-limit error
    /// (sized for the structured JSON summary).
    pub loop_num_predict: i64,
    /// From the 3rd attempt after a repeat-limit error, this job's
    /// max_input_chars is divided by this (2 = halved), so big days are split
    /// into smaller pieces that are summarized and then merged.
    pub loop_split_divisor: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CloudCfg {
    /// Master switch. OFF by default. Even when on, every chat must be opted
    /// in individually and every request must carry an explicit confirmation.
    pub enabled: bool,
    /// Provider used when the UI/API does not name one. Featherless AI by
    /// default (Slash's choice). Selecting it changes nothing about privacy:
    /// the gate still needs `enabled`, a key, a per-chat opt-in and a confirm
    /// on every request.
    pub default_provider: String,
    pub providers: BTreeMap<String, ProviderCfg>,
    /// Only honoured from config.local.toml (git-ignored).
    #[serde(skip_serializing)]
    pub keys: BTreeMap<String, Secret>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ProviderCfg {
    pub kind: String,
    pub base_url: String,
    pub model: String,
    pub api_key_env: String,
}

/// Ask (Q&A). Fast mode = one hybrid retrieval answered by the chat model.
/// Smart mode = an agent loop (search, summaries, stats, context) with a
/// bigger thinking model.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AskCfg {
    /// Local model for Smart mode. qwen3.5:9b (Q4_K_M) needs ~6.6 GB of
    /// weights + KV cache, so on an 8 GB GPU the chat model is unloaded first.
    pub smart_model: String,
    /// Context for Smart mode; 8192 keeps the 9b inside 8 GB. Env DA_SMART_NUM_CTX.
    pub smart_num_ctx: u32,
    pub smart_think: bool,
    /// Tool steps before Smart mode must answer.
    pub smart_max_steps: usize,
    /// Unload the chat/summary model (keep_alive 0) before a local Smart run.
    pub unload_chat_model_for_smart: bool,
    /// Stop the summarizer's requests while a local Smart run uses the GPU.
    pub pause_summarizer_for_smart: bool,
    /// Sources retrieved in Fast mode.
    pub fast_k: usize,
}
impl Default for AskCfg {
    fn default() -> Self {
        Self {
            smart_model: "qwen3.5:9b".into(),
            smart_num_ctx: 8192,
            smart_think: true,
            smart_max_steps: 8,
            unload_chat_model_for_smart: true,
            pause_summarizer_for_smart: true,
            fast_k: 10,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct MediaCfg {
    /// Load avatars/attachments from cdn.discordapp.com etc. Off by default:
    /// fetching them tells Discord's CDN what you are looking at.
    pub load_remote: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("data"),
            server: ServerCfg::default(),
            qdrant: QdrantCfg::default(),
            ollama: OllamaCfg::default(),
            embedding: EmbeddingCfg::default(),
            summarizer: SummarizerCfg::default(),
            cloud: CloudCfg::default(),
            media: MediaCfg::default(),
            ask: AskCfg::default(),
            timezone: None,
            tz_offset_minutes: None,
        }
    }
}
impl Default for ServerCfg {
    fn default() -> Self {
        Self { bind: "127.0.0.1:8484".into(), frontend_dir: PathBuf::from("frontend/dist") }
    }
}
impl Default for QdrantCfg {
    fn default() -> Self {
        Self { url: "http://127.0.0.1:6333".into(), collection_prefix: "da".into(), api_key: None, allow_remote: false, ignore_env_api_key: false }
    }
}
impl Default for OllamaCfg {
    fn default() -> Self {
        Self {
            url: "http://127.0.0.1:11434".into(),
            // Beatrice's picks (Dec 2026). Alternates: qwen3.5:9b / qwen3-embedding:0.6b.
            chat_model: "qwen3.5:4b".into(),
            embed_model: "embeddinggemma-2:270m".into(),
            embed_dimensions: Some(768),
            num_ctx: 16384,
            think: false,
            allow_remote: false,
            keep_alive: "10m".into(),
            temperature: 0.2,
            timeout_secs: 600,
        }
    }
}
impl Default for EmbeddingCfg {
    fn default() -> Self {
        Self {
            batch_size: 128,
            window_max_chars: 1600, // ~400 tokens
            window_max_messages: 10,
            window_gap_secs: 1800,
            window_overlap: 2,
            reply_parent_chars: 200,
            max_text_chars: 6000,
            max_input_chars: 4000,
            context_tokens: 2048,
            index_wait_secs: 60,
            // EmbeddingGemma 2 task prefixes.
            doc_prefix: "title: none | text: ".into(),
            query_prefix: "task: search result | query: ".into(),
            batch_delay_ms: 0,
        }
    }
}
impl Default for SummarizerCfg {
    fn default() -> Self {
        Self {
            autostart: true,
            concurrency: 2,
            delay_ms: 0,
            max_input_chars: 12000,
            max_attempts: 3,
            model: None,
            yield_to_embedding: true,
            session_gap_secs: 1800,
            batch_min_chars: 1500,
            trivial_max_messages: 3,
            trivial_max_chars: 40,
            max_output_tokens: 900,
            use_cloud: false,
            loop_repeat_penalty: 1.2,
            loop_temperature_boost: 0.2,
            loop_temperature_max: 0.8,
            loop_num_predict: 900,
            loop_split_divisor: 2,
        }
    }
}
impl Default for CloudCfg {
    fn default() -> Self {
        let mut providers = BTreeMap::new();
        let p = |kind: &str, base: &str, model: &str, env: &str| ProviderCfg {
            kind: kind.into(),
            base_url: base.into(),
            model: model.into(),
            api_key_env: env.into(),
        };
        // Featherless AI: OpenAI-compatible (docs: featherless.ai/docs/api-reference).
        // The model is a placeholder; pick any model in Settings (catalog from /v1/models).
        providers.insert("featherless".into(), p("openai", "https://api.featherless.ai/v1", "Qwen/Qwen3-8B", "FEATHERLESS_API_KEY"));
        providers.insert("openai".into(), p("openai", "https://api.openai.com/v1", "gpt-4o-mini", "OPENAI_API_KEY"));
        providers.insert("anthropic".into(), p("anthropic", "https://api.anthropic.com/v1", "claude-3-5-haiku-latest", "ANTHROPIC_API_KEY"));
        providers.insert("gemini".into(), p("gemini", "https://generativelanguage.googleapis.com/v1beta", "gemini-2.0-flash", "GEMINI_API_KEY"));
        providers.insert("xai".into(), p("openai", "https://api.x.ai/v1", "grok-3-mini", "XAI_API_KEY"));
        providers.insert("openrouter".into(), p("openai", "https://openrouter.ai/api/v1", "openai/gpt-4o-mini", "OPENROUTER_API_KEY"));
        Self { enabled: false, default_provider: "featherless".into(), providers, keys: BTreeMap::new() }
    }
}
impl Default for ProviderCfg {
    fn default() -> Self {
        Self { kind: "openai".into(), base_url: String::new(), model: String::new(), api_key_env: String::new() }
    }
}
impl Default for MediaCfg {
    fn default() -> Self {
        Self { load_remote: false }
    }
}

/// config.local.toml may hold keys: refuse to read it if others can.
#[cfg(unix)]
fn check_private(p: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(p)?.permissions().mode();
    if mode & 0o077 != 0 {
        anyhow::bail!("{} is readable by other users (mode {:o}); run: chmod 600 {}", p.display(), mode & 0o777, p.display());
    }
    Ok(())
}
#[cfg(not(unix))]
fn check_private(_p: &Path) -> Result<()> {
    Ok(())
}

fn merge(base: &mut toml::Value, over: toml::Value) {
    match (base, over) {
        (toml::Value::Table(b), toml::Value::Table(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(bv) => merge(bv, v),
                    None => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (b, o) => *b = o,
    }
}

impl Config {
    /// Load `path` (if it exists) and the sibling `config.local.toml`.
    pub fn load(path: Option<&Path>) -> Result<Config> {
        let main = path.map(PathBuf::from).unwrap_or_else(|| PathBuf::from("config.toml"));
        let mut value = toml::Value::Table(Default::default());
        if main.exists() {
            let text = std::fs::read_to_string(&main).with_context(|| format!("reading {}", main.display()))?;
            let v: toml::Value = toml::from_str(&text).with_context(|| format!("parsing {}", main.display()))?;
            if v.get("cloud").and_then(|c| c.get("keys")).is_some() {
                anyhow::bail!(
                    "{} contains [cloud.keys]. API keys may only live in config.local.toml (git-ignored) or env vars.",
                    main.display()
                );
            }
            if let Some(provs) = v.get("cloud").and_then(|c| c.get("providers")).and_then(|p| p.as_table()) {
                for (name, pv) in provs {
                    if pv.get("api_key").is_some() || pv.get("key").is_some() {
                        anyhow::bail!(
                            "{}: [cloud.providers.{name}] contains an API key. Put keys under [cloud.keys] in config.local.toml (chmod 600) or use env vars.",
                            main.display()
                        );
                    }
                }
            }
            if v.get("qdrant").and_then(|c| c.get("api_key")).is_some() {
                anyhow::bail!("{}: qdrant.api_key may only be set in config.local.toml or QDRANT_API_KEY", main.display());
            }
            merge(&mut value, v);
        }
        let local = main.with_file_name("config.local.toml");
        if local.exists() {
            check_private(&local)?;
            let text = std::fs::read_to_string(&local).with_context(|| format!("reading {}", local.display()))?;
            // Never include the file text in the error: it may contain keys.
            let v: toml::Value = toml::from_str(&text)
                .map_err(|_| anyhow::anyhow!("could not parse {} (contents not shown, it may hold keys)", local.display()))?;
            merge(&mut value, v);
        }
        let mut cfg: Config = value.try_into().context("invalid configuration")?;
        // Env overrides (used by run.sh, e.g. mock mode).
        if let Ok(v) = std::env::var("DA_OLLAMA_URL") { cfg.ollama.url = v; }
        if let Ok(v) = std::env::var("DA_QDRANT_URL") { cfg.qdrant.url = v; }
        if let Ok(v) = std::env::var("DA_DATA_DIR") { cfg.data_dir = v.into(); }
        if let Ok(v) = std::env::var("DA_BIND") { cfg.server.bind = v; }
        if let Some(n) = std::env::var("DA_EMBED_MAX_CHARS").ok().and_then(|v| v.trim().parse::<usize>().ok()) { cfg.embedding.max_input_chars = n.max(16); }
        if let Ok(m) = std::env::var("DA_SMART_MODEL") { if !m.trim().is_empty() { cfg.ask.smart_model = m.trim().to_string(); } }
        if let Some(n) = std::env::var("DA_SMART_NUM_CTX").ok().and_then(|v| v.trim().parse::<u32>().ok()) { cfg.ask.smart_num_ctx = n; }
        if let Some(n) = std::env::var("DA_SUMMARIZER_CONCURRENCY").ok().and_then(|v| v.trim().parse::<usize>().ok()) { cfg.summarizer.concurrency = n; }
        if let Some(n) = std::env::var("DA_EMBED_INDEX_WAIT_SECS").ok().and_then(|v| v.trim().parse::<u64>().ok()) { cfg.embedding.index_wait_secs = n; }
        if let Some(n) = std::env::var("DA_EMBED_CONTEXT_TOKENS").ok().and_then(|v| v.trim().parse::<usize>().ok()) { cfg.embedding.context_tokens = n.max(16); }
        Ok(cfg)
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("analyzer.sqlite")
    }
    pub fn summaries_dir(&self) -> PathBuf {
        self.data_dir.join("summaries")
    }
    pub fn summarizer_model(&self) -> String {
        self.summarizer.model.clone().unwrap_or_else(|| self.ollama.chat_model.clone())
    }
    /// Collection for `kind` ("messages" or "windows"). The model name and
    /// dimension are part of the name, so a query is always embedded with the
    /// same model as the index it searches.
    pub fn collection(&self, kind: &str) -> String {
        let m: String = self
            .ollama
            .embed_model
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let d = self.ollama.embed_dimensions.map(|d| format!("_d{d}")).unwrap_or_default();
        format!("{}_{}{}_{}", self.qdrant.collection_prefix, m, d, kind)
    }
    pub fn collection_name(&self) -> String {
        self.collection("windows")
    }
    pub fn embed_model_tag(&self) -> String {
        match self.ollama.embed_dimensions {
            Some(d) => format!("{}@{d}", self.ollama.embed_model),
            None => self.ollama.embed_model.clone(),
        }
    }
    pub fn qdrant_key(&self) -> Option<Secret> {
        if !self.qdrant.ignore_env_api_key {
            if let Ok(v) = std::env::var("QDRANT_API_KEY") {
                if !v.trim().is_empty() {
                    return Some(Secret::new(v.trim().to_string()));
                }
            }
        }
        self.qdrant.api_key.clone()
    }

    /// Resolve a provider key: env var first, then config.local.toml.
    pub fn provider_key(&self, name: &str) -> Option<Secret> {
        let p = self.cloud.providers.get(name)?;
        if !p.api_key_env.is_empty() {
            if let Ok(v) = std::env::var(&p.api_key_env) {
                if !v.trim().is_empty() {
                    return Some(Secret::new(v.trim().to_string()));
                }
            }
        }
        self.cloud.keys.get(name).cloned().filter(|s| !s.expose().is_empty())
    }

    /// Every key currently resolvable, for error redaction.
    pub fn all_keys(&self) -> Vec<Secret> {
        self.cloud.providers.keys().filter_map(|n| self.provider_key(n)).collect()
    }
}

/// True when `url`'s host is 127.0.0.0/8, ::1 or localhost.
/// True only for http(s) URLs whose host is loopback (localhost, 127.0.0.0/8,
/// ::1). Parsed with the `url` crate, so tricks like userinfo
/// (`http://localhost:80@172.30.0.2/`) are seen for what they are; any URL
/// carrying a username or password is rejected outright.
pub fn is_loopback_url(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url.trim()) else { return false };
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    if !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    match u.host() {
        Some(url::Host::Domain(d)) => d.trim_end_matches('.').eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback() || ip.to_ipv4_mapped().map(|v| v.is_loopback()).unwrap_or(false),
        None => false,
    }
}

/// Existing installs keep the `config.toml` that an older setup.sh copied,
/// with the old summarizer defaults (`concurrency = 1`, `delay_ms = 3000`),
/// which override the new ones and keep the summarizer slow. Warn, and never
/// rewrite the user's file.
pub fn old_summarizer_defaults_warning(cfg: &Config, path: Option<&std::path::Path>) -> Option<String> {
    let s = &cfg.summarizer;
    let mut notes = vec![];
    if s.concurrency <= 1 && s.delay_ms >= 3000 {
        notes.push(format!(
            "note: [summarizer] uses the old defaults (concurrency = {}, delay_ms = {}). For faster summaries set concurrency = 2 and delay_ms = 0 in config.toml (see config.example.toml); this file is not changed automatically.",
            s.concurrency, s.delay_ms
        ));
    }
    let main = path.map(std::path::PathBuf::from).unwrap_or_else(|| std::path::PathBuf::from("config.toml"));
    // A missing file is a fresh install with the new defaults: no warning.
    let has_ask = std::fs::read_to_string(&main).map(|t| t.lines().any(|l| l.trim_start().starts_with("[ask]"))).unwrap_or(true);
    if !has_ask {
        notes.push("note: config.toml has no [ask] section, so Ask uses the built-in defaults (see the [ask] section in config.example.toml); this file is not changed automatically.".into());
    }
    if notes.is_empty() { None } else { Some(notes.join("\n")) }
}
