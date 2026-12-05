use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};

use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::chunk_store::now_ms;
use crate::db::KvDb;

pub const MANIFEST_FORMAT_VERSION: i64 = 1;
pub const DEFAULT_CACHE_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_FUZZY_DISTANCE: usize = 4;

const OWNER_KINDS: &[&str] = &["module", "character", "persona-module"];
const TRIMMED_EXTENSIONS: &[&str] = &[
    "webp", "png", "jpg", "jpeg", "gif", "mp4", "webm", "avi", "m4p", "m4v", "mp3", "wav", "ogg",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    Validation(String),
    Conflict { message: String, current: ManifestDescriptor },
    Internal(String),
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManifestError::Validation(m) => write!(f, "{m}"),
            ManifestError::Conflict { message, .. } => write!(f, "{message}"),
            ManifestError::Internal(m) => write!(f, "{m}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ManifestDescriptor {
    pub id: String,
    pub version: i64,
    pub count: usize,
    pub sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
}

impl ManifestDescriptor {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

#[derive(Debug, Clone)]
struct CachedManifest {
    items: Vec<Vec<String>>,
    raw_bytes: usize,
    seq: u64,
}

pub struct AssetManifestStore {
    max_cache_bytes: usize,
    cache: HashMap<String, CachedManifest>,
    lru_order: BTreeMap<u64, String>,
    cache_bytes: usize,
    next_seq: u64,
}

impl AssetManifestStore {
    pub fn init(conn: &Connection) -> Result<Self, String> {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS asset_manifests (
                manifest_id    TEXT    PRIMARY KEY,
                owner_kind     TEXT    NOT NULL,
                owner_id       TEXT    NOT NULL,
                format_version INTEGER NOT NULL,
                item_count     INTEGER NOT NULL,
                content_hash   TEXT    NOT NULL,
                raw_bytes      INTEGER NOT NULL,
                payload        BLOB    NOT NULL,
                created_at     INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_asset_manifests_owner
                ON asset_manifests(owner_kind, owner_id, created_at DESC);

            CREATE TABLE IF NOT EXISTS asset_manifest_live (
                owner_kind   TEXT NOT NULL,
                owner_id     TEXT NOT NULL,
                manifest_id  TEXT NOT NULL,
                updated_at   INTEGER NOT NULL,
                PRIMARY KEY(owner_kind, owner_id),
                FOREIGN KEY(manifest_id) REFERENCES asset_manifests(manifest_id)
            );

            CREATE TABLE IF NOT EXISTS asset_manifest_migration (
                owner_kind   TEXT NOT NULL,
                owner_id     TEXT NOT NULL,
                manifest_id  TEXT,
                source_hash  TEXT,
                item_count   INTEGER NOT NULL DEFAULT 0,
                status       TEXT NOT NULL,
                error        TEXT,
                updated_at   INTEGER NOT NULL,
                PRIMARY KEY(owner_kind, owner_id)
            );
            ",
        )
        .map_err(|e| format!("init asset manifest schema: {e}"))?;

        let max_cache_bytes = std::env::var("POCKETRISU_ASSET_MANIFEST_CACHE_BYTES")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_CACHE_BYTES);

        Ok(Self {
            max_cache_bytes,
            cache: HashMap::new(),
            lru_order: BTreeMap::new(),
            cache_bytes: 0,
            next_seq: 1,
        })
    }

    fn cache_get(&mut self, manifest_id: &str) -> Option<Vec<Vec<String>>> {
        let entry = self.cache.get_mut(manifest_id)?;
        let old_seq = entry.seq;
        let new_seq = self.next_seq;
        self.next_seq += 1;
        entry.seq = new_seq;
        let items = entry.items.clone();
        self.lru_order.remove(&old_seq);
        self.lru_order.insert(new_seq, manifest_id.to_string());
        Some(items)
    }

    fn cache_put(&mut self, manifest_id: &str, items: Vec<Vec<String>>, raw_bytes: usize) {
        if self.max_cache_bytes == 0 || raw_bytes > self.max_cache_bytes {
            return;
        }
        if let Some(prev) = self.cache.remove(manifest_id) {
            self.lru_order.remove(&prev.seq);
            self.cache_bytes -= prev.raw_bytes;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.cache.insert(
            manifest_id.to_string(),
            CachedManifest {
                items,
                raw_bytes,
                seq,
            },
        );
        self.lru_order.insert(seq, manifest_id.to_string());
        self.cache_bytes += raw_bytes;

        while self.cache_bytes > self.max_cache_bytes && !self.cache.is_empty() {
            let Some((&oldest_seq, oldest_id)) = self.lru_order.iter().next() else {
                break;
            };
            let oldest_id = oldest_id.clone();
            self.lru_order.remove(&oldest_seq);
            if let Some(old) = self.cache.remove(&oldest_id) {
                self.cache_bytes -= old.raw_bytes;
            }
        }
    }

    fn cache_evict(&mut self, manifest_id: &str) {
        if let Some(old) = self.cache.remove(manifest_id) {
            self.lru_order.remove(&old.seq);
            self.cache_bytes -= old.raw_bytes;
        }
    }

    pub fn load_items(
        &mut self,
        conn: &Connection,
        manifest_id: &str,
    ) -> Result<Option<Vec<Vec<String>>>, ManifestError> {
        if let Some(cached) = self.cache_get(manifest_id) {
            return Ok(Some(cached));
        }
        let row = get_manifest_row(conn, manifest_id).map_err(ManifestError::Internal)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let (items, raw_bytes) = decode_and_validate_row(&row).map_err(ManifestError::Internal)?;
        self.cache_put(manifest_id, items.clone(), raw_bytes);
        Ok(Some(items))
    }

    pub fn put_manifest(
        &mut self,
        db: &mut KvDb,
        kind: &str,
        owner_id: &str,
        items: &[Vec<String>],
        activate: bool,
    ) -> Result<ManifestDescriptor, ManifestError> {
        assert_owner(kind, owner_id)?;
        assert_items(items)?;
        let (raw, payload, hash) = encode_items(items).map_err(ManifestError::Internal)?;
        let manifest_id = manifest_id_for(kind, owner_id, &hash);
        let now = now_ms();
        let kind_owned = kind.to_string();
        let owner_owned = owner_id.to_string();
        let manifest_id_owned = manifest_id.clone();
        let hash_owned = hash.clone();

        let (decoded_items, raw_bytes, stale_ids) = db
            .with_transaction(|tx_db| {
                let conn = tx_db.conn();
                conn.execute(
                    "INSERT OR IGNORE INTO asset_manifests \
                     (manifest_id, owner_kind, owner_id, format_version, item_count, \
                      content_hash, raw_bytes, payload, created_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        manifest_id_owned,
                        kind_owned,
                        owner_owned,
                        MANIFEST_FORMAT_VERSION,
                        items.len() as i64,
                        hash_owned,
                        raw.len() as i64,
                        payload,
                        now
                    ],
                )
                .map_err(|e| format!("insert asset_manifests: {e}"))?;

                let stored = get_manifest_row(conn, &manifest_id_owned)?
                    .ok_or_else(|| "Asset manifest row is missing".to_string())?;
                let (decoded_items, raw_bytes) = decode_and_validate_row(&stored)?;
                if stored.owner_kind != kind_owned
                    || stored.owner_id != owner_owned
                    || stored.content_hash != hash_owned
                {
                    return Err(format!("Asset manifest owner mismatch: {manifest_id_owned}"));
                }

                let mut stale = Vec::new();
                if activate {
                    conn.execute(
                        "INSERT INTO asset_manifest_live(owner_kind, owner_id, manifest_id, updated_at) \
                         VALUES (?1, ?2, ?3, ?4) \
                         ON CONFLICT(owner_kind, owner_id) DO UPDATE SET \
                           manifest_id = excluded.manifest_id, \
                           updated_at = excluded.updated_at",
                        params![kind_owned, owner_owned, manifest_id_owned, now],
                    )
                    .map_err(|e| format!("upsert asset_manifest_live: {e}"))?;

                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT manifest_id FROM asset_manifests \
                             WHERE owner_kind = ?1 AND owner_id = ?2 AND manifest_id != ?3",
                        )
                        .map_err(|e| format!("prepare stale list: {e}"))?;
                    let rows = stmt
                        .query_map(
                            params![kind_owned, owner_owned, manifest_id_owned],
                            |r| r.get::<_, String>(0),
                        )
                        .map_err(|e| format!("query stale list: {e}"))?;
                    for r in rows {
                        stale.push(r.map_err(|e| format!("collect stale: {e}"))?);
                    }
                    conn.execute(
                        "DELETE FROM asset_manifests \
                         WHERE owner_kind = ?1 AND owner_id = ?2 AND manifest_id != ?3",
                        params![kind_owned, owner_owned, manifest_id_owned],
                    )
                    .map_err(|e| format!("delete stale manifests: {e}"))?;
                }

                conn.execute(
                    "INSERT INTO asset_manifest_migration \
                     (owner_kind, owner_id, manifest_id, source_hash, item_count, status, error, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, 'verified', NULL, ?6) \
                     ON CONFLICT(owner_kind, owner_id) DO UPDATE SET \
                       manifest_id = excluded.manifest_id, \
                       source_hash = excluded.source_hash, \
                       item_count = excluded.item_count, \
                       status = excluded.status, \
                       error = excluded.error, \
                       updated_at = excluded.updated_at",
                    params![
                        kind_owned,
                        owner_owned,
                        manifest_id_owned,
                        hash_owned,
                        items.len() as i64,
                        now
                    ],
                )
                .map_err(|e| format!("upsert asset_manifest_migration: {e}"))?;

                Ok((decoded_items, raw_bytes, stale))
            })
            .map_err(ManifestError::Internal)?;

        for s in stale_ids {
            self.cache_evict(&s);
        }
        self.cache_put(&manifest_id, decoded_items, raw_bytes);

        Ok(ManifestDescriptor {
            id: manifest_id,
            version: MANIFEST_FORMAT_VERSION,
            count: items.len(),
            sha256: hash,
            owner_kind: None,
            owner_id: None,
        })
    }

    pub fn get_live_descriptor(
        &self,
        conn: &Connection,
        kind: &str,
        owner_id: &str,
    ) -> Result<Option<ManifestDescriptor>, ManifestError> {
        assert_owner(kind, owner_id)?;
        let row: Option<(String, i64, i64, String)> = conn
            .prepare_cached(
                "SELECT l.manifest_id, m.format_version, m.item_count, m.content_hash \
                 FROM asset_manifest_live l \
                 JOIN asset_manifests m ON m.manifest_id = l.manifest_id \
                 WHERE l.owner_kind = ?1 AND l.owner_id = ?2",
            )
            .map_err(|e| ManifestError::Internal(format!("prepare live get: {e}")))?
            .query_row(params![kind, owner_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()
            .map_err(|e| ManifestError::Internal(format!("query live get: {e}")))?;

        let Some((manifest_id, version, count, sha256)) = row else {
            return Ok(None);
        };
        if version != MANIFEST_FORMAT_VERSION {
            return Err(ManifestError::Internal(format!(
                "Unsupported asset manifest version: {version}"
            )));
        }
        Ok(Some(ManifestDescriptor {
            id: manifest_id,
            version,
            count: count.max(0) as usize,
            sha256,
            owner_kind: None,
            owner_id: None,
        }))
    }

    pub fn verify_manifest(
        &self,
        conn: &Connection,
        manifest_id: &str,
    ) -> Result<VerifiedManifest, String> {
        let Some(row) = get_manifest_row(conn, manifest_id)? else {
            return Ok(VerifiedManifest {
                ok: false,
                owner_kind: String::new(),
                owner_id: String::new(),
                version: 0,
                count: 0,
                sha256: String::new(),
                error: Some("not-found".to_string()),
            });
        };
        match decode_and_validate_row(&row) {
            Ok((items, _)) => Ok(VerifiedManifest {
                ok: true,
                owner_kind: row.owner_kind,
                owner_id: row.owner_id,
                version: row.format_version,
                count: items.len(),
                sha256: row.content_hash,
                error: None,
            }),
            Err(e) => Ok(VerifiedManifest {
                ok: false,
                owner_kind: String::new(),
                owner_id: String::new(),
                version: 0,
                count: 0,
                sha256: String::new(),
                error: Some(e),
            }),
        }
    }

    pub fn record_migration_failure(&self, conn: &Connection, kind: &str, owner_id: &str, err: &str) {
        if assert_owner(kind, owner_id).is_err() {
            return;
        }
        let _ = conn.execute(
            "INSERT INTO asset_manifest_migration \
             (owner_kind, owner_id, manifest_id, source_hash, item_count, status, error, updated_at) \
             VALUES (?1, ?2, NULL, NULL, 0, 'failed', ?3, ?4) \
             ON CONFLICT(owner_kind, owner_id) DO UPDATE SET \
               manifest_id = NULL, source_hash = NULL, item_count = 0, \
               status = 'failed', error = excluded.error, updated_at = excluded.updated_at",
            params![kind, owner_id, err, now_ms()],
        );
    }

    pub fn stats(&self, conn: &Connection) -> Result<Value, String> {
        let (manifests, items, raw_bytes, stored_bytes): (i64, i64, i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(item_count), 0), \
                 COALESCE(SUM(raw_bytes), 0), COALESCE(SUM(LENGTH(payload)), 0) \
                 FROM asset_manifests",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .map_err(|e| format!("manifest stats: {e}"))?;
        let live: i64 = conn
            .query_row("SELECT COUNT(*) FROM asset_manifest_live", [], |r| r.get(0))
            .map_err(|e| format!("live manifest count: {e}"))?;
        Ok(serde_json::json!({
            "manifests": manifests,
            "liveManifests": live,
            "items": items,
            "rawBytes": raw_bytes,
            "storedBytes": stored_bytes,
            "cacheEntries": self.cache.len(),
            "cacheRawBytes": self.cache_bytes,
        }))
    }
}

pub struct VerifiedManifest {
    pub ok: bool,
    pub owner_kind: String,
    pub owner_id: String,
    pub version: i64,
    pub count: usize,
    pub sha256: String,
    pub error: Option<String>,
}

struct ManifestRow {
    manifest_id: String,
    owner_kind: String,
    owner_id: String,
    format_version: i64,
    item_count: i64,
    content_hash: String,
    raw_bytes: i64,
    payload: Vec<u8>,
}

fn get_manifest_row(conn: &Connection, manifest_id: &str) -> Result<Option<ManifestRow>, String> {
    conn.prepare_cached(
        "SELECT manifest_id, owner_kind, owner_id, format_version, item_count, \
         content_hash, raw_bytes, payload \
         FROM asset_manifests WHERE manifest_id = ?1",
    )
    .map_err(|e| format!("prepare manifest get: {e}"))?
    .query_row(params![manifest_id], |r| {
        Ok(ManifestRow {
            manifest_id: r.get(0)?,
            owner_kind: r.get(1)?,
            owner_id: r.get(2)?,
            format_version: r.get(3)?,
            item_count: r.get(4)?,
            content_hash: r.get(5)?,
            raw_bytes: r.get(6)?,
            payload: r.get(7)?,
        })
    })
    .optional()
    .map_err(|e| format!("query manifest get: {e}"))
}

fn assert_owner(kind: &str, owner_id: &str) -> Result<(), ManifestError> {
    if !OWNER_KINDS.contains(&kind) {
        return Err(ManifestError::Validation(format!(
            "Unsupported asset manifest owner kind: {kind}"
        )));
    }
    if owner_id.is_empty() {
        return Err(ManifestError::Validation(
            "Asset manifest owner id is required".to_string(),
        ));
    }
    Ok(())
}

fn assert_items(items: &[Vec<String>]) -> Result<(), ManifestError> {
    for (i, item) in items.iter().enumerate() {
        if item.len() < 2 || item.len() > 3 {
            return Err(ManifestError::Validation(format!(
                "Invalid asset tuple at index {i}"
            )));
        }
    }
    Ok(())
}

fn parse_json_items(val: &Value) -> Result<Vec<Vec<String>>, ManifestError> {
    let Some(arr) = val.as_array() else {
        return Err(ManifestError::Validation(
            "Asset manifest items must be an array".to_string(),
        ));
    };
    let mut items = Vec::with_capacity(arr.len());
    for (i, entry) in arr.iter().enumerate() {
        let Some(tuple) = entry.as_array() else {
            return Err(ManifestError::Validation(format!(
                "Invalid asset tuple at index {i}"
            )));
        };
        if tuple.len() < 2 || tuple.len() > 3 {
            return Err(ManifestError::Validation(format!(
                "Invalid asset tuple at index {i}"
            )));
        }
        let s0 = tuple[0]
            .as_str()
            .ok_or_else(|| ManifestError::Validation(format!("Invalid asset tuple strings at index {i}")))?
            .to_string();
        let s1 = tuple[1]
            .as_str()
            .ok_or_else(|| ManifestError::Validation(format!("Invalid asset tuple strings at index {i}")))?
            .to_string();
        let mut row = vec![s0, s1];
        if tuple.len() == 3 && !tuple[2].is_null() {
            let s2 = tuple[2]
                .as_str()
                .ok_or_else(|| ManifestError::Validation(format!("Invalid asset tuple extension at index {i}")))?
                .to_string();
            row.push(s2);
        } else if tuple.len() == 3 {
            // Preserve null? JSON tuple [name, path] vs [name, path, ext]. Node checks `typeof item[2] !== 'string'` when `!= null`.
        }
        items.push(row);
    }
    Ok(items)
}

fn encode_items(items: &[Vec<String>]) -> Result<(Vec<u8>, Vec<u8>, String), String> {
    let raw = serde_json::to_vec(items).map_err(|e| format!("encode manifest items json: {e}"))?;
    let hash = hex::encode(Sha256::digest(&raw));
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::new(3));
    encoder
        .write_all(&raw)
        .map_err(|e| format!("deflate write manifest: {e}"))?;
    let payload = encoder
        .finish()
        .map_err(|e| format!("deflate finish manifest: {e}"))?;
    Ok((raw, payload, hash))
}

fn decode_items(payload: &[u8], expected_hash: Option<&str>) -> Result<(Vec<Vec<String>>, usize), String> {
    let mut decoder = DeflateDecoder::new(payload);
    let mut raw = Vec::new();
    decoder
        .read_to_end(&mut raw)
        .map_err(|e| format!("inflate manifest payload: {e}"))?;
    let hash = hex::encode(Sha256::digest(&raw));
    if let Some(exp) = expected_hash {
        if hash != exp {
            return Err(format!(
                "Asset manifest checksum mismatch: expected {exp}, got {hash}"
            ));
        }
    }
    let items: Vec<Vec<String>> =
        serde_json::from_slice(&raw).map_err(|e| format!("parse manifest json: {e}"))?;
    Ok((items, raw.len()))
}

fn decode_and_validate_row(row: &ManifestRow) -> Result<(Vec<Vec<String>>, usize), String> {
    if row.format_version != MANIFEST_FORMAT_VERSION {
        return Err(format!(
            "Unsupported asset manifest version: {}",
            row.format_version
        ));
    }
    let expected_id = manifest_id_for(&row.owner_kind, &row.owner_id, &row.content_hash);
    if row.manifest_id != expected_id {
        return Err(format!(
            "Asset manifest identity mismatch: {}",
            row.manifest_id
        ));
    }
    let (items, raw_bytes) = decode_items(&row.payload, Some(&row.content_hash))?;
    if items.len() as i64 != row.item_count || raw_bytes as i64 != row.raw_bytes {
        return Err(format!(
            "Asset manifest metadata mismatch: {}",
            row.manifest_id
        ));
    }
    Ok((items, raw_bytes))
}

pub fn manifest_id_for(kind: &str, owner_id: &str, content_hash: &str) -> String {
    let input = format!("{kind}\0{owner_id}\0{content_hash}");
    hex::encode(Sha256::digest(input.as_bytes()))
}

fn fallback_owner_id(prefix: &str, name: Option<&str>, index: usize) -> String {
    let input = format!("{}\0{}", name.unwrap_or(""), index);
    let digest = hex::encode(Sha256::digest(input.as_bytes()));
    format!("{prefix}-{}", &digest[..24])
}

pub fn module_owner_id(module: &Value, index: usize) -> String {
    if let Some(s) = module.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        return s.to_string();
    }
    if let Some(s) = module
        .get("namespace")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return s.to_string();
    }
    fallback_owner_id("module", module.get("name").and_then(|v| v.as_str()), index)
}

pub fn character_owner_id(character: &Value, index: usize) -> String {
    if let Some(s) = character
        .get("chaId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return s.to_string();
    }
    fallback_owner_id(
        "character",
        character.get("name").and_then(|v| v.as_str()),
        index,
    )
}

pub fn persona_owner_id(persona: &Value, index: usize) -> String {
    if let Some(s) = persona.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        return s.to_string();
    }
    if let Some(s) = persona
        .get("personaId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return s.to_string();
    }
    fallback_owner_id("persona", persona.get("name").and_then(|v| v.as_str()), index)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripActivateMode {
    True,
    Reconcile,
}

fn put_canonical(
    store: &mut AssetManifestStore,
    db: &mut KvDb,
    kind: &str,
    owner_id: &str,
    items: &[Vec<String>],
    mode: StripActivateMode,
) -> Result<ManifestDescriptor, ManifestError> {
    match mode {
        StripActivateMode::True => store.put_manifest(db, kind, owner_id, items, true),
        StripActivateMode::Reconcile => {
            let candidate = store.put_manifest(db, kind, owner_id, items, false)?;
            if let Some(live) = store.get_live_descriptor(db.conn(), kind, owner_id)? {
                if live.id == candidate.id {
                    return Ok(live);
                }
            }
            store.put_manifest(db, kind, owner_id, items, true)
        }
    }
}

fn unique_owner_id(seen: &mut HashSet<String>, base_id: String, index: usize) -> String {
    let mut candidate = base_id.clone();
    if seen.contains(&candidate) {
        candidate = format!("{base_id}#dup-{index}");
        let mut n = 1usize;
        while seen.contains(&candidate) {
            candidate = format!("{base_id}#dup-{index}-{n}");
            n += 1;
        }
    }
    seen.insert(candidate.clone());
    candidate
}

pub fn strip_asset_manifests(
    db_obj: &Value,
    store: &mut AssetManifestStore,
    db: &mut KvDb,
    mode: StripActivateMode,
) -> Result<Value, String> {
    let Some(obj) = db_obj.as_object() else {
        return Ok(db_obj.clone());
    };
    let mut out = obj.clone();

    if let Some(modules) = obj.get("modules").and_then(|v| v.as_array()) {
        let mut seen = HashSet::new();
        let mut next_modules = Vec::with_capacity(modules.len());
        for (idx, module) in modules.iter().enumerate() {
            let Some(m_obj) = module.as_object() else {
                next_modules.push(module.clone());
                continue;
            };
            let Some(assets_val) = m_obj.get("assets") else {
                next_modules.push(module.clone());
                continue;
            };
            let Some(assets_arr) = assets_val.as_array() else {
                next_modules.push(module.clone());
                continue;
            };
            if assets_arr.is_empty() {
                next_modules.push(module.clone());
                continue;
            }
            let owner_id = unique_owner_id(&mut seen, module_owner_id(module, idx), idx);
            let items = match parse_json_items(assets_val) {
                Ok(it) => it,
                Err(e) => {
                    store.record_migration_failure(db.conn(), "module", &owner_id, &e.to_string());
                    return Err(e.to_string());
                }
            };
            let mut desc = match put_canonical(store, db, "module", &owner_id, &items, mode) {
                Ok(d) => d,
                Err(e) => {
                    store.record_migration_failure(db.conn(), "module", &owner_id, &e.to_string());
                    return Err(e.to_string());
                }
            };
            desc.owner_kind = Some("module".to_string());
            desc.owner_id = Some(owner_id);
            let mut next_m = m_obj.clone();
            next_m.shift_remove("assets");
            next_m.insert("assetManifest".to_string(), desc.to_json());
            next_modules.push(Value::Object(next_m));
        }
        out.insert("modules".to_string(), Value::Array(next_modules));
    }

    if let Some(characters) = obj.get("characters").and_then(|v| v.as_array()) {
        let mut seen = HashSet::new();
        let mut next_chars = Vec::with_capacity(characters.len());
        for (idx, ch) in characters.iter().enumerate() {
            let Some(c_obj) = ch.as_object() else {
                next_chars.push(ch.clone());
                continue;
            };
            let Some(assets_val) = c_obj.get("additionalAssets") else {
                next_chars.push(ch.clone());
                continue;
            };
            let Some(assets_arr) = assets_val.as_array() else {
                next_chars.push(ch.clone());
                continue;
            };
            if assets_arr.is_empty() {
                next_chars.push(ch.clone());
                continue;
            }
            let owner_id = unique_owner_id(&mut seen, character_owner_id(ch, idx), idx);
            let items = match parse_json_items(assets_val) {
                Ok(it) => it,
                Err(e) => {
                    store.record_migration_failure(db.conn(), "character", &owner_id, &e.to_string());
                    return Err(e.to_string());
                }
            };
            let mut desc = match put_canonical(store, db, "character", &owner_id, &items, mode) {
                Ok(d) => d,
                Err(e) => {
                    store.record_migration_failure(db.conn(), "character", &owner_id, &e.to_string());
                    return Err(e.to_string());
                }
            };
            desc.owner_kind = Some("character".to_string());
            desc.owner_id = Some(owner_id);
            let mut next_c = c_obj.clone();
            next_c.shift_remove("additionalAssets");
            next_c.insert("additionalAssetManifest".to_string(), desc.to_json());
            next_chars.push(Value::Object(next_c));
        }
        out.insert("characters".to_string(), Value::Array(next_chars));
    }

    if let Some(personas) = obj.get("personas").and_then(|v| v.as_array()) {
        let mut seen = HashSet::new();
        let mut next_personas = Vec::with_capacity(personas.len());
        for (idx, persona) in personas.iter().enumerate() {
            let Some(p_obj) = persona.as_object() else {
                next_personas.push(persona.clone());
                continue;
            };
            let Some(embedded_val) = p_obj.get("embeddedModule") else {
                next_personas.push(persona.clone());
                continue;
            };
            let Some(e_obj) = embedded_val.as_object() else {
                next_personas.push(persona.clone());
                continue;
            };
            let Some(assets_val) = e_obj.get("assets") else {
                next_personas.push(persona.clone());
                continue;
            };
            let Some(assets_arr) = assets_val.as_array() else {
                next_personas.push(persona.clone());
                continue;
            };
            if assets_arr.is_empty() {
                next_personas.push(persona.clone());
                continue;
            }
            let owner_id = unique_owner_id(&mut seen, persona_owner_id(persona, idx), idx);
            let items = match parse_json_items(assets_val) {
                Ok(it) => it,
                Err(e) => {
                    store.record_migration_failure(
                        db.conn(),
                        "persona-module",
                        &owner_id,
                        &e.to_string(),
                    );
                    return Err(e.to_string());
                }
            };
            let mut desc = match put_canonical(store, db, "persona-module", &owner_id, &items, mode) {
                Ok(d) => d,
                Err(e) => {
                    store.record_migration_failure(
                        db.conn(),
                        "persona-module",
                        &owner_id,
                        &e.to_string(),
                    );
                    return Err(e.to_string());
                }
            };
            desc.owner_kind = Some("persona-module".to_string());
            desc.owner_id = Some(owner_id);
            let mut next_e = e_obj.clone();
            next_e.shift_remove("assets");
            next_e.insert("assetManifest".to_string(), desc.to_json());
            let mut next_p = p_obj.clone();
            next_p.insert("embeddedModule".to_string(), Value::Object(next_e));
            next_personas.push(Value::Object(next_p));
        }
        out.insert("personas".to_string(), Value::Array(next_personas));
    }

    Ok(Value::Object(out))
}

fn load_descriptor_items(
    store: &mut AssetManifestStore,
    conn: &Connection,
    descriptor: &Value,
) -> Result<Vec<Vec<String>>, String> {
    let id = descriptor
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Asset manifest descriptor is missing an id".to_string())?;
    let verified = store.verify_manifest(conn, id)?;
    if !verified.ok {
        return Err(format!("Asset manifest is unavailable or corrupt: {id}"));
    }
    if let Some(ver) = descriptor.get("version").and_then(|v| v.as_i64()) {
        if ver != verified.version {
            return Err(format!("Asset manifest version mismatch: {id}"));
        }
    }
    if let Some(cnt) = descriptor.get("count").and_then(|v| v.as_u64()) {
        if cnt as usize != verified.count {
            return Err(format!("Asset manifest count mismatch: {id}"));
        }
    }
    if let Some(sha) = descriptor.get("sha256").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        if sha != verified.sha256 {
            return Err(format!("Asset manifest hash mismatch: {id}"));
        }
    }
    if let Some(ok) = descriptor
        .get("ownerKind")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        if ok != verified.owner_kind {
            return Err(format!("Asset manifest owner kind mismatch: {id}"));
        }
    }
    if let Some(oi) = descriptor
        .get("ownerId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        if oi != verified.owner_id {
            return Err(format!("Asset manifest owner id mismatch: {id}"));
        }
    }
    store
        .load_items(conn, id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Asset manifest missing on load: {id}"))
}

fn items_to_json(items: Vec<Vec<String>>) -> Value {
    Value::Array(
        items
            .into_iter()
            .map(|row| Value::Array(row.into_iter().map(Value::String).collect()))
            .collect(),
    )
}

pub fn hydrate_asset_manifests(
    db_obj: &Value,
    store: &mut AssetManifestStore,
    conn: &Connection,
) -> Result<Value, String> {
    let Some(obj) = db_obj.as_object() else {
        return Ok(db_obj.clone());
    };
    let mut out = obj.clone();

    if let Some(modules) = obj.get("modules").and_then(|v| v.as_array()) {
        let mut next = Vec::with_capacity(modules.len());
        for m in modules {
            if let Some(m_obj) = m.as_object() {
                if let Some(desc) = m_obj.get("assetManifest").filter(|v| !v.is_null()) {
                    let items = load_descriptor_items(store, conn, desc)?;
                    let mut next_m = m_obj.clone();
                    next_m.shift_remove("assetManifest");
                    next_m.insert("assets".to_string(), items_to_json(items));
                    next.push(Value::Object(next_m));
                    continue;
                }
            }
            next.push(m.clone());
        }
        out.insert("modules".to_string(), Value::Array(next));
    }

    if let Some(characters) = obj.get("characters").and_then(|v| v.as_array()) {
        let mut next = Vec::with_capacity(characters.len());
        for c in characters {
            if let Some(c_obj) = c.as_object() {
                if let Some(desc) = c_obj.get("additionalAssetManifest").filter(|v| !v.is_null()) {
                    let items = load_descriptor_items(store, conn, desc)?;
                    let mut next_c = c_obj.clone();
                    next_c.shift_remove("additionalAssetManifest");
                    next_c.insert("additionalAssets".to_string(), items_to_json(items));
                    next.push(Value::Object(next_c));
                    continue;
                }
            }
            next.push(c.clone());
        }
        out.insert("characters".to_string(), Value::Array(next));
    }

    if let Some(personas) = obj.get("personas").and_then(|v| v.as_array()) {
        let mut next = Vec::with_capacity(personas.len());
        for p in personas {
            if let Some(p_obj) = p.as_object() {
                if let Some(e_obj) = p_obj.get("embeddedModule").and_then(|v| v.as_object()) {
                    if let Some(desc) = e_obj.get("assetManifest").filter(|v| !v.is_null()) {
                        let items = load_descriptor_items(store, conn, desc)?;
                        let mut next_e = e_obj.clone();
                        next_e.shift_remove("assetManifest");
                        next_e.insert("assets".to_string(), items_to_json(items));
                        let mut next_p = p_obj.clone();
                        next_p.insert("embeddedModule".to_string(), Value::Object(next_e));
                        next.push(Value::Object(next_p));
                        continue;
                    }
                }
            }
            next.push(p.clone());
        }
        out.insert("personas".to_string(), Value::Array(next));
    }

    Ok(Value::Object(out))
}

#[derive(Debug, Clone)]
pub struct AssetManifestLossOwner {
    pub kind: &'static str,
    pub owner_id: String,
    pub index: usize,
}

fn is_truthy_descriptor(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        _ => true,
    }
}

pub fn find_asset_manifest_loss_owners(
    prev_db: &Value,
    next_db: &Value,
) -> Vec<AssetManifestLossOwner> {
    let mut losses = Vec::new();

    if let (Some(prev), Some(next)) = (
        prev_db.get("modules").and_then(|v| v.as_array()),
        next_db.get("modules").and_then(|v| v.as_array()),
    ) {
        let prev_ids: HashSet<String> = prev
            .iter()
            .enumerate()
            .filter(|(_, o)| is_truthy_descriptor(o.get("assetManifest")))
            .map(|(i, o)| module_owner_id(o, i))
            .collect();
        if !prev_ids.is_empty() {
            for (i, o) in next.iter().enumerate() {
                if !o.is_object() {
                    continue;
                }
                let id = module_owner_id(o, i);
                if prev_ids.contains(&id)
                    && !is_truthy_descriptor(o.get("assetManifest"))
                    && !o.get("assets").map(|v| v.is_array()).unwrap_or(false)
                {
                    losses.push(AssetManifestLossOwner {
                        kind: "module",
                        owner_id: id,
                        index: i,
                    });
                }
            }
        }
    }

    if let (Some(prev), Some(next)) = (
        prev_db.get("characters").and_then(|v| v.as_array()),
        next_db.get("characters").and_then(|v| v.as_array()),
    ) {
        let prev_ids: HashSet<String> = prev
            .iter()
            .enumerate()
            .filter(|(_, o)| is_truthy_descriptor(o.get("additionalAssetManifest")))
            .map(|(i, o)| character_owner_id(o, i))
            .collect();
        if !prev_ids.is_empty() {
            for (i, o) in next.iter().enumerate() {
                if !o.is_object() {
                    continue;
                }
                let id = character_owner_id(o, i);
                if prev_ids.contains(&id)
                    && !is_truthy_descriptor(o.get("additionalAssetManifest"))
                    && !o
                        .get("additionalAssets")
                        .map(|v| v.is_array())
                        .unwrap_or(false)
                {
                    losses.push(AssetManifestLossOwner {
                        kind: "character",
                        owner_id: id,
                        index: i,
                    });
                }
            }
        }
    }

    if let (Some(prev), Some(next)) = (
        prev_db.get("personas").and_then(|v| v.as_array()),
        next_db.get("personas").and_then(|v| v.as_array()),
    ) {
        let prev_ids: HashSet<String> = prev
            .iter()
            .enumerate()
            .filter(|(_, o)| {
                is_truthy_descriptor(o.get("embeddedModule").and_then(|e| e.get("assetManifest")))
            })
            .map(|(i, o)| persona_owner_id(o, i))
            .collect();
        if !prev_ids.is_empty() {
            for (i, o) in next.iter().enumerate() {
                if !o.is_object() {
                    continue;
                }
                let id = persona_owner_id(o, i);
                let emb = o.get("embeddedModule");
                if prev_ids.contains(&id)
                    && !is_truthy_descriptor(emb.and_then(|e| e.get("assetManifest")))
                    && !emb
                        .and_then(|e| e.get("assets"))
                        .map(|v| v.is_array())
                        .unwrap_or(false)
                {
                    losses.push(AssetManifestLossOwner {
                        kind: "persona",
                        owner_id: id,
                        index: i,
                    });
                }
            }
        }
    }

    losses
}

pub fn trim_asset_name(mut s: &str) -> String {
    for ext in TRIMMED_EXTENSIONS {
        let suffix = format!(".{ext}");
        if s.ends_with(&suffix) {
            s = &s[..s.len() - suffix.len()];
        }
    }
    s.trim()
        .chars()
        .filter(|c| !matches!(c, '_' | '-' | '.' | ' '))
        .collect()
}

pub fn _unused_keep_warning_away() -> (&'static [&'static str], usize, usize) {
    let _ = Map::new();
    (TRIMMED_EXTENSIONS, DEFAULT_CACHE_BYTES, DEFAULT_FUZZY_DISTANCE)
}
