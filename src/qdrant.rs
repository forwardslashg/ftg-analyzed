//! Minimal Qdrant REST client (no gRPC toolchain needed).

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use crate::db::Filters;

#[derive(Clone, Debug)]
pub struct Qdrant {
    pub url: String,
    pub collection: String,
    client: reqwest::Client,
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub id: u64,
    pub score: f32,
}

impl Qdrant {
    pub fn new(url: &str, collection: &str) -> Self {
        Self {
            url: url.trim_end_matches('/').to_string(),
            collection: collection.to_string(),
            client: reqwest::Client::builder().timeout(std::time::Duration::from_secs(120)).build().unwrap(),
        }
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
        matches!(self.client.get(format!("{}/healthz", self.url)).timeout(std::time::Duration::from_secs(2)).send().await, Ok(r) if r.status().is_success())
    }

    pub async fn exists(&self) -> Result<bool> {
        let r = self.client.get(self.c("")).send().await?;
        Ok(r.status().is_success())
    }

    /// Create the collection if needed. Vectors live on disk with int8
    /// scalar quantization kept in RAM: ~200k chunks x 768 dims is ~150 MB of
    /// RAM instead of ~600 MB.
    pub async fn ensure_collection(&self, dim: usize) -> Result<()> {
        if self.exists().await? {
            let v = Self::check(self.client.get(self.c("")).send().await?).await?;
            let have = v.pointer("/result/config/params/vectors/size").and_then(|s| s.as_u64()).unwrap_or(0) as usize;
            if have != 0 && have != dim {
                return Err(anyhow!("collection {} has dim {have}, model gives {dim}; run `embed --rebuild`", self.collection));
            }
            return Ok(());
        }
        Self::check(
            self.client
                .put(self.c(""))
                .json(&json!({
                    "vectors": {"size": dim, "distance": "Cosine", "on_disk": true},
                    "quantization_config": {"scalar": {"type": "int8", "quantile": 0.99, "always_ram": true}},
                    "optimizers_config": {"default_segment_number": 2},
                    "on_disk_payload": true
                }))
                .send()
                .await?,
        )
        .await?;
        for (field, schema) in [("channel_id", "keyword"), ("guild_id", "keyword"), ("author_ids", "keyword"), ("first_ts", "integer"), ("last_ts", "integer"), ("has_attachment", "bool")] {
            Self::check(
                self.client
                    .put(self.c("/index?wait=true"))
                    .json(&json!({"field_name": field, "field_schema": schema}))
                    .send()
                    .await?,
            )
            .await?;
        }
        Ok(())
    }

    pub async fn drop_collection(&self) -> Result<()> {
        let _ = self.client.delete(self.c("")).send().await?;
        Ok(())
    }

    pub async fn upsert(&self, points: Vec<(u64, Vec<f32>, Value)>) -> Result<()> {
        let pts: Vec<Value> = points.into_iter().map(|(id, v, p)| json!({"id": id, "vector": v, "payload": p})).collect();
        Self::check(self.client.put(self.c("/points?wait=true")).json(&json!({"points": pts})).send().await?).await?;
        Ok(())
    }

    pub async fn delete_channel(&self, channel_id: &str) -> Result<()> {
        if !self.exists().await? {
            return Ok(());
        }
        Self::check(
            self.client
                .post(self.c("/points/delete?wait=true"))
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
        if f.from.is_some() || f.to.is_some() {
            // Chunk overlaps [from, to).
            if let Some(from) = f.from {
                must.push(json!({"key": "last_ts", "range": {"gte": from}}));
            }
            if let Some(to) = f.to {
                must.push(json!({"key": "first_ts", "range": {"lt": to}}));
            }
        }
        if let Some(h) = f.has_attachment {
            if h {
                must.push(json!({"key": "has_attachment", "match": {"value": true}}));
            }
        }
        json!({"must": must})
    }

    pub async fn search(&self, vector: Vec<f32>, f: &Filters, limit: usize) -> Result<Vec<Hit>> {
        let v = Self::check(
            self.client
                .post(self.c("/points/query"))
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
        let v = Self::check(self.client.post(self.c("/points/count")).json(&json!({"exact": true})).send().await?).await?;
        Ok(v.pointer("/result/count").and_then(|c| c.as_u64()).unwrap_or(0))
    }
}
