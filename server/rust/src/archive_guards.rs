use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use crate::db::KvDb;
use crate::risu_save::{decode_risu_save, normalize_json};

pub const ARCHIVE_PREFIX: &str = "archive/";
pub const ARCHIVE_META_PREFIX: &str = "archive-meta/";

pub fn is_archivable_cha_id(cha_id: &str) -> bool {
    !cha_id.is_empty()
        && cha_id.len() <= 256
        && !cha_id.contains('/')
        && cha_id != "§temp"
        && cha_id != "§playground"
}

pub fn is_valid_archived_at(v: i64) -> bool {
    v > 0
}

pub fn archive_row_id(cha_id: &str, archived_at: i64) -> String {
    format!("{cha_id}/{archived_at}")
}

pub fn archive_key(cha_id: &str, archived_at: i64) -> String {
    format!("{ARCHIVE_PREFIX}{}", archive_row_id(cha_id, archived_at))
}

#[derive(Debug, Clone)]
pub struct ParsedArchiveRowKey {
    pub cha_id: String,
    pub archived_at: i64,
    pub row_id: String,
}

pub fn parse_archive_row_key(key: &str, prefix: &str) -> Option<ParsedArchiveRowKey> {
    let row_id = key.strip_prefix(prefix)?;
    let slash = row_id.rfind('/')?;
    if slash == 0 {
        return None;
    }
    let cha_id = &row_id[..slash];
    let archived_at = row_id[slash + 1..].parse::<i64>().ok()?;
    if !is_archivable_cha_id(cha_id) || !is_valid_archived_at(archived_at) {
        return None;
    }
    Some(ParsedArchiveRowKey {
        cha_id: cha_id.to_string(),
        archived_at,
        row_id: row_id.to_string(),
    })
}

#[derive(Debug, Clone)]
pub struct ArchivedStubRef {
    pub cha_id: String,
    pub archived_at: i64,
}

pub fn archived_stubs_of(db_obj: &Value) -> Vec<ArchivedStubRef> {
    let Some(list) = db_obj
        .get("nodeOnlyArchivedCharacters")
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|s| {
            let cha_id = s.get("chaId").and_then(|v| v.as_str())?;
            let archived_at = s.get("archivedAt").and_then(|v| v.as_i64())?;
            if is_valid_archived_at(archived_at) {
                Some(ArchivedStubRef {
                    cha_id: cha_id.to_string(),
                    archived_at,
                })
            } else {
                None
            }
        })
        .collect()
}

pub fn list_archive_payload_keys_for(db: &KvDb, cha_id: &str) -> Result<Vec<String>, String> {
    db.kv_list(Some(&format!("{ARCHIVE_PREFIX}{cha_id}/")))
}

pub fn has_any_archive_payload(db: &KvDb, cha_id: &str) -> Result<bool, String> {
    Ok(!list_archive_payload_keys_for(db, cha_id)?.is_empty())
}

pub fn decode_archive_payload(
    db: &KvDb,
    cha_id: &str,
    archived_at: i64,
) -> Result<Option<Value>, String> {
    let Some(raw) = db.kv_get(&archive_key(cha_id, archived_at))? else {
        return Ok(None);
    };
    let payload = normalize_json(&decode_risu_save(&raw)?);
    let character = payload
        .get("character")
        .and_then(|v| v.as_object())
        .ok_or_else(|| format!("archive payload malformed: {}", archive_row_id(cha_id, archived_at)))?;
    let valid = character.get("chaId").and_then(|v| v.as_str()) == Some(cha_id)
        && payload.get("archivedAt").and_then(|v| v.as_i64()) == Some(archived_at)
        && character.get("chats").map(|v| v.is_array()).unwrap_or(false);
    if !valid {
        return Err(format!(
            "archive payload malformed: {}",
            archive_row_id(cha_id, archived_at)
        ));
    }
    Ok(Some(payload))
}

fn patch_touches_character_lists(patch: Option<&[Value]>) -> bool {
    let Some(ops) = patch else {
        return true;
    };
    ops.iter().any(|op| {
        let Some(p) = op.get("path").and_then(|v| v.as_str()) else {
            return false;
        };
        p.is_empty()
            || p.starts_with("/characters")
            || p.starts_with("/nodeOnlyArchivedCharacters")
    })
}

pub fn find_archive_conflicts(
    db: &KvDb,
    prev: Option<&Value>,
    next: &Value,
    patch: Option<&[Value]>,
    full_chat_store: Option<&HashMap<String, HashMap<String, Value>>>,
) -> Result<Option<String>, String> {
    if !next.is_object() {
        return Ok(None);
    }
    if !patch_touches_character_lists(patch) {
        return Ok(None);
    }
    let archived: HashSet<String> = archived_stubs_of(next)
        .into_iter()
        .map(|s| s.cha_id)
        .collect();
    let next_chars = next
        .get("characters")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);

    if !archived.is_empty() {
        for c in next_chars {
            if let Some(cha_id) = c.get("chaId").and_then(|v| v.as_str()) {
                if archived.contains(cha_id) {
                    return Ok(Some(format!(
                        "character {cha_id} is both active and deactivated"
                    )));
                }
            }
        }
    }

    let prev_ids: HashSet<String> = prev
        .and_then(|p| p.get("characters"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|c| c.get("chaId").and_then(|v| v.as_str()).map(|s| s.to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    for c in next_chars {
        let Some(cha_id) = c.get("chaId").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
            continue;
        };
        if prev_ids.contains(cha_id) {
            continue;
        }
        if !has_any_archive_payload(db, cha_id)? {
            continue;
        }
        let has_stub_chat = c
            .get("chats")
            .and_then(|v| v.as_array())
            .map(|chats| {
                chats
                    .iter()
                    .any(|ch| ch.get("_stub").and_then(|v| v.as_bool()) == Some(true))
            })
            .unwrap_or(false);
        let in_store = full_chat_store.map(|m| m.contains_key(cha_id)).unwrap_or(false);
        if has_stub_chat && !in_store {
            return Ok(Some(format!(
                "character {cha_id} returned from the archive without activation"
            )));
        }
    }
    Ok(None)
}

pub fn find_unmerged_archived_chats(db: &KvDb, full_db: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(chars) = full_db.get("characters").and_then(|v| v.as_array()) else {
        return out;
    };
    for c in chars {
        let Some(cha_id) = c.get("chaId").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(chats) = c.get("chats").and_then(|v| v.as_array()) else {
            continue;
        };
        if !chats
            .iter()
            .any(|ch| ch.get("_stub").and_then(|v| v.as_bool()) == Some(true))
        {
            continue;
        }
        if has_any_archive_payload(db, cha_id).unwrap_or(false) {
            out.push(cha_id.to_string());
        }
    }
    out
}

pub fn merge_chat_stub_with_full_chat(stub: &Value, full_chat: Option<&Value>) -> Value {
    let Some(full) = full_chat else {
        return stub.clone();
    };
    let is_stub = stub.get("_stub").and_then(|v| v.as_bool()).unwrap_or(false);
    if !is_stub {
        return full.clone();
    }
    let Some(full_obj) = full.as_object() else {
        return stub.clone();
    };
    let mut merged = full_obj.clone();
    let id = stub
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| full_obj.get("id").and_then(|v| v.as_str()))
        .unwrap_or("");
    merged.insert("id".to_string(), Value::String(id.to_string()));
    if let Some(name) = stub.get("name") {
        merged.insert("name".to_string(), name.clone());
    }
    merged.shift_remove("_stub");
    if let Some(stub_obj) = stub.as_object() {
        for field in ["lastDate", "folderId", "modules"] {
            if let Some(val) = stub_obj.get(field) {
                merged.insert(field.to_string(), val.clone());
            }
        }
    }
    Value::Object(merged)
}

fn lacks_body(ch: &Value) -> bool {
    ch.get("_stub").and_then(|v| v.as_bool()) == Some(true)
        && !ch.get("message").map(|v| v.is_array()).unwrap_or(false)
}

pub struct ArchiveRestoreReport {
    pub db: Value,
    pub restored: Vec<String>,
    pub unresolved: Vec<String>,
}

pub fn restore_unmerged_archived_chats(
    db: &KvDb,
    full_db: &Value,
) -> Result<ArchiveRestoreReport, String> {
    let mut result = ArchiveRestoreReport {
        db: full_db.clone(),
        restored: Vec::new(),
        unresolved: Vec::new(),
    };
    let Some(characters) = full_db.get("characters").and_then(|v| v.as_array()) else {
        return Ok(result);
    };
    let mut next_chars: Option<Vec<Value>> = None;

    for (i, c) in characters.iter().enumerate() {
        let Some(cha_id) = c.get("chaId").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(chats) = c.get("chats").and_then(|v| v.as_array()) else {
            continue;
        };
        if !chats.iter().any(lacks_body) {
            continue;
        }
        let mut rows: Vec<ParsedArchiveRowKey> = list_archive_payload_keys_for(db, cha_id)?
            .into_iter()
            .filter_map(|k| parse_archive_row_key(&k, ARCHIVE_PREFIX))
            .filter(|r| r.cha_id == cha_id)
            .collect();
        rows.sort_by(|a, b| b.archived_at.cmp(&a.archived_at));
        if rows.is_empty() {
            continue;
        }

        let wanted: HashSet<String> = chats
            .iter()
            .filter(|ch| lacks_body(ch))
            .filter_map(|ch| ch.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .collect();
        let mut found: HashMap<String, Value> = HashMap::new();

        for row in rows {
            if found.len() == wanted.len() {
                break;
            }
            let Some(decoded) = decode_archive_payload(db, cha_id, row.archived_at)? else {
                continue;
            };
            if let Some(archived_chats) = decoded
                .get("character")
                .and_then(|v| v.get("chats"))
                .and_then(|v| v.as_array())
            {
                for ch in archived_chats {
                    let Some(cid) = ch.get("id").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    if wanted.contains(cid)
                        && !found.contains_key(cid)
                        && ch.get("message").map(|v| v.is_array()).unwrap_or(false)
                    {
                        found.insert(cid.to_string(), ch.clone());
                    }
                }
            }
        }

        let new_chats: Vec<Value> = chats
            .iter()
            .map(|ch| {
                if !lacks_body(ch) {
                    return ch.clone();
                }
                let cid = ch.get("id").and_then(|v| v.as_str());
                match cid.and_then(|id| found.get(id)) {
                    None => {
                        result
                            .unresolved
                            .push(format!("{cha_id}/{}", cid.unwrap_or("?")));
                        ch.clone()
                    }
                    Some(body) => {
                        result
                            .restored
                            .push(format!("{cha_id}/{}", cid.unwrap_or("")));
                        merge_chat_stub_with_full_chat(ch, Some(body))
                    }
                }
            })
            .collect();

        if !found.is_empty() {
            let list = next_chars.get_or_insert_with(|| characters.clone());
            let mut next_c: Map<String, Value> = c.as_object().cloned().unwrap_or_default();
            next_c.insert("chats".to_string(), Value::Array(new_chats));
            list[i] = Value::Object(next_c);
        }
    }

    if let Some(nc) = next_chars {
        let mut next_root = full_db.as_object().cloned().unwrap_or_default();
        next_root.insert("characters".to_string(), Value::Array(nc));
        result.db = Value::Object(next_root);
    }

    Ok(result)
}

pub fn restore_archived_chats_for_disk(
    db: &KvDb,
    full_db: &Value,
    source: &str,
    reported_unresolved: &mut HashSet<String>,
) -> Result<Value, String> {
    let r = restore_unmerged_archived_chats(db, full_db)?;
    if !r.restored.is_empty() {
        let sample: Vec<&str> = r.restored.iter().take(3).map(|s| s.as_str()).collect();
        println!(
            "[Archive] {source}: restored {} chat body(s) from archive rows. sample=[{}]",
            r.restored.len(),
            sample.join(", ")
        );
    }
    let fresh: Vec<String> = r
        .unresolved
        .into_iter()
        .filter(|k| !reported_unresolved.contains(k))
        .collect();
    if !fresh.is_empty() {
        let sample: Vec<String> = fresh.iter().take(3).cloned().collect();
        let count = fresh.len();
        for k in fresh {
            reported_unresolved.insert(k);
        }
        eprintln!(
            "[Archive] {source}: {count} chat(s) of reactivated characters have no body on the server or in their archive rows; kept as-is. sample=[{}]",
            sample.join(", ")
        );
    }
    Ok(r.db)
}
