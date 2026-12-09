use std::collections::HashSet;
use std::fs;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use bytes::Bytes;
use futures_util::stream;
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use crate::archive_guards::{
    find_archive_conflicts, find_unmerged_archived_chats, patch_touches_character_lists,
    restore_archived_chats_for_disk,
};
use crate::archive_routes::scan_chat_inlay_references;
use crate::asset_manifests::find_asset_manifest_loss_owners;
use crate::auth::{check_active_session, check_auth, header_str};
use crate::chat_store::{
    assign_missing_chat_ids, clear_persist_failure, compute_buffer_etag,
    compute_database_etag_from_object, current_persist_warning, db_hex_key,
    ensure_committed_chat_ids_loaded, ensure_obligations_loaded, find_removed_unlisted_chats,
    flush_pending_db,
    hydrate_database_for_disk, init_chat_store_with_cache_with_fallbacks, invalidate_db_cache,
    load_db_cache_if_missing, record_persist_failure, schedule_database_persist,
    schedule_generic_key_persist, stage_root_commit_obligations,
    strip_database_for_client_staged, sync_deleted_chat_ids_with_db,
    sync_unlisted_chat_posts_with_db, write_pending_db, DELETED_CHAT_IDS_KEY, SAVE_INTERVAL_MS,
    UNLISTED_CHAT_BODY_PREFIX, UNLISTED_CHAT_POSTS_KEY,
};
use crate::db::{is_hex_str, KvDb, DB_BLOB_KEY};
use crate::hash::{calculate_hash_hex, HashDiagnostics};
use crate::http_utils::{
    normalize_file_path_header, read_body_bytes, read_json_body, JSON_TEXT_LIMIT_BYTES,
    RAW_BINARY_LIMIT_BYTES,
};
use crate::inlays::{
    decode_data_uri, delete_inlay_file, encode_image_webp, get_inlay_sidecar_path,
    get_or_build_inlay_thumbnail, inlay_source_version, is_safe_inlay_id, list_inlay_file_ids, list_inlay_files,
    normalize_inlay_ext, read_inlay_asset_payload, read_inlay_file, read_inlay_info_payload,
    read_inlay_sidecar, resolve_asset_payload, resolve_inlay_file_path, safe_asset_mime,
    write_inlay_file, write_inlay_sidecar, ALLOWED_ASSET_KEY_PREFIXES, COMPRESS_IMAGE_EXTS,
    THUMB_IMAGE_EXTS,
};
use crate::patch::{
    apply_patch, find_chat_internal_field_ops, find_stub_flag_loss_chats,
    partition_plugin_storage_ops,
};
use crate::plugin_storage;
use crate::risu_save::{decode_risu_save, encode_risu_save_legacy, normalize_json};
use crate::snapshots::{create_backup_and_rotate, delete_snapshot, is_snapshot_key};
use crate::state::AppState;

fn decode_hex_key(hex_str: &str) -> Result<String, (StatusCode, Json<Value>)> {
    let bytes = hex::decode(hex_str.trim()).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invaild Path" })),
        )
    })?;
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

pub async fn get_read(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let Some(file_path) = normalize_file_path_header(&headers).filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "File path required" })),
        )
            .into_response();
    };
    if !is_hex_str(&file_path) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invaild Path" })),
        )
            .into_response();
    }

    let key = match decode_hex_key(&file_path) {
        Ok(k) => k,
        Err((c, e)) => return (c, e).into_response(),
    };

    if key == DB_BLOB_KEY {
        let _queue = state.storage_queue.lock().await;
        if let Err(e) = flush_pending_db(&state, "read").await {
            eprintln!("[Read] Flush failed before read: {e}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Failed to flush database: {e}") })),
            )
                .into_response();
        }
        if let Err(e) = load_db_cache_if_missing(&state, true).await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Failed to load database: {e}") })),
            )
                .into_response();
        }
        let cached_opt = state
            .cache
            .lock()
            .expect("cache lock")
            .db_cache
            .get(&db_hex_key())
            .cloned();
        let Some(cached_db) = cached_opt else {
            return (StatusCode::OK, Body::empty()).into_response();
        };
        let encoded = match encode_risu_save_legacy(&cached_db, false) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("[Read] Failed to encode database cache: {e}");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("Failed to encode database: {e}") })),
                )
                    .into_response();
            }
        };
        let etag = compute_buffer_etag(&encoded);
        state.cache.lock().expect("cache lock").db_etag = Some(etag.clone());
        if header_str(&headers, "if-none-match") == Some(etag.as_str()) {
            return StatusCode::NOT_MODIFIED.into_response();
        }
        let mut resp_headers = HeaderMap::new();
        if let Ok(hv) = HeaderValue::from_str(&etag) {
            resp_headers.insert(HeaderName::from_static("x-db-etag"), hv);
        }
        resp_headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        return (StatusCode::OK, resp_headers, Body::from(encoded)).into_response();
    }

    let value_res: Result<Option<Vec<u8>>, String> = {
        let db = state.db.lock().expect("db lock");
        if let Some(id) = key.strip_prefix("inlay/") {
            match read_inlay_asset_payload(&db, &state.inlay_dir, id) {
                Ok(Some(v)) => Ok(Some(v)),
                Ok(None) => db.kv_get(&key),
                Err(e) => Err(e),
            }
        } else if let Some(id) = key.strip_prefix("inlay_info/") {
            read_inlay_info_payload(&db, &state.inlay_dir, id)
        } else {
            db.kv_get(&key)
        }
    };

    match value_res {
        Ok(value) => {
            let mut response_headers = HeaderMap::new();
            if value.is_some() {
                response_headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/octet-stream"),
                );
            }
            if key.starts_with("cache/llm-translate/") {
                let etag = translation_cache_etag(value.as_deref());
                if let Ok(header) = HeaderValue::from_str(&etag) {
                    response_headers.insert(HeaderName::from_static("x-kv-etag"), header);
                }
            }
            (StatusCode::OK, response_headers, Body::from(value.unwrap_or_default())).into_response()
        }
        Err(e) => {
            eprintln!("[Read] Failed to read stored data: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response()
        }
    }
}

fn translation_cache_etag(value: Option<&[u8]>) -> String {
    value.map(compute_buffer_etag).unwrap_or_else(|| "missing".to_string())
}

pub async fn post_write(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    write_storage(state, headers, body, false).await
}

pub async fn post_create_inlay(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    write_storage(state, headers, body, true).await
}

async fn write_storage(
    state: Arc<AppState>,
    headers: HeaderMap,
    body: Body,
    create_inlay: bool,
) -> Response {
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
    let raw_bytes = match read_body_bytes(&headers, body, max_limit).await {
        Ok(b) => b,
        Err((c, e)) => return (c, e).into_response(),
    };

    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let write_guard = match check_active_session(&state, &headers, true, false) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    if state.cache.lock().expect("cache lock").import_in_progress {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "Another import is already in progress" })),
        )
            .into_response();
    }

    let Some(file_path) = normalize_file_path_header(&headers).filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "File path required" })),
        )
            .into_response();
    };
    if !is_hex_str(&file_path) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invaild Path" })),
        )
            .into_response();
    }

    let key = match decode_hex_key(&file_path) {
        Ok(k) => k,
        Err((c, e)) => return (c, e).into_response(),
    };
    let if_match = header_str(&headers, "x-if-match").map(|s| s.to_string());

    let state_task = Arc::clone(&state);
    let handle = tokio::spawn(async move {
        let _guard = write_guard;
        let _q = state_task.storage_queue.lock().await;
        if state_task.cache.lock().expect("cache lock").import_in_progress {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "Another import is already in progress" })),
            )
                .into_response();
        }
        if create_inlay {
            let Some(id) = key.strip_prefix("inlay/").filter(|id| is_safe_inlay_id(id)) else {
                return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid inlay ID" }))).into_response();
            };
            let exists = if resolve_inlay_file_path(&state_task.inlay_dir, id).is_some() {
                Ok(true)
            } else {
                state_task.db.lock().expect("db lock").kv_size(&key).map(|size| size.is_some())
            };
            match exists {
                Ok(true) => {
                    return (StatusCode::PRECONDITION_FAILED, Json(json!({ "error": "Inlay already exists" }))).into_response();
                }
                Ok(false) => {}
                Err(error) => {
                    return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": error }))).into_response();
                }
            }
        }
        execute_post_write(&state_task, &file_path, &key, raw_bytes, if_match).await
    });

    match handle.await {
        Ok(resp) => resp,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Write task failed: {e}") })),
        )
            .into_response(),
    }
}

fn root_write_failure_response(
    state: &Arc<AppState>,
    source: &str,
    msg: &str,
    attempted_size: Option<usize>,
    client_error: impl Into<String>,
) -> Response {
    record_persist_failure(state, msg, attempted_size, source);
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": client_error.into() })),
    )
        .into_response()
}

async fn execute_post_write(
    state: &Arc<AppState>,
    file_path: &str,
    key: &str,
    file_content: Vec<u8>,
    if_match: Option<String>,
) -> Response {
    if key == DB_BLOB_KEY {
        if let Some(ref im) = if_match {
            let needs_etag = state.cache.lock().expect("cache lock").db_etag.is_none();
            if needs_etag {
                match load_db_cache_if_missing(state, false).await {
                    Ok(true) => {
                        let etag_opt = state
                            .cache
                            .lock()
                            .expect("cache lock")
                            .db_cache
                            .get(&db_hex_key())
                            .and_then(|v| compute_database_etag_from_object(v).ok());
                        if let Some(e) = etag_opt {
                            state.cache.lock().expect("cache lock").db_etag = Some(e);
                        }
                    }
                    Ok(false) => {}
                    Err(e) => {
                        eprintln!("[Write] Failed to load existing database for ETag check: {e}");
                        return root_write_failure_response(
                            state,
                            "/api/write:load-cache",
                            &e,
                            None,
                            "Database merge failed",
                        );
                    }
                }
            }
            let current_etag = state.cache.lock().expect("cache lock").db_etag.clone();
            if let Some(ref cur) = current_etag {
                if im != cur {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({
                            "error": "ETag mismatch - concurrent modification detected",
                            "currentEtag": cur
                        })),
                    )
                        .into_response();
                }
            }
        }
    }

    if let Some(id) = key.strip_prefix("inlay/") {
        let parsed: Value = match serde_json::from_slice(&file_content) {
            Ok(v) => v,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response()
            }
        };
        let kind = parsed.get("type").and_then(|v| v.as_str()).unwrap_or("image");
        let ext = normalize_inlay_ext(parsed.get("ext").and_then(|v| v.as_str()));
        let buf = if kind == "signature" {
            parsed
                .get("data")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .as_bytes()
                .to_vec()
        } else {
            let uri = parsed.get("data").and_then(|v| v.as_str()).unwrap_or("");
            match decode_data_uri(uri) {
                Ok((b, _)) => b,
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": e })),
                    )
                        .into_response()
                }
            }
        };
        let info = json!({
            "ext": ext,
            "name": parsed.get("name").and_then(|v| v.as_str()).unwrap_or(id),
            "type": kind,
            "height": parsed.get("height").and_then(|v| v.as_f64()),
            "width": parsed.get("width").and_then(|v| v.as_f64()),
        });
        if let Err(e) = write_inlay_file(&state.inlay_dir, id, &ext, &buf, Some(&info)) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        let db = state.db.lock().expect("db lock");
        let _ = db.kv_del(key);
        let _ = db.kv_del(&format!("inlay_thumb/{id}"));
        let _ = db.kv_del(&format!("inlay_info/{id}"));
        return (StatusCode::OK, Json(json!({ "success": true }))).into_response();
    }

    if let Some(id) = key.strip_prefix("inlay_info/") {
        let parsed: Value = match serde_json::from_slice(&file_content) {
            Ok(v) => v,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response()
            }
        };
        if let Err(e) = write_inlay_sidecar(&state.inlay_dir, id, &parsed) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        let _ = state.db.lock().expect("db lock").kv_del(key);
        return (StatusCode::OK, Json(json!({ "success": true }))).into_response();
    }

    if key == DB_BLOB_KEY {
        let incoming_db = match decode_risu_save(&file_content) {
            Ok(v) => normalize_json(&v),
            Err(e) => {
                eprintln!("[Write] Failed to decode incoming database.bin: {e}");
                return root_write_failure_response(
                    state,
                    "/api/write:decode",
                    &e,
                    Some(file_content.len()),
                    "Database merge failed",
                );
            }
        };
        if !incoming_db.is_object() {
            eprintln!("[Write] Incoming database.bin did not decode to an object");
            return root_write_failure_response(
                state,
                "/api/write:decode",
                "Decoded database is not an object",
                Some(file_content.len()),
                "Database merge failed",
            );
        }

        if let Err(e) = load_db_cache_if_missing(state, false).await {
            eprintln!("[Write] Failed to load existing database cache: {e}");
            return root_write_failure_response(
                state,
                "/api/write:load-cache",
                &e,
                None,
                "Database merge failed",
            );
        }
        if let Err(e) = crate::chat_store::ensure_chat_store(state) {
            eprintln!("[Write] Failed to ensure chat store: {e}");
            return root_write_failure_response(
                state,
                "/api/write:ensure-chat-store",
                &e,
                None,
                "Database merge failed",
            );
        }
        if let Err(e) = ensure_obligations_loaded(state) {
            return root_write_failure_response(
                state,
                "/api/write:obligations",
                &e,
                None,
                format!("Database merge failed: {e}"),
            );
        }
        if let Err(e) = ensure_committed_chat_ids_loaded(state) {
            return root_write_failure_response(
                state,
                "/api/write:committed-chats",
                &e,
                None,
                format!("Database merge failed: {e}"),
            );
        }

        let (prev_cache, store_clone, stored_cha_ids, current_etag) = {
            let cache = state.cache.lock().expect("cache lock");
            let cha_ids: Option<HashSet<String>> = cache
                .full_chat_store
                .as_ref()
                .map(|s| s.keys().cloned().collect());
            (
                cache.db_cache.get(&db_hex_key()).cloned(),
                cache.full_chat_store.clone(),
                cha_ids,
                cache.db_etag.clone(),
            )
        };

        let archive_conflict = {
            let db = state.db.lock().expect("db lock");
            find_archive_conflicts(
                &db,
                prev_cache.as_ref(),
                &incoming_db,
                None,
                stored_cha_ids.as_ref(),
            )
        };
        match archive_conflict {
            Ok(Some(conflict)) => {
                eprintln!("[Write] Rejected: {conflict}");
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": format!("Write rejected: {conflict}"),
                        "code": "ARCHIVE_GUARD_REJECTED",
                        "currentEtag": current_etag,
                    })),
                )
                    .into_response();
            }
            Err(e) => {
                return root_write_failure_response(
                    state,
                    "/api/write:archive-check",
                    &e,
                    None,
                    e.clone(),
                );
            }
            Ok(None) => {}
        }

        let mut full_db = match hydrate_database_for_disk(state, &incoming_db, store_clone.as_ref())
        {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[Write] Failed to hydrate database: {e}");
                return root_write_failure_response(
                    state,
                    "/api/write:hydrate",
                    &e,
                    None,
                    "Database merge failed",
                );
            }
        };
        drop(store_clone);

        let has_unmerged = {
            let db = state.db.lock().expect("db lock");
            !find_unmerged_archived_chats(&db, &full_db).is_empty()
        };
        if has_unmerged {
            let restore_res = {
                let db = state.db.lock().expect("db lock");
                let mut cache = state.cache.lock().expect("cache lock");
                restore_archived_chats_for_disk(
                    &db,
                    &full_db,
                    "/api/write",
                    &mut cache.reported_unresolved_archive_chats,
                )
            };
            match restore_res {
                Ok(restored) => full_db = restored,
                Err(e) => {
                    let msg = format!(
                        "write aborted: a deactivated character's archive row is unreadable — {e}"
                    );
                    return root_write_failure_response(
                        state,
                        "/api/write:archive-unreadable",
                        &msg,
                        None,
                        "Write aborted: archive row unreadable",
                    );
                }
            }
        }

        let losses = find_stub_flag_loss_chats(&full_db);
        if !losses.is_empty() {
            let sample: Vec<String> = losses
                .iter()
                .take(3)
                .map(|l| {
                    format!(
                        "{}/{}",
                        l.cha_id.as_deref().unwrap_or("?"),
                        l.chat_id
                            .clone()
                            .unwrap_or_else(|| l.chat_index.to_string())
                    )
                })
                .collect();
            let msg = format!(
                "write aborted: {} chat(s) lost _stub flag without upgrade — sample=[{}]",
                losses.len(),
                sample.join(", ")
            );
            return root_write_failure_response(
                state,
                "/api/write:stub-flag-loss",
                &msg,
                None,
                "Write aborted: chat data integrity check failed",
            );
        }

        if let Some(ref prev) = prev_cache {
            let manifest_losses = find_asset_manifest_loss_owners(prev, &incoming_db);
            if !manifest_losses.is_empty() {
                let sample: Vec<String> = manifest_losses
                    .iter()
                    .take(3)
                    .map(|l| format!("{}:{}", l.kind, l.owner_id))
                    .collect();
                let msg = format!(
                    "write aborted: {} owner(s) would lose their asset manifest — sample=[{}]",
                    manifest_losses.len(),
                    sample.join(", ")
                );
                return root_write_failure_response(
                    state,
                    "/api/write:asset-manifest-loss",
                    &msg,
                    None,
                    "Write aborted: asset manifest integrity check failed",
                );
            }
        }

        let legacy_plugin_storage = full_db
            .get_mut("pluginCustomStorage")
            .and_then(Value::as_object_mut)
            .filter(|storage| !storage.is_empty())
            .map(std::mem::take);

        assign_missing_chat_ids(&mut full_db);
        let merged_content = match encode_risu_save_legacy(&full_db, false) {
            Ok(b) => b,
            Err(e) => {
                return root_write_failure_response(
                    state,
                    "/api/write:encode",
                    &e,
                    None,
                    format!("Database merge failed: {e}"),
                );
            }
        };

        let removed_unlisted = find_removed_unlisted_chats(state, prev_cache.as_ref(), &full_db);
        let staged = match stage_root_commit_obligations(state, &full_db, Some(&removed_unlisted)) {
            Ok(s) => s,
            Err(e) => {
                return root_write_failure_response(
                    state,
                    "/api/write:unlisted-snapshots",
                    &e,
                    Some(merged_content.len()),
                    format!("Database merge failed: {e}"),
                );
            }
        };

        let (persisted_view, staged_manifest_ops) = match strip_database_for_client_staged(state, &full_db, true) {
            Ok((v, ops)) => (normalize_json(&v), ops),
            Err(e) => {
                return root_write_failure_response(
                    state,
                    "/api/write:strip",
                    &e,
                    Some(merged_content.len()),
                    format!("Database strip failed: {e}"),
                );
            }
        };
        let persisted_etag = match compute_database_etag_from_object(&persisted_view) {
            Ok(e) => e,
            Err(e) => {
                return root_write_failure_response(
                    state,
                    "/api/write:etag",
                    &e,
                    Some(merged_content.len()),
                    format!("ETag encode failed: {e}"),
                );
            }
        };

        let mut plugin_migration_failed = false;
        let tx_res = {
            let mut db = state.db.lock().expect("db lock");
            db.with_transaction(|tx_db| {
                // An older client sends plugin values together with its root write.
                // Commit them together so a failed write can be retried unchanged.
                let plugin_migration = if let Some(storage) = &legacy_plugin_storage {
                    let (mut backup_time, mut snapshot_stamp, restoring_key, pre_import_key) = {
                        let cache = state.cache.lock().expect("cache lock");
                        (
                            cache.last_backup_time,
                            cache.last_snapshot_stamp,
                            cache.restoring_snapshot_key.clone(),
                            cache.pre_import_snapshot_key.clone(),
                        )
                    };
                    let migration = plugin_storage::migrate_legacy_storage(
                        tx_db,
                        storage,
                        false,
                        Some(|tx_db: &mut KvDb| {
                            create_backup_and_rotate(
                                tx_db,
                                true,
                                &mut backup_time,
                                &mut snapshot_stamp,
                                restoring_key.as_deref(),
                                pre_import_key.as_deref(),
                            )?;
                            Ok(())
                        }),
                    )
                    .inspect_err(|_| {
                        plugin_migration_failed = true;
                    })?;
                    Some((migration.keys, backup_time, snapshot_stamp))
                } else {
                    None
                };
                let updates = crate::asset_manifests::AssetManifestStore::apply_staged_ops_in_tx(
                    tx_db,
                    &staged_manifest_ops,
                )?;
                tx_db.kv_set(key, &merged_content)?;
                sync_unlisted_chat_posts_with_db(tx_db, &staged.next_unlisted)?;
                for body_key in &staged.retired_unlisted_keys {
                    tx_db.kv_del(body_key)?;
                }
                sync_deleted_chat_ids_with_db(tx_db, &staged.next_deleted)?;
                Ok((updates, plugin_migration))
            })
        };
        let (manifest_updates, plugin_migration) = match tx_res {
            Ok(committed) => committed,
            Err(e) => {
                let (source, attempted_size) = if plugin_migration_failed {
                    ("/api/write:plugin-migration", None)
                } else {
                    ("/api/write:kv-set", Some(merged_content.len()))
                };
                return root_write_failure_response(
                    state,
                    source,
                    &e,
                    attempted_size,
                    format!("Database merge failed: {e}"),
                );
            }
        };
        drop(merged_content);
        if !manifest_updates.is_empty() {
            let mut manifests = state.asset_manifests.lock().expect("manifests lock");
            manifests.commit_staged_cache_updates(manifest_updates);
        }
        let (server_hash, diag) = {
            let mut cache = state.cache.lock().expect("cache lock");
            if let Some((keys, backup_time, snapshot_stamp)) = plugin_migration {
                cache.last_backup_time = backup_time;
                cache.last_snapshot_stamp = snapshot_stamp;
                println!("[PluginStorage] Split {keys} key(s) from a full database.bin write into kv");
            }
            cache.unlisted_chat_posts = staged.next_unlisted;
            cache.deleted_chat_ids = staged.next_deleted;
            cache.unlisted_posts_state = crate::state::ObligationLoadState::Loaded;
            cache.deleted_chats_state = crate::state::ObligationLoadState::Loaded;
            init_chat_store_with_cache_with_fallbacks(&mut cache, full_db, Some(&staged.fallback_bodies));
            cache.committed_chat_ids = staged.next_committed;
            cache.committed_chats_loaded = true;
            cache.patch_hash_cache.build(&persisted_view);
            let diag = cache.patch_hash_cache.diagnostics(&persisted_view);
            let h = format!("{:x}", cache.patch_hash_cache.hash(&persisted_view));
            cache.db_cache.insert(db_hex_key(), persisted_view);
            cache.save_timer_gens.remove(&db_hex_key());
            cache.db_etag = Some(persisted_etag.clone());
            (h, diag)
        };
        clear_persist_failure(state);

        // Rotate backup on /api/write: post-commit backup rotation errors are logged
        // as non-fatal warnings so the client always receives the committed ETag.
        {
            let mut db = state.db.lock().expect("db lock");
            let mut cache = state.cache.lock().expect("cache lock");
            let mut bt = cache.last_backup_time;
            let mut st = cache.last_snapshot_stamp;
            let rk = cache.restoring_snapshot_key.clone();
            let pk = cache.pre_import_snapshot_key.clone();
            let rot_res = create_backup_and_rotate(
                &mut db,
                false,
                &mut bt,
                &mut st,
                rk.as_deref(),
                pk.as_deref(),
            );
            cache.last_backup_time = bt;
            cache.last_snapshot_stamp = st;
            if let Err(e) = rot_res {
                eprintln!("[Write] Post-commit backup rotation failed (non-fatal): {e}");
            }
        }

        return (
            StatusCode::OK,
            Json(json!({
                "success": true,
                "etag": persisted_etag,
                "serverHash": server_hash,
                "keyHashes": diag.key_hashes,
                "characterHashes": diag.character_hashes,
                "duplicateCharIds": diag.duplicate_char_ids,
            })),
        )
            .into_response();
    }

    // Generic key write
    let written = {
        let db = state.db.lock().expect("db lock");
        if let Some(expected) = if_match.as_deref().filter(|_| key.starts_with("cache/llm-translate/")) {
            match db.kv_get(key) {
                Ok(value) => {
                    let current = translation_cache_etag(value.as_deref());
                    if expected != current {
                        return (
                            StatusCode::CONFLICT,
                            Json(json!({ "error": "Translation cache entry changed", "code": "KV_ETAG_MISMATCH", "currentEtag": current })),
                        )
                            .into_response();
                    }
                }
                Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
            }
        }
        db.kv_set(key, &file_content)
    };
    if let Err(e) = written {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response();
    }
    {
        let mut cache = state.cache.lock().expect("cache lock");
        cache.save_timer_gens.remove(file_path);
        cache.db_cache.remove(file_path);
    }
    (StatusCode::OK, Json(json!({ "success": true }))).into_response()
}

pub async fn post_remove_inlays_with_draft_check(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let body = match read_json_body(&headers, body).await {
        Ok(body) => body,
        Err((code, err)) => return (code, err).into_response(),
    };
    let Ok(ids) = serde_json::from_value::<Vec<String>>(body["ids"].clone()) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Inlay IDs required" }))).into_response();
    };
    if ids.iter().any(|id| !is_safe_inlay_id(id)) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid inlay ID" }))).into_response();
    }
    let write_guard = match check_active_session(&state, &headers, true, false) {
        Ok(guard) => guard,
        Err((code, err)) => return (code, err).into_response(),
    };
    let handle = tokio::spawn(async move {
        let _guard = write_guard;
        let _q = state.storage_queue.lock().await;
        if state.cache.lock().expect("cache lock").import_in_progress {
            return (StatusCode::CONFLICT, Json(json!({ "error": "Another import is already in progress" }))).into_response();
        }
        let result = (|| -> Result<Value, String> {
            let chat_refs = scan_chat_inlay_references(&state, true)?;
            let mut db = state.db.lock().expect("db lock");
            let mut attached = std::collections::HashSet::new();
            for key in db.kv_list(Some("drafts/"))? {
                if let Some(bytes) = db.kv_get(&key)? {
                    let draft: Value = serde_json::from_slice(&bytes)
                        .map_err(|e| format!("Could not read draft attachments: {e}"))?;
                    if let Some(files) = draft.get("files").and_then(Value::as_array) {
                        attached.extend(files.iter().filter_map(Value::as_str).map(str::to_owned));
                    }
                }
            }
            let mut removed = Vec::new();
            let mut referenced = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for id in ids {
                if !seen.insert(id.clone()) {
                    continue;
                }
                if attached.contains(&id) || chat_refs.counts.contains_key(&id) {
                    referenced.push(id);
                    continue;
                }
                db.with_transaction(|db| {
                    for prefix in ["inlay", "inlay_info", "inlay_thumb", "inlay_meta"] {
                        db.kv_del(&format!("{prefix}/{id}"))?;
                    }
                    Ok(())
                })?;
                delete_inlay_file(&state.inlay_dir, &id);
                if resolve_inlay_file_path(&state.inlay_dir, &id).is_some() {
                    return Err(format!("Could not remove inlay {id}"));
                }
                removed.push(id);
            }
            Ok(json!({ "removed": removed, "referenced": referenced }))
        })();
        match result {
            Ok(value) => Json(value).into_response(),
            Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": error }))).into_response(),
        }
    });
    match handle.await {
        Ok(response) => response,
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": error.to_string() }))).into_response(),
    }
}

pub async fn get_remove(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let write_guard = match check_active_session(&state, &headers, true, false) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    if state.cache.lock().expect("cache lock").import_in_progress {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "Another import is already in progress" })),
        )
            .into_response();
    }
    let Some(file_path) = normalize_file_path_header(&headers).filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "File path required" })),
        )
            .into_response();
    };
    if !is_hex_str(&file_path) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invaild Path" })),
        )
            .into_response();
    }
    let key = match decode_hex_key(&file_path) {
        Ok(k) => k,
        Err((c, e)) => return (c, e).into_response(),
    };

    let state_task = Arc::clone(&state);
    let handle = tokio::spawn(async move {
        let _guard = write_guard;
        let _q = state_task.storage_queue.lock().await;
        if state_task.cache.lock().expect("cache lock").import_in_progress {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "Another import is already in progress" })),
            )
                .into_response();
        }
        if key.starts_with("assets/") || key.starts_with("remotes/") {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "asset removal must go through server-side cleanup" })),
            )
                .into_response();
        }
        if key == DB_BLOB_KEY {
            let res = {
                let mut db = state_task.db.lock().expect("db lock");
                db.with_transaction(|tx_db| {
                    tx_db.kv_del(DB_BLOB_KEY)?;
                    tx_db.kv_del(UNLISTED_CHAT_POSTS_KEY)?;
                    tx_db.kv_del_prefix(UNLISTED_CHAT_BODY_PREFIX)?;
                    tx_db.kv_del(DELETED_CHAT_IDS_KEY)?;
                    Ok(())
                })
            };
            return match res {
                Ok(()) => {
                    invalidate_db_cache(&state_task);
                    (StatusCode::OK, Json(json!({ "success": true }))).into_response()
                }
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response(),
            };
        }
        {
            let mut cache = state_task.cache.lock().expect("cache lock");
            cache.save_timer_gens.remove(&file_path);
            cache.db_cache.remove(&file_path);
        }
        if let Some(id) = key.strip_prefix("inlay/") {
            delete_inlay_file(&state_task.inlay_dir, id);
            let db = state_task.db.lock().expect("db lock");
            let _ = db.kv_del(&key);
            let _ = db.kv_del(&format!("inlay_thumb/{id}"));
            let _ = db.kv_del(&format!("inlay_info/{id}"));
            return (StatusCode::OK, Json(json!({ "success": true }))).into_response();
        }
        if let Some(id) = key.strip_prefix("inlay_info/") {
            if let Ok(sp) = get_inlay_sidecar_path(&state_task.inlay_dir, id) {
                let _ = fs::remove_file(sp);
            }
        }
        if is_snapshot_key(&key) {
            let mut db = state_task.db.lock().expect("db lock");
            return match delete_snapshot(&mut db, &key) {
                Ok(()) => (StatusCode::OK, Json(json!({ "success": true }))).into_response(),
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response(),
            };
        }
        match state_task.db.lock().expect("db lock").kv_del(&key) {
            Ok(()) => (StatusCode::OK, Json(json!({ "success": true }))).into_response(),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response(),
        }
    });

    match handle.await {
        Ok(resp) => resp,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub async fn get_list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let key_prefix = header_str(&headers, "key-prefix").unwrap_or("");
    let res: Result<Vec<String>, String> = if key_prefix == "inlay/" {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for id in list_inlay_file_ids(&state.inlay_dir) {
            let k = format!("inlay/{id}");
            if seen.insert(k.clone()) {
                out.push(k);
            }
        }
        let kv_keys = state.db.lock().expect("db lock").kv_list(Some("inlay/"));
        match kv_keys {
            Ok(list) => {
                for k in list {
                    if seen.insert(k.clone()) {
                        out.push(k);
                    }
                }
                Ok(out)
            }
            Err(e) => Err(e),
        }
    } else {
        let p = if key_prefix.is_empty() {
            None
        } else {
            Some(key_prefix)
        };
        state.db.lock().expect("db lock").kv_list(p)
    };

    match res {
        Ok(content) => (
            StatusCode::OK,
            Json(json!({ "success": true, "content": content })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response(),
    }
}

pub async fn post_patch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let body_json = match read_json_body(&headers, body).await {
        Ok(v) => v,
        Err((c, e)) => return (c, e).into_response(),
    };

    if !state.enable_patch_sync {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Patch sync is not enabled" })),
        )
            .into_response();
    }
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let write_guard = match check_active_session(&state, &headers, true, false) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    if state.cache.lock().expect("cache lock").import_in_progress {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "Another import is already in progress" })),
        )
            .into_response();
    }

    let file_path = normalize_file_path_header(&headers).unwrap_or_default();
    let patch_arr = body_json
        .get("patch")
        .and_then(|v| v.as_array())
        .cloned();
    let expected_hash = body_json
        .get("expectedHash")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    if file_path.is_empty() || patch_arr.is_none() || expected_hash.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "File path, patch, and expected hash required" })),
        )
            .into_response();
    }
    if !is_hex_str(&file_path) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invaild Path" })),
        )
            .into_response();
    }
    let decoded_key = match decode_hex_key(&file_path) {
        Ok(k) => k,
        Err((c, e)) => return (c, e).into_response(),
    };

    let patch = patch_arr.unwrap();
    let expected_hash = expected_hash.unwrap();
    let started = Instant::now();

    let state_task = Arc::clone(&state);
    let handle = tokio::spawn(async move {
        let _guard = write_guard;
        let _q = state_task.storage_queue.lock().await;
        if state_task.cache.lock().expect("cache lock").import_in_progress {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "Another import is already in progress" })),
            )
                .into_response();
        }
        let queue_ms = started.elapsed().as_millis() as u64;
        execute_post_patch(
            &state_task,
            &file_path,
            &decoded_key,
            patch,
            &expected_hash,
            started,
            queue_ms,
        )
        .await
    });

    match handle.await {
        Ok(resp) => resp,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Patch task failed: {e}") })),
        )
            .into_response(),
    }
}

async fn execute_post_patch(
    state: &Arc<AppState>,
    file_path: &str,
    decoded_key: &str,
    mut patch: Vec<Value>,
    expected_hash: &str,
    started: Instant,
    queue_ms: u64,
) -> Response {
    let mut stage_at = Instant::now();
    let mut lap = || -> u64 {
        let now = Instant::now();
        let ms = now.duration_since(stage_at).as_millis() as u64;
        stage_at = now;
        ms
    };

    let is_main_db = decoded_key == DB_BLOB_KEY;

    let has_cached = state
        .cache
        .lock()
        .expect("cache lock")
        .db_cache
        .contains_key(file_path);
    if !has_cached {
        if is_main_db {
            match load_db_cache_if_missing(state, false).await {
                Ok(true) => {}
                Ok(false) => {
                    state
                        .cache
                        .lock()
                        .expect("cache lock")
                        .db_cache
                        .insert(file_path.to_string(), json!({}));
                }
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": format!("Patch load failed: {e}") })),
                    )
                        .into_response();
                }
            }
        } else {
            let raw_opt = match state.db.lock().expect("db lock").kv_get(decoded_key) {
                Ok(v) => v,
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": format!("Patch load failed: {e}") })),
                    )
                        .into_response();
                }
            };
            let decoded = match raw_opt {
                Some(raw) => match decode_risu_save(&raw) {
                    Ok(v) => normalize_json(&v),
                    Err(e) => {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "error": format!("Patch decode failed: {e}") })),
                        )
                            .into_response();
                    }
                },
                None => json!({}),
            };
            state
                .cache
                .lock()
                .expect("cache lock")
                .db_cache
                .insert(file_path.to_string(), decoded);
        }
    }

    if is_main_db {
        let violations = find_chat_internal_field_ops(&patch);
        if !violations.is_empty() {
            let current_etag = refresh_cached_db_etag(state, file_path);
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "Patch rejected: chat-internal field ops not allowed for lazy-loaded chats",
                    "code": "CHAT_GUARD_REJECTED",
                    "chatGuardRejected": true,
                    "currentEtag": current_etag,
                })),
            )
                .into_response();
        }
    }

    let mut plugin_kv_ops = Vec::new();
    if is_main_db {
        let partition = partition_plugin_storage_ops(&patch);
        if !partition.rejected.is_empty() {
            let current_etag = refresh_cached_db_etag(state, file_path);
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "Patch rejected: unsupported op on pluginCustomStorage",
                    "code": "PLUGIN_STORAGE_OPS_REJECTED",
                    "currentEtag": current_etag,
                })),
            )
                .into_response();
        }
        plugin_kv_ops = partition.kv_ops;
        patch = partition.rest;
    }

    lap();
    let (server_hash, prev_doc) = {
        let mut cache = state.cache.lock().expect("cache lock");
        let doc = cache.db_cache.get(file_path).cloned().unwrap_or(json!({}));
        let h = if is_main_db {
            format!("{:x}", cache.patch_hash_cache.hash(&doc))
        } else {
            calculate_hash_hex(&doc)
        };
        (h, doc)
    };
    let hash_ms = lap();

    if expected_hash != server_hash {
        let mut current_etag = None;
        let mut diag: Option<HashDiagnostics> = None;
        if is_main_db {
            current_etag = refresh_cached_db_etag(state, file_path);
            let mut cache = state.cache.lock().expect("cache lock");
            diag = Some(cache.patch_hash_cache.diagnostics(&prev_doc));
        }
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "Hash mismatch - data out of sync",
                "code": "HASH_MISMATCH",
                "currentEtag": current_etag,
                "serverHash": server_hash,
                "keyHashes": diag.as_ref().map(|d| &d.key_hashes),
                "characterHashes": diag.as_ref().map(|d| &d.character_hashes),
                "duplicateCharIds": diag.as_ref().map(|d| &d.duplicate_char_ids),
            })),
        )
            .into_response();
    }

    if patch.is_empty() {
        if let Err(e) = apply_plugin_kv_ops(state, &plugin_kv_ops) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Patch application failed: {e}") })),
            )
                .into_response();
        }
        let etag = if !plugin_kv_ops.is_empty() && is_main_db {
            refresh_cached_db_etag(state, file_path)
        } else if is_main_db {
            state.cache.lock().expect("cache lock").db_etag.clone()
        } else {
            None
        };
        let mut resp = Map::new();
        resp.insert("success".to_string(), Value::Bool(true));
        resp.insert(
            "appliedOperations".to_string(),
            Value::Number((plugin_kv_ops.len() as u64).into()),
        );
        if let Some(et) = etag {
            resp.insert("etag".to_string(), Value::String(et));
        }
        if let Some(w) = current_persist_warning(state) {
            resp.insert(
                "persistWarning".to_string(),
                serde_json::to_value(w).unwrap_or(Value::Null),
            );
        }
        return (StatusCode::OK, Json(Value::Object(resp))).into_response();
    }

    let (next, applied_len) = match apply_patch(&prev_doc, &patch) {
        Ok(res) => res,
        Err(e) => {
            eprintln!("[Patch] Error applying patch to {decoded_key}: {e}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Patch application failed: {e}") })),
            )
                .into_response();
        }
    };

    let valid_root = if is_main_db {
        next.is_object()
    } else {
        next.is_object() || next.is_array()
    };
    if !valid_root {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Patch must leave the document as an object" })),
        )
            .into_response();
    }

    if is_main_db {
        let manifest_losses = find_asset_manifest_loss_owners(&prev_doc, &next);
        if !manifest_losses.is_empty() {
            let current_etag = refresh_cached_db_etag(state, file_path);
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "Patch rejected: owner would lose its asset manifest without an inline asset list",
                    "code": "ASSET_MANIFEST_GUARD_REJECTED",
                    "assetManifestGuardRejected": true,
                    "currentEtag": current_etag,
                })),
            )
                .into_response();
        }

        if patch_touches_character_lists(Some(&patch)) {
            let stored_cha_ids: Option<HashSet<String>> = {
                let cache = state.cache.lock().expect("cache lock");
                cache
                    .full_chat_store
                    .as_ref()
                    .map(|s| s.keys().cloned().collect())
            };
            let conflict = {
                let db = state.db.lock().expect("db lock");
                find_archive_conflicts(
                    &db,
                    Some(&prev_doc),
                    &next,
                    Some(&patch),
                    stored_cha_ids.as_ref(),
                )
            };
            match conflict {
                Ok(Some(msg)) => {
                    let current_etag = refresh_cached_db_etag(state, file_path);
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({
                            "error": format!("Patch rejected: {msg}"),
                            "code": "ARCHIVE_GUARD_REJECTED",
                            "currentEtag": current_etag,
                        })),
                    )
                        .into_response();
                }
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": format!("Patch application failed: {e}") })),
                    )
                        .into_response();
                }
                Ok(None) => {}
            }
        }
    }

    if let Err(e) = apply_plugin_kv_ops(state, &plugin_kv_ops) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Patch application failed: {e}") })),
        )
            .into_response();
    }

    let mut persisted_removal = false;
    if is_main_db {
        let removed_unlisted = find_removed_unlisted_chats(state, Some(&prev_doc), &next);
        if !removed_unlisted.is_empty() {
            // Retire pending bodies in the same transaction as the root deletion.
            if let Err(e) = write_pending_db(state, "patch", Some((&next, &removed_unlisted))).await {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("Patch persist failed: {e}") })),
                )
                    .into_response();
            }
            persisted_removal = true;
        }
    }

    {
        let mut cache = state.cache.lock().expect("cache lock");
        if is_main_db {
            cache.patch_hash_cache.update(&next, &patch);
        }
        cache.db_cache.insert(file_path.to_string(), next);
    }

    if is_main_db {
        if !persisted_removal {
            schedule_database_persist(state, "patch".to_string(), SAVE_INTERVAL_MS);
        }
    } else {
        schedule_generic_key_persist(
            state,
            file_path.to_string(),
            decoded_key.to_string(),
            SAVE_INTERVAL_MS,
        );
    }

    let apply_ms = lap();
    let etag = if is_main_db {
        refresh_cached_db_etag(state, file_path)
    } else {
        None
    };
    let etag_ms = lap();
    let total_ms = started.elapsed().as_millis() as u64;
    let last_persist_ms = state.cache.lock().expect("cache lock").last_db_persist_ms;

    let mut timings = json!({
        "queueMs": queue_ms,
        "hashMs": hash_ms,
        "applyMs": apply_ms,
        "etagMs": etag_ms,
        "totalMs": total_ms,
    });
    if let Some(lp) = last_persist_ms {
        timings["lastPersistMs"] = Value::Number(lp.into());
    }

    let mut resp = Map::new();
    resp.insert("success".to_string(), Value::Bool(true));
    resp.insert(
        "appliedOperations".to_string(),
        Value::Number(((applied_len + plugin_kv_ops.len()) as u64).into()),
    );
    if let Some(et) = etag {
        resp.insert("etag".to_string(), Value::String(et));
    }
    resp.insert("timings".to_string(), timings);
    if let Some(w) = current_persist_warning(state) {
        resp.insert(
            "persistWarning".to_string(),
            serde_json::to_value(w).unwrap_or(Value::Null),
        );
    }

    (StatusCode::OK, Json(Value::Object(resp))).into_response()
}

fn refresh_cached_db_etag(state: &AppState, file_path: &str) -> Option<String> {
    let doc_opt = state
        .cache
        .lock()
        .expect("cache lock")
        .db_cache
        .get(file_path)
        .cloned();
    let doc = doc_opt?;
    let encoded = encode_risu_save_legacy(&doc, false).ok()?;
    let etag = compute_buffer_etag(&encoded);
    state.cache.lock().expect("cache lock").db_etag = Some(etag.clone());
    Some(etag)
}

fn apply_plugin_kv_ops(
    state: &AppState,
    ops: &[crate::patch::PluginKvOp],
) -> Result<(), String> {
    if ops.is_empty() {
        return Ok(());
    }
    let db = state.db.lock().expect("db lock");
    for kv_op in ops {
        let res = if kv_op.op == "remove" {
            plugin_storage::remove(&db, &kv_op.key)
        } else {
            let val = kv_op.value.as_ref().unwrap_or(&Value::Null);
            plugin_storage::set(&db, &kv_op.key, val)
        };
        if let Err(e) = res {
            drop(db);
            eprintln!("[Patch] Plugin-storage op failed after DB patch: {e}");
            record_persist_failure(state, &e, None, "patch:plugin-storage");
            return Err(e);
        }
    }
    Ok(())
}

pub async fn post_db_flush(State(state): State<Arc<AppState>>) -> Response {
    if state.cache.lock().expect("cache lock").import_in_progress {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "Another import is already in progress" })),
        )
            .into_response();
    }
    let _q = state.storage_queue.lock().await;
    if state.cache.lock().expect("cache lock").import_in_progress {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "Another import is already in progress" })),
        )
            .into_response();
    }
    if let Err(e) = flush_pending_db(&state, "flush").await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response();
    }
    let cache = state.cache.lock().expect("cache lock");
    if let Some(failure) = &cache.root_persist_failure {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": failure.message })),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        Json(json!({ "success": true, "etag": cache.db_etag })),
    )
        .into_response()
}

pub async fn get_asset_by_hex_key(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(hex_key): AxumPath<String>,
) -> Response {
    if !is_hex_str(&hex_key) {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CACHE_CONTROL, "no-store")],
            Body::empty(),
        )
            .into_response();
    }
    let key = match decode_hex_key(&hex_key) {
        Ok(k) => k,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                [(header::CACHE_CONTROL, "no-store")],
                Body::empty(),
            )
                .into_response();
        }
    };
    if !ALLOWED_ASSET_KEY_PREFIXES
        .iter()
        .any(|p| key.starts_with(p))
    {
        return (
            StatusCode::FORBIDDEN,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({ "error": "Forbidden asset key" })),
        )
            .into_response();
    }

    if let Some(id) = key.strip_prefix("inlay/") {
        if let Some(file) = read_inlay_file(&state.inlay_dir, id) {
            let etag = format!("\"{}\"", file.mtime_ms);
            if header_str(&headers, "if-none-match") == Some(etag.as_str()) {
                return (
                    StatusCode::NOT_MODIFIED,
                    [
                        (header::CACHE_CONTROL, "private, max-age=31536000, immutable"),
                        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                    ],
                    Body::empty(),
                )
                    .into_response();
            }
            let mime = safe_asset_mime(file.mime);
            let mut rh = HeaderMap::new();
            if let Ok(hv) = HeaderValue::from_str(&mime) {
                rh.insert(header::CONTENT_TYPE, hv);
            }
            rh.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=31536000, immutable"),
            );
            rh.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            rh.insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("default-src 'none'; sandbox"),
            );
            if let Ok(hv) = HeaderValue::from_str(&etag) {
                rh.insert(header::ETAG, hv);
            }
            return (StatusCode::OK, rh, Body::from(file.buffer)).into_response();
        }
        return (
            StatusCode::NOT_FOUND,
            [(header::CACHE_CONTROL, "no-store")],
            Body::empty(),
        )
            .into_response();
    }

    if let Some(id) = key.strip_prefix("inlay_thumb/") {
        let Some(sidecar) = read_inlay_sidecar(&state.inlay_dir, id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if sidecar.kind != "image" || !THUMB_IMAGE_EXTS.contains(&sidecar.ext.as_str()) {
            return StatusCode::NOT_FOUND.into_response();
        }
        let Some(file_path) = resolve_inlay_file_path(&state.inlay_dir, id) else {
            return (
                StatusCode::NOT_FOUND,
                [(header::CACHE_CONTROL, "no-store")],
                Body::empty(),
            )
                .into_response();
        };
        let Ok(meta) = fs::metadata(&file_path) else {
            return (
                StatusCode::NOT_FOUND,
                [(header::CACHE_CONTROL, "no-store")],
                Body::empty(),
            )
                .into_response();
        };
        let etag = format!("\"thumb-{}\"", crate::inlays::mtime_ms(&meta));
        if header_str(&headers, "if-none-match") == Some(etag.as_str()) {
            return (
                StatusCode::NOT_MODIFIED,
                [
                    (header::CACHE_CONTROL, "private, max-age=31536000, immutable"),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                ],
                Body::empty(),
            )
                .into_response();
        }
        match get_or_build_inlay_thumbnail(
            &state,
            id,
            file_path,
            inlay_source_version(&meta),
        )
        .await
        {
            Ok(thumb_bytes) => {
                let mut rh = HeaderMap::new();
                rh.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/webp"));
                rh.insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("private, max-age=31536000, immutable"),
                );
                rh.insert(
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                );
                rh.insert(
                    header::CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static("default-src 'none'; sandbox"),
                );
                if let Ok(hv) = HeaderValue::from_str(&etag) {
                    rh.insert(header::ETAG, hv);
                }
                return (StatusCode::OK, rh, Body::from(thumb_bytes)).into_response();
            }
            Err(e) => {
                eprintln!("[Thumb] Failed to generate thumbnail for {id}: {e}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
    }

    let (updated_at, data_opt) = {
        let db = state.db.lock().expect("db lock");
        let upd = match db.kv_get_updated_at(&key) {
            Ok(Some(u)) => u,
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    [(header::CACHE_CONTROL, "no-store")],
                    Body::empty(),
                )
                    .into_response();
            }
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
        let etag_check = format!("\"{upd}\"");
        if header_str(&headers, "if-none-match") == Some(etag_check.as_str()) {
            return (
                StatusCode::NOT_MODIFIED,
                [
                    (header::CACHE_CONTROL, "private, max-age=31536000, immutable"),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                ],
                Body::empty(),
            )
                .into_response();
        }
        let d = match db.kv_get(&key) {
            Ok(d) => d,
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
        (upd, d)
    };

    let Some(raw_data) = data_opt else {
        return (
            StatusCode::NOT_FOUND,
            [(header::CACHE_CONTROL, "no-store")],
            Body::empty(),
        )
            .into_response();
    };
    let etag = format!("\"{updated_at}\"");
    let (binary, ct) = resolve_asset_payload(&key, &raw_data);
    let safe_ct = safe_asset_mime(&ct);
    let mut rh = HeaderMap::new();
    if let Ok(hv) = HeaderValue::from_str(&safe_ct) {
        rh.insert(header::CONTENT_TYPE, hv);
    }
    rh.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    rh.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    rh.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    if let Ok(hv) = HeaderValue::from_str(&etag) {
        rh.insert(header::ETAG, hv);
    }
    (StatusCode::OK, rh, Body::from(binary)).into_response()
}

pub async fn get_plugin_storage_index(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let res = {
        let db = state.db.lock().expect("db lock");
        let entries = plugin_storage::list(&db);
        let migrated = plugin_storage::is_migrated(&db);
        entries.and_then(|e| migrated.map(|m| (e, m)))
    };
    match res {
        Ok((entries, migrated)) => (
            StatusCode::OK,
            Json(json!({ "entries": entries, "migrated": migrated })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response(),
    }
}

pub async fn get_plugin_storage_all(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let entries = {
        let db = state.db.lock().expect("db lock");
        plugin_storage::entries_raw(&db)
    };
    let rows = match entries {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
    };

    let mut out = String::new();
    for entry in rows {
        if let Ok(line) = serde_json::to_string(&[entry.key, entry.text]) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    let mut resp = (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")],
        Body::from(out),
    )
        .into_response();
    resp.extensions_mut().insert(crate::router::CompressNdjson);
    resp
}

struct InlayCompressFlagGuard {
    state: Arc<AppState>,
}

impl Drop for InlayCompressFlagGuard {
    fn drop(&mut self) {
        self.state
            .cache
            .lock()
            .expect("cache lock")
            .inlay_compress_in_progress = false;
    }
}

pub async fn post_inlays_compress(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let write_guard = match check_active_session(&state, &headers, true, false) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };

    {
        let mut cache = state.cache.lock().expect("cache lock");
        if cache.inlay_compress_in_progress || cache.import_in_progress {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "Inlay compression or import is already in progress" })),
            )
                .into_response();
        }
        cache.inlay_compress_in_progress = true;
    }
    let compress_guard = InlayCompressFlagGuard {
        state: Arc::clone(&state),
    };

    let raw_bytes = match read_body_bytes(&headers, body, JSON_TEXT_LIMIT_BYTES).await {
        Ok(b) => b,
        Err((c, e)) => return (c, e).into_response(),
    };
    let quality = if raw_bytes.is_empty() {
        85u8
    } else {
        serde_json::from_slice::<Value>(&raw_bytes)
            .ok()
            .and_then(|v| v.get("quality").and_then(|q| q.as_f64()))
            .filter(|q| q.is_finite())
            .map(|q| q.round().clamp(1.0, 100.0) as u8)
            .unwrap_or(85)
    };
    let _ = quality;

    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    let state_task = Arc::clone(&state);
    tokio::spawn(async move {
        let _wg = write_guard;
        let _cg = compress_guard;
        let files = list_inlay_files(&state_task.inlay_dir);
        let mut image_files = Vec::new();
        for entry in files {
            if !COMPRESS_IMAGE_EXTS.contains(&entry.ext.as_str()) {
                continue;
            }
            if let Some(sc) = read_inlay_sidecar(&state_task.inlay_dir, &entry.id) {
                if sc.kind != "image" {
                    continue;
                }
            }
            image_files.push(entry);
        }

        let total = image_files.len();
        let mut compressed = 0usize;
        let mut skipped = 0usize;
        let mut total_saved = 0usize;

        for (i, entry) in image_files.into_iter().enumerate() {
            if tx.is_closed() {
                break;
            }
            match fs::read(&entry.file_path) {
                Ok(original) => {
                    let orig_len = original.len();
                    let webp_res = tokio::task::spawn_blocking(move || encode_image_webp(&original))
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r);
                    match webp_res {
                        Ok(webp_buf) if webp_buf.len() < orig_len => {
                            let existing_sc = read_inlay_sidecar(&state_task.inlay_dir, &entry.id);
                            let mut info_obj = existing_sc
                                .and_then(|sc| serde_json::to_value(sc).ok())
                                .and_then(|v| v.as_object().cloned())
                                .unwrap_or_default();
                            info_obj.insert("ext".to_string(), Value::String("webp".to_string()));
                            if let Err(e) = write_inlay_file(
                                &state_task.inlay_dir,
                                &entry.id,
                                "webp",
                                &webp_buf,
                                Some(&Value::Object(info_obj)),
                            ) {
                                eprintln!("[Inlays] Compress write failed {}: {e}", entry.id);
                                skipped += 1;
                            } else {
                                let _ = state_task
                                    .db
                                    .lock()
                                    .expect("db lock")
                                    .kv_del(&format!("inlay_thumb/{}", entry.id));
                                total_saved += orig_len - webp_buf.len();
                                compressed += 1;
                            }
                        }
                        Ok(_) => {
                            skipped += 1;
                        }
                        Err(e) => {
                            eprintln!("[Inlays] Compress skipped {}: {e}", entry.id);
                            skipped += 1;
                        }
                    }
                }
                Err(e) => {
                    eprintln!("[Inlays] Compress read skipped {}: {e}", entry.id);
                    skipped += 1;
                }
            }

            let evt = json!({
                "type": "progress",
                "current": i + 1,
                "total": total,
                "compressed": compressed,
                "skipped": skipped,
                "totalSaved": total_saved,
            });
            let _ = tx.send(Ok(Bytes::from(format!("data: {evt}\n\n")))).await;
        }

        if !tx.is_closed() {
            let done = json!({
                "type": "done",
                "total": total,
                "compressed": compressed,
                "skipped": skipped,
                "totalSaved": total_saved,
            });
            let _ = tx.send(Ok(Bytes::from(format!("data: {done}\n\n")))).await;
        }
    });

    let body_stream = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let mut resp = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-cache"),
            (header::CONNECTION, "keep-alive"),
        ],
        Body::from_stream(body_stream),
    )
        .into_response();
    resp.extensions_mut().insert(crate::router::SkipCompression);
    resp
}
