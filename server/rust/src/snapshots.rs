use regex::Regex;
use std::sync::OnceLock;

use crate::chunk_store::now_ms;
use crate::db::{KvDb, DB_BLOB_KEY};
use crate::plugin_storage;

pub const DB_BACKUP_PREFIX: &str = "database/dbbackup-";
pub const SNAPSHOT_LIMIT_COUNT_KEY: &str = "config/snapshot-max-count";
pub const SNAPSHOT_LIMIT_BYTES_KEY: &str = "config/snapshot-max-bytes";
pub const SNAPSHOT_LIMIT_DEFAULT_COUNT: usize = 20;
pub const SNAPSHOT_LIMIT_DEFAULT_BYTES: usize = 500 * 1024 * 1024;
pub const SNAPSHOT_LIMIT_MIN_COUNT: usize = 1;
pub const SNAPSHOT_LIMIT_MAX_COUNT: usize = 100;
pub const SNAPSHOT_LIMIT_MIN_BYTES: usize = 10 * 1024 * 1024;
pub const SNAPSHOT_LIMIT_MAX_BYTES: usize = 50 * 1024 * 1024 * 1024;

fn db_backup_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^database/dbbackup-(\d+)\.bin$").expect("valid regex"))
}

pub fn backup_interval_ms() -> i64 {
    std::env::var("POCKETRISU_BACKUP_INTERVAL_MS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(5 * 60 * 1000)
}

pub fn is_snapshot_key(key: &str) -> bool {
    db_backup_key_re().is_match(key)
}

pub fn snapshot_plugin_id(key: &str) -> Result<String, String> {
    db_backup_key_re()
        .captures(key)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .ok_or_else(|| format!("Not a snapshot key: {key}"))
}

fn read_snapshot_config_int(db: &KvDb, key: &str, fallback: usize, min: usize, max: usize) -> usize {
    let Ok(Some(raw)) = db.kv_get(key) else {
        return fallback;
    };
    let text = String::from_utf8_lossy(&raw);
    let Ok(n) = text.trim().parse::<usize>() else {
        return fallback;
    };
    n.clamp(min, max)
}

pub fn get_snapshot_limits(db: &KvDb) -> (usize, usize) {
    let max_count = read_snapshot_config_int(
        db,
        SNAPSHOT_LIMIT_COUNT_KEY,
        SNAPSHOT_LIMIT_DEFAULT_COUNT,
        SNAPSHOT_LIMIT_MIN_COUNT,
        SNAPSHOT_LIMIT_MAX_COUNT,
    );
    let max_bytes = read_snapshot_config_int(
        db,
        SNAPSHOT_LIMIT_BYTES_KEY,
        SNAPSHOT_LIMIT_DEFAULT_BYTES,
        SNAPSHOT_LIMIT_MIN_BYTES,
        SNAPSHOT_LIMIT_MAX_BYTES,
    );
    (max_count, max_bytes)
}

pub fn list_snapshot_keys(db: &KvDb) -> Result<Vec<String>, String> {
    Ok(db
        .kv_list(Some(DB_BACKUP_PREFIX))?
        .into_iter()
        .filter(|k| is_snapshot_key(k))
        .collect())
}

pub fn delete_snapshot(db: &mut KvDb, key: &str) -> Result<(), String> {
    let id = snapshot_plugin_id(key)?;
    let key_owned = key.to_string();
    db.with_transaction(|tx_db| {
        tx_db.kv_del(&key_owned)?;
        plugin_storage::drop_snapshot(tx_db, &id)?;
        Ok(())
    })
}

pub fn trim_snapshots_to_limits(
    db: &mut KvDb,
    restoring_key: Option<&str>,
    pre_import_key: Option<&str>,
) -> Result<(usize, usize), String> {
    let (max_count, max_bytes) = get_snapshot_limits(db);
    let p_sizes = plugin_storage::snapshot_sizer(db)?;

    struct Entry {
        key: String,
        size: usize,
        ts: i64,
    }

    let mut entries = Vec::new();
    for key in list_snapshot_keys(db)? {
        let id = snapshot_plugin_id(&key)?;
        let ts = id.parse::<i64>().unwrap_or(0);
        let p_bytes = plugin_storage::snapshot_usage_for(db, &p_sizes, &id)?.bytes;
        let db_bytes = db.snapshot_footprint(&key)?;
        entries.push(Entry {
            key,
            size: db_bytes + p_bytes,
            ts,
        });
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.ts));

    let mut running_bytes = 0usize;
    let mut to_delete = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        if restoring_key == Some(e.key.as_str()) || pre_import_key == Some(e.key.as_str()) {
            continue;
        }
        let is_first = i == 0;
        let fits_by_count = i < max_count;
        let fits_by_bytes = running_bytes.saturating_add(e.size) <= max_bytes;
        if is_first || (fits_by_count && fits_by_bytes) {
            running_bytes = running_bytes.saturating_add(e.size);
        } else {
            to_delete.push(e.key.clone());
        }
    }

    let deleted_count = to_delete.len();
    for key in to_delete {
        delete_snapshot(db, &key)?;
    }
    Ok((entries.len() - deleted_count, deleted_count))
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SnapshotUsage {
    pub count: usize,
    pub bytes: usize,
    pub logical_bytes: usize,
}

pub fn snapshot_usage(db: &KvDb) -> Result<SnapshotUsage, String> {
    let keys = list_snapshot_keys(db)?;
    let p_sizes = plugin_storage::snapshot_sizer(db)?;
    let mut bytes = 0usize;
    let mut logical_bytes = 0usize;
    for k in &keys {
        let id = snapshot_plugin_id(k)?;
        let plugin = plugin_storage::snapshot_usage_for(db, &p_sizes, &id)?;
        bytes = bytes
            .saturating_add(db.snapshot_footprint(k)?)
            .saturating_add(plugin.bytes);
        logical_bytes = logical_bytes
            .saturating_add(db.kv_size(k)?.unwrap_or(0))
            .saturating_add(plugin.logical_bytes);
    }
    Ok(SnapshotUsage {
        count: keys.len(),
        bytes,
        logical_bytes,
    })
}

pub fn create_backup_and_rotate(
    db: &mut KvDb,
    force: bool,
    last_backup_time: &mut Option<i64>,
    last_snapshot_stamp: &mut i64,
    restoring_key: Option<&str>,
    pre_import_key: Option<&str>,
) -> Result<Option<String>, String> {
    let now = now_ms();
    let interval = backup_interval_ms();
    if !force {
        if let Some(prev) = *last_backup_time {
            if now - prev < interval {
                return Ok(None);
            }
        }
    }
    if db.kv_size(DB_BLOB_KEY)?.is_none() {
        *last_backup_time = Some(now);
        return Ok(None);
    }

    if *last_snapshot_stamp == 0 {
        for key in list_snapshot_keys(db)? {
            if let Ok(id_str) = snapshot_plugin_id(&key) {
                if let Ok(existing) = id_str.parse::<i64>() {
                    if existing > *last_snapshot_stamp {
                        *last_snapshot_stamp = existing;
                    }
                }
            }
        }
    }

    let rounded_now = ((now as f64) / 100.0).round() as i64;
    let mut stamp = rounded_now.max(*last_snapshot_stamp + 1);
    let mut backup_key = String::new();

    db.with_transaction(|tx_db| {
        while tx_db
            .kv_size(&format!("{DB_BACKUP_PREFIX}{stamp}.bin"))?
            .is_some()
        {
            stamp += 1;
        }
        backup_key = format!("{DB_BACKUP_PREFIX}{stamp}.bin");
        tx_db.kv_copy_value(DB_BLOB_KEY, &backup_key)?;
        let pid = snapshot_plugin_id(&backup_key)?;
        plugin_storage::snapshot_to(tx_db, &pid)?;
        Ok(())
    })?;

    *last_snapshot_stamp = stamp;
    *last_backup_time = Some(now);
    trim_snapshots_to_limits(db, restoring_key, pre_import_key)?;
    Ok(Some(backup_key))
}
