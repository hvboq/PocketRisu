use crate::config::{
    backend_cookie_prefix, deterministic_port_for_backend, load_saved_config, persist_backend_port,
    remove_backend_port, remove_saved_config, resolve_backend_config, save_config,
    validate_and_normalize_backend_url, ConfigSource, STABLE_ORIGIN_PORT_BASE,
    STABLE_ORIGIN_PORT_SPAN,
};
use crate::probe::{build_probe_client, probe_backend, ProbeOutcome};
use crate::setup_page::render_setup_page;
use axum::body::{Body, Bytes};
use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequest, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock, Weak};
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, Mutex as TokioMutex};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;
use url::Url;
use uuid::Uuid;

pub const DESKTOP_TOKEN_HEADER: &str = "x-desktop-token";
const CONTROL_BODY_LIMIT_BYTES: usize = 64 * 1024;
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const LISTENER_GRACE_PERIOD: Duration = Duration::from_millis(50);
const LISTENER_RETIRE_TIMEOUT: Duration = Duration::from_secs(2);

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

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PortConflictInfo {
    pub backend_url: String,
    pub port: u16,
    pub detail: String,
}

enum BindPortError {
    SavedPortBusy { port: u16, detail: String },
    Other(String),
}

#[derive(Clone)]
struct ActiveSelection {
    backend_url: String,
    source: ConfigSource,
    origin: String,
    port: u16,
    port_conflict: Option<PortConflictInfo>,
}

struct ForceCloseSignal {
    closed: AtomicBool,
    waker: StdMutex<Option<Waker>>,
}

impl ForceCloseSignal {
    fn new() -> Self {
        Self {
            closed: AtomicBool::new(false),
            waker: StdMutex::new(None),
        }
    }

    fn trigger(&self) {
        self.closed.store(true, Ordering::Release);
        if let Ok(mut guard) = self.waker.lock() {
            if let Some(waker) = guard.take() {
                waker.wake();
            }
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn register_and_check(&self, cx: &Context<'_>) -> bool {
        if self.is_closed() {
            return true;
        }
        if let Ok(mut guard) = self.waker.lock() {
            *guard = Some(cx.waker().clone());
        }
        self.is_closed()
    }
}

struct ForceCloseRegistry {
    closed: AtomicBool,
    signals: StdMutex<Vec<Weak<ForceCloseSignal>>>,
}

impl ForceCloseRegistry {
    fn new() -> Self {
        Self {
            closed: AtomicBool::new(false),
            signals: StdMutex::new(Vec::new()),
        }
    }

    fn register(&self) -> Arc<ForceCloseSignal> {
        let signal = Arc::new(ForceCloseSignal::new());
        if self.closed.load(Ordering::Acquire) {
            signal.trigger();
            return signal;
        }
        if let Ok(mut guard) = self.signals.lock() {
            guard.retain(|w| w.strong_count() > 0);
            guard.push(Arc::downgrade(&signal));
        }
        if self.closed.load(Ordering::Acquire) {
            signal.trigger();
        }
        signal
    }

    fn trigger_all(&self) {
        self.closed.store(true, Ordering::Release);
        if let Ok(mut guard) = self.signals.lock() {
            for weak in guard.drain(..) {
                if let Some(signal) = weak.upgrade() {
                    signal.trigger();
                }
            }
        }
    }
}

struct ForceCloseStream {
    inner: TcpStream,
    signal: Arc<ForceCloseSignal>,
}

impl AsyncRead for ForceCloseStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.signal.register_and_check(cx) {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for ForceCloseStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.signal.is_closed() {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "listener retired",
            )));
        }
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        if self.signal.is_closed() {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "listener retired",
            )));
        }
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }
}

struct RetireableTcpListener {
    inner: TcpListener,
    registry: Arc<ForceCloseRegistry>,
}

impl axum::serve::Listener for RetireableTcpListener {
    type Io = ForceCloseStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (stream, addr) = <TcpListener as axum::serve::Listener>::accept(&mut self.inner).await;
        let signal = self.registry.register();
        (
            ForceCloseStream {
                inner: stream,
                signal,
            },
            addr,
        )
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

struct ManagedListener {
    addr: SocketAddr,
    origin: String,
    shutdown_tx: Option<oneshot::Sender<()>>,
    force_close: Option<Arc<ForceCloseRegistry>>,
    join_handle: Option<JoinHandle<()>>,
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
    control_origin: String,
    control_listener: TokioMutex<Option<ManagedListener>>,
    active: StdRwLock<ActiveSelection>,
    listeners: TokioMutex<HashMap<String, ManagedListener>>,
}

#[derive(Clone)]
struct ControlState {
    core: Arc<SharedBridgeCore>,
    listen_port: u16,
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
    pub control_addr: SocketAddr,
    pub control_base_url: String,
    pub addr: Option<SocketAddr>,
    pub base_url: String,
    pub desktop_token: String,
    core: Arc<SharedBridgeCore>,
}

impl BridgeHandle {
    pub fn control_base_url(&self) -> &str {
        &self.control_base_url
    }

    pub fn active_base_url(&self) -> String {
        self.core
            .active
            .read()
            .map(|a| a.origin.clone())
            .unwrap_or_else(|_| self.base_url.clone())
    }

    pub fn has_active_app_listener(&self) -> bool {
        !self.active_base_url().is_empty()
    }

    pub fn initial_window_url(&self) -> String {
        let active = self.active_base_url();
        if active.is_empty() {
            format!("{}/__desktop/setup", self.control_base_url)
        } else {
            format!("{active}/")
        }
    }

    pub fn active_backend_url(&self) -> String {
        self.core
            .active
            .read()
            .map(|a| a.backend_url.clone())
            .unwrap_or_default()
    }

    pub fn shutdown(&mut self) {
        if let Ok(mut control) = self.core.control_listener.try_lock() {
            if let Some(mut entry) = control.take() {
                if let Some(tx) = entry.shutdown_tx.take() {
                    let _ = tx.send(());
                }
                if let Some(fc) = entry.force_close.take() {
                    fc.trigger_all();
                }
            }
        }
        if let Ok(mut listeners) = self.core.listeners.try_lock() {
            for (_, mut entry) in listeners.drain() {
                if let Some(tx) = entry.shutdown_tx.take() {
                    let _ = tx.send(());
                }
                if let Some(fc) = entry.force_close.take() {
                    fc.trigger_all();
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
    #[serde(skip_serializing_if = "Option::is_none")]
    saved: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    port_conflict: Option<PortConflictInfo>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackendUrlPayload {
    backend_url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackendConfigPayload {
    backend_url: String,
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReassignPortPayload {
    #[serde(default)]
    backend_url: Option<String>,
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
    let resolved = resolve_backend_config(&options.config_dir, options.env_backend_url.as_deref());

    let proxy_client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| format!("Failed to construct HTTP proxy client: {err}"))?;

    let probe_client = build_probe_client(Duration::from_secs(4))?;
    let desktop_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());

    // Bind the dedicated control listener first so setup/diagnostics always have an isolated origin,
    // even if the active backend's saved app port is currently busy.
    let control_tcp = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|err| format!("Failed to bind local desktop control listener: {err}"))?;
    let control_addr = control_tcp
        .local_addr()
        .map_err(|err| format!("Failed to inspect local control listener address: {err}"))?;
    let control_origin = format!("http://127.0.0.1:{}", control_addr.port());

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
        control_origin: control_origin.clone(),
        control_listener: TokioMutex::new(None),
        active: StdRwLock::new(ActiveSelection {
            backend_url: resolved.backend_url.clone(),
            source: resolved.source,
            origin: String::new(),
            port: 0,
            port_conflict: None,
        }),
        listeners: TokioMutex::new(HashMap::new()),
    });

    let control_state = ControlState {
        core: Arc::clone(&core),
        listen_port: control_addr.port(),
    };
    let control_app = control_router(control_state);
    let control_registry = Arc::new(ForceCloseRegistry::new());
    let control_listener = RetireableTcpListener {
        inner: control_tcp,
        registry: Arc::clone(&control_registry),
    };
    let (control_shutdown_tx, control_shutdown_rx) = oneshot::channel::<()>();
    let control_join = tokio::spawn(async move {
        let server = axum::serve(control_listener, control_app).with_graceful_shutdown(async {
            let _ = control_shutdown_rx.await;
        });
        if let Err(err) = server.await {
            eprintln!("[PocketRisu Desktop] Control server error: {err}");
        }
    });
    {
        let mut control_slot = core.control_listener.lock().await;
        *control_slot = Some(ManagedListener {
            addr: control_addr,
            origin: control_origin.clone(),
            shutdown_tx: Some(control_shutdown_tx),
            force_close: Some(control_registry),
            join_handle: Some(control_join),
        });
    }

    let (app_addr, app_origin) =
        match ensure_listener_for_backend(&core, &resolved.backend_url, resolved.source, false)
            .await
        {
            Ok((addr, origin)) => (Some(addr), origin),
            Err(BindPortError::SavedPortBusy { port, detail }) => {
                if let Ok(mut active) = core.active.write() {
                    active.backend_url = resolved.backend_url.clone();
                    active.source = resolved.source;
                    active.origin = String::new();
                    active.port = 0;
                    active.port_conflict = Some(PortConflictInfo {
                        backend_url: resolved.backend_url.clone(),
                        port,
                        detail,
                    });
                }
                (None, String::new())
            }
            Err(BindPortError::Other(err)) => {
                let mut handle = BridgeHandle {
                    control_addr,
                    control_base_url: control_origin,
                    addr: None,
                    base_url: String::new(),
                    desktop_token,
                    core,
                };
                handle.shutdown();
                return Err(err);
            }
        };

    Ok(BridgeHandle {
        control_addr,
        control_base_url: control_origin,
        addr: app_addr,
        base_url: app_origin,
        desktop_token,
        core,
    })
}

async fn bind_stable_loopback_port(
    config_dir: &Path,
    normalized_backend_url: &str,
    fixed_port: Option<u16>,
) -> Result<TcpListener, BindPortError> {
    if let Some(port) = fixed_port {
        return TcpListener::bind(("127.0.0.1", port)).await.map_err(|err| {
            BindPortError::Other(format!(
                "Failed to bind local desktop bridge on 127.0.0.1:{port}: {err}"
            ))
        });
    }

    let reserved = load_saved_config(config_dir)
        .map(|cfg| cfg.backend_ports)
        .unwrap_or_default();
    if let Some(&port) = reserved.get(normalized_backend_url) {
        return TcpListener::bind(("127.0.0.1", port)).await.map_err(|err| {
            BindPortError::SavedPortBusy {
                port,
                detail: format!("Saved desktop port {port} is unavailable: {err}"),
            }
        });
    }

    let base = deterministic_port_for_backend(normalized_backend_url) - STABLE_ORIGIN_PORT_BASE;
    for step in 0..STABLE_ORIGIN_PORT_SPAN {
        let candidate = STABLE_ORIGIN_PORT_BASE + (base + step) % STABLE_ORIGIN_PORT_SPAN;
        if reserved.values().any(|&port| port == candidate) {
            continue;
        }
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", candidate)).await {
            persist_backend_port(config_dir, normalized_backend_url, candidate)
                .map_err(BindPortError::Other)?;
            return Ok(listener);
        }
    }
    Err(BindPortError::Other(
        "No free desktop origin port is available".into(),
    ))
}

async fn control_security_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}

fn control_router(state: ControlState) -> Router {
    Router::new()
        .route("/__desktop/setup", get(handle_setup_page))
        .route("/__desktop/api/status", get(handle_desktop_status))
        .route("/__desktop/api/probe", post(handle_desktop_probe))
        .route("/__desktop/api/config", post(handle_desktop_config))
        .route("/__desktop/api/reset", post(handle_desktop_reset))
        .route(
            "/__desktop/api/reassign-port",
            post(handle_desktop_reassign_port),
        )
        .layer(axum::extract::DefaultBodyLimit::max(
            CONTROL_BODY_LIMIT_BYTES,
        ))
        .layer(middleware::from_fn(control_security_headers))
        .with_state(state)
}

fn app_router(state: ListenerState) -> Router {
    Router::new()
        .fallback(handle_fallback)
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(state)
}

async fn retire_listener(mut entry: ManagedListener) {
    if let Some(tx) = entry.shutdown_tx.take() {
        let _ = tx.send(());
    }
    let Some(mut handle) = entry.join_handle.take() else {
        if let Some(fc) = entry.force_close.take() {
            fc.trigger_all();
        }
        return;
    };
    if tokio::time::timeout(LISTENER_GRACE_PERIOD, &mut handle)
        .await
        .is_ok()
    {
        return;
    }
    if let Some(fc) = entry.force_close.take() {
        fc.trigger_all();
    }
    if tokio::time::timeout(LISTENER_RETIRE_TIMEOUT, &mut handle)
        .await
        .is_err()
    {
        handle.abort();
    }
}

async fn ensure_listener_for_backend(
    core: &Arc<SharedBridgeCore>,
    backend_url: &str,
    source: ConfigSource,
    save_selection: bool,
) -> Result<(SocketAddr, String), BindPortError> {
    let normalized =
        validate_and_normalize_backend_url(backend_url).map_err(BindPortError::Other)?;
    let listener_key = if core.fixed_port.is_some() {
        "__fixed__".to_string()
    } else {
        normalized.clone()
    };

    let (addr, origin, stale_listeners) = {
        let mut listeners = core.listeners.lock().await;
        let (addr, origin) = if let Some(existing) = listeners.get(&listener_key) {
            (existing.addr, existing.origin.clone())
        } else {
            let tcp =
                bind_stable_loopback_port(&core.config_dir, &normalized, core.fixed_port).await?;
            let addr = tcp.local_addr().map_err(|err| {
                BindPortError::Other(format!("Failed to inspect local bridge address: {err}"))
            })?;
            let origin = format!("http://127.0.0.1:{}", addr.port());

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

            let app = app_router(state);
            let registry = Arc::new(ForceCloseRegistry::new());
            let retireable_tcp = RetireableTcpListener {
                inner: tcp,
                registry: Arc::clone(&registry),
            };

            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
            let join_handle = tokio::spawn(async move {
                let server = axum::serve(retireable_tcp, app).with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                });
                if let Err(err) = server.await {
                    eprintln!("[PocketRisu Desktop] Bridge server error: {err}");
                }
            });

            listeners.insert(
                listener_key.clone(),
                ManagedListener {
                    addr,
                    origin: origin.clone(),
                    shutdown_tx: Some(shutdown_tx),
                    force_close: Some(registry),
                    join_handle: Some(join_handle),
                },
            );
            (addr, origin)
        };

        let stale_keys: Vec<String> = listeners
            .keys()
            .filter(|k| *k != &listener_key)
            .cloned()
            .collect();
        let mut stale = Vec::with_capacity(stale_keys.len());
        for key in stale_keys {
            if let Some(entry) = listeners.remove(&key) {
                stale.push(entry);
            }
        }
        (addr, origin, stale)
    };

    for entry in stale_listeners {
        retire_listener(entry).await;
    }

    if save_selection {
        save_config(&core.config_dir, &normalized).map_err(BindPortError::Other)?;
    }

    if let Ok(mut active) = core.active.write() {
        active.backend_url = normalized;
        active.source = source;
        active.origin = origin.clone();
        active.port = addr.port();
        active.port_conflict = None;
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

/// Extracts any normalized non-root subpath prefix from a backend URL (e.g. `"/risu"` or `""`).
pub fn backend_base_path_from_url(raw_url: &str) -> String {
    let Ok(parsed) = Url::parse(raw_url) else {
        return String::new();
    };
    parsed.path().trim_end_matches('/').to_string()
}

/// Rewrites an upstream `Set-Cookie` header for the loopback bridge:
/// - Namespaces the cookie name with the backend-specific `cookie_prefix` so cookies from
///   different self-hosted backends cannot leak across ports on `127.0.0.1` (RFC 6265 scopes
///   cookies by host, not port).
/// - Strips `Secure` and `Domain=...` so HTTPS/remote self-hosted backends work seamlessly over
///   the local `http://127.0.0.1` loopback leg.
/// - Downgrades `SameSite=None` to `SameSite=Lax` after stripping `Secure` so modern browsers do
///   not reject the cookie on `http://127.0.0.1`.
/// - Rewrites subpath-scoped `Path=` attributes relative to `backend_base_path`.
pub fn rewrite_set_cookie_for_backend(
    raw: &str,
    cookie_prefix: &str,
    backend_base_path: &str,
) -> String {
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
        if let Some((attr_name, attr_val)) = trimmed.split_once('=') {
            let attr_lower = attr_name.trim().to_ascii_lowercase();
            if attr_lower == "samesite" && attr_val.trim().eq_ignore_ascii_case("none") {
                out.push("SameSite=Lax".to_string());
                continue;
            }
            if attr_lower == "path" && !backend_base_path.is_empty() {
                let clean_path = attr_val.trim();
                if clean_path == backend_base_path {
                    out.push("Path=/".to_string());
                    continue;
                }
                if let Some(stripped) = clean_path.strip_prefix(backend_base_path) {
                    if stripped.starts_with('/') {
                        out.push(format!("Path={stripped}"));
                        continue;
                    }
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

pub fn is_loopback_host(headers: &HeaderMap, expected_port: u16) -> bool {
    let Some(host_val) = headers.get(header::HOST) else {
        return false;
    };
    let Ok(host) = host_val.to_str() else {
        return false;
    };
    let host = host.trim();
    let expected_ip = format!("127.0.0.1:{expected_port}");
    let expected_localhost = format!("localhost:{expected_port}");
    if host.eq_ignore_ascii_case(&expected_ip) || host.eq_ignore_ascii_case(&expected_localhost) {
        return true;
    }
    expected_port == 80
        && (host.eq_ignore_ascii_case("127.0.0.1") || host.eq_ignore_ascii_case("localhost"))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn is_local_bridge_origin(origin: &str, listen_port: u16) -> bool {
    let expected_ip = format!("http://127.0.0.1:{listen_port}");
    let expected_localhost = format!("http://localhost:{listen_port}");
    origin.eq_ignore_ascii_case(&expected_ip) || origin.eq_ignore_ascii_case(&expected_localhost)
}

fn verify_loopback_origin_and_site(
    headers: &HeaderMap,
    listen_port: u16,
    rejected_label: &str,
) -> Result<(), Response> {
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        if !is_local_bridge_origin(origin, listen_port) {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                format!("Cross-origin {rejected_label} request rejected"),
            ));
        }
    }

    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        if !matches!(site, "same-origin" | "none") {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                format!("Cross-site {rejected_label} request rejected"),
            ));
        }
    }

    Ok(())
}

fn verify_desktop_mutation(state: &ControlState, headers: &HeaderMap) -> Result<(), Response> {
    if !is_loopback_host(headers, state.listen_port) {
        return Err(json_error(StatusCode::FORBIDDEN, "Invalid Host header"));
    }

    let provided_token = headers
        .get(DESKTOP_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !constant_time_eq(
        provided_token.as_bytes(),
        state.core.desktop_token.as_bytes(),
    ) {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Missing or invalid desktop token",
        ));
    }

    verify_loopback_origin_and_site(headers, state.listen_port, "desktop control")?;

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

fn port_conflict_response(backend_url: String, port: u16, detail: String) -> Response {
    let conflict = PortConflictInfo {
        backend_url,
        port,
        detail: detail.clone(),
    };
    (
        StatusCode::CONFLICT,
        Json(serde_json::json!({
            "error": detail,
            "portConflict": conflict,
        })),
    )
        .into_response()
}

async fn handle_setup_page(State(state): State<ControlState>, headers: HeaderMap) -> Response {
    if !is_loopback_host(&headers, state.listen_port) {
        return json_error(StatusCode::FORBIDDEN, "Invalid Host header");
    }

    let html = render_setup_page(&state.core.desktop_token, &state.core.app_version);
    let mut res = Html(html).into_response();
    res.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
        ),
    );
    res
}

async fn handle_desktop_status(State(state): State<ControlState>, headers: HeaderMap) -> Response {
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
            origin: String::new(),
            port: 0,
            port_conflict: None,
        });
    let probe = probe_backend(&state.core.probe_client, &active.backend_url).await;

    Json(DesktopStatusResponse {
        backend_url: active.backend_url,
        source: active.source,
        app_version: state.core.app_version.clone(),
        target_origin: active.origin,
        probe,
        saved: None,
        port_conflict: active.port_conflict,
    })
    .into_response()
}

async fn handle_desktop_probe(
    State(state): State<ControlState>,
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
    State(state): State<ControlState>,
    headers: HeaderMap,
    Json(payload): Json<BackendConfigPayload>,
) -> Response {
    if let Err(resp) = verify_desktop_mutation(&state, &headers) {
        return resp;
    }

    let candidate = match validate_and_normalize_backend_url(&payload.backend_url) {
        Ok(url) => url,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
    };

    let probe = probe_backend(&state.core.probe_client, &candidate).await;
    if !probe.is_compatible() && !payload.force {
        let active = state
            .core
            .active
            .read()
            .map(|a| a.clone())
            .unwrap_or(ActiveSelection {
                backend_url: String::new(),
                source: ConfigSource::Default,
                origin: String::new(),
                port: 0,
                port_conflict: None,
            });
        return Json(DesktopStatusResponse {
            backend_url: candidate,
            source: active.source,
            app_version: state.core.app_version.clone(),
            target_origin: active.origin,
            probe,
            saved: Some(false),
            port_conflict: active.port_conflict,
        })
        .into_response();
    }

    let (_addr, target_origin) =
        match ensure_listener_for_backend(&state.core, &candidate, ConfigSource::Saved, true).await
        {
            Ok(pair) => pair,
            Err(BindPortError::SavedPortBusy { port, detail }) => {
                if let Ok(mut active) = state.core.active.write() {
                    active.port_conflict = Some(PortConflictInfo {
                        backend_url: candidate.clone(),
                        port,
                        detail: detail.clone(),
                    });
                }
                return port_conflict_response(candidate, port, detail);
            }
            Err(BindPortError::Other(err)) => {
                return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
            }
        };

    Json(DesktopStatusResponse {
        backend_url: candidate,
        source: ConfigSource::Saved,
        app_version: state.core.app_version.clone(),
        target_origin,
        probe,
        saved: Some(true),
        port_conflict: None,
    })
    .into_response()
}

async fn handle_desktop_reset(State(state): State<ControlState>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_desktop_mutation(&state, &headers) {
        return resp;
    }

    if let Err(err) = remove_saved_config(&state.core.config_dir) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    let resolved = resolve_backend_config(
        &state.core.config_dir,
        state.core.env_backend_url.as_deref(),
    );

    let (_addr, target_origin) = match ensure_listener_for_backend(
        &state.core,
        &resolved.backend_url,
        resolved.source,
        false,
    )
    .await
    {
        Ok(pair) => pair,
        Err(BindPortError::SavedPortBusy { port, detail }) => {
            if let Ok(mut active) = state.core.active.write() {
                active.backend_url = resolved.backend_url.clone();
                active.source = resolved.source;
                active.origin = String::new();
                active.port = 0;
                active.port_conflict = Some(PortConflictInfo {
                    backend_url: resolved.backend_url.clone(),
                    port,
                    detail: detail.clone(),
                });
            }
            return port_conflict_response(resolved.backend_url, port, detail);
        }
        Err(BindPortError::Other(err)) => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
        }
    };

    let probe = probe_backend(&state.core.probe_client, &resolved.backend_url).await;
    Json(DesktopStatusResponse {
        backend_url: resolved.backend_url,
        source: resolved.source,
        app_version: state.core.app_version.clone(),
        target_origin,
        probe,
        saved: None,
        port_conflict: None,
    })
    .into_response()
}

async fn handle_desktop_reassign_port(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_desktop_mutation(&state, &headers) {
        return resp;
    }

    let payload = if body.is_empty() {
        ReassignPortPayload::default()
    } else {
        match serde_json::from_slice::<ReassignPortPayload>(&body) {
            Ok(parsed) => parsed,
            Err(err) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("Invalid reassign-port payload: {err}"),
                );
            }
        }
    };

    let active = state
        .core
        .active
        .read()
        .map(|a| a.clone())
        .unwrap_or(ActiveSelection {
            backend_url: String::new(),
            source: ConfigSource::Default,
            origin: String::new(),
            port: 0,
            port_conflict: None,
        });

    let requested_url = payload
        .backend_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let (target_url, next_source, save_selection) = match requested_url {
        Some(raw) => match validate_and_normalize_backend_url(&raw) {
            Ok(normalized) => {
                if normalized == active.backend_url {
                    let is_saved = matches!(active.source, ConfigSource::Saved);
                    (normalized, active.source, is_saved)
                } else {
                    (normalized, ConfigSource::Saved, true)
                }
            }
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        },
        None => {
            let fallback_url = active
                .port_conflict
                .as_ref()
                .map(|c| c.backend_url.clone())
                .unwrap_or_else(|| active.backend_url.clone());
            if fallback_url.is_empty() {
                return json_error(StatusCode::BAD_REQUEST, "No backend URL configured");
            }
            if fallback_url == active.backend_url {
                let is_saved = matches!(active.source, ConfigSource::Saved);
                (fallback_url, active.source, is_saved)
            } else {
                (fallback_url, ConfigSource::Saved, true)
            }
        }
    };

    if let Err(err) = remove_backend_port(&state.core.config_dir, &target_url) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    let (_addr, target_origin) =
        match ensure_listener_for_backend(&state.core, &target_url, next_source, save_selection)
            .await
        {
            Ok(pair) => pair,
            Err(BindPortError::SavedPortBusy { port, detail }) => {
                return port_conflict_response(target_url, port, detail);
            }
            Err(BindPortError::Other(err)) => {
                return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
            }
        };

    let probe = probe_backend(&state.core.probe_client, &target_url).await;
    Json(DesktopStatusResponse {
        backend_url: target_url,
        source: next_source,
        app_version: state.core.app_version.clone(),
        target_origin,
        probe,
        saved: save_selection.then_some(true),
        port_conflict: None,
    })
    .into_response()
}

async fn handle_fallback(State(state): State<ListenerState>, req: Request) -> Response {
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
            state.listen_port,
            req,
            Some(&cookie_prefix),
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
                let setup_url = format!("{}/__desktop/setup", state.core.control_origin);
                return Response::builder()
                    .status(StatusCode::FOUND)
                    .header(header::LOCATION, setup_url)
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

fn is_wire_close_code(code: u16) -> bool {
    (1000..5000).contains(&code) && !matches!(code, 1005 | 1006 | 1015)
}

async fn handle_websocket_proxy(state: ListenerState, req: Request) -> Response {
    if let Err(resp) =
        verify_loopback_origin_and_site(req.headers(), state.listen_port, "WebSocket")
    {
        return resp;
    }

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

    let forwarded_cookie = cookie_prefix.as_ref().and_then(|prefix| {
        let collected: Vec<String> = req
            .headers()
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter_map(|raw| filter_request_cookies_for_backend(raw, prefix))
            .collect();
        (!collected.is_empty()).then(|| collected.join("; "))
    });
    let forwarded_auth = if cookie_prefix.is_some() {
        req.headers()
            .get("risu-auth")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    } else {
        None
    };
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

    let (upstream_stream, upstream_resp) = match tokio::time::timeout(
        WS_CONNECT_TIMEOUT,
        tokio_tungstenite::connect_async(upstream_req),
    )
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("Failed to connect upstream WebSocket: {err}"),
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::GATEWAY_TIMEOUT,
                "Timed out connecting to upstream WebSocket",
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
        if protocols.iter().any(|p| p == selected) {
            ws_upgrade = ws_upgrade.protocols([selected.to_string()]);
        }
    }

    ws_upgrade.on_upgrade(move |client_socket| async move {
        pump_websockets(client_socket, upstream_stream).await;
    })
}

async fn pump_websockets<S>(client_socket: WebSocket, upstream_socket: S)
where
    S: futures_util::Stream<
            Item = Result<TungsteniteMessage, tokio_tungstenite::tungstenite::Error>,
        > + futures_util::Sink<TungsteniteMessage, Error = tokio_tungstenite::tungstenite::Error>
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
                AxumWsMessage::Close(frame) => {
                    let close_frame = frame.and_then(|f| {
                        is_wire_close_code(f.code).then(|| {
                            tokio_tungstenite::tungstenite::protocol::CloseFrame {
                                code: f.code.into(),
                                reason: f.reason.as_str().to_owned().into(),
                            }
                        })
                    });
                    let _ = upstream_tx
                        .send(TungsteniteMessage::Close(close_frame))
                        .await;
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
                TungsteniteMessage::Close(frame) => {
                    let close_frame = frame.and_then(|f| {
                        let code: u16 = f.code.into();
                        is_wire_close_code(code).then(|| axum::extract::ws::CloseFrame {
                            code,
                            reason: f.reason.as_str().to_owned().into(),
                        })
                    });
                    let _ = client_tx.send(AxumWsMessage::Close(close_frame)).await;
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
    let path_and_query = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/");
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
    listen_port: u16,
    req: Request,
    backend_cookie_prefix: Option<&str>,
) -> Response {
    let is_backend = backend_cookie_prefix.is_some();
    let backend_base_path = if is_backend {
        backend_base_path_from_url(target_base)
    } else {
        String::new()
    };
    let backend_origin = if is_backend {
        Url::parse(target_base)
            .ok()
            .filter(|u| u.origin().is_tuple())
            .map(|u| u.origin().ascii_serialization())
    } else {
        None
    };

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
            }
            continue;
        }
        if name == header::ORIGIN {
            if let Some(ref upstream_origin) = backend_origin {
                if let Ok(raw_origin) = value.to_str() {
                    if is_local_bridge_origin(raw_origin, listen_port) {
                        outgoing = outgoing.header(name.as_str(), upstream_origin.as_bytes());
                        continue;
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

    let status =
        StatusCode::from_u16(upstream_resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);

    if let Some(headers_mut) = builder.headers_mut() {
        for (name, value) in upstream_resp.headers() {
            if is_hop_by_hop_header(name) {
                continue;
            }
            if name == header::SET_COOKIE {
                if let Some(prefix) = backend_cookie_prefix {
                    if let Ok(raw_cookie) = value.to_str() {
                        let rewritten =
                            rewrite_set_cookie_for_backend(raw_cookie, prefix, &backend_base_path);
                        if let Ok(hv) = HeaderValue::from_str(&rewritten) {
                            headers_mut.append(header::SET_COOKIE, hv);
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

async fn serve_frontend(state: &ListenerState, req: Request, inject_globals: bool) -> Response {
    match &state.core.asset_source {
        AssetSource::ViteDevProxy { dev_url } => {
            if inject_globals {
                return serve_vite_injected_html(&state.core.proxy_client, dev_url, req).await;
            }
            proxy_http_request(
                &state.core.proxy_client,
                dev_url,
                state.listen_port,
                req,
                None,
            )
            .await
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

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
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

    #[tokio::test]
    async fn origin_ports_remain_reserved_after_reset_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let a = "http://server-a.test";
        let b = "http://server-b.test";
        let preferred = deterministic_port_for_backend(b);
        persist_backend_port(dir.path(), a, preferred).unwrap();
        remove_saved_config(dir.path()).unwrap();
        let listener = bind_stable_loopback_port(dir.path(), b, None)
            .await
            .ok()
            .unwrap();
        let assigned = listener.local_addr().unwrap().port();
        assert_ne!(assigned, preferred);
        assert!(matches!(
            bind_stable_loopback_port(dir.path(), b, None).await,
            Err(BindPortError::SavedPortBusy { port, .. }) if port == assigned
        ));
        drop(listener);
        let restarted = bind_stable_loopback_port(dir.path(), b, None)
            .await
            .ok()
            .unwrap();
        assert_eq!(restarted.local_addr().unwrap().port(), assigned);
    }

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
        let input =
            "<!DOCTYPE html><html><head><meta charset=\"UTF-8\"></head><body></body></html>";
        let out = inject_desktop_globals(input);
        assert!(out.starts_with("<!DOCTYPE html><html><head><script>globalThis.__NODE__ = true; globalThis.__PATCH_SYNC__ = true; globalThis.__POCKETRISU_DESKTOP__ = true;</script><meta"));
    }

    #[test]
    fn namespaces_and_filters_cookies_per_backend() {
        let prefix_a = backend_cookie_prefix("http://127.0.0.1:6001");
        let prefix_b = backend_cookie_prefix("http://127.0.0.1:6002");

        let raw = "risu-session=abc123; HttpOnly; SameSite=Strict; Secure; Domain=risu.example.com; Max-Age=604800; Path=/";
        let rewritten_a = rewrite_set_cookie_for_backend(raw, &prefix_a, "");
        assert_eq!(
            rewritten_a,
            format!(
                "{prefix_a}risu-session=abc123; HttpOnly; SameSite=Strict; Max-Age=604800; Path=/"
            )
        );

        let subpath_raw = "risu-session=xyz; HttpOnly; SameSite=None; Secure; Path=/risu/api";
        let rewritten_sub = rewrite_set_cookie_for_backend(subpath_raw, &prefix_a, "/risu");
        assert_eq!(
            rewritten_sub,
            format!("{prefix_a}risu-session=xyz; HttpOnly; SameSite=Lax; Path=/api")
        );

        let root_subpath_raw = "risu-session=xyz; SameSite=None; Secure; Path=/risu";
        let rewritten_root_sub =
            rewrite_set_cookie_for_backend(root_subpath_raw, &prefix_a, "/risu");
        assert_eq!(
            rewritten_root_sub,
            format!("{prefix_a}risu-session=xyz; SameSite=Lax; Path=/")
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
    fn loopback_host_validation_requires_explicit_matching_port() {
        let missing = HeaderMap::new();
        assert!(!is_loopback_host(&missing, 32000));

        let mut wrong_port = HeaderMap::new();
        wrong_port.insert(header::HOST, HeaderValue::from_static("127.0.0.1:32001"));
        assert!(!is_loopback_host(&wrong_port, 32000));

        let mut bare = HeaderMap::new();
        bare.insert(header::HOST, HeaderValue::from_static("127.0.0.1"));
        assert!(!is_loopback_host(&bare, 32000));
        assert!(is_loopback_host(&bare, 80));

        let mut valid_ip = HeaderMap::new();
        valid_ip.insert(header::HOST, HeaderValue::from_static("127.0.0.1:32000"));
        assert!(is_loopback_host(&valid_ip, 32000));

        let mut valid_localhost = HeaderMap::new();
        valid_localhost.insert(header::HOST, HeaderValue::from_static("LOCALHOST:32000"));
        assert!(is_loopback_host(&valid_localhost, 32000));
    }
}
