use std::collections::HashSet;
use std::io::{Read, Write};
use std::sync::OnceLock;

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use regex::Regex;
use serde_json::Value;

use crate::chunk_store::now_ms;
use crate::db::KvDb;
use crate::plugin_storage;
use crate::snapshots::create_backup_and_rotate;
use crate::upstream_plugin_storage;

pub const COLD_STORAGE_HEADER: &str = "\u{EF01}COLDSTORAGE\u{EF01}";
pub const COLD_STORAGE_MAX_GUNZIP_BYTES: usize = 512 * 1024 * 1024;
pub const PLUGIN_STORAGE_RECOVERY_KEY: &str = "nodeOnlyPluginStorageRecovery";

fn cold_storage_flat_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^coldstorage_([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})(?:\.json)?$")
            .expect("valid regex")
    })
}

pub fn is_invalid_backup_path_segment(name: &str) -> bool {
    name.is_empty()
        || name.contains('\0')
        || name.contains('\\')
        || name.starts_with('/')
        || name.contains("../")
        || name.contains("/..")
        || name == "."
        || name == ".."
}

pub fn normalize_cold_storage_storage_key(name_or_key: &str) -> Result<String, String> {
    let mut key = name_or_key.to_string();
    if let Some(rest) = key.strip_prefix("coldstorage/") {
        key = rest.to_string();
    } else if let Some(caps) = cold_storage_flat_name_re().captures(&key) {
        if let Some(m) = caps.get(1) {
            key = m.as_str().to_string();
        }
    }
    if let Some(stripped) = key.strip_suffix(".json") {
        key = stripped.to_string();
    }
    if key.is_empty() || key.contains('/') || is_invalid_backup_path_segment(&key) {
        return Err(format!("Invalid cold storage entry name: {name_or_key}"));
    }
    Ok(format!("coldstorage/{key}"))
}

pub fn parse_cold_storage_json_buffer(
    buffer: &[u8],
    source_label: &str,
    allow_plain_json: bool,
) -> Result<(Value, &'static str), String> {
    let mut decoder = GzDecoder::new(buffer).take((COLD_STORAGE_MAX_GUNZIP_BYTES + 1) as u64);
    let mut decompressed = Vec::new();
    match decoder.read_to_end(&mut decompressed) {
        Ok(_) => {
            if decompressed.len() > COLD_STORAGE_MAX_GUNZIP_BYTES {
                return Err(format!("Cold storage entry exceeds 512MB limit: {source_label}"));
            }
            match serde_json::from_slice::<Value>(&decompressed) {
                Ok(v) => return Ok((v, "gzip")),
                Err(e) if !allow_plain_json => return Err(format!("JSON parse after gzip ({source_label}): {e}")),
                Err(_) => {}
            }
        }
        Err(e) if !allow_plain_json => return Err(format!("gzip decode failed ({source_label}): {e}")),
        Err(_) => {}
    }

    if !allow_plain_json {
        return Err(format!("Failed to decode gzip cold storage {source_label}"));
    }

    let plain: Value = serde_json::from_slice(buffer)
        .map_err(|e| format!("[ColdStorage] failed to parse {source_label}: json={e}"))?;
    Ok((plain, "plain-json"))
}

pub fn encode_cold_storage_canonical_buffer(cold_data: &Value) -> Result<Vec<u8>, String> {
    let json = serde_json::to_vec(cold_data).map_err(|e| e.to_string())?;
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&json).map_err(|e| e.to_string())?;
    enc.finish().map_err(|e| e.to_string())
}

pub fn read_cold_storage_json_entry(
    db: &KvDb,
    name_or_key: &str,
    migrate_legacy: bool,
    allow_plain_json_fallback: bool,
) -> Result<Option<Value>, String> {
    let canonical_key = normalize_cold_storage_storage_key(name_or_key)?;
    let legacy_key = format!("{canonical_key}.json");

    let (storage_key, raw) = match db.kv_get(&canonical_key)? {
        Some(v) => (canonical_key.clone(), v),
        None => match db.kv_get(&legacy_key)? {
            Some(v) => (legacy_key.clone(), v),
            None => return Ok(None),
        },
    };

    let (cold_data, format) = parse_cold_storage_json_buffer(
        &raw,
        &storage_key,
        allow_plain_json_fallback || storage_key != canonical_key,
    )?;

    if migrate_legacy && (storage_key != canonical_key || format != "gzip") {
        let encoded = encode_cold_storage_canonical_buffer(&cold_data)?;
        db.kv_set(&canonical_key, &encoded)?;
        if storage_key != canonical_key {
            db.kv_del(&storage_key)?;
        }
    }

    Ok(Some(cold_data))
}

pub fn is_cold_storage_chat(chat: &Value) -> bool {
    chat.get("message")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|m| m.get("data"))
        .and_then(|v| v.as_str())
        .map(|s| s.starts_with(COLD_STORAGE_HEADER))
        .unwrap_or(false)
}

pub fn restore_cold_storage_chat(db: &KvDb, chat: &mut Value) -> bool {
    if !is_cold_storage_chat(chat) {
        return true;
    }
    let key = match chat
        .get("message")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|m| m.get("data"))
        .and_then(|v| v.as_str())
    {
        Some(s) => s[COLD_STORAGE_HEADER.len()..].to_string(),
        None => return false,
    };

    let cold_data = match read_cold_storage_json_entry(db, &key, true, true) {
        Ok(Some(v)) => v,
        Ok(None) => {
            eprintln!("[ColdStorage] data not found for key: {key}");
            return false;
        }
        Err(e) => {
            eprintln!("[ColdStorage] restore failed for key {key}: {e}");
            return false;
        }
    };

    let Some(chat_obj) = chat.as_object_mut() else {
        return false;
    };

    if cold_data.is_array() {
        chat_obj.insert("message".to_string(), cold_data);
    } else if let Some(msg) = cold_data
        .as_object()
        .and_then(|o| o.get("message"))
        .filter(|v| v.is_array())
    {
        chat_obj.insert("message".to_string(), msg.clone());
        if let Some(hypa) = cold_data.get("hypaV3Data").filter(|v| !v.is_null()) {
            chat_obj.insert("hypaV3Data".to_string(), hypa.clone());
        }
        if let Some(ss) = cold_data.get("scriptstate").filter(|v| !v.is_null()) {
            chat_obj.insert("scriptstate".to_string(), ss.clone());
        }
        if let Some(ll) = cold_data.get("localLore").filter(|v| !v.is_null()) {
            chat_obj.insert("localLore".to_string(), ll.clone());
        }
    } else {
        eprintln!("[ColdStorage] malformed cold chat payload for key {key}");
        return false;
    }
    chat_obj.insert("lastDate".to_string(), Value::Number(now_ms().into()));
    true
}

pub fn restore_cold_storage_character(db: &KvDb, character: &mut Value) -> bool {
    let Some(key) = character
        .get("coldstorage")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
    else {
        return true;
    };

    let cold_data = match read_cold_storage_json_entry(db, &key, true, true) {
        Ok(Some(v)) => v,
        Ok(None) => {
            eprintln!("[ColdStorage] character data not found for key: {key}");
            return false;
        }
        Err(e) => {
            eprintln!("[ColdStorage] character restore failed for key {key}: {e}");
            return false;
        }
    };

    let Some(inner_char) = cold_data.get("character").and_then(|v| v.as_object()) else {
        eprintln!("[ColdStorage] unexpected character cold data format for key: {key}");
        return false;
    };

    let Some(char_obj) = character.as_object_mut() else {
        return false;
    };
    for (k, v) in inner_char {
        char_obj.insert(k.clone(), v.clone());
    }
    char_obj.shift_remove("coldstorage");
    char_obj.shift_remove("coldStoragedChats");
    true
}

pub fn promote_failed_cold_storage_stub(character: &mut Value) {
    let Some(char_obj) = character.as_object_mut() else {
        return;
    };
    let cold_key = char_obj
        .get("coldstorage")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let defaults = serde_json::json!({
        "firstMessage": "",
        "desc": "",
        "notes": "",
        "chatFolders": [],
        "emotionImages": [],
        "bias": [],
        "viewScreen": "none",
        "globalLore": [],
        "sdData": [
            ["always", "solo, 1girl"],
            ["negative", ""],
            ["|character's appearance", ""],
            ["current situation", ""],
            ["$character's pose", ""],
            ["$character's emotion", ""],
            ["current location", ""]
        ],
        "utilityBot": false,
        "customscript": [],
        "exampleMessage": "",
        "creatorNotes": "",
        "systemPrompt": "",
        "postHistoryInstructions": "",
        "alternateGreetings": [],
        "tags": [],
        "creator": "",
        "characterVersion": "",
        "personality": "",
        "scenario": "",
        "firstMsgIndex": -1,
        "replaceGlobalNote": "",
        "additionalText": "",
        "triggerscript": [
            { "comment": "", "type": "manual", "conditions": [], "effect": [{ "type": "v2Header", "code": "", "indent": 0 }] },
            { "comment": "New Event", "type": "manual", "conditions": [], "effect": [] }
        ]
    });

    if let Some(def_map) = defaults.as_object() {
        for (k, v) in def_map {
            if matches!(char_obj.get(k), None | Some(Value::Null)) {
                char_obj.insert(k.clone(), v.clone());
            }
        }
    }
    char_obj.insert("firstMsgIndex".to_string(), Value::Number((-1).into()));
    let chats_empty = char_obj
        .get("chats")
        .and_then(|v| v.as_array())
        .map(|a| a.is_empty())
        .unwrap_or(true);
    if chats_empty {
        char_obj.insert(
            "chats".to_string(),
            serde_json::json!([{ "message": [], "note": "", "name": "Chat 1", "localLore": [] }]),
        );
    }
    let existing_desc = char_obj
        .get("desc")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let new_desc = format!("[Cold storage restore failed. Original key: {cold_key}]\n\n{existing_desc}")
        .trim()
        .to_string();
    char_obj.insert("desc".to_string(), Value::String(new_desc));
    char_obj.shift_remove("coldstorage");
    char_obj.shift_remove("coldStoragedChats");
}

pub struct ColdRestoreResult {
    pub restored: usize,
    pub failed: usize,
    pub failed_names: Vec<String>,
}

pub fn restore_cold_storage_characters_in_db(db: &KvDb, db_obj: &mut Value) -> ColdRestoreResult {
    let mut result = ColdRestoreResult {
        restored: 0,
        failed: 0,
        failed_names: Vec::new(),
    };
    let Some(chars) = db_obj.get_mut("characters").and_then(|v| v.as_array_mut()) else {
        return result;
    };
    for (i, ch) in chars.iter_mut().enumerate() {
        let has_cold = ch
            .get("coldstorage")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        if !has_cold {
            continue;
        }
        if restore_cold_storage_character(db, ch) {
            result.restored += 1;
        } else {
            result.failed += 1;
            let name = ch
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("(index {i})"));
            result.failed_names.push(name);
            promote_failed_cold_storage_stub(ch);
        }
    }
    result
}

fn append_plugin_storage_recovery(db_obj: &mut Value, record: Value) {
    let Some(obj) = db_obj.as_object_mut() else {
        return;
    };
    let mut arr = obj
        .get(PLUGIN_STORAGE_RECOVERY_KEY)
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    arr.push(record);
    obj.insert(PLUGIN_STORAGE_RECOVERY_KEY.to_string(), Value::Array(arr));
}

pub fn restore_cold_plugin_storage_in_db(db: &KvDb, db_obj: &mut Value) -> Option<usize> {
    if !upstream_plugin_storage::has_reserved_keys(db_obj.get("pluginCustomStorage")) {
        return None;
    }
    let present: HashSet<String> = db_obj
        .get("pluginCustomStorage")
        .and_then(|v| v.as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    let storage_clone = db_obj
        .get("pluginCustomStorage")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    let resolved = upstream_plugin_storage::resolve_upstream_plugin_storage(
        &storage_clone,
        |id| read_cold_storage_json_entry(db, id, true, false),
        |key| present.contains(key),
        "database",
    );

    if let Some(storage) = db_obj
        .get_mut("pluginCustomStorage")
        .and_then(|v| v.as_object_mut())
    {
        for key in upstream_plugin_storage::RESERVED_KEYS {
            storage.shift_remove(*key);
        }
        for (k, v) in resolved.assign {
            storage.insert(k, v);
        }
    }
    if let Some(record) = resolved.record {
        append_plugin_storage_recovery(db_obj, record);
    }
    Some(resolved.failed)
}

pub fn recover_leaked_plugin_storage_keys(
    db: &mut KvDb,
    db_obj: &mut Value,
    last_backup_time: &mut Option<i64>,
    last_snapshot_stamp: &mut i64,
    restoring_key: Option<&str>,
    pre_import_key: Option<&str>,
) -> Result<Option<usize>, String> {
    let mut leaked = serde_json::Map::new();
    for &key in upstream_plugin_storage::RESERVED_KEYS {
        if let Ok(Some(val)) = plugin_storage::get(db, key) {
            leaked.insert(key.to_string(), val);
        }
    }
    if leaked.is_empty() {
        return Ok(None);
    }

    let _ = create_backup_and_rotate(
        db,
        true,
        last_backup_time,
        last_snapshot_stamp,
        restoring_key,
        pre_import_key,
    );

    let present: HashSet<String> = plugin_storage::list(db)?
        .into_iter()
        .map(|e| e.key)
        .collect();

    let resolved = upstream_plugin_storage::resolve_upstream_plugin_storage(
        &leaked,
        |id| read_cold_storage_json_entry(db, id, true, false),
        |k| present.contains(k),
        "leaked-kv",
    );

    let leaked_keys: Vec<String> = leaked.keys().cloned().collect();
    let assign = resolved.assign;
    db.with_transaction(|tx_db| {
        for (k, v) in &assign {
            plugin_storage::set(tx_db, k, v)?;
        }
        for k in &leaked_keys {
            plugin_storage::remove(tx_db, k)?;
        }
        Ok(())
    })?;

    if let Some(record) = resolved.record {
        append_plugin_storage_recovery(db_obj, record);
    }
    Ok(Some(resolved.failed))
}
