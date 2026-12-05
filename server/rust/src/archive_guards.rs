use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::asset_manifests::{
    character_owner_id, module_owner_id, persona_owner_id, AssetManifestStore,
};
use crate::chunk_store::now_ms;
use crate::db::KvDb;
use crate::risu_save::{decode_risu_save, normalize_json};

pub const ARCHIVE_PREFIX: &str = "archive/";
pub const ARCHIVE_META_PREFIX: &str = "archive-meta/";
pub const ARCHIVE_FORMAT_VERSION: i64 = 1;
pub const INLAY_REFS_VERSION: i64 = 2;

pub fn archive_orphan_grace_ms() -> i64 {
    std::env::var("POCKETRISU_ARCHIVE_ORPHAN_GRACE_MS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|&n| n >= 0)
        .unwrap_or(10 * 60 * 1000)
}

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
    pub name: String,
    pub image: String,
    pub trashed_at: Option<i64>,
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
                let name = s
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let image = s
                    .get("image")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let trashed_at = s
                    .get("trashedAt")
                    .and_then(|v| v.as_i64())
                    .filter(|&v| is_valid_archived_at(v));
                Some(ArchivedStubRef {
                    cha_id: cha_id.to_string(),
                    archived_at,
                    name,
                    image,
                    trashed_at,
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

pub fn archive_meta_key(cha_id: &str, archived_at: i64) -> String {
    format!("{ARCHIVE_META_PREFIX}{}", archive_row_id(cha_id, archived_at))
}

pub fn has_archive_payload(db: &KvDb, cha_id: &str, archived_at: i64) -> Result<bool, String> {
    Ok(db
        .kv_size(&archive_key(cha_id, archived_at))?
        .unwrap_or(0)
        > 0)
}

pub fn read_archive_meta(
    db: &KvDb,
    cha_id: &str,
    archived_at: i64,
) -> Result<Option<Value>, String> {
    let Some(raw) = db.kv_get(&archive_meta_key(cha_id, archived_at))? else {
        return Ok(None);
    };
    let meta: Value = serde_json::from_slice(&raw)
        .map_err(|_| format!("archive index malformed: {}", archive_row_id(cha_id, archived_at)))?;
    let valid = meta.is_object()
        && meta.get("chaId").and_then(|v| v.as_str()) == Some(cha_id)
        && meta.get("archivedAt").and_then(|v| v.as_i64()) == Some(archived_at)
        && meta.get("assetRefs").map(|v| v.is_array()).unwrap_or(false);
    if !valid {
        return Err(format!(
            "archive index malformed: {}",
            archive_row_id(cha_id, archived_at)
        ));
    }
    Ok(Some(meta))
}

pub fn list_archive_metas(db: &KvDb) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    for key in db.kv_list(Some(ARCHIVE_META_PREFIX))? {
        let parsed = parse_archive_row_key(&key, ARCHIVE_META_PREFIX)
            .ok_or_else(|| format!("archive index key malformed: {key}"))?;
        if let Some(meta) = read_archive_meta(db, &parsed.cha_id, parsed.archived_at)? {
            out.push(meta);
        }
    }
    Ok(out)
}

pub fn decode_archive_payload_with_len(
    db: &KvDb,
    cha_id: &str,
    archived_at: i64,
) -> Result<Option<(Value, usize)>, String> {
    let Some(raw) = db.kv_get(&archive_key(cha_id, archived_at))? else {
        return Ok(None);
    };
    let len = raw.len();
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
    Ok(Some((payload, len)))
}

pub fn build_archived_character_stub(character: &Value, archived_at: i64, bytes: usize) -> Value {
    let chats = character
        .get("chats")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);
    let cha_id = character
        .get("chaId")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let name = character
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let image = character
        .get("image")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let tags: Vec<Value> = character
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t.as_str().map(|s| Value::String(s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let last_interaction = character
        .get("lastInteraction")
        .and_then(|v| v.as_number())
        .map(|n| Value::Number(n.clone()))
        .unwrap_or_else(|| Value::Number(0.into()));
    let chat_ids: Vec<Value> = chats
        .iter()
        .filter_map(|c| {
            c.get("id")
                .and_then(|v| v.as_str())
                .map(|s| Value::String(s.to_string()))
        })
        .collect();

    let mut stub = Map::new();
    stub.insert("chaId".to_string(), Value::String(cha_id.to_string()));
    stub.insert("name".to_string(), Value::String(name.to_string()));
    stub.insert("image".to_string(), Value::String(image.to_string()));
    stub.insert("tags".to_string(), Value::Array(tags));
    stub.insert("lastInteraction".to_string(), last_interaction);
    stub.insert("archivedAt".to_string(), Value::Number(archived_at.into()));
    stub.insert("bytes".to_string(), Value::Number((bytes as u64).into()));
    stub.insert(
        "chatCount".to_string(),
        Value::Number((chats.len() as u64).into()),
    );
    stub.insert("chatIds".to_string(), Value::Array(chat_ids));
    if let Some(nick) = character.get("nickname").and_then(|v| v.as_str()) {
        stub.insert("nickname".to_string(), Value::String(nick.to_string()));
    }
    if let Some(cd) = character.get("creation_date").and_then(|v| v.as_number()) {
        stub.insert("creation_date".to_string(), Value::Number(cd.clone()));
    }
    Value::Object(stub)
}

pub fn referenced_archive_row_ids(db_obj: &Value) -> HashSet<String> {
    archived_stubs_of(db_obj)
        .into_iter()
        .map(|s| archive_row_id(&s.cha_id, s.archived_at))
        .collect()
}

pub fn stats_basename(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    let normalized = s.replace('\\', "/");
    normalized
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string()
}

fn asset_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?-u)assets[/\\][\w-]+\.\w+").expect("valid regex"))
}

pub fn extract_asset_refs_from_text(val: &Value) -> Vec<String> {
    let text = match val.as_str() {
        Some(s) => s.to_string(),
        None => match serde_json::to_string(val) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        },
    };
    asset_ref_re()
        .find_iter(&text)
        .map(|m| m.as_str().to_string())
        .collect()
}

pub fn collect_plugin_storage_asset_refs(db: &KvDb) -> HashSet<String> {
    let mut set = HashSet::new();
    let mut keys = db.kv_list(Some("cache/plugin-storage/")).unwrap_or_default();
    keys.extend(db.kv_list(Some("plugin-storage/")).unwrap_or_default());
    for key in keys {
        if let Ok(Some(raw)) = db.kv_get(&key) {
            let text = String::from_utf8_lossy(&raw);
            for m in asset_ref_re().find_iter(&text) {
                let bn = stats_basename(m.as_str());
                if !bn.is_empty() {
                    set.insert(bn);
                }
            }
        }
    }
    set
}

pub fn build_uncleanable_set(db_obj: &Value, include_module_assets: bool) -> HashSet<String> {
    let mut set = HashSet::new();
    let mut add = |val: Option<&Value>| {
        if let Some(s) = val.and_then(|v| v.as_str()) {
            let bn = stats_basename(s);
            if !bn.is_empty() {
                set.insert(bn);
            }
        }
    };
    if !db_obj.is_object() {
        return set;
    }

    add(db_obj.get("customBackground"));
    add(db_obj.get("userIcon"));
    add(db_obj.get("messageSound"));
    add(db_obj.get("translateSound"));
    if let Some(sounds) = db_obj.get("customSounds").and_then(|v| v.as_array()) {
        for s in sounds {
            add(s.get("path"));
        }
    }
    add(db_obj.get("NAIImgConfig").and_then(|v| v.get("character_image")));
    add(db_obj.get("NAIImgConfig").and_then(|v| v.get("image")));
    add(db_obj.get("wavespeedImage").and_then(|v| v.get("reference_image")));

    if let Some(chars) = db_obj.get("characters").and_then(|v| v.as_array()) {
        for cha in chars {
            if !cha.is_object() {
                continue;
            }
            add(cha.get("image"));
            if let Some(emos) = cha.get("emotionImages").and_then(|v| v.as_array()) {
                for em in emos {
                    add(em.as_array().and_then(|a| a.get(1)));
                }
            }
            if let Some(adds) = cha.get("additionalAssets").and_then(|v| v.as_array()) {
                for em in adds {
                    add(em.as_array().and_then(|a| a.get(1)));
                }
            }
            if let Some(files) = cha
                .get("vits")
                .and_then(|v| v.get("files"))
                .and_then(|v| v.as_object())
            {
                for v in files.values() {
                    add(Some(v));
                }
            }
            if let Some(cc_assets) = cha.get("ccAssets").and_then(|v| v.as_array()) {
                for a in cc_assets {
                    add(a.get("uri"));
                }
            }
            add(cha
                .get("gptSoVitsConfig")
                .and_then(|v| v.get("ref_audio_data"))
                .and_then(|v| v.get("assetId")));
        }
    }

    if let Some(modules) = db_obj.get("modules").and_then(|v| v.as_array()) {
        for m in modules {
            if include_module_assets {
                if let Some(assets) = m.get("assets").and_then(|v| v.as_array()) {
                    for a in assets {
                        add(a.as_array().and_then(|arr| arr.get(1)));
                    }
                }
            }
            add(m.get("icon"));
        }
    }

    if let Some(personas) = db_obj.get("personas").and_then(|v| v.as_array()) {
        for p in personas {
            add(p.get("icon"));
            add(p.get("image"));
            if let Some(embedded) = p.get("embeddedModule") {
                if include_module_assets {
                    if let Some(assets) = embedded.get("assets").and_then(|v| v.as_array()) {
                        for a in assets {
                            add(a.as_array().and_then(|arr| arr.get(1)));
                        }
                    }
                }
                add(embedded.get("icon"));
            }
        }
    }

    if let Some(order) = db_obj.get("characterOrder").and_then(|v| v.as_array()) {
        for item in order {
            if let Some(obj) = item.as_object() {
                add(obj.get("imgFile"));
            }
        }
    }

    if let Some(pcs) = db_obj
        .get("pluginCustomStorage")
        .and_then(|v| v.as_object())
    {
        for value in pcs.values() {
            for r in extract_asset_refs_from_text(value) {
                let bn = stats_basename(&r);
                if !bn.is_empty() {
                    set.insert(bn);
                }
            }
        }
    }

    set
}

pub fn add_live_manifest_refs(
    uncleanable: &mut HashSet<String>,
    db: &KvDb,
    store: &mut AssetManifestStore,
    db_obj: &Value,
) -> Result<(), String> {
    let mut manifest_ids: HashSet<String> = HashSet::new();
    let mut add_owner = |kind: &str, owner_id: &str, desc: Option<&Value>, inline: Option<&Value>| {
        let desc_id = desc
            .and_then(|d| d.get("id"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let has_inline = inline
            .and_then(|v| v.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false);
        if desc_id.is_none() && !has_inline {
            return;
        }
        if let Some(id) = desc_id {
            manifest_ids.insert(id.to_string());
        }
        if let Ok(Some(live)) = store.get_live_descriptor(db.conn(), kind, owner_id) {
            manifest_ids.insert(live.id);
        }
    };

    if let Some(modules) = db_obj.get("modules").and_then(|v| v.as_array()) {
        for (i, m) in modules.iter().enumerate() {
            if !m.is_object() {
                continue;
            }
            let owner_id = m
                .get("assetManifest")
                .and_then(|d| d.get("ownerId"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| module_owner_id(m, i));
            add_owner("module", &owner_id, m.get("assetManifest"), m.get("assets"));
        }
    }
    if let Some(chars) = db_obj.get("characters").and_then(|v| v.as_array()) {
        for (i, c) in chars.iter().enumerate() {
            if !c.is_object() {
                continue;
            }
            let owner_id = c
                .get("additionalAssetManifest")
                .and_then(|d| d.get("ownerId"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| character_owner_id(c, i));
            add_owner(
                "character",
                &owner_id,
                c.get("additionalAssetManifest"),
                c.get("additionalAssets"),
            );
        }
    }
    if let Some(personas) = db_obj.get("personas").and_then(|v| v.as_array()) {
        for (i, p) in personas.iter().enumerate() {
            let Some(emb) = p.get("embeddedModule").filter(|v| v.is_object()) else {
                continue;
            };
            let owner_id = emb
                .get("assetManifest")
                .and_then(|d| d.get("ownerId"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| persona_owner_id(p, i));
            add_owner(
                "persona-module",
                &owner_id,
                emb.get("assetManifest"),
                emb.get("assets"),
            );
        }
    }

    for id in manifest_ids {
        let verified = store.verify_manifest(db.conn(), &id)?;
        if !verified.ok {
            return Err(format!(
                "Asset manifest verification failed: {id} ({})",
                verified.error.as_deref().unwrap_or("unknown")
            ));
        }
        if let Some(items) = store
            .load_items(db.conn(), &id)
            .map_err(|e| e.to_string())?
        {
            for item in items {
                if let Some(path) = item.get(1) {
                    let bn = stats_basename(path);
                    if !bn.is_empty() {
                        uncleanable.insert(bn);
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn add_archived_character_refs(
    uncleanable: &mut HashSet<String>,
    db: &KvDb,
    db_obj: &Value,
) -> Result<(), String> {
    let referenced = referenced_archive_row_ids(db_obj);
    let mut indexed = HashSet::new();
    for meta in list_archive_metas(db)? {
        let cha_id = meta.get("chaId").and_then(|v| v.as_str()).unwrap_or("");
        let archived_at = meta.get("archivedAt").and_then(|v| v.as_i64()).unwrap_or(0);
        let row_id = archive_row_id(cha_id, archived_at);
        indexed.insert(row_id.clone());
        if referenced.contains(&row_id) && !has_archive_payload(db, cha_id, archived_at)? {
            let label = meta
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&row_id);
            return Err(format!("deactivated character payload missing: {label}"));
        }
        if let Some(refs) = meta.get("assetRefs").and_then(|v| v.as_array()) {
            for r in refs {
                if let Some(s) = r.as_str() {
                    let bn = stats_basename(s);
                    if !bn.is_empty() {
                        uncleanable.insert(bn);
                    }
                }
            }
        }
    }
    for row_id in referenced {
        if !indexed.contains(&row_id) {
            return Err(format!("deactivated character index missing: {row_id}"));
        }
    }
    Ok(())
}

pub struct OrphanArchiveRow {
    pub key: String,
    pub size: usize,
}

pub struct OrphanArchiveRows {
    pub payloads: Vec<OrphanArchiveRow>,
    pub metas: Vec<String>,
    pub bytes: usize,
}

pub fn list_orphan_archive_rows(db: &KvDb, db_obj: &Value) -> Result<OrphanArchiveRows, String> {
    let referenced = referenced_archive_row_ids(db_obj);
    let mut payloads = Vec::new();
    let mut metas = Vec::new();
    let mut bytes = 0usize;
    let youngest_orphan = now_ms() - archive_orphan_grace_ms();

    for key in db.kv_list(Some(ARCHIVE_PREFIX))? {
        if let Some(parsed) = parse_archive_row_key(&key, ARCHIVE_PREFIX) {
            if referenced.contains(&parsed.row_id) || parsed.archived_at > youngest_orphan {
                continue;
            }
        }
        let size = db.kv_size(&key)?.unwrap_or(0);
        payloads.push(OrphanArchiveRow { key, size });
        bytes += size;
    }
    for key in db.kv_list(Some(ARCHIVE_META_PREFIX))? {
        if let Some(parsed) = parse_archive_row_key(&key, ARCHIVE_META_PREFIX) {
            if referenced.contains(&parsed.row_id) || parsed.archived_at > youngest_orphan {
                continue;
            }
        }
        metas.push(key);
    }

    Ok(OrphanArchiveRows {
        payloads,
        metas,
        bytes,
    })
}

pub fn purge_orphan_archive_rows(
    db: &mut KvDb,
    db_obj: &Value,
) -> Result<(usize, usize, usize), String> {
    let orphan = list_orphan_archive_rows(db, db_obj)?;
    let deleted = orphan.payloads.len();
    let metas_cnt = orphan.metas.len();
    let bytes = orphan.bytes;
    db.with_transaction(|tx_db| {
        for it in &orphan.payloads {
            tx_db.kv_del(&it.key)?;
        }
        for key in &orphan.metas {
            tx_db.kv_del(key)?;
        }
        Ok(())
    })?;
    Ok((deleted, metas_cnt, bytes))
}

#[derive(Debug, Clone)]
pub struct ArchiveInlineError {
    pub code: &'static str,
    pub message: String,
}

pub fn inline_archived_characters(
    db: &KvDb,
    db_obj: &mut Value,
) -> Result<(), ArchiveInlineError> {
    let stubs = archived_stubs_of(db_obj);
    let Some(root) = db_obj.as_object_mut() else {
        return Ok(());
    };
    if !stubs.is_empty() {
        let mut chars = root
            .get("characters")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut present: HashSet<String> = chars
            .iter()
            .filter_map(|c| {
                c.get("chaId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
            })
            .collect();
        let mut missing = Vec::new();
        for stub in stubs {
            if present.contains(&stub.cha_id) {
                continue;
            }
            let decoded = decode_archive_payload(db, &stub.cha_id, stub.archived_at)
                .ok()
                .flatten();
            let Some(payload) = decoded else {
                missing.push(if stub.name.is_empty() {
                    stub.cha_id.clone()
                } else {
                    stub.name.clone()
                });
                continue;
            };
            let Some(mut inlined_obj) = payload
                .get("character")
                .and_then(|v| v.as_object())
                .cloned()
            else {
                missing.push(if stub.name.is_empty() {
                    stub.cha_id.clone()
                } else {
                    stub.name.clone()
                });
                continue;
            };
            if let Some(trashed_at) = stub.trashed_at {
                inlined_obj.insert("trashTime".to_string(), Value::Number(trashed_at.into()));
            } else {
                inlined_obj.shift_remove("trashTime");
            }
            chars.push(Value::Object(inlined_obj));
            present.insert(stub.cha_id);
        }
        if !missing.is_empty() {
            return Err(ArchiveInlineError {
                code: "ARCHIVE_PAYLOAD_MISSING",
                message: format!("Deactivated character data missing: {}", missing.join(", ")),
            });
        }
        root.insert("characters".to_string(), Value::Array(chars));
    }
    root.shift_remove("nodeOnlyArchivedCharacters");
    Ok(())
}

fn inlay_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{\{(?:inlay|inlayed|inlayeddata)::(.+?)\}\}").expect("valid regex"))
}

pub fn add_inlay_ref_counts(ref_counts: &mut Map<String, Value>, chats: &[Value]) -> usize {
    let mut messages = 0usize;
    let re = inlay_ref_re();
    let mut scan = |text: &str| {
        for caps in re.captures_iter(text) {
            if let Some(m) = caps.get(1) {
                let id = m.as_str();
                let cur = ref_counts.get(id).and_then(|v| v.as_u64()).unwrap_or(0);
                ref_counts.insert(id.to_string(), Value::Number((cur + 1).into()));
            }
        }
    };

    for chat in chats {
        if let Some(ss) = chat.get("scriptstate").and_then(|v| v.as_object()) {
            for val in ss.values() {
                if let Some(s) = val.as_str() {
                    scan(s);
                }
            }
        }
        let Some(msgs) = chat.get("message").and_then(|v| v.as_array()) else {
            continue;
        };
        for msg in msgs {
            let Some(data) = msg.get("data").and_then(|v| v.as_str()) else {
                continue;
            };
            messages += 1;
            scan(data);
            if let Some(swipes) = msg.get("swipes").and_then(|v| v.as_array()) {
                for swipe in swipes {
                    if let Some(s) = swipe.as_str() {
                        scan(s);
                    }
                }
            }
        }
    }
    messages
}
