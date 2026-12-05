use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path as AxumPath, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, watch};
use url::Url;

use crate::auth::{check_auth, header_str, verify_jwt};
use crate::chunk_store::now_ms;
use crate::http_utils::read_json_body;
use crate::proxy::FORWARD_HEADER_STRIP_LIST;
use crate::state::AppState;

pub const PROXY_STREAM_DEFAULT_TIMEOUT_MS: u64 = 600_000;
pub const PROXY_STREAM_MAX_TIMEOUT_MS: u64 = 3_600_000;
pub const PROXY_STREAM_DEFAULT_HEARTBEAT_SEC: u64 = 15;
pub const PROXY_STREAM_HEARTBEAT_MIN_SEC: u64 = 5;
pub const PROXY_STREAM_HEARTBEAT_MAX_SEC: u64 = 60;
pub const PROXY_STREAM_GC_INTERVAL_MS: u64 = 60_000;
pub const PROXY_STREAM_DONE_GRACE_MS: i64 = 30_000;
pub const PROXY_STREAM_MAX_ACTIVE_JOBS: usize = 64;
pub const PROXY_STREAM_MAX_PENDING_EVENTS: usize = 512;
pub const PROXY_STREAM_MAX_PENDING_BYTES: usize = 2 * 1024 * 1024;
pub const PROXY_STREAM_MAX_BODY_BASE64_BYTES: usize = 8 * 1024 * 1024;

pub fn is_private_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, d] = ip.octets();
    if a == 10 || a == 127 || a == 0 {
        return true;
    }
    if a == 192 && b == 168 {
        return true;
    }
    if a == 172 && (16..=31).contains(&b) {
        return true;
    }
    if a == 169 && b == 254 {
        return !(c == 169 && d == 254);
    }
    false
}

fn decode_hex_mapped_ipv4(mapped: &str) -> Option<Ipv4Addr> {
    let (hi_s, lo_s) = mapped.split_once(':')?;
    if lo_s.contains(':') {
        return None;
    }
    let hi = u16::from_str_radix(hi_s, 16).ok()?;
    let lo = u16::from_str_radix(lo_s, 16).ok()?;
    Some(Ipv4Addr::new(
        ((hi >> 8) & 0xff) as u8,
        (hi & 0xff) as u8,
        ((lo >> 8) & 0xff) as u8,
        (lo & 0xff) as u8,
    ))
}

pub fn is_local_network_host(hostname: &str) -> bool {
    let trimmed = hostname.trim();
    if trimmed.is_empty() {
        return false;
    }
    let bare = if trimmed.starts_with('[') && trimmed.ends_with(']') {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    let lower = bare.to_ascii_lowercase();
    let without_dot = lower.trim_end_matches('.');
    let normalized = without_dot.split('%').next().unwrap_or("");
    if normalized.is_empty() {
        return false;
    }
    if normalized == "localhost" || normalized == "::1" || normalized.ends_with(".local") {
        return true;
    }
    if !normalized.contains('.')
        && normalized
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return true;
    }
    if let Ok(v4) = normalized.parse::<Ipv4Addr>() {
        return is_private_ipv4(v4);
    }
    if let Some(mapped) = normalized.strip_prefix("::ffff:") {
        if let Ok(v4) = mapped.parse::<Ipv4Addr>() {
            return is_private_ipv4(v4);
        }
        if let Some(v4) = decode_hex_mapped_ipv4(mapped) {
            return is_private_ipv4(v4);
        }
    }
    if let Ok(v6) = normalized.parse::<Ipv6Addr>() {
        if v6.is_loopback() {
            return true;
        }
        if let Some(v4) = v6.to_ipv4_mapped() {
            return is_private_ipv4(v4);
        }
        let seg0 = v6.segments()[0];
        if (seg0 & 0xfe00) == 0xfc00 {
            return true;
        }
        if (seg0 & 0xffc0) == 0xfe80 {
            return true;
        }
    }
    false
}

pub fn sanitize_target_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parsed = Url::parse(trimmed).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?;
    if !is_local_network_host(host) {
        return None;
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    Some(parsed.to_string())
}

fn normalize_timeout_ms(v: Option<f64>) -> u64 {
    let Some(n) = v.filter(|x| x.is_finite() && *x > 0.0) else {
        return PROXY_STREAM_DEFAULT_TIMEOUT_MS;
    };
    let parsed = (n.floor() as u64).max(1);
    parsed.min(PROXY_STREAM_MAX_TIMEOUT_MS)
}

fn normalize_heartbeat_sec(v: Option<f64>) -> u64 {
    let Some(n) = v.filter(|x| x.is_finite()) else {
        return PROXY_STREAM_DEFAULT_HEARTBEAT_SEC;
    };
    let parsed = n.floor() as i64;
    parsed
        .clamp(
            PROXY_STREAM_HEARTBEAT_MIN_SEC as i64,
            PROXY_STREAM_HEARTBEAT_MAX_SEC as i64,
        ) as u64
}

fn normalize_forward_headers_from_json(raw: Option<&Value>, client_ip: IpAddr) -> HeaderMap {
    let mut out = HeaderMap::new();
    let mut has_xff = false;
    if let Some(obj) = raw.and_then(|v| v.as_object()) {
        for (k, v) in obj {
            let lower = k.to_ascii_lowercase();
            if FORWARD_HEADER_STRIP_LIST.contains(&lower.as_str()) {
                continue;
            }
            let val_str = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => continue,
            };
            if lower == "x-forwarded-for" {
                has_xff = true;
            }
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(&val_str),
            ) {
                out.insert(hn, hv);
            }
        }
    }
    if !has_xff {
        if let Ok(hv) = HeaderValue::from_str(&client_ip.to_string()) {
            out.insert(HeaderName::from_static("x-forwarded-for"), hv);
        }
    }
    out
}

fn filter_upstream_headers(headers: &reqwest::header::HeaderMap) -> Map<String, Value> {
    let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
    for (k, v) in headers.iter() {
        let lower = k.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "content-security-policy" | "content-security-policy-report-only" | "clear-site-data"
        ) {
            continue;
        }
        if let Ok(vs) = v.to_str() {
            grouped.entry(lower).or_default().push(vs.to_string());
        }
    }
    let mut out = Map::new();
    for (k, vals) in grouped {
        out.insert(k, Value::String(vals.join(", ")));
    }
    out
}

struct JobState {
    done: bool,
    cleanup_at: i64,
    deadline_at: i64,
    next_client_id: u64,
    clients: HashMap<u64, mpsc::UnboundedSender<String>>,
    pending_events: VecDeque<String>,
    pending_bytes: usize,
}

pub struct ProxyStreamJob {
    pub id: String,
    pub heartbeat_sec: u64,
    pub timeout_ms: u64,
    abort_tx: watch::Sender<bool>,
    inner: Mutex<JobState>,
}

impl ProxyStreamJob {
    fn push_event(&self, event: Value) {
        let text = event.to_string();
        let mut inner = self.inner.lock().expect("job inner lock");
        if inner.clients.is_empty() {
            let len = text.len();
            inner.pending_events.push_back(text);
            inner.pending_bytes += len;
            while inner.pending_events.len() > PROXY_STREAM_MAX_PENDING_EVENTS
                || inner.pending_bytes > PROXY_STREAM_MAX_PENDING_BYTES
            {
                let Some(removed) = inner.pending_events.pop_front() else {
                    break;
                };
                inner.pending_bytes = inner.pending_bytes.saturating_sub(removed.len());
            }
            return;
        }
        inner.clients.retain(|_, tx| tx.send(text.clone()).is_ok());
    }

    fn mark_done(&self) {
        let mut inner = self.inner.lock().expect("job inner lock");
        if inner.done {
            return;
        }
        inner.done = true;
        inner.cleanup_at = now_ms() + PROXY_STREAM_DONE_GRACE_MS;
    }

    fn abort(&self) {
        let _ = self.abort_tx.send(true);
    }

    fn register_ws_client(&self) -> (u64, mpsc::UnboundedReceiver<String>, Vec<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut inner = self.inner.lock().expect("job inner lock");
        let cid = inner.next_client_id;
        inner.next_client_id += 1;
        inner.clients.insert(cid, tx);
        let backlog: Vec<String> = inner.pending_events.drain(..).collect();
        inner.pending_bytes = 0;
        (cid, rx, backlog)
    }

    fn unregister_ws_client(&self, cid: u64) -> bool {
        let mut inner = self.inner.lock().expect("job inner lock");
        inner.clients.remove(&cid);
        inner.done && inner.clients.is_empty()
    }
}

pub struct ProxyStreamManager {
    jobs: Mutex<HashMap<String, Arc<ProxyStreamJob>>>,
}

impl Default for ProxyStreamManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ProxyStreamManager {
    pub fn new() -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
        }
    }

    fn active_count(&self) -> usize {
        self.jobs.lock().expect("jobs lock").len()
    }

    fn get(&self, job_id: &str) -> Option<Arc<ProxyStreamJob>> {
        self.jobs.lock().expect("jobs lock").get(job_id).cloned()
    }

    fn remove(&self, job_id: &str) -> Option<Arc<ProxyStreamJob>> {
        self.jobs.lock().expect("jobs lock").remove(job_id)
    }

    pub fn gc_tick(&self) {
        let now = now_ms();
        let mut timed_out = Vec::new();
        {
            let mut jobs = self.jobs.lock().expect("jobs lock");
            let mut to_remove = Vec::new();
            for (id, job) in jobs.iter() {
                let inner = job.inner.lock().expect("job inner lock");
                if !inner.done && now > inner.deadline_at {
                    timed_out.push(Arc::clone(job));
                } else if inner.done && now > inner.cleanup_at && inner.clients.is_empty() {
                    to_remove.push(id.clone());
                }
            }
            for id in to_remove {
                jobs.remove(&id);
            }
        }
        for job in timed_out {
            job.abort();
            job.mark_done();
        }
    }

    pub fn shutdown_all(&self) {
        let drained: Vec<Arc<ProxyStreamJob>> = {
            let mut jobs = self.jobs.lock().expect("jobs lock");
            jobs.drain().map(|(_, v)| v).collect()
        };
        for job in drained {
            job.abort();
            job.mark_done();
        }
    }
}

pub async fn post_proxy_stream_jobs(
    State(state): State<Arc<AppState>>,
    req: Request,
) -> Response {
    let client_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip())
        .unwrap_or_else(|| IpAddr::V4(Ipv4Addr::LOCALHOST));
    let (parts, body) = req.into_parts();
    let headers = parts.headers;
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let body_json = match read_json_body(&headers, body).await {
        Ok(v) => v,
        Err((c, e)) => return (c, e).into_response(),
    };

    let raw_url = body_json.get("url").and_then(|v| v.as_str()).unwrap_or("");
    let Some(target_url) = sanitize_target_url(raw_url) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid target URL. Only local/private network http(s) endpoints are allowed." })),
        )
            .into_response();
    };

    let method_str = body_json
        .get("method")
        .and_then(|v| v.as_str())
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_else(|| "POST".to_string());
    let method = match method_str.as_str() {
        "POST" => Method::POST,
        "GET" => Method::GET,
        "PUT" => Method::PUT,
        "DELETE" => Method::DELETE,
        "PATCH" => Method::PATCH,
        _ => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid method" })))
                .into_response();
        }
    };

    let body_base64 = body_json
        .get("bodyBase64")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if body_base64.len() > PROXY_STREAM_MAX_BODY_BASE64_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": "Request body too large" })),
        )
            .into_response();
    }

    if state.proxy_streams.active_count() >= PROXY_STREAM_MAX_ACTIVE_JOBS {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "Too many active stream jobs. Retry shortly." })),
        )
            .into_response();
    }

    let mut fwd_headers = normalize_forward_headers_from_json(body_json.get("headers"), client_ip);
    let body_bytes = if body_base64.is_empty() {
        None
    } else {
        STANDARD.decode(body_base64.trim()).ok()
    };

    if let Ok(parsed) = Url::parse(&target_url) {
        if !fwd_headers.contains_key(header::HOST) {
            let host_hdr = match parsed.port() {
                Some(p) => format!("{}:{p}", parsed.host_str().unwrap_or("")),
                None => parsed.host_str().unwrap_or("").to_string(),
            };
            if let Ok(hv) = HeaderValue::from_str(&host_hdr) {
                fwd_headers.insert(header::HOST, hv);
            }
        }
    }

    let timeout_ms = normalize_timeout_ms(body_json.get("timeoutMs").and_then(|v| v.as_f64()));
    let heartbeat_sec =
        normalize_heartbeat_sec(body_json.get("heartbeatSec").and_then(|v| v.as_f64()));

    let job_id = uuid::Uuid::new_v4().to_string();
    let created_at = now_ms();
    let (abort_tx, abort_rx) = watch::channel(false);
    let job = Arc::new(ProxyStreamJob {
        id: job_id.clone(),
        heartbeat_sec,
        timeout_ms,
        abort_tx,
        inner: Mutex::new(JobState {
            done: false,
            cleanup_at: 0,
            deadline_at: created_at + timeout_ms as i64,
            next_client_id: 1,
            clients: HashMap::new(),
            pending_events: VecDeque::new(),
            pending_bytes: 0,
        }),
    });
    state
        .proxy_streams
        .jobs
        .lock()
        .expect("jobs lock")
        .insert(job_id.clone(), Arc::clone(&job));

    let state_bg = Arc::clone(&state);
    let job_bg = Arc::clone(&job);
    tokio::spawn(async move {
        run_proxy_stream_job(
            state_bg,
            job_bg,
            target_url,
            method,
            fwd_headers,
            body_bytes,
            abort_rx,
        )
        .await;
    });

    (
        StatusCode::OK,
        Json(json!({
            "jobId": job_id,
            "heartbeatSec": heartbeat_sec,
        })),
    )
        .into_response()
}

async fn run_proxy_stream_job(
    state: Arc<AppState>,
    job: Arc<ProxyStreamJob>,
    target_url: String,
    method: Method,
    fwd_headers: HeaderMap,
    body_bytes: Option<Vec<u8>>,
    mut abort_rx: watch::Receiver<bool>,
) {
    let req_method = reqwest::Method::from_bytes(method.as_str().as_bytes())
        .unwrap_or(reqwest::Method::POST);
    let mut builder = state.proxy_client.request(req_method, &target_url);
    for (k, v) in fwd_headers.iter() {
        if let (Ok(rn), Ok(rv)) = (
            reqwest::header::HeaderName::from_bytes(k.as_str().as_bytes()),
            reqwest::header::HeaderValue::from_bytes(v.as_bytes()),
        ) {
            builder = builder.header(rn, rv);
        }
    }
    if method != Method::GET && method != Method::HEAD {
        if let Some(bytes) = body_bytes {
            builder = builder.body(bytes);
        }
    }

    let deadline = tokio::time::sleep(Duration::from_millis(job.timeout_ms));
    tokio::pin!(deadline);

    let send_fut = builder.send();
    tokio::pin!(send_fut);

    let upstream_res = tokio::select! {
        res = &mut send_fut => match res {
            Ok(r) => r,
            Err(e) => {
                job.push_event(json!({ "type": "error", "status": 504, "message": e.to_string() }));
                job.mark_done();
                return;
            }
        },
        _ = &mut deadline => {
            job.push_event(json!({
                "type": "error",
                "status": 504,
                "message": format!("Upstream request timed out after {}ms", job.timeout_ms),
            }));
            job.mark_done();
            return;
        }
        _ = abort_rx.changed() => {
            job.push_event(json!({ "type": "error", "status": 504, "message": "Proxy stream job aborted" }));
            job.mark_done();
            return;
        }
    };

    let status_code = upstream_res.status().as_u16();
    let filtered = filter_upstream_headers(upstream_res.headers());
    job.push_event(json!({
        "type": "upstream_headers",
        "status": status_code,
        "headers": filtered,
    }));

    let mut body_stream = upstream_res.bytes_stream();
    loop {
        tokio::select! {
            chunk_opt = body_stream.next() => {
                match chunk_opt {
                    None => {
                        job.push_event(json!({ "type": "done" }));
                        job.mark_done();
                        return;
                    }
                    Some(Ok(chunk)) => {
                        if !chunk.is_empty() {
                            job.push_event(json!({
                                "type": "chunk",
                                "dataBase64": STANDARD.encode(&chunk),
                            }));
                        }
                    }
                    Some(Err(e)) => {
                        job.push_event(json!({ "type": "error", "status": 504, "message": e.to_string() }));
                        job.mark_done();
                        return;
                    }
                }
            }
            _ = &mut deadline => {
                job.push_event(json!({
                    "type": "error",
                    "status": 504,
                    "message": format!("Upstream request timed out after {}ms", job.timeout_ms),
                }));
                job.mark_done();
                return;
            }
            _ = abort_rx.changed() => {
                job.push_event(json!({ "type": "error", "status": 504, "message": "Proxy stream job aborted" }));
                job.mark_done();
                return;
            }
        }
    }
}

pub async fn delete_proxy_stream_job(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(job_id): AxumPath<String>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    if let Some(job) = state.proxy_streams.remove(&job_id) {
        job.abort();
        job.mark_done();
    }
    (StatusCode::OK, Json(json!({ "success": true }))).into_response()
}

pub async fn get_proxy_stream_job_ws(
    State(state): State<Arc<AppState>>,
    AxumPath(job_id): AxumPath<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let auth_tok = q
        .get("risu-auth")
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| header_str(&headers, "risu-auth"));
    let secret = state.jwt_secret.lock().expect("jwt secret").clone();
    if verify_jwt(&secret, auth_tok, false, 7 * 24 * 60 * 60).is_err() {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }

    let Some(job) = state.proxy_streams.get(&job_id) else {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    };

    let manager = Arc::clone(&state.proxy_streams);
    ws.on_upgrade(move |socket| handle_ws_socket(manager, job, socket))
}

async fn handle_ws_socket(
    manager: Arc<ProxyStreamManager>,
    job: Arc<ProxyStreamJob>,
    mut socket: WebSocket,
) {
    let (cid, mut rx, backlog) = job.register_ws_client();

    let accepted = json!({ "type": "job_accepted", "jobId": job.id }).to_string();
    if socket.send(Message::Text(accepted.into())).await.is_err() {
        if job.unregister_ws_client(cid) {
            manager.remove(&job.id);
        }
        return;
    }

    for event_text in backlog {
        if socket.send(Message::Text(event_text.into())).await.is_err() {
            if job.unregister_ws_client(cid) {
                manager.remove(&job.id);
            }
            return;
        }
    }

    let mut ping_interval = tokio::time::interval(Duration::from_secs(job.heartbeat_sec));
    ping_interval.tick().await;

    loop {
        tokio::select! {
            msg_opt = rx.recv() => {
                match msg_opt {
                    Some(text) => {
                        if socket.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            _ = ping_interval.tick() => {
                let ping = json!({ "type": "ping", "ts": now_ms() }).to_string();
                if socket.send(Message::Text(ping.into())).await.is_err() {
                    break;
                }
            }
            incoming = socket.next() => {
                match incoming {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }

    if job.unregister_ws_client(cid) {
        manager.remove(&job.id);
    }
}
