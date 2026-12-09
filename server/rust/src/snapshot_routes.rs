use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use crate::auth::{check_active_session, check_auth};
use crate::chat_store::{
    compute_database_etag_from_object, decode_database_with_persistent_chat_ids, flush_pending_db,
    init_chat_store_from_disk, invalidate_db_cache, strip_database_for_client,
    DELETED_CHAT_IDS_KEY, REMOTE_MIGRATION_MARKER_KEY, UNLISTED_CHAT_BODY_PREFIX,
    UNLISTED_CHAT_POSTS_KEY,
};
use crate::db::DB_BLOB_KEY;
use crate::http_utils::read_json_body;
use crate::plugin_storage;
use crate::risu_save::{decode_risu_save_with_hooks, normalize_json};
use crate::snapshots::{
    delete_snapshot, get_snapshot_limits, is_snapshot_key, list_snapshot_keys,
    snapshot_plugin_id, snapshot_usage, trim_snapshots_to_limits, DB_BACKUP_PREFIX,
    SNAPSHOT_LIMIT_BYTES_KEY, SNAPSHOT_LIMIT_COUNT_KEY, SNAPSHOT_LIMIT_DEFAULT_BYTES,
    SNAPSHOT_LIMIT_DEFAULT_COUNT, SNAPSHOT_LIMIT_MAX_BYTES, SNAPSHOT_LIMIT_MAX_COUNT,
    SNAPSHOT_LIMIT_MIN_BYTES, SNAPSHOT_LIMIT_MIN_COUNT,
};
use crate::state::AppState;

struct RestoringKeyGuard {
    state: Arc<AppState>,
}

impl Drop for RestoringKeyGuard {
    fn drop(&mut self) {
        self.state
            .cache
            .lock()
            .expect("cache lock")
            .restoring_snapshot_key = None;
    }
}

pub async fn get_snapshots_limits(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let db = state.db.lock().expect("db lock");
    let (max_count, max_bytes) = get_snapshot_limits(&db);
    let usage = match snapshot_usage(&db) {
        Ok(u) => u,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
    };
    (
        StatusCode::OK,
        Json(json!({
            "maxCount": max_count,
            "maxBytes": max_bytes,
            "currentCount": usage.count,
            "currentBytes": usage.bytes,
            "logicalBytes": usage.logical_bytes,
            "bounds": {
                "minCount": SNAPSHOT_LIMIT_MIN_COUNT,
                "maxCount": SNAPSHOT_LIMIT_MAX_COUNT,
                "minBytes": SNAPSHOT_LIMIT_MIN_BYTES,
                "maxBytes": SNAPSHOT_LIMIT_MAX_BYTES,
            },
            "defaults": {
                "count": SNAPSHOT_LIMIT_DEFAULT_COUNT,
                "bytes": SNAPSHOT_LIMIT_DEFAULT_BYTES,
            },
        })),
    )
        .into_response()
}

pub async fn put_snapshots_limits(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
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
    let body_json = match read_json_body(&headers, body).await {
        Ok(v) => v,
        Err((code, err)) => return (code, err).into_response(),
    };
    let raw_count = body_json.get("maxCount").and_then(|v| v.as_f64());
    let raw_bytes = body_json.get("maxBytes").and_then(|v| v.as_f64());
    let Some(rc) = raw_count.filter(|n| {
        n.is_finite()
            && *n >= SNAPSHOT_LIMIT_MIN_COUNT as f64
            && *n <= SNAPSHOT_LIMIT_MAX_COUNT as f64
    }) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("maxCount out of range ({SNAPSHOT_LIMIT_MIN_COUNT}-{SNAPSHOT_LIMIT_MAX_COUNT})")
            })),
        )
            .into_response();
    };
    let Some(rb) = raw_bytes.filter(|n| {
        n.is_finite()
            && *n >= SNAPSHOT_LIMIT_MIN_BYTES as f64
            && *n <= SNAPSHOT_LIMIT_MAX_BYTES as f64
    }) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "maxBytes out of range" })),
        )
            .into_response();
    };
    let max_count = rc.floor() as usize;
    let max_bytes = rb.floor() as usize;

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
        let (rk, pk) = {
            let cache = state_task.cache.lock().expect("cache lock");
            (
                cache.restoring_snapshot_key.clone(),
                cache.pre_import_snapshot_key.clone(),
            )
        };
        let mut db = state_task.db.lock().expect("db lock");
        if let Err(e) = db.kv_set(SNAPSHOT_LIMIT_COUNT_KEY, max_count.to_string().as_bytes()) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        if let Err(e) = db.kv_set(SNAPSHOT_LIMIT_BYTES_KEY, max_bytes.to_string().as_bytes()) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        let (_, removed) =
            match trim_snapshots_to_limits(&mut db, rk.as_deref(), pk.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": e })),
                    )
                        .into_response();
                }
            };
        let usage = match snapshot_usage(&db) {
            Ok(u) => u,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response();
            }
        };
        (
            StatusCode::OK,
            Json(json!({
                "maxCount": max_count,
                "maxBytes": max_bytes,
                "currentCount": usage.count,
                "currentBytes": usage.bytes,
                "logicalBytes": usage.logical_bytes,
                "removed": removed,
            })),
        )
            .into_response()
    });

    match handle.await {
        Ok(r) => r,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Snapshot limits update failed: {e}") })),
        )
            .into_response(),
    }
}

pub async fn get_snapshots(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let db = state.db.lock().expect("db lock");
    let keys = match list_snapshot_keys(&db) {
        Ok(k) => k,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
    };
    let p_sizes = match plugin_storage::snapshot_sizer(&db) {
        Ok(s) => s,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
    };
    let mut list: Vec<(i64, Value)> = Vec::with_capacity(keys.len());
    for key in keys {
        let ts_raw = key[DB_BACKUP_PREFIX.len()..key.len() - 4]
            .parse::<i64>()
            .ok();
        let ts = ts_raw.map(|v| v.saturating_mul(100));
        let pid = snapshot_plugin_id(&key).unwrap_or_default();
        let plugin_logical = plugin_storage::snapshot_usage_for(&db, &p_sizes, &pid)
            .map(|u| u.logical_bytes)
            .unwrap_or(0);
        let size = db.kv_size(&key).ok().flatten().unwrap_or(0) + plugin_logical;
        list.push((
            ts.unwrap_or(0),
            json!({
                "key": key,
                "size": size,
                "timestamp": ts,
            }),
        ));
    }
    list.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let out: Vec<Value> = list.into_iter().map(|(_, v)| v).collect();
    (StatusCode::OK, Json(json!({ "snapshots": out }))).into_response()
}

pub async fn delete_snapshots(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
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
    let key = query.get("key").cloned().unwrap_or_default();
    if !is_snapshot_key(&key) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid snapshot key" })),
        )
            .into_response();
    }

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
        let mut db = state_task.db.lock().expect("db lock");
        if let Err(e) = delete_snapshot(&mut db, &key) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
    });

    match handle.await {
        Ok(r) => r,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Delete snapshot failed: {e}") })),
        )
            .into_response(),
    }
}

pub async fn post_snapshots_restore(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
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
    let body_json = match read_json_body(&headers, body).await {
        Ok(v) => v,
        Err((code, err)) => return (code, err).into_response(),
    };
    let key = body_json
        .get("key")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !is_snapshot_key(&key) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid snapshot key" })),
        )
            .into_response();
    }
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
        let snapshot = state_task.db.lock().expect("db lock").kv_get(&key);
        let raw = match snapshot {
            Ok(Some(raw)) => raw,
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "Snapshot not found" })),
                )
                    .into_response();
            }
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("Could not read snapshot: {e}") })),
                )
                    .into_response();
            }
        };
        // Reject an unreadable root before replacing live data or clearing its plugin rows.
        let validation = tokio::task::spawn_blocking(move || {
            let mut damaged_block = None;
            let mut on_block_error = |name: &str, kind: u8| {
                damaged_block.get_or_insert_with(|| {
                    if name.is_empty() {
                        format!("Unreadable block (type {kind})")
                    } else {
                        format!("Missing or unreadable block {name}")
                    }
                });
            };
            let value = decode_risu_save_with_hooks::<fn(&str, u8) -> Option<Vec<u8>>, _>(
                &raw, None, Some(&mut on_block_error),
            )?;
            if let Some(error) = damaged_block {
                return Err(error);
            }
            value
                .is_object()
                .then_some(())
                .ok_or_else(|| "Decoded database is not an object".to_string())
        })
        .await;
        match validation {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({ "error": format!("Invalid database snapshot: {e}") })),
                )
                    .into_response();
            }
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("Could not validate snapshot: {e}") })),
                )
                    .into_response();
            }
        }
        {
            state_task
                .cache
                .lock()
                .expect("cache lock")
                .restoring_snapshot_key = Some(key.clone());
            let _rk_guard = RestoringKeyGuard {
                state: Arc::clone(&state_task),
            };
            if let Err(e) = flush_pending_db(&state_task, "snapshot-restore").await {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response();
            }
        }

        let pre_import_key = state_task
            .cache
            .lock()
            .expect("cache lock")
            .pre_import_snapshot_key
            .clone();
        {
            let mut db = state_task.db.lock().expect("db lock");
            if db.kv_size(&key).ok().flatten().is_none() {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "Snapshot not found" })),
                )
                    .into_response();
            }
            let pid = match snapshot_plugin_id(&key) {
                Ok(p) => p,
                Err(e) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": e })),
                    )
                        .into_response();
                }
            };
            if let Err(e) = db.with_transaction(|tx_db| {
                tx_db.kv_copy_value(&key, DB_BLOB_KEY)?;
                plugin_storage::restore_from(tx_db, &pid)?;
                tx_db.kv_del(UNLISTED_CHAT_POSTS_KEY)?;
                tx_db.kv_del_prefix(UNLISTED_CHAT_BODY_PREFIX)?;
                tx_db.kv_del(DELETED_CHAT_IDS_KEY)?;
                Ok(())
            }) {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response();
            }
            let _ = trim_snapshots_to_limits(&mut db, None, pre_import_key.as_deref());
        }

        invalidate_db_cache(&state_task);
        state_task.session_lock.revoke_all();
        let raw_opt = {
            let db = state_task.db.lock().expect("db lock");
            let _ = db.kv_del(REMOTE_MIGRATION_MARKER_KEY);
            db.kv_get(DB_BLOB_KEY).ok().flatten()
        };

        if let Some(raw) = raw_opt {
            match decode_database_with_persistent_chat_ids(&state_task, raw, false) {
                Ok(db_obj) => {
                    let full_db = init_chat_store_from_disk(&state_task, db_obj);
                    if let Ok(stripped) = strip_database_for_client(&state_task, &full_db, true) {
                        if let Ok(etag) = compute_database_etag_from_object(&normalize_json(&stripped)) {
                            state_task.cache.lock().expect("cache lock").db_etag = Some(etag);
                        }
                    }
                }
                Err(e) => {
                    eprintln!("[Snapshot restore] post-restore decode failed: {e}");
                }
            }
        }

        (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
    });

    match handle.await {
        Ok(r) => r,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Snapshot restore failed: {e}") })),
        )
            .into_response(),
    }
}
