use std::collections::{HashMap, HashSet};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::chunk_store::now_ms;
use crate::db::KvDb;

pub const PREFIX: &str = "plugin-storage/";
pub const MIGRATED_MARKER_KEY: &str = "plugin-storage/__migrated__";
pub const MIGRATION_VERSION: i64 = 1;
pub const SNAPSHOT_PREFIX: &str = "plugin-storage-snapshot/";
pub const BLOB_PREFIX: &str = "plugin-storage-blob/";
pub const SNAPSHOT_MAP_VERSION: i64 = 2;

#[derive(Debug, Clone, Serialize)]
pub struct PluginStorageEntry {
    pub key: String,
    pub size: usize,
}

#[derive(Debug, Clone)]
pub struct PluginRawEntry {
    pub key: String,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct SnapshotByteUsage {
    pub bytes: usize,
    pub logical_bytes: usize,
}

#[derive(Debug, Clone, Default)]
pub struct MigrateFromDbResult {
    pub migrated: bool,
    pub keys: usize,
    pub bytes: usize,
    pub skipped: usize,
}

pub fn encode_key(plugin_key: &str) -> String {
    URL_SAFE_NO_PAD.encode(plugin_key.as_bytes())
}

pub fn decode_key(kv_key: &str) -> String {
    let encoded = kv_key.strip_prefix(PREFIX).unwrap_or(kv_key);
    let trimmed = encoded.trim_end_matches('=');
    match URL_SAFE_NO_PAD.decode(trimmed) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).to_string(),
        Err(_) => String::new(),
    }
}

pub fn kv_key_for(plugin_key: &str) -> String {
    format!("{PREFIX}{}", encode_key(plugin_key))
}

pub fn snapshot_prefix_for(snapshot_id: &str) -> String {
    format!("{SNAPSHOT_PREFIX}{snapshot_id}/")
}

pub fn snapshot_map_key_for(snapshot_id: &str) -> String {
    format!("{SNAPSHOT_PREFIX}{snapshot_id}")
}

pub fn blob_key_for(sha: &str) -> String {
    format!("{BLOB_PREFIX}{sha}")
}

fn sha256_hex(buf: &[u8]) -> String {
    hex::encode(Sha256::digest(buf))
}

pub fn serialize_value(value: &Value) -> Vec<u8> {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "null".to_string())
        .into_bytes()
}

pub fn list(db: &KvDb) -> Result<Vec<PluginStorageEntry>, String> {
    let mut out = Vec::new();
    for entry in db.kv_list_with_sizes(PREFIX)? {
        if entry.key == MIGRATED_MARKER_KEY {
            continue;
        }
        out.push(PluginStorageEntry {
            key: decode_key(&entry.key),
            size: entry.size,
        });
    }
    Ok(out)
}

pub fn get(db: &KvDb, plugin_key: &str) -> Result<Option<Value>, String> {
    let Some(raw) = db.kv_get(&kv_key_for(plugin_key))? else {
        return Ok(None);
    };
    let text = String::from_utf8_lossy(&raw);
    let parsed = serde_json::from_str(&text)
        .map_err(|e| format!("plugin-storage JSON parse for '{plugin_key}': {e}"))?;
    Ok(Some(parsed))
}

pub fn set(db: &KvDb, plugin_key: &str, value: &Value) -> Result<(), String> {
    db.kv_set(&kv_key_for(plugin_key), &serialize_value(value))
}

pub fn remove(db: &KvDb, plugin_key: &str) -> Result<(), String> {
    db.kv_del(&kv_key_for(plugin_key))
}

pub fn remove_all(db: &KvDb) -> Result<(), String> {
    db.kv_del_prefix(PREFIX)
}

pub fn is_migrated(db: &KvDb) -> Result<bool, String> {
    Ok(db.kv_get(MIGRATED_MARKER_KEY)?.is_some())
}

pub fn entries_raw(db: &KvDb) -> Result<Vec<PluginRawEntry>, String> {
    let mut out = Vec::new();
    for entry in db.kv_list_with_sizes(PREFIX)? {
        if entry.key == MIGRATED_MARKER_KEY {
            continue;
        }
        if let Some(raw) = db.kv_get(&entry.key)? {
            out.push(PluginRawEntry {
                key: decode_key(&entry.key),
                text: String::from_utf8_lossy(&raw).to_string(),
            });
        }
    }
    Ok(out)
}

pub fn read_all(db: &KvDb) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    for entry in db.kv_list_with_sizes(PREFIX)? {
        if entry.key == MIGRATED_MARKER_KEY {
            continue;
        }
        let Some(raw) = db.kv_get(&entry.key)? else {
            continue;
        };
        let text = String::from_utf8_lossy(&raw);
        let val: Value = serde_json::from_str(&text)
            .map_err(|e| format!("plugin-storage readAll parse {}: {e}", entry.key))?;
        out.insert(decode_key(&entry.key), val);
    }
    Ok(out)
}

type SnapshotMap = (Option<String>, Vec<(String, String)>);

fn read_snapshot_map(db: &KvDb, snapshot_id: &str) -> Result<Option<SnapshotMap>, String> {
    let Some(raw) = db.kv_get(&snapshot_map_key_for(snapshot_id))? else {
        return Ok(None);
    };
    let parsed: Value = serde_json::from_slice(&raw)
        .map_err(|e| format!("plugin-storage snapshot map {snapshot_id} parse failed: {e}"))?;
    let Some(entries_val) = parsed.get("entries").and_then(|v| v.as_array()) else {
        return Err(format!("plugin-storage snapshot map {snapshot_id} is malformed"));
    };
    let marker = parsed
        .get("marker")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let mut entries = Vec::with_capacity(entries_val.len());
    for pair in entries_val {
        let Some(arr) = pair.as_array() else {
            return Err(format!("plugin-storage snapshot map {snapshot_id} pair malformed"));
        };
        if arr.len() < 2 {
            return Err(format!("plugin-storage snapshot map {snapshot_id} pair too short"));
        }
        let enc = arr[0]
            .as_str()
            .ok_or_else(|| format!("plugin-storage snapshot map {snapshot_id} bad key"))?
            .to_string();
        let sha = arr[1]
            .as_str()
            .ok_or_else(|| format!("plugin-storage snapshot map {snapshot_id} bad sha"))?
            .to_string();
        entries.push((enc, sha));
    }
    Ok(Some((marker, entries)))
}

struct MapRow {
    id: String,
    size: usize,
    entries: Vec<(String, String)>,
}

fn list_snapshot_maps(db: &KvDb) -> Result<Vec<MapRow>, String> {
    let mut out = Vec::new();
    for entry in db.kv_list_with_sizes(SNAPSHOT_PREFIX)? {
        let id = &entry.key[SNAPSHOT_PREFIX.len()..];
        if id.contains('/') {
            continue;
        }
        if let Some((_, entries)) = read_snapshot_map(db, id)? {
            out.push(MapRow {
                id: id.to_string(),
                size: entry.size,
                entries,
            });
        }
    }
    Ok(out)
}

pub fn snapshot_to(db: &KvDb, snapshot_id: &str) -> Result<(), String> {
    db.kv_del_prefix(&snapshot_prefix_for(snapshot_id))?;
    let mut entries: Vec<Value> = Vec::new();
    let mut marker: Value = Value::Null;
    let now = now_ms();

    for row in db.kv_list_with_sizes(PREFIX)? {
        let raw_opt: Option<Vec<u8>> = db
            .conn()
            .prepare_cached("SELECT value FROM kv WHERE key = ?1")
            .map_err(|e| format!("prepare snapshot_to get: {e}"))?
            .query_row(params![row.key], |r| r.get(0))
            .optional()
            .map_err(|e| format!("query snapshot_to get: {e}"))?;
        let Some(raw) = raw_opt else {
            continue;
        };
        if row.key == MIGRATED_MARKER_KEY {
            marker = Value::String(String::from_utf8_lossy(&raw).to_string());
            continue;
        }
        let sha = sha256_hex(&raw);
        db.conn()
            .prepare_cached("INSERT OR IGNORE INTO kv (key, value, updated_at) VALUES (?1, ?2, ?3)")
            .map_err(|e| format!("prepare insert blob: {e}"))?
            .execute(params![blob_key_for(&sha), raw, now])
            .map_err(|e| format!("exec insert blob: {e}"))?;
        let enc = &row.key[PREFIX.len()..];
        entries.push(Value::Array(vec![
            Value::String(enc.to_string()),
            Value::String(sha),
        ]));
    }

    let map_json = serde_json::json!({
        "v": SNAPSHOT_MAP_VERSION,
        "marker": marker,
        "entries": entries,
    });
    let bytes = serde_json::to_vec(&map_json).map_err(|e| format!("serialize snapshot map: {e}"))?;
    db.kv_set(&snapshot_map_key_for(snapshot_id), &bytes)
}

pub fn restore_from(db: &KvDb, snapshot_id: &str) -> Result<(), String> {
    let map = read_snapshot_map(db, snapshot_id)?;
    db.kv_del_prefix(PREFIX)?;
    let Some((marker, entries)) = map else {
        let from_prefix = snapshot_prefix_for(snapshot_id);
        let escaped = crate::db::like_prefix(&from_prefix);
        db.conn()
            .execute(
                "INSERT OR REPLACE INTO kv (key, value, updated_at) \
                 SELECT ?1 || substr(key, ?2), value, updated_at FROM kv WHERE key LIKE ?3 ESCAPE '\\'",
                params![PREFIX, (from_prefix.len() + 1) as i64, escaped],
            )
            .map_err(|e| format!("restore legacy plugin snapshot: {e}"))?;
        return Ok(());
    };

    let now = now_ms();
    let mut stmt = db
        .conn()
        .prepare_cached(
            "INSERT OR REPLACE INTO kv (key, value, updated_at) \
             SELECT ?1, value, ?2 FROM kv WHERE key = ?3",
        )
        .map_err(|e| format!("prepare restore_from: {e}"))?;

    for (enc, sha) in entries {
        let live_key = format!("{PREFIX}{enc}");
        let bkey = blob_key_for(&sha);
        let changes = stmt
            .execute(params![live_key, now, bkey])
            .map_err(|e| format!("exec restore_from: {e}"))?;
        if changes != 1 {
            return Err(format!(
                "plugin-storage snapshot {snapshot_id}: blob {sha} missing for key {enc}"
            ));
        }
    }
    if let Some(m) = marker {
        db.kv_set(MIGRATED_MARKER_KEY, m.as_bytes())?;
    }
    Ok(())
}

pub fn gc_blobs(db: &KvDb) -> Result<usize, String> {
    let mut referenced = HashSet::new();
    for map_row in list_snapshot_maps(db)? {
        let blob_exists = !db
            .kv_list_with_sizes(&format!("database/dbbackup-{}.bin", map_row.id))?
            .is_empty();
        if !blob_exists {
            db.kv_del(&snapshot_map_key_for(&map_row.id))?;
            db.kv_del_prefix(&snapshot_prefix_for(&map_row.id))?;
            continue;
        }
        for (_, sha) in map_row.entries {
            referenced.insert(sha);
        }
    }
    let mut removed = 0usize;
    for entry in db.kv_list_with_sizes(BLOB_PREFIX)? {
        let sha = &entry.key[BLOB_PREFIX.len()..];
        if referenced.contains(sha) {
            continue;
        }
        db.kv_del(&entry.key)?;
        removed += 1;
    }
    Ok(removed)
}

pub fn drop_snapshot(db: &mut KvDb, snapshot_id: &str) -> Result<(), String> {
    let id = snapshot_id.to_string();
    db.with_transaction(|tx_db| {
        tx_db.kv_del(&snapshot_map_key_for(&id))?;
        tx_db.kv_del_prefix(&snapshot_prefix_for(&id))?;
        gc_blobs(tx_db)?;
        Ok(())
    })
}

fn legacy_snapshot_bytes(db: &KvDb, snapshot_id: &str) -> Result<usize, String> {
    let mut total = 0usize;
    for entry in db.kv_list_with_sizes(&snapshot_prefix_for(snapshot_id))? {
        total += entry.size;
    }
    Ok(total)
}

pub fn snapshot_sizer(db: &KvDb) -> Result<HashMap<String, SnapshotByteUsage>, String> {
    let maps = list_snapshot_maps(db)?;
    let mut blob_sizes = HashMap::new();
    for entry in db.kv_list_with_sizes(BLOB_PREFIX)? {
        blob_sizes.insert(entry.key[BLOB_PREFIX.len()..].to_string(), entry.size);
    }

    let mut referrers: HashMap<String, usize> = HashMap::new();
    let mut shas_of: HashMap<String, HashSet<String>> = HashMap::new();
    for m in &maps {
        let shas: HashSet<String> = m.entries.iter().map(|(_, s)| s.clone()).collect();
        for s in &shas {
            *referrers.entry(s.clone()).or_insert(0) += 1;
        }
        shas_of.insert(m.id.clone(), shas);
    }

    let mut out = HashMap::new();
    for m in &maps {
        let mut bytes = m.size;
        if let Some(shas) = shas_of.get(&m.id) {
            for s in shas {
                if referrers.get(s).copied() == Some(1) {
                    bytes += blob_sizes.get(s).copied().unwrap_or(0);
                }
            }
        }
        let mut logical_bytes = m.size;
        for (_, sha) in &m.entries {
            logical_bytes += blob_sizes.get(sha).copied().unwrap_or(0);
        }
        out.insert(m.id.clone(), SnapshotByteUsage { bytes, logical_bytes });
    }
    Ok(out)
}

pub fn snapshot_usage_for(
    db: &KvDb,
    map: &HashMap<String, SnapshotByteUsage>,
    snapshot_id: &str,
) -> Result<SnapshotByteUsage, String> {
    if let Some(u) = map.get(snapshot_id) {
        return Ok(u.clone());
    }
    let legacy = legacy_snapshot_bytes(db, snapshot_id)?;
    Ok(SnapshotByteUsage {
        bytes: legacy,
        logical_bytes: legacy,
    })
}

pub fn migrate_from_db<F>(
    db: &mut KvDb,
    db_object: &Value,
    kv_wins_on_remigration: bool,
    create_snapshot: Option<F>,
) -> Result<MigrateFromDbResult, String>
where
    F: FnMut(&mut KvDb) -> Result<(), String>,
{
    let Some(storage) = db_object.get("pluginCustomStorage").and_then(|v| v.as_object()) else {
        return Ok(MigrateFromDbResult::default());
    };
    migrate_legacy_storage(db, storage, kv_wins_on_remigration, create_snapshot)
}

pub(crate) fn migrate_legacy_storage<F>(
    db: &mut KvDb,
    storage: &Map<String, Value>,
    kv_wins_on_remigration: bool,
    mut create_snapshot: Option<F>,
) -> Result<MigrateFromDbResult, String>
where
    F: FnMut(&mut KvDb) -> Result<(), String>,
{
    if storage.is_empty() {
        return Ok(MigrateFromDbResult::default());
    }

    let remigration = is_migrated(db)?;
    if !remigration {
        if let Some(ref mut cb) = create_snapshot {
            cb(db)?;
        }
    }

    let keys_owned: Vec<String> = storage.keys().cloned().collect();
    db.with_transaction(|tx_db| {
        let mut expected: HashMap<String, usize> = HashMap::new();
        let mut bytes = 0usize;
        let mut skipped = 0usize;
        let mut written_keys = 0usize;

        for key in &keys_owned {
            let kv_key = kv_key_for(key);
            if remigration && kv_wins_on_remigration && tx_db.kv_get(&kv_key)?.is_some() {
                skipped += 1;
                continue;
            }
            written_keys += 1;
            let buf = serialize_value(&storage[key]);
            tx_db.kv_set(&kv_key, &buf)?;
            expected.insert(kv_key, buf.len());
            bytes += buf.len();
        }

        let mut actual = HashMap::new();
        for entry in tx_db.kv_list_with_sizes(PREFIX)? {
            actual.insert(entry.key, entry.size);
        }

        let mut seen = 0usize;
        let mut actual_bytes = 0usize;
        for (kv_key, size) in &expected {
            let got = actual
                .get(kv_key)
                .ok_or_else(|| format!("plugin-storage migration: key missing after write ({kv_key})"))?;
            if got != size {
                return Err(format!(
                    "plugin-storage migration: size mismatch for {kv_key} ({got} != {size})"
                ));
            }
            seen += 1;
            actual_bytes += *got;
        }
        if seen != written_keys || actual_bytes != bytes {
            return Err(format!(
                "plugin-storage migration: verification failed ({seen}/{written_keys} keys, {actual_bytes}/{bytes} bytes)"
            ));
        }

        let marker_json = serde_json::json!({
            "version": MIGRATION_VERSION,
            "at": now_ms(),
            "keys": written_keys,
        });
        tx_db.kv_set(
            MIGRATED_MARKER_KEY,
            serde_json::to_string(&marker_json)
                .unwrap_or_default()
                .as_bytes(),
        )?;

        Ok(MigrateFromDbResult {
            migrated: true,
            keys: written_keys,
            bytes,
            skipped,
        })
    })
}
