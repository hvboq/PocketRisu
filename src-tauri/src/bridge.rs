use crate::config::{
    backend_cookie_prefix, clear_saved_backend_url_with_port, deterministic_port_for_backend,
    load_saved_config, persist_backend_port, resolve_backend_config, save_config_and_port,
    validate_and_normalize_backend_url, ConfigSource, DEFAULT_BACKEND_URL, ENV_BRIDGE_PORT,
    STABLE_ORIGIN_PORT_BASE, STABLE_ORIGIN_PORT_SPAN,
};
use crate::probe::{
    build_probe_client_with_ca, load_custom_ca_cert_from_env, probe_backend, ProbeOutcome,
};
use crate::setup_page::render_setup_page;
use axum::body::Body;
use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequest, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Mutex as TokioMutex};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;
use url::Url;
use uuid::Uuid;

pub const DESKTOP_TOKEN_HEADER: &str = "x-desktop-token";

#[derive(Clone)]
pub enum AssetSource {
    TauriBundled(tauri::AppHandle),
    ViteDevProxy { dev_url: String },
    Directory(PathBuf),
}

pub struct BridgeOptions {
    /// When `Some(port)` with `port > 0`, pins the bridge to that explicit port.
    /// When `None`, derives and persists a stable deterministic loopback port per backend URL
    /// so WebView `localStorage`/IndexedDB survive relaunches and stay isolated across backends.
    pub fixed_port: Option<u16>,
    pub config_dir: PathBuf,
    pub env_backend_url: Option<String>,
    pub asset_source: AssetSource,
    pub app_version: String,
    pub addr_file: Option<PathBuf>,
}

#[derive(Clone)]
struct ActiveSelection {
    backend_url: String,
    source: ConfigSource,
    origin: String,
    port: u16,
}

struct ManagedListener {
    addr: SocketAddr,
    origin: String,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

struct SharedBridgeCore {
    fixed_port: Option<u16>,
    config_dir: PathBuf,
    env_backend_url: Option<String>,
    asset_source: AssetSource,
    proxy_client: reqwest::Client,
    probe_client: reqwest::Client,
    desktop_token: String,
    app_version: String,
    addr_file: Option<PathBuf>,
    active: StdRwLock<ActiveSelection>,
    listeners: TokioMutex<HashMap<String, ManagedListener>>,
    config_mutation_lock: TokioMutex<()>,
}

#[derive(Clone)]
enum ListenerTarget {
    /// Normal stable-origin mode: listener is permanently pinned to one backend URL + cookie namespace.
    Pinned {
        backend_url: String,
        cookie_prefix: String,
    },
    /// Fixed-port override mode: listener routes to whichever backend is currently active,
    /// still isolating cookies via the active backend's cookie namespace.
    DynamicActive,
}

#[derive(Clone)]
struct ListenerState {
    core: Arc<SharedBridgeCore>,
    listen_port: u16,
    target: ListenerTarget,
}

pub struct BridgeHandle {
    pub addr: SocketAddr,
    pub base_url: String,
    pub desktop_token: String,
    core: Arc<SharedBridgeCore>,
}

impl BridgeHandle {
    pub fn active_base_url(&self) -> String {
        self.core
            .active
            .read()
            .map(|a| a.origin.clone())
            .unwrap_or_else(|_| self.base_url.clone())
    }

    pub fn active_backend_url(&self) -> String {
        self.core
            .active
            .read()
            .map(|a| a.backend_url.clone())
            .unwrap_or_default()
    }

    pub fn shutdown(&mut self) {
        if let Ok(mut listeners) = self.core.listeners.try_lock() {
            for (_, mut entry) in listeners.drain() {
                if let Some(tx) = entry.shutdown_tx.take() {
                    let _ = tx.send(());
                }
            }
        }
    }
}

impl Drop for BridgeHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DesktopStatusResponse {
    backend_url: String,
    source: ConfigSource,
    app_version: String,
    target_origin: String,
    probe: ProbeOutcome,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackendUrlPayload {
    backend_url: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProbePayloadResponse {
    backend_url: String,
    probe: ProbeOutcome,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

pub async fn start_bridge(options: BridgeOptions) -> Result<BridgeHandle, String> {
    let resolved = resolve_backend_config(
        &options.config_dir,
        options.env_backend_url.as_deref(),
    );
    let ca_cert = load_custom_ca_cert_from_env()?;

    let mut proxy_builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .redirect(reqwest::redirect::Policy::none());
    if let Some(ref cert) = ca_cert {
        proxy_builder = proxy_builder.add_root_certificate(cert.clone());
    }
    let proxy_client = proxy_builder
        .build()
        .map_err(|err| format!("Failed to construct HTTP proxy client: {err}"))?;

    let probe_client = build_probe_client_with_ca(Duration::from_secs(4), ca_cert)?;
    let desktop_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());

    let core = Arc::new(SharedBridgeCore {
        fixed_port: options.fixed_port.filter(|p| *p > 0),
        config_dir: options.config_dir,
        env_backend_url: options.env_backend_url,
        asset_source: options.asset_source,
        proxy_client,
        probe_client,
        desktop_token: desktop_token.clone(),
        app_version: options.app_version,
        addr_file: options.addr_file,
        active: StdRwLock::new(ActiveSelection {
            backend_url: resolved.backend_url.clone(),
            source: resolved.source,
            origin: String::new(),
            port: 0,
        }),
        listeners: TokioMutex::new(HashMap::new()),
        config_mutation_lock: TokioMutex::new(()),
    });

    let (addr, origin) = ensure_listener_and_activate(
        &core,
        &resolved.backend_url,
        resolved.source,
        ListenerPersistMode::PersistPortOnly,
    )
    .await
    .map_err(|err| err.into_message())?;

    Ok(BridgeHandle {
        addr,
        base_url: origin,
        desktop_token,
        core,
    })
}

fn desktop_router(state: ListenerState) -> Router {
    Router::new()
        .route("/__desktop/setup", get(handle_setup_page))
        .route("/__desktop/api/status", get(handle_desktop_status))
        .route("/__desktop/api/probe", post(handle_desktop_probe))
        .route("/__desktop/api/config", post(handle_desktop_config))
        .route("/__desktop/api/reset", post(handle_desktop_reset))
        .fallback(handle_fallback)
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(state)
}

async fn bind_stable_loopback_port(
    config_dir: &Path,
    normalized_backend_url: &str,
    fixed_port: Option<u16>,
) -> Result<TcpListener, String> {
    if let Some(port) = fixed_port {
        return TcpListener::bind(("127.0.0.1", port)).await.map_err(|err| {
            format!("Failed to bind local desktop bridge on 127.0.0.1:{port}: {err}")
        });
    }

    let saved_ports = load_saved_config(config_dir)
        .map(|cfg| cfg.backend_ports)
        .unwrap_or_default();

    // If this backend already has a persisted origin port, bind that exact port.
    // Never silently replace an occupied persisted port, because switching origins would
    // silently orphan the backend's WebView localStorage/IndexedDB state.
    if let Some(&persisted_port) = saved_ports.get(normalized_backend_url) {
        return TcpListener::bind(("127.0.0.1", persisted_port))
            .await
            .map_err(|err| {
                format!(
                    "Saved desktop origin port 127.0.0.1:{persisted_port} for backend \
                     '{normalized_backend_url}' is already in use ({err}). Close the process \
                     using that port (or another PocketRisu Desktop instance), or override with \
                     {ENV_BRIDGE_PORT}."
                )
            });
    }

    // Reserve every port already owned by any other backend URL so two backends that hash
    // to the same preferred port can never share one WebView origin across separate launches.
    let reserved_ports: HashSet<u16> = saved_ports
        .iter()
        .filter(|(url, _)| url.as_str() != normalized_backend_url)
        .map(|(_, &port)| port)
        .collect();

    let base_port = deterministic_port_for_backend(normalized_backend_url);
    let mut bind_attempts = 0usize;
    for step in 0..STABLE_ORIGIN_PORT_SPAN {
        let offset = ((base_port - STABLE_ORIGIN_PORT_BASE) + step) % STABLE_ORIGIN_PORT_SPAN;
        let candidate = STABLE_ORIGIN_PORT_BASE + offset;
        if reserved_ports.contains(&candidate) {
            continue;
        }
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", candidate)).await {
            return Ok(listener);
        }
        bind_attempts += 1;
        if bind_attempts >= 256 {
            break;
        }
    }

    for _ in 0..32 {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|err| format!("Failed to bind local desktop bridge on 127.0.0.1:0: {err}"))?;
        if let Ok(addr) = listener.local_addr() {
            if !reserved_ports.contains(&addr.port()) {
                return Ok(listener);
            }
        }
    }

    Err(format!(
        "Failed to allocate a distinct loopback origin port for backend '{normalized_backend_url}'."
    ))
}

#[derive(Clone, Copy)]
enum ListenerPersistMode {
    PersistPortOnly,
    SaveConfigAndPort,
    ClearSavedUrl,
}

enum ListenerEnsureError {
    Conflict(String),
    Storage(String),
}

impl ListenerEnsureError {
    fn into_message(self) -> String {
        match self {
            Self::Conflict(msg) | Self::Storage(msg) => msg,
        }
    }

    fn status_code(&self) -> StatusCode {
        match self {
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

async fn ensure_listener_and_activate(
    core: &Arc<SharedBridgeCore>,
    backend_url: &str,
    source: ConfigSource,
    persist_mode: ListenerPersistMode,
) -> Result<(SocketAddr, String), ListenerEnsureError> {
    let normalized =
        validate_and_normalize_backend_url(backend_url).map_err(ListenerEnsureError::Conflict)?;
    let listener_key = if core.fixed_port.is_some() {
        "__fixed__".to_string()
    } else {
        normalized.clone()
    };

    let (addr, origin) = {
        let mut listeners = core.listeners.lock().await;
        let (addr, origin, pending_spawn) = if let Some(existing) = listeners.get(&listener_key) {
            (existing.addr, existing.origin.clone(), None)
        } else {
            let tcp = bind_stable_loopback_port(&core.config_dir, &normalized, core.fixed_port)
                .await
                .map_err(ListenerEnsureError::Conflict)?;
            let addr = tcp
                .local_addr()
                .map_err(|err| {
                    ListenerEnsureError::Conflict(format!(
                        "Failed to inspect local bridge address: {err}"
                    ))
                })?;
            let origin = format!("http://127.0.0.1:{}", addr.port());
            (addr, origin, Some(tcp))
        };

        // Persist configuration BEFORE spawning a new listener or updating core.active, so a
        // disk error or port conflict never leaves active routing diverged from saved state.
        let port_to_persist = if pending_spawn.is_some() && core.fixed_port.is_none() {
            Some(addr.port())
        } else {
            None
        };
        match persist_mode {
            ListenerPersistMode::PersistPortOnly => {
                if let Some(port) = port_to_persist {
                    persist_backend_port(&core.config_dir, &normalized, port)
                        .map_err(ListenerEnsureError::Storage)?;
                }
            }
            ListenerPersistMode::SaveConfigAndPort => {
                save_config_and_port(&core.config_dir, &normalized, port_to_persist)
                    .map_err(ListenerEnsureError::Storage)?;
            }
            ListenerPersistMode::ClearSavedUrl => {
                clear_saved_backend_url_with_port(&core.config_dir, &normalized, port_to_persist)
                    .map_err(ListenerEnsureError::Storage)?;
            }
        }

        if let Some(tcp) = pending_spawn {
            let target = if core.fixed_port.is_some() {
                ListenerTarget::DynamicActive
            } else {
                ListenerTarget::Pinned {
                    backend_url: normalized.clone(),
                    cookie_prefix: backend_cookie_prefix(&normalized),
                }
            };

            let state = ListenerState {
                core: Arc::clone(core),
                listen_port: addr.port(),
                target,
            };

            let app = desktop_router(state);

            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
            tokio::spawn(async move {
                let server = axum::serve(tcp, app).with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                });
                if let Err(err) = server.await {
                    eprintln!("[PocketRisu Desktop] Bridge server error: {err}");
                }
            });

            listeners.insert(
                listener_key,
                ManagedListener {
                    addr,
                    origin: origin.clone(),
                    shutdown_tx: Some(shutdown_tx),
                },
            );
        }

        (addr, origin)
    };

    if let Ok(mut active) = core.active.write() {
        active.backend_url = normalized;
        active.source = source;
        active.origin = origin.clone();
        active.port = addr.port();
    }

    if let Some(ref addr_file) = core.addr_file {
        let _ = std::fs::write(addr_file, format!("{origin}\n"));
    }

    Ok((addr, origin))
}

impl ListenerState {
    fn resolve_target(&self) -> (String, String) {
        match &self.target {
            ListenerTarget::Pinned {
                backend_url,
                cookie_prefix,
            } => (backend_url.clone(), cookie_prefix.clone()),
            ListenerTarget::DynamicActive => {
                let url = self
                    .core
                    .active
                    .read()
                    .map(|a| a.backend_url.clone())
                    .unwrap_or_default();
                let prefix = backend_cookie_prefix(&url);
                (url, prefix)
            }
        }
    }
}

pub fn is_backend_path(path: &str) -> bool {
    matches_segment(path, "/api")
        || matches_segment(path, "/proxy")
        || matches_segment(path, "/proxy2")
        || matches_segment(path, "/hub-proxy")
        || matches_segment(path, "/proxy-stream-jobs")
}

fn matches_segment(path: &str, prefix: &str) -> bool {
    path == prefix || path.starts_with(&format!("{prefix}/"))
}

pub fn inject_desktop_globals(html: &str) -> String {
    const SNIPPET: &str = "<script>globalThis.__NODE__ = true; globalThis.__PATCH_SYNC__ = true; globalThis.__POCKETRISU_DESKTOP__ = true;</script>";

    let lower = html.to_ascii_lowercase();
    if let Some(head_start) = lower.find("<head") {
        if let Some(rel_close) = lower[head_start..].find('>') {
            let insert_at = head_start + rel_close + 1;
            let mut out = String::with_capacity(html.len() + SNIPPET.len());
            out.push_str(&html[..insert_at]);
            out.push_str(SNIPPET);
            out.push_str(&html[insert_at..]);
            return out;
        }
    }

    format!("{SNIPPET}{html}")
}

pub fn backend_base_path(normalized_backend_url: &str) -> String {
    let Ok(parsed) = Url::parse(normalized_backend_url) else {
        return String::new();
    };
    let trimmed = parsed.path().trim_end_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else {
        trimmed.to_string()
    }
}

fn backend_origin(normalized_backend_url: &str) -> Option<String> {
    let parsed = Url::parse(normalized_backend_url).ok()?;
    let host = parsed.host_str()?;
    let formatted_host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    match parsed.port() {
        Some(port) => Some(format!("{}://{formatted_host}:{port}", parsed.scheme())),
        None => Some(format!("{}://{formatted_host}", parsed.scheme())),
    }
}

/// Rewrites an upstream `Set-Cookie` header for the loopback bridge:
/// - Namespaces the cookie name with the backend-specific `cookie_prefix` so cookies from
///   different self-hosted backends cannot leak across ports on `127.0.0.1` (RFC 6265 scopes
///   cookies by host, not port).
/// - Strips `Secure` and `Domain=...` so HTTPS/remote self-hosted backends work seamlessly over
///   the local `http://127.0.0.1` loopback leg while keeping `HttpOnly`, `SameSite`, `Max-Age`,
///   and `Expires` intact.
pub fn rewrite_set_cookie_for_backend(raw: &str, cookie_prefix: &str) -> String {
    rewrite_set_cookie_for_backend_with_path(raw, cookie_prefix, "")
}

/// Rewrites an upstream `Set-Cookie` header like [`rewrite_set_cookie_for_backend`], and also
/// strips a configured backend `base_path` (for example `/subpath`) from `Path=...` attributes
/// so cookies apply to root-relative requests on the local desktop bridge.
pub fn rewrite_set_cookie_for_backend_with_path(
    raw: &str,
    cookie_prefix: &str,
    base_path: &str,
) -> String {
    let normalized_base_path = base_path.trim_end_matches('/');
    let mut parts = raw.split(';');
    let Some(first) = parts.next() else {
        return raw.to_string();
    };
    let trimmed_first = first.trim();
    let namespaced_pair = if let Some((name, val)) = trimmed_first.split_once('=') {
        let clean_name = name.trim();
        if clean_name.is_empty() {
            trimmed_first.to_string()
        } else {
            format!("{cookie_prefix}{clean_name}={val}")
        }
    } else {
        trimmed_first.to_string()
    };

    let mut out = vec![namespaced_pair];
    for attr in parts {
        let trimmed = attr.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower == "secure" || lower.starts_with("domain=") {
            continue;
        }
        if !normalized_base_path.is_empty() && lower.starts_with("path=") {
            let path_val = trimmed[5..].trim();
            if path_val == normalized_base_path {
                out.push("Path=/".to_string());
                continue;
            }
            if let Some(rest) = path_val.strip_prefix(normalized_base_path) {
                if rest.starts_with('/') {
                    out.push(format!("Path={rest}"));
                    continue;
                }
            }
        }
        out.push(trimmed.to_string());
    }
    out.join("; ")
}

/// Filters an incoming `Cookie` header from the WebView so ONLY cookies belonging to the
/// target backend's namespace (`cookie_prefix`) are unwrapped and forwarded upstream.
/// Cookies belonging to any other backend (or unprefixed cookies) are dropped.
pub fn filter_request_cookies_for_backend(
    raw_cookie_header: &str,
    cookie_prefix: &str,
) -> Option<String> {
    let mut forwarded = Vec::new();
    for pair in raw_cookie_header.split(';') {
        let trimmed = pair.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((name, val)) = trimmed.split_once('=') else {
            continue;
        };
        let clean_name = name.trim();
        if let Some(original_name) = clean_name.strip_prefix(cookie_prefix) {
            if !original_name.is_empty() {
                forwarded.push(format!("{original_name}={val}"));
            }
        }
    }
    if forwarded.is_empty() {
        None
    } else {
        Some(forwarded.join("; "))
    }
}

fn is_loopback_host(headers: &HeaderMap, expected_port: u16) -> bool {
    let Some(host_val) = headers.get(header::HOST) else {
        return false;
    };
    let Ok(host) = host_val.to_str() else {
        return false;
    };
    let expected_ip = format!("127.0.0.1:{expected_port}");
    let expected_localhost = format!("localhost:{expected_port}");
    host.eq_ignore_ascii_case(&expected_ip)
        || host.eq_ignore_ascii_case(&expected_localhost)
        || (expected_port == 80
            && (host.eq_ignore_ascii_case("127.0.0.1") || host.eq_ignore_ascii_case("localhost")))
}

fn is_bridge_loopback_origin(raw_origin: &str, listen_port: u16) -> bool {
    let expected_ip = format!("http://127.0.0.1:{listen_port}");
    let expected_localhost = format!("http://localhost:{listen_port}");
    raw_origin.eq_ignore_ascii_case(&expected_ip)
        || raw_origin.eq_ignore_ascii_case(&expected_localhost)
}

fn is_bridge_loopback_referer(raw_referer: &str, listen_port: u16) -> bool {
    for prefix in [
        format!("http://127.0.0.1:{listen_port}"),
        format!("http://localhost:{listen_port}"),
    ] {
        if raw_referer.len() >= prefix.len()
            && raw_referer[..prefix.len()].eq_ignore_ascii_case(&prefix)
        {
            let rest = &raw_referer[prefix.len()..];
            if rest.is_empty()
                || rest.starts_with('/')
                || rest.starts_with('?')
                || rest.starts_with('#')
            {
                return true;
            }
        }
    }
    false
}

fn rewrite_backend_redirect_location(
    loc: &str,
    target_base: &str,
    base_path: &str,
) -> Option<String> {
    let target_trimmed = target_base.trim_end_matches('/');
    if let Some(rest) = loc.strip_prefix(target_trimmed) {
        if rest.is_empty() {
            return Some("/".to_string());
        }
        if rest.starts_with('/') {
            return Some(rest.to_string());
        }
        if rest.starts_with('?') || rest.starts_with('#') {
            return Some(format!("/{rest}"));
        }
    }

    let normalized_base_path = base_path.trim_end_matches('/');
    if !normalized_base_path.is_empty() {
        if let Some(rest) = loc.strip_prefix(normalized_base_path) {
            if rest.is_empty() {
                return Some("/".to_string());
            }
            if rest.starts_with('/') {
                return Some(rest.to_string());
            }
            if rest.starts_with('?') || rest.starts_with('#') {
                return Some(format!("/{rest}"));
            }
        }
    }

    None
}

fn verify_desktop_mutation(state: &ListenerState, headers: &HeaderMap) -> Result<(), Response> {
    if !is_loopback_host(headers, state.listen_port) {
        return Err(json_error(StatusCode::FORBIDDEN, "Invalid Host header"));
    }

    let provided_token = headers
        .get(DESKTOP_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if provided_token != state.core.desktop_token {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Missing or invalid desktop token",
        ));
    }

    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let expected_origin = format!("http://127.0.0.1:{}", state.listen_port);
        let expected_localhost = format!("http://localhost:{}", state.listen_port);
        if !origin.eq_ignore_ascii_case(&expected_origin)
            && !origin.eq_ignore_ascii_case(&expected_localhost)
        {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                "Cross-origin desktop control request rejected",
            ));
        }
    }

    if let Some(site) = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
    {
        if !matches!(site, "same-origin" | "none") {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                "Cross-site desktop control request rejected",
            ));
        }
    }

    Ok(())
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(ErrorResponse {
            error: message.into(),
        }),
    )
        .into_response()
}

async fn handle_setup_page(
    State(state): State<ListenerState>,
    headers: HeaderMap,
) -> Response {
    if !is_loopback_host(&headers, state.listen_port) {
        return json_error(StatusCode::FORBIDDEN, "Invalid Host header");
    }

    let html = render_setup_page(&state.core.desktop_token, &state.core.app_version);
    let mut res = Html(html).into_response();
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    res
}

async fn handle_desktop_status(
    State(state): State<ListenerState>,
    headers: HeaderMap,
) -> Response {
    if !is_loopback_host(&headers, state.listen_port) {
        return json_error(StatusCode::FORBIDDEN, "Invalid Host header");
    }

    let active = state
        .core
        .active
        .read()
        .map(|a| a.clone())
        .unwrap_or(ActiveSelection {
            backend_url: String::new(),
            source: ConfigSource::Default,
            origin: format!("http://127.0.0.1:{}", state.listen_port),
            port: state.listen_port,
        });
    let probe = probe_backend(&state.core.probe_client, &active.backend_url).await;

    let mut res = Json(DesktopStatusResponse {
        backend_url: active.backend_url,
        source: active.source,
        app_version: state.core.app_version.clone(),
        target_origin: active.origin,
        probe,
    })
    .into_response();
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    res
}

async fn handle_desktop_probe(
    State(state): State<ListenerState>,
    headers: HeaderMap,
    Json(payload): Json<BackendUrlPayload>,
) -> Response {
    if let Err(resp) = verify_desktop_mutation(&state, &headers) {
        return resp;
    }

    let normalized = match validate_and_normalize_backend_url(&payload.backend_url) {
        Ok(url) => url,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
    };

    let probe = probe_backend(&state.core.probe_client, &normalized).await;
    Json(ProbePayloadResponse {
        backend_url: normalized,
        probe,
    })
    .into_response()
}

async fn handle_desktop_config(
    State(state): State<ListenerState>,
    headers: HeaderMap,
    Json(payload): Json<BackendUrlPayload>,
) -> Response {
    if let Err(resp) = verify_desktop_mutation(&state, &headers) {
        return resp;
    }

    let normalized = match validate_and_normalize_backend_url(&payload.backend_url) {
        Ok(url) => url,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
    };

    let _mutation_guard = state.core.config_mutation_lock.lock().await;

    let (_addr, target_origin) = match ensure_listener_and_activate(
        &state.core,
        &normalized,
        ConfigSource::Saved,
        ListenerPersistMode::SaveConfigAndPort,
    )
    .await
    {
        Ok(pair) => pair,
        Err(err) => return json_error(err.status_code(), err.into_message()),
    };

    let probe = probe_backend(&state.core.probe_client, &normalized).await;
    Json(DesktopStatusResponse {
        backend_url: normalized,
        source: ConfigSource::Saved,
        app_version: state.core.app_version.clone(),
        target_origin,
        probe,
    })
    .into_response()
}

async fn handle_desktop_reset(
    State(state): State<ListenerState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = verify_desktop_mutation(&state, &headers) {
        return resp;
    }

    let _mutation_guard = state.core.config_mutation_lock.lock().await;

    let env_override = state
        .core
        .env_backend_url
        .as_deref()
        .and_then(|raw| validate_and_normalize_backend_url(raw).ok());
    let (target_url, target_source) = match env_override {
        Some(url) => (url, ConfigSource::Env),
        None => (DEFAULT_BACKEND_URL.to_string(), ConfigSource::Default),
    };

    // Bind and activate the post-reset backend BEFORE removing saved config so a 409 Conflict
    // on the default/env port never leaves the user with neither a working route nor saved URL.
    let (_addr, target_origin) = match ensure_listener_and_activate(
        &state.core,
        &target_url,
        target_source,
        ListenerPersistMode::ClearSavedUrl,
    )
    .await
    {
        Ok(pair) => pair,
        Err(err) => return json_error(err.status_code(), err.into_message()),
    };

    let probe = probe_backend(&state.core.probe_client, &target_url).await;
    Json(DesktopStatusResponse {
        backend_url: target_url,
        source: target_source,
        app_version: state.core.app_version.clone(),
        target_origin,
        probe,
    })
    .into_response()
}

async fn handle_fallback(
    State(state): State<ListenerState>,
    req: Request,
) -> Response {
    if !is_loopback_host(req.headers(), state.listen_port) {
        return json_error(StatusCode::FORBIDDEN, "Invalid Host header");
    }

    let path = req.uri().path().to_string();
    let is_ws = is_websocket_upgrade(req.headers());

    if is_ws {
        return handle_websocket_proxy(state, req).await;
    }

    if is_backend_path(&path) {
        let (target_base, cookie_prefix) = state.resolve_target();
        return proxy_http_request(
            &state.core.proxy_client,
            &target_base,
            req,
            Some((&cookie_prefix, state.listen_port)),
        )
        .await;
    }

    let is_root_document = matches!(*req.method(), Method::GET | Method::HEAD)
        && (path == "/" || path == "/index.html");

    if is_root_document {
        let force_app = req
            .uri()
            .query()
            .map(|q| q.split('&').any(|pair| pair == "force_app=1"))
            .unwrap_or(false);

        if !force_app {
            let (target_base, _) = state.resolve_target();
            let probe = probe_backend(&state.core.probe_client, &target_base).await;
            if !probe.is_compatible() {
                return Response::builder()
                    .status(StatusCode::FOUND)
                    .header(header::LOCATION, "/__desktop/setup")
                    .header(header::CACHE_CONTROL, "no-store")
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::FOUND.into_response());
            }
        }
    }

    serve_frontend(&state, req, is_root_document).await
}

fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false)
}

async fn handle_websocket_proxy(state: ListenerState, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());

    let (upstream_http_base, cookie_prefix) = if is_backend_path(&path) {
        let (url, prefix) = state.resolve_target();
        (url, Some(prefix))
    } else {
        match &state.core.asset_source {
            AssetSource::ViteDevProxy { dev_url } => (dev_url.clone(), None),
            _ => {
                return json_error(
                    StatusCode::NOT_FOUND,
                    "WebSocket endpoint is only available for backend or dev HMR routes",
                );
            }
        }
    };

    let upstream_ws_url = match build_ws_target_url(&upstream_http_base, &path_and_query) {
        Ok(url) => url,
        Err(err) => return json_error(StatusCode::BAD_GATEWAY, err),
    };

    let forwarded_cookie = req
        .headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| match &cookie_prefix {
            Some(prefix) => filter_request_cookies_for_backend(raw, prefix),
            None => Some(raw.to_string()),
        });
    let forwarded_auth = req
        .headers()
        .get("risu-auth")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let protocols: Vec<String> = req
        .headers()
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let mut ws_upgrade = match WebSocketUpgrade::from_request(req, &state).await {
        Ok(upgrade) => upgrade,
        Err(rejection) => return rejection.into_response(),
    };

    let mut upstream_req = match upstream_ws_url.into_client_request() {
        Ok(r) => r,
        Err(err) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("Invalid upstream WebSocket request: {err}"),
            );
        }
    };

    if let Some(cookie) = forwarded_cookie {
        if let Ok(val) = cookie.parse() {
            upstream_req.headers_mut().insert("cookie", val);
        }
    }
    if let Some(auth) = forwarded_auth {
        if let Ok(val) = auth.parse() {
            upstream_req.headers_mut().insert("risu-auth", val);
        }
    }
    if !protocols.is_empty() {
        if let Ok(val) = protocols.join(", ").parse() {
            upstream_req
                .headers_mut()
                .insert("sec-websocket-protocol", val);
        }
    }

    let (upstream_stream, upstream_resp) = match tokio_tungstenite::connect_async(upstream_req).await {
        Ok(pair) => pair,
        Err(err) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("Failed to connect upstream WebSocket: {err}"),
            );
        }
    };

    if let Some(selected) = upstream_resp
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ws_upgrade = ws_upgrade.protocols([selected.to_string()]);
    }

    ws_upgrade.on_upgrade(move |client_socket| async move {
        pump_websockets(client_socket, upstream_stream).await;
    })
}

async fn pump_websockets<S>(client_socket: WebSocket, upstream_socket: S)
where
    S: futures_util::Stream<Item = Result<TungsteniteMessage, tokio_tungstenite::tungstenite::Error>>
        + futures_util::Sink<TungsteniteMessage, Error = tokio_tungstenite::tungstenite::Error>
        + Unpin,
{
    let (mut client_tx, mut client_rx) = client_socket.split();
    let (mut upstream_tx, mut upstream_rx) = upstream_socket.split();

    let client_to_upstream = async {
        while let Some(Ok(msg)) = client_rx.next().await {
            let mapped = match msg {
                AxumWsMessage::Text(text) => TungsteniteMessage::Text(text.to_string().into()),
                AxumWsMessage::Binary(bin) => TungsteniteMessage::Binary(bin.to_vec().into()),
                AxumWsMessage::Ping(payload) => TungsteniteMessage::Ping(payload.to_vec().into()),
                AxumWsMessage::Pong(payload) => TungsteniteMessage::Pong(payload.to_vec().into()),
                AxumWsMessage::Close(_) => {
                    let _ = upstream_tx.send(TungsteniteMessage::Close(None)).await;
                    break;
                }
            };
            if upstream_tx.send(mapped).await.is_err() {
                break;
            }
        }
    };

    let upstream_to_client = async {
        while let Some(Ok(msg)) = upstream_rx.next().await {
            let mapped = match msg {
                TungsteniteMessage::Text(text) => {
                    AxumWsMessage::Text(text.as_str().to_owned().into())
                }
                TungsteniteMessage::Binary(bin) => AxumWsMessage::Binary(bin.to_vec().into()),
                TungsteniteMessage::Ping(payload) => AxumWsMessage::Ping(payload.to_vec().into()),
                TungsteniteMessage::Pong(payload) => AxumWsMessage::Pong(payload.to_vec().into()),
                TungsteniteMessage::Close(_) => {
                    let _ = client_tx.send(AxumWsMessage::Close(None)).await;
                    break;
                }
                TungsteniteMessage::Frame(_) => continue,
            };
            if client_tx.send(mapped).await.is_err() {
                break;
            }
        }
    };

    tokio::select! {
        _ = client_to_upstream => {}
        _ = upstream_to_client => {}
    }
}

fn build_http_target_url(base_url: &str, uri: &Uri) -> Result<String, String> {
    let base = base_url.trim_end_matches('/');
    let path_and_query = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let joined = format!("{base}{path_and_query}");
    Url::parse(&joined)
        .map(|u| u.to_string())
        .map_err(|err| format!("Failed to construct upstream URL '{joined}': {err}"))
}

fn build_ws_target_url(base_url: &str, path_and_query: &str) -> Result<String, String> {
    let base = base_url.trim_end_matches('/');
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        return Err(format!(
            "Unsupported backend URL scheme for WebSocket: {base_url}"
        ));
    };
    let joined = format!("{ws_base}{path_and_query}");
    Url::parse(&joined)
        .map(|u| u.to_string())
        .map_err(|err| format!("Failed to construct upstream WebSocket URL '{joined}': {err}"))
}

fn is_hop_by_hop_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str().to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
    )
}

async fn proxy_http_request(
    client: &reqwest::Client,
    target_base: &str,
    req: Request,
    backend_ctx: Option<(&str, u16)>,
) -> Response {
    let is_backend = backend_ctx.is_some();
    let backend_cookie_prefix = backend_ctx.map(|(prefix, _)| prefix);
    let target_origin = backend_ctx.and_then(|_| backend_origin(target_base));
    let base_path = backend_ctx
        .map(|_| backend_base_path(target_base))
        .unwrap_or_default();
    let (parts, body) = req.into_parts();
    let target_url = match build_http_target_url(target_base, &parts.uri) {
        Ok(url) => url,
        Err(err) => return json_error(StatusCode::BAD_GATEWAY, err),
    };

    let reqwest_method = match reqwest::Method::from_bytes(parts.method.as_str().as_bytes()) {
        Ok(m) => m,
        Err(_) => return json_error(StatusCode::METHOD_NOT_ALLOWED, "Unsupported HTTP method"),
    };

    let mut outgoing = client.request(reqwest_method, &target_url);

    let mut combined_cookies: Vec<String> = Vec::new();
    for (name, value) in &parts.headers {
        if is_hop_by_hop_header(name) {
            continue;
        }
        if name == header::COOKIE {
            if let Some(prefix) = backend_cookie_prefix {
                if let Ok(raw) = value.to_str() {
                    if let Some(filtered) = filter_request_cookies_for_backend(raw, prefix) {
                        combined_cookies.push(filtered);
                    }
                }
                continue;
            }
        }
        if name == header::ORIGIN {
            if let Some((_, listen_port)) = backend_ctx {
                if let Ok(raw_origin) = value.to_str() {
                    if is_bridge_loopback_origin(raw_origin, listen_port) {
                        if let Some(ref upstream_origin) = target_origin {
                            outgoing = outgoing.header(header::ORIGIN.as_str(), upstream_origin);
                            continue;
                        }
                    }
                }
            }
        }
        if name == header::REFERER {
            if let Some((_, listen_port)) = backend_ctx {
                if let Ok(raw_referer) = value.to_str() {
                    if is_bridge_loopback_referer(raw_referer, listen_port) {
                        let same_origin = target_origin
                            .as_deref()
                            .map(|origin| {
                                origin.eq_ignore_ascii_case(&format!(
                                    "http://127.0.0.1:{listen_port}"
                                )) || origin
                                    .eq_ignore_ascii_case(&format!("http://localhost:{listen_port}"))
                            })
                            .unwrap_or(false);
                        if !same_origin {
                            continue;
                        }
                    }
                }
            }
        }
        outgoing = outgoing.header(name.as_str(), value.as_bytes());
    }
    if !combined_cookies.is_empty() {
        outgoing = outgoing.header(header::COOKIE.as_str(), combined_cookies.join("; "));
    }

    if !matches!(parts.method, Method::GET | Method::HEAD) {
        let stream = body.into_data_stream();
        outgoing = outgoing.body(reqwest::Body::wrap_stream(stream));
    }

    let upstream_resp = match outgoing.send().await {
        Ok(resp) => resp,
        Err(err) => {
            let label = if is_backend {
                "PocketRisu backend"
            } else {
                "Vite dev server"
            };
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": format!("{label} unreachable at {target_base}: {err}"),
                    "code": if is_backend { "DESKTOP_BACKEND_UNREACHABLE" } else { "DESKTOP_DEV_SERVER_UNREACHABLE" },
                    "backendUrl": target_base,
                })),
            )
                .into_response();
        }
    };

    let status = StatusCode::from_u16(upstream_resp.status().as_u16())
        .unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);

    if let Some(headers_mut) = builder.headers_mut() {
        for (name, value) in upstream_resp.headers() {
            if is_hop_by_hop_header(name) {
                continue;
            }
            if name == header::SET_COOKIE {
                if let Some(prefix) = backend_cookie_prefix {
                    if let Ok(raw_cookie) = value.to_str() {
                        let rewritten = rewrite_set_cookie_for_backend_with_path(
                            raw_cookie,
                            prefix,
                            &base_path,
                        );
                        if let Ok(hv) = HeaderValue::from_str(&rewritten) {
                            headers_mut.append(header::SET_COOKIE, hv);
                            continue;
                        }
                    }
                }
            }
            if status.is_redirection() && name == header::LOCATION && is_backend {
                if let Ok(raw_loc) = value.to_str() {
                    if let Some(rewritten) =
                        rewrite_backend_redirect_location(raw_loc, target_base, &base_path)
                    {
                        if let Ok(hv) = HeaderValue::from_str(&rewritten) {
                            headers_mut.append(header::LOCATION, hv);
                            continue;
                        }
                    }
                }
            }
            headers_mut.append(name.clone(), value.clone());
        }
    }

    let response_body = Body::from_stream(upstream_resp.bytes_stream());
    builder
        .body(response_body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_frontend(
    state: &ListenerState,
    req: Request,
    inject_globals: bool,
) -> Response {
    match &state.core.asset_source {
        AssetSource::ViteDevProxy { dev_url } => {
            if inject_globals {
                return serve_vite_injected_html(&state.core.proxy_client, dev_url, req).await;
            }
            proxy_http_request(&state.core.proxy_client, dev_url, req, None).await
        }
        AssetSource::TauriBundled(app_handle) => {
            if !matches!(*req.method(), Method::GET | Method::HEAD) {
                return StatusCode::METHOD_NOT_ALLOWED.into_response();
            }
            let asset_path = normalize_asset_path(req.uri().path());
            let Some(asset) = app_handle.asset_resolver().get(asset_path.clone()) else {
                return StatusCode::NOT_FOUND.into_response();
            };

            build_static_asset_response(
                asset.bytes,
                &asset.mime_type,
                &asset_path,
                inject_globals,
                *req.method() == Method::HEAD,
            )
        }
        AssetSource::Directory(root_dir) => {
            if !matches!(*req.method(), Method::GET | Method::HEAD) {
                return StatusCode::METHOD_NOT_ALLOWED.into_response();
            }
            let asset_path = normalize_asset_path(req.uri().path());
            let Some(file_path) = resolve_safe_file(root_dir, &asset_path) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let Ok(bytes) = tokio::fs::read(&file_path).await else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let mime = mime_guess::from_path(&file_path)
                .first_or_octet_stream()
                .essence_str()
                .to_string();

            build_static_asset_response(
                bytes,
                &mime,
                &asset_path,
                inject_globals,
                *req.method() == Method::HEAD,
            )
        }
    }
}

async fn serve_vite_injected_html(
    client: &reqwest::Client,
    dev_url: &str,
    req: Request,
) -> Response {
    let target_url = match build_http_target_url(dev_url, req.uri()) {
        Ok(u) => u,
        Err(err) => return json_error(StatusCode::BAD_GATEWAY, err),
    };
    let is_head = *req.method() == Method::HEAD;

    let resp = match client.get(&target_url).send().await {
        Ok(r) => r,
        Err(err) => {
            let html = format!(
                "<!DOCTYPE html><html><body style=\"font-family:sans-serif;background:#111318;color:#eef1f7;padding:32px;\">\
                 <h2>Vite dev server unavailable</h2>\
                 <p>Could not reach Vite dev server at <code>{dev_url}</code> ({err}).</p>\
                 <p>Start desktop development with <code>pnpm run tauri:dev</code> or build a packaged binary with <code>pnpm run tauri:build</code>.</p>\
                 </body></html>"
            );
            return (StatusCode::BAD_GATEWAY, Html(html)).into_response();
        }
    };

    let status =
        StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let body_text = match resp.text().await {
        Ok(text) => text,
        Err(err) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("Failed to read Vite HTML response: {err}"),
            );
        }
    };

    let injected = inject_desktop_globals(&body_text);
    let bytes = injected.into_bytes();

    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_LENGTH, bytes.len())
        .body(if is_head {
            Body::empty()
        } else {
            Body::from(bytes)
        })
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn normalize_asset_path(raw_path: &str) -> String {
    let trimmed = raw_path.trim_start_matches('/');
    if trimmed.is_empty() {
        "index.html".to_string()
    } else {
        trimmed.to_string()
    }
}

fn resolve_safe_file(root: &Path, rel: &str) -> Option<PathBuf> {
    let mut joined = root.to_path_buf();
    for component in Path::new(rel).components() {
        match component {
            Component::Normal(part) => joined.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if joined.is_file() {
        Some(joined)
    } else {
        None
    }
}

fn build_static_asset_response(
    bytes: Vec<u8>,
    mime: &str,
    asset_path: &str,
    inject_globals: bool,
    is_head: bool,
) -> Response {
    let (final_bytes, content_type, cache_control) = if inject_globals {
        let html = String::from_utf8_lossy(&bytes);
        let injected = inject_desktop_globals(&html).into_bytes();
        (injected, "text/html; charset=utf-8", "no-store")
    } else if asset_path.starts_with("assets/") {
        (bytes, mime, "public, max-age=31536000, immutable")
    } else {
        (bytes, mime, "no-cache")
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::CONTENT_LENGTH, final_bytes.len())
        .body(if is_head {
            Body::empty()
        } else {
            Body::from(final_bytes)
        })
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_path_matching_is_segment_aware() {
        assert!(is_backend_path("/api/test_auth"));
        assert!(is_backend_path("/api"));
        assert!(is_backend_path("/proxy"));
        assert!(is_backend_path("/proxy2"));
        assert!(is_backend_path("/hub-proxy/character"));
        assert!(is_backend_path("/proxy-stream-jobs/123/ws"));

        assert!(!is_backend_path("/"));
        assert!(!is_backend_path("/assets/index.js"));
        assert!(!is_backend_path("/api-docs.html"));
        assert!(!is_backend_path("/proxy-icon.png"));
        assert!(!is_backend_path("/__desktop/setup"));
    }

    #[test]
    fn injects_globals_inside_head() {
        let input = "<!DOCTYPE html><html><head><meta charset=\"UTF-8\"></head><body></body></html>";
        let out = inject_desktop_globals(input);
        assert!(out.starts_with("<!DOCTYPE html><html><head><script>globalThis.__NODE__ = true; globalThis.__PATCH_SYNC__ = true; globalThis.__POCKETRISU_DESKTOP__ = true;</script><meta"));
    }

    #[test]
    fn namespaces_and_filters_cookies_per_backend() {
        let prefix_a = backend_cookie_prefix("http://127.0.0.1:6001");
        let prefix_b = backend_cookie_prefix("http://127.0.0.1:6002");

        let raw = "risu-session=abc123; HttpOnly; SameSite=Strict; Secure; Domain=risu.example.com; Max-Age=604800; Path=/";
        let rewritten_a = rewrite_set_cookie_for_backend(raw, &prefix_a);
        assert_eq!(
            rewritten_a,
            format!("{prefix_a}risu-session=abc123; HttpOnly; SameSite=Strict; Max-Age=604800; Path=/")
        );

        let mixed_cookie_header = format!(
            "unprefixed=leak; {prefix_a}risu-session=tokenA; {prefix_b}risu-session=tokenB"
        );
        assert_eq!(
            filter_request_cookies_for_backend(&mixed_cookie_header, &prefix_a).as_deref(),
            Some("risu-session=tokenA")
        );
        assert_eq!(
            filter_request_cookies_for_backend(&mixed_cookie_header, &prefix_b).as_deref(),
            Some("risu-session=tokenB")
        );

        let only_a_cookie = format!("{prefix_a}risu-session=tokenA");
        assert_eq!(
            filter_request_cookies_for_backend(&only_a_cookie, &prefix_b),
            None
        );
    }

    #[test]
    fn strips_backend_subpath_from_cookie_path_and_keeps_unrelated_paths() {
        let prefix = backend_cookie_prefix("https://risu.example.com/pocket");
        let base_path = backend_base_path("https://risu.example.com/pocket");
        assert_eq!(base_path, "/pocket");

        let exact = rewrite_set_cookie_for_backend_with_path(
            "risu-session=abc; HttpOnly; Secure; Path=/pocket",
            &prefix,
            &base_path,
        );
        assert_eq!(exact, format!("{prefix}risu-session=abc; HttpOnly; Path=/"));

        let nested = rewrite_set_cookie_for_backend_with_path(
            "risu-session=abc; Path=/pocket/api",
            &prefix,
            &base_path,
        );
        assert_eq!(nested, format!("{prefix}risu-session=abc; Path=/api"));

        let unrelated = rewrite_set_cookie_for_backend_with_path(
            "risu-session=abc; Path=/pocket-other",
            &prefix,
            &base_path,
        );
        assert_eq!(
            unrelated,
            format!("{prefix}risu-session=abc; Path=/pocket-other")
        );
    }

    #[test]
    fn enforces_strict_loopback_host_header_and_rewrites_backend_redirects() {
        let mut missing_host = HeaderMap::new();
        assert!(!is_loopback_host(&missing_host, 31001));
        missing_host.insert(header::HOST, HeaderValue::from_static("127.0.0.1"));
        assert!(!is_loopback_host(&missing_host, 31001));
        assert!(is_loopback_host(&missing_host, 80));

        let mut wrong_port = HeaderMap::new();
        wrong_port.insert(header::HOST, HeaderValue::from_static("127.0.0.1:31002"));
        assert!(!is_loopback_host(&wrong_port, 31001));

        let mut valid_host = HeaderMap::new();
        valid_host.insert(header::HOST, HeaderValue::from_static("localhost:31001"));
        assert!(is_loopback_host(&valid_host, 31001));

        assert_eq!(
            rewrite_backend_redirect_location(
                "https://risu.example.com/subpath/api/done?ok=1",
                "https://risu.example.com/subpath",
                "/subpath",
            )
            .as_deref(),
            Some("/api/done?ok=1")
        );
        assert_eq!(
            rewrite_backend_redirect_location(
                "/subpath/api/done",
                "https://risu.example.com/subpath",
                "/subpath",
            )
            .as_deref(),
            Some("/api/done")
        );
        assert_eq!(
            rewrite_backend_redirect_location(
                "https://evil.example/login",
                "https://risu.example.com/subpath",
                "/subpath",
            ),
            None
        );
    }
}
