//! HTTP API + static frontend. Binds to 127.0.0.1 by default.

use axum::{
    extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Path, Query, Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tower_http::services::{ServeDir, ServeFile};

use crate::config::Config;
use crate::db::{Db, Filters};
use rusqlite::OptionalExtension;
use crate::embed::{run_embedding, EmbedHandle};
use crate::llm::{ollama::Ollama, ChatMsg, LlmError};
use crate::messages::{channel_page, PageQuery};
use crate::privacy;
use crate::qdrant::Qdrant;
use crate::rag::{ask, AskError, AskRequest};
use crate::search::{search, SearchRequest};
use crate::summarizer::{self, Summarizer};

impl AppState {
    /// Config with Settings overrides applied.
    pub fn cfg(&self) -> Arc<Config> {
        let e = match self.db.conn() {
            Ok(c) => crate::settings::effective(&self.base, &c),
            Err(_) => (*self.base).clone(),
        };
        Arc::new(e)
    }
}

#[derive(Clone)]
pub struct AppState {
    /// Base config from config.toml / env. Handlers use `s.cfg()`, which adds
    /// the Settings overrides stored in SQLite.
    pub base: Arc<Config>,
    pub db: Db,
    pub embed: EmbedHandle,
    pub summ: Summarizer,
}


/// A requested row does not exist: HTTP 404 instead of 500.
#[derive(Debug)]
struct NotFound(String);
/// Regenerate on a conversation that has no answer yet: HTTP 409.
#[derive(Debug)]
struct NothingToRegenerate;
impl std::fmt::Display for NothingToRegenerate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Nothing to regenerate: this conversation has no answer yet.")
    }
}
impl std::error::Error for NothingToRegenerate {}
impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NotFound {}
fn not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<NotFound>().is_some() || is_no_rows(e)
}
fn is_no_rows(e: &anyhow::Error) -> bool {
    e.chain().any(|c| matches!(c.downcast_ref::<rusqlite::Error>(), Some(rusqlite::Error::QueryReturnedNoRows)))
}

pub struct ApiError {
    status: StatusCode,
    msg: String,
    extra: Option<Value>,
}

impl ApiError {
    fn new(status: StatusCode, msg: impl Into<String>) -> Self {
        Self { status, msg: msg.into(), extra: None }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({"error": self.msg});
        if let (Some(b), Some(extra)) = (body.as_object_mut(), self.extra.as_ref().and_then(|v| v.as_object())) {
            for (k, v) in extra {
                b.insert(k.clone(), v.clone());
            }
        }
        (self.status, Json(body)).into_response()
    }
}
impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        if let Some(n) = e.downcast_ref::<NothingToRegenerate>() {
            return ApiError::new(StatusCode::CONFLICT, n.to_string());
        }
        if is_no_rows(&e) {
            // Clean wording instead of SQLite's "Query returned no rows".
            return ApiError::new(StatusCode::NOT_FOUND, "Not found.");
        }
        if not_found(&e) {
            return ApiError::new(StatusCode::NOT_FOUND, format!("{e:#}"));
        }
        ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}
impl From<rusqlite::Error> for ApiError {
    fn from(e: rusqlite::Error) -> Self {
        if matches!(e, rusqlite::Error::QueryReturnedNoRows) {
            return ApiError::new(StatusCode::NOT_FOUND, "Not found.");
        }
        ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
    }
}
impl From<LlmError> for ApiError {
    fn from(e: LlmError) -> Self {
        let code = match e {
            LlmError::CloudDisabled | LlmError::NotOptedIn(_) | LlmError::NotConfirmed | LlmError::NoKey(_) => StatusCode::FORBIDDEN,
            LlmError::UnknownProvider(_) => StatusCode::BAD_REQUEST,
            LlmError::Request(_) => StatusCode::BAD_GATEWAY,
            LlmError::Cancelled => StatusCode::from_u16(499).unwrap_or(StatusCode::BAD_REQUEST),
        };
        ApiError::new(code, e.to_string())
    }
}
impl From<AskError> for ApiError {
    fn from(e: AskError) -> Self {
        match e {
            AskError::Llm(l) => l.into(),
            AskError::Other(o) => o.into(),
            AskError::Sql(o) => o.into(),
        }
    }
}


fn friendly_rejection(kind: &str, detail: &str) -> ApiError {
    // Raw serde text ("invalid type: string ...") is not useful to people.
    let mut detail = detail.replace("Failed to deserialize query string: ", "").replace("Failed to deserialize the JSON body into the target type: ", "");
    // "limit: invalid digit found in string" -> "limit: expected a number"
    if let Some((field, _)) = detail.split_once(": invalid digit found in string") {
        detail = format!("{field}: expected a number");
    }
    detail = detail.replace("invalid digit found in string", "expected a number");
    ApiError::new(StatusCode::BAD_REQUEST, format!("Could not read the {kind}: {detail}. Check the filter values (dates are sent as milliseconds, yes/no flags as true/false)."))
}

/// `Query` that reports errors as JSON `{error}` with a readable message.
pub struct Qs<T>(pub T);
impl<T, S> FromRequestParts<S> for Qs<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut axum::http::request::Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(v)) => Ok(Qs(v)),
            Err(e) => Err(friendly_rejection("request parameters", &e.body_text())),
        }
    }
}

/// `Json` that reports errors as JSON `{error}` with a readable message.
pub struct Js<T>(pub T);
impl<T, S> FromRequest<S> for Js<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;
    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(v)) => Ok(Js(v)),
            Err(e) => {
                let status = e.status();
                let mut err = friendly_rejection("request body", &e.body_text());
                if status == StatusCode::PAYLOAD_TOO_LARGE || status == StatusCode::UNSUPPORTED_MEDIA_TYPE {
                    err.status = status;
                }
                Err(err)
            }
        }
    }
}

type R<T> = Result<Json<T>, ApiError>;

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f).await.map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?.map_err(Into::into)
}

pub fn router(st: AppState) -> Router {
    let dist = st.cfg().server.frontend_dir.clone();
    let api = Router::new()
        .route("/health", get(health))
        .route("/guilds", get(guilds))
        .route("/channels/{id}/messages", get(messages))
        .route("/channels/{id}", axum::routing::delete(delete_channel))
        .route("/messages/{rowid}", get(message_ctx_raw))
        .route("/authors", get(authors))
        .route("/search", get(search_h))
        .route("/stats", get(stats_h))
        .route("/stats/narrative", post(narrative))
        .route("/ask", post(ask_h))
        .route("/ask/stream", post(ask_stream))
        .route("/ask/cancel/{run}", post(ask_cancel))
        .route("/conversations", get(conv_list))
        .route("/conversations/{id}", get(conv_get).post(conv_rename).delete(conv_delete))
        .route("/conversations/messages/{id}/feedback", post(conv_feedback))
        .route("/summaries", get(summaries))
        .route("/summaries/item", get(summary_item))
        .route("/summarizer/status", get(sum_status))
        .route("/summarizer/pause", post(sum_pause))
        .route("/summarizer/resume", post(sum_resume))
        .route("/summarizer/plan", post(sum_plan))
        .route("/summarizer/cancel", post(sum_cancel))
        .route("/summarizer/queue", get(sum_queue))
        .route("/summarizer/queue/all", post(sum_queue_all))
        .route("/summarizer/queue/order", post(sum_queue_order))
        .route("/summarizer/queue/hold", post(sum_queue_hold))
        .route("/summarizer/upgrade", post(sum_upgrade))
        .route("/summarizer/retry-failed", post(sum_retry_failed))
        .route("/embed/status", get(embed_status))
        .route("/embed/start", post(embed_start))
        .route("/cloud", get(cloud_status))
        .route("/cloud/optin/{channel}", post(cloud_optin))
        .route("/imports", get(imports))
        .route("/media/{rowid}/{idx}", get(media))
        .route("/settings", get(settings_get).post(settings_set))
        .route("/cloud/models", get(cloud_models))
        .route("/qdrant/prune", get(prune_preview).post(prune_apply));
    let index = dist.join("index.html");
    let dist_for_guard = dist.clone();
    let load_remote = st.cfg().media.load_remote;
    Router::new()
        .nest("/api", api)
        .fallback_service(ServeDir::new(&dist).not_found_service(ServeFile::new(index)))
        .layer(DefaultBodyLimit::max(1 << 20))
        .layer(axum::middleware::from_fn(move |req: Request, next: Next| {
            let dist = dist_for_guard.clone();
            async move { security(req, next, load_remote, dist).await }
        }))
        .with_state(st)
}

/// Header the frontend sends on every write. A cross-site page can't add a
/// custom header without a CORS preflight, which we never approve.
pub const CLIENT_HEADER: &str = "x-da-client";

/// Loopback host check, case-insensitive, ignoring a trailing dot
/// (`LOCALHOST.`, `[::1]:8484`).
pub fn host_ok(h: &str) -> bool {
    let h = h.trim();
    let host = if let Some(rest) = h.strip_prefix('[') {
        match rest.split_once(']') {
            Some((inner, after)) if after.is_empty() || (after.starts_with(':') && after[1..].chars().all(|c| c.is_ascii_digit())) => inner,
            _ => return false,
        }
    } else if h.matches(':').count() > 1 {
        h // bare IPv6 literal without brackets
    } else {
        match h.rsplit_once(':') {
            Some((a, port)) if port.chars().all(|c| c.is_ascii_digit()) => a,
            Some(_) => return false,
            None => h,
        }
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1")
}

/// DNS-rebinding, CSRF and content-security guard for every request.
/// True if `url_path` resolves (following symlinks) to something outside `dist`.
pub fn static_escapes(dist: &std::path::Path, url_path: &str) -> bool {
    let rel = url_path.trim_start_matches('/');
    let decoded = percent_decode(rel);
    if decoded.split('/').any(|c| c == "..") || decoded.contains('\\') || decoded.contains('\0') {
        return true;
    }
    let candidate = dist.join(&decoded);
    let Ok(real) = candidate.canonicalize() else { return false }; // missing -> SPA fallback
    let Ok(root) = dist.canonicalize() else { return false };
    !real.starts_with(&root)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub async fn security(req: Request, next: Next, load_remote: bool, dist: std::path::PathBuf) -> Response {
    let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    if !host_ok(host) {
        return (StatusCode::MISDIRECTED_REQUEST, "host not allowed").into_response();
    }
    let safe = matches!(*req.method(), Method::GET | Method::HEAD);
    if let Some(origin) = req.headers().get(header::ORIGIN).and_then(|o| o.to_str().ok()) {
        let o = origin.strip_prefix("http://").unwrap_or("");
        if !(origin.starts_with("http://") && host_ok(o) && o.eq_ignore_ascii_case(host)) {
            return (StatusCode::FORBIDDEN, "cross-origin request refused").into_response();
        }
    }
    if !safe && req.headers().get(CLIENT_HEADER).is_none() {
        return (StatusCode::FORBIDDEN, "missing x-da-client header").into_response();
    }
    // I5: static files must stay inside frontend/dist even through symlinks.
    if safe && !req.uri().path().starts_with("/api/") {
        if static_escapes(&dist, req.uri().path()) {
            return (StatusCode::NOT_FOUND, "not found").into_response();
        }
    }
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    let img = if load_remote { "img-src 'self' data: https://cdn.discordapp.com https://media.discordapp.net" } else { "img-src 'self' data:" };
    let csp = format!("default-src 'self'; {img}; connect-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; media-src 'self'; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'");
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_str(&csp).unwrap());
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.remove(header::ACCESS_CONTROL_ALLOW_ORIGIN);
    resp
}

async fn delete_channel(State(s): State<AppState>, Path(id): Path<String>) -> R<Value> {
    Ok(Json(json!(crate::admin::delete_chat(&s.cfg(), &s.db, &id).await?)))
}

async fn health(State(s): State<AppState>) -> R<Value> {
    let ol = Ollama::from_config(&s.cfg());
    let q = Qdrant::from_config(&s.cfg(), "windows");
    let (models, qok) = tokio::join!(ol.health(), q.healthy());
    let db = s.db.clone();
    let counts = blocking(move || {
        let c = db.conn()?;
        let m: i64 = c.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
        let ch: i64 = c.query_row("SELECT COUNT(*) FROM channels", [], |r| r.get(0))?;
        Ok((m, ch))
    })
    .await?;
    let htz = crate::tz::effective(&s.base, &s.db.conn()?);
    Ok(Json(json!({
        "messages": counts.0, "channels": counts.1,
        "ollama": {"ok": models.is_ok(), "url": s.cfg().ollama.url, "models": models.unwrap_or_default(),
                   "chat_model": s.cfg().ollama.chat_model, "embed_model": s.cfg().ollama.embed_model,
                   "summarizer_model": s.cfg().summarizer_model()},
        "qdrant": {"ok": qok, "url": s.cfg().qdrant.url, "collections": [s.cfg().collection("messages"), s.cfg().collection("windows")]},
        "media": {"load_remote": s.cfg().media.load_remote},
        "timezone": {"name": htz.name(), "offset_secs_now": htz.offset_at(crate::db::now_ms())},
    })))
}

async fn guilds(State(s): State<AppState>) -> R<Value> {
    let db = s.db.clone();
    Ok(Json(
        blocking(move || {
            let c = db.conn()?;
            let mut gs: Vec<Value> = c
                .prepare("SELECT id, name, icon_url FROM guilds ORDER BY CASE WHEN id='0' THEN 0 ELSE 1 END, name")?
                .query_map([], |r| Ok(json!({"id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?, "icon_url": r.get::<_, Option<String>>(2)?, "channels": []})))?
                .collect::<Result<_, _>>()?;
            let optin = privacy::opted_in(&c)?;
            let mut st = c.prepare(
                "SELECT ch.id, ch.guild_id, ch.name, ch.type, ch.category, ch.topic,
                        (SELECT COUNT(*) FROM messages m WHERE m.channel_id=ch.id), (SELECT MAX(ts) FROM messages m WHERE m.channel_id=ch.id)
                 FROM channels ch ORDER BY ch.category, ch.name",
            )?;
            let rows = st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(1)?,
                    json!({"id": r.get::<_, String>(0)?, "name": r.get::<_, String>(2)?, "type": r.get::<_, Option<String>>(3)?,
                           "category": r.get::<_, Option<String>>(4)?, "topic": r.get::<_, Option<String>>(5)?,
                           "message_count": r.get::<_, i64>(6)?, "last_ts": r.get::<_, Option<i64>>(7)?}),
                ))
            })?;
            for row in rows {
                let (gid, mut ch) = row?;
                ch["cloud_opt_in"] = json!(optin.contains(&ch["id"].as_str().unwrap_or("").to_string()));
                if let Some(g) = gs.iter_mut().find(|g| g["id"] == gid) {
                    g["channels"].as_array_mut().unwrap().push(ch);
                }
            }
            Ok(json!(gs))
        })
        .await?,
    ))
}

async fn messages(State(s): State<AppState>, Path(id): Path<String>, Qs(q): Qs<PageQuery>) -> R<Value> {
    let db = s.db.clone();
    Ok(Json(blocking(move || Ok(json!(channel_page(&db.conn()?, &id, &q)?))).await?))
}

/// Path segment parsed by hand so `/api/messages/abc` gets a JSON error
/// instead of axum's plain-text rejection.
async fn message_ctx_raw(State(s): State<AppState>, Path(raw): Path<String>) -> R<Value> {
    let rowid: i64 = raw.trim().parse().map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, format!("Message id must be a number, got {raw:?}.")))?;
    message_ctx(State(s), Path(rowid)).await
}

async fn message_ctx(State(s): State<AppState>, Path(rowid): Path<i64>) -> R<Value> {
    let db = s.db.clone();
    Ok(Json(
        blocking(move || {
            let c = db.conn()?;
            let ch: Option<String> = c.query_row("SELECT channel_id FROM messages WHERE rowid=?1", [rowid], |r| r.get(0)).optional()?;
            let Some(ch) = ch else { return Err(NotFound(format!("No message with id {rowid}.")).into()) };
            Ok(json!({"channel_id": ch, "messages": channel_page(&c, &ch, &PageQuery { around: Some(rowid), limit: Some(100), ..Default::default() })?}))
        })
        .await?,
    ))
}

#[derive(Deserialize)]
struct AuthorsQ {
    q: Option<String>,
    channel: Option<String>,
}
async fn authors(State(s): State<AppState>, Qs(q): Qs<AuthorsQ>) -> R<Value> {
    let db = s.db.clone();
    Ok(Json(
        blocking(move || {
            let c = db.conn()?;
            let like = format!("%{}%", q.q.unwrap_or_default());
            let mut st = c.prepare(
                "SELECT a.id, a.name, a.nickname, a.avatar_url, a.color, COUNT(m.rowid) n, a.roles_json FROM authors a JOIN messages m ON m.author_id=a.id
                 WHERE (a.name LIKE ?1 OR a.nickname LIKE ?1) AND (?2 IS NULL OR m.channel_id=?2)
                 GROUP BY a.id ORDER BY n DESC LIMIT 200",
            )?;
            let v: Vec<Value> = st
                .query_map(rusqlite::params![like, q.channel], |r| {
                    Ok(json!({"id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?, "nickname": r.get::<_, Option<String>>(2)?,
                              "avatar_url": r.get::<_, Option<String>>(3)?, "color": r.get::<_, Option<String>>(4)?, "messages": r.get::<_, i64>(5)?,
                              "roles": r.get::<_, Option<String>>(6)?.and_then(|s| serde_json::from_str::<Value>(&s).ok()).unwrap_or(json!([]))}))
                })?
                .collect::<Result<_, _>>()?;
            Ok(json!(v))
        })
        .await?,
    ))
}

async fn search_h(State(s): State<AppState>, Qs(q): Qs<SearchRequest>) -> R<Value> {
    Ok(Json(json!(search(&s.cfg(), &s.db, &q).await?)))
}

#[derive(Deserialize)]
struct StatsQ {
    #[serde(flatten)]
    f: Filters,
    bucket: Option<String>,
    #[serde(default, deserialize_with = "crate::db::lenient::opt_i64")]
    /// Accepted for compatibility and ignored: the timezone is a setting.
    #[allow(dead_code)]
    tz_offset_secs: Option<i64>,
}
async fn stats_h(State(s): State<AppState>, Qs(q): Qs<StatsQ>) -> R<Value> {
    let db = s.db.clone();
    let cfg = s.cfg().clone();
    Ok(Json(blocking(move || {
        let c = db.conn()?;
        let tz = crate::tz::effective(&cfg, &c);
        Ok(json!(crate::stats::compute(&c, &q.f, tz, q.bucket.as_deref())?))
    }).await?))
}

#[derive(Deserialize)]
struct NarrativeReq {
    #[serde(default)]
    filters: Filters,
    provider: Option<String>,
    #[serde(default)]
    confirm_cloud: bool,
}
async fn narrative(State(s): State<AppState>, Js(r): Js<NarrativeReq>) -> R<Value> {
    let mut f = r.filters.clone();
    let provider = {
        let c = s.db.conn()?;
        privacy::gate(&s.cfg(), &c, r.provider.as_deref(), r.confirm_cloud, &mut f)?
    };
    let db = s.db.clone();
    let cfg2 = s.cfg().clone();
    let f2 = f.clone();
    let digest = blocking(move || {
        let c = db.conn()?;
        let tz = crate::tz::effective(&cfg2, &c);
        Ok(crate::stats::digest(&crate::stats::compute(&c, &f2, tz, None)?))
    }).await?;
    let text = provider
        .chat(&[
            ChatMsg::system("You are a data analyst. Write a short, friendly narrative (3-6 short paragraphs, Markdown) about these Discord chat statistics. Only use the numbers given; point out patterns, peaks and notable people."),
            ChatMsg::user(digest.clone()),
        ])
        .await?;
    // Only aggregate numbers and names (no message text) are sent for narratives.
    Ok(Json(json!({"narrative": text, "provider": provider.label(), "left_machine": !provider.is_local(), "digest": digest})))
}

async fn ask_h(State(s): State<AppState>, Js(r): Js<AskRequest>) -> R<Value> {
    Ok(Json(json!(ask(&s.cfg(), &s.db, r).await?)))
}

/// Ask runs in progress, by run id, so the Stop button can cancel them.
static ASK_RUNS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, crate::cancel::Cancel>>> = std::sync::LazyLock::new(Default::default);
static ASK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Cancels the run when the response stream is dropped (client gone).
struct CancelOnDrop(crate::cancel::Cancel);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Streamed Ask (Fast or Smart) as server-sent events: meta, plan, step,
/// thinking, token, sources, warning, done, error. The question and the
/// answer (also a stopped, partial one) are saved in the conversation.
async fn ask_stream(State(s): State<AppState>, Js(req): Js<crate::agent::StreamRequest>) -> Result<Response, ApiError> {
    use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
    use crate::agent::{Event, Run};
    use crate::conversations as conv;
    let mut req = req;
    if !req.regenerate && req.question.trim().is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "Type a question first."));
    }
    if req.question.chars().count() > 4000 {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "The question is too long (4000 characters at most)."));
    }
    let mode = if req.mode.as_deref() == Some("smart") { "smart" } else { "fast" }.to_string();
    req.mode = Some(mode.clone());
    // Check the privacy gate before saving anything, so a refused cloud
    // request is a plain HTTP error.
    {
        let c = s.db.conn()?;
        let mut f = req.filters.clone();
        privacy::gate(&s.cfg(), &c, req.provider.as_deref(), req.confirm_cloud, &mut f)?;
    }
    let db = s.db.clone();
    let (q2, cid, regen, mode2) = (req.question.clone(), req.conversation_id, req.regenerate, mode.clone());
    let (conv_id, question, history, user_msg_id, regen_old) = blocking(move || {
        let c = db.conn()?;
        let mut user_msg_id: Option<i64> = None;
        let id = match cid {
            Some(id) if conv::exists(&c, id)? => id,
            Some(_) => return Err(NotFound("conversation not found".into()).into()),
            None => conv::create(&c, &conv::title_from(&q2), &mode2)?,
        };
        let mut regen_old: Option<i64> = None;
        let question = if regen {
            // Keep the old answer in place; it is swapped for the new one only
            // when the new one is saved (success or a user Stop).
            let (q, aid) = conv::last_answered(&c, id)?.ok_or(NothingToRegenerate)?;
            regen_old = Some(aid);
            q
        } else {
            // Retry of a question whose answer failed (the last message is
            // that unanswered question): reuse it instead of saving it twice.
            let last: Option<(i64, String, String)> = c
                .query_row("SELECT id, role, content FROM conv_messages WHERE conversation_id=?1 ORDER BY id DESC LIMIT 1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;
            match last {
                Some((lid, role, content)) if role == "user" && content == q2 => user_msg_id = Some(lid),
                _ => user_msg_id = Some(conv::add_user(&c, id, &q2, &mode2)?),
            }
            q2
        };
        let mut h = conv::history(&c, id)?;
        // history() pairs answered questions only; the new question is not in it.
        h.retain(|t| !t.question.is_empty());
        if regen_old.is_some() {
            // The answer being regenerated is not earlier history.
            h.pop();
        }
        Ok((id, question, h, user_msg_id, regen_old))
    })
    .await?;
    req.question = question;
    let run_id = format!("r{}-{}", crate::db::now_ms(), ASK_SEQ.fetch_add(1, Ordering::SeqCst));
    let cancel = crate::cancel::Cancel::new();
    ASK_RUNS.lock().unwrap().insert(run_id.clone(), cancel.clone());
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
    let cfg = s.cfg();
    let db = s.db.clone();
    let summ = s.summ.clone();
    let (rid, c2) = (run_id.clone(), cancel.clone());
    tokio::spawn(async move {
        let t0 = std::time::Instant::now();
        let partial_text: crate::agent::PartialText = Default::default();
        let run = Run { cfg: &cfg, db: &db, cancel: c2.clone(), tx: tx.clone(), guard: &summ, partial_text: partial_text.clone() };
        let r = run.go(&req, &history, Some(conv_id), &rid).await;
        let (out, err) = match r {
            Ok(o) => (o, None),
            Err((e, o)) => {
                if crate::agent::is_cancel(&e) {
                    let mut o = Outcome2::stopped(o);
                    if o.answer.trim().is_empty() {
                        // Stop: keep the text that was already streamed.
                        let streamed = partial_text.lock().unwrap().clone();
                        o.answer = crate::citations::clamp_citations(streamed.trim_end(), o.sources.len());
                    }
                    (o, None)
                } else {
                    (o, Some(crate::llm::secret::redact(&e.to_string(), &cfg.all_keys())))
                }
            }
        };
        let elapsed = t0.elapsed().as_millis() as u64;
        let mut message_id = None;
        // Regenerate: the old answer is replaced only by a finished new answer
        // or one the user stopped; an error keeps the old answer as it was.
        // A regenerate stopped before anything was streamed keeps the old
        // answer rather than replacing it with nothing.
        let regen_empty_stop = regen_old.is_some() && out.stopped && out.answer.trim().is_empty();
        if (err.is_none() && !regen_empty_stop) || (regen_old.is_none() && !out.answer.is_empty()) {
            let c = db.conn();
            if let Ok(mut c) = c {
                let plan = out.plan.as_deref();
                message_id = if let Some(old_id) = regen_old {
                    conv::swap_answer(
                        &mut c,
                        conv_id,
                        old_id,
                        &out.answer,
                        req.mode.as_deref().unwrap_or("fast"),
                        &out.provider,
                        &json!(out.sources),
                        &json!(out.steps),
                        &out.thinking,
                        out.stopped,
                        elapsed,
                        &out.scope,
                        &out.warnings,
                        plan,
                    )
                    .ok()
                } else {
                    conv::add_assistant(
                    &c,
                    conv_id,
                    &out.answer,
                    req.mode.as_deref().unwrap_or("fast"),
                    &out.provider,
                    &json!(out.sources),
                    &json!(out.steps),
                    &out.thinking,
                    out.stopped,
                    elapsed,
                    &out.scope,
                    &out.warnings,
                    plan,
                    )
                    .ok()
                };
            }
        }
        if err.is_some() && message_id.is_none() && regen_old.is_none() {
            // Failed with no answer: drop the question saved for this run, so
            // the history does not fill with unanswered duplicates.
            if let (Some(uid), Ok(c)) = (user_msg_id, db.conn()) {
                let _ = c.execute(
                    "DELETE FROM conv_messages WHERE id=?1 AND role='user' AND NOT EXISTS (
                       SELECT 1 FROM conv_messages a WHERE a.conversation_id=?2 AND a.id>?1)",
                    rusqlite::params![uid, conv_id],
                );
            }
        }
        match err {
            Some(m) => {
                let _ = tx.send(Event::Error { message: m });
            }
            None => {
                let _ = tx.send(Event::Done { answer: out.answer, sources: out.sources, steps: out.steps, elapsed_ms: elapsed, message_id, stopped: out.stopped });
            }
        }
        ASK_RUNS.lock().unwrap().remove(&rid);
    });
    let guard = CancelOnDrop(cancel);
    let stream = futures_util::stream::unfold((rx, guard), |(mut rx, g)| async move {
        let e = rx.recv().await?;
        let name = match &e {
            Event::Meta { .. } => "meta",
            Event::Plan { .. } => "plan",
            Event::Step { .. } => "step",
            Event::Thinking { .. } => "thinking",
            Event::Token { .. } => "token",
            Event::Sources { .. } => "sources",
            Event::Warning { .. } => "warning",
            Event::Done { .. } => "done",
            Event::Error { .. } => "error",
        };
        let ev = SseEvent::default().event(name).data(serde_json::to_string(&e).unwrap_or_default());
        Some((Ok::<_, std::convert::Infallible>(ev), (rx, g)))
    });
    let mut resp = Sse::new(stream).keep_alive(KeepAlive::default()).into_response();
    resp.headers_mut().insert("x-da-conversation", HeaderValue::from_str(&conv_id.to_string()).unwrap());
    resp.headers_mut().insert("x-da-run", HeaderValue::from_str(&run_id).unwrap());
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    Ok(resp)
}

struct Outcome2;
impl Outcome2 {
    fn stopped(mut o: crate::agent::Outcome) -> crate::agent::Outcome {
        o.stopped = true;
        o
    }
}

async fn ask_cancel(Path(run): Path<String>) -> R<Value> {
    let c = ASK_RUNS.lock().unwrap().get(&run).cloned();
    match c {
        Some(c) => {
            c.cancel();
            Ok(Json(json!({"cancelled": true})))
        }
        None => Ok(Json(json!({"cancelled": false}))),
    }
}

async fn conv_list(State(s): State<AppState>) -> R<Value> {
    let db = s.db.clone();
    Ok(Json(json!({"conversations": blocking(move || crate::conversations::list(&db.conn()?)).await?})))
}
async fn conv_get(State(s): State<AppState>, Path(id): Path<i64>) -> R<Value> {
    let db = s.db.clone();
    let (exists, msgs) = blocking(move || {
        let c = db.conn()?;
        Ok((crate::conversations::exists(&c, id)?, crate::conversations::messages(&c, id)?))
    })
    .await?;
    if !exists {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "conversation not found"));
    }
    Ok(Json(json!({"id": id, "messages": msgs})))
}
#[derive(Deserialize)]
struct Rename {
    title: String,
}
async fn conv_rename(State(s): State<AppState>, Path(id): Path<i64>, Js(b): Js<Rename>) -> R<Value> {
    let db = s.db.clone();
    let ok = blocking(move || crate::conversations::rename(&db.conn()?, id, &b.title)).await?;
    if !ok {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "conversation not found"));
    }
    Ok(Json(json!({"ok": ok})))
}
/// Deleting a conversation is idempotent on purpose: a missing id still
/// returns 200 `{"ok": false}`, because the requested end state (no such
/// conversation) already holds, and a retried or double-clicked delete should
/// not surface an error.
async fn conv_delete(State(s): State<AppState>, Path(id): Path<i64>) -> R<Value> {
    let db = s.db.clone();
    let ok = blocking(move || crate::conversations::delete(&db.conn()?, id)).await?;
    Ok(Json(json!({"ok": ok})))
}
#[derive(Deserialize)]
struct Feedback {
    value: i64,
}
async fn conv_feedback(State(s): State<AppState>, Path(id): Path<i64>, Js(b): Js<Feedback>) -> R<Value> {
    let db = s.db.clone();
    let ok = blocking(move || crate::conversations::feedback(&db.conn()?, id, b.value)).await?;
    if !ok {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "message not found"));
    }
    Ok(Json(json!({"ok": ok})))
}

#[derive(Deserialize)]
struct SumQ {
    channel: Option<String>,
    level: Option<String>,
    guild: Option<String>,
}
async fn summaries(State(s): State<AppState>, Qs(q): Qs<SumQ>) -> R<Value> {
    let db = s.db.clone();
    Ok(Json(
        blocking(move || {
            let c = db.conn()?;
            let mut st = c.prepare(
                "SELECT j.channel_id, ch.name, j.level, j.period, j.status, j.period_start, j.period_end, s.path, j.error,
                        CASE WHEN s.content IS NULL THEN NULL ELSE substr(s.content, 1, 400) END
                 FROM summary_jobs j LEFT JOIN summaries s ON s.channel_id=j.channel_id AND s.level=j.level AND s.period=j.period
                 LEFT JOIN channels ch ON ch.id=j.channel_id
                 WHERE (?1 IS NULL OR j.channel_id=?1) AND (?2 IS NULL OR j.level=?2) AND (?3 IS NULL OR ch.guild_id=?3)
                 ORDER BY j.period_start DESC, CASE j.level WHEN 'month' THEN 0 WHEN 'week' THEN 1 ELSE 2 END LIMIT 2000",
            )?;
            let v: Vec<Value> = st
                .query_map(rusqlite::params![q.channel, q.level, q.guild], |r| {
                    Ok(json!({"channel_id": r.get::<_, String>(0)?, "channel_name": r.get::<_, Option<String>>(1)?, "level": r.get::<_, String>(2)?,
                              "period": r.get::<_, String>(3)?, "status": r.get::<_, String>(4)?, "period_start": r.get::<_, i64>(5)?,
                              "period_end": r.get::<_, i64>(6)?, "path": r.get::<_, Option<String>>(7)?, "error": r.get::<_, Option<String>>(8)?,
                              "preview": r.get::<_, Option<String>>(9)?}))
                })?
                .collect::<Result<_, _>>()?;
            Ok(json!(v))
        })
        .await?,
    ))
}

#[derive(Deserialize)]
struct SumItemQ {
    channel: String,
    level: String,
    period: String,
}
async fn summary_item(State(s): State<AppState>, Qs(q): Qs<SumItemQ>) -> R<Value> {
    let db = s.db.clone();
    Ok(Json(
        blocking(move || {
            let c = db.conn()?;
            let v = c.query_row(
                "SELECT content, path, model, created_at, data_json FROM summaries WHERE channel_id=?1 AND level=?2 AND period=?3",
                rusqlite::params![q.channel, q.level, q.period],
                |r| {
                    let data: Option<Value> = r.get::<_, Option<String>>(4)?.and_then(|j| serde_json::from_str(&j).ok());
                    Ok(json!({"content": r.get::<_, String>(0)?, "path": r.get::<_, String>(1)?, "model": r.get::<_, Option<String>>(2)?, "created_at": r.get::<_, Option<i64>>(3)?, "data": data}))
                },
            )?;
            Ok(v)
        })
        .await?,
    ))
}

async fn sum_status(State(s): State<AppState>) -> R<Value> {
    let db = s.db.clone();
    let conc = s.cfg().summarizer.concurrency.clamp(1, 8);
    let (counts, paused, cancelled, queue, avg) = blocking(move || {
        let c = db.conn()?;
        let paused = summarizer::is_paused(&c)?;
        let cancelled = paused && summarizer::is_cancelled(&c)?;
        Ok((summarizer::counts(&c)?, paused, cancelled, summarizer::queue(&c, conc)?, summarizer::avg_job_secs(&c)?))
    })
    .await?;
    let mut st = s.summ.status.lock().unwrap().clone();
    st.counts = counts;
    st.paused = paused;
    let left: i64 = queue.iter().filter(|q| !q.held).map(|q| q.pending + q.running).sum();
    let eta = avg.map(|a| (left as f64 * a / conc as f64).ceil() as i64);
    let ss = &s.summ.stats;
    let stats = json!({
        "llm_calls": ss.llm_calls.load(Ordering::SeqCst), "cache_hits": ss.cache_hits.load(Ordering::SeqCst),
        "trivial": ss.trivial.load(Ordering::SeqCst), "reused": ss.reused.load(Ordering::SeqCst),
        "fallbacks": ss.fallbacks.load(Ordering::SeqCst), "retries": ss.retries.load(Ordering::SeqCst),
    });
    let cfg = s.cfg();
    Ok(Json(json!({
        "status": st, "delay_ms": cfg.summarizer.delay_ms, "concurrency": conc, "model": cfg.summarizer_model(),
        "local_only": !(cfg.summarizer.use_cloud && cfg.cloud.enabled), "use_cloud": cfg.summarizer.use_cloud,
        "queue": queue, "remaining_jobs": left, "eta_secs": eta, "avg_job_secs": avg, "stats": stats,
        "prompt_version": summarizer::PROMPT_VERSION, "cancelled": cancelled,
    })))
}
async fn sum_pause(State(s): State<AppState>) -> R<Value> {
    let c = s.db.conn()?;
    summarizer::set_paused(&c, true)?;
    summarizer::set_cancelled(&c, false)?;
    Ok(Json(json!({"paused": true})))
}
async fn sum_resume(State(s): State<AppState>) -> R<Value> {
    let c = s.db.conn()?;
    summarizer::set_paused(&c, false)?;
    summarizer::set_cancelled(&c, false)?;
    Ok(Json(json!({"paused": false})))
}
/// Stop the model requests in flight now and pause.
async fn sum_cancel(State(s): State<AppState>) -> R<Value> {
    s.summ.cancel_now()?;
    Ok(Json(json!({"paused": true, "cancelled": true})))
}
async fn sum_queue(State(s): State<AppState>) -> R<Value> {
    let db = s.db.clone();
    let conc = s.cfg().summarizer.concurrency.clamp(1, 8);
    Ok(Json(json!({"queue": blocking(move || summarizer::queue(&db.conn()?, conc)).await?})))
}
async fn sum_queue_all(State(s): State<AppState>) -> R<Value> {
    let db = s.db.clone();
    let n = blocking(move || summarizer::queue_all(&db.conn()?)).await?;
    Ok(Json(json!({"added": n, "paused": false})))
}
#[derive(Deserialize)]
struct QueueOrder {
    channels: Vec<String>,
}
async fn sum_queue_order(State(s): State<AppState>, Js(q): Js<QueueOrder>) -> R<Value> {
    if q.channels.len() > 10_000 {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "too many channels"));
    }
    let db = s.db.clone();
    blocking(move || summarizer::queue_order(&db.conn()?, &q.channels)).await?;
    Ok(Json(json!({"ok": true})))
}
#[derive(Deserialize)]
struct QueueHold {
    channel: String,
    held: bool,
}
async fn sum_queue_hold(State(s): State<AppState>, Js(q): Js<QueueHold>) -> R<Value> {
    let db = s.db.clone();
    blocking(move || summarizer::set_held(&db.conn()?, &q.channel, q.held)).await?;
    Ok(Json(json!({"ok": true})))
}
/// Regenerate summaries from before the structured format.
async fn sum_upgrade(State(s): State<AppState>) -> R<Value> {
    let db = s.db.clone();
    Ok(Json(json!({"requeued": blocking(move || summarizer::upgrade_old(&db.conn()?)).await?})))
}
/// "Retry failed": error jobs back to pending, attempts reset, stored loop
/// escalation kept. Running jobs are not touched.
async fn sum_retry_failed(State(s): State<AppState>) -> R<Value> {
    let db = s.db.clone();
    let (n, paused) = blocking(move || {
        let c = db.conn()?;
        Ok((summarizer::retry_failed(&c)?, summarizer::is_paused(&c)?))
    })
    .await?;
    Ok(Json(json!({"requeued": n, "paused": paused})))
}
async fn sum_plan(State(s): State<AppState>) -> R<Value> {
    let db = s.db.clone();
    let cfg = s.cfg().clone();
    Ok(Json(blocking(move || {
        let mut c = db.conn()?;
        let tz = crate::tz::effective(&cfg, &c);
        Ok(json!(summarizer::plan(&mut c, tz)?))
    }).await?))
}

async fn embed_status(State(s): State<AppState>) -> R<Value> {
    let st = s.embed.status.lock().unwrap().clone();
    let db = s.db.clone();
    let model = s.cfg().embed_model_tag();
    let (t, d, sk) = blocking(move || Ok((crate::embed::counts(&db, &model)?, crate::embed::skipped_total(&db, &model)?)).map(|((t, d), sk)| (t, d, sk))).await?;
    Ok(Json(json!({"running": s.embed.active.load(Ordering::SeqCst), "total_chunks": t, "embedded_chunks": d, "skipped_chunks": sk, "truncated": st.truncated, "skipped": st.skipped, "last_error": st.last_error, "model": s.cfg().embed_model_tag(), "collections": [s.cfg().collection("messages"), s.cfg().collection("windows")]})))
}

#[derive(Deserialize, Default)]
struct EmbedStart {
    #[serde(default)]
    rebuild: bool,
}
async fn embed_start(State(s): State<AppState>, body: Option<Json<EmbedStart>>) -> R<Value> {
    if s.embed.active.load(Ordering::SeqCst) {
        return Ok(Json(json!({"started": false, "reason": "already running"})));
    }
    let rebuild = body.map(|b| b.0.rebuild).unwrap_or(false);
    let st = s.clone();
    tokio::spawn(async move {
        if let Err(e) = run_embedding(&st.cfg(), &st.db, &st.embed, rebuild, None).await {
            tracing::warn!("embedding failed: {e:#}");
        }
    });
    Ok(Json(json!({"started": true})))
}

async fn prune_preview(State(s): State<AppState>) -> R<Value> {
    Ok(Json(json!(crate::admin::prune_collections(&s.cfg(), false).await?)))
}

#[derive(Deserialize, Default)]
struct PruneReq {
    #[serde(default)]
    confirm: bool,
}
async fn prune_apply(State(s): State<AppState>, Js(b): Js<PruneReq>) -> R<Value> {
    if !b.confirm {
        return Err(ApiError {
            status: StatusCode::CONFLICT,
            msg: "Dropping unused Qdrant collections needs confirm=true.".into(),
            extra: Some(json!({"code": "needs_confirm"})),
        });
    }
    Ok(Json(json!(crate::admin::prune_collections(&s.cfg(), true).await?)))
}

async fn settings_get(State(s): State<AppState>) -> R<Value> {
    let db = s.db.clone();
    let base = s.base.clone();
    Ok(Json(blocking(move || {
        let c = db.conn()?;
        crate::settings::view(&base, &c)
    })
    .await?))
}

async fn settings_set(State(s): State<AppState>, Js(p): Js<crate::settings::SettingsPatch>) -> R<Value> {
    let db = s.db.clone();
    let base = s.base.clone();
    match tokio::task::spawn_blocking(move || {
        let mut c = db.conn()?;
        crate::settings::apply(&base, &mut c, &p)
    })
    .await
    .map_err(|e| anyhow::anyhow!("task failed: {e}"))?
    {
        Ok(v) => Ok(Json(v)),
        Err(e) => {
            if let Some(n) = e.downcast_ref::<crate::settings::NeedsRebuild>() {
                return Err(ApiError {
                    status: StatusCode::CONFLICT,
                    msg: format!("{n}"),
                    extra: Some(json!({"code": "needs_rebuild", "timezone": n.target, "summaries_timezone": n.planned, "day_groups_changed": n.day_groups_changed})),
                });
            }
            Err(ApiError::new(StatusCode::BAD_REQUEST, format!("{e:#}")))
        }
    }
}

#[derive(Deserialize, Default)]
struct CatalogQ {
    provider: Option<String>,
    q: Option<String>,
    /// Contact the provider now (otherwise serve the cached list).
    #[serde(default, deserialize_with = "crate::db::lenient::opt_bool")]
    refresh: Option<bool>,
}

/// Model catalog for a cloud provider. Listing models sends no chat text, but
/// it is still a call to a cloud service, so it is refused while
/// `cloud.enabled` is false; then only a cached list (if any) is returned.
async fn cloud_models(State(s): State<AppState>, Qs(q): Qs<CatalogQ>) -> R<Value> {
    let cfg = s.cfg();
    let provider = q.provider.clone().unwrap_or_else(|| cfg.cloud.default_provider.clone());
    if !cfg.cloud.providers.contains_key(&provider) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, format!("Unknown cloud provider {provider:?}")));
    }
    let cached = crate::llm::catalog::read_cache(&cfg, &provider);
    let refresh = q.refresh.unwrap_or(false);
    let mut note = None;
    let mut source = "cache";
    let cat = if refresh {
        if !cfg.cloud.enabled {
            note = Some("Cloud AI is off, so the model list was not downloaded. Turn on cloud.enabled in config.local.toml to load it, or type a model id.".to_string());
            cached
        } else {
            match crate::llm::catalog::fetch(&cfg, &provider).await {
                Ok(c) => {
                    source = "network";
                    Some(c)
                }
                Err(e) => {
                    note = Some(format!("Could not load the model list: {e}. You can type a model id instead."));
                    cached
                }
            }
        }
    } else {
        cached
    };
    let (models, fetched_at, stale) = match &cat {
        Some(c) => {
            let m: Vec<_> = crate::llm::catalog::search(c, q.q.as_deref().unwrap_or("")).into_iter().take(500).cloned().collect();
            (m, Some(c.fetched_at), crate::llm::catalog::stale(c))
        }
        None => (vec![], None, false),
    };
    let total = cat.as_ref().map(|c| c.models.len()).unwrap_or(0);
    Ok(Json(json!({
        "provider": provider, "cloud_enabled": cfg.cloud.enabled, "source": if cat.is_some() { source } else { "none" },
        "fetched_at": fetched_at, "stale": stale, "total": total, "models": models, "note": note,
    })))
}

async fn cloud_status(State(s): State<AppState>) -> R<Value> {
    let providers: Vec<Value> = s.cfg()
        .cloud
        .providers
        .iter()
        .map(|(n, p)| json!({"name": n, "model": p.model, "base_url": p.base_url, "key_configured": s.cfg().provider_key(n).is_some()}))
        .collect();
    let opted = privacy::opted_in(&s.db.conn()?)?;
    Ok(Json(json!({"enabled": s.cfg().cloud.enabled, "providers": providers, "opted_in_channels": opted})))
}

#[derive(Deserialize)]
struct OptIn {
    enabled: bool,
}
async fn cloud_optin(State(s): State<AppState>, Path(ch): Path<String>, Js(b): Js<OptIn>) -> R<Value> {
    privacy::set_opt_in(&s.db.conn()?, &ch, b.enabled)?;
    Ok(Json(json!({"channel": ch, "enabled": b.enabled})))
}

async fn imports(State(s): State<AppState>) -> R<Value> {
    let db = s.db.clone();
    Ok(Json(
        blocking(move || {
            let c = db.conn()?;
            let v: Vec<Value> = c
                .prepare("SELECT path, status, messages_done, channel_id, started_at, finished_at, error FROM import_files ORDER BY path")?
                .query_map([], |r| {
                    Ok(json!({"path": r.get::<_, String>(0)?, "status": r.get::<_, String>(1)?, "messages": r.get::<_, i64>(2)?, "channel_id": r.get::<_, Option<String>>(3)?,
                              "started_at": r.get::<_, Option<i64>>(4)?, "finished_at": r.get::<_, Option<i64>>(5)?, "error": r.get::<_, Option<String>>(6)?}))
                })?
                .collect::<Result<_, _>>()?;
            Ok(json!(v))
        })
        .await?,
    ))
}

/// Serve a locally downloaded attachment (DiscordChatExporter `--media`).
///
/// Only files inside a recorded import root (the folder the user passed to
/// `import`, for imports that succeeded) are served. Both the file and the
/// roots are canonicalized, so a symlink inside an export folder that points
/// outside is refused. An attachment whose `url` is remote is treated as
/// remote even if it carries a `localPath`. Only media types are served, as
/// `inline` with `nosniff`.
async fn media(State(s): State<AppState>, Path((rowid, idx)): Path<(i64, usize)>) -> Result<Response, ApiError> {
    let db = s.db.clone();
    let (bytes, mime) = blocking(move || {
        let c = db.conn()?;
        let (att, channel, import_path): (Option<String>, String, Option<String>) =
            c.query_row("SELECT attachments_json, channel_id, import_path FROM messages WHERE rowid=?1", [rowid], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        let v: Vec<Value> = att.and_then(|a| serde_json::from_str(&a).ok()).unwrap_or_default();
        let a = v.get(idx).ok_or_else(|| anyhow::anyhow!("no local file"))?;
        let url = a.get("url").and_then(|u| u.as_str()).unwrap_or("").trim().to_ascii_lowercase();
        if url.starts_with("http://") || url.starts_with("https://") || url.starts_with("//") {
            anyhow::bail!("remote attachment");
        }
        let p = a.get("localPath").and_then(|p| p.as_str()).ok_or_else(|| anyhow::anyhow!("no local file"))?;
        let p = std::fs::canonicalize(p)?;
        let roots = crate::db::media_roots_for_message(&c, import_path.as_deref(), &channel)?;
        let inside = roots.iter().filter_map(|r| std::fs::canonicalize(r).ok()).any(|r| p.starts_with(&r));
        if !inside {
            anyhow::bail!("path outside imported export folders");
        }
        // Legacy messages (no import_path) in a channel with several imports
        // fall back to all of that channel's roots. Old drafts could store an
        // export-supplied localPath, so also require that the stored path is
        // the attachment's own relative url resolved somewhere (the url must
        // be a safe relative path, and localPath must end with it).
        if import_path.as_deref().map(|p| p.is_empty()).unwrap_or(true) {
            let raw_url = a.get("url").and_then(|u| u.as_str()).unwrap_or("").replace("%20", " ");
            let rel = std::path::Path::new(&raw_url);
            let safe = !raw_url.is_empty()
                && rel.is_relative()
                && !raw_url.starts_with('/')
                && !raw_url.starts_with('\\')
                && !rel.components().any(|c| {
                    matches!(c, std::path::Component::ParentDir | std::path::Component::RootDir | std::path::Component::Prefix(_) | std::path::Component::CurDir)
                });
            if !safe || !p.ends_with(rel) {
                anyhow::bail!("stored localPath does not match the attachment url");
            }
        }
        if !p.is_file() {
            anyhow::bail!("not a file");
        }
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        let mime = media_mime(&ext).ok_or_else(|| anyhow::anyhow!("not a media file"))?;
        Ok((std::fs::read(&p)?, mime))
    })
    .await
    .map_err(|e| ApiError::new(StatusCode::NOT_FOUND, e.msg))?;
    Ok((
        [
            (header::CONTENT_TYPE, mime),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CONTENT_DISPOSITION, "inline"),
        ],
        bytes,
    )
        .into_response())
}

fn media_mime(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "ogg" | "oga" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        _ => return None,
    })
}

pub async fn serve(cfg: Config) -> anyhow::Result<()> {
    let db = Db::open(&cfg.db_path())?;
    let n = crate::llm::catalog::cleanup_tmp(&cfg);
    if n > 0 {
        tracing::info!("removed {n} leftover catalog temp file(s)");
    }
    let embed = EmbedHandle::default();
    let summ = Summarizer::new(cfg.clone(), db.clone(), embed.active.clone());
    let st = AppState { base: Arc::new(cfg.clone()), db, embed, summ: summ.clone() };
    // Validate the bind and take the port before touching summary jobs, so a
    // refused second `serve` never re-queues a live serve's running jobs.
    let bind_host = cfg.server.bind.rsplit_once(':').map(|(h, _)| h.trim_matches(|c| c == '[' || c == ']')).unwrap_or("");
    if !matches!(bind_host, "127.0.0.1" | "localhost" | "::1") {
        anyhow::bail!("server.bind must be a loopback address (got {}); this app has no login", cfg.server.bind);
    }
    let l = tokio::net::TcpListener::bind(&cfg.server.bind).await?;
    if cfg.summarizer.autostart {
        let (recovered, plan) = summ.startup()?;
        tracing::info!("summarizer: re-queued {recovered} interrupted jobs; plan {plan:?}");
        // One worker loop; it runs `concurrency` jobs at once. A cancel ends
        // a run (and pauses); the loop starts the next one, which waits.
        let s = summ.clone();
        tokio::spawn(async move {
            while !s.stop.load(Ordering::SeqCst) {
                if let Err(e) = s.run(false, None).await {
                    tracing::warn!("summarizer stopped: {e:#}");
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
        });
    }
    let app = router(st);
    tracing::info!("listening on http://{}", l.local_addr()?);
    axum::serve(l, app).await?;
    Ok(())
}
