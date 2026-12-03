use crate::config::{
    remove_saved_config, resolve_backend_config, save_config, validate_and_normalize_backend_url,
    ConfigSource,
};
use crate::probe::{build_probe_client, probe_backend, ProbeOutcome};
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
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, RwLock};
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
    pub bind_port: u16,
    pub config_dir: PathBuf,
    pub env_backend_url: Option<String>,
    pub asset_source: AssetSource,
    pub app_version: String,
}

pub struct BridgeHandle {
    pub addr: SocketAddr,
    pub base_url: String,
    pub desktop_token: String,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl BridgeHandle {
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for BridgeHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone)]
struct ActiveBackend {
    url: String,
    source: ConfigSource,
}

struct BridgeState {
    config_dir: PathBuf,
    env_backend_url: Option<String>,
    active_backend: RwLock<ActiveBackend>,
    asset_source: AssetSource,
    proxy_client: reqwest::Client,
    probe_client: reqwest::Client,
    desktop_token: String,
    app_version: String,
    listen_port: u16,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DesktopStatusResponse {
    backend_url: String,
    source: ConfigSource,
    app_version: String,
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

    let proxy_client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| format!("Failed to construct HTTP proxy client: {err}"))?;

    let probe_client = build_probe_client(Duration::from_secs(4))?;

    let listener = TcpListener::bind(("127.0.0.1", options.bind_port))
        .await
        .map_err(|err| {
            format!(
                "Failed to bind local desktop bridge on 127.0.0.1:{}: {err}",
                options.bind_port
            )
        })?;
    let addr = listener
        .local_addr()
        .map_err(|err| format!("Failed to inspect local bridge address: {err}"))?;

    let desktop_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());

    let state = Arc::new(BridgeState {
        config_dir: options.config_dir,
        env_backend_url: options.env_backend_url,
        active_backend: RwLock::new(ActiveBackend {
            url: resolved.backend_url,
            source: resolved.source,
        }),
        asset_source: options.asset_source,
        proxy_client,
        probe_client,
        desktop_token: desktop_token.clone(),
        app_version: options.app_version,
        listen_port: addr.port(),
    });

    let app = Router::new()
        .route("/__desktop/setup", get(handle_setup_page))
        .route("/__desktop/api/status", get(handle_desktop_status))
        .route("/__desktop/api/probe", post(handle_desktop_probe))
        .route("/__desktop/api/config", post(handle_desktop_config))
        .route("/__desktop/api/reset", post(handle_desktop_reset))
        .fallback(handle_fallback)
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(state);

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async {
            let _ = shutdown_rx.await;
        });
        if let Err(err) = server.await {
            eprintln!("[PocketRisu Desktop] Bridge server error: {err}");
        }
    });

    let base_url = format!("http://127.0.0.1:{}", addr.port());
    Ok(BridgeHandle {
        addr,
        base_url,
        desktop_token,
        shutdown_tx: Some(shutdown_tx),
    })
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

pub fn rewrite_set_cookie_for_loopback(raw: &str) -> String {
    let mut parts = raw.split(';');
    let Some(first) = parts.next() else {
        return raw.to_string();
    };
    let mut out = vec![first.trim().to_string()];
    for attr in parts {
        let trimmed = attr.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower == "secure" || lower.starts_with("domain=") {
            continue;
        }
        out.push(trimmed.to_string());
    }
    out.join("; ")
}

fn is_loopback_host(headers: &HeaderMap, expected_port: u16) -> bool {
    let Some(host_val) = headers.get(header::HOST) else {
        return true;
    };
    let Ok(host) = host_val.to_str() else {
        return false;
    };
    let expected_ip = format!("127.0.0.1:{expected_port}");
    let expected_localhost = format!("localhost:{expected_port}");
    host.eq_ignore_ascii_case(&expected_ip)
        || host.eq_ignore_ascii_case(&expected_localhost)
        || host.eq_ignore_ascii_case("127.0.0.1")
        || host.eq_ignore_ascii_case("localhost")
}

fn verify_desktop_mutation(state: &BridgeState, headers: &HeaderMap) -> Result<(), Response> {
    if !is_loopback_host(headers, state.listen_port) {
        return Err(json_error(StatusCode::FORBIDDEN, "Invalid Host header"));
    }

    let provided_token = headers
        .get(DESKTOP_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if provided_token != state.desktop_token {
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
    State(state): State<Arc<BridgeState>>,
    headers: HeaderMap,
) -> Response {
    if !is_loopback_host(&headers, state.listen_port) {
        return json_error(StatusCode::FORBIDDEN, "Invalid Host header");
    }

    let html = render_setup_page(&state.desktop_token, &state.app_version);
    let mut res = Html(html).into_response();
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    res
}

async fn handle_desktop_status(
    State(state): State<Arc<BridgeState>>,
    headers: HeaderMap,
) -> Response {
    if !is_loopback_host(&headers, state.listen_port) {
        return json_error(StatusCode::FORBIDDEN, "Invalid Host header");
    }

    let active = state.active_backend.read().await.clone();
    let probe = probe_backend(&state.probe_client, &active.url).await;

    let mut res = Json(DesktopStatusResponse {
        backend_url: active.url,
        source: active.source,
        app_version: state.app_version.clone(),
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
    State(state): State<Arc<BridgeState>>,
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

    let probe = probe_backend(&state.probe_client, &normalized).await;
    Json(ProbePayloadResponse {
        backend_url: normalized,
        probe,
    })
    .into_response()
}

async fn handle_desktop_config(
    State(state): State<Arc<BridgeState>>,
    headers: HeaderMap,
    Json(payload): Json<BackendUrlPayload>,
) -> Response {
    if let Err(resp) = verify_desktop_mutation(&state, &headers) {
        return resp;
    }

    let saved = match save_config(&state.config_dir, &payload.backend_url) {
        Ok(cfg) => cfg,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
    };

    {
        let mut active = state.active_backend.write().await;
        active.url = saved.backend_url.clone();
        active.source = ConfigSource::Saved;
    }

    let probe = probe_backend(&state.probe_client, &saved.backend_url).await;
    Json(DesktopStatusResponse {
        backend_url: saved.backend_url,
        source: ConfigSource::Saved,
        app_version: state.app_version.clone(),
        probe,
    })
    .into_response()
}

async fn handle_desktop_reset(
    State(state): State<Arc<BridgeState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = verify_desktop_mutation(&state, &headers) {
        return resp;
    }

    if let Err(err) = remove_saved_config(&state.config_dir) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    let resolved = resolve_backend_config(
        &state.config_dir,
        state.env_backend_url.as_deref(),
    );
    {
        let mut active = state.active_backend.write().await;
        active.url = resolved.backend_url.clone();
        active.source = resolved.source;
    }

    let probe = probe_backend(&state.probe_client, &resolved.backend_url).await;
    Json(DesktopStatusResponse {
        backend_url: resolved.backend_url,
        source: resolved.source,
        app_version: state.app_version.clone(),
        probe,
    })
    .into_response()
}

async fn handle_fallback(
    State(state): State<Arc<BridgeState>>,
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
        let target_base = state.active_backend.read().await.url.clone();
        return proxy_http_request(&state.proxy_client, &target_base, req, true).await;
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
            let active_url = state.active_backend.read().await.url.clone();
            let probe = probe_backend(&state.probe_client, &active_url).await;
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

async fn handle_websocket_proxy(state: Arc<BridgeState>, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());

    let upstream_http_base = if is_backend_path(&path) {
        state.active_backend.read().await.url.clone()
    } else {
        match &state.asset_source {
            AssetSource::ViteDevProxy { dev_url } => dev_url.clone(),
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
        .map(str::to_string);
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

    if !protocols.is_empty() {
        ws_upgrade = ws_upgrade.protocols(protocols.clone());
    }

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

    let (upstream_stream, _) = match tokio_tungstenite::connect_async(upstream_req).await {
        Ok(pair) => pair,
        Err(err) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("Failed to connect upstream WebSocket: {err}"),
            );
        }
    };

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
        return Err(format!("Unsupported backend URL scheme for WebSocket: {base_url}"));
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
    is_backend: bool,
) -> Response {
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

    for (name, value) in &parts.headers {
        if is_hop_by_hop_header(name) {
            continue;
        }
        outgoing = outgoing.header(name.as_str(), value.as_bytes());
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
                if let Ok(raw_cookie) = value.to_str() {
                    let rewritten = rewrite_set_cookie_for_loopback(raw_cookie);
                    if let Ok(hv) = HeaderValue::from_str(&rewritten) {
                        headers_mut.append(header::SET_COOKIE, hv);
                        continue;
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
    state: &BridgeState,
    req: Request,
    inject_globals: bool,
) -> Response {
    match &state.asset_source {
        AssetSource::ViteDevProxy { dev_url } => {
            if inject_globals {
                return serve_vite_injected_html(&state.proxy_client, dev_url, req).await;
            }
            proxy_http_request(&state.proxy_client, dev_url, req, false).await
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
    fn rewrites_set_cookie_for_loopback_safely() {
        let raw = "risu-session=abc123; HttpOnly; SameSite=Strict; Secure; Domain=risu.example.com; Max-Age=604800; Path=/";
        let rewritten = rewrite_set_cookie_for_loopback(raw);
        assert_eq!(
            rewritten,
            "risu-session=abc123; HttpOnly; SameSite=Strict; Max-Age=604800; Path=/"
        );
    }
}
