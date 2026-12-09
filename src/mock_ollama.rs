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
    /// /api/chat requests by kind.
    pub chat_json: AtomicU64,
    pub chat_stream: AtomicU64,
    pub agent_steps: AtomicU64,
    /// Chat requests currently being "generated" and the most seen at once.
    pub active: AtomicU64,
    pub max_active: AtomicU64,
    /// Chat requests whose client went away before the reply was complete.
    pub aborted: AtomicU64,
    /// `keep_alive: 0` requests (model unloads).
    pub unloads: AtomicU64,
    /// Every model name seen in /api/chat, in order.
    pub models: std::sync::Mutex<Vec<String>>,
    /// Every /api/chat request body, in order (tests check what reached the model).
    pub chat_bodies: std::sync::Mutex<Vec<String>>,
    /// Simulated "prediction aborted, token repeat limit reached" replies.
    pub repeat_limit_errors: AtomicU64,
}

/// Ways to make the mock misbehave, to exercise the embedder's recovery.
#[derive(Clone, Debug)]
pub struct MockOptions {
    /// /api/embed answers `413 Payload Too Large` (ollama's "the input length
    /// exceeds the context length") when any input in the request is longer
    /// than this many chars. Env for `mock-serve`: DA_MOCK_MAX_INPUT_CHARS.
    pub max_input_chars: Option<usize>,
    /// ...or when any input contains this text (a "poison" input that no
    /// amount of truncation fixes unless the marker is cut off).
    pub reject_marker: Option<String>,
    /// Realistic latency for /api/chat, to benchmark the summarizer: a fixed
    /// cost per request, prompt processing, and per output token. Env:
    /// DA_MOCK_LATENCY_MS, DA_MOCK_PREFILL_CHARS_PER_MS, DA_MOCK_TOKEN_MS.
    pub latency_ms: u64,
    pub prefill_chars_per_ms: u64,
    pub token_ms: f64,
    /// Parallel generation slots, like OLLAMA_NUM_PARALLEL (0 = unlimited).
    /// Requests beyond it wait; requests sharing the GPU each slow down by
    /// `parallel_penalty` per extra active request. Env: DA_MOCK_SLOTS.
    pub slots: usize,
    pub parallel_penalty: f64,
    /// Summary requests (JSON format with a "topics" schema) get invalid JSON.
    pub bad_json: bool,
    /// Simulate this many generated tokens per reply, whatever the text
    /// (benchmarks: old and new prompts then cost the same to decode).
    /// Env DA_MOCK_OUTPUT_TOKENS.
    pub output_tokens: Option<usize>,
    /// Agent steps never choose "answer" (to test the step budget).
    pub agent_never_answers: bool,
    /// Simulate qwen looping: /api/chat answers HTTP 500
    /// `{"error":"prediction aborted, token repeat limit reached"}` when the
    /// input contains this marker, unless `options.repeat_penalty` is above
    /// `repeat_limit_penalty_above`, or the input is shorter than
    /// `repeat_limit_below_chars`. Env: DA_MOCK_REPEAT_LIMIT_MARKER,
    /// DA_MOCK_REPEAT_LIMIT_PENALTY_ABOVE, DA_MOCK_REPEAT_LIMIT_BELOW_CHARS.
    pub repeat_limit_marker: Option<String>,
    pub repeat_limit_penalty_above: f64,
    pub repeat_limit_below_chars: usize,
    /// Answer every summary request (/api/chat with the summary schema) with
    /// HTTP 500 and this error text (a non-repeat error such as "model runner
    /// has unexpectedly stopped"). Env: DA_MOCK_SUMMARY_ERROR.
    pub summary_error: Option<String>,
}

fn env_num(k: &str) -> Option<f64> {
    std::env::var(k).ok().and_then(|v| v.trim().parse().ok())
}

impl Default for MockOptions {
    fn default() -> Self {
        Self {
            max_input_chars: None,
            reject_marker: None,
            latency_ms: 0,
            prefill_chars_per_ms: 0,
            token_ms: 0.0,
            slots: 0,
            parallel_penalty: 0.3,
            bad_json: false,
            output_tokens: None,
            agent_never_answers: false,
            repeat_limit_marker: None,
            repeat_limit_penalty_above: f64::INFINITY,
            repeat_limit_below_chars: 0,
            summary_error: None,
        }
    }
}

impl MockOptions {
    pub fn from_env() -> Self {
        Self {
            max_input_chars: std::env::var("DA_MOCK_MAX_INPUT_CHARS").ok().and_then(|v| v.trim().parse().ok()),
            reject_marker: std::env::var("DA_MOCK_REJECT_MARKER").ok().filter(|v| !v.is_empty()),
            latency_ms: env_num("DA_MOCK_LATENCY_MS").unwrap_or(0.0) as u64,
            prefill_chars_per_ms: env_num("DA_MOCK_PREFILL_CHARS_PER_MS").unwrap_or(0.0) as u64,
            token_ms: env_num("DA_MOCK_TOKEN_MS").unwrap_or(0.0),
            slots: env_num("DA_MOCK_SLOTS").unwrap_or(0.0) as usize,
            parallel_penalty: env_num("DA_MOCK_PARALLEL_PENALTY").unwrap_or(0.3),
            bad_json: false,
            output_tokens: env_num("DA_MOCK_OUTPUT_TOKENS").map(|v| v as usize).filter(|v| *v > 0),
            agent_never_answers: false,
            repeat_limit_marker: std::env::var("DA_MOCK_REPEAT_LIMIT_MARKER").ok().filter(|v| !v.is_empty()),
            repeat_limit_penalty_above: env_num("DA_MOCK_REPEAT_LIMIT_PENALTY_ABOVE").unwrap_or(f64::INFINITY),
            repeat_limit_below_chars: env_num("DA_MOCK_REPEAT_LIMIT_BELOW_CHARS").unwrap_or(0.0) as usize,
            summary_error: std::env::var("DA_MOCK_SUMMARY_ERROR").ok().filter(|v| !v.is_empty()),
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
    let opts2 = opts.clone();
    let sem = if opts.slots > 0 { Some(Arc::new(tokio::sync::Semaphore::new(opts.slots))) } else { None };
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
                let opts = opts2.clone();
                let sem = sem.clone();
                async move { mock_chat(b, c, opts, sem).await }
            }),
        )
}

/// Decrements `active` (and counts an abort) when a request is dropped early.
struct ActiveGuard {
    c: Arc<Counters>,
    done: bool,
}
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.c.active.fetch_sub(1, Ordering::SeqCst);
        if !self.done {
            self.c.aborted.fetch_add(1, Ordering::SeqCst);
        }
    }
}

fn refs_in(text: &str) -> Vec<(i64, String, String)> {
    // Log lines look like "m123 09:14 Ann: text".
    let mut out = vec![];
    for l in text.lines() {
        let l = l.trim_start();
        let Some(rest) = l.strip_prefix('m') else { continue };
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            continue;
        }
        let after = &rest[digits.len()..];
        let (who, said) = match after.split_once(": ") {
            Some((a, b)) => (a.split_whitespace().last().unwrap_or("").to_string(), b.to_string()),
            None => (String::new(), after.trim().to_string()),
        };
        out.push((digits.parse().unwrap_or(0), who, said));
    }
    out
}

fn summary_json(last: &str) -> Value {
    let first_line = last.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(80).collect::<String>();
    let lines = last.lines().count();
    let refs = refs_in(last);
    let mut people: Vec<String> = vec![];
    for (_, w, _) in &refs {
        if !w.is_empty() && !people.contains(w) {
            people.push(w.clone());
        }
    }
    // Rollups carry child refs inside JSON ("m123"); pick them up too.
    let mut child_refs: Vec<String> = vec![];
    if refs.is_empty() {
        for w in last.split(|c: char| !c.is_alphanumeric()) {
            if w.len() > 1 && w.starts_with('m') && w[1..].chars().all(|c| c.is_ascii_digit()) && !child_refs.contains(&w.to_string()) {
                child_refs.push(w.to_string());
            }
        }
    }
    let quotes: Vec<Value> = if !refs.is_empty() {
        refs.iter().take(2).map(|(id, w, t)| json!({"ref": format!("m{id}"), "author": w, "text": t.chars().take(80).collect::<String>()})).collect()
    } else {
        child_refs.iter().take(2).map(|r| json!({"ref": r, "author": "", "text": ""})).collect()
    };
    let ev_ref = refs.first().map(|r| format!("m{}", r.0)).or_else(|| child_refs.first().cloned());
    json!({
        "overview": format!("Mock summary ({lines} input lines) of: {first_line}"),
        "topics": [{"title": "Mock topic", "detail": first_line}],
        "events": ev_ref.map(|r| vec![json!({"ref": r, "what": "something was decided"})]).unwrap_or_default(),
        "people": people.iter().take(4).map(|p| json!({"name": p, "said": "talked about the plan"})).collect::<Vec<_>>(),
        "quotes": quotes,
        "tone": "friendly, casual"
    })
}

/// Deterministic research agent: search -> summaries -> stats -> context ->
/// answer, one step per call (counted by the tool results already given).
fn agent_step(msgs: &[Value], never_answer: bool) -> Value {
    let results = msgs.iter().filter(|m| m.get("content").and_then(|c| c.as_str()).map(|c| c.starts_with("Tool result")).unwrap_or(false)).count();
    let question = msgs
        .iter()
        .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
        .and_then(|m| m.get("content")).and_then(|c| c.as_str()).unwrap_or("")
        .rsplit("Question:").next().unwrap_or("").trim().to_string();
    let rowid = msgs.iter().rev().filter_map(|m| m.get("content").and_then(|c| c.as_str())).find_map(|c| {
        c.split("rowid=").nth(1).map(|r| r.chars().take_while(|c| c.is_ascii_digit()).collect::<String>()).filter(|r| !r.is_empty())
    });
    if never_answer {
        return json!({"thought": "keep looking", "action": "search", "args": {"query": format!("{question} {results}")}});
    }
    match results {
        0 => json!({"thought": "Search the messages first.", "action": "search", "args": {"query": question}}),
        1 => json!({"thought": "Check the summaries for the big picture.", "action": "summaries", "args": {"query": question}}),
        2 => json!({"thought": "Who posts most?", "action": "stats", "args": {"kind": "top_posters"}}),
        3 if rowid.is_some() => json!({"thought": "Read around the best hit.", "action": "context", "args": {"rowid": rowid.unwrap().parse::<i64>().unwrap_or(0)}}),
        _ => json!({"thought": "I have enough.", "action": "answer", "args": {}}),
    }
}

async fn mock_chat(b: Value, c: Arc<Counters>, opts: MockOptions, sem: Option<Arc<tokio::sync::Semaphore>>) -> axum::response::Response {
    c.chat_bodies.lock().unwrap().push(b.to_string());
    use axum::response::IntoResponse;
    c.chat.fetch_add(1, Ordering::SeqCst);
    if let Some(m) = b.get("model").and_then(|m| m.as_str()) {
        c.models.lock().unwrap().push(m.to_string());
    }
    let msgs: Vec<Value> = b.pointer("/messages").and_then(|m| m.as_array()).cloned().unwrap_or_default();
    if b.get("keep_alive") == Some(&json!(0)) && msgs.is_empty() {
        c.unloads.fetch_add(1, Ordering::SeqCst);
        return Json(json!({"model": b.get("model"), "done": true, "done_reason": "unload"})).into_response();
    }
    let last = msgs.last().and_then(|m| m.get("content")).and_then(|s| s.as_str()).unwrap_or("").to_string();
    let input_chars: usize = msgs.iter().filter_map(|m| m.get("content").and_then(|s| s.as_str())).map(|s| s.len()).sum();
    if let Some(marker) = &opts.repeat_limit_marker {
        let marked = msgs.iter().filter_map(|m| m.get("content").and_then(|s| s.as_str())).any(|t| t.contains(marker.as_str()));
        let penalty = b.pointer("/options/repeat_penalty").and_then(|v| v.as_f64()).unwrap_or(1.1);
        if marked && penalty <= opts.repeat_limit_penalty_above && input_chars >= opts.repeat_limit_below_chars {
            c.repeat_limit_errors.fetch_add(1, Ordering::SeqCst);
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "prediction aborted, token repeat limit reached"}))).into_response();
        }
    }
    let schema_has = |k: &str| b.pointer(&format!("/format/properties/{k}")).is_some();
    if let (Some(e), true) = (&opts.summary_error, schema_has("topics")) {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response();
    }
    let think = b.get("think") == Some(&Value::Bool(true));
    let content: String = if schema_has("action") {
        c.agent_steps.fetch_add(1, Ordering::SeqCst);
        c.chat_json.fetch_add(1, Ordering::SeqCst);
        agent_step(&msgs, opts.agent_never_answers).to_string()
    } else if schema_has("topics") {
        c.chat_json.fetch_add(1, Ordering::SeqCst);
        if opts.bad_json { "Sure! Here is the summary: topics were fun".into() } else { summary_json(&last).to_string() }
    } else if last.contains("Question:") {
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
        let first_line = last.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(80).collect::<String>();
        let lines = last.lines().count();
        format!("- Mock summary ({lines} input lines) of: {first_line}")
    };
    let thinking = if think { "Mock thinking: which sources answer this? Start with the most direct ones.".to_string() } else { String::new() };
    let stream = b.get("stream") == Some(&Value::Bool(true));
    let model = b.get("model").cloned().unwrap_or(Value::Null);

    // Latency model: wait for a slot, then prefill + per-token decode, slower
    // while other requests share the GPU.
    let permit = match &sem {
        Some(s) => Some(s.clone().acquire_owned().await.unwrap()),
        None => None,
    };
    let now = c.active.fetch_add(1, Ordering::SeqCst) + 1;
    c.max_active.fetch_max(now, Ordering::SeqCst);
    let mut guard = ActiveGuard { c: c.clone(), done: false };
    let pre = opts.latency_ms + if opts.prefill_chars_per_ms > 0 { (input_chars as u64) / opts.prefill_chars_per_ms } else { 0 };
    let tokens = opts.output_tokens.unwrap_or_else(|| (content.len() + thinking.len()).div_ceil(4)).max(1);
    let (tms, pen) = (opts.token_ms, opts.parallel_penalty);
    let token_delay = move |c: &Counters| {
        let act = c.active.load(Ordering::SeqCst).max(1) as f64;
        tms * (1.0 + pen * (act - 1.0))
    };
    if !stream {
        if pre > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(pre)).await;
        }
        if opts.token_ms > 0.0 {
            // Decode in a few steps so the parallel penalty follows load.
            let steps = 8usize;
            for _ in 0..steps {
                let ms = token_delay(&c) * tokens as f64 / steps as f64;
                tokio::time::sleep(std::time::Duration::from_micros((ms * 1000.0) as u64)).await;
            }
        }
        guard.done = true;
        drop(guard);
        drop(permit);
        let mut msg = json!({"role": "assistant", "content": content});
        if think {
            msg["thinking"] = json!(thinking);
        }
        return Json(json!({"model": model, "message": msg, "done": true})).into_response();
    }
    c.chat_stream.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<String, std::io::Error>>(16);
    let token_ms = opts.token_ms;
    tokio::spawn(async move {
        let _permit = permit;
        if pre > 0 {
            // Like Ollama: a closed connection stops the work at once.
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_millis(pre)) => {}
                _ = tx.closed() => return,
            }
        }
        let piece = |kind: &str, t: &str| {
            let mut m = json!({"role": "assistant", "content": ""});
            m[kind] = json!(t);
            format!("{}\n", json!({"model": model, "message": m, "done": false}))
        };
        let mut chunks: Vec<String> = vec![];
        for w in thinking.split_inclusive(' ') {
            chunks.push(piece("thinking", w));
        }
        for w in content.split_inclusive(' ') {
            chunks.push(piece("content", w));
        }
        for ch in chunks {
            if token_ms > 0.0 {
                tokio::time::sleep(std::time::Duration::from_micros((token_delay(&guard.c) * 1000.0 * 2.0) as u64)).await;
            }
            if tx.send(Ok(ch)).await.is_err() {
                return; // client went away: guard counts the abort
            }
        }
        let _ = tx.send(Ok(format!("{}\n", json!({"model": model, "message": {"role": "assistant", "content": ""}, "done": true, "done_reason": "stop"})))).await;
        guard.done = true;
        drop(guard);
    });
    let body = axum::body::Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|v| (v, rx)) }));
    ([(axum::http::header::CONTENT_TYPE, "application/x-ndjson")], body).into_response()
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
