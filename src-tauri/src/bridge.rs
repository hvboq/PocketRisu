use crate::config::{
    backend_cookie_prefix, clear_saved_config_and_persist_port, deterministic_port_for_backend,
    load_saved_config, persist_backend_port, resolve_backend_config, save_config_and_port,
    validate_and_normalize_backend_url, ConfigSource, DEFAULT_BACKEND_URL, ENV_BRIDGE_PORT,
    STABLE_ORIGIN_PORT_BASE, STABLE_ORIGIN_PORT_SPAN,
};
use crate::probe::{
    build_probe_client_with_ca, load_backend_ca_from_env, probe_backend, BackendCa, ProbeOutcome,
};
use crate::setup_page::render_setup_page;
use axum::body::Body;
use axum::extract::ws::{
    CloseFrame as AxumCloseFrame, Message as AxumWsMessage, WebSocket, WebSocketUpgrade,
};
use axum::extract::{DefaultBodyLimit, FromRequest, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Mutex as TokioMutex};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame as TungsteniteCloseFrame;
use tokio_tungstenite::tungstenite::{Error as TungsteniteError, Message as TungsteniteMessage};
use url::Url;
use uuid::Uuid;

pub const DESKTOP_TOKEN_HEADER: &str = "x-desktop-token";
const CONTROL_LISTENER_KEY: &str = "__control__";
const SETUP_PAGE_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

#[derive(Clone)]
pub enum AssetSource {
    #[cfg(feature = "desktop-shell")]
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
    task: JoinHandle<()>,
}

struct SharedBridgeCore {
    fixed_port: Option<u16>,
    config_dir: PathBuf,
    env_backend_url: Option<String>,
    env_override_error: Option<String>,
    control_origin: String,
    control_port: u16,
    asset_source: AssetSource,
    proxy_client: reqwest::Client,
    probe_client: reqwest::Client,
    backend_ws_connector: Option<tokio_tungstenite::Connector>,
    desktop_token: String,
    app_version: String,
    addr_file: Option<PathBuf>,
    active: StdRwLock<ActiveSelection>,
    shutdown_senders: StdMutex<HashMap<String, oneshot::Sender<()>>>,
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
    pub addr: SocketAddr,
    pub base_url: String,
    pub control_addr: SocketAddr,
    pub control_base_url: String,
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

    pub fn control_base_url(&self) -> String {
        self.control_base_url.clone()
    }

    pub fn active_backend_url(&self) -> String {
        self.core
            .active
            .read()
            .map(|a| a.backend_url.clone())
            .unwrap_or_default()
    }

    pub fn shutdown(&mut self) {
        let mut senders = self
            .core
            .shutdown_senders
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (_, tx) in senders.drain() {
            let _ = tx.send(());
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
    #[serde(skip_serializing_if = "Option::is_none")]
    env_override_error: Option<String>,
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

async fn bind_control_listener(
    fixed_port: Option<u16>,
    reserved_ports: &HashSet<u16>,
) -> Result<(TcpListener, SocketAddr, String), String> {
    let mut deferred_fallback: Option<(TcpListener, SocketAddr)> = None;
    for _ in 0..32 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|err| {
            format!("Failed to bind local desktop control listener on 127.0.0.1:0: {err}")
        })?;
        let addr = listener
            .local_addr()
            .map_err(|err| format!("Failed to inspect local desktop control address: {err}"))?;
        let port = addr.port();
        if fixed_port != Some(port) && !reserved_ports.contains(&port) {
            let origin = format!("http://127.0.0.1:{port}");
            return Ok((listener, addr, origin));
        }
        deferred_fallback.get_or_insert((listener, addr));
    }

    if let Some((listener, addr)) = deferred_fallback {
        let origin = format!("http://127.0.0.1:{}", addr.port());
        return Ok((listener, addr, origin));
    }

    Err("Failed to bind local desktop control listener.".to_string())
}

pub async fn start_bridge(options: BridgeOptions) -> Result<BridgeHandle, String> {
    start_bridge_with_ca(options, load_backend_ca_from_env()?).await
}

async fn start_bridge_with_ca(
    options: BridgeOptions,
    custom_ca: Option<BackendCa>,
) -> Result<BridgeHandle, String> {
    let resolved = resolve_backend_config(
        &options.config_dir,
        options.env_backend_url.as_deref(),
    );

    if let Some(ref err) = resolved.env_override_error {
        eprintln!("[PocketRisu Desktop] {err}");
    }

    let fixed_port = options.fixed_port.filter(|p| *p > 0);
    let mut reserved_for_control: HashSet<u16> = resolved.backend_ports.values().copied().collect();
    reserved_for_control.insert(deterministic_port_for_backend(&resolved.backend_url));
    let (control_tcp, control_addr, control_origin) =
        bind_control_listener(fixed_port, &reserved_for_control).await?;

    let (ca_cert, backend_ws_connector) = match custom_ca {
        Some(ca) => (Some(ca.certificate), Some(ca.websocket_connector)),
        None => (None, None),
    };
    let mut client_builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .redirect(reqwest::redirect::Policy::none());
    if let Some(ref cert) = ca_cert {
        client_builder = client_builder.add_root_certificate(cert.clone());
    }
    let proxy_client = client_builder
        .build()
        .map_err(|err| format!("Failed to construct HTTP proxy client: {err}"))?;

    let probe_client = build_probe_client_with_ca(Duration::from_secs(4), ca_cert)?;
    let desktop_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());

    let core = Arc::new(SharedBridgeCore {
        fixed_port,
        config_dir: options.config_dir,
        env_backend_url: options.env_backend_url,
        env_override_error: resolved.env_override_error,
        control_origin: control_origin.clone(),
        control_port: control_addr.port(),
        asset_source: options.asset_source,
        proxy_client,
        probe_client,
        backend_ws_connector,
        desktop_token: desktop_token.clone(),
        app_version: options.app_version,
        addr_file: options.addr_file,
        active: StdRwLock::new(ActiveSelection {
            backend_url: resolved.backend_url.clone(),
            source: resolved.source,
            origin: String::new(),
            port: 0,
        }),
        shutdown_senders: StdMutex::new(HashMap::new()),
        listeners: TokioMutex::new(HashMap::new()),
    });

    let (addr, origin) = switch_backend_listener(
        &core,
        &resolved.backend_url,
        resolved.source,
        SwitchPersist::StartupPortOnly,
    )
    .await
    .map_err(|err| err.into_message())?;

    let control_state = ControlState {
        core: Arc::clone(&core),
        listen_port: control_addr.port(),
    };
    let control_app = control_router(control_state);
    let (ctrl_shutdown_tx, ctrl_shutdown_rx) = oneshot::channel::<()>();
    core.shutdown_senders
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(CONTROL_LISTENER_KEY.to_string(), ctrl_shutdown_tx);
    tokio::spawn(async move {
        let server = axum::serve(control_tcp, control_app).with_graceful_shutdown(async {
            let _ = ctrl_shutdown_rx.await;
        });
        if let Err(err) = server.await {
            eprintln!("[PocketRisu Desktop] Control server error: {err}");
        }
    });

    Ok(BridgeHandle {
        addr,
        base_url: origin,
        control_addr,
        control_base_url: control_origin,
        desktop_token,
        core,
    })
}

fn control_router(state: ControlState) -> Router {
    Router::new()
        .route("/__desktop/setup", get(handle_setup_page))
        .route("/__desktop/api/status", get(handle_desktop_status))
        .route("/__desktop/api/probe", post(handle_desktop_probe))
        .route("/__desktop/api/config", post(handle_desktop_config))
        .route("/__desktop/api/reset", post(handle_desktop_reset))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(state)
}

fn app_router(state: ListenerState) -> Router {
    Router::new()
        .fallback(handle_fallback)
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

#[derive(Clone, Copy)]
enum SwitchPersist {
    StartupPortOnly,
    SaveConfig,
    ClearSavedConfig,
}

enum SwitchError {
    Conflict(String),
    Storage(String),
}

impl SwitchError {
    fn into_message(self) -> String {
        match self {
            SwitchError::Conflict(msg) | SwitchError::Storage(msg) => msg,
        }
    }
}

async fn bind_stable_loopback_port(
    config_dir: &Path,
    normalized_backend_url: &str,
    fixed_port: Option<u16>,
    control_port: u16,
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

    // Reserve every port already owned by any other backend URL (plus the isolated control port)
    // so two backends that hash to the same preferred port can never share one WebView origin.
    let mut reserved_ports: HashSet<u16> = saved_ports
        .iter()
        .filter(|(url, _)| url.as_str() != normalized_backend_url)
        .map(|(_, &port)| port)
        .collect();
    reserved_ports.insert(control_port);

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

async fn switch_backend_listener(
    core: &Arc<SharedBridgeCore>,
    backend_url: &str,
    source: ConfigSource,
    persist: SwitchPersist,
) -> Result<(SocketAddr, String), SwitchError> {
    let normalized =
        validate_and_normalize_backend_url(backend_url).map_err(SwitchError::Conflict)?;
    let listener_key = if core.fixed_port.is_some() {
        "__fixed__".to_string()
    } else {
        normalized.clone()
    };

    let mut listeners = core.listeners.lock().await;
    let (addr, origin) = if let Some(existing) = listeners.get(&listener_key) {
        let port_for_cfg = if core.fixed_port.is_none() {
            Some(existing.addr.port())
        } else {
            None
        };
        match persist {
            SwitchPersist::StartupPortOnly => {
                if let Some(p) = port_for_cfg {
                    persist_backend_port(&core.config_dir, &normalized, p)
                        .map_err(SwitchError::Storage)?;
                }
            }
            SwitchPersist::SaveConfig => {
                save_config_and_port(&core.config_dir, &normalized, port_for_cfg)
                    .map_err(SwitchError::Storage)?;
            }
            SwitchPersist::ClearSavedConfig => {
                clear_saved_config_and_persist_port(&core.config_dir, &normalized, port_for_cfg)
                    .map_err(SwitchError::Storage)?;
            }
        }
        (existing.addr, existing.origin.clone())
    } else {
        let tcp = bind_stable_loopback_port(
            &core.config_dir,
            &normalized,
            core.fixed_port,
            core.control_port,
        )
        .await
        .map_err(SwitchError::Conflict)?;
        let addr = tcp
            .local_addr()
            .map_err(|err| SwitchError::Conflict(format!("Failed to inspect local bridge address: {err}")))?;
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let port_for_cfg = if core.fixed_port.is_none() {
            Some(addr.port())
        } else {
            None
        };

        // Persist BEFORE spawning the new task or updating active state so disk errors abort cleanly.
        match persist {
            SwitchPersist::StartupPortOnly => {
                if let Some(p) = port_for_cfg {
                    persist_backend_port(&core.config_dir, &normalized, p)
                        .map_err(SwitchError::Storage)?;
                }
            }
            SwitchPersist::SaveConfig => {
                save_config_and_port(&core.config_dir, &normalized, port_for_cfg)
                    .map_err(SwitchError::Storage)?;
            }
            SwitchPersist::ClearSavedConfig => {
                clear_saved_config_and_persist_port(&core.config_dir, &normalized, port_for_cfg)
                    .map_err(SwitchError::Storage)?;
            }
        }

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

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        core.shutdown_senders
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(listener_key.clone(), shutdown_tx);

        let task = tokio::spawn(async move {
            let server = axum::serve(tcp, app).with_graceful_shutdown(async {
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
                task,
            },
        );
        (addr, origin)
    };

    // Tear down any superseded non-active app listeners so idle sockets do not linger.
    let stale_keys: Vec<String> = listeners
        .keys()
        .filter(|k| *k != &listener_key)
        .cloned()
        .collect();
    let mut stale_entries = Vec::new();
    for k in stale_keys {
        if let Some(entry) = listeners.remove(&k) {
            if let Some(tx) = core
                .shutdown_senders
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&k)
            {
                let _ = tx.send(());
            }
            stale_entries.push(entry);
        }
    }
    drop(listeners);

    for entry in stale_entries {
        let mut handle = entry.task;
        if tokio::time::timeout(Duration::from_millis(100), &mut handle)
            .await
            .is_err()
        {
            handle.abort();
            let _ = handle.await;
        }
    }

    if let Ok(mut active) = core.active.write() {
        active.backend_url = normalized;
        active.source = source;
        active.origin = origin.clone();
        active.port = addr.port();
    }

    if let Some(ref addr_file) = core.addr_file {
        let _ = write_addr_file_atomic(addr_file, &origin);
    }

    Ok((addr, origin))
}

fn write_addr_file_atomic(addr_file: &Path, origin: &str) -> std::io::Result<()> {
    if let Some(parent) = addr_file.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = addr_file
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("bridge-addr");
    let tmp_name = format!("{file_name}.tmp.{}.{}", std::process::id(), Uuid::new_v4().simple());
    let tmp_path = match addr_file.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => parent.join(tmp_name),
        None => PathBuf::from(tmp_name),
    };
    if let Err(err) = std::fs::write(&tmp_path, format!("{origin}\n")) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp_path, addr_file) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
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

pub fn is_remote_insecure_http(backend_url: &str) -> bool {
    let Ok(parsed) = Url::parse(backend_url) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Domain(host)) => !host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => !ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => !ip.is_loopback(),
        None => false,
    }
}

pub fn inject_desktop_globals(html: &str, backend_insecure: bool) -> String {
    let snippet = format!(
        "<script>globalThis.__NODE__ = true; globalThis.__PATCH_SYNC__ = true; globalThis.__POCKETRISU_DESKTOP__ = true; globalThis.__POCKETRISU_DESKTOP_BACKEND_INSECURE__ = {backend_insecure};</script>"
    );

    let lower = html.to_ascii_lowercase();
    if let Some(head_start) = lower.find("<head") {
        if let Some(rel_close) = lower[head_start..].find('>') {
            let insert_at = head_start + rel_close + 1;
            let mut out = String::with_capacity(html.len() + snippet.len());
            out.push_str(&html[..insert_at]);
            out.push_str(&snippet);
            out.push_str(&html[insert_at..]);
            return out;
        }
    }

    format!("{snippet}{html}")
}

fn extract_backend_base_path(target_base: &str) -> String {
    Url::parse(target_base)
        .ok()
        .map(|u| u.path().trim_end_matches('/').to_string())
        .unwrap_or_default()
}

/// Rewrites an upstream `Set-Cookie` header for the loopback bridge:
/// - Returns `None` for malformed pairs (missing `=` or empty name) so they are dropped.
/// - Namespaces the cookie name with the backend-specific `cookie_prefix` so cookies from
///   different self-hosted backends cannot leak across ports on `127.0.0.1` (RFC 6265 scopes
///   cookies by host, not port).
/// - Strips `Secure` and `Domain=...`, downgrades `SameSite=None` to `SameSite=Lax`, and strips
///   any upstream backend subpath prefix from `Path=...` so cookies work cleanly on loopback `/`.
pub fn rewrite_set_cookie_for_backend(
    raw: &str,
    cookie_prefix: &str,
    backend_base_path: &str,
) -> Option<String> {
    let normalized_base_path = backend_base_path.trim_end_matches('/');
    let mut parts = raw.split(';');
    let first = parts.next()?;
    let trimmed_first = first.trim();
    let (name, val) = trimmed_first.split_once('=')?;
    let clean_name = name.trim();
    if clean_name.is_empty() {
        return None;
    }
    let namespaced_pair = format!("{cookie_prefix}{clean_name}={val}");

    let mut out = vec![namespaced_pair];
    for attr in parts {
        let trimmed = attr.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.eq_ignore_ascii_case("secure") {
            continue;
        }
        if let Some((attr_name, attr_val)) = trimmed.split_once('=') {
            let attr_name_lower = attr_name.trim().to_ascii_lowercase();
            let attr_val_trimmed = attr_val.trim();
            match attr_name_lower.as_str() {
                "domain" => continue,
                "samesite" if attr_val_trimmed.eq_ignore_ascii_case("none") => {
                    out.push("SameSite=Lax".to_string());
                    continue;
                }
                "path" if !normalized_base_path.is_empty() => {
                    if attr_val_trimmed == normalized_base_path {
                        out.push("Path=/".to_string());
                        continue;
                    }
                    let prefix_with_slash = format!("{normalized_base_path}/");
                    if let Some(rest) = attr_val_trimmed.strip_prefix(&prefix_with_slash) {
                        let sub = rest.trim_start_matches('/');
                        if sub.is_empty() {
                            out.push("Path=/".to_string());
                        } else {
                            out.push(format!("Path=/{sub}"));
                        }
                        continue;
                    }
                }
                _ => {}
            }
        }
        out.push(trimmed.to_string());
    }
    Some(out.join("; "))
}

/// Strips PocketRisu Desktop namespaced cookies (`__pr_*`) when forwarding to non-backend
/// targets such as the local Vite dev server.
pub fn strip_desktop_namespaced_cookies(raw_cookie_header: &str) -> Option<String> {
    let mut kept = Vec::new();
    for pair in raw_cookie_header.split(';') {
        let trimmed = pair.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((name, val)) = trimmed.split_once('=') else {
            continue;
        };
        let clean_name = name.trim();
        if !clean_name.starts_with("__pr_") {
            kept.push(format!("{clean_name}={val}"));
        }
    }
    if kept.is_empty() {
        None
    } else {
        Some(kept.join("; "))
    }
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

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&lhs, &rhs) in a.iter().zip(b.iter()) {
        diff |= lhs ^ rhs;
    }
    diff == 0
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

    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Missing Origin header on desktop control request",
        ));
    };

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

    if let Some(site) = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
    {
        if site != "same-origin" {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                "Cross-site desktop control request rejected",
            ));
        }
    }

    Ok(())
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    let mut res = (
        status,
        Json(ErrorResponse {
            error: message.into(),
        }),
    )
        .into_response();
    res.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}

fn json_no_store<T: Serialize>(payload: T) -> Response {
    let mut res = Json(payload).into_response();
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    res.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}

async fn handle_setup_page(
    State(state): State<ControlState>,
    headers: HeaderMap,
) -> Response {
    if !is_loopback_host(&headers, state.listen_port) {
        return json_error(StatusCode::FORBIDDEN, "Invalid Host header");
    }

    let html = render_setup_page(&state.core.desktop_token, &state.core.app_version);
    let mut res = Html(html).into_response();
    let res_headers = res.headers_mut();
    res_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res_headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    res_headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res_headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    res_headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(SETUP_PAGE_CSP),
    );
    res
}

async fn handle_desktop_status(
    State(state): State<ControlState>,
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
            origin: String::new(),
            port: 0,
        });
    let probe = probe_backend(&state.core.probe_client, &active.backend_url).await;

    json_no_store(DesktopStatusResponse {
        backend_url: active.backend_url,
        source: active.source,
        app_version: state.core.app_version.clone(),
        target_origin: active.origin,
        env_override_error: state.core.env_override_error.clone(),
        probe,
    })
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
    json_no_store(ProbePayloadResponse {
        backend_url: normalized,
        probe,
    })
}

async fn handle_desktop_config(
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

    let (_addr, target_origin) = match switch_backend_listener(
        &state.core,
        &normalized,
        ConfigSource::Saved,
        SwitchPersist::SaveConfig,
    )
    .await
    {
        Ok(pair) => pair,
        Err(SwitchError::Conflict(err)) => return json_error(StatusCode::CONFLICT, err),
        Err(SwitchError::Storage(err)) => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, err)
        }
    };

    let probe = probe_backend(&state.core.probe_client, &normalized).await;
    json_no_store(DesktopStatusResponse {
        backend_url: normalized,
        source: ConfigSource::Saved,
        app_version: state.core.app_version.clone(),
        target_origin,
        env_override_error: state.core.env_override_error.clone(),
        probe,
    })
}

async fn handle_desktop_reset(
    State(state): State<ControlState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = verify_desktop_mutation(&state, &headers) {
        return resp;
    }

    let (fallback_url, fallback_source) = match state
        .core
        .env_backend_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|raw| validate_and_normalize_backend_url(raw).ok())
    {
        Some(url) => (url, ConfigSource::Env),
        None => (DEFAULT_BACKEND_URL.to_string(), ConfigSource::Default),
    };

    let (_addr, target_origin) = match switch_backend_listener(
        &state.core,
        &fallback_url,
        fallback_source,
        SwitchPersist::ClearSavedConfig,
    )
    .await
    {
        Ok(pair) => pair,
        Err(SwitchError::Conflict(err)) => return json_error(StatusCode::CONFLICT, err),
        Err(SwitchError::Storage(err)) => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, err)
        }
    };

    let probe = probe_backend(&state.core.probe_client, &fallback_url).await;
    json_no_store(DesktopStatusResponse {
        backend_url: fallback_url,
        source: fallback_source,
        app_version: state.core.app_version.clone(),
        target_origin,
        env_override_error: state.core.env_override_error.clone(),
        probe,
    })
}

async fn handle_fallback(
    State(state): State<ListenerState>,
    req: Request,
) -> Response {
    if !is_loopback_host(req.headers(), state.listen_port) {
        return json_error(StatusCode::FORBIDDEN, "Invalid Host header");
    }

    let path = req.uri().path().to_string();
    if matches_segment(&path, "/__desktop") {
        return StatusCode::NOT_FOUND.into_response();
    }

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
            Some(&cookie_prefix),
            state.listen_port,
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

    let combined_raw_cookie: Vec<&str> = req
        .headers()
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    let forwarded_cookie = if combined_raw_cookie.is_empty() {
        None
    } else {
        let joined = combined_raw_cookie.join("; ");
        match &cookie_prefix {
            Some(prefix) => filter_request_cookies_for_backend(&joined, prefix),
            None => strip_desktop_namespaced_cookies(&joined),
        }
    };
    let forwarded_auth = req
        .headers()
        .get("risu-auth")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let forwarded_session_id = req
        .headers()
        .get("x-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let forwarded_origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(|raw| {
            if cookie_prefix.is_some() {
                if let Some(origin) = backend_origin_string(&upstream_http_base) {
                    return rewrite_loopback_origin_header(raw, state.listen_port, &origin)
                        .unwrap_or_else(|| raw.to_string());
                }
            }
            raw.to_string()
        });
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
    if let Some(session_id) = forwarded_session_id {
        if let Ok(val) = session_id.parse() {
            upstream_req.headers_mut().insert("x-session-id", val);
        }
    }
    if let Some(origin) = forwarded_origin {
        if let Ok(val) = origin.parse() {
            upstream_req.headers_mut().insert("origin", val);
        }
    }
    if !protocols.is_empty() {
        if let Ok(val) = protocols.join(", ").parse() {
            upstream_req
                .headers_mut()
                .insert("sec-websocket-protocol", val);
        }
    }

    let connector = if cookie_prefix.is_some() {
        state.core.backend_ws_connector.clone()
    } else {
        None
    };
    let connect_res = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async_tls_with_config(upstream_req, None, false, connector),
    )
    .await;
    let (upstream_stream, upstream_resp) = match connect_res {
        Ok(Ok(pair)) => pair,
        Ok(Err(TungsteniteError::Http(resp))) => {
            let status = StatusCode::from_u16(resp.status().as_u16())
                .unwrap_or(StatusCode::BAD_GATEWAY);
            return json_error(
                status,
                format!("Upstream WebSocket handshake rejected (HTTP {status})"),
            );
        }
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

    if let Some(selected_proto) = upstream_resp
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ws_upgrade = ws_upgrade.protocols([selected_proto.to_string()]);
    }

    ws_upgrade.on_upgrade(move |client_socket| async move {
        pump_websockets(client_socket, upstream_stream).await;
    })
}

fn is_wire_close_code(code: u16) -> bool {
    !matches!(code, 1005 | 1006 | 1015)
}

async fn pump_websockets<S>(client_socket: WebSocket, upstream_socket: S)
where
    S: futures_util::Stream<Item = Result<TungsteniteMessage, TungsteniteError>>
        + futures_util::Sink<TungsteniteMessage, Error = TungsteniteError>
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
                    let mapped_frame = frame.and_then(|cf| {
                        is_wire_close_code(cf.code).then(|| TungsteniteCloseFrame {
                            code: CloseCode::from(cf.code),
                            reason: cf.reason.as_str().to_owned().into(),
                        })
                    });
                    let _ = upstream_tx.send(TungsteniteMessage::Close(mapped_frame)).await;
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
                    let mapped_frame = frame.and_then(|cf| {
                        let code: u16 = cf.code.into();
                        is_wire_close_code(code).then(|| AxumCloseFrame {
                            code,
                            reason: cf.reason.as_str().to_owned().into(),
                        })
                    });
                    let _ = client_tx.send(AxumWsMessage::Close(mapped_frame)).await;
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

fn extract_connection_tokens(headers: &HeaderMap) -> HashSet<String> {
    let mut tokens = HashSet::new();
    for val in headers.get_all(header::CONNECTION) {
        if let Ok(s) = val.to_str() {
            for token in s.split(',') {
                let clean = token.trim().to_ascii_lowercase();
                if !clean.is_empty() {
                    tokens.insert(clean);
                }
            }
        }
    }
    tokens
}

fn backend_origin_string(target_base: &str) -> Option<String> {
    let parsed = Url::parse(target_base).ok()?;
    Some(parsed.origin().ascii_serialization())
}

fn rewrite_loopback_origin_header(
    raw: &str,
    listen_port: u16,
    target_origin: &str,
) -> Option<String> {
    let expected_ip = format!("http://127.0.0.1:{listen_port}");
    let expected_localhost = format!("http://localhost:{listen_port}");
    for prefix in [&expected_ip, &expected_localhost] {
        if raw.len() >= prefix.len() && raw[..prefix.len()].eq_ignore_ascii_case(prefix) {
            let rest = &raw[prefix.len()..];
            if rest.is_empty()
                || rest.starts_with('/')
                || rest.starts_with('?')
                || rest.starts_with('#')
            {
                return Some(format!("{target_origin}{rest}"));
            }
        }
    }
    None
}

async fn proxy_http_request(
    client: &reqwest::Client,
    target_base: &str,
    req: Request,
    backend_cookie_prefix: Option<&str>,
    listen_port: u16,
) -> Response {
    let is_backend = backend_cookie_prefix.is_some();
    let backend_base_path = if is_backend {
        extract_backend_base_path(target_base)
    } else {
        String::new()
    };
    let target_origin = if is_backend {
        backend_origin_string(target_base)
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
    let req_conn_tokens = extract_connection_tokens(&parts.headers);

    let mut combined_cookies: Vec<String> = Vec::new();
    for (name, value) in &parts.headers {
        let lower_name = name.as_str().to_ascii_lowercase();
        if is_hop_by_hop_header(name) || req_conn_tokens.contains(&lower_name) {
            continue;
        }
        if name == header::COOKIE {
            if let Ok(raw) = value.to_str() {
                let filtered = match backend_cookie_prefix {
                    Some(prefix) => filter_request_cookies_for_backend(raw, prefix),
                    None => strip_desktop_namespaced_cookies(raw),
                };
                if let Some(kept) = filtered {
                    combined_cookies.push(kept);
                }
            }
            continue;
        }
        if is_backend && (name == header::ORIGIN || name == header::REFERER) {
            let replacement = if name == header::REFERER {
                Some(target_base.trim_end_matches('/'))
            } else {
                target_origin.as_deref()
            };
            if let (Ok(raw), Some(base_replacement)) = (value.to_str(), replacement) {
                if let Some(rewritten) =
                    rewrite_loopback_origin_header(raw, listen_port, base_replacement)
                {
                    outgoing = outgoing.header(name.as_str(), rewritten);
                    continue;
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
    let resp_conn_tokens = extract_connection_tokens(upstream_resp.headers());

    if let Some(headers_mut) = builder.headers_mut() {
        for (name, value) in upstream_resp.headers() {
            let lower_name = name.as_str().to_ascii_lowercase();
            if is_hop_by_hop_header(name) || resp_conn_tokens.contains(&lower_name) {
                continue;
            }
            if name == header::SET_COOKIE {
                if let Some(prefix) = backend_cookie_prefix {
                    if let Ok(raw_cookie) = value.to_str() {
                        if let Some(rewritten) = rewrite_set_cookie_for_backend(
                            raw_cookie,
                            prefix,
                            &backend_base_path,
                        ) {
                            if let Ok(hv) = HeaderValue::from_str(&rewritten) {
                                headers_mut.append(header::SET_COOKIE, hv);
                            }
                        }
                    }
                    continue;
                }
            }
            if status.is_redirection() && name == header::LOCATION && is_backend {
                if let Ok(raw_loc) = value.to_str() {
                    if let Some(rewritten) =
                        rewrite_backend_redirect_location(raw_loc, target_base, &backend_base_path)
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
    let backend_insecure = if inject_globals {
        let (target_base, _) = state.resolve_target();
        is_remote_insecure_http(&target_base)
    } else {
        false
    };

    match &state.core.asset_source {
        AssetSource::ViteDevProxy { dev_url } => {
            if inject_globals {
                return serve_vite_injected_html(
                    &state.core.proxy_client,
                    dev_url,
                    req,
                    backend_insecure,
                )
                .await;
            }
            proxy_http_request(
                &state.core.proxy_client,
                dev_url,
                req,
                None,
                state.listen_port,
            )
            .await
        }
        #[cfg(feature = "desktop-shell")]
        AssetSource::TauriBundled(app_handle) => {
            if !matches!(*req.method(), Method::GET | Method::HEAD) {
                return StatusCode::METHOD_NOT_ALLOWED.into_response();
            }
            let Some(asset_path) = normalize_asset_path(req.uri().path()) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let Some(asset) = app_handle.asset_resolver().get(asset_path.clone()) else {
                return StatusCode::NOT_FOUND.into_response();
            };

            build_static_asset_response(
                asset.bytes,
                &asset.mime_type,
                &asset_path,
                inject_globals,
                backend_insecure,
                *req.method() == Method::HEAD,
            )
        }
        AssetSource::Directory(root_dir) => {
            if !matches!(*req.method(), Method::GET | Method::HEAD) {
                return StatusCode::METHOD_NOT_ALLOWED.into_response();
            }
            let Some(asset_path) = normalize_asset_path(req.uri().path()) else {
                return StatusCode::NOT_FOUND.into_response();
            };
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
                backend_insecure,
                *req.method() == Method::HEAD,
            )
        }
    }
}

async fn serve_vite_injected_html(
    client: &reqwest::Client,
    dev_url: &str,
    req: Request,
    backend_insecure: bool,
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

    let injected = inject_desktop_globals(&body_text, backend_insecure);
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

fn percent_decode_utf8(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[idx + 1] as char).to_digit(16)?;
            let lo = (bytes[idx + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn normalize_asset_path(raw_path: &str) -> Option<String> {
    let decoded = percent_decode_utf8(raw_path)?;
    if decoded.contains('\0') || decoded.contains('\\') {
        return None;
    }
    let trimmed = decoded.trim_start_matches('/');
    if trimmed.is_empty() {
        return Some("index.html".to_string());
    }
    for segment in trimmed.split('/') {
        if segment == ".." {
            return None;
        }
    }
    Some(trimmed.to_string())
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
    backend_insecure: bool,
    is_head: bool,
) -> Response {
    let (final_bytes, content_type, cache_control) = if inject_globals {
        let html = String::from_utf8_lossy(&bytes);
        let injected = inject_desktop_globals(&html, backend_insecure).into_bytes();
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
    async fn custom_ca_enables_https_and_wss_without_disabling_tls_verification() {
        use hyper::server::conn::http1;
        use hyper_util::{rt::TokioIo, service::TowerToHyperService};

        const CERT: &[u8] = include_bytes!("../tests/fixtures/backend-cert.pem");
        const KEY: &[u8] = include_bytes!("../tests/fixtures/backend-key.pem");
        #[cfg(windows)]
        let acceptor = {
            let identity = native_tls::Identity::from_pkcs8(CERT, KEY).unwrap();
            tokio_native_tls::TlsAcceptor::from(native_tls::TlsAcceptor::new(identity).unwrap())
        };
        #[cfg(not(windows))]
        let acceptor = {
            use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};

            let certs = vec![CertificateDer::from_pem_slice(CERT).unwrap()];
            let key = PrivateKeyDer::from_pem_slice(KEY).unwrap();
            let config = rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .unwrap();
            tokio_rustls::TlsAcceptor::from(Arc::new(config))
        };

        let backend: Router = Router::new()
            .route(
                "/api/test_auth",
                get(|| async { Json(serde_json::json!({ "status": "unset" })) }),
            )
            .route(
                "/proxy-stream-jobs/test/ws",
                get(|ws: WebSocketUpgrade| async {
                    ws.on_upgrade(|mut upstream| async move {
                        if let Some(Ok(message)) = upstream.recv().await {
                            upstream.send(message).await.unwrap();
                        }
                    })
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_url = format!("https://{}", listener.local_addr().unwrap());
        let mock = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let service = TowerToHyperService::new(backend.clone());
                tokio::spawn(async move {
                    if let Ok(stream) = acceptor.accept(stream).await {
                        let _ = http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .with_upgrades()
                            .await;
                    }
                });
            }
        });

        let temp = tempfile::tempdir().unwrap();
        let options = |profile| BridgeOptions {
            fixed_port: None,
            config_dir: temp.path().join(profile),
            env_backend_url: Some(backend_url.clone()),
            asset_source: AssetSource::Directory(temp.path().to_path_buf()),
            app_version: "test".into(),
            addr_file: None,
        };
        let ws_url = |bridge: &BridgeHandle| format!("ws://{}/proxy-stream-jobs/test/ws", bridge.addr);
        let bridge = start_bridge_with_ca(options("default-roots"), None)
            .await
            .unwrap();
        let failure = tokio_tungstenite::connect_async(ws_url(&bridge))
            .await
            .unwrap_err();
        let TungsteniteError::Http(response) = failure else {
            panic!("expected the bridge to reject the upstream TLS connection: {failure}");
        };
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        drop(bridge);

        let ca_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/backend-ca.pem");
        let ca = crate::probe::load_backend_ca(&ca_path).unwrap();
        let bridge = start_bridge_with_ca(options("custom-ca"), Some(ca))
            .await
            .unwrap();
        let client = reqwest::Client::new();
        let probe: serde_json::Value = client
            .get(format!("{}/__desktop/api/status", bridge.control_base_url))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(probe["probe"]["kind"], "compatible");
        let proxied: serde_json::Value = client
            .get(format!("{}/api/test_auth", bridge.base_url))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(proxied["status"], "unset");

        let (mut websocket, _) = tokio_tungstenite::connect_async(ws_url(&bridge))
            .await
            .unwrap();
        let message = TungsteniteMessage::Text("custom-root".into());
        websocket.send(message.clone()).await.unwrap();
        let echo = tokio::time::timeout(Duration::from_secs(5), websocket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(echo, message);
        mock.abort();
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
        let input = "<!DOCTYPE html><html><head><meta charset=\"UTF-8\"></head><body></body></html>";
        let out = inject_desktop_globals(input, false);
        assert!(out.starts_with("<!DOCTYPE html><html><head><script>globalThis.__NODE__ = true; globalThis.__PATCH_SYNC__ = true; globalThis.__POCKETRISU_DESKTOP__ = true; globalThis.__POCKETRISU_DESKTOP_BACKEND_INSECURE__ = false;</script><meta"));
        let insecure_out = inject_desktop_globals(input, true);
        assert!(insecure_out.contains("globalThis.__POCKETRISU_DESKTOP_BACKEND_INSECURE__ = true;"));
    }

    #[test]
    fn detects_remote_insecure_http_backends() {
        assert!(!is_remote_insecure_http("http://127.0.0.1:6001"));
        assert!(!is_remote_insecure_http("http://localhost:6001"));
        assert!(!is_remote_insecure_http("http://[::1]:6001"));
        assert!(!is_remote_insecure_http("https://risu.example.com"));
        assert!(is_remote_insecure_http("http://192.168.1.25:6001"));
        assert!(is_remote_insecure_http("http://risu.tailnet.ts.net:6001"));
    }

    #[test]
    fn normalizes_percent_decoded_asset_paths_and_rejects_traversal() {
        assert_eq!(normalize_asset_path("/").as_deref(), Some("index.html"));
        assert_eq!(
            normalize_asset_path("/assets/my%20file.js").as_deref(),
            Some("assets/my file.js")
        );
        assert!(normalize_asset_path("/assets/%2e%2e/secret").is_none());
        assert!(normalize_asset_path("/assets/bad%00name.js").is_none());
        assert!(normalize_asset_path("/assets/bad%5cname.js").is_none());
        assert!(normalize_asset_path("/assets/%ZZbad.js").is_none());
    }

    #[test]
    fn strips_desktop_namespaced_cookies_for_non_backend_targets() {
        let prefix = backend_cookie_prefix("http://127.0.0.1:6001");
        let raw = format!("__theme=dark; {prefix}risu-session=secret; other=1");
        assert_eq!(
            strip_desktop_namespaced_cookies(&raw).as_deref(),
            Some("__theme=dark; other=1")
        );
        let only_desktop = format!("{prefix}risu-session=secret");
        assert_eq!(strip_desktop_namespaced_cookies(&only_desktop), None);
    }

    #[test]
    fn namespaces_and_filters_cookies_per_backend() {
        let prefix_a = backend_cookie_prefix("http://127.0.0.1:6001");
        let prefix_b = backend_cookie_prefix("http://127.0.0.1:6002");

        let raw = "risu-session=abc123; HttpOnly; SameSite=Strict; Secure; Domain=risu.example.com; Max-Age=604800; Path=/";
        let rewritten_a = rewrite_set_cookie_for_backend(raw, &prefix_a, "").unwrap();
        assert_eq!(
            rewritten_a,
            format!("{prefix_a}risu-session=abc123; HttpOnly; SameSite=Strict; Max-Age=604800; Path=/")
        );

        let subpath_raw =
            "risu-session=sub; HttpOnly; SameSite=None; Secure; Domain=risu.example.com; Path=/risu";
        assert_eq!(
            rewrite_set_cookie_for_backend(subpath_raw, &prefix_a, "/risu").as_deref(),
            Some(format!("{prefix_a}risu-session=sub; HttpOnly; SameSite=Lax; Path=/").as_str())
        );
        assert_eq!(
            rewrite_set_cookie_for_backend("sid=1; Path=/risu/api", &prefix_a, "/risu").as_deref(),
            Some(format!("{prefix_a}sid=1; Path=/api").as_str())
        );
        assert_eq!(
            rewrite_set_cookie_for_backend("sid=1; Path=/risu//api", &prefix_a, "/risu").as_deref(),
            Some(format!("{prefix_a}sid=1; Path=/api").as_str())
        );
        assert_eq!(
            rewrite_set_cookie_for_backend("malformed-no-equals", &prefix_a, ""),
            None
        );
        assert_eq!(
            rewrite_set_cookie_for_backend("=empty-name; Path=/", &prefix_a, ""),
            None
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
    fn rewrites_loopback_origin_and_subpath_referer() {
        let target_base = "https://risu.example.com/risu";
        let target_origin = backend_origin_string(target_base).unwrap();
        assert_eq!(target_origin, "https://risu.example.com");

        assert_eq!(
            rewrite_loopback_origin_header("http://127.0.0.1:31001", 31001, &target_origin)
                .as_deref(),
            Some("https://risu.example.com")
        );
        assert_eq!(
            rewrite_loopback_origin_header(
                "http://127.0.0.1:31001/chat?id=1",
                31001,
                target_base.trim_end_matches('/'),
            )
            .as_deref(),
            Some("https://risu.example.com/risu/chat?id=1")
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
                "/subpath/login",
                "https://risu.example.com/subpath",
                "/subpath",
            )
            .as_deref(),
            Some("/login")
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
