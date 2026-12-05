use std::fs::{self, Metadata};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat};
use rand::RngCore;
use serde_json::Value;

use crate::chunk_store::now_ms;
use crate::db::KvDb;
use crate::disk_space::strip_windows_verbatim;
use crate::state::AppState;

pub const ALLOWED_ASSET_KEY_PREFIXES: &[&str] = &["assets/", "inlay/", "inlay_thumb/", "remotes/"];
pub const THUMB_IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp"];
pub const THUMB_MAX_SIDE: u32 = 320;
pub const COMPRESS_IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp"];

pub fn is_safe_inlay_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('.')
        && !id.ends_with('.')
        && !id.contains("..")
        && !id.contains(':')
        && !id.contains('\0')
        && !id.contains('/')
        && !id.contains('\\')
}

pub fn normalize_inlay_ext(ext: Option<&str>) -> String {
    let Some(s) = ext else {
        return "bin".to_string();
    };
    let normalized: String = s
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if normalized.is_empty() {
        "bin".to_string()
    } else {
        normalized
    }
}

pub fn detect_mime(buf: &[u8]) -> &'static str {
    if buf.len() >= 4 && buf[0] == 0x89 && buf[1] == 0x50 && buf[2] == 0x4e && buf[3] == 0x47 {
        return "image/png";
    }
    if buf.len() >= 2 && buf[0] == 0xff && buf[1] == 0xd8 {
        return "image/jpeg";
    }
    if buf.len() >= 3 && buf[0] == 0x47 && buf[1] == 0x49 && buf[2] == 0x46 {
        return "image/gif";
    }
    if buf.len() >= 12
        && buf[0] == 0x52
        && buf[1] == 0x49
        && buf[2] == 0x46
        && buf[3] == 0x46
        && buf[8] == 0x57
        && buf[9] == 0x45
        && buf[10] == 0x42
        && buf[11] == 0x50
    {
        return "image/webp";
    }
    if buf.len() >= 2 && buf[0] == 0x1a && buf[1] == 0x45 {
        return "video/webm";
    }
    if buf.len() >= 8 && buf[4] == 0x66 && buf[5] == 0x74 && buf[6] == 0x79 && buf[7] == 0x70 {
        return "video/mp4";
    }
    "application/octet-stream"
}

pub fn asset_ext_mime(ext: &str) -> Option<&'static str> {
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "mp4" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        "mp3" => Some("audio/mpeg"),
        "ogg" => Some("audio/ogg"),
        "wav" => Some("audio/wav"),
        _ => None,
    }
}

pub fn get_mime_from_ext(ext: &str, buffer: &[u8]) -> &'static str {
    let norm = normalize_inlay_ext(Some(ext));
    asset_ext_mime(&norm).unwrap_or_else(|| detect_mime(buffer))
}

pub fn safe_asset_mime(mime: &str) -> String {
    let lower = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if lower.is_empty()
        || lower == "text/html"
        || lower == "application/xhtml+xml"
        || lower == "image/svg+xml"
        || lower == "text/xml"
        || lower == "application/xml"
        || lower.contains("javascript")
        || lower.contains("ecmascript")
    {
        "application/octet-stream".to_string()
    } else {
        lower
    }
}

pub fn decode_data_uri(data_uri: &str) -> Result<(Vec<u8>, String), String> {
    if !data_uri.starts_with("data:") {
        return Err("Invalid data URI".to_string());
    }
    let Some(comma_idx) = data_uri.find(',') else {
        return Err("Malformed data URI".to_string());
    };
    let meta = &data_uri[5..comma_idx];
    let mime = meta
        .split(';')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream")
        .to_string();
    let payload = &data_uri[comma_idx + 1..];
    let buffer = STANDARD
        .decode(payload.trim())
        .map_err(|e| format!("Invalid base64 data URI: {e}"))?;
    Ok((buffer, mime))
}

pub fn encode_data_uri(buffer: &[u8], mime: &str) -> String {
    let m = if mime.is_empty() {
        "application/octet-stream"
    } else {
        mime
    };
    format!("data:{m};base64,{}", STANDARD.encode(buffer))
}

pub fn mtime_ms(meta: &Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn inlay_source_version(meta: &Metadata) -> String {
    format!("{}-{}", mtime_ms(meta), meta.len())
}

fn canonical_dir(dir: &Path) -> PathBuf {
    fs::canonicalize(dir)
        .map(|p| strip_windows_verbatim(&p))
        .unwrap_or_else(|_| strip_windows_verbatim(dir))
}

fn assert_inside_dir(dir: &Path, candidate: &Path) -> Result<(), String> {
    let canon_dir = canonical_dir(dir);
    let abs = if candidate.is_absolute() {
        strip_windows_verbatim(candidate)
    } else {
        canon_dir.join(candidate)
    };
    let mut probe = abs.parent();
    while let Some(p) = probe {
        if let Ok(real) = fs::canonicalize(p) {
            let real_clean = strip_windows_verbatim(&real);
            if !real_clean.starts_with(&canon_dir) {
                return Err(format!("Path escapes inlay directory: {}", candidate.display()));
            }
            return Ok(());
        }
        probe = p.parent();
    }
    let parent = abs.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    if !parent.starts_with(&canon_dir) {
        return Err(format!("Path escapes inlay directory: {}", candidate.display()));
    }
    Ok(())
}

pub fn get_inlay_file_path(inlay_dir: &Path, id: &str, ext: &str) -> Result<PathBuf, String> {
    if !is_safe_inlay_id(id) {
        return Err(format!("Invalid inlay id: {id}"));
    }
    let p = inlay_dir.join(format!("{id}.{}", normalize_inlay_ext(Some(ext))));
    assert_inside_dir(inlay_dir, &p)?;
    Ok(p)
}

pub fn get_inlay_sidecar_path(inlay_dir: &Path, id: &str) -> Result<PathBuf, String> {
    if !is_safe_inlay_id(id) {
        return Err(format!("Invalid inlay id: {id}"));
    }
    let p = inlay_dir.join(format!("{id}.meta.json"));
    assert_inside_dir(inlay_dir, &p)?;
    Ok(p)
}

pub fn get_inlay_thumb_path(inlay_dir: &Path, id: &str, version: &str) -> Result<PathBuf, String> {
    if !is_safe_inlay_id(id) {
        return Err(format!("Invalid inlay id: {id}"));
    }
    let thumb_dir = inlay_dir.join(".thumbs");
    let p = thumb_dir.join(format!("{id}.{version}.webp"));
    assert_inside_dir(inlay_dir, &p)?;
    Ok(p)
}

fn encode_dynamic_webp(img: DynamicImage) -> Result<Vec<u8>, String> {
    let normalized = if img.color().has_alpha() {
        DynamicImage::ImageRgba8(img.to_rgba8())
    } else {
        DynamicImage::ImageRgb8(img.to_rgb8())
    };
    let mut out = Cursor::new(Vec::new());
    normalized
        .write_to(&mut out, ImageFormat::WebP)
        .map_err(|e| format!("encode webp: {e}"))?;
    Ok(out.into_inner())
}

pub fn generate_thumbnail_webp(buffer: &[u8]) -> Result<Vec<u8>, String> {
    let img = image::load_from_memory(buffer).map_err(|e| format!("decode image: {e}"))?;
    let resized = if img.width() > THUMB_MAX_SIDE || img.height() > THUMB_MAX_SIDE {
        img.resize(THUMB_MAX_SIDE, THUMB_MAX_SIDE, FilterType::Triangle)
    } else {
        img
    };
    encode_dynamic_webp(resized)
}

pub fn encode_image_webp(buffer: &[u8]) -> Result<Vec<u8>, String> {
    let img = image::load_from_memory(buffer).map_err(|e| format!("decode image: {e}"))?;
    encode_dynamic_webp(img)
}

pub async fn get_or_build_inlay_thumbnail(
    state: &Arc<AppState>,
    id: &str,
    source_path: PathBuf,
    version: String,
) -> Result<Vec<u8>, String> {
    let thumb_path = get_inlay_thumb_path(&state.inlay_dir, id, &version)?;
    if let Ok(cached) = fs::read(&thumb_path) {
        return Ok(cached);
    }

    let _guard = state.thumbnail_queue.lock().await;
    if let Ok(cached) = fs::read(&thumb_path) {
        return Ok(cached);
    }

    let inlay_dir = state.inlay_dir.clone();
    let id_owned = id.to_string();
    tokio::task::spawn_blocking(move || {
        let thumb_dir = inlay_dir.join(".thumbs");
        fs::create_dir_all(&thumb_dir).map_err(|e| format!("create thumb dir: {e}"))?;
        let src = fs::read(&source_path).map_err(|e| format!("read source inlay: {e}"))?;
        let webp = generate_thumbnail_webp(&src)?;

        let mut rand_bytes = [0u8; 4];
        rand::thread_rng().fill_bytes(&mut rand_bytes);
        let tmp_path = thumb_dir.join(format!(".tmp-{id_owned}-{}", hex::encode(rand_bytes)));
        fs::write(&tmp_path, &webp).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            format!("write temp thumb: {e}")
        })?;
        if let Err(e) = atomic_rename(&tmp_path, &thumb_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }
        Ok(webp)
    })
    .await
    .map_err(|e| format!("thumbnail worker join error: {e}"))?
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct InlaySidecar {
    pub ext: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<f64>,
}

fn parse_inlay_info_json(raw: &[u8], id: &str) -> Option<InlaySidecar> {
    let parsed: Value = serde_json::from_slice(raw).ok()?;
    let ext = normalize_inlay_ext(parsed.get("ext").and_then(|v| v.as_str()));
    let name = parsed
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or(id)
        .to_string();
    let kind = parsed
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("image")
        .to_string();
    let height = parsed.get("height").and_then(|v| v.as_f64());
    let width = parsed.get("width").and_then(|v| v.as_f64());
    Some(InlaySidecar {
        ext,
        name,
        kind,
        height,
        width,
    })
}

pub fn read_inlay_sidecar(inlay_dir: &Path, id: &str) -> Option<InlaySidecar> {
    let p = get_inlay_sidecar_path(inlay_dir, id).ok()?;
    let raw = fs::read(p).ok()?;
    parse_inlay_info_json(&raw, id)
}

pub fn write_inlay_sidecar(inlay_dir: &Path, id: &str, info: &Value) -> Result<(), String> {
    fs::create_dir_all(inlay_dir).map_err(|e| format!("create inlay dir: {e}"))?;
    let sidecar = InlaySidecar {
        ext: normalize_inlay_ext(info.get("ext").and_then(|v| v.as_str())),
        name: info
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(id)
            .to_string(),
        kind: info
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("image")
            .to_string(),
        height: info.get("height").and_then(|v| v.as_f64()),
        width: info.get("width").and_then(|v| v.as_f64()),
    };
    let p = get_inlay_sidecar_path(inlay_dir, id)?;
    let bytes = serde_json::to_vec(&sidecar).map_err(|e| format!("serialize sidecar: {e}"))?;
    fs::write(p, bytes).map_err(|e| format!("write sidecar: {e}"))
}

pub fn resolve_inlay_file_path(inlay_dir: &Path, id: &str) -> Option<PathBuf> {
    if !is_safe_inlay_id(id) {
        return None;
    }
    if let Some(sidecar) = read_inlay_sidecar(inlay_dir, id) {
        if let Ok(cand) = get_inlay_file_path(inlay_dir, id, &sidecar.ext) {
            if cand.exists() {
                return Some(cand);
            }
        }
    }
    let prefix = format!("{id}.");
    let sidecar_name = format!("{id}.meta.json");
    let entries = fs::read_dir(inlay_dir).ok()?;
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with(&prefix) && name_str != sidecar_name {
            return Some(entry.path());
        }
    }
    None
}

pub struct ReadInlayFile {
    pub buffer: Vec<u8>,
    pub ext: String,
    pub mtime_ms: u64,
    pub mime: &'static str,
}

pub fn read_inlay_file(inlay_dir: &Path, id: &str) -> Option<ReadInlayFile> {
    let file_path = resolve_inlay_file_path(inlay_dir, id)?;
    let ext = normalize_inlay_ext(file_path.extension().and_then(|e| e.to_str()));
    let buffer = fs::read(&file_path).ok()?;
    let meta = fs::metadata(&file_path).ok()?;
    let mime = get_mime_from_ext(&ext, &buffer);
    Some(ReadInlayFile {
        buffer,
        ext,
        mtime_ms: mtime_ms(&meta),
        mime,
    })
}

pub fn atomic_rename(tmp: &Path, target: &Path) -> Result<(), String> {
    match fs::rename(tmp, target) {
        Ok(()) => Ok(()),
        Err(_) => {
            let _ = fs::remove_file(target);
            fs::rename(tmp, target).map_err(|e| format!("rename failed: {e}"))
        }
    }
}

pub fn write_inlay_file(
    inlay_dir: &Path,
    id: &str,
    ext: &str,
    buffer: &[u8],
    info: Option<&Value>,
) -> Result<(), String> {
    fs::create_dir_all(inlay_dir).map_err(|e| format!("create inlay dir: {e}"))?;
    let normalized_ext = normalize_inlay_ext(Some(ext));
    let target_path = get_inlay_file_path(inlay_dir, id, &normalized_ext)?;

    let mut rand_bytes = [0u8; 4];
    rand::thread_rng().fill_bytes(&mut rand_bytes);
    let tmp_name = format!(".tmp-{id}-{}-{}", now_ms(), hex::encode(rand_bytes));
    let tmp_path = inlay_dir.join(tmp_name);
    assert_inside_dir(inlay_dir, &tmp_path)?;

    let prev_path = resolve_inlay_file_path(inlay_dir, id);
    let prev_meta = prev_path.as_ref().and_then(|p| fs::metadata(p).ok());

    fs::write(&tmp_path, buffer).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("write temp inlay: {e}")
    })?;
    if let Err(e) = atomic_rename(&tmp_path, &target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    let mut sidecar_info = info.and_then(|v| v.as_object()).cloned().unwrap_or_default();
    sidecar_info.insert("ext".to_string(), Value::String(normalized_ext));
    write_inlay_sidecar(inlay_dir, id, &Value::Object(sidecar_info))?;

    let new_meta = fs::metadata(&target_path).ok();
    if let Some(pm) = prev_meta {
        let prev_ver = inlay_source_version(&pm);
        let changed = new_meta
            .as_ref()
            .map(|nm| inlay_source_version(nm) != prev_ver)
            .unwrap_or(true);
        if changed {
            if let Ok(tp) = get_inlay_thumb_path(inlay_dir, id, &prev_ver) {
                let _ = fs::remove_file(tp);
            }
        }
    }
    if let Some(pp) = prev_path {
        let pp_canon = canonical_dir(&pp);
        let tp_canon = canonical_dir(&target_path);
        if pp_canon != tp_canon {
            let _ = fs::remove_file(pp);
        }
    }

    Ok(())
}

pub fn delete_inlay_file(inlay_dir: &Path, id: &str) {
    if let Some(fp) = resolve_inlay_file_path(inlay_dir, id) {
        if let Ok(meta) = fs::metadata(&fp) {
            if let Ok(tp) = get_inlay_thumb_path(inlay_dir, id, &inlay_source_version(&meta)) {
                let _ = fs::remove_file(tp);
            }
        }
        let _ = fs::remove_file(fp);
    }
    if let Ok(sp) = get_inlay_sidecar_path(inlay_dir, id) {
        let _ = fs::remove_file(sp);
    }
}

#[derive(Debug, Clone)]
pub struct InlayFileEntry {
    pub id: String,
    pub ext: String,
    pub file_path: PathBuf,
    pub size: u64,
    pub sidecar_path: Option<PathBuf>,
    pub sidecar_size: u64,
}

pub fn list_inlay_files(inlay_dir: &Path) -> Vec<InlayFileEntry> {
    let _ = fs::create_dir_all(inlay_dir);
    let Ok(entries) = fs::read_dir(inlay_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == ".migrated_to_fs" || name_str.ends_with(".meta.json") {
            continue;
        }
        let (id, raw_ext) = match name_str.rfind('.') {
            Some(idx) => (&name_str[..idx], Some(&name_str[idx + 1..])),
            None => (name_str, None),
        };
        if !is_safe_inlay_id(id) {
            continue;
        }
        let ext = normalize_inlay_ext(raw_ext);
        let file_path = entry.path();
        let size = fs::metadata(&file_path).map(|m| m.len()).unwrap_or(0);
        let (sidecar_path, sidecar_size) = match get_inlay_sidecar_path(inlay_dir, id) {
            Ok(sp) => match fs::metadata(&sp) {
                Ok(m) if m.is_file() => (Some(sp), m.len()),
                _ => (None, 0),
            },
            Err(_) => (None, 0),
        };
        out.push(InlayFileEntry {
            id: id.to_string(),
            ext,
            file_path,
            size,
            sidecar_path,
            sidecar_size,
        });
    }
    out
}

pub fn sum_inlay_fs_bytes(inlay_dir: &Path) -> u64 {
    list_inlay_files(inlay_dir)
        .into_iter()
        .fold(0u64, |acc, e| acc.saturating_add(e.size).saturating_add(e.sidecar_size))
}

pub fn list_inlay_file_ids(inlay_dir: &Path) -> Vec<String> {
    list_inlay_files(inlay_dir)
        .into_iter()
        .map(|e| e.id)
        .collect()
}

fn read_inlay_legacy_info(db: &KvDb, id: &str) -> Option<InlaySidecar> {
    let raw = db.kv_get(&format!("inlay_info/{id}")).ok().flatten()?;
    parse_inlay_info_json(&raw, id)
}

pub fn read_inlay_info_payload(db: &KvDb, inlay_dir: &Path, id: &str) -> Result<Option<Vec<u8>>, String> {
    if let Some(sidecar) = read_inlay_sidecar(inlay_dir, id) {
        return Ok(Some(
            serde_json::to_vec(&sidecar).map_err(|e| e.to_string())?,
        ));
    }
    if let Some(legacy) = read_inlay_legacy_info(db, id) {
        return Ok(Some(
            serde_json::to_vec(&legacy).map_err(|e| e.to_string())?,
        ));
    }
    db.kv_get(&format!("inlay_info/{id}"))
}

pub fn read_inlay_asset_payload(db: &KvDb, inlay_dir: &Path, id: &str) -> Result<Option<Vec<u8>>, String> {
    let Some(file) = read_inlay_file(inlay_dir, id) else {
        return Ok(None);
    };
    let sidecar = read_inlay_sidecar(inlay_dir, id).or_else(|| read_inlay_legacy_info(db, id));
    let info = InlaySidecar {
        ext: sidecar.as_ref().map(|s| s.ext.clone()).unwrap_or(file.ext),
        name: sidecar
            .as_ref()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| id.to_string()),
        kind: sidecar
            .as_ref()
            .map(|s| s.kind.clone())
            .unwrap_or_else(|| "image".to_string()),
        height: sidecar.as_ref().and_then(|s| s.height),
        width: sidecar.as_ref().and_then(|s| s.width),
    };
    let data = if info.kind == "signature" {
        String::from_utf8_lossy(&file.buffer).to_string()
    } else {
        encode_data_uri(&file.buffer, file.mime)
    };
    let payload = serde_json::json!({
        "ext": info.ext,
        "name": info.name,
        "type": info.kind,
        "height": info.height,
        "width": info.width,
        "data": data,
    });
    Ok(Some(serde_json::to_vec(&payload).map_err(|e| e.to_string())?))
}

pub fn resolve_asset_payload(key: &str, raw_value: &[u8]) -> (Vec<u8>, String) {
    if key.starts_with("inlay/") || key.starts_with("inlay_thumb/") {
        if let Ok(json) = serde_json::from_slice::<Value>(raw_value) {
            if let Some(data_uri) = json.get("data").and_then(|v| v.as_str()) {
                if data_uri.starts_with("data:") {
                    if let Ok((bin, mime)) = decode_data_uri(data_uri) {
                        return (bin, mime);
                    }
                }
            }
            if let Some(ext) = json.get("ext").and_then(|v| v.as_str()) {
                let mime = asset_ext_mime(&ext.to_ascii_lowercase())
                    .unwrap_or("application/octet-stream");
                return (raw_value.to_vec(), mime.to_string());
            }
        }
    }
    let ext = key.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let mime = asset_ext_mime(&ext).unwrap_or_else(|| detect_mime(raw_value));
    (raw_value.to_vec(), mime.to_string())
}

pub fn migrate_inlays_to_filesystem(db: &KvDb, inlay_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(inlay_dir).map_err(|e| format!("ensure inlay dir: {e}"))?;
    let marker = inlay_dir.join(".migrated_to_fs");
    if marker.exists() {
        return Ok(());
    }

    let keys = db.kv_list(Some("inlay/"))?;
    for key in keys {
        let id = &key["inlay/".len()..];
        if !is_safe_inlay_id(id) {
            continue;
        }
        if resolve_inlay_file_path(inlay_dir, id).is_some() {
            let _ = db.kv_del(&key);
            let _ = db.kv_del(&format!("inlay_thumb/{id}"));
            let _ = db.kv_del(&format!("inlay_info/{id}"));
            continue;
        }
        let Some(value) = db.kv_get(&key)? else {
            continue;
        };
        let Ok(parsed) = serde_json::from_slice::<Value>(&value) else {
            eprintln!("[InlayFS] Failed to parse {key}");
            continue;
        };
        let kind = parsed
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("image");
        let ext = normalize_inlay_ext(parsed.get("ext").and_then(|v| v.as_str()));
        let buffer = if kind == "signature" {
            parsed
                .get("data")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .as_bytes()
                .to_vec()
        } else {
            let data_uri = parsed.get("data").and_then(|v| v.as_str()).unwrap_or("");
            match decode_data_uri(data_uri) {
                Ok((buf, _)) => buf,
                Err(e) => {
                    eprintln!("[InlayFS] Failed to migrate {key}: {e}");
                    continue;
                }
            }
        };
        let legacy = read_inlay_legacy_info(db, id);
        let info_val = if let Some(leg) = legacy {
            serde_json::to_value(leg).unwrap_or(Value::Null)
        } else {
            serde_json::json!({
                "ext": ext,
                "name": parsed.get("name").and_then(|v| v.as_str()).unwrap_or(id),
                "type": kind,
                "height": parsed.get("height").and_then(|v| v.as_f64()),
                "width": parsed.get("width").and_then(|v| v.as_f64()),
            })
        };
        if let Err(e) = write_inlay_file(inlay_dir, id, &ext, &buffer, Some(&info_val)) {
            eprintln!("[InlayFS] Failed to write {key}: {e}");
            continue;
        }
        let _ = db.kv_del(&key);
        let _ = db.kv_del(&format!("inlay_thumb/{id}"));
        let _ = db.kv_del(&format!("inlay_info/{id}"));
    }

    fs::write(&marker, chrono::Utc::now().to_rfc3339())
        .map_err(|e| format!("write inlay migration marker: {e}"))?;
    Ok(())
}

pub fn _unused_keep_read(_r: &dyn Read) {}
