use std::io::Read;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use futures_util::{Stream, StreamExt};
use serde_json::{json, Value};

pub const JSON_TEXT_LIMIT_BYTES: usize = 100 * 1024 * 1024;
pub const RAW_BINARY_LIMIT_BYTES: usize = 2 * 1024 * 1024 * 1024;
const MAX_DRAIN_DISCARD_BYTES: usize = 256 * 1024 * 1024;
const DRAIN_IDLE_TIMEOUT: Duration = Duration::from_millis(250);
const DRAIN_TOTAL_TIMEOUT: Duration = Duration::from_secs(5);

const RAW_BINARY_EXACT_PATHS: &[&str] = &["/api/write", "/proxy", "/proxy2"];
const RAW_BINARY_PREFIX_PATHS: &[&str] = &["/api/chat-content/", "/hub-proxy/"];

pub fn body_limit_for_request(path: &str, headers: &HeaderMap) -> usize {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let is_raw_path = RAW_BINARY_EXACT_PATHS.contains(&path)
        || RAW_BINARY_PREFIX_PATHS.iter().any(|p| path.starts_with(p));
    if is_raw_path && ct == "application/octet-stream" {
        RAW_BINARY_LIMIT_BYTES
    } else {
        JSON_TEXT_LIMIT_BYTES
    }
}

pub fn payload_too_large_response(close_connection: bool) -> Response {
    let mut resp = (
        StatusCode::PAYLOAD_TOO_LARGE,
        Json(json!({ "error": "request entity too large" })),
    )
        .into_response();
    if close_connection {
        resp.headers_mut()
            .insert(header::CONNECTION, axum::http::HeaderValue::from_static("close"));
    }
    resp
}

async fn drain_stream_discard<S, E>(mut stream: S) -> bool
where
    S: Stream<Item = Result<axum::body::Bytes, E>> + Unpin,
{
    let start = Instant::now();
    let mut discarded: usize = 0;
    loop {
        if start.elapsed() >= DRAIN_TOTAL_TIMEOUT || discarded >= MAX_DRAIN_DISCARD_BYTES {
            return false;
        }
        match tokio::time::timeout(DRAIN_IDLE_TIMEOUT, stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                discarded = discarded.saturating_add(chunk.len());
            }
            Ok(None) => return true,
            Ok(Some(Err(_))) | Err(_) => return false,
        }
    }
}

pub async fn enforce_body_limit_middleware(request: Request, next: Next) -> Response {
    let p = request.uri().path();
    if p == "/api/backup/import" || p == "/api/migrate/save-folder/upload" {
        return next.run(request).await;
    }
    let limit = body_limit_for_request(request.uri().path(), request.headers());
    if let Some(len) = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
    {
        if len > limit {
            let expects_continue = request
                .headers()
                .get(header::EXPECT)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.to_ascii_lowercase().contains("100-continue"))
                .unwrap_or(false);
            let drained_fully = if expects_continue || len > MAX_DRAIN_DISCARD_BYTES {
                false
            } else {
                drain_stream_discard(request.into_body().into_data_stream()).await
            };
            return payload_too_large_response(!drained_fully);
        }
    }
    next.run(request).await
}

pub async fn read_body_bytes(
    headers: &HeaderMap,
    body: Body,
    max_bytes: usize,
) -> Result<Vec<u8>, (StatusCode, Json<Value>)> {
    if let Some(len) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
    {
        if len > max_bytes {
            let expects_continue = headers
                .get(header::EXPECT)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.to_ascii_lowercase().contains("100-continue"))
                .unwrap_or(false);
            if !expects_continue && len <= MAX_DRAIN_DISCARD_BYTES {
                let _ = drain_stream_discard(body.into_data_stream()).await;
            }
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({ "error": "request entity too large" })),
            ));
        }
    }

    let mut stream = body.into_data_stream();
    let mut raw = Vec::new();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("Failed to read request body: {e}") })),
            )
        })?;
        if raw.len().saturating_add(chunk.len()) > max_bytes {
            drop(raw);
            let _ = drain_stream_discard(stream).await;
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({ "error": "request entity too large" })),
            ));
        }
        raw.extend_from_slice(&chunk);
    }

    let encoding = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    match encoding.as_str() {
        "" | "identity" => Ok(raw),
        "gzip" | "x-gzip" => {
            let mut dec = GzDecoder::new(raw.as_slice()).take((max_bytes + 1) as u64);
            let mut out = Vec::new();
            dec.read_to_end(&mut out).map_err(|e| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("Invalid gzip body: {e}") })),
                )
            })?;
            if out.len() > max_bytes {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    Json(json!({ "error": "request entity too large" })),
                ));
            }
            Ok(out)
        }
        "deflate" => {
            let mut out = Vec::new();
            let try_zlib = ZlibDecoder::new(raw.as_slice())
                .take((max_bytes + 1) as u64)
                .read_to_end(&mut out);
            if try_zlib.is_err() {
                out.clear();
                DeflateDecoder::new(raw.as_slice())
                    .take((max_bytes + 1) as u64)
                    .read_to_end(&mut out)
                    .map_err(|e| {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "error": format!("Invalid deflate body: {e}") })),
                        )
                    })?;
            }
            if out.len() > max_bytes {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    Json(json!({ "error": "request entity too large" })),
                ));
            }
            Ok(out)
        }
        other => Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(json!({ "error": format!("Unsupported content-encoding: {other}") })),
        )),
    }
}

pub async fn read_json_body(
    headers: &HeaderMap,
    body: Body,
) -> Result<Value, (StatusCode, Json<Value>)> {
    let bytes = read_body_bytes(headers, body, JSON_TEXT_LIMIT_BYTES).await?;
    serde_json::from_slice(&bytes).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("Invalid JSON body: {e}") })),
        )
    })
}

pub fn normalize_file_path_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("file-path")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
}
