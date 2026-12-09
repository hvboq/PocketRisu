use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use base64::engine::DecodePaddingMode;
use base64::{alphabet, Engine};
use serde_json::{json, Value};

use crate::asset_manifests::{
    asset_manifest_summary, locate_asset_manifest_owner,
    replace_cached_asset_manifest_descriptor, ManifestError,
};
use crate::auth::{check_active_session, check_auth, header_str};
use crate::chat_store::{
    compute_buffer_etag, db_hex_key, load_db_cache_if_missing, schedule_database_persist,
    SAVE_INTERVAL_MS,
};
use crate::db::DB_BLOB_KEY;
use crate::http_utils::read_json_body;
use crate::inlays::read_inlay_info_payload;
use crate::risu_save::encode_risu_save_legacy;
use crate::state::AppState;

const LENIENT_BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

const BULK_BATCH: usize = 50;
const BULK_READ_MAX_KEYS: usize = 2000;
const BULK_READ_MAX_BYTES: usize = 256 * 1024 * 1024;
const BULK_WRITE_RESERVED_PREFIXES: &[&str] = &[
    "inlay/",
    "inlay_info/",
    "inlay_thumb/",
    "config/",
    "plugin-storage-snapshot/",
    "plugin-storage-blob/",
];

pub async fn get_asset_manifests_stats(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let stats_res = {
        let db = state.db.lock().expect("db lock");
        let manifests = state.asset_manifests.lock().expect("manifests lock");
        match (manifests.stats(db.conn()), manifests.list_migration_state(db.conn())) {
            (Ok(s), Ok(m)) => Ok((s, m)),
            (Err(e), _) | (_, Err(e)) => Err(e),
        }
    };
    let (stats_val, migration) = match stats_res {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
    };
    let runtime = {
        let cache = state.cache.lock().expect("cache lock");
        cache
            .db_cache
            .get(&db_hex_key())
            .map(asset_manifest_summary)
    };
    let mut obj = stats_val.as_object().cloned().unwrap_or_default();
    obj.insert("migration".to_string(), Value::Array(migration));
    obj.insert("runtime".to_string(), runtime.unwrap_or(Value::Null));
    (StatusCode::OK, Json(Value::Object(obj))).into_response()
}

pub async fn get_asset_manifest_owner(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath((kind, owner_id)): AxumPath<(String, String)>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let desc_res = {
        let db = state.db.lock().expect("db lock");
        let manifests = state.asset_manifests.lock().expect("manifests lock");
        manifests.get_live_descriptor(db.conn(), &kind, &owner_id)
    };
    match desc_res {
        Ok(Some(mut desc)) => {
            desc.owner_kind = Some(kind);
            desc.owner_id = Some(owner_id);
            (StatusCode::OK, Json(desc.to_json())).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Asset manifest owner not found" })),
        )
            .into_response(),
        Err(ManifestError::Validation(msg)) => {
            (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub async fn get_asset_manifest_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(manifest_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let offset = query
        .get("offset")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite())
        .map(|n| n.trunc() as i64);
    let limit = query
        .get("limit")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite())
        .map(|n| n.trunc() as i64);
    let search = query.get("search").map(|s| s.as_str());

    let page_res = {
        let db = state.db.lock().expect("db lock");
        let mut manifests = state.asset_manifests.lock().expect("manifests lock");
        manifests.get_page(db.conn(), &manifest_id, offset, limit, search)
    };
    match page_res {
        Ok(Some(page)) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "private, max-age=31536000, immutable")],
            Json(page),
        )
            .into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({ "error": "Asset manifest not found" })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub async fn post_asset_manifests_resolve(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let body_json = match read_json_body(&headers, body).await {
        Ok(v) => v,
        Err((code, err)) => return (code, err).into_response(),
    };
    let owners = body_json
        .get("owners")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let names: Vec<String> = body_json
        .get("names")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    if owners.len() > 200 || names.len() > 1000 {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": "Too many asset manifest owners or names" })),
        )
            .into_response();
    }
    let max_distance = body_json
        .get("maxDistance")
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite())
        .map(|n| n.trunc().max(0.0) as usize);

    let res = {
        let db = state.db.lock().expect("db lock");
        let mut manifests = state.asset_manifests.lock().expect("manifests lock");
        manifests.resolve_names(db.conn(), &owners, &names, max_distance)
    };
    match res {
        Ok((resolved, fuzzy)) => (
            StatusCode::OK,
            Json(json!({
                "resolved": Value::Object(resolved),
                "fuzzy": fuzzy,
            })),
        )
            .into_response(),
        Err(ManifestError::Validation(msg)) => {
            (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub async fn patch_asset_manifest_owner(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath((kind, owner_id)): AxumPath<(String, String)>,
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

    let expected_manifest_id = body_json
        .get("expectedManifestId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let operations = body_json
        .get("operations")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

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

        match load_db_cache_if_missing(&state_task, true).await {
            Ok(true) => {}
            Ok(false) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "Database not found" })),
                )
                    .into_response();
            }
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response();
            }
        }

        let db_hex = db_hex_key();
        let current_db = match state_task
            .cache
            .lock()
            .expect("cache lock")
            .db_cache
            .get(&db_hex)
            .cloned()
        {
            Some(d) => d,
            None => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "Database not found" })),
                )
                    .into_response();
            }
        };

        if locate_asset_manifest_owner(&current_db, &kind, &owner_id).is_none() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!("Asset manifest owner not found: {kind}/{owner_id}")
                })),
            )
                .into_response();
        }

        let op_res = {
            let mut db = state_task.db.lock().expect("db lock");
            let mut manifests = state_task.asset_manifests.lock().expect("manifests lock");
            manifests.apply_operations(
                &mut db,
                &kind,
                &owner_id,
                expected_manifest_id.as_deref(),
                &operations,
            )
        };

        let mut next_desc = match op_res {
            Ok(d) => d,
            Err(ManifestError::Conflict { message, mut current }) => {
                current.owner_kind = Some(kind);
                current.owner_id = Some(owner_id);
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": message,
                        "current": current.to_json(),
                    })),
                )
                    .into_response();
            }
            Err(ManifestError::Validation(msg)) => {
                return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
            }
            Err(ManifestError::Internal(msg)) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": msg })),
                )
                    .into_response();
            }
        };

        next_desc.owner_kind = Some(kind.clone());
        next_desc.owner_id = Some(owner_id.clone());
        let enriched = next_desc.to_json();

        let (next_db, collection_key) =
            match replace_cached_asset_manifest_descriptor(&current_db, &kind, &owner_id, &enriched)
            {
                Ok(v) => v,
                Err(ManifestError::Validation(msg)) => {
                    return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg })))
                        .into_response();
                }
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": e.to_string() })),
                    )
                        .into_response();
                }
            };

        let next_etag = match encode_risu_save_legacy(&next_db, false) {
            Ok(buf) => compute_buffer_etag(&buf),
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response();
            }
        };

        {
            let mut cache = state_task.cache.lock().expect("cache lock");
            let patch_val = next_db.get(collection_key).cloned().unwrap_or(Value::Null);
            cache.patch_hash_cache.update(
                &next_db,
                &[json!({
                    "op": "replace",
                    "path": format!("/{collection_key}"),
                    "value": patch_val,
                })],
            );
            cache.db_cache.insert(db_hex, next_db);
            cache.db_etag = Some(next_etag);
        }

        schedule_database_persist(&state_task, "asset-manifest".to_string(), SAVE_INTERVAL_MS);
        (StatusCode::OK, Json(enriched)).into_response()
    });

    match handle.await {
        Ok(resp) => resp,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Manifest patch task failed: {e}") })),
        )
            .into_response(),
    }
}

pub async fn post_assets_bulk_read(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let body_json = match read_json_body(&headers, body).await {
        Ok(v) => v,
        Err((code, err)) => return (code, err).into_response(),
    };
    let Some(keys_val) = body_json.as_array() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Body must be a JSON array of keys" })),
        )
            .into_response();
    };
    if keys_val.len() > BULK_READ_MAX_KEYS {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({
                "error": format!("Too many keys requested in bulk-read (max {BULK_READ_MAX_KEYS})")
            })),
        )
            .into_response();
    }

    let accepts_binary = header_str(&headers, "accept")
        .map(|s| s.contains("application/octet-stream"))
        .unwrap_or(false);

    let db = state.db.lock().expect("db lock");
    if accepts_binary {
        let mut entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut total_size: usize = 4;
        for chunk in keys_val.chunks(BULK_BATCH) {
            for k_val in chunk {
                let Some(key) = k_val.as_str().filter(|s| !s.is_empty()) else {
                    continue;
                };
                let mut val: Option<Vec<u8>> = None;
                if let Some(inlay_id) = key.strip_prefix("inlay_info/") {
                    val = read_inlay_info_payload(&db, &state.inlay_dir, inlay_id)
                        .ok()
                        .flatten();
                }
                if val.is_none() {
                    val = match db.kv_get(key) {
                        Ok(v) => v,
                        Err(e) => {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({ "error": e })),
                            )
                                .into_response();
                        }
                    };
                }
                if let Some(val_buf) = val {
                    let key_bytes = key.as_bytes();
                    total_size = total_size
                        .saturating_add(4)
                        .saturating_add(key_bytes.len())
                        .saturating_add(4)
                        .saturating_add(val_buf.len());
                    if total_size > BULK_READ_MAX_BYTES {
                        return (
                            StatusCode::PAYLOAD_TOO_LARGE,
                            Json(json!({ "error": "Bulk-read response exceeds maximum allowed size" })),
                        )
                            .into_response();
                    }
                    entries.push((key_bytes.to_vec(), val_buf));
                }
            }
        }
        drop(db);

        let mut out = Vec::with_capacity(total_size);
        out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for (key_buf, val_buf) in entries {
            out.extend_from_slice(&(key_buf.len() as u32).to_be_bytes());
            out.extend_from_slice(&key_buf);
            out.extend_from_slice(&(val_buf.len() as u32).to_be_bytes());
            out.extend_from_slice(&val_buf);
        }
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/octet-stream")],
            Body::from(out),
        )
            .into_response()
    } else {
        let mut results: Vec<Value> = Vec::new();
        let mut total_size: usize = 2;
        for chunk in keys_val.chunks(BULK_BATCH) {
            for k_val in chunk {
                let Some(key) = k_val.as_str().filter(|s| !s.is_empty()) else {
                    continue;
                };
                let mut val: Option<Vec<u8>> = None;
                if let Some(inlay_id) = key.strip_prefix("inlay_info/") {
                    val = read_inlay_info_payload(&db, &state.inlay_dir, inlay_id)
                        .ok()
                        .flatten();
                }
                if val.is_none() {
                    val = match db.kv_get(key) {
                        Ok(v) => v,
                        Err(e) => {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({ "error": e })),
                            )
                                .into_response();
                        }
                    };
                }
                if let Some(val_buf) = val {
                    let b64_len = val_buf.len().saturating_mul(4).div_ceil(3);
                    total_size = total_size
                        .saturating_add(key.len())
                        .saturating_add(b64_len)
                        .saturating_add(32);
                    if total_size > BULK_READ_MAX_BYTES {
                        return (
                            StatusCode::PAYLOAD_TOO_LARGE,
                            Json(json!({ "error": "Bulk-read response exceeds maximum allowed size" })),
                        )
                            .into_response();
                    }
                    results.push(json!({
                        "key": key,
                        "value": STANDARD.encode(&val_buf),
                    }));
                }
            }
        }
        (StatusCode::OK, Json(Value::Array(results))).into_response()
    }
}

pub async fn post_assets_bulk_write(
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
    let Some(entries_val) = body_json.as_array() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Body must be a JSON array of {key, value}" })),
        )
            .into_response();
    };

    let mut parsed_entries: Vec<(String, Vec<u8>)> = Vec::with_capacity(entries_val.len());
    for entry in entries_val {
        let Some(key) = entry
            .get("key")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Each bulk-write entry requires string key and base64 value" })),
            )
                .into_response();
        };
        let Some(val_b64) = entry.get("value").and_then(|v| v.as_str()) else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Each bulk-write entry requires string key and base64 value" })),
            )
                .into_response();
        };
        if key == DB_BLOB_KEY
            || BULK_WRITE_RESERVED_PREFIXES
                .iter()
                .any(|p| key.starts_with(p))
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("Key cannot be written through bulk-write: {key}") })),
            )
                .into_response();
        }
        let cleaned_b64: String = val_b64
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        let decoded = match LENIENT_BASE64.decode(cleaned_b64.as_bytes()) {
            Ok(bytes) => bytes,
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("Invalid base64 value for key: {key}") })),
                )
                    .into_response();
            }
        };
        parsed_entries.push((key.to_string(), decoded));
    }

    let total_count = parsed_entries.len();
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
        for batch in parsed_entries.chunks(BULK_BATCH) {
            if let Err(e) = db.with_transaction(|tx_db| {
                for (k, v) in batch {
                    tx_db.kv_set(k, v)?;
                }
                Ok(())
            }) {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response();
            }
        }
        (
            StatusCode::OK,
            Json(json!({ "success": true, "count": total_count })),
        )
            .into_response()
    });

    match handle.await {
        Ok(resp) => resp,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Bulk write failed: {e}") })),
        )
            .into_response(),
    }
}
