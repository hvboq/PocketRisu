use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use serde_json::{json, Value};

use crate::auth::{check_active_session, check_auth, header_str};
use crate::backup::{backup_import_max_bytes, backup_upload_stall_ms, ImportFlagGuard};
use crate::chat_store::{
    invalidate_db_cache, queue_db_flush, DELETED_CHAT_IDS_KEY, REMOTE_MIGRATION_MARKER_KEY,
    UNLISTED_CHAT_BODY_PREFIX, UNLISTED_CHAT_POSTS_KEY,
};
use crate::db::{is_hex_str, KvDb, DB_BLOB_KEY};
use crate::http_utils::{read_body_bytes, JSON_TEXT_LIMIT_BYTES};
use crate::inlays;
use crate::plugin_storage;
use crate::snapshots::create_backup_and_rotate;
use crate::state::AppState;

pub const MIGRATION_MARKER_NAME: &str = ".migrated_to_sqlite";
const SAVE_FOLDER_ZIP_MAX_ENTRIES: usize = 100_000;
const FALLBACK_MAX_UNZIP_BYTES: usize = 2 * 1024 * 1024 * 1024;
const MIGRATE_RESERVED_PREFIXES: &[&str] = &[
    "config/",
    "plugin-storage-snapshot/",
    "plugin-storage-blob/",
];
const CLEAR_PREFIXES: &[&str] = &[
    "assets/",
    "inlay/",
    "inlay_thumb/",
    "inlay_meta/",
    "inlay_info/",
    "drafts/",
    "remotes/",
    "coldstorage/",
];

pub struct ScanResult {
    pub hex_files: Vec<String>,
    pub count: usize,
    pub total_size: u64,
    pub has_database: bool,
}

fn is_pure_hex(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn decode_hex_lossy(hex_name: &str) -> Option<String> {
    if !is_pure_hex(hex_name) || !hex_name.len().is_multiple_of(2) {
        return None;
    }
    let raw = hex::decode(hex_name).ok()?;
    Some(String::from_utf8_lossy(&raw).into_owned())
}

pub fn scan_hex_files_in_dir(dir: &Path) -> ScanResult {
    let Ok(entries) = fs::read_dir(dir) else {
        return ScanResult {
            hex_files: Vec::new(),
            count: 0,
            total_size: 0,
            has_database: false,
        };
    };
    let mut hex_files = Vec::new();
    let mut total_size = 0u64;
    let mut has_database = false;

    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str().map(|s| s.to_string()) else {
            continue;
        };
        if !is_hex_str(&name_str) || !is_pure_hex(&name_str) {
            continue;
        }
        if let Ok(meta) = fs::metadata(entry.path()) {
            total_size = total_size.saturating_add(meta.len());
        }
        if decode_hex_lossy(&name_str).as_deref() == Some(DB_BLOB_KEY) {
            has_database = true;
        }
        hex_files.push(name_str);
    }

    let count = hex_files.len();
    ScanResult {
        hex_files,
        count,
        total_size,
        has_database,
    }
}

pub fn clear_existing_data(db: &KvDb) -> Result<(), String> {
    for prefix in CLEAR_PREFIXES {
        db.kv_del_prefix(prefix)?;
    }
    db.kv_del_prefix(plugin_storage::PREFIX)?;
    db.kv_del(REMOTE_MIGRATION_MARKER_KEY)?;
    db.kv_del(UNLISTED_CHAT_POSTS_KEY)?;
    db.kv_del_prefix(UNLISTED_CHAT_BODY_PREFIX)?;
    db.kv_del(DELETED_CHAT_IDS_KEY)?;
    db.clear_entities();
    Ok(())
}

fn is_reserved_migration_key(key: &str) -> bool {
    MIGRATE_RESERVED_PREFIXES.iter().any(|p| key.starts_with(p))
}

async fn apply_hex_entries(
    state: &Arc<AppState>,
    entries: Vec<(String, Vec<u8>)>,
) -> Result<usize, String> {
    let entries: Vec<(String, Vec<u8>)> = entries
        .into_iter()
        .filter(|(k, _)| !is_reserved_migration_key(k))
        .collect();
    if entries.is_empty() {
        return Ok(0);
    }
    if !entries.iter().any(|(k, _)| k == DB_BLOB_KEY) {
        return Err("Data does not contain database/database.bin".to_string());
    }

    queue_db_flush(state, "save-folder-import").await?;
    {
        let mut db = state.db.lock().expect("db lock");
        let mut cache = state.cache.lock().expect("cache lock");
        let mut last_bt = cache.last_backup_time;
        let mut last_st = cache.last_snapshot_stamp;
        let rk = cache.restoring_snapshot_key.clone();
        create_backup_and_rotate(&mut db, false, &mut last_bt, &mut last_st, rk.as_deref(), None)?;
        cache.last_backup_time = last_bt;
        cache.last_snapshot_stamp = last_st;
    }

    let count = entries.len();
    {
        let mut db = state.db.lock().expect("db lock");
        db.with_transaction(|tx_db| {
            clear_existing_data(tx_db)?;
            for (key, value) in &entries {
                tx_db.kv_set(key, value)?;
            }
            tx_db.kv_del(UNLISTED_CHAT_POSTS_KEY)?;
            tx_db.kv_del_prefix(UNLISTED_CHAT_BODY_PREFIX)?;
            tx_db.kv_del(DELETED_CHAT_IDS_KEY)?;
            Ok(())
        })?;
    }

    invalidate_db_cache(state);
    state
        .asset_manifests
        .lock()
        .expect("asset manifests lock")
        .clear_cache();

    state.session_lock.revoke_all();
    let _ = fs::remove_dir_all(&state.inlay_dir);
    {
        let db = state.db.lock().expect("db lock");
        inlays::migrate_inlays_to_filesystem(&db, &state.inlay_dir)?;
    }

    let marker_path = state.save_dir.join(MIGRATION_MARKER_NAME);
    fs::write(&marker_path, chrono::Utc::now().to_rfc3339())
        .map_err(|e| format!("write migration marker: {e}"))?;

    Ok(count)
}

pub async fn import_hex_entries(
    state: &Arc<AppState>,
    entries: Vec<(String, Vec<u8>)>,
) -> Result<usize, String> {
    apply_hex_entries(state, entries).await
}

pub async fn import_hex_files_from_dir(
    state: &Arc<AppState>,
    dir: &Path,
) -> Result<usize, String> {
    let scan = scan_hex_files_in_dir(dir);
    if scan.hex_files.is_empty() {
        return Ok(0);
    }
    if !scan.has_database {
        return Err("Save folder does not contain database/database.bin".to_string());
    }
    let mut entries = Vec::with_capacity(scan.hex_files.len());
    for hex_file in scan.hex_files {
        let Some(key) = decode_hex_lossy(&hex_file) else {
            continue;
        };
        if is_reserved_migration_key(&key) {
            continue;
        }
        let value = fs::read(dir.join(&hex_file))
            .map_err(|e| format!("Failed to read {hex_file}: {e}"))?;
        entries.push((key, value));
    }
    apply_hex_entries(state, entries).await
}

async fn read_optional_json(headers: &HeaderMap, body: Body) -> Result<Value, (StatusCode, Json<Value>)> {
    let bytes = read_body_bytes(headers, body, JSON_TEXT_LIMIT_BYTES).await?;
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("Invalid JSON body: {e}") })),
        )
    })
}

fn resolve_target_folder(state: &AppState, body_json: &Value) -> PathBuf {
    match body_json.get("path").and_then(|v| v.as_str()) {
        Some(p) if !p.is_empty() => {
            let pb = PathBuf::from(p);
            if pb.is_absolute() {
                pb
            } else {
                state.cwd.join(pb)
            }
        }
        _ => state.save_dir.clone(),
    }
}

fn check_directory_accessible(path: &Path) -> Result<(), (StatusCode, Json<Value>)> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Path is not a directory" })),
        )),
        Err(_) => Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Cannot access directory" })),
        )),
    }
}

pub async fn post_save_folder_scan(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let _write_guard = match check_active_session(&state, &headers, true, false) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    let body_json = match read_optional_json(&headers, body).await {
        Ok(v) => v,
        Err((c, e)) => return (c, e).into_response(),
    };
    let resolved = resolve_target_folder(&state, &body_json);
    if let Err((c, e)) = check_directory_accessible(&resolved) {
        return (c, e).into_response();
    }
    let scan = scan_hex_files_in_dir(&resolved);
    (
        StatusCode::OK,
        Json(json!({
            "count": scan.count,
            "totalSize": scan.total_size,
            "hasDatabase": scan.has_database,
        })),
    )
        .into_response()
}

pub async fn post_save_folder_execute(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let _write_guard = match check_active_session(&state, &headers, true, true) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    let Some(_import_guard) = ImportFlagGuard::try_acquire(&state) else {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "Another import is already in progress" })),
        )
            .into_response();
    };
    let body_json = match read_optional_json(&headers, body).await {
        Ok(v) => v,
        Err((c, e)) => return (c, e).into_response(),
    };
    let resolved = resolve_target_folder(&state, &body_json);
    if let Err((c, e)) = check_directory_accessible(&resolved) {
        return (c, e).into_response();
    }
    match import_hex_files_from_dir(&state, &resolved).await {
        Ok(imported) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "imported": imported })),
        )
            .into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

pub async fn post_save_folder_upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let _write_guard = match check_active_session(&state, &headers, true, true) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    let Some(_import_guard) = ImportFlagGuard::try_acquire(&state) else {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "Another import is already in progress" })),
        )
            .into_response();
    };

    let max_bytes = backup_import_max_bytes();
    if let Some(cl) = header_str(&headers, "content-length")
        .and_then(|s| s.trim().parse::<usize>().ok())
    {
        if max_bytes > 0 && cl > max_bytes {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({ "error": "Zip file exceeds max allowed size" })),
            )
                .into_response();
        }
    }

    let stall_dur = Duration::from_millis(backup_upload_stall_ms());
    let mut stream = body.into_data_stream();
    let mut zip_bytes = Vec::new();
    loop {
        let next_chunk = tokio::time::timeout(stall_dur, stream.next()).await;
        match next_chunk {
            Err(_) => {
                return (
                    StatusCode::REQUEST_TIMEOUT,
                    Json(json!({ "error": "Upload stalled" })),
                )
                    .into_response();
            }
            Ok(None) => break,
            Ok(Some(Err(e))) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("Failed to read zip upload: {e}") })),
                )
                    .into_response();
            }
            Ok(Some(Ok(chunk))) => {
                if max_bytes > 0 && zip_bytes.len().saturating_add(chunk.len()) > max_bytes {
                    return (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        Json(json!({ "error": "Zip file exceeds max allowed size" })),
                    )
                        .into_response();
                }
                zip_bytes.extend_from_slice(&chunk);
            }
        }
    }

    let max_unzip_bytes: u64 = if max_bytes > 0 {
        max_bytes as u64
    } else {
        FALLBACK_MAX_UNZIP_BYTES as u64
    };

    let entries = match extract_zip_hex_entries(zip_bytes, max_unzip_bytes) {
        Ok(entries) => entries,
        Err((code, msg)) => return (code, Json(json!({ "error": msg }))).into_response(),
    };

    if entries.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "No compatible hex files found in zip" })),
        )
            .into_response();
    }

    match import_hex_entries(&state, entries).await {
        Ok(imported) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "imported": imported })),
        )
            .into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

type HexSaveEntry = (String, Vec<u8>);

fn extract_zip_hex_entries(
    zip_bytes: Vec<u8>,
    max_unzip_bytes: u64,
) -> Result<Vec<HexSaveEntry>, (StatusCode, String)> {
    let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes))
        .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid or corrupted zip file".to_string()))?;

    let mut zip_entry_count = 0usize;
    let mut zip_uncompressed_bytes = 0u64;
    let mut actual_uncompressed = 0u64;
    let mut entries = Vec::new();

    for idx in 0..archive.len() {
        let file = archive
            .by_index(idx)
            .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid or corrupted zip file".to_string()))?;
        if file.is_dir() {
            continue;
        }
        let raw_name = file.name().to_string();
        let basename = raw_name.rsplit(['/', '\\']).next().unwrap_or("");
        if !is_pure_hex(basename) {
            continue;
        }

        zip_entry_count += 1;
        if zip_entry_count > SAVE_FOLDER_ZIP_MAX_ENTRIES {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "Zip archive exceeds maximum entry count".to_string(),
            ));
        }

        zip_uncompressed_bytes = zip_uncompressed_bytes.saturating_add(file.size());
        if zip_uncompressed_bytes > max_unzip_bytes {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "Decompressed zip exceeds max allowed size".to_string(),
            ));
        }

        let remaining = max_unzip_bytes.saturating_sub(actual_uncompressed);
        let mut buf = Vec::new();
        file.take(remaining.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid or corrupted zip file".to_string()))?;

        actual_uncompressed = actual_uncompressed.saturating_add(buf.len() as u64);
        if actual_uncompressed > max_unzip_bytes {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "Uncompressed zip content exceeds max allowed size".to_string(),
            ));
        }
        if buf.is_empty() {
            continue;
        }

        let Some(key) = decode_hex_lossy(basename) else {
            continue;
        };
        if MIGRATE_RESERVED_PREFIXES.iter().any(|p| key.starts_with(p)) {
            continue;
        }
        entries.push((key, buf));
    }

    Ok(entries)
}

pub async fn post_save_folder_cleanup_scan(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let _write_guard = match check_active_session(&state, &headers, true, false) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    if !state.save_dir.join(MIGRATION_MARKER_NAME).exists() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Migration has not been completed yet" })),
        )
            .into_response();
    }
    let scan = scan_hex_files_in_dir(&state.save_dir);
    (
        StatusCode::OK,
        Json(json!({ "count": scan.count, "totalSize": scan.total_size })),
    )
        .into_response()
}

pub async fn post_save_folder_cleanup_execute(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let _write_guard = match check_active_session(&state, &headers, true, false) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    if !state.save_dir.join(MIGRATION_MARKER_NAME).exists() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Migration has not been completed yet" })),
        )
            .into_response();
    }
    let scan = scan_hex_files_in_dir(&state.save_dir);
    let mut removed = 0usize;
    let mut freed_bytes = 0u64;
    for hex_name in scan.hex_files {
        let p = state.save_dir.join(&hex_name);
        if let Ok(meta) = fs::metadata(&p) {
            if fs::remove_file(&p).is_ok() {
                freed_bytes = freed_bytes.saturating_add(meta.len());
                removed += 1;
            }
        }
    }
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "removed": removed, "freedBytes": freed_bytes })),
    )
        .into_response()
}
