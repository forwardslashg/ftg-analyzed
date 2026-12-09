//! LLM providers: local Ollama plus opt-in cloud providers behind one enum.

pub mod catalog;
pub mod cloud;
pub mod ollama;
pub mod secret;

use serde::{Deserialize, Serialize};

use crate::config::Config;
use secret::{redact, Secret};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMsg {
    pub role: String,
    pub content: String,
}
impl ChatMsg {
    pub fn system(s: impl Into<String>) -> Self {
        Self { role: "system".into(), content: s.into() }
    }
    pub fn user(s: impl Into<String>) -> Self {
        Self { role: "user".into(), content: s.into() }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("cloud AI is disabled (set cloud.enabled = true in config.local.toml to allow it)")]
    CloudDisabled,
    #[error("chat {0} has not been opted in to cloud AI")]
    NotOptedIn(String),
    #[error("cloud request needs explicit confirmation (confirm_cloud=true) for every request")]
    NotConfirmed,
    #[error("unknown provider {0}")]
    UnknownProvider(String),
    #[error("no API key configured for {0}")]
    NoKey(String),
    #[error("{0}")]
    Request(String),
    #[error("cancelled")]
    Cancelled,
}

#[derive(Clone, Debug)]
pub enum Provider {
    Ollama(ollama::Ollama),
    Cloud(cloud::CloudProvider),
}

impl Provider {
    pub fn is_local(&self) -> bool {
        matches!(self, Provider::Ollama(_))
    }
    pub fn label(&self) -> String {
        match self {
            Provider::Ollama(o) => format!("local:{}", o.chat_model),
            Provider::Cloud(c) => format!("cloud:{}:{}", c.name, c.model),
        }
    }
    /// Structured / optioned chat. Cloud providers get the same messages
    /// (the schema is also spelled out in the prompt) and ignore the options.
    pub async fn chat_with(&self, msgs: &[ChatMsg], o: &ollama::ChatOpts) -> Result<ollama::ChatOut, LlmError> {
        match self {
            Provider::Ollama(x) => x.chat_with(msgs, o).await,
            Provider::Cloud(c) => Ok(ollama::ChatOut { content: c.chat(msgs).await?, thinking: String::new() }),
        }
    }
    /// Streamed chat; cloud replies arrive as one piece.
    pub async fn chat_stream(&self, msgs: &[ChatMsg], o: &ollama::ChatOpts, on: &mut (dyn FnMut(ollama::StreamEv<'_>) + Send)) -> Result<ollama::ChatOut, LlmError> {
        match self {
            Provider::Ollama(x) => x.chat_stream(msgs, o, on).await,
            Provider::Cloud(c) => {
                let t = c.chat(msgs).await?;
                on(ollama::StreamEv::Content(&t));
                Ok(ollama::ChatOut { content: t, thinking: String::new() })
            }
        }
    }
    pub async fn chat(&self, msgs: &[ChatMsg]) -> Result<String, LlmError> {
        match self {
            Provider::Ollama(o) => o.chat(msgs, None).await,
            Provider::Cloud(c) => c.chat(msgs).await,
        }
    }
}

/// Which provider a request asked for: "local" (default) or "cloud:<name>".
pub fn resolve_provider(cfg: &Config, which: Option<&str>) -> Result<Provider, LlmError> {
    let which = which.unwrap_or("local");
    if which == "local" || which.is_empty() {
        return Ok(Provider::Ollama(ollama::Ollama::from_config(cfg)));
    }
    // "cloud" = the default cloud provider (Featherless AI).
    let bare_cloud;
    let which = if which == "cloud" {
        bare_cloud = format!("cloud:{}", cfg.cloud.default_provider);
        bare_cloud.as_str()
    } else {
        which
    };
    let Some(name) = which.strip_prefix("cloud:") else {
        return Err(LlmError::UnknownProvider(which.to_string()));
    };
    // "cloud" or "cloud:" = the default cloud provider (Featherless AI).
    let name = if name.is_empty() { cfg.cloud.default_provider.as_str() } else { name };
    if !cfg.cloud.enabled {
        return Err(LlmError::CloudDisabled);
    }
    let p = cfg.cloud.providers.get(name).ok_or_else(|| LlmError::UnknownProvider(name.to_string()))?;
    let key = cfg.provider_key(name).ok_or_else(|| LlmError::NoKey(name.to_string()))?;
    Ok(Provider::Cloud(cloud::CloudProvider {
        name: name.to_string(),
        kind: p.kind.clone(),
        base_url: p.base_url.trim_end_matches('/').to_string(),
        model: p.model.clone(),
        key,
        all_keys: cfg.all_keys(),
        client: local_http_client(std::time::Duration::from_secs(180)),
    }))
}

pub fn redact_err(e: impl std::fmt::Display, keys: &[Secret]) -> LlmError {
    LlmError::Request(redact(&e.to_string(), keys))
}

/// HTTP client for every outbound call (Qdrant, Ollama, cloud providers).
/// Redirects are never followed: reqwest strips `Authorization` on a
/// cross-host redirect but not custom headers such as `api-key`,
/// `x-api-key` or `x-goog-api-key`, so a redirect could carry a key (or
/// request) to another host. Proxies from the environment are ignored too.
pub fn local_http_client(timeout: std::time::Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .expect("http client")
}
