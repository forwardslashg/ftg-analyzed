//! Cloud providers. OpenAI, xAI and OpenRouter share the OpenAI chat
//! completions shape; Anthropic and Gemini have their own. Keys travel only
//! in headers (never URLs) and every error is passed through `redact`.

use serde_json::{json, Value};

use super::secret::{redact, Secret};
use super::{ChatMsg, LlmError};

#[derive(Clone)]
pub struct CloudProvider {
    pub name: String,
    pub kind: String,
    pub base_url: String,
    pub model: String,
    pub key: Secret,
    pub all_keys: Vec<Secret>,
    pub client: reqwest::Client,
}

impl std::fmt::Debug for CloudProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudProvider")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("key", &self.key)
            .finish()
    }
}

impl CloudProvider {
    fn keys(&self) -> Vec<Secret> {
        let mut k = self.all_keys.clone();
        k.push(self.key.clone());
        k
    }
    fn err(&self, e: impl std::fmt::Display) -> LlmError {
        LlmError::Request(format!("{}: {}", self.name, redact(&e.to_string(), &self.keys())))
    }

    pub async fn chat(&self, msgs: &[ChatMsg]) -> Result<String, LlmError> {
        let (req, pointer) = match self.kind.as_str() {
            "anthropic" => {
                let system: String = msgs.iter().filter(|m| m.role == "system").map(|m| m.content.as_str()).collect::<Vec<_>>().join("\n\n");
                let rest: Vec<Value> = msgs
                    .iter()
                    .filter(|m| m.role != "system")
                    .map(|m| json!({"role": m.role, "content": m.content}))
                    .collect();
                (
                    self.client
                        .post(format!("{}/messages", self.base_url))
                        .header("x-api-key", self.key.expose())
                        .header("anthropic-version", "2023-06-01")
                        .json(&json!({"model": self.model, "max_tokens": 2048, "system": system, "messages": rest})),
                    "/content/0/text",
                )
            }
            "gemini" => {
                let system: String = msgs.iter().filter(|m| m.role == "system").map(|m| m.content.as_str()).collect::<Vec<_>>().join("\n\n");
                let contents: Vec<Value> = msgs
                    .iter()
                    .filter(|m| m.role != "system")
                    .map(|m| json!({"role": if m.role == "assistant" {"model"} else {"user"}, "parts": [{"text": m.content}]}))
                    .collect();
                let mut body = json!({"contents": contents});
                if !system.is_empty() {
                    body["systemInstruction"] = json!({"parts": [{"text": system}]});
                }
                (
                    self.client
                        .post(format!("{}/models/{}:generateContent", self.base_url, self.model))
                        .header("x-goog-api-key", self.key.expose())
                        .json(&body),
                    "/candidates/0/content/parts/0/text",
                )
            }
            _ => (
                self.client
                    .post(format!("{}/chat/completions", self.base_url))
                    .bearer_auth(self.key.expose())
                    .json(&json!({"model": self.model, "messages": msgs, "temperature": 0.2})),
                "/choices/0/message/content",
            ),
        };
        let r = req.send().await.map_err(|e| self.err(e))?;
        let status = r.status();
        let text = r.text().await.map_err(|e| self.err(e))?;
        if !status.is_success() {
            let snippet: String = text.chars().take(500).collect();
            return Err(self.err(format!("HTTP {status}: {snippet}")));
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| self.err(e))?;
        v.pointer(pointer)
            .and_then(|c| c.as_str())
            .map(|s| s.trim().to_string())
            .ok_or_else(|| self.err("response had no text"))
    }
}
