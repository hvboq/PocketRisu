use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use percent_encoding::percent_decode_str;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use url::Url;

use crate::auth::{check_auth, header_str};
use crate::chunk_store::now_ms;
use crate::http_utils::{read_body_bytes, JSON_TEXT_LIMIT_BYTES, RAW_BINARY_LIMIT_BYTES};
use crate::state::AppState;

pub const PROXY_IDLE_TIMEOUT_MS: u64 = 600_000;
pub const HUB_URL: &str = "https://sv.risuai.xyz";

pub const FORWARD_HEADER_STRIP_LIST: &[&str] = &[
    "risu-auth",
    "risu-timeout-ms",
    "risu-url",
    "risu-header",
    "risu-location",
    "cookie",
    "host",
    "connection",
    "content-length",
    "transfer-encoding",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "upgrade",
    "proxy-authenticate",
    "proxy-authorization",
];

const FALLBACK_REQ_HEADER_STRIP_LIST: &[&str] = &[
    "cookie",
    "origin",
    "referer",
    "x-risu-node-path",
    "x-session-id",
    "x-user-active",
];

fn has_header_case_insensitive(headers: &HeaderMap, target_lower: &str) -> bool {
    headers
        .keys()
        .any(|k| k.as_str().eq_ignore_ascii_case(target_lower))
}

fn parse_proxy_target_url(headers: &HeaderMap, uri: &axum::http::Uri) -> Result<(String, Url), &'static str> {
    let raw_url = if let Some(val) = headers.get("risu-url") {
        let s = val.to_str().map_err(|_| "Invalid risu-url encoding")?;
        percent_decode_str(s)
            .decode_utf8()
            .map_err(|_| "Invalid risu-url encoding")?
            .into_owned()
    } else if let Some(q) = uri.query() {
        let mut found = String::new();
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            if k == "url" {
                found = v.into_owned();
                break;
            }
        }
        found
    } else {
        String::new()
    };

    if raw_url.is_empty() {
        return Err("URL has no param");
    }
    let parsed = Url::parse(&raw_url).map_err(|_| "Invalid proxy target URL")?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err("Invalid proxy target URL");
    }
    Ok((raw_url, parsed))
}

fn is_blocked_proxy_metadata_host(hostname: &str) -> bool {
    let bare = hostname
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split('%')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        bare.as_str(),
        "169.254.169.254"
            | "::ffff:169.254.169.254"
            | "::ffff:a9fe:a9fe"
            | "metadata.google.internal"
    )
}

fn is_allowed_server_register_host(hostname: &str) -> bool {
    let h = hostname.trim_end_matches('.').to_ascii_lowercase();
    h == "sv.risuai.xyz"
        || h == "risuai.xyz"
        || h == "sionyw.com"
        || h.ends_with(".risuai.xyz")
        || h.ends_with(".sionyw.com")
}

fn get_request_timeout_ms(headers: &HeaderMap) -> Option<u64> {
    let raw = header_str(headers, "risu-timeout-ms")?;
    let v = raw.trim().parse::<i64>().ok()?;
    if v <= 0 {
        None
    } else {
        Some(v as u64)
    }
}

fn build_reverse_proxy_headers(
    req_headers: &HeaderMap,
    client_ip: IpAddr,
) -> Result<HeaderMap, &'static str> {
    let mut out = HeaderMap::new();

    if let Some(raw_hdr_val) = req_headers.get("risu-header") {
        let s = raw_hdr_val.to_str().map_err(|_| "Invalid risu-header")?;
        if !s.is_empty() {
            let decoded = percent_decode_str(s)
                .decode_utf8()
                .map_err(|_| "Invalid risu-header")?;
            let parsed: Value =
                serde_json::from_str(&decoded).map_err(|_| "Invalid risu-header")?;
            let obj = parsed.as_object().ok_or("Invalid risu-header")?;
            for (k, v) in obj {
                let Some(vs) = v.as_str() else {
                    continue;
                };
                if FORWARD_HEADER_STRIP_LIST.contains(&k.to_ascii_lowercase().as_str()) {
                    continue;
                }
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(vs),
                ) {
                    out.insert(hn, hv);
                }
            }
        }
    }

    if out.is_empty() && req_headers.get("risu-header").is_none() {
        for (k, v) in req_headers.iter() {
            let lower = k.as_str().to_ascii_lowercase();
            if FORWARD_HEADER_STRIP_LIST.contains(&lower.as_str())
                || FALLBACK_REQ_HEADER_STRIP_LIST.contains(&lower.as_str())
            {
                continue;
            }
            out.append(k.clone(), v.clone());
        }
    }

    if let Some(tk) = req_headers.get("x-risu-tk") {
        if !has_header_case_insensitive(&out, "x-risu-tk") {
            out.insert(HeaderName::from_static("x-risu-tk"), tk.clone());
        }
    }
    if let Some(loc) = req_headers.get("risu-location") {
        if !has_header_case_insensitive(&out, "risu-location") {
            out.insert(HeaderName::from_static("risu-location"), loc.clone());
        }
    }
    if !has_header_case_insensitive(&out, "x-forwarded-for") {
        if let Ok(hv) = HeaderValue::from_str(&client_ip.to_string()) {
            out.insert(HeaderName::from_static("x-forwarded-for"), hv);
        }
    }

    Ok(out)
}

fn send_proxy_response_headers(upstream_headers: &reqwest::header::HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (k, v) in upstream_headers.iter() {
        let lower = k.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "content-security-policy"
                | "content-security-policy-report-only"
                | "clear-site-data"
                | "set-cookie"
                | "expires"
                | "cdn-cache-control"
                | "cloudflare-cdn-cache-control"
                | "surrogate-control"
                | "edge-control"
                | "x-accel-expires"
                | "content-encoding"
                | "content-length"
                | "transfer-encoding"
        ) {
            continue;
        }
        out.append(k.clone(), v.clone());
    }
    out.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    out
}

pub async fn reverse_proxy_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let method = parts.method;
    let uri = parts.uri;
    let headers = parts.headers;

    let ct = header_str(&headers, "content-type")
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let max_limit = if ct == "application/octet-stream" {
        RAW_BINARY_LIMIT_BYTES
    } else {
        JSON_TEXT_LIMIT_BYTES
    };
    let req_body_bytes = if method == Method::GET || method == Method::HEAD {
        None
    } else {
        match read_body_bytes(&headers, body, max_limit).await {
            Ok(b) if b.is_empty() => None,
            Ok(b) => Some(b),
            Err((c, e)) => return (c, e).into_response(),
        }
    };

    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }

    let (url_param, parsed_target) = match parse_proxy_target_url(&headers, &uri) {
        Ok(v) => v,
        Err(msg) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
        }
    };
    let target_host = parsed_target.host_str().unwrap_or("");
    if is_blocked_proxy_metadata_host(target_host) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Disallowed target URL" })),
        )
            .into_response();
    }

    let mut forward_headers = match build_reverse_proxy_headers(&headers, addr.ip()) {
        Ok(h) => h,
        Err(msg) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
        }
    };

    if method != Method::GET && method != Method::HEAD {
        if let Some(auth_val) = header_str(&headers, "authorization") {
            if auth_val.starts_with("X-SERVER-REGISTER") {
                let keys_to_remove: Vec<HeaderName> = forward_headers
                    .keys()
                    .filter(|k| k.as_str().eq_ignore_ascii_case("authorization"))
                    .cloned()
                    .collect();
                for k in keys_to_remove {
                    forward_headers.remove(&k);
                }
                let auth_code_path = state.save_dir.join("__authcode");
                if parsed_target.scheme() == "https"
                    && is_allowed_server_register_host(target_host)
                    && auth_code_path.exists()
                {
                    if let Ok(auth_code) = fs::read_to_string(&auth_code_path) {
                        if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {auth_code}")) {
                            forward_headers.insert(header::AUTHORIZATION, hv);
                        }
                    }
                }
            }
        }
    }

    let timeout_ms = get_request_timeout_ms(&headers);
    let idle_ms = PROXY_IDLE_TIMEOUT_MS.max(timeout_ms.unwrap_or(0));
    let total_deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));

    let req_method = reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
    let mut upstream_req = state
        .proxy_client
        .request(req_method, &url_param)
        .headers(forward_headers);
    if let Some(b) = req_body_bytes {
        upstream_req = upstream_req.body(b);
    }

    let initial_wait = match total_deadline {
        Some(td) => td.saturating_duration_since(Instant::now()).min(Duration::from_millis(idle_ms)),
        None => Duration::from_millis(idle_ms),
    };

    let resp = match tokio::time::timeout(initial_wait, upstream_req.send()).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            eprintln!("[Proxy] {method} {url_param}: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
        Err(_) => {
            let msg = match (timeout_ms, total_deadline) {
                (Some(ms), Some(deadline)) if Instant::now() >= deadline => {
                    format!("Proxy request timed out after {ms}ms")
                }
                _ => format!("Proxy upstream sent nothing for {idle_ms}ms"),
            };
            return (StatusCode::GATEWAY_TIMEOUT, Json(json!({ "error": msg }))).into_response();
        }
    };

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let resp_headers = send_proxy_response_headers(resp.headers());

    let (tx, rx) = mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(16);
    tokio::spawn(async move {
        let mut stream = resp.bytes_stream();
        loop {
            let idle_dur = Duration::from_millis(idle_ms);
            let wait_dur = match total_deadline {
                Some(td) => td.saturating_duration_since(Instant::now()).min(idle_dur),
                None => idle_dur,
            };
            if wait_dur.is_zero() {
                break;
            }
            tokio::select! {
                _ = tx.closed() => break,
                res = tokio::time::timeout(wait_dur, stream.next()) => {
                    match res {
                        Ok(Some(Ok(chunk))) => {
                            if !chunk.is_empty() && tx.send(Ok(chunk)).await.is_err() {
                                break;
                            }
                        }
                        Ok(Some(Err(_))) | Ok(None) | Err(_) => break,
                    }
                }
            }
        }
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    // Compression may poll the body again after the upstream has ended.
    (status, resp_headers, Body::from_stream(stream.fuse())).into_response()
}

async fn get_sionyw_access_token(state: &AppState) -> Result<String, String> {
    {
        let cache = state.sionyw_token_cache.lock().await;
        if let Some(ref tok) = cache.token {
            if now_ms() < cache.expiry {
                return Ok(tok.clone());
            }
        }
    }

    let client_data_path = state.save_dir.join("__sionyw_client_data.json");
    if !client_data_path.exists() {
        return Err("No Sionyw client data found".to_string());
    }
    let raw = fs::read_to_string(&client_data_path)
        .map_err(|e| format!("Failed to read Sionyw client data: {e}"))?;
    let mut client_data: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("Invalid Sionyw client data JSON: {e}"))?;

    let refresh_token = client_data
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let client_id = client_data
        .get("client_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let client_secret = client_data
        .get("client_secret")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token.as_str()),
        ("client_id", client_id.as_str()),
        ("client_secret", client_secret.as_str()),
    ];

    let resp = state
        .proxy_client
        .post("https://account.sionyw.com/account/api/oauth/token")
        .form(&form)
        .send()
        .await
        .map_err(|e| format!("Failed to refresh Sionyw access token: {e}"))?;

    if !resp.status().is_success() {
        return Err("Failed to refresh Sionyw access token".to_string());
    }
    let token_data: Value = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse Sionyw token response: {e}"))?;

    if let Some(new_rt) = token_data
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty() && *s != refresh_token)
    {
        if let Some(obj) = client_data.as_object_mut() {
            obj.insert(
                "refresh_token".to_string(),
                Value::String(new_rt.to_string()),
            );
            if let Ok(updated) = serde_json::to_string(&client_data) {
                let _ = fs::write(&client_data_path, updated);
            }
        }
    }

    let access_token = token_data
        .get("access_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let expires_in = token_data
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .unwrap_or(3600);

    let mut cache = state.sionyw_token_cache.lock().await;
    cache.token = Some(access_token.clone());
    cache.expiry = now_ms() + (expires_in * 1000) - (5 * 60 * 1000);
    Ok(access_token)
}

pub async fn hub_proxy_handler(
    State(state): State<Arc<AppState>>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let method = parts.method;
    let uri = parts.uri;
    let headers = parts.headers;

    let ct = header_str(&headers, "content-type")
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let max_limit = if ct == "application/octet-stream" {
        RAW_BINARY_LIMIT_BYTES
    } else {
        JSON_TEXT_LIMIT_BYTES
    };
    let req_body_bytes = if method == Method::GET || method == Method::HEAD {
        None
    } else {
        match read_body_bytes(&headers, body, max_limit).await {
            Ok(b) if b.is_empty() => None,
            Ok(b) => Some(b),
            Err((c, e)) => return (c, e).into_response(),
        }
    };

    let Ok(hub_origin_url) = Url::parse(HUB_URL) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let hub_origin = hub_origin_url.origin().ascii_serialization();
    let pq = uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
    let suffix = pq.strip_prefix("/hub-proxy").unwrap_or(pq);
    let external_url = match Url::parse(&format!("{HUB_URL}{suffix}")) {
        Ok(u) if u.origin().ascii_serialization() == hub_origin => u,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Invalid hub path" })),
            )
                .into_response();
        }
    };

    let mut forward_headers = HeaderMap::new();
    for (k, v) in headers.iter() {
        let lower = k.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "host" | "connection" | "content-length" | "x-risu-node-path" | "risu-auth" | "cookie"
        ) {
            continue;
        }
        forward_headers.append(k.clone(), v.clone());
    }
    if let Ok(hv) = HeaderValue::from_str(&hub_origin) {
        forward_headers.insert(header::ORIGIN, hv);
    }

    if header_str(&headers, "authorization") == Some("X-Node-Server-Auth") {
        if let Err((code, err)) = check_auth(&state, &headers) {
            return (code, err).into_response();
        }
        match get_sionyw_access_token(&state).await {
            Ok(token) => {
                if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {token}")) {
                    forward_headers.insert(header::AUTHORIZATION, hv);
                }
            }
            Err(e) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": format!("Proxy request failed: {e}") })),
                )
                    .into_response();
            }
        }
    }

    let req_method = reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
    let mut builder = state
        .hub_client
        .request(req_method.clone(), external_url.as_str())
        .headers(forward_headers.clone())
        .timeout(Duration::from_secs(60));
    if let Some(ref b) = req_body_bytes {
        builder = builder.body(b.clone());
    }

    let first_resp = match builder.send().await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[Hub Proxy] Error: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": format!("Proxy request failed: {e}") })),
            )
                .into_response();
        }
    };

    let final_resp = if first_resp.status().is_redirection() {
        if let Some(loc) = first_resp
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
        {
            let Ok(redir_url) = external_url.join(loc) else {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": "Hub redirected to a different origin" })),
                )
                    .into_response();
            };
            if redir_url.origin().ascii_serialization() != hub_origin {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": "Hub redirected to a different origin" })),
                )
                    .into_response();
            }
            let mut redir_builder = state
                .hub_client
                .request(req_method, redir_url.as_str())
                .headers(forward_headers)
                .timeout(Duration::from_secs(60));
            if let Some(ref b) = req_body_bytes {
                redir_builder = redir_builder.body(b.clone());
            }
            match redir_builder.send().await {
                Ok(r) => r,
                Err(e) => {
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({ "error": format!("Proxy request failed: {e}") })),
                    )
                        .into_response();
                }
            }
        } else {
            first_resp
        }
    } else {
        first_resp
    };

    let status = StatusCode::from_u16(final_resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut rh = HeaderMap::new();
    for (k, v) in final_resp.headers().iter() {
        let lower = k.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "content-encoding"
                | "content-length"
                | "transfer-encoding"
                | "set-cookie"
                | "content-security-policy"
                | "content-security-policy-report-only"
        ) {
            continue;
        }
        rh.append(k.clone(), v.clone());
    }
    rh.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    rh.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );

    let (tx, rx) = mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(16);
    tokio::spawn(async move {
        let mut stream = final_resp.bytes_stream();
        while let Some(res) = stream.next().await {
            match res {
                Ok(chunk) if !chunk.is_empty() => {
                    if tx.send(Ok(chunk)).await.is_err() {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    (status, rh, Body::from_stream(stream.fuse())).into_response()
}
