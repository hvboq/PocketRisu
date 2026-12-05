use std::fs;
use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, any_service, get, post};
use axum::Router;
use tower_http::compression::predicate::Predicate;
use tower_http::compression::CompressionLayer;
use tower_http::services::ServeDir;

use crate::auth::{
    get_session_lock_status, get_test_auth, post_crypto, post_login, post_session,
    post_session_claim, post_set_password, post_token_refresh, session_auth_middleware,
};
use crate::chat_routes::{get_chat_content, post_chat_content};
use crate::config::is_canonical_path;
use crate::http_utils::enforce_body_limit_middleware;
use crate::model_jobs::{
    delete_model_job, delete_pending_send, get_model_job_by_id, get_model_job_stream,
    get_model_jobs, get_pending_sends, post_claim_pending_send, post_model_job_claim,
    post_model_jobs, post_pending_sends,
};
use crate::proxy::{hub_proxy_handler, reverse_proxy_handler};
use crate::state::AppState;
use crate::storage_routes::{
    get_asset_by_hex_key, get_list, get_plugin_storage_all, get_plugin_storage_index, get_read,
    get_remove, post_db_flush, post_patch, post_write,
};

const HEALTHZ_BODY: &str = "{\"status\":\"ok\"}\n";
const NOT_FOUND_BODY: &str = "{\"error\":\"not found\"}\n";

#[derive(Clone, Copy)]
pub struct CompressNdjson;

#[derive(Clone, Copy)]
struct PocketRisuCompressPredicate;

impl Predicate for PocketRisuCompressPredicate {
    fn should_compress<B>(&self, response: &axum::http::Response<B>) -> bool {
        let ct = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        if ct.contains("text/event-stream") {
            return false;
        }
        // Only compress NDJSON if marked via Vary or Content-Type; compression_layer wraps response so
        // endpoint-specific no-transform (like model-jobs/stream or proxy) skips cleanly via Cache-Control: no-transform.
        let cc = response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if cc.contains("no-transform") {
            return false;
        }
        if ct.contains("application/x-ndjson") {
            return response.extensions().get::<CompressNdjson>().is_some();
        }
        if ct.starts_with("image/") || ct.starts_with("video/") || ct.starts_with("audio/") {
            return false;
        }
        if ct.contains("application/octet-stream") {
            return true;
        }
        ct.starts_with("text/")
            || ct.contains("application/json")
            || ct.contains("application/javascript")
            || ct.contains("application/xml")
            || ct.contains("+json")
            || ct.contains("+xml")
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let protected_session_routes = Router::new()
        .route("/api/db/flush", post(post_db_flush))
        .route("/api/asset/{hexKey}", get(get_asset_by_hex_key))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            session_auth_middleware,
        ));

    let api_router = Router::new()
        .route("/healthz", get(healthz))
        // Auth & session routes
        .route("/api/test_auth", get(get_test_auth))
        .route("/api/set_password", post(post_set_password))
        .route("/api/login", post(post_login))
        .route("/api/token/refresh", post(post_token_refresh))
        .route("/api/crypto", post(post_crypto))
        .route("/api/session", post(post_session))
        .route("/api/session/lock-status", get(get_session_lock_status))
        .route("/api/session/claim", post(post_session_claim))
        // Core storage & plugin storage routes
        .route("/api/read", get(get_read))
        .route("/api/write", post(post_write))
        .route("/api/remove", get(get_remove))
        .route("/api/list", get(get_list))
        .route("/api/patch", post(post_patch))
        .route("/api/plugin-storage/index", get(get_plugin_storage_index))
        .route("/api/plugin-storage/all", get(get_plugin_storage_all))
        // Chat content routes
        .route(
            "/api/chat-content/{chaId}/{chatIndex}",
            get(get_chat_content).post(post_chat_content),
        )
        // Model jobs & pending sends (10 routes)
        .route("/api/model-jobs", post(post_model_jobs).get(get_model_jobs))
        .route(
            "/api/model-jobs/{id}",
            get(get_model_job_by_id).delete(delete_model_job),
        )
        .route("/api/model-jobs/{id}/stream", get(get_model_job_stream))
        .route("/api/model-jobs/{id}/claim", post(post_model_job_claim))
        .route(
            "/api/pending-sends",
            post(post_pending_sends).get(get_pending_sends),
        )
        .route("/api/pending-sends/{chatId}", axum::routing::delete(delete_pending_send))
        .route(
            "/api/pending-sends/{chatId}/claim",
            post(post_claim_pending_send),
        )
        // Reverse & hub proxy routes
        .route(
            "/proxy",
            get(reverse_proxy_handler)
                .post(reverse_proxy_handler)
                .put(reverse_proxy_handler)
                .patch(reverse_proxy_handler)
                .delete(reverse_proxy_handler),
        )
        .route(
            "/proxy2",
            get(reverse_proxy_handler)
                .post(reverse_proxy_handler)
                .put(reverse_proxy_handler)
                .patch(reverse_proxy_handler)
                .delete(reverse_proxy_handler),
        )
        .route("/hub-proxy/", any(hub_proxy_handler))
        .route("/hub-proxy/{*path}", any(hub_proxy_handler))
        .merge(protected_session_routes)
        // Fail-closed 404 for unknown /api paths
        .route("/api", any(api_not_found))
        .route("/api/", any(api_not_found))
        .route("/api/{*path}", any(api_not_found));

    let with_root = match state.dist_dir.as_deref() {
        Some(dir) => {
            let static_svc = any_service(ServeDir::new(dir).append_index_html_on_directories(false))
                .layer(middleware::from_fn(require_canonical_static_path));

            api_router
                .route("/", get(serve_injected_index))
                .fallback_service(static_svc)
        }
        None => api_router,
    };

    with_root
        .layer(middleware::from_fn(enforce_body_limit_middleware))
        .layer(
            CompressionLayer::new()
                .gzip(true)
                .compress_when(PocketRisuCompressPredicate),
        )
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

async fn require_canonical_static_path(request: Request, next: Next) -> Response {
    let path = request.uri().path().to_string();
    if is_canonical_path(&path) {
        let mut resp = next.run(request).await;
        if resp.status().is_success() {
            if path.starts_with("/assets/") {
                resp.headers_mut().insert(
                    header::CACHE_CONTROL,
                    axum::http::HeaderValue::from_static("public, max-age=31536000, immutable"),
                );
            } else if !resp.headers().contains_key(header::CACHE_CONTROL) {
                resp.headers_mut().insert(
                    header::CACHE_CONTROL,
                    axum::http::HeaderValue::from_static("max-age=0"),
                );
            }
        }
        resp
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn serve_injected_index(State(state): State<Arc<AppState>>, _headers: HeaderMap) -> Response {
    let Some(ref dist_dir) = state.dist_dir else {
        return api_not_found().await.into_response();
    };
    let index_path = dist_dir.join("index.html");
    serve_index_html_file(&index_path, state.enable_patch_sync)
}

fn serve_index_html_file(index_path: &Path, enable_patch_sync: bool) -> Response {
    let Ok(html) = fs::read_to_string(index_path) else {
        return api_not_found().await_sync_not_found();
    };
    let inject = format!(
        "<script>globalThis.__NODE__ = true; globalThis.__PATCH_SYNC__ = {enable_patch_sync}</script>"
    );
    let injected = inject_script_into_head(&html, &inject);
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        Body::from(injected),
    )
        .into_response()
}

pub fn inject_script_into_head(html: &str, script: &str) -> String {
    let lower = html.to_ascii_lowercase();
    if let Some(pos) = lower.find("<head") {
        if let Some(gt_rel) = lower[pos..].find('>') {
            let insert_at = pos + gt_rel + 1;
            let mut out = String::with_capacity(html.len() + script.len());
            out.push_str(&html[..insert_at]);
            out.push_str(script);
            out.push_str(&html[insert_at..]);
            return out;
        }
    }
    format!("{script}{html}")
}

trait SyncNotFound {
    fn await_sync_not_found(&self) -> Response;
}

impl<F> SyncNotFound for F {
    fn await_sync_not_found(&self) -> Response {
        (
            StatusCode::NOT_FOUND,
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            Body::from(NOT_FOUND_BODY),
        )
            .into_response()
    }
}

async fn healthz() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from(HEALTHZ_BODY),
    )
}

async fn api_not_found() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from(NOT_FOUND_BODY),
    )
}
