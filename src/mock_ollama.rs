//! A fake Ollama for tests and GPU-less trying-out. Embeddings are hashed
//! bag-of-words vectors (texts sharing words land close together); chat
//! replies are deterministic and cite [1].

use axum::{routing::{get, post}, Json, Router};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub const DIM: usize = 64;

/// Bump when the mock's answers/embeddings change in a way that matters for QA.
pub const MOCK_VERSION: &str = "2";
pub const MOCK_BUILD: &str = match option_env!("DA_BUILD_ID") {
    Some(b) => b,
    None => env!("CARGO_PKG_VERSION"),
};

#[derive(Default)]
pub struct Counters {
    pub chat: AtomicU64,
    pub embed: AtomicU64,
    pub embed_inputs: AtomicU64,
    /// /api/embed requests answered with 413.
    pub embed_rejected: AtomicU64,
    /// /api/embed requests that carried `"truncate": true`.
    pub embed_truncate_true: AtomicU64,
    /// Longest single input (in chars) seen in any /api/embed request.
    pub embed_max_len: AtomicU64,
}

/// Ways to make the mock misbehave, to exercise the embedder's recovery.
#[derive(Default, Clone, Debug)]
pub struct MockOptions {
    /// /api/embed answers `413 Payload Too Large` (ollama's "the input length
    /// exceeds the context length") when any input in the request is longer
    /// than this many chars. Env for `mock-serve`: DA_MOCK_MAX_INPUT_CHARS.
    pub max_input_chars: Option<usize>,
    /// ...or when any input contains this text (a "poison" input that no
    /// amount of truncation fixes unless the marker is cut off).
    pub reject_marker: Option<String>,
}

impl MockOptions {
    pub fn from_env() -> Self {
        Self {
            max_input_chars: std::env::var("DA_MOCK_MAX_INPUT_CHARS").ok().and_then(|v| v.trim().parse().ok()),
            reject_marker: std::env::var("DA_MOCK_REJECT_MARKER").ok().filter(|v| !v.is_empty()),
        }
    }
}

pub fn embed_text(t: &str) -> Vec<f32> {
    let mut v = vec![0f32; DIM];
    for w in t.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 2) {
        if w == "search_document" || w == "search_query" {
            continue;
        }
        let mut h: u64 = 1469598103934665603;
        for b in w.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(1099511628211);
        }
        v[(h % DIM as u64) as usize] += 1.0;
    }
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        v.iter_mut().for_each(|x| *x /= n);
    } else {
        v[0] = 1.0;
    }
    v
}

pub fn router(c: Arc<Counters>) -> Router {
    router_with(c, MockOptions::default())
}

pub fn router_with(c: Arc<Counters>, opts: MockOptions) -> Router {
    let c1 = c.clone();
    let c2 = c.clone();
    Router::new()
        .route("/api/tags", get(|| async { Json(json!({"models": [{"name": "mock-chat:latest"}, {"name": "mock-embed:latest"}]})) }))
        // Identity for `run.sh mock-serve`: lets it tell a current mock from a
        // stale one left by an older build (older mocks return 404 here).
        .route("/mock/version", get(|| async { Json(json!({"mock": "discord-analyzer", "version": MOCK_VERSION, "build": MOCK_BUILD})) }))
        .route(
            "/api/embed",
            post(move |Json(b): Json<Value>| {
                let c = c1.clone();
                let opts = opts.clone();
                async move {
                    let inputs: Vec<String> = match b.get("input") {
                        Some(Value::String(s)) => vec![s.clone()],
                        Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
                        _ => vec![],
                    };
                    c.embed.fetch_add(1, Ordering::SeqCst);
                    if b.get("truncate") == Some(&Value::Bool(true)) {
                        c.embed_truncate_true.fetch_add(1, Ordering::SeqCst);
                    }
                    let longest = inputs.iter().map(|t| t.chars().count()).max().unwrap_or(0);
                    c.embed_max_len.fetch_max(longest as u64, Ordering::SeqCst);
                    let too_long = opts.max_input_chars.map(|m| longest > m).unwrap_or(false);
                    let poisoned = opts.reject_marker.as_ref().map(|m| inputs.iter().any(|t| t.contains(m.as_str()))).unwrap_or(false);
                    if too_long || poisoned {
                        c.embed_rejected.fetch_add(1, Ordering::SeqCst);
                        return (
                            axum::http::StatusCode::PAYLOAD_TOO_LARGE,
                            Json(json!({"error": "the input length exceeds the context length"})),
                        );
                    }
                    c.embed_inputs.fetch_add(inputs.len() as u64, Ordering::SeqCst);
                    (axum::http::StatusCode::OK, Json(json!({"model": b.get("model"), "embeddings": inputs.iter().map(|t| embed_text(t)).collect::<Vec<_>>()})))
                }
            }),
        )
        .route(
            "/api/chat",
            post(move |Json(b): Json<Value>| {
                let c = c2.clone();
                async move {
                    c.chat.fetch_add(1, Ordering::SeqCst);
                    let last = b.pointer("/messages").and_then(|m| m.as_array()).and_then(|a| a.last()).and_then(|m| m.get("content")).and_then(|s| s.as_str()).unwrap_or("");
                    let first_line = last.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(80).collect::<String>();
                    let lines = last.lines().count();
                    let content = if last.contains("Question:") {
                        // Mixed citation forms so the UI's citation links can be checked live.
                        // Count the numbered sources in the prompt ("[n] ..." blocks
                        // between "Sources:" and "Question:") and clamp citations to it.
                        let block = last.split("Sources:").nth(1).unwrap_or("").split("Question:").next().unwrap_or("");
                        let n_sources = block.lines().filter(|l| {
                            let l = l.trim_start();
                            l.starts_with('[') && l[1..].chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)
                        }).count();
                        crate::citations::clamp_citations(
                            "Mock answer based on the sources [1]. Adjacent citations [1][2]. A list [1, 2]. A range [1-3].",
                            n_sources,
                        )
                    } else {
                        format!("- Mock summary ({lines} input lines) of: {first_line}")
                    };
                    Json(json!({"model": b.get("model"), "message": {"role": "assistant", "content": content}, "done": true}))
                }
            }),
        )
}

/// Bind on `addr` (use port 0 for tests) and serve in the background.
pub async fn spawn(addr: &str) -> anyhow::Result<(std::net::SocketAddr, Arc<Counters>)> {
    spawn_with(addr, MockOptions::default()).await
}

pub async fn spawn_with(addr: &str, opts: MockOptions) -> anyhow::Result<(std::net::SocketAddr, Arc<Counters>)> {
    let c = Arc::new(Counters::default());
    let l = tokio::net::TcpListener::bind(addr).await?;
    let a = l.local_addr()?;
    let r = router_with(c.clone(), opts);
    tokio::spawn(async move {
        let _ = axum::serve(l, r).await;
    });
    Ok((a, c))
}
