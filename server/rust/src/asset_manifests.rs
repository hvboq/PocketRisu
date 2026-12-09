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
    Conflict { message: String, current: Box<ManifestDescriptor> },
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

#[derive(Debug, Clone)]
pub struct StagedManifestOp {
    pub kind: String,
    pub owner_id: String,
    pub items: Vec<Vec<String>>,
    pub raw_bytes: usize,
    pub payload: Vec<u8>,
    pub hash: String,
    pub manifest_id: String,
    pub activate: bool,
}

#[derive(Debug, Clone)]
pub struct CommittedManifestCacheUpdate {
    pub manifest_id: String,
    pub items: Vec<Vec<String>>,
    pub raw_bytes: usize,
    pub stale_ids: Vec<String>,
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

    pub fn clear_cache(&mut self) {
        self.cache.clear();
        self.lru_order.clear();
        self.cache_bytes = 0;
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

    pub fn prepare_manifest(
        &self,
        conn: &Connection,
        kind: &str,
        owner_id: &str,
        items: &[Vec<String>],
        mode: StripActivateMode,
    ) -> Result<(ManifestDescriptor, Option<StagedManifestOp>), ManifestError> {
        assert_owner(kind, owner_id)?;
        assert_items(items)?;
        let (raw, payload, hash) = encode_items(items).map_err(ManifestError::Internal)?;
        let manifest_id = manifest_id_for(kind, owner_id, &hash);
        let descriptor = ManifestDescriptor {
            id: manifest_id.clone(),
            version: MANIFEST_FORMAT_VERSION,
            count: items.len(),
            sha256: hash.clone(),
            owner_kind: None,
            owner_id: None,
        };
        if mode == StripActivateMode::Reconcile {
            if let Some(live) = self.get_live_descriptor(conn, kind, owner_id)? {
                if live.id == manifest_id {
                    if let Ok(Some(stored)) = get_manifest_row(conn, &manifest_id) {
                        if decode_and_validate_row(&stored).is_ok()
                            && stored.owner_kind == kind
                            && stored.owner_id == owner_id
                            && stored.content_hash == hash
                        {
                            return Ok((live, None));
                        }
                    }
                }
            }
        }
        Ok((
            descriptor,
            Some(StagedManifestOp {
                kind: kind.to_string(),
                owner_id: owner_id.to_string(),
                items: items.to_vec(),
                raw_bytes: raw.len(),
                payload,
                hash,
                manifest_id,
                activate: true,
            }),
        ))
    }

    pub fn apply_staged_ops_in_tx(
        tx_db: &KvDb,
        ops: &[StagedManifestOp],
    ) -> Result<Vec<CommittedManifestCacheUpdate>, String> {
        if ops.is_empty() {
            return Ok(Vec::new());
        }
        let now = now_ms();
        let conn = tx_db.conn();
        let mut updates = Vec::with_capacity(ops.len());
        for op in ops {
            conn.execute(
                "INSERT OR IGNORE INTO asset_manifests \
                 (manifest_id, owner_kind, owner_id, format_version, item_count, \
                  content_hash, raw_bytes, payload, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    op.manifest_id,
                    op.kind,
                    op.owner_id,
                    MANIFEST_FORMAT_VERSION,
                    op.items.len() as i64,
                    op.hash,
                    op.raw_bytes as i64,
                    op.payload,
                    now
                ],
            )
            .map_err(|e| format!("insert asset_manifests: {e}"))?;

            let stored = get_manifest_row(conn, &op.manifest_id)?
                .ok_or_else(|| "Asset manifest row is missing".to_string())?;
            let (decoded_items, raw_bytes) = decode_and_validate_row(&stored)?;
            if stored.owner_kind != op.kind
                || stored.owner_id != op.owner_id
                || stored.content_hash != op.hash
            {
                return Err(format!("Asset manifest owner mismatch: {}", op.manifest_id));
            }

            let mut stale = Vec::new();
            if op.activate {
                conn.execute(
                    "INSERT INTO asset_manifest_live(owner_kind, owner_id, manifest_id, updated_at) \
                     VALUES (?1, ?2, ?3, ?4) \
                     ON CONFLICT(owner_kind, owner_id) DO UPDATE SET \
                       manifest_id = excluded.manifest_id, \
                       updated_at = excluded.updated_at",
                    params![op.kind, op.owner_id, op.manifest_id, now],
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
                        params![op.kind, op.owner_id, op.manifest_id],
                        |r| r.get::<_, String>(0),
                    )
                    .map_err(|e| format!("query stale list: {e}"))?;
                for r in rows {
                    stale.push(r.map_err(|e| format!("collect stale: {e}"))?);
                }
                conn.execute(
                    "DELETE FROM asset_manifests \
                     WHERE owner_kind = ?1 AND owner_id = ?2 AND manifest_id != ?3",
                    params![op.kind, op.owner_id, op.manifest_id],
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
                    op.kind,
                    op.owner_id,
                    op.manifest_id,
                    op.hash,
                    op.items.len() as i64,
                    now
                ],
            )
            .map_err(|e| format!("upsert asset_manifest_migration: {e}"))?;

            updates.push(CommittedManifestCacheUpdate {
                manifest_id: op.manifest_id.clone(),
                items: decoded_items,
                raw_bytes,
                stale_ids: stale,
            });
        }
        Ok(updates)
    }

    pub fn commit_staged_cache_updates(&mut self, updates: Vec<CommittedManifestCacheUpdate>) {
        for upd in updates {
            for s in upd.stale_ids {
                self.cache_evict(&s);
            }
            self.cache_put(&upd.manifest_id, upd.items, upd.raw_bytes);
        }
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

    pub fn list_migration_state(&self, conn: &Connection) -> Result<Vec<Value>, String> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT owner_kind, owner_id, manifest_id, source_hash, item_count, \
                 status, error, updated_at \
                 FROM asset_manifest_migration ORDER BY owner_kind, owner_id",
            )
            .map_err(|e| format!("prepare migration list: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(serde_json::json!({
                    "owner_kind": r.get::<_, String>(0)?,
                    "owner_id": r.get::<_, String>(1)?,
                    "manifest_id": r.get::<_, Option<String>>(2)?,
                    "source_hash": r.get::<_, Option<String>>(3)?,
                    "item_count": r.get::<_, i64>(4)?,
                    "status": r.get::<_, String>(5)?,
                    "error": r.get::<_, Option<String>>(6)?,
                    "updated_at": r.get::<_, i64>(7)?,
                }))
            })
            .map_err(|e| format!("query migration list: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("collect migration list: {e}"))
    }

    pub fn get_page(
        &mut self,
        conn: &Connection,
        manifest_id: &str,
        offset: Option<i64>,
        limit: Option<i64>,
        search: Option<&str>,
    ) -> Result<Option<Value>, ManifestError> {
        let Some(items) = self.load_items(conn, manifest_id)? else {
            return Ok(None);
        };
        let safe_offset = offset.unwrap_or(0).max(0) as usize;
        let raw_limit = limit.unwrap_or(100);
        let nonzero_limit = if raw_limit == 0 { 100 } else { raw_limit };
        let safe_limit = nonzero_limit.clamp(1, 500) as usize;
        let query = search.unwrap_or("").to_lowercase();
        let filtered: Vec<Vec<String>> = if query.is_empty() {
            items
        } else {
            items
                .into_iter()
                .filter(|item| item[0].to_lowercase().contains(&query))
                .collect()
        };
        let total = filtered.len();
        let start = safe_offset.min(total);
        let end = safe_offset.saturating_add(safe_limit).min(total);
        Ok(Some(serde_json::json!({
            "total": total,
            "offset": safe_offset,
            "limit": safe_limit,
            "items": filtered[start..end],
        })))
    }

    pub fn resolve_names(
        &mut self,
        conn: &Connection,
        owners: &[Value],
        names: &[String],
        max_distance: Option<usize>,
    ) -> Result<(Map<String, Value>, Vec<String>), ManifestError> {
        let mut wanted: Vec<String> = Vec::new();
        let mut wanted_set: HashSet<String> = HashSet::new();
        for n in names {
            let lower = n.to_lowercase();
            if wanted_set.insert(lower.clone()) {
                wanted.push(lower);
            }
        }
        let mut resolved = Map::new();
        if wanted_set.is_empty() {
            return Ok((resolved, Vec::new()));
        }

        struct LoadedOwner {
            items: Vec<Vec<String>>,
            fuzzy: bool,
        }
        let mut loaded_owners: Vec<LoadedOwner> = Vec::new();

        for owner in owners {
            let Some(o_obj) = owner.as_object() else {
                continue;
            };
            let manifest_id = o_obj
                .get("manifestId")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let kind = o_obj
                .get("kind")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let owner_id = o_obj
                .get("ownerId")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());

            let descriptor_id = if let Some(mid) = manifest_id {
                Some(mid.to_string())
            } else if let (Some(k), Some(oi)) = (kind, owner_id) {
                self.get_live_descriptor(conn, k, oi)?.map(|d| d.id)
            } else {
                None
            };
            let Some(mut desc_id) = descriptor_id else {
                continue;
            };

            let mut items = self.load_items(conn, &desc_id)?;
            if items.is_none() {
                if let (Some(k), Some(oi)) = (kind, owner_id) {
                    if let Some(live) = self.get_live_descriptor(conn, k, oi)? {
                        desc_id = live.id;
                        items = self.load_items(conn, &desc_id)?;
                    }
                }
            }
            let Some(items) = items else {
                continue;
            };
            let fuzzy_allowed = o_obj.get("fuzzy").and_then(|v| v.as_bool()) != Some(false);
            for item in &items {
                let key = item[0].to_lowercase();
                if wanted_set.contains(&key) && !resolved.contains_key(&key) {
                    resolved.insert(key, Value::String(item[1].clone()));
                }
            }
            loaded_owners.push(LoadedOwner {
                items,
                fuzzy: fuzzy_allowed,
            });
            if resolved.len() >= wanted_set.len() {
                break;
            }
        }

        let distance_ceiling = max_distance.unwrap_or(DEFAULT_FUZZY_DISTANCE);
        let mut fuzzy_out = Vec::new();
        for name in wanted {
            if resolved.contains_key(&name) {
                continue;
            }
            let trimmed_name = trim_asset_name(&name);
            let trimmed_utf16_len = trimmed_name.encode_utf16().count();
            let mut best_distance = usize::MAX;
            let mut best_path = String::new();
            for loaded in &loaded_owners {
                if !loaded.fuzzy {
                    continue;
                }
                for item in &loaded.items {
                    let candidate = trim_asset_name(&item[0].to_lowercase());
                    let cand_utf16_len = candidate.encode_utf16().count();
                    if cand_utf16_len.abs_diff(trimmed_utf16_len) > distance_ceiling {
                        continue;
                    }
                    let distance = string_distance(&trimmed_name, &candidate);
                    if distance < best_distance {
                        best_distance = distance;
                        best_path = item[1].clone();
                    }
                }
            }
            if !best_path.is_empty() && best_distance <= distance_ceiling {
                resolved.insert(name.clone(), Value::String(best_path));
                fuzzy_out.push(name);
            }
        }

        Ok((resolved, fuzzy_out))
    }

    pub fn apply_operations(
        &mut self,
        db: &mut KvDb,
        kind: &str,
        owner_id: &str,
        expected_manifest_id: Option<&str>,
        operations: &[Value],
    ) -> Result<ManifestDescriptor, ManifestError> {
        assert_owner(kind, owner_id)?;
        if operations.is_empty() || operations.len() > 1000 {
            return Err(ManifestError::Validation(
                "Asset manifest operations must contain 1-1000 entries".to_string(),
            ));
        }
        let current = self
            .get_live_descriptor(db.conn(), kind, owner_id)?
            .ok_or_else(|| {
                ManifestError::Validation(format!(
                    "Asset manifest owner not found: {kind}/{owner_id}"
                ))
            })?;
        if let Some(exp) = expected_manifest_id.filter(|s| !s.is_empty()) {
            if exp != current.id {
                return Err(ManifestError::Conflict {
                    message: "Asset manifest revision conflict".to_string(),
                    current: Box::new(current),
                });
            }
        }
        let mut next = self
            .load_items(db.conn(), &current.id)?
            .ok_or_else(|| {
                ManifestError::Validation(format!("Asset manifest missing: {}", current.id))
            })?;

        for operation in operations {
            let op_type = operation.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if op_type == "append" {
                let item_val = operation
                    .get("item")
                    .ok_or_else(|| ManifestError::Validation("Invalid asset tuple at index 0".to_string()))?;
                let item = parse_single_json_item(item_val)?;
                next.push(item);
                continue;
            }

            let raw_idx = operation.get("index");
            let idx_i64 = parse_js_trunc_index(raw_idx).ok_or_else(|| {
                ManifestError::Validation(format!(
                    "Invalid asset manifest operation index: {}",
                    raw_idx.map(|v| v.to_string()).unwrap_or_else(|| "undefined".to_string())
                ))
            })?;
            let max_allowed = next.len() + usize::from(op_type == "insert");
            if idx_i64 < 0 || (idx_i64 as usize) >= max_allowed {
                return Err(ManifestError::Validation(format!(
                    "Invalid asset manifest operation index: {idx_i64}"
                )));
            }
            let index = idx_i64 as usize;

            match op_type {
                "insert" => {
                    let item_val = operation.get("item").ok_or_else(|| {
                        ManifestError::Validation("Invalid asset tuple at index 0".to_string())
                    })?;
                    let item = parse_single_json_item(item_val)?;
                    next.insert(index, item);
                }
                "remove" => {
                    if index >= next.len() {
                        return Err(ManifestError::Validation(format!(
                            "Invalid remove index: {index}"
                        )));
                    }
                    next.remove(index);
                }
                "rename" => {
                    let Some(new_name) = operation.get("name").and_then(|v| v.as_str()) else {
                        return Err(ManifestError::Validation(format!(
                            "Invalid rename operation at index: {index}"
                        )));
                    };
                    if index >= next.len() {
                        return Err(ManifestError::Validation(format!(
                            "Invalid rename operation at index: {index}"
                        )));
                    }
                    next[index][0] = new_name.to_string();
                }
                "replace" => {
                    if index >= next.len() {
                        return Err(ManifestError::Validation(format!(
                            "Invalid replace index: {index}"
                        )));
                    }
                    let item_val = operation.get("item").ok_or_else(|| {
                        ManifestError::Validation("Invalid asset tuple at index 0".to_string())
                    })?;
                    let item = parse_single_json_item(item_val)?;
                    next[index] = item;
                }
                other => {
                    return Err(ManifestError::Validation(format!(
                        "Unsupported asset manifest operation: {other}"
                    )));
                }
            }
        }

        self.put_manifest(db, kind, owner_id, &next, true)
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

fn parse_js_trunc_index(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else {
                let f = n.as_f64()?;
                if f.is_finite() {
                    Some(f.trunc() as i64)
                } else {
                    None
                }
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Some(0)
            } else if let Ok(f) = trimmed.parse::<f64>() {
                if f.is_finite() {
                    Some(f.trunc() as i64)
                } else {
                    None
                }
            } else {
                None
            }
        }
        Value::Bool(b) => Some(i64::from(*b)),
        _ => None,
    }
}

fn parse_single_json_item(entry: &Value) -> Result<Vec<String>, ManifestError> {
    let parsed = parse_json_items(&Value::Array(vec![entry.clone()]))?;
    Ok(parsed.into_iter().next().unwrap_or_default())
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

pub fn strip_asset_manifests_staged(
    db_obj: &Value,
    store: &AssetManifestStore,
    db: &KvDb,
    mode: StripActivateMode,
) -> Result<(Value, Vec<StagedManifestOp>), String> {
    let Some(obj) = db_obj.as_object() else {
        return Ok((db_obj.clone(), Vec::new()));
    };
    let mut out = obj.clone();
    let mut staged_ops = Vec::new();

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
            let (mut desc, pending_op) = match store.prepare_manifest(db.conn(), "module", &owner_id, &items, mode) {
                Ok(res) => res,
                Err(e) => {
                    store.record_migration_failure(db.conn(), "module", &owner_id, &e.to_string());
                    return Err(e.to_string());
                }
            };
            if let Some(op) = pending_op {
                staged_ops.push(op);
            }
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
            let (mut desc, pending_op) = match store.prepare_manifest(db.conn(), "character", &owner_id, &items, mode) {
                Ok(res) => res,
                Err(e) => {
                    store.record_migration_failure(db.conn(), "character", &owner_id, &e.to_string());
                    return Err(e.to_string());
                }
            };
            if let Some(op) = pending_op {
                staged_ops.push(op);
            }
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
            let (mut desc, pending_op) = match store.prepare_manifest(db.conn(), "persona-module", &owner_id, &items, mode) {
                Ok(res) => res,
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
            if let Some(op) = pending_op {
                staged_ops.push(op);
            }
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

    Ok((Value::Object(out), staged_ops))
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
    mut db_obj: Value,
    store: &mut AssetManifestStore,
    conn: &Connection,
) -> Result<Value, String> {
    let mut hydrate = |owner: &mut Map<String, Value>, descriptor: &str, inline: &str| {
        if let Some(desc) = owner.get(descriptor).filter(|v| !v.is_null()) {
            let items = load_descriptor_items(store, conn, desc)?;
            owner.shift_remove(descriptor);
            owner.insert(inline.to_owned(), items_to_json(items));
        }
        Ok::<_, String>(())
    };

    if let Some(modules) = db_obj.get_mut("modules").and_then(Value::as_array_mut) {
        for module in modules.iter_mut().filter_map(Value::as_object_mut) {
            hydrate(module, "assetManifest", "assets")?;
        }
    }

    if let Some(characters) = db_obj.get_mut("characters").and_then(Value::as_array_mut) {
        for character in characters.iter_mut().filter_map(Value::as_object_mut) {
            hydrate(character, "additionalAssetManifest", "additionalAssets")?;
        }
    }

    if let Some(personas) = db_obj.get_mut("personas").and_then(Value::as_array_mut) {
        for module in personas.iter_mut().filter_map(|persona| {
            persona
                .get_mut("embeddedModule")
                .and_then(Value::as_object_mut)
        }) {
            hydrate(module, "assetManifest", "assets")?;
        }
    }

    Ok(db_obj)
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

pub fn asset_manifest_summary(db_obj: &Value) -> Value {
    let mut descriptors = Vec::new();
    let mut items_total: u64 = 0;

    if let Some(modules) = db_obj.get("modules").and_then(|v| v.as_array()) {
        for m in modules {
            if let Some(d) = m.get("assetManifest").filter(|v| v.is_object()) {
                items_total += d.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
                descriptors.push(d.clone());
            }
        }
    }
    if let Some(characters) = db_obj.get("characters").and_then(|v| v.as_array()) {
        for c in characters {
            if let Some(d) = c.get("additionalAssetManifest").filter(|v| v.is_object()) {
                items_total += d.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
                descriptors.push(d.clone());
            }
        }
    }
    if let Some(personas) = db_obj.get("personas").and_then(|v| v.as_array()) {
        for p in personas {
            if let Some(d) = p
                .get("embeddedModule")
                .and_then(|e| e.get("assetManifest"))
                .filter(|v| v.is_object())
            {
                items_total += d.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
                descriptors.push(d.clone());
            }
        }
    }

    serde_json::json!({
        "manifests": descriptors.len(),
        "items": items_total,
        "descriptors": descriptors,
    })
}

#[derive(Debug, Clone)]
pub struct ManifestOwnerLocation {
    pub collection_key: &'static str,
    pub index: usize,
    pub descriptor_key: &'static str,
    pub nested: bool,
}

pub fn locate_asset_manifest_owner(
    database: &Value,
    kind: &str,
    owner_id: &str,
) -> Option<ManifestOwnerLocation> {
    match kind {
        "module" => {
            let list = database.get("modules").and_then(|v| v.as_array())?;
            let index = list.iter().enumerate().position(|(i, owner)| {
                let id = owner
                    .get("assetManifest")
                    .and_then(|m| m.get("ownerId"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| module_owner_id(owner, i));
                id == owner_id
            })?;
            Some(ManifestOwnerLocation {
                collection_key: "modules",
                index,
                descriptor_key: "assetManifest",
                nested: false,
            })
        }
        "character" => {
            let list = database.get("characters").and_then(|v| v.as_array())?;
            let index = list.iter().enumerate().position(|(i, owner)| {
                let id = owner
                    .get("additionalAssetManifest")
                    .and_then(|m| m.get("ownerId"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| character_owner_id(owner, i));
                id == owner_id
            })?;
            Some(ManifestOwnerLocation {
                collection_key: "characters",
                index,
                descriptor_key: "additionalAssetManifest",
                nested: false,
            })
        }
        "persona-module" => {
            let list = database.get("personas").and_then(|v| v.as_array())?;
            let index = list.iter().enumerate().position(|(i, owner)| {
                let id = owner
                    .get("embeddedModule")
                    .and_then(|e| e.get("assetManifest"))
                    .and_then(|m| m.get("ownerId"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| persona_owner_id(owner, i));
                id == owner_id
            })?;
            Some(ManifestOwnerLocation {
                collection_key: "personas",
                index,
                descriptor_key: "assetManifest",
                nested: true,
            })
        }
        _ => None,
    }
}

pub fn replace_cached_asset_manifest_descriptor(
    database: &Value,
    kind: &str,
    owner_id: &str,
    descriptor: &Value,
) -> Result<(Value, &'static str), ManifestError> {
    let location = locate_asset_manifest_owner(database, kind, owner_id).ok_or_else(|| {
        ManifestError::Validation(format!(
            "Asset manifest owner not found in database cache: {kind}/{owner_id}"
        ))
    })?;
    let mut next_db = database.as_object().cloned().unwrap_or_default();
    let mut next_list = database
        .get(location.collection_key)
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut next_owner = next_list[location.index]
        .as_object()
        .cloned()
        .unwrap_or_default();

    if location.nested {
        let mut next_emb = next_owner
            .get("embeddedModule")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        next_emb.insert(location.descriptor_key.to_string(), descriptor.clone());
        next_owner.insert("embeddedModule".to_string(), Value::Object(next_emb));
    } else {
        next_owner.insert(location.descriptor_key.to_string(), descriptor.clone());
    }
    next_list[location.index] = Value::Object(next_owner);
    next_db.insert(location.collection_key.to_string(), Value::Array(next_list));
    Ok((Value::Object(next_db), location.collection_key))
}

pub fn trim_asset_name(mut s: &str) -> String {
    for ext in TRIMMED_EXTENSIONS {
        let suffix = format!(".{ext}");
        if s.ends_with(&suffix) {
            s = &s[..s.len() - suffix.len()];
        }
    }
    // Mirrors JS regex /[_ -.]/g where ` -.` is an ASCII character range (' '..='.').
    s.trim()
        .chars()
        .filter(|c| *c != '_' && !(' '..='.').contains(c))
        .collect()
}

pub fn string_distance(a: &str, b: &str) -> usize {
    if a == b {
        return 0;
    }
    let a_u16: Vec<u16> = a.encode_utf16().collect();
    let b_u16: Vec<u16> = b.encode_utf16().collect();
    if a_u16.is_empty() {
        return b_u16.len();
    }
    if b_u16.is_empty() {
        return a_u16.len();
    }
    let mut previous: Vec<usize> = (0..=b_u16.len()).collect();
    for (i, &ac) in a_u16.iter().enumerate() {
        let mut current = Vec::with_capacity(b_u16.len() + 1);
        current.push(i + 1);
        for (j, &bc) in b_u16.iter().enumerate() {
            let c = (current[j] + 1)
                .min(previous[j + 1] + 1)
                .min(previous[j] + usize::from(ac != bc));
            current.push(c);
        }
        previous = current;
    }
    previous[b_u16.len()]
}
