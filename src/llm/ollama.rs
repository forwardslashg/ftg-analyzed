//! Ollama HTTP client (chat + batched embeddings).

use serde_json::{json, Value};

use super::{ChatMsg, LlmError};
use crate::config::Config;

/// Per-request chat options; `None` uses the client's defaults.
#[derive(Clone, Debug, Default)]
pub struct ChatOpts {
    pub model: Option<String>,
    /// JSON schema (or "json") for structured output.
    pub format: Option<Value>,
    pub think: Option<bool>,
    pub num_ctx: Option<u32>,
    pub num_predict: Option<i64>,
    pub temperature: Option<f32>,
    pub keep_alive: Option<Value>,
    pub repeat_penalty: Option<f32>,
}

#[derive(Clone, Debug, Default)]
pub struct ChatOut {
    pub content: String,
    pub thinking: String,
}

pub enum StreamEv<'a> {
    Thinking(&'a str),
    Content(&'a str),
}

#[derive(Clone, Debug)]
pub struct Ollama {
    pub url: String,
    pub chat_model: String,
    pub embed_model: String,
    pub num_ctx: u32,
    pub keep_alive: String,
    pub temperature: f32,
    pub think: bool,
    pub dimensions: Option<usize>,
    /// Set when ollama.url is not loopback and allow_remote is off.
    blocked: Option<String>,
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
            think: cfg.ollama.think,
            dimensions: cfg.ollama.embed_dimensions,
            blocked: if crate::config::is_loopback_url(&cfg.ollama.url) || cfg.ollama.allow_remote {
                None
            } else {
                Some(format!("ollama.url {} is not on this machine; set ollama.allow_remote = true if you accept chat text leaving it", cfg.ollama.url))
            },
            client: crate::llm::local_http_client(std::time::Duration::from_secs(cfg.ollama.timeout_secs)),
        }
    }

    fn guard(&self) -> Result<(), LlmError> {
        match &self.blocked {
            Some(m) => Err(LlmError::Request(m.clone())),
            None => Ok(()),
        }
    }

    pub async fn chat(&self, msgs: &[ChatMsg], model: Option<&str>) -> Result<String, LlmError> {
        self.guard()?;
        let body = json!({
            "model": model.unwrap_or(&self.chat_model),
            "messages": msgs,
            "stream": false,
            "think": self.think,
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

    /// Chat with per-request options (JSON schema `format`, thinking, context
    /// size, output cap). Not streamed.
    pub async fn chat_with(&self, msgs: &[ChatMsg], o: &ChatOpts) -> Result<ChatOut, LlmError> {
        self.guard()?;
        let r = self.post_chat(msgs, o, false).await?;
        let status = r.status();
        let v: Value = r.json().await.map_err(|e| LlmError::Request(format!("ollama bad response: {e}")))?;
        if !status.is_success() {
            return Err(LlmError::Request(format!("ollama {status}: {}", v.get("error").and_then(|e| e.as_str()).unwrap_or(""))));
        }
        Ok(ChatOut {
            content: v.pointer("/message/content").and_then(|c| c.as_str()).unwrap_or("").trim().to_string(),
            thinking: v.pointer("/message/thinking").and_then(|c| c.as_str()).unwrap_or("").trim().to_string(),
        })
    }

    /// Streamed chat: `on` gets every thinking / content piece as it arrives.
    /// Dropping the future closes the connection, which makes Ollama stop
    /// generating (that is how Stop cancels a request).
    pub async fn chat_stream(&self, msgs: &[ChatMsg], o: &ChatOpts, on: &mut (dyn FnMut(StreamEv<'_>) + Send)) -> Result<ChatOut, LlmError> {
        self.guard()?;
        let mut r = self.post_chat(msgs, o, true).await?;
        let status = r.status();
        if !status.is_success() {
            let v: Value = r.json().await.unwrap_or(Value::Null);
            return Err(LlmError::Request(format!("ollama {status}: {}", v.get("error").and_then(|e| e.as_str()).unwrap_or(""))));
        }
        let mut out = ChatOut::default();
        let mut buf: Vec<u8> = vec![];
        loop {
            let chunk = r.chunk().await.map_err(|e| LlmError::Request(format!("ollama stream: {e}")))?;
            let Some(chunk) = chunk else { break };
            buf.extend_from_slice(&chunk);
            while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line);
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
                if let Some(e) = v.get("error").and_then(|e| e.as_str()) {
                    return Err(LlmError::Request(format!("ollama: {e}")));
                }
                if let Some(t) = v.pointer("/message/thinking").and_then(|c| c.as_str()).filter(|t| !t.is_empty()) {
                    out.thinking.push_str(t);
                    on(StreamEv::Thinking(t));
                }
                if let Some(t) = v.pointer("/message/content").and_then(|c| c.as_str()).filter(|t| !t.is_empty()) {
                    out.content.push_str(t);
                    on(StreamEv::Content(t));
                }
            }
        }
        out.content = out.content.trim().to_string();
        Ok(out)
    }

    async fn post_chat(&self, msgs: &[ChatMsg], o: &ChatOpts, stream: bool) -> Result<reqwest::Response, LlmError> {
        let mut options = json!({"num_ctx": o.num_ctx.unwrap_or(self.num_ctx), "temperature": o.temperature.unwrap_or(self.temperature)});
        if let Some(n) = o.num_predict {
            options["num_predict"] = json!(n);
        }
        if let Some(r) = o.repeat_penalty {
            options["repeat_penalty"] = json!(r);
        }
        let mut body = json!({
            "model": o.model.clone().unwrap_or_else(|| self.chat_model.clone()),
            "messages": msgs,
            "stream": stream,
            "think": o.think.unwrap_or(self.think),
            "keep_alive": o.keep_alive.clone().unwrap_or_else(|| json!(self.keep_alive)),
            "options": options,
        });
        if let Some(f) = &o.format {
            body["format"] = f.clone();
        }
        self.client
            .post(format!("{}/api/chat", self.url))
            .json(&body)
            .send()
            .await
            .map_err(|e| LlmError::Request(format!("ollama unreachable: {e}")))
    }

    /// Ask Ollama to unload `model` now (`keep_alive: 0`), to free VRAM
    /// before a bigger model is loaded.
    pub async fn unload(&self, model: &str) -> Result<(), LlmError> {
        self.guard()?;
        self.client
            .post(format!("{}/api/chat", self.url))
            .json(&json!({"model": model, "messages": [], "keep_alive": 0}))
            .send()
            .await
            .map_err(|e| LlmError::Request(format!("ollama unreachable: {e}")))?;
        Ok(())
    }

    /// Batched embeddings via /api/embed.
    pub async fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        self.guard()?;
        // truncate:true as a safety net: callers already cut every input to the
        // model's context (embed::fit_input), and Ollama trims whatever is left.
        // A server that still answers 413 / "context length" is handled by the
        // embed loop (split, truncate harder, skip).
        let mut body = json!({"model": self.embed_model, "input": inputs, "keep_alive": self.keep_alive, "truncate": true});
        if let Some(d) = self.dimensions {
            body["dimensions"] = json!(d);
        }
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
        self.guard()?;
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
