use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use bytes::Bytes;
use futures_util::stream;
use futures_util::{Stream, StreamExt};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;
use tokio::sync::{mpsc, oneshot};

const BACKUP_ENTRY_NAME_MAX_BYTES: usize = 1024;

fn validate_entry_name_len(name_len: usize, max_bytes: usize) -> bool {
    name_len >= 1 && name_len <= max_bytes
}

fn receiver_stream<T: Send + 'static>(rx: mpsc::Receiver<T>) -> impl Stream<Item = T> + Send {
    stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}

use crate::archive_guards::{
    build_uncleanable_set, inline_archived_characters, ARCHIVE_META_PREFIX, ARCHIVE_PREFIX,
};
use crate::auth::{check_active_session, check_auth, check_backup_download_auth, header_str};
use crate::chat_store::{
    decode_database_with_persistent_chat_ids_report, init_chat_store_from_disk,
    invalidate_db_cache, queue_db_flush, DELETED_CHAT_IDS_KEY, REMOTE_MIGRATION_MARKER_KEY,
    UNLISTED_CHAT_BODY_PREFIX, UNLISTED_CHAT_POSTS_KEY,
};
use crate::chunk_store::now_ms;
use crate::cold_storage::{
    encode_cold_storage_canonical_buffer, is_invalid_backup_path_segment,
    normalize_cold_storage_storage_key, parse_cold_storage_json_buffer,
    read_cold_storage_json_entry,
};
use crate::db::{KvDb, DB_BLOB_KEY};
use crate::disk_space::{check_disk_space, disk_free_stat, strip_windows_verbatim};
use crate::http_utils::read_json_body;
use crate::inlays::{
    decode_data_uri, is_safe_inlay_id, list_inlay_files, normalize_inlay_ext, sum_inlay_fs_bytes,
    InlayFileEntry,
};
use crate::plugin_storage;
use crate::risu_save::{decode_risu_save, encode_risu_save_legacy};
use crate::router::SkipCompression;
use crate::snapshots::create_backup_and_rotate;
use crate::state::{write_backup_path_marker, AppState, BACKUP_PATH_CONFIG_KEY};

pub const BOOT_REMINDER_KEY: &str = "config/boot-backup-reminder";
pub const BACKUP_DISK_HEADROOM: u64 = 2;
const COLD_STORAGE_FLAT_PREFIX: &str = "coldstorage_";
const MANAGED_BACKUP_PATH_ROOTS: &[&str] = &[
    "server",
    "dist",
    "scripts",
    "bin",
    "node_modules",
    ".update-tmp",
    "save",
];
const REPLACED_PREFIXES: &[&str] = &[
    "assets/",
    "inlay/",
    "inlay_thumb/",
    "inlay_meta/",
    "inlay_info/",
    "coldstorage/",
    "drafts/",
    "remotes/",
];

const BACKUP_ENCRYPTED_MESSAGE: &str = "This backup was exported from the RisuAI web version (risuai.xyz), so its database is encrypted and can only be opened on risuai.xyz. Turn on \"Save Data in Account\" in RisuAI, then use \"Import from RisuAI account\" in Data Migration. Your existing database was not replaced.";

fn backup_filename_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^risu-backup-(\d+)\.bin$").expect("valid regex"))
}

fn cold_storage_flat_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^coldstorage_([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})(?:\.json)?$")
            .expect("valid regex")
    })
}

pub fn backup_import_max_bytes() -> usize {
    std::env::var("RISU_BACKUP_IMPORT_MAX_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0)
}

pub fn backup_upload_stall_ms() -> u64 {
    std::env::var("POCKETRISU_BACKUP_UPLOAD_STALL_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(2 * 60 * 1000)
}

pub fn backup_ndjson_heartbeat_ms() -> u64 {
    std::env::var("BACKUP_NDJSON_HEARTBEAT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(5000)
        .max(100)
}

pub fn is_valid_backup_filename(name: &str) -> bool {
    backup_filename_re().is_match(name)
}

fn parse_backup_filename_ts(name: &str) -> Option<i64> {
    backup_filename_re()
        .captures(name)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok())
}

pub fn lexical_resolve_path(base: &Path, input: &str) -> PathBuf {
    let raw = Path::new(input);
    let combined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        base.join(raw)
    };
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in combined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(stack.last(), Some(Component::Normal(_))) {
                    stack.pop();
                }
            }
            c => stack.push(c),
        }
    }
    let out: PathBuf = stack.iter().collect();
    strip_windows_verbatim(&out)
}

pub fn resolve_real_ancestor_path(target: &Path) -> PathBuf {
    let mut cur = strip_windows_verbatim(target);
    let mut tail = Vec::new();
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            break;
        };
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent == cur {
            break;
        }
        tail.push(name.to_os_string());
        cur = parent.to_path_buf();
    }
    if let Ok(canon) = fs::canonicalize(&cur) {
        cur = strip_windows_verbatim(&canon);
    }
    for name in tail.into_iter().rev() {
        cur.push(name);
    }
    cur
}

pub fn is_managed_backup_path(cwd: &Path, candidate: &Path) -> bool {
    let cwd_real = resolve_real_ancestor_path(cwd);
    let target_real = resolve_real_ancestor_path(candidate);

    let cwd_comps: Vec<Component<'_>> = cwd_real.components().collect();
    let tgt_comps: Vec<Component<'_>> = target_real.components().collect();
    if tgt_comps.len() < cwd_comps.len() {
        return false;
    }
    for (a, b) in cwd_comps.iter().zip(tgt_comps.iter()) {
        let eq = if cfg!(windows) {
            a.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
        } else {
            a == b
        };
        if !eq {
            return false;
        }
    }
    let rest = &tgt_comps[cwd_comps.len()..];
    let Some(first) = rest.first() else {
        return true;
    };
    let first_str = first.as_os_str().to_string_lossy();
    MANAGED_BACKUP_PATH_ROOTS
        .iter()
        .any(|root| {
            if cfg!(windows) {
                first_str.eq_ignore_ascii_case(root)
            } else {
                first_str == *root
            }
        })
}

pub fn encode_backup_entry(name: &str, data: &[u8]) -> Vec<u8> {
    let name_bytes = name.as_bytes();
    let mut out = Vec::with_capacity(8 + name_bytes.len() + data.len());
    out.extend_from_slice(&(name_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(name_bytes);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    out
}

pub fn list_cold_storage_backup_entries(db: &KvDb) -> Result<Vec<(String, Vec<u8>)>, String> {
    let raw_keys = db.kv_list(Some("coldstorage/"))?;
    let mut canonical_keys = BTreeSet::new();
    for key in raw_keys {
        canonical_keys.insert(normalize_cold_storage_storage_key(&key)?);
    }
    let mut out = Vec::with_capacity(canonical_keys.len());
    for storage_key in canonical_keys {
        let val = read_cold_storage_json_entry(db, &storage_key, true, true)?
            .ok_or_else(|| format!("[ColdStorage] missing cold storage entry while exporting: {storage_key}"))?;
        let plain_json = serde_json::to_vec(&val).map_err(|e| e.to_string())?;
        let backup_name = format!("{storage_key}.json");
        out.push((backup_name, plain_json));
    }
    Ok(out)
}

fn strip_to_settings_only(db_obj: &Value) -> Value {
    let mut obj = db_obj.as_object().cloned().unwrap_or_default();
    obj.insert("characters".to_string(), Value::Array(Vec::new()));
    obj.insert("characterOrder".to_string(), Value::Array(Vec::new()));
    obj.insert(
        "nodeOnlyArchivedCharacters".to_string(),
        Value::Array(Vec::new()),
    );
    Value::Object(obj)
}

pub struct SettingsOnlyPlan {
    pub db_value: Vec<u8>,
    pub keep_names: HashSet<String>,
    pub breakdown: Value,
}

pub fn build_settings_only_plan(
    db: &KvDb,
    include_module_assets: bool,
) -> Result<Option<SettingsOnlyPlan>, String> {
    let Some(raw) = db.kv_get(DB_BLOB_KEY)? else {
        return Ok(None);
    };
    let decoded = decode_risu_save(&raw)?;
    let trimmed = strip_to_settings_only(&decoded);
    let db_value = encode_risu_save_legacy(&trimmed, true)?;

    let with_modules = build_uncleanable_set(&trimmed, true);
    let without_modules = build_uncleanable_set(&trimmed, false);
    let keep_names = if include_module_assets {
        with_modules.clone()
    } else {
        without_modules.clone()
    };

    let mut base_count = 0usize;
    let mut base_bytes = 0usize;
    let mut module_count = 0usize;
    let mut module_bytes = 0usize;

    for entry in db.kv_list_with_sizes("assets/")? {
        let name = entry
            .key
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("")
            .to_string();
        if without_modules.contains(&name) {
            base_count += 1;
            base_bytes += entry.size;
        } else if with_modules.contains(&name) {
            module_count += 1;
            module_bytes += entry.size;
        }
    }

    let modules_with_assets = trimmed
        .get("modules")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|m| {
                    m.get("assets")
                        .and_then(|v| v.as_array())
                        .map(|a| !a.is_empty())
                        .unwrap_or(false)
                })
                .count()
        })
        .unwrap_or(0);

    let db_len = db_value.len();
    Ok(Some(SettingsOnlyPlan {
        db_value,
        keep_names,
        breakdown: json!({
            "dbBytes": db_len,
            "baseAssets": { "count": base_count, "bytes": base_bytes },
            "moduleAssets": {
                "count": module_count,
                "bytes": module_bytes,
                "moduleCount": modules_with_assets,
            },
        }),
    }))
}

pub fn build_full_export_db_value(state: &AppState) -> Result<Option<Vec<u8>>, String> {
    let db = state.db.lock().expect("db lock");
    let Some(raw) = db.kv_get(DB_BLOB_KEY)? else {
        return Ok(None);
    };
    let has_plugin_rows = !plugin_storage::list(&db)?.is_empty();
    let has_archive = !db.kv_list(Some(ARCHIVE_META_PREFIX))?.is_empty()
        || !db.kv_list(Some(ARCHIVE_PREFIX))?.is_empty()
        || {
            let cache = state.cache.lock().expect("cache lock");
            cache
                .db_cache
                .get(&crate::chat_store::db_hex_key())
                .and_then(|d| d.get("nodeOnlyArchivedCharacters"))
                .and_then(|v| v.as_array())
                .map(|a| !a.is_empty())
                .unwrap_or(false)
        };
    if !has_plugin_rows && !has_archive {
        return Ok(Some(raw));
    }

    let mut db_obj = decode_risu_save(&raw)?;
    if has_plugin_rows {
        let mut merged = plugin_storage::read_all(&db)?;
        if let Some(from_db) = db_obj.get("pluginCustomStorage").and_then(|v| v.as_object()) {
            for (k, v) in from_db {
                merged.insert(k.clone(), v.clone());
            }
        }
        if let Some(root) = db_obj.as_object_mut() {
            root.insert("pluginCustomStorage".to_string(), Value::Object(merged));
        }
    }
    inline_archived_characters(&db, &mut db_obj).map_err(|e| e.message)?;
    Ok(Some(encode_risu_save_legacy(&db_obj, false)?))
}

pub fn estimate_server_backup_size(db: &KvDb, inlay_dir: &Path) -> u64 {
    let mut total: u64 = 0;
    total += db.kv_size(DB_BLOB_KEY).ok().flatten().unwrap_or(0) as u64;
    if let Ok(list) = plugin_storage::list(db) {
        for it in list {
            total += it.size as u64;
        }
    }
    if let Ok(list) = db.kv_list_with_sizes("assets/") {
        for it in list {
            total += it.size as u64;
        }
    }
    if let Ok(list) = db.kv_list_with_sizes("inlay_meta/") {
        for it in list {
            total += it.size as u64;
        }
    }
    if let Ok(cold) = list_cold_storage_backup_entries(db) {
        for (_, buf) in cold {
            total += buf.len() as u64;
        }
    }
    if let Ok(keys) = db.kv_list(Some(ARCHIVE_PREFIX)) {
        for k in keys {
            total += db.kv_size(&k).ok().flatten().unwrap_or(0) as u64;
        }
    }
    total += sum_inlay_fs_bytes(inlay_dir);
    total
}

enum ExportEntrySource {
    Kv(String),
    File(PathBuf),
    Buffer(Vec<u8>),
}

struct ExportEntry {
    sort_key: String,
    backup_name: String,
    size: usize,
    source: ExportEntrySource,
}

fn gather_export_entries(
    db: &KvDb,
    inlay_dir: &Path,
    settings_asset_names: Option<&HashSet<String>>,
    skip_inlay: bool,
    settings_only: bool,
) -> Result<Vec<ExportEntry>, String> {
    let mut entries = Vec::new();
    for item in db.kv_list_with_sizes("assets/")? {
        let base = item.key.rsplit(['/', '\\']).next().unwrap_or("").to_string();
        if let Some(allowed) = settings_asset_names {
            if !allowed.contains(&base) {
                continue;
            }
        }
        entries.push(ExportEntry {
            sort_key: item.key.clone(),
            backup_name: base,
            size: item.size,
            source: ExportEntrySource::Kv(item.key),
        });
    }
    if !settings_only {
        for (backup_name, buf) in list_cold_storage_backup_entries(db)? {
            let sz = buf.len();
            entries.push(ExportEntry {
                sort_key: backup_name.clone(),
                backup_name,
                size: sz,
                source: ExportEntrySource::Buffer(buf),
            });
        }
    }
    if !skip_inlay {
        for item in db.kv_list_with_sizes("inlay_meta/")? {
            entries.push(ExportEntry {
                sort_key: item.key.clone(),
                backup_name: item.key.clone(),
                size: item.size,
                source: ExportEntrySource::Kv(item.key),
            });
        }
        let inlay_files: Vec<InlayFileEntry> = list_inlay_files(inlay_dir);
        for inf in inlay_files {
            entries.push(ExportEntry {
                sort_key: format!("inlay/{}", inf.id),
                backup_name: format!("inlay/{}.{}", inf.id, inf.ext),
                size: inf.size as usize,
                source: ExportEntrySource::File(inf.file_path),
            });
            if let Some(sp) = inf.sidecar_path {
                entries.push(ExportEntry {
                    sort_key: format!("inlay_sidecar/{}", inf.id),
                    backup_name: format!("inlay_sidecar/{}", inf.id),
                    size: inf.sidecar_size as usize,
                    source: ExportEntrySource::File(sp),
                });
            }
        }
    }
    entries.sort_by(|a, b| a.sort_key.cmp(&b.sort_key));
    Ok(entries)
}

pub async fn get_backup_export_settings_estimate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    if let Err(e) = queue_db_flush(&state, "settings-estimate").await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response();
    }
    let db = state.db.lock().expect("db lock");
    match build_settings_only_plan(&db, true) {
        Ok(Some(plan)) => (StatusCode::OK, Json(plan.breakdown)).into_response(),
        Ok(None) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "database.bin missing" })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response(),
    }
}

pub async fn get_backup_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err((code, err)) = check_backup_download_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let target = if query.get("target").map(|s| s.as_str()) == Some("upstream") {
        "upstream"
    } else {
        "nodeonly"
    };
    let settings_only = query.get("mode").map(|s| s.as_str()) == Some("settings");
    let include_module_assets = query.get("moduleAssets").map(|s| s.as_str()) != Some("0");

    if let Err(e) = queue_db_flush(&state, "backup-export").await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response();
    }

    let (export_db_value, settings_asset_names) = if settings_only {
        let db = state.db.lock().expect("db lock");
        match build_settings_only_plan(&db, include_module_assets) {
            Ok(Some(plan)) => (Some(plan.db_value), Some(plan.keep_names)),
            Ok(None) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "database.bin missing" })),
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
    } else {
        match build_full_export_db_value(&state) {
            Ok(val) => (val, None),
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response();
            }
        }
    };

    let skip_inlay = settings_only || target == "upstream";
    let entries = {
        let db = state.db.lock().expect("db lock");
        match gather_export_entries(
            &db,
            &state.inlay_dir,
            settings_asset_names.as_ref(),
            skip_inlay,
            settings_only,
        ) {
            Ok(e) => e,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response();
            }
        }
    };

    let db_size = export_db_value.as_ref().map(|b| b.len()).unwrap_or(0);
    let mut total_bytes: u64 = entries
        .iter()
        .map(|e| (8 + e.backup_name.len() + e.size) as u64)
        .sum();
    if db_size > 0 {
        total_bytes += (8 + "database.risudat".len() + db_size) as u64;
    }

    let asset_count = entries.len();
    let filename_base = if settings_only {
        "risu-settings"
    } else {
        "risu-backup"
    };
    let filename_suffix = if settings_only {
        ""
    } else if target == "upstream" {
        "-upstream"
    } else {
        ""
    };
    let filename = format!("{filename_base}-{}{filename_suffix}.bin", now_ms());

    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    let state_task = Arc::clone(&state);
    tokio::spawn(async move {
        for entry in entries {
            let val_opt = match entry.source {
                ExportEntrySource::Kv(key) => {
                    state_task.db.lock().expect("db lock").kv_get(&key).ok().flatten()
                }
                ExportEntrySource::Buffer(buf) => Some(buf),
                ExportEntrySource::File(path) => tokio::fs::read(&path).await.ok(),
            };
            if let Some(val) = val_opt {
                let encoded = encode_backup_entry(&entry.backup_name, &val);
                if tx.send(Ok(Bytes::from(encoded))).await.is_err() {
                    return;
                }
            }
        }
        if let Some(db_val) = export_db_value {
            if !db_val.is_empty() {
                let encoded = encode_backup_entry("database.risudat", &db_val);
                let _ = tx.send(Ok(Bytes::from(encoded))).await;
            }
        }
    });

    let mut resp = Response::new(Body::from_stream(receiver_stream(rx)));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        h.insert(header::CONTENT_DISPOSITION, cd);
    }
    if let Ok(cl) = HeaderValue::from_str(&total_bytes.to_string()) {
        h.insert(header::CONTENT_LENGTH, cl);
    }
    if let Ok(ac) = HeaderValue::from_str(&asset_count.to_string()) {
        h.insert("x-risu-backup-assets", ac);
    }
    resp.extensions_mut().insert(SkipCompression);
    resp
}

#[derive(Debug, Clone)]
pub struct ImportError {
    pub code: Option<&'static str>,
    pub message: String,
}

impl ImportError {
    fn plain(msg: impl Into<String>) -> Self {
        Self {
            code: None,
            message: msg.into(),
        }
    }
    fn coded(code: &'static str, msg: impl Into<String>) -> Self {
        Self {
            code: Some(code),
            message: msg.into(),
        }
    }
}

pub struct ImportResult {
    pub assets_restored: usize,
    pub bytes_received: usize,
    pub cold_storage_failed: usize,
    pub plugin_storage_cold_failed: usize,
}

struct InlaySidecarMeta {
    ext: String,
    name: String,
    kind: String,
    height: Option<f64>,
    width: Option<f64>,
}

fn sidecar_meta_from_json(parsed: &Value, id: &str, fallback_ext: Option<&str>) -> InlaySidecarMeta {
    let ext_raw = parsed
        .get("ext")
        .and_then(|v| v.as_str())
        .or(fallback_ext);
    InlaySidecarMeta {
        ext: normalize_inlay_ext(ext_raw),
        name: parsed
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(id)
            .to_string(),
        kind: parsed
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("image")
            .to_string(),
        height: parsed.get("height").and_then(|v| v.as_f64()),
        width: parsed.get("width").and_then(|v| v.as_f64()),
    }
}

fn write_staging_sidecar(
    staging_canon: &Path,
    id: &str,
    info: &InlaySidecarMeta,
) -> Result<(), String> {
    if !is_safe_inlay_id(id) {
        return Err(format!("Invalid inlay id in staging: {id}"));
    }
    let path = staging_canon.join(format!("{id}.meta.json"));
    if !path.starts_with(staging_canon) {
        return Err(format!(
            "Path escapes inlay import staging directory: {}",
            path.display()
        ));
    }
    let mut obj = Map::new();
    obj.insert("ext".to_string(), Value::String(normalize_inlay_ext(Some(&info.ext))));
    obj.insert("name".to_string(), Value::String(info.name.clone()));
    obj.insert("type".to_string(), Value::String(info.kind.clone()));
    if let Some(h) = info.height {
        if let Some(n) = serde_json::Number::from_f64(h) {
            obj.insert("height".to_string(), Value::Number(n));
        }
    }
    if let Some(w) = info.width {
        if let Some(n) = serde_json::Number::from_f64(w) {
            obj.insert("width".to_string(), Value::Number(n));
        }
    }
    let bytes = serde_json::to_vec(&Value::Object(obj)).map_err(|e| e.to_string())?;
    fs::write(path, bytes).map_err(|e| format!("write staging sidecar: {e}"))
}

fn write_staging_inlay_file(
    staging_canon: &Path,
    id: &str,
    ext: &str,
    data: &[u8],
    info: &InlaySidecarMeta,
) -> Result<(), String> {
    if !is_safe_inlay_id(id) {
        return Err(format!("Invalid inlay backup entry name: inlay/{id}"));
    }
    let norm_ext = normalize_inlay_ext(Some(ext));
    let file_path = staging_canon.join(format!("{id}.{norm_ext}"));
    if !file_path.starts_with(staging_canon) {
        return Err(format!(
            "Path escapes inlay import staging directory: {}",
            file_path.display()
        ));
    }
    fs::write(&file_path, data).map_err(|e| format!("write staging inlay file: {e}"))?;
    let mut sidecar = InlaySidecarMeta {
        ext: norm_ext,
        name: info.name.clone(),
        kind: info.kind.clone(),
        height: info.height,
        width: info.width,
    };
    let _ = &mut sidecar;
    write_staging_sidecar(staging_canon, id, &sidecar)
}

fn parse_inlay_backup_name(name: &str) -> Option<(String, Option<String>)> {
    let suffix = name.strip_prefix("inlay/")?;
    if suffix.is_empty() || suffix.contains('/') {
        return None;
    }
    match suffix.rfind('.') {
        Some(idx) if idx > 0 => Some((
            suffix[..idx].to_string(),
            Some(suffix[idx + 1..].to_string()),
        )),
        _ => Some((suffix.to_string(), None)),
    }
}

fn parse_inlay_sidecar_backup_name(name: &str) -> Option<String> {
    let id = name.strip_prefix("inlay_sidecar/")?;
    if is_safe_inlay_id(id) {
        Some(id.to_string())
    } else {
        None
    }
}

fn resolve_backup_storage_key(name: &str) -> Result<String, String> {
    if name.len() > BACKUP_ENTRY_NAME_MAX_BYTES {
        let preview: String = name.chars().take(64).collect();
        return Err(format!("Backup entry name too long: {preview}"));
    }
    if name == "database.risudat" {
        return Ok(DB_BLOB_KEY.to_string());
    }
    if name.starts_with("inlay_thumb/") || name.starts_with("inlay_meta/") {
        if is_invalid_backup_path_segment(name) {
            return Err(format!("Invalid backup entry name: {name}"));
        }
        return Ok(name.to_string());
    }
    if name.starts_with("inlay/") {
        let Some((id, _)) = parse_inlay_backup_name(name) else {
            return Err(format!("Invalid inlay backup entry name: {name}"));
        };
        if !is_safe_inlay_id(&id) {
            return Err(format!("Invalid inlay backup entry name: {name}"));
        }
        return Ok(name.to_string());
    }
    if name.starts_with("inlay_sidecar/") {
        if parse_inlay_sidecar_backup_name(name).is_none() {
            return Err(format!("Invalid inlay sidecar backup entry name: {name}"));
        }
        return Ok(name.to_string());
    }
    if name.starts_with("coldstorage/") || cold_storage_flat_name_re().is_match(name) {
        return normalize_cold_storage_storage_key(name);
    }
    if name.starts_with(COLD_STORAGE_FLAT_PREFIX) && cold_storage_flat_name_re().is_match(name) {
        return normalize_cold_storage_storage_key(name);
    }
    if is_invalid_backup_path_segment(name) || name.contains('/') {
        return Err(format!("Invalid asset backup entry name: {name}"));
    }
    Ok(format!("assets/{name}"))
}

fn assert_backup_database_decodable(raw: &[u8]) -> Result<(), ImportError> {
    match decode_risu_save(raw) {
        Ok(v) if v.is_object() => Ok(()),
        Ok(_) => Err(ImportError::coded(
            "BACKUP_DATABASE_UNREADABLE",
            "Backup database is not a RisuAI database. The file may be corrupted or encrypted. Your existing database was not replaced.",
        )),
        Err(e) => Err(ImportError::coded(
            "BACKUP_DATABASE_UNREADABLE",
            format!(
                "Backup database could not be decoded ({e}). The file may be corrupted or encrypted. Your existing database was not replaced."
            ),
        )),
    }
}

struct PreImportGuard {
    state: Arc<AppState>,
}

impl Drop for PreImportGuard {
    fn drop(&mut self) {
        self.state
            .cache
            .lock()
            .expect("cache lock")
            .pre_import_snapshot_key = None;
    }
}

struct InlayImportStagingGuard<'a>(&'a Path);

impl Drop for InlayImportStagingGuard<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0);
    }
}

pub async fn import_backup_from_stream<S, F>(
    state: Arc<AppState>,
    mut data_source: S,
    max_bytes: usize,
    stall_timeout: Option<Duration>,
    mut on_progress: F,
) -> Result<ImportResult, ImportError>
where
    S: Stream<Item = Result<Bytes, String>> + Unpin,
    F: FnMut(usize),
{
    let _pre_guard = PreImportGuard {
        state: Arc::clone(&state),
    };

    let staging_dir = state.save_dir.join("inlays_import_staging");
    let backup_inlay_dir = state.save_dir.join("inlays_import_backup");
    let _ = fs::remove_dir_all(&staging_dir);
    let _ = fs::remove_dir_all(&backup_inlay_dir);
    fs::create_dir_all(&staging_dir)
        .map_err(|e| ImportError::plain(format!("create inlay staging dir: {e}")))?;
    let _staging_guard = InlayImportStagingGuard(&staging_dir);
    let staging_canon = fs::canonicalize(&staging_dir)
        .map(|p| strip_windows_verbatim(&p))
        .unwrap_or_else(|_| staging_dir.clone());

    queue_db_flush(&state, "backup-import")
        .await
        .map_err(ImportError::plain)?;
    {
        let mut db = state.db.lock().expect("db lock");
        let mut cache = state.cache.lock().expect("cache lock");
        let mut last_bt = cache.last_backup_time;
        let mut last_st = cache.last_snapshot_stamp;
        let rk = cache.restoring_snapshot_key.clone();
        if let Ok(snap_opt) =
            create_backup_and_rotate(&mut db, true, &mut last_bt, &mut last_st, rk.as_deref(), None)
        {
            cache.pre_import_snapshot_key = snap_opt;
            cache.last_backup_time = last_bt;
            cache.last_snapshot_stamp = last_st;
        }
    }

    let mut pending_buf: Vec<u8> = Vec::new();
    let mut pending_database: Option<Vec<u8>> = None;
    let mut encrypted_marker = false;
    let mut assets_restored = 0usize;
    let mut bytes_received = 0usize;

    // A leading dot is forbidden in an inlay ID, and the spool is removed before activation.
    let staged_kv_path = staging_canon.join(".kv-import");
    let staged_kv_file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&staged_kv_path)
        .map_err(|e| ImportError::plain(format!("create backup KV staging file: {e}")))?;
    let mut staged_kv_values = BufWriter::new(staged_kv_file);
    let mut staged_kv_entries: Vec<(String, usize)> = Vec::new();
    let mut seen_entry_names: HashSet<String> = HashSet::new();
    let mut imported_inlay_ids: HashSet<String> = HashSet::new();
    let mut imported_sidecar_ids: HashSet<String> = HashSet::new();
    let mut explicit_sidecar_map: HashMap<String, InlaySidecarMeta> = HashMap::new();
    let mut legacy_inlay_info_map: HashMap<String, InlaySidecarMeta> = HashMap::new();
    let mut imported_keys: HashSet<String> = HashSet::new();

    let mut next_entry_threshold: usize = 8;

    let stream_res: Result<(), ImportError> = async {
        loop {
            let chunk_opt = match stall_timeout {
                Some(dur) => match tokio::time::timeout(dur, data_source.next()).await {
                    Ok(item) => item,
                    Err(_) => {
                        return Err(ImportError::plain("Backup upload stalled"));
                    }
                },
                None => data_source.next().await,
            };
            let Some(chunk_res) = chunk_opt else {
                break;
            };
            let chunk = chunk_res.map_err(ImportError::plain)?;
            bytes_received = bytes_received.saturating_add(chunk.len());
            if max_bytes > 0 && bytes_received > max_bytes {
                return Err(ImportError::plain(format!(
                    "Backup exceeds max allowed size ({max_bytes} bytes)"
                )));
            }
            on_progress(bytes_received);

            pending_buf.extend_from_slice(&chunk);
            if pending_buf.len() < next_entry_threshold {
                continue;
            }

            let mut offset = 0usize;
            while offset + 4 <= pending_buf.len() {
                let name_len = u32::from_le_bytes(
                    pending_buf[offset..offset + 4]
                        .try_into()
                        .expect("4 bytes"),
                ) as usize;
                if !validate_entry_name_len(name_len, BACKUP_ENTRY_NAME_MAX_BYTES) {
                    return Err(ImportError::plain(format!(
                        "Invalid backup entry name length: {name_len}"
                    )));
                }
                if offset + 4 + name_len > pending_buf.len() {
                    break;
                }
                let name_start = offset + 4;
                let name_end = name_start + name_len;
                let name = String::from_utf8_lossy(&pending_buf[name_start..name_end]).to_string();
                if name_end + 4 > pending_buf.len() {
                    break;
                }
                let data_len = u32::from_le_bytes(
                    pending_buf[name_end..name_end + 4]
                        .try_into()
                        .expect("4 bytes"),
                ) as usize;
                let data_start = name_end + 4;
                let Some(data_end) = data_start.checked_add(data_len) else {
                    return Err(ImportError::plain("Backup entry length overflow"));
                };
                if data_end > pending_buf.len() {
                    if max_bytes > 0 {
                        let remaining_len = pending_buf.len() - offset;
                        let projected = bytes_received - remaining_len + (data_end - offset);
                        if projected > max_bytes {
                            return Err(ImportError::plain(format!(
                                "Backup exceeds max allowed size ({max_bytes} bytes)"
                            )));
                        }
                    }
                    break;
                }

                let data = &pending_buf[data_start..data_end];
                offset = data_end;

                if encrypted_marker {
                    continue;
                }
                if !seen_entry_names.insert(name.clone()) {
                    return Err(ImportError::plain(format!("Duplicate backup entry: {name}")));
                }

                if let Some((id, ext_opt)) = parse_inlay_backup_name(&name) {
                    if !is_safe_inlay_id(&id) {
                        return Err(ImportError::plain(format!(
                            "Invalid inlay backup entry name: {name}"
                        )));
                    }
                    imported_inlay_ids.insert(id.clone());
                    if let Some(ext) = ext_opt {
                        let info = legacy_inlay_info_map.get(&id).map_or_else(
                            || InlaySidecarMeta {
                                ext: ext.clone(),
                                name: id.clone(),
                                kind: "image".to_string(),
                                height: None,
                                width: None,
                            },
                            |m| InlaySidecarMeta {
                                ext: m.ext.clone(),
                                name: m.name.clone(),
                                kind: m.kind.clone(),
                                height: m.height,
                                width: m.width,
                            },
                        );
                        write_staging_inlay_file(&staging_canon, &id, &ext, data, &info)
                            .map_err(ImportError::plain)?;
                    } else if data.first().copied() == Some(0x7b) {
                        let parsed: Value = serde_json::from_slice(data)
                            .map_err(|e| ImportError::plain(format!("Invalid inlay JSON {name}: {e}")))?;
                        let meta = sidecar_meta_from_json(&parsed, &id, None);
                        let bin = if meta.kind == "signature" {
                            parsed
                                .get("data")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .as_bytes()
                                .to_vec()
                        } else {
                            let uri = parsed.get("data").and_then(|v| v.as_str()).unwrap_or("");
                            decode_data_uri(uri)
                                .map_err(|e| ImportError::plain(format!("Invalid inlay data URI {name}: {e}")))?
                                .0
                        };
                        let use_info = legacy_inlay_info_map.get(&id).unwrap_or(&meta);
                        write_staging_inlay_file(&staging_canon, &id, &meta.ext, &bin, use_info)
                            .map_err(ImportError::plain)?;
                    } else {
                        let fallback = InlaySidecarMeta {
                            ext: "bin".to_string(),
                            name: id.clone(),
                            kind: "image".to_string(),
                            height: None,
                            width: None,
                        };
                        let use_info = legacy_inlay_info_map.get(&id).unwrap_or(&fallback);
                        write_staging_inlay_file(&staging_canon, &id, "bin", data, use_info)
                            .map_err(ImportError::plain)?;
                    }

                    if let Some(exp) = explicit_sidecar_map.get(&id) {
                        write_staging_sidecar(&staging_canon, &id, exp).map_err(ImportError::plain)?;
                    } else if !imported_sidecar_ids.contains(&id) {
                        if let Some(leg) = legacy_inlay_info_map.get(&id) {
                            write_staging_sidecar(&staging_canon, &id, leg)
                                .map_err(ImportError::plain)?;
                        }
                    }
                    assets_restored += 1;
                } else if let Some(id) = parse_inlay_sidecar_backup_name(&name) {
                    let parsed: Value = serde_json::from_slice(data)
                        .map_err(|e| ImportError::plain(format!("Invalid sidecar JSON {name}: {e}")))?;
                    let meta = sidecar_meta_from_json(&parsed, &id, None);
                    write_staging_sidecar(&staging_canon, &id, &meta).map_err(ImportError::plain)?;
                    explicit_sidecar_map.insert(id.clone(), meta);
                    imported_sidecar_ids.insert(id);
                } else if let Some(id) = name.strip_prefix("inlay_info/") {
                    if !is_safe_inlay_id(id) {
                        return Err(ImportError::plain(format!(
                            "Invalid legacy inlay info entry name: {name}"
                        )));
                    }
                    let parsed: Value = serde_json::from_slice(data)
                        .map_err(|e| ImportError::plain(format!("Invalid inlay_info JSON {name}: {e}")))?;
                    let meta = sidecar_meta_from_json(&parsed, id, None);
                    legacy_inlay_info_map.insert(id.to_string(), meta);
                    if imported_inlay_ids.contains(id) && !imported_sidecar_ids.contains(id) {
                        if let Some(leg) = legacy_inlay_info_map.get(id) {
                            write_staging_sidecar(&staging_canon, id, leg)
                                .map_err(ImportError::plain)?;
                        }
                    }
                } else if name.starts_with("inlay_thumb/") {
                    // Deprecated thumbnails ignored
                } else if name == "encryption.risudat" {
                    if let Ok(meta) = serde_json::from_slice::<Value>(data) {
                        if meta.get("type").and_then(|v| v.as_str()) == Some("account") {
                            encrypted_marker = true;
                        }
                    }
                } else {
                    let storage_key = resolve_backup_storage_key(&name).map_err(ImportError::plain)?;
                    if storage_key == DB_BLOB_KEY {
                        pending_database = Some(data.to_vec());
                    } else {
                        let storage_val = if storage_key.starts_with("coldstorage/") {
                            let (cold_data, _) = parse_cold_storage_json_buffer(data, &name, true)
                                .map_err(ImportError::plain)?;
                            Cow::Owned(
                                encode_cold_storage_canonical_buffer(&cold_data)
                                    .map_err(ImportError::plain)?,
                            )
                        } else {
                            Cow::Borrowed(data)
                        };
                        staged_kv_values.write_all(&storage_val).map_err(|e| {
                            ImportError::plain(format!("write backup KV staging file: {e}"))
                        })?;
                        imported_keys.insert(storage_key.clone());
                        staged_kv_entries.push((storage_key, storage_val.len()));
                        assets_restored += 1;
                    }
                }
            }

            if offset > 0 {
                pending_buf.drain(..offset);
            }

            next_entry_threshold = if pending_buf.len() < 4 {
                8
            } else {
                let name_len =
                    u32::from_le_bytes(pending_buf[0..4].try_into().expect("4 bytes")) as usize;
                if !validate_entry_name_len(name_len, BACKUP_ENTRY_NAME_MAX_BYTES) {
                    return Err(ImportError::plain(format!(
                        "Invalid backup entry name length: {name_len}"
                    )));
                }
                let header_end = 4 + name_len + 4;
                if pending_buf.len() < header_end {
                    header_end
                } else {
                    let data_len = u32::from_le_bytes(
                        pending_buf[4 + name_len..header_end]
                            .try_into()
                            .expect("4 bytes"),
                    ) as usize;
                    let needed = header_end.saturating_add(data_len);
                    if max_bytes > 0 {
                        let projected = bytes_received - pending_buf.len() + needed;
                        if projected > max_bytes {
                            return Err(ImportError::plain(format!(
                                "Backup exceeds max allowed size ({max_bytes} bytes)"
                            )));
                        }
                    }
                    needed
                }
            };
        }

        if encrypted_marker {
            return Err(ImportError::coded("BACKUP_ENCRYPTED", BACKUP_ENCRYPTED_MESSAGE));
        }
        if !pending_buf.is_empty() {
            return Err(ImportError::plain("Backup stream ended with incomplete entry"));
        }
        drop(pending_buf);
        let Some(pending_db) = pending_database else {
            return Err(ImportError::plain("Backup does not contain database.risudat"));
        };
        assert_backup_database_decodable(&pending_db)?;

        for (id, info) in &legacy_inlay_info_map {
            if imported_inlay_ids.contains(id) && !imported_sidecar_ids.contains(id) {
                write_staging_sidecar(&staging_canon, id, info).map_err(ImportError::plain)?;
            }
        }

        let staged_file = staged_kv_values
            .into_inner()
            .map_err(|e| ImportError::plain(format!("flush backup KV staging file: {e}")))?;
        let mut staged_values = BufReader::new(staged_file);
        staged_values
            .rewind()
            .map_err(|e| ImportError::plain(format!("rewind backup KV staging file: {e}")))?;

        let mut db = state.db.lock().expect("db lock");
        db.with_transaction(|tx_db| {
            let mut value = Vec::new();
            for (key, len) in staged_kv_entries {
                value.resize(len, 0);
                staged_values
                    .read_exact(&mut value)
                    .map_err(|e| format!("read backup KV staging file: {e}"))?;
                tx_db.kv_set(&key, &value)?;
            }
            drop(value);
            drop(staged_values);
            fs::remove_file(&staged_kv_path)
                .map_err(|e| format!("remove backup KV staging file: {e}"))?;
            tx_db.kv_set(DB_BLOB_KEY, &pending_db)?;
            tx_db.kv_del_prefix(plugin_storage::PREFIX)?;
            for prefix in REPLACED_PREFIXES {
                for key in tx_db.kv_list(Some(prefix))? {
                    if !imported_keys.contains(&key) {
                        tx_db.kv_del(&key)?;
                    }
                }
            }
            tx_db.kv_del(REMOTE_MIGRATION_MARKER_KEY)?;
            tx_db.kv_del(UNLISTED_CHAT_POSTS_KEY)?;
            tx_db.kv_del_prefix(UNLISTED_CHAT_BODY_PREFIX)?;
            tx_db.kv_del(DELETED_CHAT_IDS_KEY)?;
            tx_db.clear_entities();
            Ok(())
        })
        .map_err(ImportError::plain)?;
        Ok(())
    }
    .await;

    if let Err(err) = stream_res {
        let _ = fs::remove_dir_all(&backup_inlay_dir);
        return Err(err);
    }

    invalidate_db_cache(&state);
    state.session_lock.revoke_all();

    let _ = fs::create_dir_all(&state.inlay_dir);
    let swap_res: Result<(), String> = (|| {
        if state.inlay_dir.exists() {
            fs::rename(&state.inlay_dir, &backup_inlay_dir)
                .map_err(|e| format!("move old inlays dir: {e}"))?;
        }
        if let Err(e) = fs::rename(&staging_dir, &state.inlay_dir) {
            if backup_inlay_dir.exists() {
                let _ = fs::rename(&backup_inlay_dir, &state.inlay_dir);
            }
            return Err(format!("activate imported inlays dir: {e}"));
        }
        let marker = state.inlay_dir.join(".migrated_to_fs");
        fs::write(&marker, chrono::Utc::now().to_rfc3339())
            .map_err(|e| format!("write inlay migration marker: {e}"))?;
        let _ = fs::remove_dir_all(&backup_inlay_dir);
        Ok(())
    })();
    swap_res.map_err(ImportError::plain)?;

    let db_raw_opt = state
        .db
        .lock()
        .expect("db lock")
        .kv_get(DB_BLOB_KEY)
        .map_err(ImportError::plain)?;
    let mut cold_storage_failed = 0usize;
    let mut plugin_storage_cold_failed = 0usize;
    if let Some(raw) = db_raw_opt {
        let (db_obj, report) =
            decode_database_with_persistent_chat_ids_report(&state, raw, false)
                .map_err(ImportError::plain)?;
        cold_storage_failed = report.cold_storage_failed;
        plugin_storage_cold_failed = report.plugin_storage_cold_failed;
        init_chat_store_from_disk(&state, db_obj);
    }

    let _ = state.db.lock().expect("db lock").checkpoint_wal("TRUNCATE");

    Ok(ImportResult {
        assets_restored,
        bytes_received,
        cold_storage_failed,
        plugin_storage_cold_failed,
    })
}

pub struct ImportFlagGuard {
    state: Arc<AppState>,
}

impl ImportFlagGuard {
    pub fn try_acquire(state: &Arc<AppState>) -> Option<Self> {
        let mut cache = state.cache.lock().expect("cache lock");
        if cache.import_in_progress {
            return None;
        }
        cache.import_in_progress = true;
        Some(Self {
            state: Arc::clone(state),
        })
    }
}

impl Drop for ImportFlagGuard {
    fn drop(&mut self) {
        self.state
            .cache
            .lock()
            .expect("cache lock")
            .import_in_progress = false;
    }
}

pub async fn post_backup_import_prepare(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let _write_guard = match check_active_session(&state, &headers, true, false) {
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
    let body_json = match read_json_body(&headers, body).await {
        Ok(v) => v,
        Err((code, err)) => return (code, err).into_response(),
    };
    let size = body_json
        .get("size")
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(|n| n.trunc() as u64)
        .unwrap_or(0);
    let max_bytes = backup_import_max_bytes() as u64;
    if max_bytes > 0 && size > max_bytes {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({
                "error": format!("Backup exceeds max allowed size ({max_bytes} bytes)")
            })),
        )
            .into_response();
    }
    if size > 0 {
        let required = size.saturating_mul(BACKUP_DISK_HEADROOM);
        let (ok, avail) = check_disk_space(&state.save_dir, required);
        if !ok {
            return (
                StatusCode::INSUFFICIENT_STORAGE,
                Json(json!({
                    "error": "Insufficient disk space",
                    "available": avail,
                    "required": required,
                })),
            )
                .into_response();
        }
    }
    (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
}

pub async fn post_backup_import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let write_guard = match check_active_session(&state, &headers, true, true) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };

    {
        let mut cache = state.cache.lock().expect("cache lock");
        if cache.import_in_progress {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "Another import is already in progress" })),
            )
                .into_response();
        }
        cache.import_in_progress = true;
    }
    let import_guard = ImportFlagGuard {
        state: Arc::clone(&state),
    };

    let content_type = header_str(&headers, "content-type").unwrap_or("");
    if !content_type.is_empty()
        && !content_type.contains("application/x-risu-backup")
        && !content_type.contains("application/octet-stream")
    {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(json!({ "error": "Unsupported backup content-type" })),
        )
            .into_response();
    }

    let max_bytes = backup_import_max_bytes();
    let content_length = header_str(&headers, "content-length")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if max_bytes > 0 && content_length > max_bytes {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({
                "error": format!("Backup exceeds max allowed size ({max_bytes} bytes)")
            })),
        )
            .into_response();
    }

    let wants_ndjson = header_str(&headers, "accept")
        .map(|s| s.contains("application/x-ndjson"))
        .unwrap_or(false);
    let stall_dur = Duration::from_millis(backup_upload_stall_ms());

    if wants_ndjson {
        let heartbeat_ms = backup_ndjson_heartbeat_ms();
        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
        let (stop_hb_tx, mut stop_hb_rx) = oneshot::channel::<()>();

        let hb_tx = tx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(heartbeat_ms));
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        if hb_tx.send(Ok(Bytes::from_static(b"{\"type\":\"heartbeat\"}\n"))).await.is_err() {
                            break;
                        }
                    }
                    _ = &mut stop_hb_rx => break,
                }
            }
        });

        let state_task = Arc::clone(&state);
        tokio::spawn(async move {
            let _wg = write_guard;
            let _ig = import_guard;
            let mut last_progress: Option<Instant> = None;
            let stream = body
                .into_data_stream()
                .map(|r| r.map_err(|e| e.to_string()));
            let result = import_backup_from_stream(
                state_task,
                stream,
                max_bytes,
                Some(stall_dur),
                |received| {
                    let should_emit = match last_progress {
                        None => true,
                        Some(prev) => prev.elapsed() >= Duration::from_millis(200),
                    };
                    if should_emit {
                        last_progress = Some(Instant::now());
                        let line = json!({
                            "type": "progress",
                            "bytes": received,
                            "totalBytes": content_length,
                        })
                        .to_string()
                            + "\n";
                        let _ = tx.try_send(Ok(Bytes::from(line)));
                    }
                },
            )
            .await;

            let _ = stop_hb_tx.send(());
            match result {
                Ok(res) => {
                    let line = json!({
                        "type": "done",
                        "ok": true,
                        "assetsRestored": res.assets_restored,
                        "coldStorageFailed": res.cold_storage_failed,
                        "pluginStorageColdFailed": res.plugin_storage_cold_failed,
                    })
                    .to_string()
                        + "\n";
                    let _ = tx.send(Ok(Bytes::from(line))).await;
                }
                Err(err) => {
                    let line = json!({
                        "type": "error",
                        "message": err.message,
                        "code": err.code,
                    })
                    .to_string()
                        + "\n";
                    let _ = tx.send(Ok(Bytes::from(line))).await;
                }
            }
        });

        return (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/x-ndjson"),
                (header::CACHE_CONTROL, "no-cache, no-transform"),
                (
                    header::HeaderName::from_static("x-accel-buffering"),
                    "no",
                ),
            ],
            Body::from_stream(receiver_stream(rx)),
        )
            .into_response();
    }

    let stream = body
        .into_data_stream()
        .map(|r| r.map_err(|e| e.to_string()));
    let _wg = write_guard;
    let _ig = import_guard;
    match import_backup_from_stream(state, stream, max_bytes, Some(stall_dur), |_| {}).await {
        Ok(res) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "assetsRestored": res.assets_restored,
                "coldStorageFailed": res.cold_storage_failed,
                "pluginStorageColdFailed": res.plugin_storage_cold_failed,
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.message, "code": err.code })),
        )
            .into_response(),
    }
}

pub async fn post_backup_server_save(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    if let Err((code, err)) = check_active_session(&state, &headers, false, false) {
        return (code, err).into_response();
    }
    if let Err(e) = queue_db_flush(&state, "server-backup-save").await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response();
    }

    let backups_dir = state.current_backups_dir();
    let _ = fs::create_dir_all(&backups_dir);

    {
        let db = state.db.lock().expect("db lock");
        let estimate = estimate_server_backup_size(&db, &state.inlay_dir);
        let required = ((estimate as f64) * 1.05).ceil() as u64;
        if estimate > 0 {
            let space = disk_free_stat(&backups_dir);
            if let Some(free) = space.free {
                if free < required {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error": format!(
                                "Insufficient disk space (need ~{:.0} MB, free {:.0} MB)",
                                (required as f64) / 1024.0 / 1024.0,
                                (free as f64) / 1024.0 / 1024.0,
                            ),
                            "code": "insufficient_space",
                            "required": required,
                            "free": free,
                        })),
                    )
                        .into_response();
                }
            }
        }
    }

    let entries = {
        let db = state.db.lock().expect("db lock");
        match gather_export_entries(&db, &state.inlay_dir, None, false, false) {
            Ok(e) => e,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response();
            }
        }
    };
    let total_entries = entries.len() + 1;
    let total_bytes: u64 = entries.iter().map(|e| e.size as u64).sum();
    let filename = format!("risu-backup-{}.bin", now_ms());
    let final_path = backups_dir.join(&filename);
    let tmp_path = backups_dir.join(format!("{filename}.tmp"));

    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    let state_task = Arc::clone(&state);
    tokio::spawn(async move {
        let run: Result<u64, String> = (|| {
            let mut file = File::create(&tmp_path).map_err(|e| e.to_string())?;
            let mut written = 0usize;
            let mut bytes_written: u64 = 0;
            for entry in &entries {
                if tx.is_closed() {
                    return Err("Client disconnected during backup save".to_string());
                }
                let val_opt = match &entry.source {
                    ExportEntrySource::Kv(key) => state_task
                        .db
                        .lock()
                        .expect("db lock")
                        .kv_get(key)
                        .map_err(|err| format!("read backup entry {}: {err}", entry.backup_name))?,
                    ExportEntrySource::Buffer(buf) => Some(buf.clone()),
                    ExportEntrySource::File(path) => Some(
                        fs::read(path)
                            .map_err(|err| format!("read backup entry {}: {err}", entry.backup_name))?,
                    ),
                };
                if let Some(val) = val_opt {
                    let enc = encode_backup_entry(&entry.backup_name, &val);
                    file.write_all(&enc).map_err(|e| e.to_string())?;
                    bytes_written += val.len() as u64;
                }
                written += 1;
                if written.is_multiple_of(50) || written == entries.len() {
                    let line = json!({
                        "type": "progress",
                        "current": written,
                        "total": total_entries,
                        "bytes": bytes_written,
                        "totalBytes": total_bytes,
                    })
                    .to_string()
                        + "\n";
                    let _ = tx.try_send(Ok(Bytes::from(line)));
                }
            }
            if tx.is_closed() {
                return Err("Client disconnected during backup save".to_string());
            }
            if let Some(db_val) = build_full_export_db_value(&state_task)? {
                let enc = encode_backup_entry("database.risudat", &db_val);
                file.write_all(&enc).map_err(|e| e.to_string())?;
                bytes_written += db_val.len() as u64;
            }
            let prog = json!({
                "type": "progress",
                "current": total_entries,
                "total": total_entries,
                "bytes": bytes_written,
                "totalBytes": total_bytes,
            })
            .to_string()
                + "\n";
            let _ = tx.try_send(Ok(Bytes::from(prog)));
            file.flush().map_err(|e| e.to_string())?;
            drop(file);

            fs::rename(&tmp_path, &final_path).map_err(|e| e.to_string())?;
            let size = fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
            Ok(size)
        })();

        match run {
            Ok(size) => {
                let done = json!({
                    "type": "done",
                    "ok": true,
                    "filename": filename,
                    "size": size,
                    "dir": backups_dir.to_string_lossy(),
                })
                .to_string()
                    + "\n";
                let _ = tx.send(Ok(Bytes::from(done))).await;
            }
            Err(err) => {
                let _ = fs::remove_file(&tmp_path);
                let line = json!({ "type": "error", "message": err }).to_string() + "\n";
                let _ = tx.send(Ok(Bytes::from(line))).await;
            }
        }
    });

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::CACHE_CONTROL, "no-cache, no-transform"),
        ],
        Body::from_stream(receiver_stream(rx)),
    )
        .into_response()
}

pub async fn get_backup_server_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let backups_dir = state.current_backups_dir();
    let Ok(entries) = fs::read_dir(&backups_dir) else {
        return (StatusCode::OK, Json(json!({ "backups": [] }))).into_response();
    };
    let mut backups: Vec<(i64, Value)> = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(|s| s.to_string()) else {
            continue;
        };
        if !is_valid_backup_filename(&name) {
            continue;
        }
        let Ok(stat) = fs::metadata(entry.path()) else {
            continue;
        };
        let created_at = parse_backup_filename_ts(&name).unwrap_or_else(|| {
            stat.modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0)
        });
        backups.push((
            created_at,
            json!({
                "filename": name,
                "size": stat.len(),
                "createdAt": created_at,
            }),
        ));
    }
    backups.sort_by_key(|(created_at, _)| std::cmp::Reverse(*created_at));
    let list: Vec<Value> = backups.into_iter().map(|(_, v)| v).collect();
    (StatusCode::OK, Json(json!({ "backups": list }))).into_response()
}

pub async fn post_backup_server_restore(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let write_guard = match check_active_session(&state, &headers, true, true) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    {
        let mut cache = state.cache.lock().expect("cache lock");
        if cache.import_in_progress {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "Another import is already in progress" })),
            )
                .into_response();
        }
        cache.import_in_progress = true;
    }
    let import_guard = ImportFlagGuard {
        state: Arc::clone(&state),
    };

    let body_json = match read_json_body(&headers, body).await {
        Ok(v) => v,
        Err((code, err)) => return (code, err).into_response(),
    };
    let filename = body_json
        .get("filename")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if filename.is_empty() || !is_valid_backup_filename(&filename) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid backup filename" })),
        )
            .into_response();
    }
    let backups_dir = state.current_backups_dir();
    let file_path = backups_dir.join(&filename);
    let Ok(file_stat) = fs::metadata(&file_path) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Backup file not found" })),
        )
            .into_response();
    };
    let file_size = file_stat.len();
    let required = file_size.saturating_mul(BACKUP_DISK_HEADROOM);
    let (disk_ok, avail) = check_disk_space(&state.save_dir, required);
    if !disk_ok {
        return (
            StatusCode::INSUFFICIENT_STORAGE,
            Json(json!({
                "error": "Insufficient disk space",
                "available": avail,
                "required": required,
            })),
        )
            .into_response();
    }

    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    let state_task = Arc::clone(&state);
    tokio::spawn(async move {
        let _wg = write_guard;
        let _ig = import_guard;
        let file_res = tokio::fs::File::open(&file_path).await;
        let result = match file_res {
            Err(e) => Err(ImportError::plain(format!("Open backup file: {e}"))),
            Ok(file) => {
                let reader = tokio_util::io::ReaderStream::with_capacity(file, 256 * 1024)
                    .map(|r| r.map_err(|e| e.to_string()));
                let mut last_progress: Option<Instant> = None;
                import_backup_from_stream(state_task, reader, 0, None, |received| {
                    let should_emit = match last_progress {
                        None => true,
                        Some(prev) => prev.elapsed() >= Duration::from_millis(200),
                    };
                    if should_emit {
                        last_progress = Some(Instant::now());
                        let line = json!({
                            "type": "progress",
                            "bytes": received,
                            "totalBytes": file_size,
                        })
                        .to_string()
                            + "\n";
                        let _ = tx.try_send(Ok(Bytes::from(line)));
                    }
                })
                .await
            }
        };

        match result {
            Ok(res) => {
                let line = json!({
                    "type": "done",
                    "ok": true,
                    "assetsRestored": res.assets_restored,
                    "coldStorageFailed": res.cold_storage_failed,
                    "pluginStorageColdFailed": res.plugin_storage_cold_failed,
                })
                .to_string()
                    + "\n";
                let _ = tx.send(Ok(Bytes::from(line))).await;
            }
            Err(err) => {
                let line = json!({
                    "type": "error",
                    "message": err.message,
                })
                .to_string()
                    + "\n";
                let _ = tx.send(Ok(Bytes::from(line))).await;
            }
        }
    });

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::CACHE_CONTROL, "no-cache, no-transform"),
        ],
        Body::from_stream(receiver_stream(rx)),
    )
        .into_response()
}

pub async fn delete_backup_server_file(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(filename): AxumPath<String>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let _write_guard = match check_active_session(&state, &headers, true, false) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    if !is_valid_backup_filename(&filename) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid backup filename" })),
        )
            .into_response();
    }
    let file_path = state.current_backups_dir().join(&filename);
    match fs::remove_file(&file_path) {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Backup file not found" })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub async fn get_backup_server_download(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(filename): AxumPath<String>,
) -> Response {
    if let Err((code, err)) = check_backup_download_auth(&state, &headers) {
        return (code, err).into_response();
    }
    if !is_valid_backup_filename(&filename) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid backup filename" })),
        )
            .into_response();
    }
    let file_path = state.current_backups_dir().join(&filename);
    let Ok(stat) = fs::metadata(&file_path) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Backup file not found" })),
        )
            .into_response();
    };
    let Ok(file) = tokio::fs::File::open(&file_path).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Backup file not found" })),
        )
            .into_response();
    };
    let stream = tokio_util::io::ReaderStream::new(file);
    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        h.insert(header::CONTENT_DISPOSITION, cd);
    }
    if let Ok(cl) = HeaderValue::from_str(&stat.len().to_string()) {
        h.insert(header::CONTENT_LENGTH, cl);
    }
    resp.extensions_mut().insert(SkipCompression);
    resp
}

pub async fn get_backup_boot_reminder(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let enabled = state
        .db
        .lock()
        .expect("db lock")
        .kv_get(BOOT_REMINDER_KEY)
        .ok()
        .flatten()
        .map(|b| String::from_utf8_lossy(&b).trim() == "1")
        .unwrap_or(false);
    (StatusCode::OK, Json(json!({ "enabled": enabled }))).into_response()
}

pub async fn put_backup_boot_reminder(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let _write_guard = match check_active_session(&state, &headers, true, false) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    let body_json = match read_json_body(&headers, body).await {
        Ok(v) => v,
        Err((code, err)) => return (code, err).into_response(),
    };
    let enabled = matches!(
        body_json.get("enabled"),
        Some(Value::Bool(true)) | Some(Value::String(_)) | Some(Value::Number(_))
    ) && !matches!(
        body_json.get("enabled"),
        Some(Value::Bool(false))
    ) && match body_json.get("enabled") {
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::Bool(b)) => *b,
        _ => false,
    };

    let val = if enabled { b"1" } else { b"0" };
    if let Err(e) = state
        .db
        .lock()
        .expect("db lock")
        .kv_set(BOOT_REMINDER_KEY, val)
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response();
    }
    (StatusCode::OK, Json(json!({ "enabled": enabled }))).into_response()
}

pub async fn get_backup_server_path(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let cur = state.current_backups_dir();
    let is_default = cur == state.default_backups_dir;
    (
        StatusCode::OK,
        Json(json!({
            "path": cur.to_string_lossy(),
            "default": state.default_backups_dir.to_string_lossy(),
            "isDefault": is_default,
        })),
    )
        .into_response()
}

pub async fn put_backup_server_path(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let _write_guard = match check_active_session(&state, &headers, true, false) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    let body_json = match read_json_body(&headers, body).await {
        Ok(v) => v,
        Err((code, err)) => return (code, err).into_response(),
    };
    let next_str = body_json
        .get("path")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if next_str.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Path required" })),
        )
            .into_response();
    }
    let resolved = lexical_resolve_path(&state.cwd, &next_str);
    if is_managed_backup_path(&state.cwd, &resolved) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "Backup path cannot be inside PocketRisu app files. Choose a separate folder such as data/backups."
            })),
        )
            .into_response();
    }

    if let Err(e) = (|| -> Result<(), std::io::Error> {
        if !resolved.exists() {
            fs::create_dir_all(&resolved)?;
        }
        let probe = resolved.join(format!(".risu-write-probe-{}", now_ms()));
        fs::write(&probe, b"")?;
        fs::remove_file(&probe)?;
        Ok(())
    })() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("Path is not writable: {e}") })),
        )
            .into_response();
    }

    let resolved_str = resolved.to_string_lossy().to_string();
    let previous = {
        let mut guard = state.backups_dir.lock().expect("backups_dir lock");
        let prev = guard.to_string_lossy().to_string();
        *guard = resolved.clone();
        prev
    };
    if let Err(e) = state
        .db
        .lock()
        .expect("db lock")
        .kv_set(BACKUP_PATH_CONFIG_KEY, resolved_str.as_bytes())
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response();
    }
    write_backup_path_marker(&state.save_dir, &resolved);

    let is_default = resolved == state.default_backups_dir;
    (
        StatusCode::OK,
        Json(json!({
            "path": resolved_str,
            "previous": previous,
            "default": state.default_backups_dir.to_string_lossy(),
            "isDefault": is_default,
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestSaveDir(PathBuf);

    impl Drop for TestSaveDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn interrupted_backup_import_preserves_live_assets_and_cleans_staging() {
        let temp = TestSaveDir(
            std::env::temp_dir().join(format!("pocketrisu-backup-import-{}", uuid::Uuid::new_v4())),
        );
        let state = AppState::init(temp.0.clone(), None, 0).unwrap();
        let encode_db = |marker| {
            encode_risu_save_legacy(&json!({ "characters": [], "marker": marker }), false).unwrap()
        };
        let original_db = encode_db("original");
        let imported_db = encode_db("imported");
        {
            let db = state.db.lock().unwrap();
            db.kv_set(DB_BLOB_KEY, &original_db).unwrap();
            db.kv_set("assets/shared.png", b"original asset").unwrap();
            db.kv_set("assets/original-only.png", b"still here").unwrap();
        }
        let inlay = state.inlay_dir.join("sample.png");
        fs::write(&inlay, b"original inlay").unwrap();

        let mut upload = encode_backup_entry("database.risudat", &imported_db);
        upload.extend(encode_backup_entry("shared.png", b"replacement asset"));
        upload.extend(encode_backup_entry("inlay/sample.png", b"replacement inlay"));
        // Reach the old stream batch boundary before simulating the disconnect.
        for index in 0..4_999 {
            upload.extend(encode_backup_entry(&format!("new-{index}.png"), b"new asset"));
        }
        let upload = Bytes::from(upload);
        let mut received = 0usize;
        let result = import_backup_from_stream(
            Arc::clone(&state),
            stream::iter([Ok(upload.clone()), Err("upload disconnected".to_string())]),
            0,
            None,
            |bytes| received = bytes,
        )
        .await;
        let Err(err) = result else {
            panic!("interrupted import succeeded");
        };
        assert_eq!(err.message, "upload disconnected");
        assert_eq!(received, upload.len());
        {
            let db = state.db.lock().unwrap();
            assert_eq!(db.kv_get(DB_BLOB_KEY).unwrap(), Some(original_db));
            assert_eq!(
                db.kv_get("assets/shared.png").unwrap().as_deref(),
                Some(&b"original asset"[..])
            );
            assert!(db.kv_get("assets/original-only.png").unwrap().is_some());
            assert!(db.kv_get("assets/new-0.png").unwrap().is_none());
        }
        assert_eq!(fs::read(&inlay).unwrap(), b"original inlay");
        let staging = state.save_dir.join("inlays_import_staging");
        assert!(!staging.exists());

        let result = import_backup_from_stream(
            Arc::clone(&state),
            stream::iter([Ok(upload)]),
            0,
            None,
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(result.assets_restored, 5_001);
        {
            let db = state.db.lock().unwrap();
            assert_eq!(db.kv_get(DB_BLOB_KEY).unwrap(), Some(imported_db));
            assert_eq!(
                db.kv_get("assets/shared.png").unwrap().as_deref(),
                Some(&b"replacement asset"[..])
            );
            assert_eq!(
                db.kv_get("assets/new-0.png").unwrap().as_deref(),
                Some(&b"new asset"[..])
            );
            assert!(db.kv_get("assets/original-only.png").unwrap().is_none());
        }
        assert_eq!(fs::read(inlay).unwrap(), b"replacement inlay");
        assert!(!state.inlay_dir.join(".kv-import").exists());
        assert!(!staging.exists());
    }
}
