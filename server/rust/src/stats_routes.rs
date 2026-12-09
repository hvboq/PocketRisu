use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};

use crate::archive_guards::{
    add_archived_character_refs, add_live_manifest_refs, archived_stubs_of,
    build_uncleanable_set, collect_plugin_storage_asset_refs, has_archive_payload,
    list_orphan_archive_rows, read_archive_meta, stats_basename, ARCHIVE_PREFIX,
};
use crate::auth::{check_active_session, check_auth};
use crate::backup::{estimate_server_backup_size, is_valid_backup_filename};
use crate::chat_store::{db_hex_key, ensure_chat_store_for_read, flush_pending_db, load_db_cache_if_missing};
use crate::chunk_store::now_ms;
use crate::db::{KvEntrySize, DB_BLOB_KEY};
use crate::disk_space::{disk_free_stat, same_filesystem};
use crate::inlays::sum_inlay_fs_bytes;
use crate::plugin_storage;
use crate::risu_save::decode_risu_save;
use crate::snapshots::{is_snapshot_key, snapshot_plugin_id, DB_BACKUP_PREFIX};
use crate::state::AppState;

const ASSET_PREFIXES: &[&str] = &[
    "assets/",
    "remotes/",
    "inlay/",
    "inlay_thumb/",
    "inlay_meta/",
    "inlay_info/",
    "coldstorage/",
    "archive/",
    "archive-meta/",
];
const AUTO_SWEEP_GRACE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

fn file_size_or_zero(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn is_truthy_json(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

fn decode_remote_meta_last_used(raw: Option<&[u8]>) -> Option<i64> {
    let bytes = raw?;
    let val: Value = serde_json::from_slice(bytes).ok()?;
    val.get("lastUsed")
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite())
        .map(|n| n as i64)
}

fn is_new_save_with_nothing_to_sweep(
    state: &AppState,
    db_obj: &Value,
    include_assets: bool,
    include_remotes: bool,
    assets: &[KvEntrySize],
) -> bool {
    let Some(obj) = db_obj.as_object() else {
        return false;
    };
    if obj.contains_key("characters") {
        return false;
    }
    if include_assets && !assets.is_empty() {
        return false;
    }
    if include_remotes {
        let has_remotes = state
            .db
            .lock()
            .expect("db lock")
            .kv_list(Some("remotes/"))
            .map(|k| !k.is_empty())
            .unwrap_or(true);
        if has_remotes {
            return false;
        }
    }
    true
}

fn empty_asset_sweep() -> Value {
    json!({
        "ok": true,
        "deleted": 0,
        "assetsDeleted": 0,
        "remotesDeleted": 0,
        "bytes": 0,
        "scanned": 0,
    })
}

async fn compute_asset_sweep(
    state: &Arc<AppState>,
    include_assets: bool,
    asset_grace_ms: i64,
    include_remotes: bool,
    checkpoint_label: &str,
) -> Result<Value, String> {
    let assets = if include_assets {
        state
            .db
            .lock()
            .expect("db lock")
            .kv_list_with_sizes("assets/")?
    } else {
        Vec::new()
    };

    let mut uncleanable: HashSet<String> = HashSet::new();
    let db_obj: Value;

    if include_assets {
        flush_pending_db(state, checkpoint_label).await?;
        let raw_opt = state.db.lock().expect("db lock").kv_get(DB_BLOB_KEY)?;
        let Some(raw) = raw_opt else {
            return Err("No database blob".to_string());
        };
        db_obj = decode_risu_save(&raw)?;
        if is_new_save_with_nothing_to_sweep(state, &db_obj, include_assets, include_remotes, &assets)
        {
            return Ok(empty_asset_sweep());
        }
        if !db_obj.get("characters").map(|v| v.is_array()).unwrap_or(false) {
            return Err("Database decode failed".to_string());
        }
        uncleanable.extend(build_uncleanable_set(&db_obj, true));
        {
            let db = state.db.lock().expect("db lock");
            let mut manifests = state.asset_manifests.lock().expect("manifests lock");
            add_live_manifest_refs(&mut uncleanable, &db, &mut manifests, &db_obj)
                .map_err(|e| format!("Manifest reference scan failed — refusing to purge: {e}"))?;
            add_archived_character_refs(&mut uncleanable, &db, &db_obj).map_err(|e| {
                format!("Deactivated-character reference scan failed — refusing to purge: {e}")
            })?;
        }
        if uncleanable.is_empty() && !assets.is_empty() {
            return Err("Reference scan produced no references — refusing to purge".to_string());
        }
        let plugin_refs = {
            let db = state.db.lock().expect("db lock");
            collect_plugin_storage_asset_refs(&db)
        };
        uncleanable.extend(plugin_refs);
    } else {
        if !load_db_cache_if_missing(state, false).await? {
            return Err("No database blob".to_string());
        }
        db_obj = state
            .cache
            .lock()
            .expect("cache lock")
            .db_cache
            .get(&db_hex_key())
            .cloned()
            .unwrap_or(Value::Null);
        if is_new_save_with_nothing_to_sweep(state, &db_obj, include_assets, include_remotes, &assets)
        {
            return Ok(empty_asset_sweep());
        }
        if !db_obj.get("characters").map(|v| v.is_array()).unwrap_or(false) {
            return Err("Database decode failed".to_string());
        }
    }

    let now = now_ms();
    let mut db = state.db.lock().expect("db lock");
    let mut asset_victims: Vec<KvEntrySize> = Vec::new();
    if include_assets {
        for it in &assets {
            if uncleanable.contains(&stats_basename(&it.key)) {
                continue;
            }
            if asset_grace_ms > 0 {
                let updated = db.kv_get_updated_at(&it.key)?.unwrap_or(0);
                if now - updated <= asset_grace_ms {
                    continue;
                }
            }
            asset_victims.push(it.clone());
        }
    }

    let mut remote_victims: Vec<KvEntrySize> = Vec::new();
    let mut remote_meta_creates: Vec<String> = Vec::new();
    let mut remotes_scanned = 0usize;

    if include_remotes {
        let mut character_ids: HashSet<String> = HashSet::new();
        if let Some(chars) = db_obj.get("characters").and_then(|v| v.as_array()) {
            for v in chars {
                if let Some(id) = v.get("chaId").and_then(|x| x.as_str()).filter(|s| !s.is_empty())
                {
                    character_ids.insert(id.to_string());
                }
            }
        }
        for stub in archived_stubs_of(&db_obj) {
            character_ids.insert(stub.cha_id);
        }

        let remote_rows = db.kv_list_with_sizes("remotes/")?;
        let remote_by_key: HashMap<String, KvEntrySize> = remote_rows
            .iter()
            .map(|r| (r.key.clone(), r.clone()))
            .collect();

        for it in &remote_rows {
            if it.key.ends_with(".meta") {
                continue;
            }
            remotes_scanned += 1;
            let base = stats_basename(&it.key);
            let Some(cha_id) = base.strip_suffix(".local.bin") else {
                continue;
            };
            if character_ids.contains(cha_id) {
                continue;
            }

            let meta_key = format!("{}.meta", it.key);
            let Some(meta) = remote_by_key.get(&meta_key) else {
                remote_meta_creates.push(meta_key);
                continue;
            };
            let meta_raw = db.kv_get(&meta_key).ok().flatten();
            let last_used = decode_remote_meta_last_used(meta_raw.as_deref()).unwrap_or(0);
            let updated = db.kv_get_updated_at(&it.key)?.unwrap_or(0);
            let newest_use = updated.max(last_used);
            if now - newest_use > AUTO_SWEEP_GRACE_MS {
                remote_victims.push(it.clone());
                remote_victims.push(meta.clone());
            }
        }

        for it in &remote_rows {
            if let Some(remote_key) = it.key.strip_suffix(".meta") {
                if !remote_by_key.contains_key(remote_key) {
                    remote_victims.push(it.clone());
                }
            }
        }
    }

    let victims: Vec<KvEntrySize> = asset_victims
        .iter()
        .cloned()
        .chain(remote_victims.iter().cloned())
        .collect();
    let meta_payload = serde_json::to_vec(&json!({ "lastUsed": now })).unwrap_or_default();
    db.with_transaction(|tx_db| {
        for key in &remote_meta_creates {
            tx_db.kv_set(key, &meta_payload)?;
        }
        for it in &victims {
            tx_db.kv_del(&it.key)?;
        }
        Ok(())
    })?;

    let deleted_total = victims.len();
    let bytes: usize = victims.iter().map(|it| it.size).sum();
    if deleted_total > 0 {
        let _ = db.checkpoint_wal("TRUNCATE");
    }

    Ok(json!({
        "ok": true,
        "deleted": asset_victims.len(),
        "assetsDeleted": asset_victims.len(),
        "remotesDeleted": remote_victims.len(),
        "bytes": bytes,
        "scanned": assets.len() + remotes_scanned,
    }))
}

pub async fn get_db_stats(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let db_file_path = state.save_dir.join("risuai.db");
    let wal_path = state.save_dir.join("risuai.db-wal");
    let shm_path = state.save_dir.join("risuai.db-shm");
    let files = json!({
        "db": file_size_or_zero(&db_file_path),
        "wal": file_size_or_zero(&wal_path),
        "shm": file_size_or_zero(&shm_path),
    });

    let disk = disk_free_stat(&state.save_dir);
    let cur_backups_dir = state.current_backups_dir();
    let backup_disk = if cur_backups_dir == state.default_backups_dir {
        json!({
            "free": disk.free,
            "total": disk.total,
            "path": cur_backups_dir.to_string_lossy(),
            "sameAsSaveDir": true,
        })
    } else {
        let b_disk = disk_free_stat(&cur_backups_dir);
        let same = same_filesystem(&state.save_dir, &cur_backups_dir);
        json!({
            "free": b_disk.free,
            "total": b_disk.total,
            "path": cur_backups_dir.to_string_lossy(),
            "sameAsSaveDir": same,
        })
    };

    let (
        sqlite_stats,
        orphan_chunk_bytes,
        live_chunked,
        prefixes,
        backup_kv_info,
        estimated_backup_size,
        archive_orphan,
        trashed,
        orphan,
        etag,
    ) = {
        let db = state.db.lock().expect("db lock");
        let sql_s = match db.sqlite_stats() {
            Ok(s) => s,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response();
            }
        };
        let orphan_chunk_bytes = db.reclaimable_chunk_bytes().unwrap_or(0);
        let live_chunked = db.is_db_blob_chunked().unwrap_or(false);
        let db_blob_size = db.kv_size(DB_BLOB_KEY).ok().flatten().unwrap_or(0);

        let mut prefixes = Map::new();
        prefixes.insert(
            DB_BLOB_KEY.to_string(),
            json!({ "totalSize": db_blob_size, "count": usize::from(db_blob_size > 0) }),
        );

        let backup_keys = db.kv_list(Some(DB_BACKUP_PREFIX)).unwrap_or_default();
        let p_sizes = plugin_storage::snapshot_sizer(&db).unwrap_or_default();
        let mut backup_total = 0usize;
        let mut backup_oldest: Option<i64> = None;
        let mut backup_newest: Option<i64> = None;
        for k in &backup_keys {
            let plugin_logical = if is_snapshot_key(k) {
                snapshot_plugin_id(k)
                    .ok()
                    .and_then(|pid| plugin_storage::snapshot_usage_for(&db, &p_sizes, &pid).ok())
                    .map(|u| u.logical_bytes)
                    .unwrap_or(0)
            } else {
                0
            };
            let sz = db.kv_size(k).ok().flatten().unwrap_or(0) + plugin_logical;
            backup_total += sz;
            if let Some(stem) = k
                .strip_prefix(DB_BACKUP_PREFIX)
                .and_then(|s| s.strip_suffix(".bin"))
            {
                if let Ok(ts_raw) = stem.parse::<i64>() {
                    let ts = ts_raw.saturating_mul(100);
                    backup_oldest = Some(backup_oldest.map_or(ts, |o| o.min(ts)));
                    backup_newest = Some(backup_newest.map_or(ts, |n| n.max(ts)));
                }
            }
        }
        prefixes.insert(
            DB_BACKUP_PREFIX.to_string(),
            json!({ "totalSize": backup_total, "count": backup_keys.len() }),
        );

        for &p in ASSET_PREFIXES {
            if p == ARCHIVE_PREFIX {
                let keys = db.kv_list(Some(p)).unwrap_or_default();
                let mut total = 0usize;
                for k in &keys {
                    total += db.kv_size(k).ok().flatten().unwrap_or(0);
                }
                prefixes.insert(
                    p.to_string(),
                    json!({ "totalSize": total, "count": keys.len() }),
                );
            } else {
                let items = db.kv_list_with_sizes(p).unwrap_or_default();
                let total: usize = items.iter().map(|it| it.size).sum();
                prefixes.insert(
                    p.to_string(),
                    json!({ "totalSize": total, "count": items.len() }),
                );
            }
        }

        let estimated_backup_size = estimate_server_backup_size(&db, &state.inlay_dir);

        let (stripped_opt, etag) = {
            let cache = state.cache.lock().expect("cache lock");
            (cache.db_cache.get(&db_hex_key()).cloned(), cache.db_etag.clone())
        };

        let mut trashed = json!({ "count": 0, "available": false });
        let mut orphan = json!({ "count": 0, "totalSize": 0, "available": false });
        let mut archive_orphan = json!({ "count": 0, "totalSize": 0, "available": false });

        if let Some(ref stripped) = stripped_opt {
            if let Some(chars) = stripped.get("characters").and_then(|v| v.as_array()) {
                if let Ok(rows) = list_orphan_archive_rows(&db, stripped) {
                    archive_orphan = json!({
                        "count": rows.payloads.len(),
                        "totalSize": rows.bytes,
                        "available": true,
                    });
                }
                let mut t_count = 0usize;
                for c in chars {
                    if is_truthy_json(c.get("trashTime")) {
                        t_count += 1;
                    }
                }
                for stub in archived_stubs_of(stripped) {
                    if stub.trashed_at.is_some() {
                        t_count += 1;
                    }
                }
                trashed = json!({ "count": t_count, "available": true });

                let scan_res = (|| -> Result<(usize, usize), String> {
                    let mut uncleanable = build_uncleanable_set(stripped, true);
                    let mut manifests = state.asset_manifests.lock().expect("manifests lock");
                    add_live_manifest_refs(&mut uncleanable, &db, &mut manifests, stripped)?;
                    drop(manifests);
                    add_archived_character_refs(&mut uncleanable, &db, stripped)?;
                    uncleanable.extend(collect_plugin_storage_asset_refs(&db));
                    let mut cnt = 0usize;
                    let mut sz = 0usize;
                    for it in db.kv_list_with_sizes("assets/")? {
                        if !uncleanable.contains(&stats_basename(&it.key)) {
                            cnt += 1;
                            sz += it.size;
                        }
                    }
                    Ok((cnt, sz))
                })();
                if let Ok((cnt, sz)) = scan_res {
                    orphan = json!({ "count": cnt, "totalSize": sz, "available": true });
                }
            }
        }

        let backup_kv = json!({
            "count": backup_keys.len(),
            "totalSize": backup_total,
            "oldest": backup_oldest,
            "newest": backup_newest,
        });

        (
            sql_s,
            orphan_chunk_bytes,
            live_chunked,
            prefixes,
            backup_kv,
            estimated_backup_size,
            archive_orphan,
            trashed,
            orphan,
            etag,
        )
    };

    let mut file_count = 0usize;
    let mut file_total_size = 0u64;
    let mut file_oldest: Option<u64> = None;
    let mut file_newest: Option<u64> = None;
    if let Ok(entries) = fs::read_dir(&cur_backups_dir) {
        for e in entries.flatten() {
            if !e.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let Some(name) = e.file_name().to_str().map(|s| s.to_string()) else {
                continue;
            };
            if !is_valid_backup_filename(&name) {
                continue;
            }
            if let Ok(st) = fs::metadata(e.path()) {
                file_count += 1;
                file_total_size += st.len();
                let ts = st
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                if ts > 0 {
                    file_oldest = Some(file_oldest.map_or(ts, |o| o.min(ts)));
                    file_newest = Some(file_newest.map_or(ts, |n| n.max(ts)));
                }
            }
        }
    }
    let inlay_fs_bytes = sum_inlay_fs_bytes(&state.inlay_dir);

    (
        StatusCode::OK,
        Json(json!({
            "files": files,
            "disk": { "free": disk.free, "total": disk.total },
            "backupDisk": backup_disk,
            "sqlite": {
                "pageSize": sqlite_stats.page_size,
                "pageCount": sqlite_stats.page_count,
                "freelistCount": sqlite_stats.freelist_count,
                "reclaimable": sqlite_stats.reclaimable,
                "journalMode": sqlite_stats.journal_mode,
                "autoVacuum": sqlite_stats.auto_vacuum,
            },
            "chunks": {
                "count": sqlite_stats.chunk_count,
                "bytes": sqlite_stats.chunk_bytes,
                "orphanBytes": orphan_chunk_bytes,
                "liveChunked": live_chunked,
            },
            "prefixes": Value::Object(prefixes),
            "kvRows": sqlite_stats.kv_rows,
            "kvTotalBytes": sqlite_stats.kv_total_bytes,
            "estimatedBackupSize": estimated_backup_size,
            "inlayFsBytes": inlay_fs_bytes,
            "backups": {
                "kv": backup_kv_info,
                "file": {
                    "count": file_count,
                    "totalSize": file_total_size,
                    "oldest": file_oldest,
                    "newest": file_newest,
                },
            },
            "trashed": trashed,
            "orphan": orphan,
            "archiveOrphan": archive_orphan,
            "etag": etag,
        })),
    )
        .into_response()
}

pub async fn get_db_stats_characters(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    if let Err(e) = ensure_chat_store_for_read(&state).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response();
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
    let Some(raw) = raw_opt else {
        return (
            StatusCode::OK,
            Json(json!({
                "characters": [],
                "orphan": { "count": 0, "totalSize": 0 },
                "chatBytesNote": "estimate",
            })),
        )
            .into_response();
    };
    let db_obj = match decode_risu_save(&raw) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
    };

    let (asset_rows, remote_rows) = {
        let db = state.db.lock().expect("db lock");
        (
            db.kv_list_with_sizes("assets/").unwrap_or_default(),
            db.kv_list_with_sizes("remotes/").unwrap_or_default(),
        )
    };
    let mut asset_size: HashMap<String, usize> = HashMap::new();
    for it in &asset_rows {
        asset_size.insert(stats_basename(&it.key), it.size);
    }
    let mut remote_size: HashMap<String, usize> = HashMap::new();
    for it in &remote_rows {
        let bn = stats_basename(&it.key);
        let stripped_meta = bn.strip_suffix(".meta").unwrap_or(&bn);
        let cha_id = stripped_meta
            .strip_suffix(".local.bin")
            .unwrap_or(stripped_meta);
        if !cha_id.is_empty() {
            *remote_size.entry(cha_id.to_string()).or_insert(0) += it.size;
        }
    }

    let (full_chat_store, etag) = {
        let cache = state.cache.lock().expect("cache lock");
        (cache.full_chat_store.clone(), cache.db_etag.clone())
    };

    let mut claimed: HashSet<String> = HashSet::new();
    let mut rows: Vec<(usize, Value)> = Vec::new();

    if let Some(chars) = db_obj.get("characters").and_then(|v| v.as_array()) {
        for cha in chars {
            if !cha.is_object() {
                continue;
            }
            let cha_id = cha.get("chaId").and_then(|v| v.as_str()).unwrap_or("");
            let mut refs: Vec<String> = Vec::new();
            let mut collect = |v: Option<&Value>| {
                if let Some(s) = v.and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
                    refs.push(stats_basename(s));
                }
            };
            collect(cha.get("image"));
            if let Some(emos) = cha.get("emotionImages").and_then(|v| v.as_array()) {
                for em in emos {
                    collect(em.as_array().and_then(|a| a.get(1)));
                }
            }
            if let Some(adds) = cha.get("additionalAssets").and_then(|v| v.as_array()) {
                for em in adds {
                    collect(em.as_array().and_then(|a| a.get(1)));
                }
            }
            if let Some(files) = cha
                .get("vits")
                .and_then(|v| v.get("files"))
                .and_then(|v| v.as_object())
            {
                for v in files.values() {
                    collect(Some(v));
                }
            }
            if let Some(cc) = cha.get("ccAssets").and_then(|v| v.as_array()) {
                for a in cc {
                    collect(a.get("uri"));
                }
            }

            let mut img_bytes = 0usize;
            for bn in refs {
                if bn.is_empty() || claimed.contains(&bn) {
                    continue;
                }
                if let Some(&sz) = asset_size.get(&bn) {
                    img_bytes += sz;
                    claimed.insert(bn);
                }
            }
            let r_bytes = remote_size.get(cha_id).copied().unwrap_or(0);
            let mut chat_bytes = 0usize;
            if let Some(char_chats) = full_chat_store.as_ref().and_then(|s| s.get(cha_id)) {
                for chat in char_chats.values() {
                    if let Ok(s) = serde_json::to_string(&chat.value) {
                        chat_bytes += s.len();
                    }
                }
            }
            let mut card_obj = cha.as_object().cloned().unwrap_or_default();
            card_obj.shift_remove("chats");
            let card_bytes = serde_json::to_string(&Value::Object(card_obj))
                .map(|s| s.len())
                .unwrap_or(0);
            let total_bytes = card_bytes + img_bytes + r_bytes + chat_bytes;

            rows.push((
                total_bytes,
                json!({
                    "chaId": cha_id,
                    "name": cha.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                    "image": cha.get("image").and_then(|v| v.as_str()).unwrap_or(""),
                    "trashed": is_truthy_json(cha.get("trashTime")),
                    "cardBytes": card_bytes,
                    "imgBytes": img_bytes + r_bytes,
                    "chatBytes": chat_bytes,
                    "totalBytes": total_bytes,
                }),
            ));
        }
    }

    let db = state.db.lock().expect("db lock");
    for stub in archived_stubs_of(&db_obj) {
        let meta = read_archive_meta(&db, &stub.cha_id, stub.archived_at)
            .ok()
            .flatten();
        let refs: Vec<String> = match meta
            .as_ref()
            .and_then(|m| m.get("assetRefs"))
            .and_then(|v| v.as_array())
        {
            Some(arr) => arr
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect(),
            None => vec![stub.image.clone()],
        };
        let mut img_bytes = remote_size.get(&stub.cha_id).copied().unwrap_or(0);
        for r in refs {
            let bn = stats_basename(&r);
            if bn.is_empty() || claimed.contains(&bn) {
                continue;
            }
            if let Some(&sz) = asset_size.get(&bn) {
                img_bytes += sz;
                claimed.insert(bn);
            }
        }
        let card_bytes = meta
            .as_ref()
            .and_then(|m| m.get("cardBytes"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;
        let chat_bytes = meta
            .as_ref()
            .and_then(|m| m.get("chatBytes"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;
        let payload_present =
            has_archive_payload(&db, &stub.cha_id, stub.archived_at).unwrap_or(false);
        let archive_missing = meta.is_none() || !payload_present;
        let total_bytes = card_bytes + img_bytes + chat_bytes;

        rows.push((
            total_bytes,
            json!({
                "chaId": stub.cha_id,
                "name": stub.name,
                "image": stub.image,
                "trashed": stub.trashed_at.is_some(),
                "archived": true,
                "archiveMissing": archive_missing,
                "cardBytes": card_bytes,
                "imgBytes": img_bytes,
                "chatBytes": chat_bytes,
                "totalBytes": total_bytes,
            }),
        ));
    }

    let mut orphan = json!({ "count": 0, "totalSize": 0, "available": false });
    let scan_res = (|| -> Result<(usize, usize), String> {
        let mut uncleanable = build_uncleanable_set(&db_obj, true);
        let mut manifests = state.asset_manifests.lock().expect("manifests lock");
        add_live_manifest_refs(&mut uncleanable, &db, &mut manifests, &db_obj)?;
        drop(manifests);
        add_archived_character_refs(&mut uncleanable, &db, &db_obj)?;
        uncleanable.extend(collect_plugin_storage_asset_refs(&db));
        let mut cnt = 0usize;
        let mut sz = 0usize;
        for it in &asset_rows {
            if !uncleanable.contains(&stats_basename(&it.key)) {
                cnt += 1;
                sz += it.size;
            }
        }
        Ok((cnt, sz))
    })();
    if let Ok((cnt, sz)) = scan_res {
        orphan = json!({ "count": cnt, "totalSize": sz, "available": true });
    }

    rows.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let characters: Vec<Value> = rows.into_iter().map(|(_, v)| v).collect();

    (
        StatusCode::OK,
        Json(json!({
            "characters": characters,
            "orphan": orphan,
            "chatBytesNote": "JSON.stringify estimate; on-disk msgpack ~0.6×",
            "etag": etag,
        })),
    )
        .into_response()
}

pub async fn get_db_stats_modules(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let (raw_opt, asset_rows) = {
        let db = state.db.lock().expect("db lock");
        (
            db.kv_get(DB_BLOB_KEY),
            db.kv_list_with_sizes("assets/").unwrap_or_default(),
        )
    };
    let raw = match raw_opt {
        Ok(Some(r)) => r,
        Ok(None) => return (StatusCode::OK, Json(json!({ "modules": [] }))).into_response(),
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
    };
    let db_obj = match decode_risu_save(&raw) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
    };

    let mut asset_size: HashMap<String, usize> = HashMap::new();
    for it in &asset_rows {
        asset_size.insert(stats_basename(&it.key), it.size);
    }

    let mut rows: Vec<(usize, Value)> = Vec::new();
    if let Some(list) = db_obj.get("modules").and_then(|v| v.as_array()) {
        for m in list {
            if !m.is_object() {
                continue;
            }
            let mut body_obj = m.as_object().cloned().unwrap_or_default();
            body_obj.shift_remove("assets");
            let body_bytes = serde_json::to_string(&Value::Object(body_obj))
                .map(|s| s.len())
                .unwrap_or(0);
            let mut asset_bytes = 0usize;
            let mut seen = HashSet::new();
            if let Some(assets) = m.get("assets").and_then(|v| v.as_array()) {
                for a in assets {
                    if let Some(s) = a.as_array().and_then(|arr| arr.get(1)).and_then(|v| v.as_str()) {
                        let bn = stats_basename(s);
                        if bn.is_empty() || !seen.insert(bn.clone()) {
                            continue;
                        }
                        if let Some(&sz) = asset_size.get(&bn) {
                            asset_bytes += sz;
                        }
                    }
                }
            }
            let total_bytes = body_bytes + asset_bytes;
            let id = m
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| m.get("namespace").and_then(|v| v.as_str()).filter(|s| !s.is_empty()))
                .or_else(|| m.get("name").and_then(|v| v.as_str()))
                .unwrap_or("");
            let name = m
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| m.get("namespace").and_then(|v| v.as_str()))
                .unwrap_or("");
            rows.push((
                total_bytes,
                json!({
                    "id": id,
                    "name": name,
                    "bodyBytes": body_bytes,
                    "assetBytes": asset_bytes,
                    "totalBytes": total_bytes,
                }),
            ));
        }
    }
    rows.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let modules: Vec<Value> = rows.into_iter().map(|(_, v)| v).collect();
    let etag = state.cache.lock().expect("cache lock").db_etag.clone();
    (StatusCode::OK, Json(json!({ "modules": modules, "etag": etag }))).into_response()
}

pub async fn post_assets_purge_orphans(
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
        match compute_asset_sweep(&state_task, true, 0, false, "PurgeOrphans").await {
            Ok(sweep) => (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "deleted": sweep["deleted"],
                    "bytes": sweep["bytes"],
                    "scanned": sweep["scanned"],
                })),
            )
                .into_response(),
            Err(err) => (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": err })),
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

pub async fn post_assets_auto_sweep(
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
    let raw = match crate::http_utils::read_body_bytes(
        &headers,
        body,
        crate::http_utils::JSON_TEXT_LIMIT_BYTES,
    )
    .await
    {
        Ok(b) => b,
        Err((code, err)) => return (code, err).into_response(),
    };
    let body_json: Value = if raw.iter().all(|b| b.is_ascii_whitespace()) {
        Value::Null
    } else {
        match serde_json::from_slice(&raw) {
            Ok(v) => v,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("Invalid JSON body: {e}") })),
                )
                    .into_response();
            }
        }
    };
    let include_assets = body_json.get("assets").and_then(|v| v.as_bool()) == Some(true);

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
        match compute_asset_sweep(
            &state_task,
            include_assets,
            AUTO_SWEEP_GRACE_MS,
            true,
            "AutoSweep",
        )
        .await
        {
            Ok(res) => (StatusCode::OK, Json(res)).into_response(),
            Err(err) => (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": err })),
            )
                .into_response(),
        }
    });
    match handle.await {
        Ok(r) => r,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Auto sweep failed: {e}") })),
        )
            .into_response(),
    }
}

pub async fn post_db_optimize(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    if let Err((code, err)) = check_active_session(&state, &headers, false, false) {
        return (code, err).into_response();
    }
    if state.cache.lock().expect("cache lock").import_in_progress {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "Another import is already in progress" })),
        )
            .into_response();
    }

    let db_file_path = state.save_dir.join("risuai.db");
    let pre_db_size = file_size_or_zero(&db_file_path);
    let disk = disk_free_stat(&state.save_dir);
    let required = ((pre_db_size as f64) * 2.2).ceil() as u64;
    if pre_db_size > 0 {
        if let Some(free) = disk.free {
            if free < required {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": "Insufficient disk space for VACUUM",
                        "required": required,
                        "free": free,
                    })),
                )
                    .into_response();
            }
        }
    }

    let state_task = Arc::clone(&state);
    let handle = tokio::spawn(async move {
        let _q = state_task.storage_queue.lock().await;
        if state_task.cache.lock().expect("cache lock").import_in_progress {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "Another import is already in progress" })),
            )
                .into_response();
        }
        if let Err(e) = flush_pending_db(&state_task, "optimize").await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        let t0 = Instant::now();
        let mut db = state_task.db.lock().expect("db lock");
        let gc_deleted = db.gc_chunks().unwrap_or(0);
        let _ = db.checkpoint_wal("TRUNCATE");
        if let Err(e) = db.vacuum_with_file_temp_store() {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        let _ = db.checkpoint_wal("TRUNCATE");
        drop(db);
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let post_db_size = file_size_or_zero(&db_file_path);
        let reclaimed = pre_db_size.saturating_sub(post_db_size);
        (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "elapsedMs": elapsed_ms,
                "preDbSize": pre_db_size,
                "postDbSize": post_db_size,
                "reclaimed": reclaimed,
                "chunksReclaimed": gc_deleted,
            })),
        )
            .into_response()
    });
    match handle.await {
        Ok(r) => r,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Optimize failed: {e}") })),
        )
            .into_response(),
    }
}

pub async fn post_db_wal_checkpoint(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    if let Err((code, err)) = check_active_session(&state, &headers, false, false) {
        return (code, err).into_response();
    }
    if state.cache.lock().expect("cache lock").import_in_progress {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "Another import is already in progress" })),
        )
            .into_response();
    }
    let wal_path = state.save_dir.join("risuai.db-wal");
    let pre_wal_size = file_size_or_zero(&wal_path);

    let state_task = Arc::clone(&state);
    let handle = tokio::spawn(async move {
        let _q = state_task.storage_queue.lock().await;
        if state_task.cache.lock().expect("cache lock").import_in_progress {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "Another import is already in progress" })),
            )
                .into_response();
        }
        if let Err(e) = flush_pending_db(&state_task, "wal-checkpoint").await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
        let t0 = Instant::now();
        let db = state_task.db.lock().expect("db lock");
        let _ = db.checkpoint_wal("TRUNCATE");
        drop(db);
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let post_wal_size = file_size_or_zero(&wal_path);
        let reclaimed = pre_wal_size.saturating_sub(post_wal_size);
        (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "elapsedMs": elapsed_ms,
                "preWalSize": pre_wal_size,
                "postWalSize": post_wal_size,
                "reclaimed": reclaimed,
            })),
        )
            .into_response()
    });
    match handle.await {
        Ok(r) => r,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("WAL checkpoint failed: {e}") })),
        )
            .into_response(),
    }
}
