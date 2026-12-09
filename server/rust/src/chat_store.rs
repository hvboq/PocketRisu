use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use md5::Digest as _;
use serde_json::{Map, Value};

use crate::archive_guards::{
    archived_stubs_of, find_unmerged_archived_chats, merge_chat_stub_with_full_chat,
    restore_archived_chats_for_disk,
};
use crate::asset_manifests::{hydrate_asset_manifests, strip_asset_manifests, StripActivateMode};
use crate::chat_fingerprint::StoredChat;
use crate::chunk_store::now_ms;
use crate::cold_storage::{
    recover_leaked_plugin_storage_keys, restore_cold_plugin_storage_in_db,
    restore_cold_storage_characters_in_db,
};
use crate::db::{KvDb, DB_BLOB_KEY};
use crate::patch::find_stub_flag_loss_chats;
use crate::plugin_storage;
use crate::risu_save::{
    decode_risu_save, decode_risu_save_with_remote, encode_risu_save_legacy, has_remote_blocks,
    normalize_json, normalize_json_in_place,
};
use crate::snapshots::create_backup_and_rotate;
use crate::state::{
    AppState, FullChatStore, ObligationLoadState, PersistFailure, UnlistedChatPost,
};

pub const SAVE_INTERVAL_MS: u64 = 5000;
pub const UNLISTED_CHAT_POST_TTL_MS: i64 = 10 * 60 * 1000;
pub const UNLISTED_CHAT_POSTS_KEY: &str = "config/unlisted-chat-posts";
pub const UNLISTED_CHAT_BODY_PREFIX: &str = "config/unlisted-chat-body/";
pub const DELETED_CHAT_IDS_KEY: &str = "config/deleted-chat-ids";
pub const DELETED_CHAT_IDS_CAP: usize = 256;
pub const REMOTE_MIGRATION_MARKER_KEY: &str = "migration/disable-remote-saving";
pub const REMOTE_MIGRATION_MARKER_VALUE: &[u8] = b"done";

pub fn unlisted_chat_body_key(cha_id: &str, chat_id: &str) -> String {
    format!("{UNLISTED_CHAT_BODY_PREFIX}{cha_id}\0{chat_id}")
}

/// Domain invariant: JSON / normalized chat values operate on ECMAScript
/// IEEE-754 finite `f64` numbers, matching Node `utils::canonicalizeJsonForHash`
/// and frontend `canonicalChatBodyJson`.
fn write_canonical_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                out.push_str(&crate::risu_save::format_f64_js(f));
            } else {
                out.push_str("null");
            }
        }
        Value::String(s) => {
            out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()));
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&str> = map.keys().map(|s| s.as_str()).collect();
            keys.sort_unstable();
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_string()));
                out.push(':');
                if let Some(v) = map.get(*k) {
                    write_canonical_json(v, out);
                } else {
                    out.push_str("null");
                }
            }
            out.push('}');
        }
    }
}

fn canonicalize_json_for_hash(value: &Value) -> String {
    let mut out = String::new();
    write_canonical_json(value, &mut out);
    out
}

fn strip_chat_stub_fields_for_hash(normalized: &mut Value) {
    if let Some(obj) = normalized.as_object_mut() {
        for field in ["_stub", "name", "lastDate", "folderId", "modules"] {
            obj.shift_remove(field);
        }
    }
}

pub fn compute_chat_content_hash(chat: &Value) -> String {
    let mut normalized = normalize_json(chat);
    strip_chat_stub_fields_for_hash(&mut normalized);
    let canonical = canonicalize_json_for_hash(&normalized);
    let digest = <sha2::Sha256 as sha2::Digest>::digest(canonical.as_bytes());
    format!("v2:{}", hex::encode(digest))
}

pub fn compute_legacy_full_chat_hash(chat: &Value) -> String {
    let normalized = normalize_json(chat);
    crate::hash::calculate_hash_hex(&normalized)
}

pub fn compute_legacy_body_chat_hash(chat: &Value) -> String {
    let mut normalized = normalize_json(chat);
    strip_chat_stub_fields_for_hash(&mut normalized);
    crate::hash::calculate_hash_hex(&normalized)
}

pub fn validate_unlisted_chat_snapshot(chat: &Value, post: &UnlistedChatPost) -> bool {
    let Some(obj) = chat.as_object() else {
        return false;
    };
    if obj.get("_stub").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    if !obj.get("message").map(|v| v.is_array()).unwrap_or(false) {
        return false;
    }
    if post.chat_id.is_empty()
        || obj.get("id").and_then(Value::as_str) != Some(post.chat_id.as_str())
    {
        return false;
    }
    let Some(expected) = post.hash.as_deref().filter(|h| !h.is_empty()) else {
        return true;
    };
    if expected.starts_with("v2:") {
        compute_chat_content_hash(chat) == expected
    } else {
        compute_legacy_full_chat_hash(chat) == expected
            || compute_legacy_body_chat_hash(chat) == expected
    }
}

pub fn unlisted_snapshot_targets(
    unlisted: &HashMap<String, UnlistedChatPost>,
    legacy_only: bool,
) -> Vec<(String, String, String)> {
    unlisted
        .iter()
        .filter(|(_, p)| {
            if !legacy_only {
                return true;
            }
            p.hash
                .as_deref()
                .is_some_and(|h| !h.is_empty() && !h.starts_with("v2:"))
        })
        .map(|(k, p)| (k.clone(), p.cha_id.clone(), p.chat_id.clone()))
        .collect()
}

pub fn load_unlisted_chat_snapshots(
    state: &AppState,
    targets: &[(String, String, String)],
) -> Result<HashMap<String, Value>, String> {
    let mut out = HashMap::new();
    if targets.is_empty() {
        return Ok(out);
    }
    let db = state.db.lock().expect("db lock");
    for (k, cha_id, chat_id) in targets {
        let Some(raw) = db.kv_get(&unlisted_chat_body_key(cha_id, chat_id))? else {
            continue;
        };
        if let Ok(val) = serde_json::from_slice::<Value>(&raw) {
            if val.is_object() {
                out.insert(k.clone(), val);
            }
        }
    }
    Ok(out)
}

pub fn db_hex_key() -> String {
    hex::encode(DB_BLOB_KEY.as_bytes())
}

pub fn persist_retry_ms() -> u64 {
    std::env::var("POCKETRISU_PERSIST_RETRY_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(30_000)
}

pub fn compute_buffer_etag(buf: &[u8]) -> String {
    hex::encode(md5::Md5::digest(buf))
}

pub fn compute_database_etag_from_object(db_obj: &Value) -> Result<String, String> {
    let encoded = encode_risu_save_legacy(db_obj, false)?;
    Ok(compute_buffer_etag(&encoded))
}

fn is_generic_key_persist_source(source: &str) -> bool {
    source.starts_with("patch:")
        && source != "patch:plugin-storage"
        && source != "patch:database/database.bin"
}

pub fn record_persist_failure(state: &AppState, msg: &str, attempted_size: Option<usize>, source: &str) {
    let mut cache = state.cache.lock().expect("cache lock");
    let now = now_ms();
    let matches_prev = |prev: &PersistFailure| {
        prev.source == source && prev.message == msg && prev.attempted_size == attempted_size
    };
    let next_failure = || PersistFailure {
        timestamp: now,
        message: msg.to_string(),
        attempted_size,
        source: source.to_string(),
    };
    if !is_generic_key_persist_source(source)
        && !cache
            .root_persist_failure
            .as_ref()
            .is_some_and(matches_prev)
    {
        cache.root_persist_failure = Some(next_failure());
    }
    if cache
        .last_persist_failure
        .as_ref()
        .is_some_and(matches_prev)
    {
        return;
    }
    cache.last_persist_failure = Some(next_failure());
}

pub fn clear_persist_failure(state: &AppState) {
    let mut cache = state.cache.lock().expect("cache lock");
    cache.root_persist_failure = None;
    cache.last_persist_failure = None;
}

pub fn clear_persist_failure_for_source(state: &AppState, source: &str) {
    let mut cache = state.cache.lock().expect("cache lock");
    if cache
        .last_persist_failure
        .as_ref()
        .is_some_and(|failure| failure.source == source)
    {
        cache.last_persist_failure = cache.root_persist_failure.clone();
    }
}

pub fn current_persist_warning(state: &AppState) -> Option<PersistFailure> {
    let cache = state.cache.lock().expect("cache lock");
    cache
        .last_persist_failure
        .clone()
        .or_else(|| cache.root_persist_failure.clone())
}

fn invalidate_db_cache_inner(state: &AppState, preserve_obligations: bool) {
    let db_hex = db_hex_key();
    let mut cache = state.cache.lock().expect("cache lock");
    cache.db_cache.remove(&db_hex);
    cache.full_chat_store = None;
    cache.committed_chat_ids.clear();
    cache.committed_chats_loaded = false;
    cache.pending_activations.clear();
    cache.pending_activation_slots.clear();
    cache.save_timer_gens.remove(&db_hex);
    cache.db_etag = None;
    cache.patch_hash_cache.clear();
    if !preserve_obligations {
        cache.unlisted_chat_posts.clear();
        cache.deleted_chat_ids.clear();
        cache.unlisted_posts_state = ObligationLoadState::Unloaded;
        cache.deleted_chats_state = ObligationLoadState::Unloaded;
    }
}

pub fn invalidate_db_cache(state: &AppState) {
    invalidate_db_cache_inner(state, false);
}

pub fn invalidate_db_cache_preserving_obligations(state: &AppState) {
    invalidate_db_cache_inner(state, true);
}

pub fn is_remote_migration_done(db: &KvDb) -> bool {
    matches!(db.kv_get(REMOTE_MIGRATION_MARKER_KEY), Ok(Some(v)) if !v.is_empty())
}

pub fn migrate_remote_blocks_if_needed(state: &AppState) -> Result<bool, String> {
    let (ran, _char_count) = {
        let mut db = state.db.lock().expect("db lock");
        if is_remote_migration_done(&db) {
            return Ok(false);
        }
        let Some(raw) = db.kv_get(DB_BLOB_KEY)? else {
            db.kv_set(REMOTE_MIGRATION_MARKER_KEY, REMOTE_MIGRATION_MARKER_VALUE)?;
            return Ok(false);
        };
        if !has_remote_blocks(&raw) {
            db.kv_set(REMOTE_MIGRATION_MARKER_KEY, REMOTE_MIGRATION_MARKER_VALUE)?;
            return Ok(false);
        }
        println!("[Migration] REMOTE blocks detected in database.bin; converting to inline format");
        let backup_key = format!("migration-backup/pre-remote-fix-{}.bin", now_ms());
        db.kv_copy_value(DB_BLOB_KEY, &backup_key)?;

        let mut resolver = |name: &str, _remote_type: u8| -> Option<Vec<u8>> {
            db.kv_get(&format!("remotes/{name}.local.bin")).ok().flatten()
        };
        let db_obj = decode_risu_save_with_remote(&raw, Some(&mut resolver))?;
        let re_encoded = encode_risu_save_legacy(&db_obj, true)?;
        let char_count = db_obj
            .get("characters")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);

        db.with_transaction(|tx_db| {
            tx_db.kv_set(DB_BLOB_KEY, &re_encoded)?;
            tx_db.kv_set(REMOTE_MIGRATION_MARKER_KEY, REMOTE_MIGRATION_MARKER_VALUE)?;
            Ok(())
        })?;
        println!("[Migration] Remote-block migration complete. Inlined {char_count} character(s); pre-migration backup at {backup_key}");
        (true, char_count)
    };

    if ran {
        invalidate_db_cache_preserving_obligations(state);
    }
    Ok(ran)
}

pub fn assign_missing_chat_ids(db_obj: &mut Value) -> bool {
    let mut changed = false;
    let Some(chars) = db_obj.get_mut("characters").and_then(|v| v.as_array_mut()) else {
        return false;
    };
    for ch in chars {
        let Some(chats) = ch.get_mut("chats").and_then(|v| v.as_array_mut()) else {
            continue;
        };
        for chat in chats {
            let Some(obj) = chat.as_object_mut() else {
                continue;
            };
            let is_stub = obj.get("_stub").and_then(|v| v.as_bool()) == Some(true);
            let has_msg = obj.get("message").map(|v| v.is_array()).unwrap_or(false);
            if is_stub && !has_msg {
                continue;
            }
            if is_stub && has_msg {
                obj.shift_remove("_stub");
                changed = true;
            }
            let has_id = obj
                .get("id")
                .and_then(|v| v.as_str())
                .map(|s| !s.is_empty())
                .unwrap_or(false);
            if !has_id {
                obj.insert(
                    "id".to_string(),
                    Value::String(uuid::Uuid::new_v4().to_string()),
                );
                changed = true;
            }
        }
    }
    changed
}

fn dedupe_character_and_chat_ids(db_obj: &mut Value) -> Vec<String> {
    let mut renamed = Vec::new();
    let Some(chars) = db_obj.get_mut("characters").and_then(|v| v.as_array_mut()) else {
        return renamed;
    };
    let mut seen = HashSet::new();
    for ch in chars {
        let Some(c_obj) = ch.as_object_mut() else {
            continue;
        };
        let old_cha_id = c_obj
            .get("chaId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let cha_id = if old_cha_id.is_empty() || seen.contains(&old_cha_id) {
            let next = uuid::Uuid::new_v4().to_string();
            if !old_cha_id.is_empty() {
                renamed.push(format!("character {old_cha_id} -> {next}"));
            }
            c_obj.insert("chaId".to_string(), Value::String(next.clone()));
            next
        } else {
            old_cha_id
        };
        seen.insert(cha_id.clone());

        let Some(chats) = c_obj.get_mut("chats").and_then(|v| v.as_array_mut()) else {
            continue;
        };
        for chat in chats {
            let Some(chat_obj) = chat.as_object_mut() else {
                continue;
            };
            let old_id = chat_obj
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let cid = if old_id.is_empty() || seen.contains(&old_id) {
                let next = uuid::Uuid::new_v4().to_string();
                if !old_id.is_empty() {
                    renamed.push(format!("chat {cha_id}/{old_id} -> {next}"));
                }
                chat_obj.insert("id".to_string(), Value::String(next.clone()));
                next
            } else {
                old_id
            };
            seen.insert(cid);
        }
    }
    renamed
}

fn normalize_orphan_folder_ids(db_obj: &mut Value) -> bool {
    let mut changed = false;
    let Some(chars) = db_obj.get_mut("characters").and_then(|v| v.as_array_mut()) else {
        return false;
    };
    for ch in chars {
        let valid_ids: HashSet<String> = ch
            .get("chatFolders")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|f| f.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let Some(chats) = ch.get_mut("chats").and_then(|v| v.as_array_mut()) else {
            continue;
        };
        for chat in chats {
            let Some(chat_obj) = chat.as_object_mut() else {
                continue;
            };
            let orphan = match chat_obj.get("folderId").and_then(|v| v.as_str()) {
                Some(fid) if !fid.is_empty() => !valid_ids.contains(fid),
                _ => false,
            };
            if orphan {
                chat_obj.insert("folderId".to_string(), Value::Null);
                changed = true;
            }
        }
    }
    changed
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DecodeMigrationResult {
    pub cold_storage_failed: usize,
    pub plugin_storage_cold_failed: usize,
}

pub fn decode_database_with_persistent_chat_ids(
    state: &AppState,
    raw: Vec<u8>,
    create_backup: bool,
) -> Result<Value, String> {
    let (db_obj, _) = decode_database_with_persistent_chat_ids_report(state, raw, create_backup)?;
    Ok(db_obj)
}

pub fn decode_database_with_persistent_chat_ids_report(
    state: &AppState,
    mut raw: Vec<u8>,
    create_backup: bool,
) -> Result<(Value, DecodeMigrationResult), String> {
    if migrate_remote_blocks_if_needed(state)? {
        let db = state.db.lock().expect("db lock");
        if let Some(fresh) = db.kv_get(DB_BLOB_KEY)? {
            raw = fresh;
        }
    }
    let mut db_obj = decode_risu_save(&raw)?;
    drop(raw);
    normalize_json_in_place(&mut db_obj);
    if !db_obj.is_object() {
        return Err("Decoded database is not an object".to_string());
    }
    let mut needs_persist = false;

    if assign_missing_chat_ids(&mut db_obj) {
        needs_persist = true;
    }
    if normalize_orphan_folder_ids(&mut db_obj) {
        needs_persist = true;
    }

    let (cold_failed, cold_failed_names, cold_plugin_failed, leaked_plugin_failed, plugin_split) = {
        let mut db = state.db.lock().expect("db lock");
        let mut cache = state.cache.lock().expect("cache lock");

        let cold_res = restore_cold_storage_characters_in_db(&db, &mut db_obj);
        if cold_res.restored > 0 || cold_res.failed > 0 {
            needs_persist = true;
        }

        let renamed = dedupe_character_and_chat_ids(&mut db_obj);
        if !renamed.is_empty() {
            needs_persist = true;
            let sample: Vec<String> = renamed.iter().take(5).cloned().collect();
            eprintln!(
                "[Load] Renamed {} duplicate character/chat id(s): {}",
                renamed.len(),
                sample.join(", ")
            );
        }

        let cold_plugin_failed = restore_cold_plugin_storage_in_db(&db, &mut db_obj);
        if cold_plugin_failed.is_some() {
            needs_persist = true;
        }

        let mut last_backup_time = cache.last_backup_time;
        let mut last_snapshot_stamp = cache.last_snapshot_stamp;
        let restoring_key = cache.restoring_snapshot_key.clone();
        let pre_import_key = cache.pre_import_snapshot_key.clone();

        let mut plugin_split = false;
        match plugin_storage::migrate_from_db(
            &mut db,
            &db_obj,
            true,
            Some(|tx_db: &mut KvDb| {
                let _ = create_backup_and_rotate(
                    tx_db,
                    true,
                    &mut last_backup_time,
                    &mut last_snapshot_stamp,
                    restoring_key.as_deref(),
                    pre_import_key.as_deref(),
                )?;
                Ok(())
            }),
        ) {
            Ok(mig) if mig.migrated => {
                if let Some(root) = db_obj.as_object_mut() {
                    root.insert("pluginCustomStorage".to_string(), Value::Object(Map::new()));
                }
                needs_persist = true;
                plugin_split = true;
                println!(
                    "[PluginStorage] Migrated {} key(s), {:.1}MB from database.bin to kv",
                    mig.keys,
                    (mig.bytes as f64) / 1024.0 / 1024.0
                );
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("[PluginStorage] Migration failed; plugin data stays in database.bin: {e}");
            }
        }

        let leaked_failed = match recover_leaked_plugin_storage_keys(
            &mut db,
            &mut db_obj,
            &mut last_backup_time,
            &mut last_snapshot_stamp,
            restoring_key.as_deref(),
            pre_import_key.as_deref(),
        ) {
            Ok(opt) => {
                if opt.is_some() {
                    needs_persist = true;
                }
                opt.unwrap_or(0)
            }
            Err(e) => {
                eprintln!("[PluginStorage] Recovering upstream plugin storage keys failed: {e}");
                0
            }
        };

        cache.last_backup_time = last_backup_time;
        cache.last_snapshot_stamp = last_snapshot_stamp;

        (
            cold_res.failed,
            cold_res.failed_names,
            cold_plugin_failed.unwrap_or(0),
            leaked_failed,
            plugin_split,
        )
    };

    if cold_failed > 0 {
        eprintln!("[ColdStorage] {cold_failed} character(s) failed restore: {cold_failed_names:?}");
    }
    let report = DecodeMigrationResult {
        cold_storage_failed: cold_failed,
        plugin_storage_cold_failed: cold_plugin_failed + leaked_plugin_failed,
    };

    if needs_persist {
        let encoded = encode_risu_save_legacy(&db_obj, false)?;
        let mut persist_err: Option<String> = None;
        {
            let mut db = state.db.lock().expect("db lock");
            if let Err(e) = db.kv_set(DB_BLOB_KEY, &encoded) {
                if !plugin_split {
                    return Err(e);
                }
                persist_err = Some(e);
            } else if create_backup {
                let mut cache = state.cache.lock().expect("cache lock");
                let mut last_bt = cache.last_backup_time;
                let mut last_st = cache.last_snapshot_stamp;
                let rk = cache.restoring_snapshot_key.clone();
                let pk = cache.pre_import_snapshot_key.clone();
                let _ = create_backup_and_rotate(
                    &mut db,
                    false,
                    &mut last_bt,
                    &mut last_st,
                    rk.as_deref(),
                    pk.as_deref(),
                );
                cache.last_backup_time = last_bt;
                cache.last_snapshot_stamp = last_st;
            }
        }
        if let Some(err) = persist_err {
            eprintln!("[PluginStorage] Blob persist after split failed; serving from kv: {err}");
            record_persist_failure(state, &err, Some(encoded.len()), "decode:plugin-split");
            return Ok((db_obj, report));
        }
    }

    Ok((db_obj, report))
}

pub fn chat_to_stub(chat: &Value) -> Value {
    let Some(obj) = chat.as_object() else {
        return chat.clone();
    };
    let is_stub = obj.get("_stub").and_then(|v| v.as_bool()).unwrap_or(false);
    let has_message = obj.get("message").map(|v| v.is_array()).unwrap_or(false);
    if is_stub && !has_message {
        return chat.clone();
    }
    let mut stub = Map::new();
    let id = obj.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let name = obj.get("name").cloned().unwrap_or(Value::String(String::new()));
    stub.insert("id".to_string(), Value::String(id.to_string()));
    stub.insert("name".to_string(), name);
    stub.insert("_stub".to_string(), Value::Bool(true));
    for field in ["lastDate", "folderId", "modules"] {
        if let Some(v) = obj.get(field) {
            stub.insert(field.to_string(), v.clone());
        }
    }
    Value::Object(stub)
}

pub fn is_chat_listed(db_obj: Option<&Value>, cha_id: &str, chat_id: &str) -> bool {
    let Some(chars) = db_obj
        .and_then(|d| d.get("characters"))
        .and_then(|v| v.as_array())
    else {
        return false;
    };
    let Some(ch) = chars
        .iter()
        .find(|c| c.get("chaId").and_then(|v| v.as_str()) == Some(cha_id))
    else {
        return false;
    };
    ch.get("chats")
        .and_then(|v| v.as_array())
        .map(|chats| {
            chats
                .iter()
                .any(|c| c.get("id").and_then(|v| v.as_str()) == Some(chat_id))
        })
        .unwrap_or(false)
}

pub fn extract_committed_chat_ids(db_obj: &Value) -> HashSet<String> {
    let mut out = HashSet::new();
    let Some(chars) = db_obj.get("characters").and_then(|v| v.as_array()) else {
        return out;
    };
    for ch in chars {
        let Some(cha_id) = ch
            .get("chaId")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(chats) = ch.get("chats").and_then(|v| v.as_array()) else {
            continue;
        };
        for chat in chats {
            let Some(chat_obj) = chat.as_object() else {
                continue;
            };
            let is_stub = chat_obj.get("_stub").and_then(|v| v.as_bool()) == Some(true);
            let has_msg = chat_obj.get("message").map(|v| v.is_array()).unwrap_or(false);
            if is_stub && !has_msg {
                continue;
            }
            if let Some(chat_id) = chat_obj
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                out.insert(format!("{cha_id}\0{chat_id}"));
            }
        }
    }
    out
}

fn parse_obligation_entries(key: &str, bytes: &[u8]) -> Result<Vec<UnlistedChatPost>, String> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|e| format!("Corrupt {key} row: invalid JSON ({e})"))?;
    let Some(arr) = value.as_array() else {
        return Err(format!("Corrupt {key} row: expected JSON array"));
    };
    let now = now_ms();
    let mut entries = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(obj) = item.as_object() else {
            return Err(format!("Corrupt {key} row: expected entry object"));
        };
        let Some(cha_id) = obj
            .get("chaId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err(format!("Corrupt {key} row: missing chaId"));
        };
        let Some(chat_id) = obj
            .get("chatId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err(format!("Corrupt {key} row: missing chatId"));
        };
        let at = match obj.get("at") {
            Some(v) => v
                .as_i64()
                .or_else(|| v.as_f64().filter(|n| n.is_finite()).map(|n| n as i64))
                .ok_or_else(|| format!("Corrupt {key} row: invalid timestamp"))?,
            None => now,
        };
        let hash = match obj.get("hash") {
            Some(Value::Null) | None => None,
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => return Err(format!("Corrupt {key} row: invalid hash")),
        };
        let archived_at = match obj.get("archivedAt") {
            Some(Value::Null) | None => None,
            Some(v) => Some(
                v.as_i64()
                    .or_else(|| v.as_f64().filter(|n| n.is_finite()).map(|n| n as i64))
                    .ok_or_else(|| format!("Corrupt {key} row: invalid archivedAt"))?,
            ),
        };
        let archive_slot_index = match obj.get("archiveSlotIndex") {
            Some(Value::Null) | None => None,
            Some(v) => {
                let raw_idx = v
                    .as_u64()
                    .ok_or_else(|| format!("Corrupt {key} row: invalid archiveSlotIndex"))?;
                let idx = usize::try_from(raw_idx)
                    .map_err(|_| format!("Corrupt {key} row: invalid archiveSlotIndex"))?;
                Some(idx)
            }
        };
        entries.push(UnlistedChatPost {
            cha_id: cha_id.to_string(),
            chat_id: chat_id.to_string(),
            at,
            hash,
            archived_at,
            archive_slot_index,
        });
    }
    Ok(entries)
}

fn read_obligation_entries_from_db(db: &KvDb, key: &str) -> Result<Vec<UnlistedChatPost>, String> {
    let raw = db
        .kv_get(key)
        .map_err(|e| format!("Failed reading {key}: {e}"))?;
    let Some(bytes) = raw else {
        return Ok(Vec::new());
    };
    parse_obligation_entries(key, &bytes)
}

pub fn load_obligations(state: &Arc<AppState>) {
    let _ = ensure_obligations_loaded(state);
}

pub fn ensure_obligations_loaded(state: &AppState) -> Result<(), String> {
    let (need_unlisted, need_deleted) = {
        let cache = state.cache.lock().expect("cache lock");
        (
            !matches!(cache.unlisted_posts_state, ObligationLoadState::Loaded),
            !matches!(cache.deleted_chats_state, ObligationLoadState::Loaded),
        )
    };
    if !need_unlisted && !need_deleted {
        return Ok(());
    }

    let (unlisted_res, deleted_res) = {
        let db = state.db.lock().expect("db lock");
        (
            need_unlisted.then(|| read_obligation_entries_from_db(&db, UNLISTED_CHAT_POSTS_KEY)),
            need_deleted.then(|| read_obligation_entries_from_db(&db, DELETED_CHAT_IDS_KEY)),
        )
    };

    let mut cache = state.cache.lock().expect("cache lock");
    let mut first_err: Option<String> = None;

    if let Some(res) = unlisted_res {
        match res {
            Ok(posts) => {
                cache.unlisted_chat_posts.clear();
                for post in posts {
                    cache
                        .unlisted_chat_posts
                        .insert(format!("{}\0{}", post.cha_id, post.chat_id), post);
                }
                cache.unlisted_posts_state = ObligationLoadState::Loaded;
            }
            Err(err) => {
                cache.unlisted_posts_state = ObligationLoadState::ReadError(err.clone());
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }

    if let Some(res) = deleted_res {
        match res {
            Ok(entries) => {
                cache.deleted_chat_ids.clear();
                for entry in entries {
                    cache
                        .deleted_chat_ids
                        .insert(format!("{}\0{}", entry.cha_id, entry.chat_id), entry.at);
                }
                cache.deleted_chats_state = ObligationLoadState::Loaded;
            }
            Err(err) => {
                cache.deleted_chats_state = ObligationLoadState::ReadError(err.clone());
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }

    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

pub fn sync_unlisted_chat_posts_with_db(
    db: &KvDb,
    posts: &HashMap<String, UnlistedChatPost>,
) -> Result<(), String> {
    if posts.is_empty() {
        db.kv_del(UNLISTED_CHAT_POSTS_KEY)?;
        return Ok(());
    }
    let list: Vec<&UnlistedChatPost> = posts.values().collect();
    let encoded = serde_json::to_vec(&list)
        .map_err(|e| format!("serialize unlisted chat posts: {e}"))?;
    db.kv_set(UNLISTED_CHAT_POSTS_KEY, &encoded)
}

pub fn prune_deleted_chat_ids(deleted: &mut HashMap<String, i64>) {
    if deleted.len() <= DELETED_CHAT_IDS_CAP {
        return;
    }
    let mut entries: Vec<(String, i64)> = deleted.iter().map(|(k, &v)| (k.clone(), v)).collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    entries.truncate(DELETED_CHAT_IDS_CAP);
    *deleted = entries.into_iter().collect();
}

pub fn sync_deleted_chat_ids_with_db(
    db: &KvDb,
    deleted: &HashMap<String, i64>,
) -> Result<(), String> {
    if deleted.is_empty() {
        db.kv_del(DELETED_CHAT_IDS_KEY)?;
        return Ok(());
    }
    let mut list: Vec<UnlistedChatPost> = deleted
        .iter()
        .filter_map(|(k, &at)| {
            k.split_once('\0').map(|(cha_id, chat_id)| UnlistedChatPost {
                cha_id: cha_id.to_string(),
                chat_id: chat_id.to_string(),
                at,
                hash: None,
                archived_at: None,
                archive_slot_index: None,
            })
        })
        .collect();
    list.sort_by(|a, b| {
        b.at.cmp(&a.at)
            .then_with(|| a.cha_id.cmp(&b.cha_id))
            .then_with(|| a.chat_id.cmp(&b.chat_id))
    });
    list.truncate(DELETED_CHAT_IDS_CAP);
    let encoded = serde_json::to_vec(&list)
        .map_err(|e| format!("serialize deleted chat ids: {e}"))?;
    db.kv_set(DELETED_CHAT_IDS_KEY, &encoded)
}

fn extract_committed_chat_hashes(
    db_obj: &Value,
    target_posts: &HashMap<String, UnlistedChatPost>,
) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let targets: HashSet<&str> = target_posts
        .iter()
        .filter(|(_, p)| p.hash.as_deref().is_some_and(|h| !h.is_empty()))
        .map(|(k, _)| k.as_str())
        .collect();
    if targets.is_empty() {
        return out;
    }
    let Some(chars) = db_obj.get("characters").and_then(|v| v.as_array()) else {
        return out;
    };
    for ch in chars {
        let Some(cha_id) = ch
            .get("chaId")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(chats) = ch.get("chats").and_then(|v| v.as_array()) else {
            continue;
        };
        for chat in chats {
            let Some(chat_obj) = chat.as_object() else {
                continue;
            };
            let is_stub = chat_obj.get("_stub").and_then(|v| v.as_bool()) == Some(true);
            let has_msg = chat_obj.get("message").map(|v| v.is_array()).unwrap_or(false);
            if is_stub && !has_msg {
                continue;
            }
            if let Some(chat_id) = chat_obj
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                let key = format!("{cha_id}\0{chat_id}");
                if targets.contains(key.as_str()) {
                    out.insert(key, compute_chat_content_hash(chat));
                }
            }
        }
    }
    out
}

pub fn find_removed_unlisted_chats(
    state: &AppState,
    previous: Option<&Value>,
    next: &Value,
) -> HashSet<String> {
    let Some(previous) = previous else {
        return HashSet::new();
    };
    let cache = state.cache.lock().expect("cache lock");
    if cache.unlisted_chat_posts.is_empty() {
        return HashSet::new();
    }
    let archived: HashSet<_> = archived_stubs_of(next).into_iter().map(|s| s.cha_id).collect();
    let is_listed = |db: &Value, post: &UnlistedChatPost| {
        db.get("characters")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|char| char.get("chaId").and_then(Value::as_str) == Some(post.cha_id.as_str()))
            .filter_map(|char| char.get("chats").and_then(Value::as_array))
            .flatten()
            .any(|chat| chat.get("id").and_then(Value::as_str) == Some(post.chat_id.as_str()))
    };
    cache
        .unlisted_chat_posts
        .iter()
        .filter(|(_, post)| {
            !archived.contains(&post.cha_id) && is_listed(previous, post) && !is_listed(next, post)
        })
        .map(|(key, _)| key.clone())
        .collect()
}

pub fn compute_root_commit_obligations(
    full_db: &Value,
    prev_committed: &HashSet<String>,
    prev_unlisted: &HashMap<String, UnlistedChatPost>,
    prev_deleted: &HashMap<String, i64>,
    now: i64,
    legacy_snapshots: &HashMap<String, Value>,
    removed_unlisted: Option<&HashSet<String>>,
) -> (
    HashSet<String>,
    HashMap<String, UnlistedChatPost>,
    HashMap<String, i64>,
) {
    let mut next_committed = extract_committed_chat_ids(full_db);
    let committed_hashes = extract_committed_chat_hashes(full_db, prev_unlisted);

    let mut next_unlisted = HashMap::new();
    for (k, post) in prev_unlisted {
        if removed_unlisted.is_some_and(|keys| keys.contains(k)) {
            continue;
        }
        let mut committed_matches = false;
        let mut next_post = post.clone();
        if let (Some(actual), Some(expected)) = (
            committed_hashes.get(k),
            post.hash.as_deref().filter(|h| !h.is_empty()),
        ) {
            if expected.starts_with("v2:") {
                committed_matches = actual == expected;
            } else if let Some(snapshot) = legacy_snapshots.get(k) {
                if validate_unlisted_chat_snapshot(snapshot, post) {
                    let upgraded_hash = compute_chat_content_hash(snapshot);
                    committed_matches = actual == &upgraded_hash;
                    next_post.hash = Some(upgraded_hash);
                }
            }
        }
        if !committed_matches {
            next_unlisted.insert(k.clone(), next_post);
            next_committed.remove(k);
        }
    }

    let archived_chars: HashSet<String> = archived_stubs_of(full_db)
        .into_iter()
        .map(|s| s.cha_id)
        .collect();
    let mut next_deleted = prev_deleted.clone();
    next_deleted.retain(|k, _| {
        !next_committed.contains(k)
            && !k.strip_prefix("*\0").is_some_and(|cid| {
                let suffix = format!("\0{cid}");
                next_committed.iter().any(|ck| ck.ends_with(&suffix))
            })
    });
    for key in prev_committed.iter().chain(removed_unlisted.into_iter().flatten()) {
        if !next_committed.contains(key) && !next_unlisted.contains_key(key) {
            if let Some((cha_id, _)) = key.split_once('\0') {
                if !archived_chars.contains(cha_id) {
                    next_deleted.insert(key.clone(), now);
                }
            }
        }
    }
    prune_deleted_chat_ids(&mut next_deleted);
    (next_committed, next_unlisted, next_deleted)
}

pub fn has_committed_chat(
    committed: &HashSet<String>,
    owner_char_id: Option<&str>,
    chat_id: &str,
) -> bool {
    match owner_char_id.filter(|s| !s.is_empty()) {
        Some(cha_id) => committed.contains(&format!("{cha_id}\0{chat_id}")),
        None => {
            let suffix = format!("\0{chat_id}");
            committed.iter().any(|k| k.ends_with(&suffix))
        }
    }
}

pub fn has_deleted_chat_evidence(
    deleted: &HashMap<String, i64>,
    owner_char_id: Option<&str>,
    chat_id: &str,
) -> bool {
    match owner_char_id.filter(|s| !s.is_empty()) {
        Some(cha_id) => deleted.contains_key(&format!("{cha_id}\0{chat_id}")),
        None => {
            let suffix = format!("\0{chat_id}");
            let mut matches = deleted.keys().filter(|k| {
                k.ends_with(&suffix) && !k.starts_with("*\0")
            });
            matches.next().is_some() && matches.next().is_none()
        }
    }
}

fn init_chat_store_with_cache_inner(
    cache: &mut crate::state::DbRuntimeCache,
    db_obj: &mut Value,
    committed_override: Option<HashSet<String>>,
    fallback_bodies: Option<&HashMap<String, Value>>,
    store_body: fn(&mut Value) -> Value,
) {
    let previous = cache.full_chat_store.take();
    let mut store: FullChatStore = HashMap::new();
    let mut committed: HashSet<String> = HashSet::new();

    if let Some(chars) = db_obj.get_mut("characters").and_then(|v| v.as_array_mut()) {
        for ch in chars {
            let Some(c_obj) = ch.as_object_mut() else {
                continue;
            };
            let Some(cha_id) = c_obj
                .get("chaId")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
            else {
                continue;
            };
            let Some(chats) = c_obj.get_mut("chats").and_then(|v| v.as_array_mut()) else {
                continue;
            };
            let mut char_chats = HashMap::new();
            for chat in chats {
                let Some(chat_obj) = chat.as_object_mut() else {
                    continue;
                };
                let is_stub = chat_obj.get("_stub").and_then(|v| v.as_bool()) == Some(true);
                let has_msg = chat_obj
                    .get("message")
                    .map(|v| v.is_array())
                    .unwrap_or(false);
                if is_stub && !has_msg {
                    continue;
                }
                if is_stub && has_msg {
                    chat_obj.shift_remove("_stub");
                }
                let chat_id = match chat_obj
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    Some(id) => id.to_string(),
                    None => {
                        let id = uuid::Uuid::new_v4().to_string();
                        chat_obj.insert("id".to_string(), Value::String(id.clone()));
                        id
                    }
                };
                committed.insert(format!("{cha_id}\0{chat_id}"));
                char_chats.insert(chat_id, StoredChat::new(store_body(chat)));
            }
            if !char_chats.is_empty() {
                store.insert(cha_id, char_chats);
            }
        }
    }
    cache.committed_chat_ids = committed_override.unwrap_or(committed);
    cache.committed_chats_loaded = true;

    if !cache.unlisted_chat_posts.is_empty() {
        let archived: HashSet<String> = archived_stubs_of(db_obj)
            .into_iter()
            .map(|s| s.cha_id)
            .collect();
        let keys: Vec<String> = cache.unlisted_chat_posts.keys().cloned().collect();
        for k in keys {
            let post = &cache.unlisted_chat_posts[&k];
            if archived.contains(&post.cha_id) {
                continue;
            }
            let carried = previous
                .as_ref()
                .and_then(|p| p.get(&post.cha_id))
                .and_then(|m| m.get(&post.chat_id))
                .filter(|body| validate_unlisted_chat_snapshot(&body.value, post))
                .cloned()
                .or_else(|| {
                    fallback_bodies
                        .and_then(|fb| fb.get(&k))
                        .filter(|body| validate_unlisted_chat_snapshot(body, post))
                        .map(|body| StoredChat::new(body.clone()))
                });
            if let Some(body) = carried {
                store
                    .entry(post.cha_id.clone())
                    .or_default()
                    .insert(post.chat_id.clone(), body);
            } else if let Some(char_chats) = store.get_mut(&post.cha_id) {
                char_chats.remove(&post.chat_id);
            }
        }
    }

    if !cache.pending_activations.is_empty() {
        let listed: HashSet<String> = db_obj
            .get("characters")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| c.get("chaId").and_then(|v| v.as_str()).map(|s| s.to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let stub_at: HashMap<String, i64> = archived_stubs_of(db_obj)
            .into_iter()
            .map(|s| (s.cha_id, s.archived_at))
            .collect();
        let keys: Vec<String> = cache.pending_activations.keys().cloned().collect();
        for cha_id in keys {
            let archived_at = cache.pending_activations[&cha_id];
            if listed.contains(&cha_id) || stub_at.get(&cha_id).copied() != Some(archived_at) {
                cache.pending_activations.remove(&cha_id);
                cache.pending_activation_slots.remove(&cha_id);
                continue;
            }
            if let Some(prev_chats) = previous.as_ref().and_then(|p| p.get(&cha_id)) {
                store.insert(cha_id, prev_chats.clone());
            }
        }
    }

    cache.full_chat_store = Some(store);
}

pub fn init_chat_store_with_cache(
    cache: &mut crate::state::DbRuntimeCache,
    db_obj: &mut Value,
) {
    init_chat_store_with_cache_inner(cache, db_obj, None, None, |chat| chat.clone());
}

pub fn init_chat_store_with_cache_with_fallbacks(
    cache: &mut crate::state::DbRuntimeCache,
    mut db_obj: Value,
    fallback_bodies: Option<&HashMap<String, Value>>,
) {
    init_chat_store_with_cache_inner(cache, &mut db_obj, None, fallback_bodies, std::mem::take);
}

fn load_active_unlisted_chat_bodies(
    state: &AppState,
    archived: &HashSet<String>,
) -> Result<Vec<(String, String, Option<Value>)>, String> {
    let posts: Vec<UnlistedChatPost> = {
        let cache = state.cache.lock().expect("cache lock");
        cache
            .unlisted_chat_posts
            .values()
            .filter(|p| !archived.contains(&p.cha_id))
            .cloned()
            .collect()
    };
    if posts.is_empty() {
        return Ok(Vec::new());
    }
    let db = state.db.lock().expect("db lock");
    let mut out = Vec::with_capacity(posts.len());
    for p in posts {
        let Some(raw) = db.kv_get(&unlisted_chat_body_key(&p.cha_id, &p.chat_id))? else {
            out.push((p.cha_id, p.chat_id, None));
            continue;
        };
        let valid = serde_json::from_slice::<Value>(&raw)
            .ok()
            .filter(|val| validate_unlisted_chat_snapshot(val, &p));
        out.push((p.cha_id, p.chat_id, valid));
    }
    Ok(out)
}

pub fn init_chat_store_from_disk(state: &AppState, mut db_obj: Value) -> Value {
    let _ = ensure_obligations_loaded(state);
    let root_committed = extract_committed_chat_ids(&db_obj);
    let has_unmerged = {
        let db = state.db.lock().expect("db lock");
        !find_unmerged_archived_chats(&db, &db_obj).is_empty()
    };
    if has_unmerged {
        let db = state.db.lock().expect("db lock");
        let mut cache = state.cache.lock().expect("cache lock");
        match restore_archived_chats_for_disk(
            &db,
            &db_obj,
            "load",
            &mut cache.reported_unresolved_archive_chats,
        ) {
            Ok(restored) => db_obj = restored,
            Err(e) => {
                eprintln!("[Archive] load: could not restore chats from archive rows: {e}");
            }
        }
    }
    let archived: HashSet<String> = archived_stubs_of(&db_obj)
        .into_iter()
        .map(|s| s.cha_id)
        .collect();
    let persisted_unlisted_bodies = load_active_unlisted_chat_bodies(state, &archived);
    let mut cache = state.cache.lock().expect("cache lock");
    init_chat_store_with_cache_inner(&mut cache, &mut db_obj, Some(root_committed), None, |chat| {
        chat.clone()
    });
    match persisted_unlisted_bodies {
        Ok(entries) => {
            if !entries.is_empty() {
                let store = cache.full_chat_store.get_or_insert_with(HashMap::new);
                for (cha_id, chat_id, body_opt) in entries {
                    if let Some(body) = body_opt {
                        store
                            .entry(cha_id)
                            .or_default()
                            .insert(chat_id, StoredChat::new(body));
                    } else if let Some(char_chats) = store.get_mut(&cha_id) {
                        char_chats.remove(&chat_id);
                    }
                }
            }
        }
        Err(e) => {
            eprintln!("[Storage] init_chat_store_from_disk: failed loading unlisted snapshots: {e}");
            let clear_keys: Vec<(String, String)> = cache
                .unlisted_chat_posts
                .values()
                .filter(|p| !archived.contains(&p.cha_id))
                .map(|p| (p.cha_id.clone(), p.chat_id.clone()))
                .collect();
            if let Some(store) = cache.full_chat_store.as_mut() {
                for (cha_id, chat_id) in clear_keys {
                    if let Some(char_chats) = store.get_mut(&cha_id) {
                        char_chats.remove(&chat_id);
                    }
                }
            }
        }
    }
    db_obj
}

pub async fn ensure_chat_store_for_read(state: &AppState) -> Result<(), String> {
    if state.cache.lock().expect("cache lock").full_chat_store.is_some() {
        return Ok(());
    }
    let _queue = state.storage_queue.lock().await;
    ensure_chat_store(state)
}

pub fn ensure_chat_store(state: &AppState) -> Result<(), String> {
    if state
        .cache
        .lock()
        .expect("cache lock")
        .full_chat_store
        .is_some()
    {
        return Ok(());
    }
    migrate_remote_blocks_if_needed(state)?;
    if state
        .cache
        .lock()
        .expect("cache lock")
        .full_chat_store
        .is_some()
    {
        return Ok(());
    }
    let raw_opt = {
        let db = state.db.lock().expect("db lock");
        db.kv_get(DB_BLOB_KEY)?
    };
    let Some(raw) = raw_opt else {
        ensure_obligations_loaded(state)?;
        let persisted_unlisted_bodies = load_active_unlisted_chat_bodies(state, &HashSet::new())?;
        let mut cache = state.cache.lock().expect("cache lock");
        if cache.full_chat_store.is_none() {
            cache.full_chat_store = Some(HashMap::new());
        }
        if !persisted_unlisted_bodies.is_empty() {
            let store = cache.full_chat_store.get_or_insert_with(HashMap::new);
            for (cha_id, chat_id, body_opt) in persisted_unlisted_bodies {
                if let Some(body) = body_opt {
                    store
                        .entry(cha_id)
                        .or_default()
                        .insert(chat_id, StoredChat::new(body));
                } else if let Some(char_chats) = store.get_mut(&cha_id) {
                    char_chats.remove(&chat_id);
                }
            }
        }
        cache.committed_chat_ids.clear();
        cache.committed_chats_loaded = true;
        return Ok(());
    };
    let db_obj = decode_database_with_persistent_chat_ids(state, raw, true)?;
    if state
        .cache
        .lock()
        .expect("cache lock")
        .full_chat_store
        .is_some()
    {
        return Ok(());
    }
    init_chat_store_from_disk(state, db_obj);
    Ok(())
}

pub fn strip_chats_from_db(db_obj: &Value) -> Value {
    fn map_array_field(value: &Value, field: &str, transform: impl Fn(&Value) -> Value) -> Value {
        let Some(obj) = value.as_object() else {
            return value.clone();
        };
        // Replace the array in place in the key order used by the encoded ETag,
        // without first cloning the histories that will be discarded.
        Value::Object(
            obj.iter()
                .map(|(key, value)| {
                    let next = match (key == field, value) {
                        (true, Value::Array(items)) => {
                            Value::Array(items.iter().map(&transform).collect())
                        }
                        _ => value.clone(),
                    };
                    (key.clone(), next)
                })
                .collect(),
        )
    }

    map_array_field(db_obj, "characters", |character| {
        map_array_field(character, "chats", chat_to_stub)
    })
}

pub fn strip_database_for_client(
    state: &AppState,
    db_obj: &Value,
    reconcile_manifests: bool,
) -> Result<Value, String> {
    let chat_stripped = strip_chats_from_db(db_obj);
    let mut db = state.db.lock().expect("db lock");
    let mut manifests = state.asset_manifests.lock().expect("manifests lock");
    let mode = if reconcile_manifests {
        StripActivateMode::Reconcile
    } else {
        StripActivateMode::True
    };
    strip_asset_manifests(&chat_stripped, &mut manifests, &mut db, mode)
}

pub fn strip_database_for_client_staged(
    state: &AppState,
    db_obj: &Value,
    reconcile_manifests: bool,
) -> Result<(Value, Vec<crate::asset_manifests::StagedManifestOp>), String> {
    let chat_stripped = strip_chats_from_db(db_obj);
    let db = state.db.lock().expect("db lock");
    let manifests = state.asset_manifests.lock().expect("manifests lock");
    let mode = if reconcile_manifests {
        StripActivateMode::Reconcile
    } else {
        StripActivateMode::True
    };
    crate::asset_manifests::strip_asset_manifests_staged(&chat_stripped, &manifests, &db, mode)
}

pub fn reassemble_full_db(
    stripped_db: &Value,
    full_chat_store: Option<&FullChatStore>,
) -> Value {
    let Some(store) = full_chat_store else {
        return stripped_db.clone();
    };
    let Some(obj) = stripped_db.as_object() else {
        return stripped_db.clone();
    };
    let Some(chars) = obj.get("characters").and_then(|v| v.as_array()) else {
        return stripped_db.clone();
    };
    let mut out = obj.clone();
    let full_chars: Vec<Value> = chars
        .iter()
        .map(|ch| {
            let Some(c_obj) = ch.as_object() else {
                return ch.clone();
            };
            let Some(cha_id) = c_obj.get("chaId").and_then(|v| v.as_str()) else {
                return ch.clone();
            };
            let Some(chats) = c_obj.get("chats").and_then(|v| v.as_array()) else {
                return ch.clone();
            };
            let Some(char_chats) = store.get(cha_id) else {
                return ch.clone();
            };
            let full_chats: Vec<Value> = chats
                .iter()
                .map(|chat| {
                    let is_stub = chat.get("_stub").and_then(|v| v.as_bool()) == Some(true);
                    let cid = chat.get("id").and_then(|v| v.as_str());
                    if is_stub {
                        if let Some(id) = cid.filter(|s| !s.is_empty()) {
                            return merge_chat_stub_with_full_chat(
                                chat,
                                char_chats.get(id).map(|s| &s.value),
                            );
                        }
                    }
                    chat.clone()
                })
                .collect();
            let mut next_c = c_obj.clone();
            next_c.insert("chats".to_string(), Value::Array(full_chats));
            Value::Object(next_c)
        })
        .collect();
    out.insert("characters".to_string(), Value::Array(full_chars));
    Value::Object(out)
}

pub fn hydrate_database_for_disk(
    state: &AppState,
    client_db: &Value,
    full_chat_store: Option<&FullChatStore>,
) -> Result<Value, String> {
    let chats_hydrated = reassemble_full_db(client_db, full_chat_store);
    let db = state.db.lock().expect("db lock");
    let mut manifests = state.asset_manifests.lock().expect("manifests lock");
    hydrate_asset_manifests(chats_hydrated, &mut manifests, db.conn())
}

pub async fn load_db_cache_if_missing(state: &Arc<AppState>, create_backup: bool) -> Result<bool, String> {
    let db_hex = db_hex_key();
    if state
        .cache
        .lock()
        .expect("cache lock")
        .db_cache
        .contains_key(&db_hex)
    {
        return Ok(true);
    }

    // Flush any cold-mode chat store changes first so rebuilding fullChatStore doesn't drop them.
    let has_pending = state
        .cache
        .lock()
        .expect("cache lock")
        .save_timer_gens
        .contains_key(&db_hex);
    if has_pending {
        flush_pending_db(state, "load_db_cache").await?;
    }

    let raw_opt = {
        let db = state.db.lock().expect("db lock");
        db.kv_get(DB_BLOB_KEY)?
    };
    let Some(raw) = raw_opt else {
        return Ok(false);
    };

    let decoded = decode_database_with_persistent_chat_ids(state, raw, create_backup)?;
    let full_db = init_chat_store_from_disk(state, decoded);
    let stripped = normalize_json(&strip_database_for_client(state, &full_db, true)?);
    let mut cache = state.cache.lock().expect("cache lock");
    cache.db_cache.insert(db_hex, stripped);
    Ok(true)
}

pub fn ensure_committed_chat_ids_loaded(state: &AppState) -> Result<(), String> {
    if state
        .cache
        .lock()
        .expect("cache lock")
        .committed_chats_loaded
    {
        return Ok(());
    }
    ensure_chat_store(state)?;
    if state
        .cache
        .lock()
        .expect("cache lock")
        .committed_chats_loaded
    {
        return Ok(());
    }
    let raw_opt = {
        let db = state.db.lock().expect("db lock");
        db.kv_get(DB_BLOB_KEY)?
    };
    let committed = if let Some(raw) = raw_opt {
        let mut db_obj = decode_risu_save(&raw)?;
        let _ = normalize_orphan_folder_ids(&mut db_obj);
        extract_committed_chat_ids(&db_obj)
    } else {
        HashSet::new()
    };
    let mut cache = state.cache.lock().expect("cache lock");
    cache.committed_chat_ids = committed;
    cache.committed_chats_loaded = true;
    Ok(())
}

/// Ensure any acknowledged in-memory chat writes reach durable storage before
/// marking a completed model job claimed.
pub async fn flush_pending_db_for_claim(
    state: &Arc<AppState>,
    is_main: bool,
    owner_char_id: Option<&str>,
    chat_id: &str,
    claim_reason: Option<&str>,
    claim_owner_char_id: Option<&str>,
) -> Result<(), (axum::http::StatusCode, Option<&'static str>, String)> {
    if state.cache.lock().expect("cache lock").import_in_progress {
        return Err((
            axum::http::StatusCode::CONFLICT,
            None,
            "Another import is already in progress".to_string(),
        ));
    }
    let _queue = state.storage_queue.lock().await;
    if state.cache.lock().expect("cache lock").import_in_progress {
        return Err((
            axum::http::StatusCode::CONFLICT,
            None,
            "Another import is already in progress".to_string(),
        ));
    }
    flush_pending_db(state, "model-job-claim")
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, None, e))?;

    ensure_obligations_loaded(state)
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, None, e))?;
    if is_main {
        ensure_committed_chat_ids_loaded(state)
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, None, e))?;
    }

    let caller_owner = claim_owner_char_id.filter(|s| !s.is_empty());
    let staged = {
        let cache = state.cache.lock().expect("cache lock");
        if let Some(ref failure) = cache.root_persist_failure {
            return Err((
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                None,
                format!(
                    "Refusing claim after persist failure ({}): {}",
                    failure.source, failure.message
                ),
            ));
        }
        if is_main {
            let matching_keys: Vec<String> = match owner_char_id.filter(|s| !s.is_empty()) {
                Some(cha_id) => {
                    let k = format!("{cha_id}\0{chat_id}");
                    cache
                        .unlisted_chat_posts
                        .contains_key(&k)
                        .then_some(k)
                        .into_iter()
                        .collect()
                }
                None => cache
                    .unlisted_chat_posts
                    .iter()
                    .filter(|(_, post)| post.chat_id == chat_id)
                    .map(|(k, _)| k.clone())
                    .collect(),
            };
            if !matching_keys.is_empty() && claim_reason != Some("chat-deleted") {
                return Err((
                    axum::http::StatusCode::CONFLICT,
                    None,
                    "Chat is not yet listed in the persisted root database".to_string(),
                ));
            }
            if claim_reason == Some("missing-chat") {
                if has_committed_chat(&cache.committed_chat_ids, owner_char_id, chat_id) {
                    return Err((
                        axum::http::StatusCode::CONFLICT,
                        None,
                        "Chat still exists in the persisted root database; client recovery must refresh database".to_string(),
                    ));
                }
                if !has_deleted_chat_evidence(&cache.deleted_chat_ids, owner_char_id, chat_id) {
                    return Err((
                        axum::http::StatusCode::CONFLICT,
                        None,
                        "Chat has no durable deletion evidence on server".to_string(),
                    ));
                }
                None
            } else if claim_reason == Some("chat-deleted") {
                if let Some(cha_id) = owner_char_id.filter(|s| !s.is_empty()) {
                    if let Some(caller) = caller_owner {
                        if caller != cha_id {
                            return Err((
                                axum::http::StatusCode::CONFLICT,
                                Some("CLAIM_OWNER_MISMATCH"),
                                "Deleting character does not match job owner".to_string(),
                            ));
                        }
                    }
                    let unlisted_dirty = !matching_keys.is_empty();
                    let mut next_unlisted = cache.unlisted_chat_posts.clone();
                    let mut removed_body_keys = Vec::new();
                    for k in &matching_keys {
                        if let Some(post) = next_unlisted.remove(k) {
                            removed_body_keys.push(unlisted_chat_body_key(&post.cha_id, &post.chat_id));
                        }
                    }
                    let mut next_deleted = cache.deleted_chat_ids.clone();
                    next_deleted.insert(format!("{cha_id}\0{chat_id}"), now_ms());
                    prune_deleted_chat_ids(&mut next_deleted);
                    Some((unlisted_dirty, next_unlisted, next_deleted, removed_body_keys))
                } else {
                    let suffix = format!("\0{chat_id}");
                    let mut candidates: HashSet<String> = HashSet::new();
                    for post in cache.unlisted_chat_posts.values() {
                        if post.chat_id == chat_id && !post.cha_id.is_empty() && post.cha_id != "*" {
                            candidates.insert(post.cha_id.clone());
                        }
                    }
                    for k in &cache.committed_chat_ids {
                        if let Some(cha_id) = k.strip_suffix(&suffix).filter(|s| !s.is_empty() && *s != "*") {
                            candidates.insert(cha_id.to_string());
                        }
                    }
                    for k in cache.deleted_chat_ids.keys() {
                        if let Some(cha_id) = k.strip_suffix(&suffix).filter(|s| !s.is_empty() && *s != "*") {
                            candidates.insert(cha_id.to_string());
                        }
                    }
                    if candidates.len() > 1 {
                        return Err((
                            axum::http::StatusCode::CONFLICT,
                            None,
                            "Ownerless chat-deleted claim is ambiguous across multiple characters".to_string(),
                        ));
                    }
                    if let Some(resolved_cha_id) = candidates.into_iter().next() {
                        if let Some(caller) = caller_owner {
                            if caller != resolved_cha_id {
                                return Err((
                                    axum::http::StatusCode::CONFLICT,
                                    Some("CLAIM_OWNER_MISMATCH"),
                                    "Ownerless chat-deleted claim owner does not match server chat owner".to_string(),
                                ));
                            }
                        }
                        let resolved_key = format!("{resolved_cha_id}\0{chat_id}");
                        let mut next_unlisted = cache.unlisted_chat_posts.clone();
                        let mut removed_body_keys = Vec::new();
                        let unlisted_dirty = if let Some(post) = next_unlisted.remove(&resolved_key) {
                            removed_body_keys.push(unlisted_chat_body_key(&post.cha_id, &post.chat_id));
                            true
                        } else {
                            false
                        };
                        let mut next_deleted = cache.deleted_chat_ids.clone();
                        next_deleted.insert(resolved_key, now_ms());
                        prune_deleted_chat_ids(&mut next_deleted);
                        Some((unlisted_dirty, next_unlisted, next_deleted, removed_body_keys))
                    } else {
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some((unlisted_dirty, next_unlisted, next_deleted, removed_body_keys)) = staged {
        {
            let mut db = state.db.lock().expect("db lock");
            db.with_transaction(|tx_db| {
                if unlisted_dirty {
                    sync_unlisted_chat_posts_with_db(tx_db, &next_unlisted)?;
                }
                for body_key in &removed_body_keys {
                    tx_db.kv_del(body_key)?;
                }
                sync_deleted_chat_ids_with_db(tx_db, &next_deleted)?;
                Ok(())
            })
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, None, e))?;
        }
        let mut cache = state.cache.lock().expect("cache lock");
        if unlisted_dirty {
            cache.unlisted_chat_posts = next_unlisted;
            cache.unlisted_posts_state = ObligationLoadState::Loaded;
        }
        cache.deleted_chat_ids = next_deleted;
        cache.deleted_chats_state = ObligationLoadState::Loaded;
    }
    Ok(())
}

/// For callers outside the storage write queue.
pub async fn queue_db_flush(state: &Arc<AppState>, source: &str) -> Result<(), String> {
    let _queue = state.storage_queue.lock().await;
    flush_pending_db(state, source).await
}

/// The caller holds the storage queue across flushing and any dependent cache work.
pub async fn flush_pending_db(state: &Arc<AppState>, source: &str) -> Result<(), String> {
    let _flush_guard = state.flush_lock.lock().await;
    let db_hex = db_hex_key();
    let has_timer = state
        .cache
        .lock()
        .expect("cache lock")
        .save_timer_gens
        .contains_key(&db_hex);
    if !has_timer {
        return Ok(());
    }
    write_pending_db(state, source, None).await
}

pub async fn write_pending_db(
    state: &Arc<AppState>,
    source: &str,
    patched_root: Option<(&Value, &HashSet<String>)>,
) -> Result<(), String> {
    let db_hex = db_hex_key();
    let (cold, has_full_chat_store) = {
        let mut cache = state.cache.lock().expect("cache lock");
        cache.save_timer_gens.remove(&db_hex);
        let cold = !cache.db_cache.contains_key(&db_hex);
        let has_store = cache
            .full_chat_store
            .as_ref()
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        (cold, has_store)
    };

    let persist_res: Result<bool, String> = if !cold {
        persist_db_cache_with_chats(state, &db_hex, DB_BLOB_KEY, patched_root)
            .await
            .map(|()| true)
    } else if has_full_chat_store {
        async {
            ensure_obligations_loaded(state)?;
            let raw_opt = {
                let db = state.db.lock().expect("db lock");
                db.kv_get(DB_BLOB_KEY)?
            };
            if let Some(raw) = raw_opt {
                let db_obj = tokio::task::spawn_blocking(move || {
                    let decoded = decode_risu_save(&raw)?;
                    Ok::<Value, String>(normalize_json(&decoded))
                })
                .await
                .map_err(|e| format!("cold decode task panicked: {e}"))??;
                let stripped = strip_database_for_client(state, &db_obj, true)?;
                let store_clone = state
                    .cache
                    .lock()
                    .expect("cache lock")
                    .full_chat_store
                    .clone();
                let full_db = hydrate_database_for_disk(state, &stripped, store_clone.as_ref())?;
                let (full_db, encoded) = tokio::task::spawn_blocking(move || {
                    let encoded = encode_risu_save_legacy(&full_db, false)?;
                    Ok::<(Value, Vec<u8>), String>((full_db, encoded))
                })
                .await
                .map_err(|e| format!("cold encode task panicked: {e}"))??;
                let legacy_targets = {
                    let cache = state.cache.lock().expect("cache lock");
                    unlisted_snapshot_targets(&cache.unlisted_chat_posts, true)
                };
                let legacy_snapshots = load_unlisted_chat_snapshots(state, &legacy_targets)?;
                let (next_committed, next_unlisted, next_deleted, retired_unlisted_keys) = {
                    let cache = state.cache.lock().expect("cache lock");
                    let prev_committed = if cache.committed_chats_loaded {
                        cache.committed_chat_ids.clone()
                    } else {
                        extract_committed_chat_ids(&db_obj)
                    };
                    let (nc, nu, nd) = compute_root_commit_obligations(
                        &full_db,
                        &prev_committed,
                        &cache.unlisted_chat_posts,
                        &cache.deleted_chat_ids,
                        now_ms(),
                        &legacy_snapshots,
                        None,
                    );
                    let retired: Vec<String> = cache
                        .unlisted_chat_posts
                        .iter()
                        .filter(|(k, _)| !nu.contains_key(*k))
                        .map(|(_, post)| unlisted_chat_body_key(&post.cha_id, &post.chat_id))
                        .collect();
                    (nc, nu, nd, retired)
                };
                {
                    let mut db = state.db.lock().expect("db lock");
                    db.with_transaction(|tx_db| {
                        tx_db.kv_set(DB_BLOB_KEY, &encoded)?;
                        sync_unlisted_chat_posts_with_db(tx_db, &next_unlisted)?;
                        for body_key in &retired_unlisted_keys {
                            tx_db.kv_del(body_key)?;
                        }
                        sync_deleted_chat_ids_with_db(tx_db, &next_deleted)?;
                        Ok(())
                    })?;
                }
                {
                    let mut cache = state.cache.lock().expect("cache lock");
                    cache.committed_chat_ids = next_committed;
                    cache.committed_chats_loaded = true;
                    cache.unlisted_chat_posts = next_unlisted;
                    cache.deleted_chat_ids = next_deleted;
                    cache.unlisted_posts_state = ObligationLoadState::Loaded;
                    cache.deleted_chats_state = ObligationLoadState::Loaded;
                }
                Ok(true)
            } else {
                Ok(false)
            }
        }
        .await
    } else {
        Ok(false)
    };

    match persist_res {
        Ok(did_persist) => {
            if did_persist {
                clear_persist_failure(state);
                let mut db = state.db.lock().expect("db lock");
                let mut cache = state.cache.lock().expect("cache lock");
                let mut bt = cache.last_backup_time;
                let mut st = cache.last_snapshot_stamp;
                let rk = cache.restoring_snapshot_key.clone();
                let pk = cache.pre_import_snapshot_key.clone();
                if let Err(e) = create_backup_and_rotate(
                    &mut db,
                    false,
                    &mut bt,
                    &mut st,
                    rk.as_deref(),
                    pk.as_deref(),
                ) {
                    eprintln!("[{source}] Backup rotation failed: {e}");
                }
                cache.last_backup_time = bt;
                cache.last_snapshot_stamp = st;
            }
            Ok(())
        }
        Err(err) => {
            eprintln!("[{source}] Error saving database.bin: {err}");
            record_persist_failure(state, &err, None, source);
            let should_retry = {
                let cache = state.cache.lock().expect("cache lock");
                let armed = cache.save_timer_gens.contains_key(&db_hex);
                !armed && (cold || cache.db_cache.contains_key(&db_hex))
            };
            if should_retry {
                schedule_database_persist(state, format!("{source}:retry"), persist_retry_ms());
            }
            Err(err)
        }
    }
}

async fn persist_db_cache_with_chats(
    state: &Arc<AppState>,
    file_path: &str,
    decoded_key: &str,
    patched_root: Option<(&Value, &HashSet<String>)>,
) -> Result<(), String> {
    let cached_root = if patched_root.is_none() {
        state
            .cache
            .lock()
            .expect("cache lock")
            .db_cache
            .get(file_path)
            .cloned()
    } else {
        None
    };
    let Some(stripped_db) = patched_root.map(|(db, _)| db).or(cached_root.as_ref()) else {
        return Ok(());
    };
    let started = Instant::now();
    if decoded_key == DB_BLOB_KEY {
        ensure_obligations_loaded(state)?;
        ensure_committed_chat_ids_loaded(state)?;
    }
    ensure_chat_store(state)?;
    let store_clone = state
        .cache
        .lock()
        .expect("cache lock")
        .full_chat_store
        .clone();
    let mut full_db = hydrate_database_for_disk(state, stripped_db, store_clone.as_ref())?;
    drop(store_clone);

    if decoded_key == DB_BLOB_KEY {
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
                "persist aborted: {} chat(s) lost _stub flag without upgrade — would silently strip messages on disk. sample=[{}]",
                losses.len(),
                sample.join(", ")
            );
            record_persist_failure(state, &msg, None, "persistDbCacheWithChats:stub-flag-loss");
            if patched_root.is_none() {
                state
                    .cache
                    .lock()
                    .expect("cache lock")
                    .db_cache
                    .remove(file_path);
            }
            return Err(msg);
        }

        let has_unmerged = {
            let db = state.db.lock().expect("db lock");
            !find_unmerged_archived_chats(&db, &full_db).is_empty()
        };
        if has_unmerged {
            let db = state.db.lock().expect("db lock");
            let mut cache = state.cache.lock().expect("cache lock");
            match restore_archived_chats_for_disk(
                &db,
                &full_db,
                "persist",
                &mut cache.reported_unresolved_archive_chats,
            ) {
                Ok(restored) => full_db = restored,
                Err(e) => {
                    let msg = format!(
                        "persist aborted: a deactivated character's archive row is unreadable — {e}"
                    );
                    drop(cache);
                    drop(db);
                    record_persist_failure(
                        state,
                        &msg,
                        None,
                        "persistDbCacheWithChats:archive-unreadable",
                    );
                    if patched_root.is_none() {
                        state
                            .cache
                            .lock()
                            .expect("cache lock")
                            .db_cache
                            .remove(file_path);
                    }
                    return Err(msg);
                }
            }
        }
    }

    if decoded_key == DB_BLOB_KEY {
        assign_missing_chat_ids(&mut full_db);
    }
    let (full_db, data) = tokio::task::spawn_blocking(move || {
        let encoded = encode_risu_save_legacy(&full_db, false)?;
        Ok::<(Value, Vec<u8>), String>((full_db, encoded))
    })
    .await
    .map_err(|e| format!("persist encode task panicked: {e}"))??;
    if decoded_key == DB_BLOB_KEY {
        let staged =
            stage_root_commit_obligations(state, &full_db, patched_root.map(|(_, keys)| keys))?;
        {
            let mut db = state.db.lock().expect("db lock");
            db.with_transaction(|tx_db| {
                tx_db.kv_set(decoded_key, &data)?;
                sync_unlisted_chat_posts_with_db(tx_db, &staged.next_unlisted)?;
                for body_key in &staged.retired_unlisted_keys {
                    tx_db.kv_del(body_key)?;
                }
                sync_deleted_chat_ids_with_db(tx_db, &staged.next_deleted)?;
                Ok(())
            })?;
        }
        drop(data);
        let mut cache = state.cache.lock().expect("cache lock");
        cache.unlisted_chat_posts = staged.next_unlisted;
        cache.deleted_chat_ids = staged.next_deleted;
        cache.unlisted_posts_state = ObligationLoadState::Loaded;
        cache.deleted_chats_state = ObligationLoadState::Loaded;
        init_chat_store_with_cache_with_fallbacks(&mut cache, full_db, Some(&staged.fallback_bodies));
        cache.committed_chat_ids = staged.next_committed;
        cache.committed_chats_loaded = true;
        cache.last_db_persist_ms = Some(started.elapsed().as_millis() as u64);
    } else {
        let db = state.db.lock().expect("db lock");
        db.kv_set(decoded_key, &data)?;
    }
    Ok(())
}

pub struct RootCommitStaged {
    pub next_committed: HashSet<String>,
    pub next_unlisted: HashMap<String, UnlistedChatPost>,
    pub next_deleted: HashMap<String, i64>,
    pub retired_unlisted_keys: Vec<String>,
    pub fallback_bodies: HashMap<String, Value>,
}

pub fn stage_root_commit_obligations(
    state: &AppState,
    full_db: &Value,
    removed_unlisted: Option<&HashSet<String>>,
) -> Result<RootCommitStaged, String> {
    let legacy_targets = {
        let cache = state.cache.lock().expect("cache lock");
        unlisted_snapshot_targets(&cache.unlisted_chat_posts, true)
    };
    let legacy_snapshots = load_unlisted_chat_snapshots(state, &legacy_targets)?;
    let (next_committed, next_unlisted, next_deleted, retired_unlisted_keys, fallback_targets) = {
        let cache = state.cache.lock().expect("cache lock");
        let (nc, nu, nd) = compute_root_commit_obligations(
            full_db,
            &cache.committed_chat_ids,
            &cache.unlisted_chat_posts,
            &cache.deleted_chat_ids,
            now_ms(),
            &legacy_snapshots,
            removed_unlisted,
        );
        let retired: Vec<String> = cache
            .unlisted_chat_posts
            .iter()
            .filter(|(k, _)| !nu.contains_key(*k))
            .map(|(_, post)| unlisted_chat_body_key(&post.cha_id, &post.chat_id))
            .collect();
        let fallbacks: Vec<(String, String, String)> = nu
            .iter()
            .filter(|(_, p)| {
                !cache
                    .full_chat_store
                    .as_ref()
                    .and_then(|s| s.get(&p.cha_id))
                    .and_then(|m| m.get(&p.chat_id))
                    .is_some()
            })
            .map(|(k, p)| (k.clone(), p.cha_id.clone(), p.chat_id.clone()))
            .collect();
        (nc, nu, nd, retired, fallbacks)
    };
    let fallback_bodies = load_unlisted_chat_snapshots(state, &fallback_targets)?;
    Ok(RootCommitStaged {
        next_committed,
        next_unlisted,
        next_deleted,
        retired_unlisted_keys,
        fallback_bodies,
    })
}

pub fn schedule_database_persist(state: &Arc<AppState>, source: String, delay_ms: u64) {
    let db_hex = db_hex_key();
    let gen = {
        let mut cache = state.cache.lock().expect("cache lock");
        cache.next_timer_gen += 1;
        let g = cache.next_timer_gen;
        cache.save_timer_gens.insert(db_hex.clone(), g);
        g
    };

    let state_bg = Arc::clone(state);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        let _q = state_bg.storage_queue.lock().await;
        let should_run = {
            let cache = state_bg.cache.lock().expect("cache lock");
            cache.save_timer_gens.get(&db_hex).copied() == Some(gen)
        };
        if !should_run {
            return;
        }
        if let Err(e) = flush_pending_db(&state_bg, &source).await {
            eprintln!("[{source}] Error saving database.bin: {e}");
        }
    });
}

pub fn schedule_generic_key_persist(
    state: &Arc<AppState>,
    file_path: String,
    decoded_key: String,
    delay_ms: u64,
) {
    let gen = {
        let mut cache = state.cache.lock().expect("cache lock");
        cache.next_timer_gen += 1;
        let g = cache.next_timer_gen;
        cache.save_timer_gens.insert(file_path.clone(), g);
        g
    };

    let state_bg = Arc::clone(state);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        let _q = state_bg.storage_queue.lock().await;
        let cached_opt = {
            let cache = state_bg.cache.lock().expect("cache lock");
            if cache.save_timer_gens.get(&file_path).copied() != Some(gen) {
                return;
            }
            cache.db_cache.get(&file_path).cloned()
        };
        if let Some(obj) = cached_opt {
            match encode_risu_save_legacy(&obj, false) {
                Ok(data) => {
                    let res = state_bg
                        .db
                        .lock()
                        .expect("db lock")
                        .kv_set(&decoded_key, &data);
                    match res {
                        Ok(()) => {
                            clear_persist_failure_for_source(&state_bg, &format!("patch:{decoded_key}"))
                        }
                        Err(e) => {
                            eprintln!("[Patch] Error saving {decoded_key}: {e}");
                            record_persist_failure(
                                &state_bg,
                                &e,
                                Some(data.len()),
                                &format!("patch:{decoded_key}"),
                            );
                        }
                    }
                }
                Err(e) => {
                    eprintln!("[Patch] Error encoding {decoded_key}: {e}");
                    record_persist_failure(&state_bg, &e, None, &format!("patch:{decoded_key}"));
                }
            }
        }
        let mut cache = state_bg.cache.lock().expect("cache lock");
        if cache.save_timer_gens.get(&file_path).copied() == Some(gen) {
            cache.save_timer_gens.remove(&file_path);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{compute_database_etag_from_object, encode_risu_save_legacy, strip_chats_from_db};
    use serde_json::json;

    #[test]
    fn stripping_chat_bodies_preserves_stub_metadata_and_encoded_key_order() {
        let existing_stub = json!({"name": "Existing", "_stub": true, "id": "stub", "extra": 7});
        let input = json!({
            "settings": {"theme": "dark"},
            "characters": [{
                "chaId": "character",
                "chats": [{
                    "name": "Full",
                    "id": "full",
                    "_stub": true,
                    "message": [{"role": "char", "data": "history"}],
                    "folderId": "folder",
                    "modules": ["module"],
                    "lastDate": 42,
                    "note": "body-only",
                }, existing_stub.clone(), null, {"note": "legacy with no id or name"}],
                "chatPage": 1,
            }, {"name": "Missing chats"}, {"chats": "legacy"}, "malformed character"],
            "modules": [],
        });
        let expected = json!({
            "settings": {"theme": "dark"},
            "characters": [{
                "chaId": "character",
                "chats": [{
                    "id": "full",
                    "name": "Full",
                    "_stub": true,
                    "lastDate": 42,
                    "folderId": "folder",
                    "modules": ["module"],
                }, existing_stub, null, {"id": "", "name": "", "_stub": true}],
                "chatPage": 1,
            }, {"name": "Missing chats"}, {"chats": "legacy"}, "malformed character"],
            "modules": [],
        });

        let stripped = strip_chats_from_db(&input);
        assert_eq!(stripped, expected);
        assert_eq!(
            encode_risu_save_legacy(&stripped, false).unwrap(),
            encode_risu_save_legacy(&expected, false).unwrap()
        );
        assert_eq!(
            compute_database_etag_from_object(&stripped).unwrap(),
            compute_database_etag_from_object(&expected).unwrap()
        );
    }

    #[test]
    fn stripping_chat_bodies_preserves_missing_or_malformed_character_arrays() {
        for value in [
            json!(null),
            json!(["legacy root"]),
            json!({"settings": {"theme": "dark"}}),
            json!({"before": 0, "characters": "legacy", "after": 1}),
        ] {
            assert_eq!(
                encode_risu_save_legacy(&strip_chats_from_db(&value), false).unwrap(),
                encode_risu_save_legacy(&value, false).unwrap()
            );
        }
    }
}
