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
    normalize_json,
};
use crate::snapshots::create_backup_and_rotate;
use crate::state::{AppState, PersistFailure, UnlistedChatPost};

pub const SAVE_INTERVAL_MS: u64 = 5000;
pub const UNLISTED_CHAT_POST_TTL_MS: i64 = 10 * 60 * 1000;
pub const REMOTE_MIGRATION_MARKER_KEY: &str = "migration/disable-remote-saving";
pub const REMOTE_MIGRATION_MARKER_VALUE: &[u8] = b"done";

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

pub fn record_persist_failure(state: &AppState, msg: &str, attempted_size: Option<usize>, source: &str) {
    let mut cache = state.cache.lock().expect("cache lock");
    if let Some(ref prev) = cache.last_persist_failure {
        if prev.source == source && prev.message == msg && prev.attempted_size == attempted_size {
            return;
        }
    }
    cache.last_persist_failure = Some(PersistFailure {
        timestamp: now_ms(),
        message: msg.to_string(),
        attempted_size,
        source: source.to_string(),
    });
}

pub fn clear_persist_failure(state: &AppState) {
    state.cache.lock().expect("cache lock").last_persist_failure = None;
}

pub fn current_persist_warning(state: &AppState) -> Option<PersistFailure> {
    state.cache.lock().expect("cache lock").last_persist_failure.clone()
}

pub fn invalidate_db_cache(state: &AppState) {
    let db_hex = db_hex_key();
    let mut cache = state.cache.lock().expect("cache lock");
    cache.db_cache.remove(&db_hex);
    cache.full_chat_store = None;
    cache.pending_activations.clear();
    cache.unlisted_chat_posts.clear();
    cache.save_timer_gens.remove(&db_hex);
    cache.db_etag = None;
    cache.patch_hash_cache.clear();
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
        invalidate_db_cache(state);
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
            if obj.get("_stub").and_then(|v| v.as_bool()) == Some(true) {
                continue;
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
    let mut db_obj = normalize_json(&decode_risu_save(&raw)?);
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

fn is_chat_listed(db_obj: Option<&Value>, cha_id: &str, chat_id: &str) -> bool {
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

pub fn record_chat_post_in_cache(cache: &mut crate::state::DbRuntimeCache, cha_id: &str, chat_id: &str) {
    let db_hex = db_hex_key();
    if is_chat_listed(cache.db_cache.get(&db_hex), cha_id, chat_id) {
        return;
    }
    cache.unlisted_chat_posts.insert(
        format!("{cha_id}\0{chat_id}"),
        UnlistedChatPost {
            cha_id: cha_id.to_string(),
            chat_id: chat_id.to_string(),
            at: now_ms(),
        },
    );
}

pub fn forget_listed_chat_posts(cache: &mut crate::state::DbRuntimeCache, db_obj: &Value) {
    if cache.unlisted_chat_posts.is_empty() {
        return;
    }
    cache
        .unlisted_chat_posts
        .retain(|_, post| !is_chat_listed(Some(db_obj), &post.cha_id, &post.chat_id));
}

pub fn init_chat_store_with_cache(
    cache: &mut crate::state::DbRuntimeCache,
    db_obj: &mut Value,
) {
    let previous = cache.full_chat_store.take();
    let mut store: HashMap<String, HashMap<String, Value>> = HashMap::new();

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
                continue;
            }
            if let Some(prev_chats) = previous.as_ref().and_then(|p| p.get(&cha_id)) {
                store.insert(cha_id, prev_chats.clone());
            }
        }
    }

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
                char_chats.insert(chat_id, Value::Object(chat_obj.clone()));
            }
            if !char_chats.is_empty() {
                store.insert(cha_id, char_chats);
            }
        }
    }

    if !cache.unlisted_chat_posts.is_empty() {
        let now = now_ms();
        let archived: HashSet<String> = archived_stubs_of(db_obj)
            .into_iter()
            .map(|s| s.cha_id)
            .collect();
        let keys: Vec<String> = cache.unlisted_chat_posts.keys().cloned().collect();
        for k in keys {
            let remove = {
                let post = &cache.unlisted_chat_posts[&k];
                now - post.at > UNLISTED_CHAT_POST_TTL_MS
                    || is_chat_listed(Some(db_obj), &post.cha_id, &post.chat_id)
            };
            if remove {
                cache.unlisted_chat_posts.remove(&k);
                continue;
            }
            let post = &cache.unlisted_chat_posts[&k];
            if archived.contains(&post.cha_id) {
                continue;
            }
            if let Some(body) = previous
                .as_ref()
                .and_then(|p| p.get(&post.cha_id))
                .and_then(|m| m.get(&post.chat_id))
            {
                store
                    .entry(post.cha_id.clone())
                    .or_default()
                    .insert(post.chat_id.clone(), body.clone());
            }
        }
    }

    cache.full_chat_store = Some(store);
}

pub fn init_chat_store_from_disk(state: &AppState, mut db_obj: Value) -> Value {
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
    let mut cache = state.cache.lock().expect("cache lock");
    init_chat_store_with_cache(&mut cache, &mut db_obj);
    db_obj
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
        let mut cache = state.cache.lock().expect("cache lock");
        if cache.full_chat_store.is_none() {
            cache.full_chat_store = Some(HashMap::new());
        }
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
    let Some(obj) = db_obj.as_object() else {
        return db_obj.clone();
    };
    let Some(chars) = obj.get("characters").and_then(|v| v.as_array()) else {
        return db_obj.clone();
    };
    let mut out = obj.clone();
    let stripped_chars: Vec<Value> = chars
        .iter()
        .map(|ch| {
            let Some(c_obj) = ch.as_object() else {
                return ch.clone();
            };
            let Some(chats) = c_obj.get("chats").and_then(|v| v.as_array()) else {
                return ch.clone();
            };
            let mut next_c = c_obj.clone();
            next_c.insert(
                "chats".to_string(),
                Value::Array(chats.iter().map(chat_to_stub).collect()),
            );
            Value::Object(next_c)
        })
        .collect();
    out.insert("characters".to_string(), Value::Array(stripped_chars));
    Value::Object(out)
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

pub fn reassemble_full_db(
    stripped_db: &Value,
    full_chat_store: Option<&HashMap<String, HashMap<String, Value>>>,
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
                            return merge_chat_stub_with_full_chat(chat, char_chats.get(id));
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
    full_chat_store: Option<&HashMap<String, HashMap<String, Value>>>,
) -> Result<Value, String> {
    let chats_hydrated = reassemble_full_db(client_db, full_chat_store);
    let db = state.db.lock().expect("db lock");
    let mut manifests = state.asset_manifests.lock().expect("manifests lock");
    hydrate_asset_manifests(&chats_hydrated, &mut manifests, db.conn())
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
    write_pending_db(state, source)
}

pub fn write_pending_db(state: &Arc<AppState>, source: &str) -> Result<(), String> {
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
        persist_db_cache_with_chats(state, &db_hex, DB_BLOB_KEY).map(|()| true)
    } else if has_full_chat_store {
        let raw_opt = {
            let db = state.db.lock().expect("db lock");
            db.kv_get(DB_BLOB_KEY)?
        };
        if let Some(raw) = raw_opt {
            let db_obj = normalize_json(&decode_risu_save(&raw)?);
            let stripped = strip_database_for_client(state, &db_obj, true)?;
            let store_clone = state
                .cache
                .lock()
                .expect("cache lock")
                .full_chat_store
                .clone();
            let full_db = hydrate_database_for_disk(state, &stripped, store_clone.as_ref())?;
            let encoded = encode_risu_save_legacy(&full_db, false)?;
            let db = state.db.lock().expect("db lock");
            db.kv_set(DB_BLOB_KEY, &encoded)
                .map_err(|e| format!("{e}"))?;
            Ok(true)
        } else {
            Ok(false)
        }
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

pub fn persist_db_cache_with_chats(
    state: &AppState,
    file_path: &str,
    decoded_key: &str,
) -> Result<(), String> {
    let stripped_opt = state
        .cache
        .lock()
        .expect("cache lock")
        .db_cache
        .get(file_path)
        .cloned();
    let Some(stripped_db) = stripped_opt else {
        return Ok(());
    };
    let started = Instant::now();
    ensure_chat_store(state)?;
    let store_clone = state
        .cache
        .lock()
        .expect("cache lock")
        .full_chat_store
        .clone();
    let mut full_db = hydrate_database_for_disk(state, &stripped_db, store_clone.as_ref())?;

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
            state
                .cache
                .lock()
                .expect("cache lock")
                .db_cache
                .remove(file_path);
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
                    state
                        .cache
                        .lock()
                        .expect("cache lock")
                        .db_cache
                        .remove(file_path);
                    return Err(msg);
                }
            }
        }
    }

    let data = encode_risu_save_legacy(&full_db, false)?;
    {
        let db = state.db.lock().expect("db lock");
        db.kv_set(decoded_key, &data)?;
    }
    if decoded_key == DB_BLOB_KEY {
        let mut cache = state.cache.lock().expect("cache lock");
        init_chat_store_with_cache(&mut cache, &mut full_db);
        cache.last_db_persist_ms = Some(started.elapsed().as_millis() as u64);
    }
    Ok(())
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
                        Ok(()) => clear_persist_failure(&state_bg),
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
