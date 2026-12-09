//! Minimal Qdrant REST client (no protoc/gRPC toolchain needed on the build
//! machine). Sends the API key when one is configured.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use crate::config::Config;
use crate::db::Filters;
use crate::llm::secret::Secret;

#[derive(Clone, Debug)]
pub struct Qdrant {
    pub url: String,
    pub collection: String,
    key: Option<Secret>,
    blocked: Option<String>,
    client: reqwest::Client,
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub id: u64,
    pub score: f32,
}

/// Payload indexes, created before the bulk load.
pub const INDEXES: &[(&str, &str)] = &[
    ("kind", "keyword"),
    ("guild_id", "keyword"),
    ("channel_id", "keyword"),
    ("author_ids", "keyword"),
    ("is_bot", "bool"),
    ("ts", "integer"),
    ("ts_start", "integer"),
    ("ts_end", "integer"),
    ("has_attachments", "bool"),
];

impl Qdrant {
    pub fn new(url: &str, collection: &str) -> Self {
        Self {
            url: url.trim_end_matches('/').to_string(),
            collection: collection.to_string(),
            key: None,
            blocked: None,
            client: crate::llm::local_http_client(std::time::Duration::from_secs(120)),
        }
    }

    /// `kind` is "messages" or "windows".
    pub fn from_config(cfg: &Config, kind: &str) -> Self {
        let mut q = Self::new(&cfg.qdrant.url, &cfg.collection(kind));
        q.key = cfg.qdrant_key();
        if !crate::config::is_loopback_url(&cfg.qdrant.url) && !cfg.qdrant.allow_remote {
            q.blocked = Some(format!("qdrant.url {} is not on this machine (it stores message text); set qdrant.allow_remote = true to allow", cfg.qdrant.url));
        }
        q
    }

    fn req(&self, m: reqwest::Method, url: String) -> Result<reqwest::RequestBuilder> {
        if let Some(b) = &self.blocked {
            return Err(anyhow!("{b}"));
        }
        let mut r = self.client.request(m, url);
        if let Some(k) = &self.key {
            r = r.header("api-key", k.expose());
        }
        Ok(r)
    }
    fn get(&self, u: String) -> Result<reqwest::RequestBuilder> {
        self.req(reqwest::Method::GET, u)
    }
    fn post(&self, u: String) -> Result<reqwest::RequestBuilder> {
        self.req(reqwest::Method::POST, u)
    }
    fn put(&self, u: String) -> Result<reqwest::RequestBuilder> {
        self.req(reqwest::Method::PUT, u)
    }
    fn patch(&self, u: String) -> Result<reqwest::RequestBuilder> {
        self.req(reqwest::Method::PATCH, u)
    }

    fn c(&self, path: &str) -> String {
        format!("{}/collections/{}{}", self.url, self.collection, path)
    }

    async fn check(r: reqwest::Response) -> Result<Value> {
        let status = r.status();
        let v: Value = r.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(anyhow!("qdrant {status}: {}", v.pointer("/status/error").and_then(|e| e.as_str()).unwrap_or("")));
        }
        Ok(v)
    }

    pub async fn healthy(&self) -> bool {
        let Ok(r) = self.get(format!("{}/collections", self.url)) else { return false };
        matches!(r.timeout(std::time::Duration::from_secs(2)).send().await, Ok(r) if r.status().is_success())
    }

    pub async fn exists(&self) -> Result<bool> {
        let r = self.get(self.c(""))?.send().await?;
        if r.status() == reqwest::StatusCode::UNAUTHORIZED || r.status() == reqwest::StatusCode::FORBIDDEN {
            return Err(anyhow!("qdrant rejected the API key (set QDRANT_API_KEY or qdrant.api_key in config.local.toml)"));
        }
        Ok(r.status().is_success())
    }

    pub async fn dim(&self) -> Result<Option<usize>> {
        if !self.exists().await? {
            return Ok(None);
        }
        let v = Self::check(self.get(self.c(""))?.send().await?).await?;
        Ok(v.pointer("/result/config/params/vectors/size").and_then(|s| s.as_u64()).map(|d| d as usize))
    }

    /// Cosine; originals on disk, int8 scalar quantization in RAM; default
    /// HNSW; payload indexes created up front.
    pub async fn ensure_collection(&self, dim: usize) -> Result<()> {
        if let Some(have) = self.dim().await? {
            if have != dim {
                return Err(anyhow!("collection {} has dim {have}, model gives {dim}; run `embed --rebuild`", self.collection));
            }
            return Ok(());
        }
        Self::check(
            self.put(self.c(""))?
                .json(&json!({
                    "vectors": {"size": dim, "distance": "Cosine", "on_disk": true},
                    "quantization_config": {"scalar": {"type": "int8", "quantile": 0.99, "always_ram": true}},
                    "on_disk_payload": true
                }))
                .send()
                .await?,
        )
        .await?;
        for (field, schema) in INDEXES {
            Self::check(self.put(self.c("/index?wait=true"))?.json(&json!({"field_name": field, "field_schema": schema})).send().await?).await?;
        }
        Ok(())
    }

    /// Bulk-load mode: `Some(0)` disables HNSW building while uploading,
    /// `Some(10000)` restores the default afterwards.
    pub async fn set_indexing_threshold(&self, t: u64) -> Result<()> {
        if !self.exists().await? {
            return Ok(());
        }
        Self::check(self.patch(self.c(""))?.json(&json!({"optimizers_config": {"indexing_threshold": t}})).send().await?).await?;
        Ok(())
    }

    pub async fn status(&self) -> Result<String> {
        let v = Self::check(self.get(self.c(""))?.send().await?).await?;
        Ok(v.pointer("/result/status").and_then(|s| s.as_str()).unwrap_or("unknown").to_string())
    }

    /// Wait until the collection is green, at most `timeout`. Returns the last
    /// status seen. "grey" means optimizations are pending but nothing will
    /// start them until the next update, so they are triggered explicitly
    /// (an empty optimizers_config PATCH) instead of waiting forever.
    pub async fn wait_green(&self, timeout: std::time::Duration) -> Result<String> {
        let t0 = std::time::Instant::now();
        let mut triggered = false;
        loop {
            let s = self.status().await?;
            if s == "green" || t0.elapsed() >= timeout {
                return Ok(s);
            }
            if s == "grey" && !triggered {
                triggered = true;
                Self::check(self.patch(self.c(""))?.json(&json!({"optimizers_config": {}})).send().await?).await?;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }

    /// Names of all collections on this server.
    pub async fn list_collections(&self) -> Result<Vec<String>> {
        let v = Self::check(self.get(format!("{}/collections", self.url))?.send().await?).await?;
        Ok(v.pointer("/result/collections")
            .and_then(|c| c.as_array())
            .map(|a| a.iter().filter_map(|c| c.get("name").and_then(|n| n.as_str()).map(String::from)).collect())
            .unwrap_or_default())
    }

    /// Same server, different collection.
    pub fn with_collection(&self, name: &str) -> Qdrant {
        Qdrant { url: self.url.clone(), collection: name.to_string(), key: self.key.clone(), blocked: self.blocked.clone(), client: self.client.clone() }
    }

    pub async fn drop_collection(&self) -> Result<()> {
        let r = self.req(reqwest::Method::DELETE, self.c(""))?.send().await?;
        if r.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(()); // already gone
        }
        Self::check(r).await?;
        Ok(())
    }

    pub async fn upsert(&self, points: Vec<(u64, Vec<f32>, Value)>) -> Result<()> {
        let pts: Vec<Value> = points.into_iter().map(|(id, v, p)| json!({"id": id, "vector": v, "payload": p})).collect();
        Self::check(self.put(self.c("/points?wait=true"))?.json(&json!({"points": pts})).send().await?).await?;
        Ok(())
    }

    pub async fn delete_channel(&self, channel_id: &str) -> Result<()> {
        if !self.exists().await? {
            return Ok(());
        }
        Self::check(
            self.post(self.c("/points/delete?wait=true"))?
                .json(&json!({"filter": {"must": [{"key": "channel_id", "match": {"value": channel_id}}]}}))
                .send()
                .await?,
        )
        .await?;
        Ok(())
    }

    pub fn filter(f: &Filters) -> Value {
        let mut must = vec![];
        if let Some(g) = &f.guild {
            must.push(json!({"key": "guild_id", "match": {"value": g}}));
        }
        if let Some(c) = &f.channel {
            must.push(json!({"key": "channel_id", "match": {"value": c}}));
        }
        if let Some(cs) = &f.channels_in {
            must.push(json!({"key": "channel_id", "match": {"any": cs}}));
        }
        if let Some(a) = &f.author {
            must.push(json!({"key": "author_ids", "match": {"value": a}}));
        }
        // Point overlaps [from, to).
        if let Some(from) = f.from {
            must.push(json!({"key": "ts_end", "range": {"gte": from}}));
        }
        if let Some(to) = f.to {
            must.push(json!({"key": "ts_start", "range": {"lt": to}}));
        }
        if f.has_attachment == Some(true) {
            must.push(json!({"key": "has_attachments", "match": {"value": true}}));
        }
        json!({"must": must})
    }

    pub async fn search(&self, vector: Vec<f32>, f: &Filters, limit: usize) -> Result<Vec<Hit>> {
        let v = Self::check(
            self.post(self.c("/points/query"))?
                .json(&json!({"query": vector, "filter": Self::filter(f), "limit": limit, "with_payload": false,
                              "params": {"quantization": {"rescore": true}}}))
                .send()
                .await?,
        )
        .await?;
        let pts = v.pointer("/result/points").and_then(|p| p.as_array()).cloned().unwrap_or_default();
        Ok(pts
            .iter()
            .filter_map(|p| Some(Hit { id: p.get("id")?.as_u64()?, score: p.get("score")?.as_f64()? as f32 }))
            .collect())
    }

    pub async fn count(&self) -> Result<u64> {
        if !self.exists().await? {
            return Ok(0);
        }
        let v = Self::check(self.post(self.c("/points/count"))?.json(&json!({"exact": true})).send().await?).await?;
        Ok(v.pointer("/result/count").and_then(|c| c.as_u64()).unwrap_or(0))
    }
}
