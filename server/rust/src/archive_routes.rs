use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};

use crate::archive_guards::{
    add_inlay_ref_counts, archive_key, archive_meta_key, archive_row_id, archived_stubs_of,
    build_archived_character_stub, build_uncleanable_set, decode_archive_payload_with_len,
    inline_archived_characters, is_archivable_cha_id, is_valid_archived_at,
    list_archive_metas, list_archive_payload_keys_for, purge_orphan_archive_rows,
    restore_unmerged_archived_chats, ARCHIVE_FORMAT_VERSION, ARCHIVE_META_PREFIX, ARCHIVE_PREFIX,
    INLAY_REFS_VERSION,
};
use crate::auth::{check_active_session, check_auth};
use crate::chat_fingerprint::StoredChat;
use crate::chat_store::{
    compute_chat_content_hash, db_hex_key, ensure_chat_store, ensure_obligations_loaded,
    flush_pending_db, hydrate_database_for_disk, load_db_cache_if_missing,
    strip_database_for_client, sync_unlisted_chat_posts_with_db, unlisted_chat_body_key,
};
use crate::chunk_store::now_ms;
use crate::cold_storage::{is_cold_storage_chat, restore_cold_storage_chat};
use crate::hash::calculate_hash_hex;
use crate::http_utils::{read_body_bytes, JSON_TEXT_LIMIT_BYTES};
use crate::risu_save::{encode_risu_save_legacy, normalize_json};
use crate::state::{AppState, FullChatStore, UnlistedChatPost};

fn is_bodiless_chat(chat: &Value) -> bool {
    chat.is_object()
        && (chat.get("_stub").and_then(|v| v.as_bool()) == Some(true)
            || !chat.get("message").map(|v| v.is_array()).unwrap_or(false))
}

fn empty_chat_from(chat: &Value) -> Value {
    let mut obj = chat.as_object().cloned().unwrap_or_default();
    obj.shift_remove("_stub");
    if !obj.contains_key("note") {
        obj.insert("note".to_string(), Value::String(String::new()));
    }
    if !obj.contains_key("localLore") {
        obj.insert("localLore".to_string(), Value::Array(Vec::new()));
    }
    obj.insert("message".to_string(), Value::Array(Vec::new()));
    Value::Object(obj)
}

fn json_length(v: &Value) -> usize {
    serde_json::to_string(v).map(|s| s.len()).unwrap_or(0)
}

async fn read_optional_json(headers: &HeaderMap, body: Body) -> Result<Value, (StatusCode, Json<Value>)> {
    let raw = read_body_bytes(headers, body, JSON_TEXT_LIMIT_BYTES).await?;
    if raw.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&raw).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("Invalid JSON body: {e}") })),
        )
    })
}

fn write_archive_row(
    state: &AppState,
    db_obj: &Value,
    cha_id: &str,
    accept_lost_chats: bool,
) -> Value {
    let character = db_obj
        .get("characters")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|c| c.get("chaId").and_then(|v| v.as_str()) == Some(cha_id))
        })
        .cloned();
    let Some(character) = character else {
        return json!({
            "ok": false,
            "status": 404,
            "error": "Character not found",
            "code": "ARCHIVE_CHARACTER_NOT_FOUND",
        });
    };
    if archived_stubs_of(db_obj)
        .iter()
        .any(|s| s.cha_id == cha_id)
    {
        return json!({
            "ok": false,
            "status": 409,
            "error": "Character is already deactivated",
            "code": "ARCHIVE_ALREADY",
        });
    }

    if let Err(e) = ensure_chat_store(state) {
        return json!({
            "ok": false,
            "status": 500,
            "code": "ARCHIVE_FAILED",
            "error": e,
        });
    }

    let single_store: Option<FullChatStore> = {
        let cache = state.cache.lock().expect("cache lock");
        cache.full_chat_store.as_ref().map(|s| {
            let mut m = HashMap::new();
            if let Some(chats) = s.get(cha_id) {
                m.insert(cha_id.to_string(), chats.clone());
            }
            m
        })
    };
    let hydrated_single = match hydrate_database_for_disk(
        state,
        &json!({ "characters": [character.clone()] }),
        single_store.as_ref(),
    ) {
        Ok(v) => v,
        Err(e) => {
            return json!({
                "ok": false,
                "status": 500,
                "code": "ARCHIVE_FAILED",
                "error": e,
            });
        }
    };
    let mut full = hydrated_single
        .get("characters")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .cloned()
        .unwrap_or(character.clone());

    let has_stub = full
        .get("chats")
        .and_then(|v| v.as_array())
        .map(|chats| {
            chats
                .iter()
                .any(|c| c.get("_stub").and_then(|v| v.as_bool()) == Some(true))
        })
        .unwrap_or(false);
    if has_stub {
        let db = state.db.lock().expect("db lock");
        match restore_unmerged_archived_chats(&db, &json!({ "characters": [full] })) {
            Ok(report) => {
                if let Some(first) = report
                    .db
                    .get("characters")
                    .and_then(|v| v.as_array())
                    .and_then(|a| a.first())
                    .cloned()
                {
                    full = first;
                }
            }
            Err(e) => {
                return json!({
                    "ok": false,
                    "status": 500,
                    "code": "ARCHIVE_FAILED",
                    "error": e,
                });
            }
        }
    }

    let chats = full
        .get("chats")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let lost: Vec<String> = chats
        .iter()
        .filter(|c| is_bodiless_chat(c))
        .map(|c| {
            c.get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        })
        .collect();
    if !lost.is_empty() && !accept_lost_chats {
        let cname = character
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        return json!({
            "ok": false,
            "status": 409,
            "error": format!("{} chat(s) of \"{}\" have no body on the server", lost.len(), cname),
            "code": "ARCHIVE_CHATS_UNAVAILABLE",
            "chats": lost,
        });
    }

    if !lost.is_empty() {
        let filled: Vec<Value> = chats
            .iter()
            .map(|c| {
                if is_bodiless_chat(c) {
                    empty_chat_from(c)
                } else {
                    c.clone()
                }
            })
            .collect();
        if let Some(obj) = full.as_object_mut() {
            obj.insert("chats".to_string(), Value::Array(filled));
        }
    }
    if let Some(obj) = full.as_object_mut() {
        obj.shift_remove("trashTime");
    }
    full = normalize_json(&full);

    let db = state.db.lock().expect("db lock");
    let mut archived_at = now_ms();
    while db
        .kv_size(&archive_key(cha_id, archived_at))
        .ok()
        .flatten()
        .unwrap_or(0)
        > 0
        || db
            .kv_get(&archive_meta_key(cha_id, archived_at))
            .ok()
            .flatten()
            .is_some()
    {
        archived_at += 1;
    }

    let payload = json!({
        "v": ARCHIVE_FORMAT_VERSION,
        "chaId": cha_id,
        "archivedAt": archived_at,
        "character": full,
    });
    let encoded = match encode_risu_save_legacy(&payload, false) {
        Ok(b) => b,
        Err(e) => {
            return json!({
                "ok": false,
                "status": 500,
                "code": "ARCHIVE_VERIFY_FAILED",
                "error": format!("Archive encode failed: {e}"),
            });
        }
    };
    let a_key = archive_key(cha_id, archived_at);
    if let Err(e) = db.kv_set(&a_key, &encoded) {
        return json!({
            "ok": false,
            "status": 500,
            "code": "ARCHIVE_VERIFY_FAILED",
            "error": format!("Archive write failed: {e}"),
        });
    }

    let verify_ok = match decode_archive_payload_with_len(&db, cha_id, archived_at) {
        Ok(Some((verified_payload, _))) => {
            let v_char = verified_payload.get("character").cloned().unwrap_or(Value::Null);
            calculate_hash_hex(&v_char) == calculate_hash_hex(&full)
        }
        Ok(None) => false,
        Err(e) => {
            let _ = db.kv_del(&a_key);
            eprintln!("[Archive] verification failed for {cha_id}: {e}");
            return json!({
                "ok": false,
                "status": 500,
                "code": "ARCHIVE_VERIFY_FAILED",
                "error": format!("Archive verification failed: {e}"),
            });
        }
    };
    if !verify_ok {
        let _ = db.kv_del(&a_key);
        return json!({
            "ok": false,
            "status": 500,
            "code": "ARCHIVE_VERIFY_FAILED",
            "error": "Archive verification failed: read-back does not match",
        });
    }

    let full_chats = full
        .get("chats")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut card_obj = full.as_object().cloned().unwrap_or_default();
    card_obj.shift_remove("chats");
    let card_bytes = json_length(&Value::Object(card_obj));
    let chat_bytes = json_length(&Value::Array(full_chats.clone()));
    let asset_refs: Vec<Value> = build_uncleanable_set(&json!({ "characters": [full] }), true)
        .into_iter()
        .map(Value::String)
        .collect();
    let mut inlay_refs = Map::new();
    add_inlay_ref_counts(&mut inlay_refs, &full_chats);
    let chat_ids: Vec<Value> = full_chats
        .iter()
        .filter_map(|c| {
            c.get("id")
                .and_then(|v| v.as_str())
                .map(|s| Value::String(s.to_string()))
        })
        .collect();

    let meta = json!({
        "v": ARCHIVE_FORMAT_VERSION,
        "chaId": cha_id,
        "archivedAt": archived_at,
        "name": full.get("name").and_then(|v| v.as_str()).unwrap_or(""),
        "image": full.get("image").and_then(|v| v.as_str()).unwrap_or(""),
        "bytes": encoded.len(),
        "chatCount": full_chats.len(),
        "chatIds": chat_ids,
        "cardBytes": card_bytes,
        "chatBytes": chat_bytes,
        "assetRefs": asset_refs,
        "inlayRefs": Value::Object(inlay_refs),
        "inlayRefsVersion": (!full_chats.iter().any(is_cold_storage_chat)).then_some(INLAY_REFS_VERSION),
    });
    if let Err(e) = db.kv_set(
        &archive_meta_key(cha_id, archived_at),
        serde_json::to_string(&meta).unwrap_or_default().as_bytes(),
    ) {
        return json!({
            "ok": false,
            "status": 500,
            "code": "ARCHIVE_FAILED",
            "error": e,
        });
    }

    let stub = build_archived_character_stub(&full, archived_at, encoded.len());
    json!({ "ok": true, "stub": stub })
}

pub async fn post_character_archive(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(cha_id): AxumPath<String>,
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
    if !is_archivable_cha_id(&cha_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid character id", "code": "ARCHIVE_BAD_ID" })),
        )
            .into_response();
    }
    let body_json = match read_optional_json(&headers, body).await {
        Ok(v) => v,
        Err((code, err)) => return (code, err).into_response(),
    };
    let accept_lost_chats = body_json.get("acceptLostChats").and_then(|v| v.as_bool()) == Some(true);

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
        if let Err(e) = flush_pending_db(&state_task, "archive").await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        if let Err(e) = ensure_obligations_loaded(&state_task) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        match load_db_cache_if_missing(&state_task, false).await {
            Ok(true) => {}
            Ok(false) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "No database", "code": "ARCHIVE_NO_DB" })),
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
        let db_obj = state_task
            .cache
            .lock()
            .expect("cache lock")
            .db_cache
            .get(&db_hex_key())
            .cloned()
            .unwrap_or(Value::Null);
        let mut res = write_archive_row(&state_task, &db_obj, &cha_id, accept_lost_chats);
        if res.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            let stub = res.get("stub").cloned().unwrap_or(Value::Null);
            (StatusCode::OK, Json(json!({ "ok": true, "stub": stub }))).into_response()
        } else {
            let status_code = StatusCode::from_u16(
                res.get("status").and_then(|v| v.as_u64()).unwrap_or(500) as u16,
            )
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            if let Some(obj) = res.as_object_mut() {
                obj.shift_remove("ok");
                obj.shift_remove("status");
            }
            (status_code, Json(res)).into_response()
        }
    });

    match handle.await {
        Ok(r) => r,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Archive task failed: {e}") })),
        )
            .into_response(),
    }
}

const ARCHIVE_BATCH_MAX: usize = 100;

pub async fn post_character_archive_batch(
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
    let body_json = match read_optional_json(&headers, body).await {
        Ok(v) => v,
        Err((code, err)) => return (code, err).into_response(),
    };
    let Some(cha_ids_arr) = body_json.get("chaIds").and_then(|v| v.as_array()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("chaIds must be 1-{ARCHIVE_BATCH_MAX} distinct character ids"),
                "code": "ARCHIVE_BAD_BATCH",
            })),
        )
            .into_response();
    };
    if cha_ids_arr.is_empty() || cha_ids_arr.len() > ARCHIVE_BATCH_MAX {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("chaIds must be 1-{ARCHIVE_BATCH_MAX} distinct character ids"),
                "code": "ARCHIVE_BAD_BATCH",
            })),
        )
            .into_response();
    }
    let mut cha_ids = Vec::with_capacity(cha_ids_arr.len());
    let mut unique = HashSet::new();
    for v in cha_ids_arr {
        let Some(s) = v.as_str() else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!("chaIds must be 1-{ARCHIVE_BATCH_MAX} distinct character ids"),
                    "code": "ARCHIVE_BAD_BATCH",
                })),
            )
                .into_response();
        };
        if !unique.insert(s.to_string()) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!("chaIds must be 1-{ARCHIVE_BATCH_MAX} distinct character ids"),
                    "code": "ARCHIVE_BAD_BATCH",
                })),
            )
                .into_response();
        }
        cha_ids.push(s.to_string());
    }
    let accept_lost_chats = body_json.get("acceptLostChats").and_then(|v| v.as_bool()) == Some(true);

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
        if let Err(e) = flush_pending_db(&state_task, "archive-batch").await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        if let Err(e) = ensure_obligations_loaded(&state_task) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        match load_db_cache_if_missing(&state_task, false).await {
            Ok(true) => {}
            Ok(false) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "No database", "code": "ARCHIVE_NO_DB" })),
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
        let db_obj = state_task
            .cache
            .lock()
            .expect("cache lock")
            .db_cache
            .get(&db_hex_key())
            .cloned()
            .unwrap_or(Value::Null);

        let mut results = Vec::with_capacity(cha_ids.len());
        for cha_id in cha_ids {
            if !is_archivable_cha_id(&cha_id) {
                results.push(json!({
                    "chaId": cha_id,
                    "ok": false,
                    "error": "Invalid character id",
                    "code": "ARCHIVE_BAD_ID",
                }));
                continue;
            }
            let mut item = write_archive_row(&state_task, &db_obj, &cha_id, accept_lost_chats);
            if let Some(obj) = item.as_object_mut() {
                obj.shift_remove("status");
                obj.insert("chaId".to_string(), Value::String(cha_id));
            }
            results.push(item);
        }
        (StatusCode::OK, Json(json!({ "ok": true, "results": results }))).into_response()
    });

    match handle.await {
        Ok(r) => r,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Archive batch failed: {e}") })),
        )
            .into_response(),
    }
}

fn deterministic_archive_collision_chat_id_for_attempt(
    cha_id: &str,
    archived_at: i64,
    slot_index: usize,
    orig_chat_id: &str,
    attempt: usize,
) -> String {
    let suffix = if attempt == 0 {
        String::new()
    } else {
        format!("\0{attempt}")
    };
    let seed = format!(
        "pocketrisu-archive-rename-v1\0{cha_id}\0{archived_at}\0{slot_index}\0{orig_chat_id}{suffix}"
    );
    let digest = <sha2::Sha256 as sha2::Digest>::digest(seed.as_bytes());
    let mut buf = [0u8; 16];
    buf.copy_from_slice(&digest[..16]);
    buf[6] = (buf[6] & 0x0f) | 0x50;
    buf[8] = (buf[8] & 0x3f) | 0x80;
    let hex_str = hex::encode(buf);
    format!(
        "{}-{}-{}-{}-{}",
        &hex_str[0..8],
        &hex_str[8..12],
        &hex_str[12..16],
        &hex_str[16..20],
        &hex_str[20..32]
    )
}

fn deterministic_archive_collision_chat_id(
    cha_id: &str,
    archived_at: i64,
    slot_index: usize,
    orig_chat_id: &str,
    live_ids: &HashSet<String>,
    own_ids: &HashSet<String>,
) -> String {
    for attempt in 0..1024usize {
        let candidate = deterministic_archive_collision_chat_id_for_attempt(
            cha_id,
            archived_at,
            slot_index,
            orig_chat_id,
            attempt,
        );
        if !live_ids.contains(&candidate) && !own_ids.contains(&candidate) {
            return candidate;
        }
    }
    uuid::Uuid::new_v4().to_string()
}

pub async fn post_character_activate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(cha_id): AxumPath<String>,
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
    if !is_archivable_cha_id(&cha_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid character id", "code": "ARCHIVE_BAD_ID" })),
        )
            .into_response();
    }
    let body_json = match read_optional_json(&headers, body).await {
        Ok(v) => v,
        Err((code, err)) => return (code, err).into_response(),
    };
    let requested_archived_at = body_json.get("archivedAt").and_then(|v| v.as_i64());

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
        if let Err(e) = flush_pending_db(&state_task, "activate").await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        match load_db_cache_if_missing(&state_task, false).await {
            Ok(true) => {}
            Ok(false) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "No database", "code": "ARCHIVE_NO_DB" })),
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

        let db_obj = state_task
            .cache
            .lock()
            .expect("cache lock")
            .db_cache
            .get(&db_hex_key())
            .cloned()
            .unwrap_or(Value::Null);
        let is_active = db_obj
            .get("characters")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .any(|c| c.get("chaId").and_then(|v| v.as_str()) == Some(cha_id.as_str()))
            })
            .unwrap_or(false);
        if is_active {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "Character is already active",
                    "code": "ARCHIVE_ALREADY_ACTIVE",
                })),
            )
                .into_response();
        }

        let stub_archived_at = archived_stubs_of(&db_obj)
            .into_iter()
            .find(|s| s.cha_id == cha_id)
            .map(|s| s.archived_at);
        let archived_at = requested_archived_at
            .filter(|&v| is_valid_archived_at(v))
            .or(stub_archived_at);
        let Some(archived_at) = archived_at.filter(|&v| is_valid_archived_at(v)) else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "error": "Character is not deactivated",
                    "code": "ARCHIVE_PAYLOAD_MISSING",
                })),
            )
                .into_response();
        };

        let decoded_res = {
            let db = state_task.db.lock().expect("db lock");
            decode_archive_payload_with_len(&db, &cha_id, archived_at)
        };
        let payload = match decoded_res {
            Ok(Some((p, _))) => p,
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({
                        "error": "Deactivated character data is missing",
                        "code": "ARCHIVE_PAYLOAD_MISSING",
                    })),
                )
                    .into_response();
            }
            Err(e) => {
                eprintln!("[Archive] payload unreadable for {cha_id}@{archived_at}: {e}");
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": e, "code": "ARCHIVE_PAYLOAD_INVALID" })),
                )
                    .into_response();
            }
        };

        let mut full = payload.get("character").cloned().unwrap_or(Value::Null);
        if let Some(obj) = full.as_object_mut() {
            if !obj.get("chats").is_some_and(|v| v.is_array()) {
                obj.insert("chats".to_string(), Value::Array(Vec::new()));
            }
        }

        if let Err(e) = ensure_obligations_loaded(&state_task) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Failed to load pending chat post state: {e}") })),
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

        let unlisted_for_cha: HashSet<String> = {
            let cache = state_task.cache.lock().expect("cache lock");
            cache
                .unlisted_chat_posts
                .values()
                .filter(|p| p.cha_id == cha_id)
                .map(|p| p.chat_id.clone())
                .collect()
        };

        let mut live_ids: HashSet<String> = HashSet::new();
        if let Some(chars) = db_obj.get("characters").and_then(|v| v.as_array()) {
            for c in chars {
                if let Some(id) = c.get("chaId").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    live_ids.insert(id.to_string());
                }
                if let Some(chats) = c.get("chats").and_then(|v| v.as_array()) {
                    for ch in chats {
                        if let Some(cid) = ch.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                            live_ids.insert(cid.to_string());
                        }
                    }
                }
            }
        }
        let mut own_ids: HashSet<String> = HashSet::new();
        own_ids.insert(cha_id.clone());

        let mut char_chats: HashMap<String, Arc<StoredChat>> = HashMap::new();
        let mut renamed_by_orig_id: HashMap<String, usize> = HashMap::new();
        let mut slot_final_ids: Vec<Option<String>> = Vec::new();
        let mut slot_orig_ids: Vec<String> = Vec::new();
        let mut slot_count: usize = 0;
        if let Some(chats) = full.get_mut("chats").and_then(|v| v.as_array_mut()) {
            slot_count = chats.len();
            for (slot_index, chat) in chats.iter_mut().enumerate() {
                let Some(chat_obj) = chat.as_object_mut() else {
                    slot_final_ids.push(None);
                    slot_orig_ids.push(String::new());
                    continue;
                };
                let orig_id = chat_obj
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let final_id = if orig_id.is_empty() || live_ids.contains(&orig_id) || own_ids.contains(&orig_id) {
                    let next = deterministic_archive_collision_chat_id(
                        &cha_id,
                        archived_at,
                        slot_index,
                        &orig_id,
                        &live_ids,
                        &own_ids,
                    );
                    eprintln!("[Archive] activate {cha_id}: chat id {orig_id} is taken; renamed to {next}");
                    chat_obj.insert("id".to_string(), Value::String(next.clone()));
                    if !orig_id.is_empty() {
                        renamed_by_orig_id.entry(orig_id.clone()).or_insert(slot_index);
                    }
                    next
                } else if !unlisted_for_cha.contains(&orig_id) {
                    let prior_renamed = deterministic_archive_collision_chat_id(
                        &cha_id,
                        archived_at,
                        slot_index,
                        &orig_id,
                        &live_ids,
                        &own_ids,
                    );
                    if unlisted_for_cha.contains(&prior_renamed)
                        && !live_ids.contains(&prior_renamed)
                        && !own_ids.contains(&prior_renamed)
                    {
                        chat_obj.insert("id".to_string(), Value::String(prior_renamed.clone()));
                        renamed_by_orig_id.entry(orig_id.clone()).or_insert(slot_index);
                        prior_renamed
                    } else {
                        orig_id.clone()
                    }
                } else {
                    orig_id.clone()
                };
                own_ids.insert(final_id.clone());
                slot_final_ids.push(Some(final_id.clone()));
                slot_orig_ids.push(orig_id);
                let is_stub = chat_obj.get("_stub").and_then(|v| v.as_bool()) == Some(true);
                let has_msg = chat_obj.get("message").map(|v| v.is_array()).unwrap_or(false);
                if !is_stub && has_msg {
                    char_chats.insert(final_id, StoredChat::new(Value::Object(chat_obj.clone())));
                }
            }
        }

        let loaded_snapshots: Result<Vec<(UnlistedChatPost, Value)>, String> = (|| -> Result<Vec<(UnlistedChatPost, Value)>, String> {
            let mut posts: Vec<UnlistedChatPost> = {
                let cache = state_task.cache.lock().expect("cache lock");
                cache
                    .unlisted_chat_posts
                    .values()
                    .filter(|p| p.cha_id == cha_id)
                    .cloned()
                    .collect()
            };
            posts.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.chat_id.cmp(&b.chat_id)));
            let db = state_task.db.lock().expect("db lock");
            let mut out = Vec::new();
            for p in posts {
                let Some(raw) = db.kv_get(&unlisted_chat_body_key(&cha_id, &p.chat_id))? else {
                    continue;
                };
                let val: Value = serde_json::from_slice(&raw).map_err(|e| {
                    format!("Failed to load pending chat body for {cha_id}/{}: {e}", p.chat_id)
                })?;
                if !crate::chat_store::validate_unlisted_chat_snapshot(&val, &p) {
                    return Err(format!(
                        "Failed to load pending chat body for {cha_id}/{}: invalid chat snapshot",
                        p.chat_id
                    ));
                }
                out.push((p, val));
            }
            Ok(out)
        })();
        let loaded_snapshots = match loaded_snapshots {
            Ok(s) => s,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response();
            }
        };

        let mut snapshots: Vec<(String, Value)> = Vec::new();
        let mut migrated_bodies: Vec<(String, Vec<u8>)> = Vec::new();
        let mut obsolete_body_keys: Vec<String> = Vec::new();
        let mut remapped_posts: Vec<(String, String, UnlistedChatPost, bool)> = Vec::new();
        let mut extra_collision_idx: usize = 0;

        let find_prior_slot_for_post = |post_chat_id: &str| -> Option<usize> {
            for (slot_index, orig_id) in slot_orig_ids.iter().enumerate() {
                if slot_final_ids
                    .get(slot_index)
                    .and_then(|v| v.as_ref())
                    .is_none()
                {
                    continue;
                }
                for attempt in 0..1024usize {
                    if deterministic_archive_collision_chat_id_for_attempt(
                        &cha_id,
                        archived_at,
                        slot_index,
                        orig_id,
                        attempt,
                    ) == post_chat_id
                    {
                        return Some(slot_index);
                    }
                }
            }
            None
        };

        for (post, mut val) in loaded_snapshots {
            let matched_slot_index: Option<usize> = if post.archived_at == Some(archived_at)
                && post
                    .archive_slot_index
                    .and_then(|idx| slot_final_ids.get(idx).and_then(|v| v.as_ref()))
                    .is_some()
            {
                post.archive_slot_index
            } else if let Some(&slot_idx) = renamed_by_orig_id.get(&post.chat_id) {
                Some(slot_idx)
            } else if let Some(direct_idx) = slot_final_ids
                .iter()
                .position(|opt| opt.as_deref() == Some(post.chat_id.as_str()))
            {
                Some(direct_idx)
            } else {
                find_prior_slot_for_post(&post.chat_id)
            };

            let target_chat_id = if let Some(slot_idx) = matched_slot_index {
                slot_final_ids[slot_idx].clone().unwrap_or_else(|| post.chat_id.clone())
            } else if live_ids.contains(&post.chat_id) {
                let next = deterministic_archive_collision_chat_id(
                    &cha_id,
                    archived_at,
                    slot_count + extra_collision_idx,
                    &post.chat_id,
                    &live_ids,
                    &own_ids,
                );
                extra_collision_idx += 1;
                own_ids.insert(next.clone());
                next
            } else {
                post.chat_id.clone()
            };
            if let Some(obj) = val.as_object_mut() {
                obj.shift_remove("_stub");
                obj.insert("id".to_string(), Value::String(target_chat_id.clone()));
            }
            let needs_metadata_attach = matched_slot_index.is_some()
                && (post.archived_at != Some(archived_at) || post.archive_slot_index != matched_slot_index);
            if target_chat_id != post.chat_id || needs_metadata_attach {
                let id_changed = target_chat_id != post.chat_id;
                let old_map_key = format!("{cha_id}\0{}", post.chat_id);
                let new_map_key = format!("{cha_id}\0{target_chat_id}");
                let new_post = UnlistedChatPost {
                    cha_id: cha_id.clone(),
                    chat_id: target_chat_id.clone(),
                    at: post.at,
                    hash: Some(compute_chat_content_hash(&val)),
                    archived_at: matched_slot_index.map(|_| archived_at),
                    archive_slot_index: matched_slot_index,
                };
                if id_changed {
                    obsolete_body_keys.push(unlisted_chat_body_key(&cha_id, &post.chat_id));
                    let encoded_snap = match serde_json::to_vec(&val) {
                        Ok(b) => b,
                        Err(e) => {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({ "error": format!("Failed to serialize migrated snapshot: {e}") })),
                            )
                                .into_response();
                        }
                    };
                    migrated_bodies.push((
                        unlisted_chat_body_key(&cha_id, &target_chat_id),
                        encoded_snap,
                    ));
                }
                remapped_posts.push((old_map_key, new_map_key, new_post, id_changed));
            }
            snapshots.push((target_chat_id, val));
        }

        let mut migrated_unlisted: Option<HashMap<String, UnlistedChatPost>> = None;
        if !remapped_posts.is_empty() {
            let mut next_unlisted = {
                let cache = state_task.cache.lock().expect("cache lock");
                cache.unlisted_chat_posts.clone()
            };
            let mut body_iter = migrated_bodies.into_iter();
            let mut filtered_bodies: Vec<(String, Vec<u8>)> = Vec::new();
            for (old_key, new_key, new_post, id_changed) in remapped_posts {
                let body_opt = if id_changed { body_iter.next() } else { None };
                if id_changed {
                    next_unlisted.remove(&old_key);
                }
                let keep_new = if !id_changed {
                    true
                } else {
                    next_unlisted
                        .get(&new_key)
                        .map(|existing| existing.at <= new_post.at)
                        .unwrap_or(true)
                };
                if keep_new {
                    next_unlisted.insert(new_key, new_post);
                    if let Some(body_entry) = body_opt {
                        filtered_bodies.push(body_entry);
                    }
                }
            }
            let tx_res: Result<(), String> = {
                let mut db = state_task.db.lock().expect("db lock");
                db.with_transaction(|tx_db| {
                    sync_unlisted_chat_posts_with_db(tx_db, &next_unlisted)?;
                    for (k, v) in &filtered_bodies {
                        tx_db.kv_set(k, v)?;
                    }
                    for old_k in &obsolete_body_keys {
                        tx_db.kv_del(old_k)?;
                    }
                    Ok(())
                })
            };
            if let Err(e) = tx_res {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("Failed to migrate pending chat snapshots: {e}") })),
                )
                    .into_response();
            }
            migrated_unlisted = Some(next_unlisted);
        }

        if !snapshots.is_empty() {
            if let Some(full_obj) = full.as_object_mut() {
                let chats_val = full_obj
                    .entry("chats".to_string())
                    .or_insert_with(|| Value::Array(Vec::new()));
                if !chats_val.is_array() {
                    *chats_val = Value::Array(Vec::new());
                }
                if let Some(chats) = chats_val.as_array_mut() {
                    for (snap_id, snapshot) in snapshots {
                        if let Some(slot) = chats
                            .iter_mut()
                            .find(|c| c.get("id").and_then(|v| v.as_str()) == Some(snap_id.as_str()))
                        {
                            *slot = snapshot.clone();
                        } else {
                            chats.push(snapshot.clone());
                            own_ids.insert(snap_id.clone());
                        }
                        char_chats.insert(snap_id, StoredChat::new(snapshot));
                    }
                }
            }
        }

        {
            let mut cache = state_task.cache.lock().expect("cache lock");
            if let Some(next_unlisted) = migrated_unlisted {
                cache.unlisted_chat_posts = next_unlisted;
            }
            let store = cache.full_chat_store.get_or_insert_with(HashMap::new);
            store.insert(cha_id.clone(), char_chats);
            cache.pending_activations.insert(cha_id.clone(), archived_at);
            let slot_map: HashMap<String, (i64, usize)> = slot_final_ids
                .into_iter()
                .enumerate()
                .filter_map(|(idx, opt)| opt.map(|id| (id, (archived_at, idx))))
                .collect();
            cache.pending_activation_slots.insert(cha_id.clone(), slot_map);
        }

        let stripped = match strip_database_for_client(
            &state_task,
            &json!({ "characters": [full] }),
            true,
        ) {
            Ok(v) => v,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response();
            }
        };
        let client_view = stripped
            .get("characters")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or(Value::Null);
        (
            StatusCode::OK,
            Json(json!({ "ok": true, "character": normalize_json(&client_view) })),
        )
            .into_response()
    });

    match handle.await {
        Ok(r) => r,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Activate task failed: {e}") })),
        )
            .into_response(),
    }
}

pub async fn get_characters_archived_inline(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let state_task = Arc::clone(&state);
    let handle = tokio::spawn(async move {
        let _q = state_task.storage_queue.lock().await;
        if let Err(e) = flush_pending_db(&state_task, "archived-inline").await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        let has_db = match load_db_cache_if_missing(&state_task, false).await {
            Ok(b) => b,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response();
            }
        };
        let result = if !has_db {
            json!({ "characters": [] })
        } else {
            let db_obj = state_task
                .cache
                .lock()
                .expect("cache lock")
                .db_cache
                .get(&db_hex_key())
                .cloned()
                .unwrap_or(Value::Null);
            let stubs: Vec<Value> = db_obj
                .get("nodeOnlyArchivedCharacters")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut shell = json!({
                "characters": [],
                "nodeOnlyArchivedCharacters": stubs,
            });
            let db = state_task.db.lock().expect("db lock");
            if let Err(e) = inline_archived_characters(&db, &mut shell) {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({ "error": e.message, "code": e.code })),
                )
                    .into_response();
            }
            json!({
                "characters": shell.get("characters").cloned().unwrap_or(Value::Array(Vec::new()))
            })
        };

        match encode_risu_save_legacy(&result, false) {
            Ok(encoded) => (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/octet-stream")],
                Body::from(encoded),
            )
                .into_response(),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response(),
        }
    });

    match handle.await {
        Ok(r) => r,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Archived inline failed: {e}") })),
        )
            .into_response(),
    }
}

pub async fn post_archive_purge_orphans(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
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
        if let Err(e) = flush_pending_db(&state_task, "archive-purge").await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        match load_db_cache_if_missing(&state_task, false).await {
            Ok(true) => {}
            Ok(false) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "Database unavailable — refusing to purge" })),
                )
                    .into_response();
            }
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "Database decode failed — refusing to purge" })),
                )
                    .into_response();
            }
        }
        let db_obj = state_task
            .cache
            .lock()
            .expect("cache lock")
            .db_cache
            .get(&db_hex_key())
            .cloned()
            .unwrap_or(Value::Null);
        if !db_obj.get("characters").map(|v| v.is_array()).unwrap_or(false) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Database decode failed — refusing to purge" })),
            )
                .into_response();
        }
        let mut db = state_task.db.lock().expect("db lock");
        match purge_orphan_archive_rows(&mut db, &db_obj) {
            Ok((deleted, metas, bytes)) => (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "deleted": deleted,
                    "metas": metas,
                    "bytes": bytes,
                })),
            )
                .into_response(),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response(),
        }
    });

    match handle.await {
        Ok(r) => r,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Purge orphans failed: {e}") })),
        )
            .into_response(),
    }
}

pub async fn delete_character_archive(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(cha_id): AxumPath<String>,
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
    if !is_archivable_cha_id(&cha_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid character id", "code": "ARCHIVE_BAD_ID" })),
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
        if let Err(e) = flush_pending_db(&state_task, "archive-delete").await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        match load_db_cache_if_missing(&state_task, false).await {
            Ok(true) => {}
            Ok(false) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "No database", "code": "ARCHIVE_NO_DB" })),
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
        let db_obj = state_task
            .cache
            .lock()
            .expect("cache lock")
            .db_cache
            .get(&db_hex_key())
            .cloned()
            .unwrap_or(Value::Null);
        let is_active = db_obj
            .get("characters")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .any(|c| c.get("chaId").and_then(|v| v.as_str()) == Some(cha_id.as_str()))
            })
            .unwrap_or(false);
        if is_active {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "Character is active",
                    "code": "ARCHIVE_ALREADY_ACTIVE",
                })),
            )
                .into_response();
        }

        let mut db = state_task.db.lock().expect("db lock");
        let payload_keys = match list_archive_payload_keys_for(&db, &cha_id) {
            Ok(k) => k,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response();
            }
        };
        let meta_keys = match db.kv_list(Some(&format!("{ARCHIVE_META_PREFIX}{cha_id}/"))) {
            Ok(k) => k,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response();
            }
        };
        let mut bytes = 0usize;
        for k in &payload_keys {
            bytes += db.kv_size(k).ok().flatten().unwrap_or(0);
        }
        if let Err(e) = db.with_transaction(|tx_db| {
            for k in &payload_keys {
                tx_db.kv_del(k)?;
            }
            for k in &meta_keys {
                tx_db.kv_del(k)?;
            }
            Ok(())
        }) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "deleted": payload_keys.len(),
                "metas": meta_keys.len(),
                "bytes": bytes,
            })),
        )
            .into_response()
    });

    match handle.await {
        Ok(r) => r,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Delete archive failed: {e}") })),
        )
            .into_response(),
    }
}

pub(crate) struct ChatInlayReferences {
    pub(crate) counts: Map<String, Value>,
    total_messages: usize,
    chats: usize,
    archived: usize,
}

// The caller holds the storage queue so the reference set can also guard a deletion.
pub(crate) fn scan_chat_inlay_references(
    state: &AppState,
    require_complete: bool,
) -> Result<ChatInlayReferences, String> {
    ensure_chat_store(state)?;
    let mut counts = Map::new();
    let mut total_messages = 0;
    let mut chats = 0;
    let store = state.cache.lock().expect("cache lock").full_chat_store.clone();
    let db = state.db.lock().expect("db lock");
    if let Some(store) = store {
        for (cha_id, char_chats) in &store {
            chats += char_chats.len();
            for (chat_id, chat) in char_chats {
                if require_complete && is_cold_storage_chat(&chat.value) {
                    let mut restored = chat.value.clone();
                    if !restore_cold_storage_chat(&db, &mut restored) {
                        return Err(format!("Could not read cold chat {cha_id}/{chat_id}"));
                    }
                    total_messages += add_inlay_ref_counts(&mut counts, std::slice::from_ref(&restored));
                } else {
                    total_messages += add_inlay_ref_counts(&mut counts, std::slice::from_ref(&chat.value));
                }
            }
        }
    }
    let metas = list_archive_metas(&db)?;
    let archived = metas.len();
    let mut indexed_archives = HashSet::new();
    for meta in metas {
        let cha_id = meta.get("chaId").and_then(Value::as_str).unwrap_or("");
        let archived_at = meta.get("archivedAt").and_then(Value::as_i64).unwrap_or(0);
        let row_id = archive_row_id(cha_id, archived_at);
        if require_complete {
            indexed_archives.insert(archive_key(cha_id, archived_at));
        }
        let Some(refs) = meta.get("inlayRefs").and_then(Value::as_object) else {
            return Err(format!("archive index lacks inlay references: {row_id}"));
        };
        let mut active_refs = refs.clone();
        if meta.get("inlayRefsVersion").and_then(Value::as_i64) != Some(INLAY_REFS_VERSION) {
            match decode_archive_payload_with_len(&db, cha_id, archived_at) {
                Ok(Some((decoded_payload, _))) => {
                    let mut rebuilt = Map::new();
                    let mut decoded_chats = decoded_payload
                        .get("character")
                        .and_then(|c| c.get("chats"))
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if decoded_chats.iter_mut().all(|chat| restore_cold_storage_chat(&db, chat)) {
                        add_inlay_ref_counts(&mut rebuilt, &decoded_chats);
                        let mut next_meta = meta.as_object().cloned().unwrap_or_default();
                        next_meta.insert("inlayRefs".to_string(), Value::Object(rebuilt.clone()));
                        next_meta.insert("inlayRefsVersion".to_string(), Value::Number(INLAY_REFS_VERSION.into()));
                        let _ = db.kv_set(
                            &archive_meta_key(cha_id, archived_at),
                            serde_json::to_string(&Value::Object(next_meta)).unwrap_or_default().as_bytes(),
                        );
                        active_refs = rebuilt;
                    } else if require_complete {
                        return Err(format!("Could not read cold chat in archive {row_id}"));
                    }
                }
                _ if require_complete => return Err(format!("Could not rebuild inlay references for archive {row_id}")),
                _ => {}
            }
        }
        for (id, value) in active_refs {
            match value.as_u64() {
                Some(count) if count > 0 => {
                    let current = counts.get(&id).and_then(Value::as_u64).unwrap_or(0);
                    counts.insert(id, Value::Number(current.saturating_add(count).into()));
                }
                None if require_complete => return Err(format!("Invalid inlay reference count in archive {row_id}")),
                _ => {}
            }
        }
    }
    if require_complete {
        for key in db.kv_list(Some(ARCHIVE_PREFIX))? {
            if !indexed_archives.contains(&key) {
                return Err(format!("Archive lacks an inlay reference index: {key}"));
            }
        }
    }
    Ok(ChatInlayReferences { counts, total_messages, chats, archived })
}

pub async fn get_inlays_references(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let handle = tokio::spawn(async move {
        let _q = state.storage_queue.lock().await;
        match scan_chat_inlay_references(&state, false) {
            Ok(scan) => Json(json!({
                "scannedAt": now_ms(),
                "totalMessages": scan.total_messages,
                "refCounts": scan.counts,
                "sources": { "chats": scan.chats, "archived": scan.archived }
            })).into_response(),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Inlay reference scan failed: {e}") })),
            ).into_response(),
        }
    });

    match handle.await {
        Ok(r) => r,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Inlay references failed: {e}") })),
        )
            .into_response(),
    }
}
