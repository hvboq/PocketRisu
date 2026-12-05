use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use crate::auth::{check_active_session, check_auth, header_str};
use crate::chat_fingerprint::{message_fingerprints, prefix_fingerprint};
use crate::chat_store::{ensure_chat_store, record_chat_post_in_cache, schedule_database_persist, SAVE_INTERVAL_MS};
use crate::cold_storage::restore_cold_storage_chat;
use crate::db::DB_BLOB_KEY;
use crate::http_utils::{read_body_bytes, JSON_TEXT_LIMIT_BYTES, RAW_BINARY_LIMIT_BYTES};
use crate::risu_save::{decode_risu_save, encode_risu_save_legacy, normalize_json};
use crate::state::AppState;

fn read_chat_delta_base(headers: &HeaderMap) -> Option<(usize, String)> {
    let count_str = header_str(headers, "x-chat-base-count")?;
    let fp = header_str(headers, "x-chat-base-fp")?;
    if fp.is_empty() {
        return None;
    }
    let count = count_str.trim().parse::<usize>().ok()?;
    if count < 1 {
        return None;
    }
    Some((count, fp.to_string()))
}

fn chat_prefix_matches(chat: &Value, base_count: usize, base_fp: &str) -> bool {
    let Some(messages) = chat.get("message").and_then(|v| v.as_array()) else {
        return false;
    };
    if base_count > messages.len() {
        return false;
    }
    let fps = message_fingerprints(&messages[..base_count]);
    prefix_fingerprint(&fps, base_count) == base_fp
}

fn send_chat_content(headers: &HeaderMap, chat: &Value) -> Response {
    let mut rh = HeaderMap::new();
    rh.insert(
        header::VARY,
        HeaderValue::from_static("x-chat-base-count, x-chat-base-fp"),
    );
    rh.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );

    if let Some((count, ref fp)) = read_chat_delta_base(headers) {
        if chat_prefix_matches(chat, count, fp) {
            if let Ok(hv) = HeaderValue::from_str(&count.to_string()) {
                rh.insert(HeaderName::from_static("x-chat-delta-base"), hv);
            }
            if let Some(obj) = chat.as_object() {
                let mut sliced_chat = obj.clone();
                if let Some(msgs) = obj.get("message").and_then(|v| v.as_array()) {
                    sliced_chat.insert(
                        "message".to_string(),
                        Value::Array(msgs[count..].to_vec()),
                    );
                }
                if let Ok(encoded) = encode_risu_save_legacy(&Value::Object(sliced_chat), false) {
                    return (StatusCode::OK, rh, Body::from(encoded)).into_response();
                }
            }
        }
    }

    match encode_risu_save_legacy(chat, false) {
        Ok(encoded) => (StatusCode::OK, rh, Body::from(encoded)).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response(),
    }
}

pub async fn get_chat_content(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath((cha_id, chat_index_str)): AxumPath<(String, String)>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let chat_index = chat_index_str.parse::<usize>().ok();
    let expected_chat_id = header_str(&headers, "x-chat-id").map(|s| s.to_string());

    if let Err(e) = ensure_chat_store(&state) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response();
    }

    if let Some(ref exp_id) = expected_chat_id {
        let fast_chat = state
            .cache
            .lock()
            .expect("cache lock")
            .full_chat_store
            .as_ref()
            .and_then(|s| s.get(&cha_id))
            .and_then(|m| m.get(exp_id))
            .cloned();
        if let Some(mut chat) = fast_chat {
            let restored_ok = {
                let db = state.db.lock().expect("db lock");
                restore_cold_storage_chat(&db, &mut chat)
            };
            if !restored_ok {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "Cold storage restore failed" })),
                )
                    .into_response();
            }
            return send_chat_content(&headers, &chat);
        }
    }

    let raw_opt = match state.db.lock().expect("db lock").kv_get(DB_BLOB_KEY) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
    };
    let Some(raw) = raw_opt else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Database not found" })),
        )
            .into_response();
    };
    let db_obj = match decode_risu_save(&raw) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
    };
    let Some(idx) = chat_index else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Chat not found" })),
        )
            .into_response();
    };
    let chat_opt = db_obj
        .get("characters")
        .and_then(|v| v.as_array())
        .and_then(|chars| {
            chars
                .iter()
                .find(|c| c.get("chaId").and_then(|v| v.as_str()) == Some(cha_id.as_str()))
        })
        .and_then(|ch| ch.get("chats").and_then(|v| v.as_array()))
        .and_then(|chats| chats.get(idx))
        .cloned();
    let Some(mut chat) = chat_opt else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Chat not found" })),
        )
            .into_response();
    };
    if let Some(ref exp_id) = expected_chat_id {
        if chat.get("id").and_then(|v| v.as_str()) != Some(exp_id.as_str()) {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "Chat ID mismatch — index may have shifted" })),
            )
                .into_response();
        }
    }
    let restored_ok = {
        let db = state.db.lock().expect("db lock");
        restore_cold_storage_chat(&db, &mut chat)
    };
    if !restored_ok {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Cold storage restore failed" })),
        )
            .into_response();
    }
    send_chat_content(&headers, &chat)
}

pub async fn post_chat_content(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath((cha_id, _chat_index)): AxumPath<(String, String)>,
    body: Body,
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

    let expected_chat_id = header_str(&headers, "x-chat-id").map(|s| s.to_string());
    let delta_base = read_chat_delta_base(&headers);
    let is_binary = ct == "application/octet-stream";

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

        let mut chat_data: Value = if is_binary {
            match decode_risu_save(&raw_bytes) {
                Ok(v) => normalize_json(&v),
                Err(_) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": "Invalid binary chat data" })),
                    )
                        .into_response();
                }
            }
        } else {
            match serde_json::from_slice::<Value>(&raw_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": "Invalid JSON chat data" })),
                    )
                        .into_response();
                }
            }
        };

        let Some(exp_chat_id) = expected_chat_id.filter(|s| !s.is_empty()) else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Chat data and x-chat-id required" })),
            )
                .into_response();
        };
        if chat_data.is_null() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Chat data and x-chat-id required" })),
            )
                .into_response();
        }

        if let Err(e) = ensure_chat_store(&state_task) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }

        if let Some((count, ref fp)) = delta_base {
            let stored_opt = state_task
                .cache
                .lock()
                .expect("cache lock")
                .full_chat_store
                .as_ref()
                .and_then(|s| s.get(&cha_id))
                .and_then(|m| m.get(&exp_chat_id))
                .cloned();
            let Some(mut stored) = stored_opt else {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "Chat delta base does not match",
                        "code": "CHAT_DELTA_BASE_MISMATCH"
                    })),
                )
                    .into_response();
            };
            let cold_ok = {
                let db = state_task.db.lock().expect("db lock");
                restore_cold_storage_chat(&db, &mut stored)
            };
            let incoming_msgs = chat_data
                .get("message")
                .and_then(|v| v.as_array())
                .cloned();
            let prefix_ok = cold_ok
                && incoming_msgs.is_some()
                && chat_prefix_matches(&stored, count, fp);
            if !prefix_ok {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "Chat delta base does not match",
                        "code": "CHAT_DELTA_BASE_MISMATCH"
                    })),
                )
                    .into_response();
            }
            let stored_msgs = stored
                .get("message")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut spliced = stored_msgs[..count].to_vec();
            spliced.extend(incoming_msgs.unwrap_or_default());
            if let Some(obj) = chat_data.as_object_mut() {
                obj.insert("message".to_string(), Value::Array(spliced));
            }
        }

        {
            let mut cache = state_task.cache.lock().expect("cache lock");
            let store = cache.full_chat_store.get_or_insert_with(HashMap::new);
            store
                .entry(cha_id.clone())
                .or_default()
                .insert(exp_chat_id.clone(), chat_data);
            record_chat_post_in_cache(&mut cache, &cha_id, &exp_chat_id);
        }

        schedule_database_persist(&state_task, "chat-content".to_string(), SAVE_INTERVAL_MS);
        (StatusCode::OK, Json(json!({ "success": true }))).into_response()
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
