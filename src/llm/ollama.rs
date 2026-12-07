//! Ollama HTTP client (chat + batched embeddings).

use serde_json::{json, Value};

use super::{ChatMsg, LlmError};
use crate::config::Config;

#[derive(Clone, Debug)]
pub struct Ollama {
    pub url: String,
    pub chat_model: String,
    pub embed_model: String,
    pub num_ctx: u32,
    pub keep_alive: String,
    pub temperature: f32,
    client: reqwest::Client,
}

impl Ollama {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            url: cfg.ollama.url.trim_end_matches('/').to_string(),
            chat_model: cfg.ollama.chat_model.clone(),
            embed_model: cfg.ollama.embed_model.clone(),
            num_ctx: cfg.ollama.num_ctx,
            keep_alive: cfg.ollama.keep_alive.clone(),
            temperature: cfg.ollama.temperature,
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(cfg.ollama.timeout_secs))
                .build()
                .unwrap(),
        }
    }

    pub async fn chat(&self, msgs: &[ChatMsg], model: Option<&str>) -> Result<String, LlmError> {
        let body = json!({
            "model": model.unwrap_or(&self.chat_model),
            "messages": msgs,
            "stream": false,
            "keep_alive": self.keep_alive,
            "options": {"num_ctx": self.num_ctx, "temperature": self.temperature},
        });
        let r = self
            .client
            .post(format!("{}/api/chat", self.url))
            .json(&body)
            .send()
            .await
            .map_err(|e| LlmError::Request(format!("ollama unreachable: {e}")))?;
        let status = r.status();
        let v: Value = r.json().await.map_err(|e| LlmError::Request(format!("ollama bad response: {e}")))?;
        if !status.is_success() {
            return Err(LlmError::Request(format!("ollama {status}: {}", v.get("error").and_then(|e| e.as_str()).unwrap_or(""))));
        }
        Ok(v.pointer("/message/content").and_then(|c| c.as_str()).unwrap_or("").trim().to_string())
    }

    /// Batched embeddings via /api/embed.
    pub async fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        let body = json!({"model": self.embed_model, "input": inputs, "keep_alive": self.keep_alive, "truncate": true});
        let r = self
            .client
            .post(format!("{}/api/embed", self.url))
            .json(&body)
            .send()
            .await
            .map_err(|e| LlmError::Request(format!("ollama unreachable: {e}")))?;
        let status = r.status();
        let v: Value = r.json().await.map_err(|e| LlmError::Request(format!("ollama bad response: {e}")))?;
        if !status.is_success() {
            return Err(LlmError::Request(format!("ollama {status}: {}", v.get("error").and_then(|e| e.as_str()).unwrap_or(""))));
        }
        let embs: Vec<Vec<f32>> = serde_json::from_value(v.get("embeddings").cloned().unwrap_or(Value::Null))
            .map_err(|e| LlmError::Request(format!("ollama embeddings: {e}")))?;
        if embs.len() != inputs.len() {
            return Err(LlmError::Request(format!("ollama returned {} embeddings for {} inputs", embs.len(), inputs.len())));
        }
        Ok(embs)
    }

    pub async fn health(&self) -> Result<Vec<String>, LlmError> {
        let r = self
            .client
            .get(format!("{}/api/tags", self.url))
            .timeout(std::time::Duration::from_secs(3))
            .send()
            .await
            .map_err(|e| LlmError::Request(e.to_string()))?;
        let v: Value = r.json().await.map_err(|e| LlmError::Request(e.to_string()))?;
        Ok(v.get("models")
            .and_then(|m| m.as_array())
            .map(|a| a.iter().filter_map(|m| m.get("name").and_then(|n| n.as_str()).map(String::from)).collect())
            .unwrap_or_default())
    }
}
