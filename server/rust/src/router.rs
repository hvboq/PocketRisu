use std::fs;
use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, any_service, delete, get, post};
use axum::Router;
use tower_http::compression::predicate::Predicate;
use tower_http::compression::CompressionLayer;
use tower_http::services::ServeDir;

use crate::archive_routes::{
    delete_character_archive, get_characters_archived_inline, get_inlays_references,
    post_archive_purge_orphans, post_character_activate, post_character_archive,
    post_character_archive_batch,
};
use crate::auth::{
    get_session_lock_status, get_test_auth, post_crypto, post_login, post_session,
    post_session_claim, post_set_password, post_token_refresh, session_auth_middleware,
};
use crate::backup::{
    delete_backup_server_file, get_backup_boot_reminder, get_backup_export,
    get_backup_export_settings_estimate, get_backup_server_download, get_backup_server_list,
    get_backup_server_path, post_backup_import, post_backup_import_prepare,
    post_backup_server_restore, post_backup_server_save, put_backup_boot_reminder,
    put_backup_server_path,
};
use crate::chat_routes::{get_chat_content, post_chat_content};
use crate::config::is_canonical_path;
use crate::google_sa::post_google_service_account_token;
use crate::http_utils::enforce_body_limit_middleware;
use crate::logs::{delete_logs, get_logs, post_logs};
use crate::manifest_routes::{
    get_asset_manifest_owner, get_asset_manifest_page, get_asset_manifests_stats,
    patch_asset_manifest_owner, post_asset_manifests_resolve, post_assets_bulk_read,
    post_assets_bulk_write,
};
use crate::model_jobs::{
    delete_model_job, delete_pending_send, get_model_job_by_id, get_model_job_stream,
    get_model_jobs, get_pending_sends, post_claim_pending_send, post_model_job_cancel,
    post_model_job_cancel_by_generation, post_model_job_claim, post_model_jobs, post_pending_sends,
};
use crate::ops_routes::{
    get_public_stats, get_supporters, get_tunnel_status, get_update_check, post_self_update,
    post_termux_notify, post_tunnel_start, post_tunnel_stop,
};
use crate::proxy::{hub_proxy_handler, reverse_proxy_handler};
use crate::proxy_stream::{
    delete_proxy_stream_job, get_proxy_stream_job_ws, post_proxy_stream_jobs,
};
use crate::request_logs::{
    delete_request_logs, get_request_log_by_id, get_request_logs, get_request_logs_stats,
    get_request_logs_usage, post_request_logs,
};
use crate::risu_account::{
    get_risu_account_config, get_risu_account_status, post_risu_account_apply,
    post_risu_account_cancel, post_risu_account_download, post_risu_account_prepare,
};
use crate::save_folder_migrate::{
    post_save_folder_cleanup_execute, post_save_folder_cleanup_scan, post_save_folder_execute,
    post_save_folder_scan, post_save_folder_upload,
};
use crate::snapshot_routes::{
    delete_snapshots, get_snapshots, get_snapshots_limits, post_snapshots_restore,
    put_snapshots_limits,
};
use crate::state::AppState;
use crate::stats_routes::{
    get_db_stats, get_db_stats_characters, get_db_stats_modules, post_assets_auto_sweep,
    post_assets_purge_orphans, post_db_optimize, post_db_wal_checkpoint,
};
use crate::storage_routes::{
    get_asset_by_hex_key, get_list, get_plugin_storage_all, get_plugin_storage_index, get_read,
    get_remove, post_db_flush, post_inlays_compress, post_patch, post_remove_inlays_with_draft_check,
    post_create_inlay, post_write,
};

const HEALTHZ_BODY: &str = "{\"status\":\"ok\"}\n";
const NOT_FOUND_BODY: &str = "{\"error\":\"not found\"}\n";

#[derive(Clone, Copy)]
pub struct CompressNdjson;

#[derive(Clone, Copy)]
pub struct SkipCompression;

#[derive(Clone, Copy)]
struct PocketRisuCompressPredicate;

impl Predicate for PocketRisuCompressPredicate {
    fn should_compress<B>(&self, response: &axum::http::Response<B>) -> bool {
        if response.extensions().get::<SkipCompression>().is_some() {
            return false;
        }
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
        .route("/api/inlays/compress", post(post_inlays_compress))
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
        .route("/api/inlays/create", post(post_create_inlay))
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
        // Asset manifests & bulk assets (7 routes)
        .route("/api/asset-manifests/stats", get(get_asset_manifests_stats))
        .route("/api/asset-manifests/resolve", post(post_asset_manifests_resolve))
        .route(
            "/api/asset-manifests/owner/{kind}/{ownerId}",
            get(get_asset_manifest_owner).patch(patch_asset_manifest_owner),
        )
        .route("/api/asset-manifests/{manifestId}", get(get_asset_manifest_page))
        .route("/api/assets/bulk-read", post(post_assets_bulk_read))
        .route("/api/assets/bulk-write", post(post_assets_bulk_write))
        // Character archive & inlay references (7 routes)
        .route("/api/characters/archive-batch", post(post_character_archive_batch))
        .route("/api/characters/archived/inline", get(get_characters_archived_inline))
        .route(
            "/api/characters/{chaId}/archive",
            post(post_character_archive).delete(delete_character_archive),
        )
        .route("/api/characters/{chaId}/activate", post(post_character_activate))
        .route("/api/db/archive/purge-orphans", post(post_archive_purge_orphans))
        .route("/api/inlays/references", get(get_inlays_references))
        .route("/api/inlays/remove-with-draft-check", post(post_remove_inlays_with_draft_check))
        // Backups (13 routes)
        .route(
            "/api/backup/export/settings-estimate",
            get(get_backup_export_settings_estimate),
        )
        .route("/api/backup/export", get(get_backup_export))
        .route("/api/backup/import/prepare", post(post_backup_import_prepare))
        .route("/api/backup/import", post(post_backup_import))
        .route("/api/backup/server/save", post(post_backup_server_save))
        .route("/api/backup/server/list", get(get_backup_server_list))
        .route("/api/backup/server/restore", post(post_backup_server_restore))
        .route("/api/backup/server/download/{filename}", get(get_backup_server_download))
        .route(
            "/api/backup/server/path",
            get(get_backup_server_path).put(put_backup_server_path),
        )
        .route("/api/backup/server/{filename}", delete(delete_backup_server_file))
        .route(
            "/api/backup/boot-reminder",
            get(get_backup_boot_reminder).put(put_backup_boot_reminder),
        )
        // Snapshots (5 routes)
        .route(
            "/api/db/snapshots/limits",
            get(get_snapshots_limits).put(put_snapshots_limits),
        )
        .route(
            "/api/db/snapshots",
            get(get_snapshots).delete(delete_snapshots),
        )
        .route("/api/db/snapshots/restore", post(post_snapshots_restore))
        // DB Stats, Purge, Auto-Sweep, Optimize & WAL Checkpoint (7 routes)
        .route("/api/db/stats", get(get_db_stats))
        .route("/api/db/stats/characters", get(get_db_stats_characters))
        .route("/api/db/stats/modules", get(get_db_stats_modules))
        .route("/api/db/assets/purge-orphans", post(post_assets_purge_orphans))
        .route("/api/db/assets/auto-sweep", post(post_assets_auto_sweep))
        .route("/api/db/optimize", post(post_db_optimize))
        .route("/api/db/wal-checkpoint", post(post_db_wal_checkpoint))
        // Model jobs & pending sends (11 routes)
        .route("/api/model-jobs", post(post_model_jobs).get(get_model_jobs))
        .route(
            "/api/model-jobs/cancel",
            post(post_model_job_cancel_by_generation),
        )
        .route(
            "/api/model-jobs/{id}",
            get(get_model_job_by_id).delete(delete_model_job),
        )
        .route("/api/model-jobs/{id}/stream", get(get_model_job_stream))
        .route("/api/model-jobs/{id}/claim", post(post_model_job_claim))
        .route("/api/model-jobs/{id}/cancel", post(post_model_job_cancel))
        .route(
            "/api/pending-sends",
            post(post_pending_sends).get(get_pending_sends),
        )
        .route("/api/pending-sends/{chatId}", axum::routing::delete(delete_pending_send))
        .route(
            "/api/pending-sends/{chatId}/claim",
            post(post_claim_pending_send),
        )
        // Save-folder migration (5 routes)
        .route("/api/migrate/save-folder/scan", post(post_save_folder_scan))
        .route("/api/migrate/save-folder/execute", post(post_save_folder_execute))
        .route("/api/migrate/save-folder/upload", post(post_save_folder_upload))
        .route(
            "/api/migrate/save-folder/cleanup/scan",
            post(post_save_folder_cleanup_scan),
        )
        .route(
            "/api/migrate/save-folder/cleanup/execute",
            post(post_save_folder_cleanup_execute),
        )
        // Logs & Request Logs (9 routes)
        .route("/api/logs", post(post_logs).get(get_logs).delete(delete_logs))
        .route(
            "/api/request-logs",
            post(post_request_logs)
                .get(get_request_logs)
                .delete(delete_request_logs),
        )
        .route("/api/request-logs/usage", get(get_request_logs_usage))
        .route("/api/request-logs/stats", get(get_request_logs_stats))
        .route("/api/request-logs/{id}", get(get_request_log_by_id))
        // Google Service Account OAuth2 token exchange
        .route(
            "/api/model-preset/google-service-account/token",
            post(post_google_service_account_token),
        )
        // RisuAI account import routes (6 routes)
        .route("/api/risu-account/config", get(get_risu_account_config))
        .route("/api/risu-account/status", get(get_risu_account_status))
        .route("/api/risu-account/prepare", post(post_risu_account_prepare))
        .route("/api/risu-account/download", post(post_risu_account_download))
        .route("/api/risu-account/cancel", post(post_risu_account_cancel))
        .route("/api/risu-account/apply", post(post_risu_account_apply))
        // Ops / utility / update / tunnel / Termux routes (8 routes)
        .route("/api/termux-notify", post(post_termux_notify))
        .route("/api/public-stats", get(get_public_stats))
        .route("/api/supporters", get(get_supporters))
        .route("/api/update-check", get(get_update_check))
        .route("/api/self-update", post(post_self_update))
        .route("/api/tunnel/status", get(get_tunnel_status))
        .route("/api/tunnel/start", post(post_tunnel_start))
        .route("/api/tunnel/stop", post(post_tunnel_stop))
        // Proxy stream jobs + WebSocket upgrade
        .route("/proxy-stream-jobs", post(post_proxy_stream_jobs))
        .route("/proxy-stream-jobs/{jobId}", delete(delete_proxy_stream_job))
        .route("/proxy-stream-jobs/{jobId}/ws", get(get_proxy_stream_job_ws))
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
