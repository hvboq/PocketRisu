use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use crate::chunk_store::now_ms;

pub const LEGACY_MAP_KEY: &str = "_coldplugin";
pub const INDEX_KEY: &str = "_coldpluginIndex";
pub const RESERVED_KEYS: &[&str] = &[INDEX_KEY, LEGACY_MAP_KEY];
pub const INDEX_TYPE: &str = "risu-plugin-storage-index";
pub const INDEX_VERSION: i64 = 1;
const SHADOWED_SAMPLE_LIMIT: usize = 200;

pub fn is_reserved_key(key: &str) -> bool {
    RESERVED_KEYS.contains(&key)
}

pub fn has_reserved_keys(storage: Option<&Value>) -> bool {
    let Some(map) = storage.and_then(|v| v.as_object()) else {
        return false;
    };
    RESERVED_KEYS.iter().any(|k| map.contains_key(*k))
}

#[derive(Debug, Clone)]
enum IndexEntrySource {
    Large(String),
    Json(String),
}

fn read_index_entries<F>(
    pointer: &str,
    read_cold: &mut F,
) -> Result<(Vec<(String, IndexEntrySource)>, usize), String>
where
    F: FnMut(&str) -> Result<Option<Value>, String>,
{
    let Some(index) = read_cold(pointer)? else {
        return Err("index item not found".to_string());
    };
    let Some(obj) = index.as_object() else {
        return Err("not a plugin storage index".to_string());
    };
    if obj.get("type").and_then(|v| v.as_str()) != Some(INDEX_TYPE) {
        return Err("not a plugin storage index".to_string());
    }
    let version = obj.get("version").and_then(|v| v.as_i64()).unwrap_or(-1);
    if version != INDEX_VERSION {
        return Err(format!("unsupported index version {version}"));
    }
    let Some(entries_arr) = obj.get("entries").and_then(|v| v.as_array()) else {
        return Err("malformed index".to_string());
    };
    let Some(trash_arr) = obj.get("trash").and_then(|v| v.as_array()) else {
        return Err("malformed index".to_string());
    };

    let mut by_key: HashMap<String, IndexEntrySource> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for entry in entries_arr {
        let Some(k) = entry.get("k").and_then(|v| v.as_str()) else {
            continue;
        };
        let src = if let Some(l) = entry.get("l").and_then(|v| v.as_str()) {
            IndexEntrySource::Large(l.to_string())
        } else if let Some(s) = entry.get("s").and_then(|v| v.as_str()) {
            IndexEntrySource::Json(s.to_string())
        } else {
            continue;
        };
        if !by_key.contains_key(k) {
            order.push(k.to_string());
        }
        by_key.insert(k.to_string(), src);
    }

    let ordered = order
        .into_iter()
        .filter_map(|k| by_key.remove(&k).map(|src| (k, src)))
        .collect();
    Ok((ordered, trash_arr.len()))
}

fn sample_vec(keys: &[String]) -> Vec<Value> {
    keys.iter()
        .take(SHADOWED_SAMPLE_LIMIT)
        .cloned()
        .map(Value::String)
        .collect()
}

pub struct UpstreamResolveResult {
    pub assign: Vec<(String, Value)>,
    pub record: Option<Value>,
    pub restored: usize,
    pub failed: usize,
}

pub fn resolve_upstream_plugin_storage<R, P>(
    storage: &Map<String, Value>,
    mut read_cold: R,
    mut is_present: P,
    source: &str,
) -> UpstreamResolveResult
where
    R: FnMut(&str) -> Result<Option<Value>, String>,
    P: FnMut(&str) -> bool,
{
    let mut assign = Vec::new();
    let mut assigned = HashSet::new();
    let mut record = Map::new();
    record.insert("source".to_string(), Value::String(source.to_string()));
    record.insert("at".to_string(), Value::Number(now_ms().into()));

    let mut failed = 0usize;
    let mut keep_record = false;
    let mut index_entries: Vec<(String, IndexEntrySource)> = Vec::new();
    let mut index_key_set = HashSet::new();

    if let Some(pointer_val) = storage.get(INDEX_KEY) {
        record.insert("pointer".to_string(), pointer_val.clone());
        keep_record = true;
        match pointer_val.as_str() {
            Some(pointer) if !pointer.is_empty() => {
                match read_index_entries(pointer, &mut read_cold) {
                    Ok((entries, trash_count)) => {
                        for (k, _) in &entries {
                            index_key_set.insert(k.clone());
                        }
                        index_entries = entries;
                        record.insert("trashCount".to_string(), Value::Number(trash_count.into()));
                    }
                    Err(msg) => {
                        record.insert("pointerError".to_string(), Value::String(msg));
                        failed += 1;
                    }
                }
            }
            _ => {
                record.insert(
                    "pointerError".to_string(),
                    Value::String("invalid pointer".to_string()),
                );
                failed += 1;
            }
        }
    }

    let mut shadowed_index = Vec::new();
    let mut failed_entries = Vec::new();
    for (key, entry) in index_entries {
        if is_reserved_key(&key) {
            continue;
        }
        if is_present(&key) {
            shadowed_index.push(key);
            continue;
        }
        let val_res = match &entry {
            IndexEntrySource::Large(id) => match read_cold(id) {
                Ok(Some(v)) => Ok(v),
                Ok(None) => Err("large item not found".to_string()),
                Err(e) => Err(e),
            },
            IndexEntrySource::Json(raw) => serde_json::from_str::<Value>(raw).map_err(|e| e.to_string()),
        };
        match val_res {
            Ok(v) => {
                assigned.insert(key.clone());
                assign.push((key, v));
            }
            Err(_) => {
                let mut f = Map::new();
                f.insert("k".to_string(), Value::String(key));
                if let IndexEntrySource::Large(id) = entry {
                    f.insert("l".to_string(), Value::String(id));
                }
                failed_entries.push(Value::Object(f));
                failed += 1;
            }
        }
    }

    let mut legacy_failed = Map::new();
    let mut shadowed_legacy = Vec::new();
    if let Some(legacy_val) = storage.get(LEGACY_MAP_KEY) {
        if let Some(legacy_map) = legacy_val.as_object() {
            for (key, id_val) in legacy_map {
                if is_reserved_key(key) {
                    continue;
                }
                if index_key_set.contains(key) || assigned.contains(key) || is_present(key) {
                    shadowed_legacy.push(key.clone());
                    continue;
                }
                let val_opt = id_val
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .and_then(|id| read_cold(id).ok().flatten());
                match val_opt {
                    Some(v) => {
                        assigned.insert(key.clone());
                        assign.push((key.clone(), v));
                    }
                    None => {
                        legacy_failed.insert(key.clone(), id_val.clone());
                        failed += 1;
                    }
                }
            }
        } else {
            record.insert("invalidLegacyMap".to_string(), legacy_val.clone());
            keep_record = true;
        }
    }

    if !failed_entries.is_empty() {
        record.insert("failedEntries".to_string(), Value::Array(failed_entries));
    }
    if !legacy_failed.is_empty() {
        record.insert("legacyFailed".to_string(), Value::Object(legacy_failed));
    }
    if !shadowed_index.is_empty() {
        record.insert(
            "shadowedIndexCount".to_string(),
            Value::Number(shadowed_index.len().into()),
        );
        record.insert(
            "shadowedIndexKeys".to_string(),
            Value::Array(sample_vec(&shadowed_index)),
        );
    }
    if !shadowed_legacy.is_empty() {
        record.insert(
            "shadowedLegacyCount".to_string(),
            Value::Number(shadowed_legacy.len().into()),
        );
        record.insert(
            "shadowedLegacyKeys".to_string(),
            Value::Array(sample_vec(&shadowed_legacy)),
        );
    }
    if failed > 0 || !shadowed_index.is_empty() || !shadowed_legacy.is_empty() {
        keep_record = true;
    }

    let restored = assign.len();
    UpstreamResolveResult {
        assign,
        record: if keep_record {
            Some(Value::Object(record))
        } else {
            None
        },
        restored,
        failed,
    }
}
