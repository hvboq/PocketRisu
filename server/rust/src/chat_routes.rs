use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use crate::archive_guards::archived_stubs_of;
use crate::auth::{check_active_session, check_auth, header_str};
use crate::chat_fingerprint::{prefix_fingerprint, StoredChat};
use crate::chat_store::{
    compute_chat_content_hash, db_hex_key, ensure_chat_store, ensure_chat_store_for_read,
    ensure_obligations_loaded, schedule_database_persist, sync_unlisted_chat_posts_with_db,
    unlisted_chat_body_key, SAVE_INTERVAL_MS,
};
use crate::chunk_store::now_ms;
use crate::cold_storage::{is_cold_storage_chat, restore_cold_storage_chat};
use crate::db::DB_BLOB_KEY;
use crate::http_utils::{read_body_bytes, JSON_TEXT_LIMIT_BYTES, RAW_BINARY_LIMIT_BYTES};
use crate::risu_save::{decode_risu_save, encode_risu_save_legacy, normalize_json};
use crate::state::{AppState, ObligationLoadState, UnlistedChatPost};

fn parse_non_negative_decimal_usize(raw: &str) -> Option<usize> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<usize>().ok()
}

fn parse_chat_delta_base(headers: &HeaderMap, min_count: usize) -> Option<(usize, String)> {
    let count_str = header_str(headers, "x-chat-base-count")?;
    let fp = header_str(headers, "x-chat-base-fp")?;
    if fp.is_empty() {
        return None;
    }
    let count = parse_non_negative_decimal_usize(count_str)?;
    if count < min_count {
        return None;
    }
    Some((count, fp.to_string()))
}

fn read_chat_delta_base(headers: &HeaderMap) -> Option<(usize, String)> {
    parse_chat_delta_base(headers, 1)
}

struct ChatDeltaSaveBase {
    count: usize,
    fp: String,
    total_count: usize,
    total_fp: String,
    meta_fp: Option<String>,
    invalid: bool,
}

fn read_chat_delta_save_base(headers: &HeaderMap) -> Option<ChatDeltaSaveBase> {
    let total_count_hdr = header_str(headers, "x-chat-base-total-count");
    let total_fp_hdr = header_str(headers, "x-chat-base-total-fp");
    let has_meta_fp = headers.contains_key("x-chat-base-meta-fp");
    let has_any_header = headers.contains_key("x-chat-base-count")
        || headers.contains_key("x-chat-base-fp")
        || headers.contains_key("x-chat-base-total-count")
        || headers.contains_key("x-chat-base-total-fp")
        || has_meta_fp;
    let Some((count, fp)) = parse_chat_delta_base(headers, 0) else {
        return has_any_header.then(|| ChatDeltaSaveBase {
            count: 0,
            fp: String::new(),
            total_count: 0,
            total_fp: String::new(),
            meta_fp: None,
            invalid: true,
        });
    };
    let meta_fp = if has_meta_fp {
        let Some(trimmed) = header_str(headers, "x-chat-base-meta-fp")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Some(ChatDeltaSaveBase {
                count,
                fp,
                total_count: 0,
                total_fp: String::new(),
                meta_fp: None,
                invalid: true,
            });
        };
        Some(trimmed.to_string())
    } else {
        None
    };
    if total_count_hdr.is_none() && total_fp_hdr.is_none() {
        return Some(ChatDeltaSaveBase {
            count,
            fp: fp.clone(),
            total_count: count,
            total_fp: fp,
            meta_fp,
            invalid: false,
        });
    }
    let Some(tc_str) = total_count_hdr else {
        return Some(ChatDeltaSaveBase {
            count,
            fp,
            total_count: 0,
            total_fp: String::new(),
            meta_fp: None,
            invalid: true,
        });
    };
    let Some(tfp) = total_fp_hdr.filter(|s| !s.is_empty()) else {
        return Some(ChatDeltaSaveBase {
            count,
            fp,
            total_count: 0,
            total_fp: String::new(),
            meta_fp: None,
            invalid: true,
        });
    };
    let Some(total_count) = parse_non_negative_decimal_usize(tc_str).filter(|&n| n >= count) else {
        return Some(ChatDeltaSaveBase {
            count,
            fp,
            total_count: 0,
            total_fp: String::new(),
            meta_fp: None,
            invalid: true,
        });
    };
    Some(ChatDeltaSaveBase {
        count,
        fp,
        total_count,
        total_fp: tfp.to_string(),
        meta_fp,
        invalid: false,
    })
}

fn resolve_live_chat(
    state: &AppState,
    stored: Arc<StoredChat>,
) -> Result<Arc<StoredChat>, String> {
    if !is_cold_storage_chat(&stored.value) {
        return Ok(stored);
    }
    let mut cloned = stored.value.clone();
    let ok = {
        let db = state.db.lock().expect("db lock");
        restore_cold_storage_chat(&db, &mut cloned)
    };
    if !ok {
        return Err("Cold storage restore failed".to_string());
    }
    Ok(StoredChat::new(cloned))
}

fn send_chat_content(headers: &HeaderMap, chat: &StoredChat) -> Response {
    let Some(msgs_vec) = chat.value.get("message").and_then(|v| v.as_array()) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Chat payload is malformed" })),
        )
            .into_response();
    };
    let Some(fps) = chat.fingerprints() else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Chat payload is malformed" })),
        )
            .into_response();
    };
    let mut rh = HeaderMap::new();
    rh.insert(
        header::VARY,
        HeaderValue::from_static("x-chat-base-count, x-chat-base-fp"),
    );
    rh.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    let msgs_slice = msgs_vec.as_slice();
    if let Ok(hv) = HeaderValue::from_str(&msgs_slice.len().to_string()) {
        rh.insert(HeaderName::from_static("x-chat-server-count"), hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&fps.total_fp) {
        rh.insert(HeaderName::from_static("x-chat-server-fp"), hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&fps.meta_fp) {
        rh.insert(HeaderName::from_static("x-chat-server-meta-fp"), hv);
    }

    if let Some((count, ref fp)) = read_chat_delta_base(headers) {
        if count <= msgs_slice.len() {
            let prefix_matches = if count == msgs_slice.len() {
                fps.total_fp == *fp
            } else {
                prefix_fingerprint(&fps.message_fps, count) == *fp
            };
            if prefix_matches {
                if let Ok(hv) = HeaderValue::from_str(&count.to_string()) {
                    rh.insert(HeaderName::from_static("x-chat-delta-base"), hv);
                }
                if let Some(obj) = chat.value.as_object() {
                    let mut sliced_chat = serde_json::Map::with_capacity(obj.len());
                    for (k, v) in obj {
                        if k == "message" {
                            sliced_chat.insert(k.clone(), Value::Array(msgs_slice[count..].to_vec()));
                        } else {
                            sliced_chat.insert(k.clone(), v.clone());
                        }
                    }
                    if let Ok(encoded) = encode_risu_save_legacy(&Value::Object(sliced_chat), false)
                    {
                        return (StatusCode::OK, rh, Body::from(encoded)).into_response();
                    }
                }
            }
        }
    }

    match encode_risu_save_legacy(&chat.value, false) {
        Ok(encoded) => (StatusCode::OK, rh, Body::from(encoded)).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response(),
    }
}

async fn send_chat_content_async(headers: HeaderMap, chat: Arc<StoredChat>) -> Response {
    match tokio::task::spawn_blocking(move || send_chat_content(&headers, &chat)).await {
        Ok(resp) => resp,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Chat encode task failed: {e}") })),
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

    if let Err(e) = ensure_chat_store_for_read(&state).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response();
    }

    if let Err(e) = ensure_obligations_loaded(&state) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Failed to load pending chat post state: {e}") })),
        )
            .into_response();
    }

    let active_post = expected_chat_id.as_ref().and_then(|exp_id| {
        state
            .cache
            .lock()
            .expect("cache lock")
            .unlisted_chat_posts
            .get(&format!("{cha_id}\0{exp_id}"))
            .cloned()
    });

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
        if let Some(chat) = fast_chat {
            if let Some(ref post) = active_post {
                if !crate::chat_store::validate_unlisted_chat_snapshot(&chat.value, post) {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": "Pending chat snapshot is invalid" })),
                    )
                        .into_response();
                }
            }
            let live_chat = match resolve_live_chat(&state, chat) {
                Ok(c) => c,
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": e })),
                    )
                        .into_response();
                }
            };
            return send_chat_content_async(headers, live_chat).await;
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
    let db_obj_opt = if let Some(raw) = raw_opt {
        let cached_db = state
            .cache
            .lock()
            .expect("cache lock")
            .db_cache
            .get(&db_hex_key())
            .cloned();
        if let Some(c) = cached_db {
            Some(c)
        } else {
            match tokio::task::spawn_blocking(move || decode_risu_save(&raw)).await {
                Ok(Ok(v)) => Some(v),
                Ok(Err(e)) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": e })),
                    )
                        .into_response();
                }
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": format!("Database decode task failed: {e}") })),
                    )
                        .into_response();
                }
            }
        }
    } else {
        None
    };
    let archived_set: HashSet<String> = db_obj_opt
        .as_ref()
        .map(|d| archived_stubs_of(d).into_iter().map(|s| s.cha_id).collect())
        .unwrap_or_default();

    if let (Some(ref exp_id), Some(ref post)) = (&expected_chat_id, &active_post) {
        let raw_snap = match state
            .db
            .lock()
            .expect("db lock")
            .kv_get(&unlisted_chat_body_key(&cha_id, exp_id))
        {
            Ok(Some(b)) => b,
            Ok(None) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "Pending chat snapshot is missing" })),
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
        };
        let parsed_snap: Value = match serde_json::from_slice::<Value>(&raw_snap) {
            Ok(v) => {
                if !crate::chat_store::validate_unlisted_chat_snapshot(&v, post) {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": "Pending chat snapshot is invalid" })),
                    )
                        .into_response();
                }
                v
            }
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("Pending chat snapshot is unreadable: {e}") })),
                )
                    .into_response();
            }
        };
        if archived_set.contains(&cha_id) {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "Chat snapshot belongs to an archived character pending activation",
                    "code": "CHAT_ARCHIVED_PENDING"
                })),
            )
                .into_response();
        }
        let live_chat = match resolve_live_chat(&state, StoredChat::new(parsed_snap)) {
            Ok(c) => c,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response();
            }
        };
        return send_chat_content_async(headers, live_chat).await;
    }

    let Some(db_obj) = db_obj_opt else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Database not found" })),
        )
            .into_response();
    };
    if archived_set.contains(&cha_id) {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "Character is archived",
                "code": "CHARACTER_ARCHIVED"
            })),
        )
            .into_response();
    }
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
    let Some(chat_val) = chat_opt else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Chat not found" })),
        )
            .into_response();
    };
    let mut chat_arc: Option<Arc<StoredChat>> = None;
    if let Some(ref exp_id) = expected_chat_id {
        if chat_val.get("id").and_then(|v| v.as_str()) != Some(exp_id.as_str()) {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "Chat ID mismatch — index may have shifted" })),
            )
                .into_response();
        }
    } else if let Some(cid) = chat_val
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::to_string)
    {
        let (store_chat, disk_active_post) = {
            let cache = state.cache.lock().expect("cache lock");
            (
                cache
                    .full_chat_store
                    .as_ref()
                    .and_then(|s| s.get(&cha_id))
                    .and_then(|m| m.get(&cid))
                    .cloned(),
                cache
                    .unlisted_chat_posts
                    .get(&format!("{cha_id}\0{cid}"))
                    .cloned(),
            )
        };
        if let Some(post) = disk_active_post {
            let candidate: Option<Arc<StoredChat>> = if let Some(sc) = store_chat {
                Some(sc)
            } else {
                match state
                    .db
                    .lock()
                    .expect("db lock")
                    .kv_get(&unlisted_chat_body_key(&cha_id, &cid))
                {
                    Ok(Some(raw)) => serde_json::from_slice::<Value>(&raw)
                        .ok()
                        .map(StoredChat::new),
                    Ok(None) => None,
                    Err(e) => {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "error": e })),
                        )
                            .into_response();
                    }
                }
            };
            let Some(valid_chat) = candidate
                .filter(|v| crate::chat_store::validate_unlisted_chat_snapshot(&v.value, &post))
            else {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "Pending chat snapshot is invalid" })),
                )
                    .into_response();
            };
            chat_arc = Some(valid_chat);
        } else if let Some(store_chat) = store_chat {
            chat_arc = Some(store_chat);
        }
    }
    if chat_arc.is_none()
        && chat_val.get("_stub").and_then(Value::as_bool) == Some(true)
        && chat_val.get("message").is_none()
    {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Chat body not found" })),
        )
            .into_response();
    }
    let resolved_input = chat_arc.unwrap_or_else(|| StoredChat::new(chat_val));
    let live_chat = match resolve_live_chat(&state, resolved_input) {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
    };
    send_chat_content_async(headers, live_chat).await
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
    let delta_base = read_chat_delta_save_base(&headers);
    let is_binary = ct == "application/octet-stream";

    // Decode CPU-bound chat payload off the Tokio reactor before acquiring storage_queue.
    let decoded_chat_data: Value = match tokio::task::spawn_blocking(move || {
        if is_binary {
            decode_risu_save(&raw_bytes)
                .map(|v| normalize_json(&v))
                .map_err(|_| "Invalid binary chat data")
        } else {
            serde_json::from_slice::<Value>(&raw_bytes).map_err(|_| "Invalid JSON chat data")
        }
    })
    .await
    {
        Ok(Ok(v)) => v,
        Ok(Err(msg)) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Chat decode task failed: {e}") })),
            )
                .into_response();
        }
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

        let mut chat_data = decoded_chat_data;

        let Some(exp_chat_id) = expected_chat_id.filter(|s| !s.is_empty()) else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Chat data and x-chat-id required" })),
            )
                .into_response();
        };
        if !chat_data.is_object() {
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

        let stored_chat: Arc<StoredChat> = if let Some(delta) = delta_base {
            if delta.invalid {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "Chat delta base does not match",
                        "code": "CHAT_DELTA_BASE_MISMATCH"
                    })),
                )
                    .into_response();
            }
            let stored_opt = state_task
                .cache
                .lock()
                .expect("cache lock")
                .full_chat_store
                .as_ref()
                .and_then(|s| s.get(&cha_id))
                .and_then(|m| m.get(&exp_chat_id))
                .cloned();
            let Some(stored_arc) = stored_opt else {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "Chat delta base does not match",
                        "code": "CHAT_DELTA_BASE_MISMATCH"
                    })),
                )
                    .into_response();
            };
            let stored = match resolve_live_chat(&state_task, stored_arc) {
                Ok(s) => s,
                Err(_) => {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({
                            "error": "Chat delta base does not match",
                            "code": "CHAT_DELTA_BASE_MISMATCH"
                        })),
                    )
                        .into_response();
                }
            };
            let splice_res = tokio::task::spawn_blocking(move || {
                let Some(cached) = stored.fingerprints() else {
                    return Err(());
                };
                let Some(incoming_msgs) = chat_data
                    .get("message")
                    .and_then(|v| v.as_array())
                    .cloned()
                else {
                    return Err(());
                };
                let len_ok = cached.message_fps.len() == delta.total_count;
                let total_ok = len_ok && cached.total_fp == delta.total_fp;
                let meta_ok = delta
                    .meta_fp
                    .as_deref()
                    .map(|expected| cached.meta_fp == expected)
                    .unwrap_or(true);
                let prefix_ok = delta.count <= delta.total_count
                    && if delta.count == delta.total_count {
                        delta.fp == cached.total_fp
                    } else {
                        prefix_fingerprint(&cached.message_fps, delta.count) == delta.fp
                    };
                if !(len_ok && total_ok && meta_ok && prefix_ok) {
                    return Err(());
                }
                let stored_msgs = stored
                    .value
                    .get("message")
                    .and_then(|v| v.as_array())
                    .ok_or(())?;
                let mut spliced = Vec::with_capacity(delta.count + incoming_msgs.len());
                spliced.extend_from_slice(&stored_msgs[..delta.count]);
                spliced.extend(incoming_msgs.iter().cloned());
                if let Some(obj) = chat_data.as_object_mut() {
                    obj.insert("message".to_string(), Value::Array(spliced));
                }
                Ok(StoredChat::from_delta_splice(
                    chat_data,
                    &cached.message_fps[..delta.count],
                    &incoming_msgs,
                ))
            })
            .await;
            match splice_res {
                Ok(Ok(spliced_chat)) => spliced_chat,
                Ok(Err(())) => {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({
                            "error": "Chat delta base does not match",
                            "code": "CHAT_DELTA_BASE_MISMATCH"
                        })),
                    )
                        .into_response();
                }
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": format!("Chat delta splice task failed: {e}") })),
                    )
                        .into_response();
                }
            }
        } else {
            StoredChat::new(chat_data)
        };

        if let Err(e) = ensure_obligations_loaded(&state_task) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Failed to load pending chat post state: {e}") })),
            )
                .into_response();
        }

        let unlisted_key = format!("{cha_id}\0{exp_chat_id}");
        let needs_snapshot = {
            let cache = state_task.cache.lock().expect("cache lock");
            !cache.committed_chat_ids.contains(&unlisted_key)
                || cache.unlisted_chat_posts.contains_key(&unlisted_key)
        };
        let staged_unlisted = if needs_snapshot {
            let chat_hash = compute_chat_content_hash(&stored_chat.value);
            let chat_body_bytes = match serde_json::to_vec(&stored_chat.value) {
                Ok(b) => b,
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": format!("Failed to encode pending chat body: {e}") })),
                    )
                        .into_response();
                }
            };
            let (mut next, archived_at, archive_slot_index) = {
                let cache = state_task.cache.lock().expect("cache lock");
                let existing = cache.unlisted_chat_posts.get(&unlisted_key);
                let slot_meta = cache
                    .pending_activation_slots
                    .get(&cha_id)
                    .and_then(|m| m.get(&exp_chat_id))
                    .copied();
                let archived_at = slot_meta
                    .map(|(a, _)| a)
                    .or_else(|| existing.and_then(|p| p.archived_at));
                let archive_slot_index = slot_meta
                    .map(|(_, s)| s)
                    .or_else(|| existing.and_then(|p| p.archive_slot_index));
                (cache.unlisted_chat_posts.clone(), archived_at, archive_slot_index)
            };
            next.insert(
                unlisted_key.clone(),
                UnlistedChatPost {
                    cha_id: cha_id.clone(),
                    chat_id: exp_chat_id.clone(),
                    at: now_ms(),
                    hash: Some(chat_hash),
                    archived_at,
                    archive_slot_index,
                },
            );
            Some((next, chat_body_bytes))
        } else {
            None
        };

        if let Some((ref next_unlisted, ref chat_body_bytes)) = staged_unlisted {
            let body_key = unlisted_chat_body_key(&cha_id, &exp_chat_id);
            let persist_res = {
                let mut db = state_task.db.lock().expect("db lock");
                db.with_transaction(|tx_db| {
                    sync_unlisted_chat_posts_with_db(tx_db, next_unlisted)?;
                    tx_db.kv_set(&body_key, chat_body_bytes)?;
                    Ok(())
                })
            };
            if let Err(e) = persist_res {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("Failed to persist pending chat post: {e}") })),
                )
                    .into_response();
            }
        }

        {
            let mut cache = state_task.cache.lock().expect("cache lock");
            let store = cache.full_chat_store.get_or_insert_with(HashMap::new);
            store
                .entry(cha_id.clone())
                .or_default()
                .insert(exp_chat_id.clone(), stored_chat);
            if let Some((next_unlisted, _)) = staged_unlisted {
                cache.unlisted_chat_posts = next_unlisted;
                cache.unlisted_posts_state = ObligationLoadState::Loaded;
            }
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
