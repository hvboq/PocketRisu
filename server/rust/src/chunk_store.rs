use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

pub const CHUNK_MARKER: &[u8] = b"\x00RISUCHUNKED\x00";
pub const DEFAULT_THRESHOLD: usize = 16 * 1024 * 1024;

const MIN_SIZE: usize = 4096;
const MAX_SIZE: usize = 65536;
const MASK: u32 = 0x3fff;

const fn build_gear() -> [u32; 256] {
    let mut gear = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        gear[i] = ((i as u32) + 1).wrapping_mul(2_654_435_761);
        i += 1;
    }
    gear
}

const GEAR: [u32; 256] = build_gear();

#[derive(Debug, Clone)]
pub struct Chunk<'a> {
    pub hash: String,
    pub data: &'a [u8],
}

pub fn cdc_split(buf: &[u8]) -> Vec<Chunk<'_>> {
    let mut chunks = Vec::new();
    let len = buf.len();
    let mut start = 0usize;
    while start < len {
        let end = (start + MAX_SIZE).min(len);
        let mut cut = end;
        let mut h: u32 = 0;
        let scan_start = (start + MIN_SIZE).min(len);
        for (idx, &byte) in buf.iter().enumerate().take(end).skip(scan_start) {
            h = (h << 1).wrapping_add(GEAR[byte as usize]);
            if (h & MASK) == 0 {
                cut = idx + 1;
                break;
            }
        }
        let data = &buf[start..cut];
        let hash = hex::encode(Sha256::digest(data));
        chunks.push(Chunk { hash, data });
        start = cut;
    }
    chunks
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn init_schema(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS chunks (
            hash TEXT PRIMARY KEY,
            data BLOB NOT NULL
        );
        CREATE TABLE IF NOT EXISTS manifest_chunks (
            manifest_key TEXT NOT NULL,
            seq          INTEGER NOT NULL,
            hash         TEXT NOT NULL,
            PRIMARY KEY (manifest_key, seq)
        );
        CREATE INDEX IF NOT EXISTS idx_manifest_hash ON manifest_chunks(hash);
        ",
    )
}

pub fn threshold_from_env() -> usize {
    if let Ok(raw) = std::env::var("POCKETRISU_CHUNK_THRESHOLD") {
        if let Ok(n) = raw.trim().parse::<usize>() {
            return n;
        }
    }
    DEFAULT_THRESHOLD
}

pub fn put_value(
    conn: &Connection,
    threshold: usize,
    key: &str,
    value: &[u8],
) -> Result<(), String> {
    let now = now_ms();
    conn.execute("DELETE FROM manifest_chunks WHERE manifest_key = ?1", params![key])
        .map_err(|e| format!("chunk_store del manifest: {e}"))?;

    if value.len() <= threshold {
        conn.execute(
            "INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?1, ?2, ?3)",
            params![key, value, now],
        )
        .map_err(|e| format!("chunk_store kvSet raw: {e}"))?;
        return Ok(());
    }

    let chunks = cdc_split(value);
    {
        let mut ins_chunk = conn
            .prepare_cached("INSERT OR IGNORE INTO chunks (hash, data) VALUES (?1, ?2)")
            .map_err(|e| format!("prepare ins_chunk: {e}"))?;
        for c in &chunks {
            ins_chunk
                .execute(params![c.hash, c.data])
                .map_err(|e| format!("insert chunk: {e}"))?;
        }
    }
    {
        let mut ins_manifest = conn
            .prepare_cached(
                "INSERT INTO manifest_chunks (manifest_key, seq, hash) VALUES (?1, ?2, ?3)",
            )
            .map_err(|e| format!("prepare ins_manifest: {e}"))?;
        for (i, c) in chunks.iter().enumerate() {
            ins_manifest
                .execute(params![key, i as i64, c.hash])
                .map_err(|e| format!("insert manifest: {e}"))?;
        }
    }

    conn.execute(
        "INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?1, ?2, ?3)",
        params![key, CHUNK_MARKER, now],
    )
    .map_err(|e| format!("chunk_store kvSet marker: {e}"))?;

    Ok(())
}

pub fn get_value(conn: &Connection, key: &str) -> Result<Option<Vec<u8>>, String> {
    let raw: Option<Vec<u8>> = conn
        .prepare_cached("SELECT value FROM kv WHERE key = ?1")
        .map_err(|e| format!("prepare kvGet: {e}"))?
        .query_row(params![key], |row| row.get(0))
        .optional()
        .map_err(|e| format!("kvGet query: {e}"))?;

    let Some(val) = raw else {
        return Ok(None);
    };

    if val.as_slice() == CHUNK_MARKER {
        let mut out = Vec::with_capacity(manifest_size(conn, key)?.unwrap_or(0));
        let mut stmt = conn
            .prepare_cached(
                "SELECT m.hash, c.data FROM manifest_chunks m \
                 LEFT JOIN chunks c ON c.hash = m.hash \
                 WHERE m.manifest_key = ?1 ORDER BY m.seq",
            )
            .map_err(|e| format!("prepare manifest get: {e}"))?;
        let mut rows = stmt
            .query(params![key])
            .map_err(|e| format!("query manifest: {e}"))?;

        let mut has_chunks = false;
        while let Some(row) = rows.next().map_err(|e| format!("row manifest: {e}"))? {
            let hash = row
                .get_ref(0)
                .map_err(|e| format!("row manifest: {e}"))?
                .as_str()
                .map_err(|e| format!("row manifest: {e}"))?;
            let bytes = row
                .get_ref(1)
                .map_err(|e| format!("row manifest: {e}"))?
                .as_blob_or_null()
                .map_err(|e| format!("row manifest: {e}"))?
                .ok_or_else(|| format!("Missing chunk {hash} for key {key}"))?;
            out.extend_from_slice(bytes);
            has_chunks = true;
        }
        return Ok(Some(if has_chunks { out } else { val }));
    }

    Ok(Some(val))
}

fn manifest_size(conn: &Connection, key: &str) -> Result<Option<usize>, String> {
    let sum: Option<i64> = conn
        .prepare_cached(
            "SELECT SUM(LENGTH(c.data)) AS n FROM manifest_chunks m \
             JOIN chunks c ON c.hash = m.hash WHERE m.manifest_key = ?1",
        )
        .map_err(|e| format!("prepare selSize: {e}"))?
        .query_row(params![key], |row| row.get(0))
        .map_err(|e| format!("query selSize: {e}"))?;
    Ok(sum.map(|v| v.max(0) as usize))
}

pub fn size_value(conn: &Connection, key: &str) -> Result<Option<usize>, String> {
    let raw: Option<Vec<u8>> = conn
        .prepare_cached("SELECT value FROM kv WHERE key = ?1")
        .map_err(|e| format!("prepare sizeValue: {e}"))?
        .query_row(params![key], |row| row.get(0))
        .optional()
        .map_err(|e| format!("query sizeValue: {e}"))?;

    let Some(val) = raw else {
        return Ok(None);
    };
    if val.as_slice() == CHUNK_MARKER {
        Ok(Some(manifest_size(conn, key)?.unwrap_or(val.len())))
    } else {
        Ok(Some(val.len()))
    }
}

pub fn snapshot_cost(conn: &Connection, key: &str, base_key: &str) -> Result<usize, String> {
    let raw: Option<Vec<u8>> = conn
        .prepare_cached("SELECT value FROM kv WHERE key = ?1")
        .map_err(|e| format!("prepare snapshotCost: {e}"))?
        .query_row(params![key], |row| row.get(0))
        .optional()
        .map_err(|e| format!("query snapshotCost: {e}"))?;

    let Some(val) = raw else {
        return Ok(0);
    };
    if val.as_slice() != CHUNK_MARKER {
        return Ok(val.len());
    }
    let marginal: i64 = conn
        .prepare_cached(
            "SELECT COALESCE(SUM(LENGTH(c.data)), 0) AS n FROM chunks c \
             WHERE c.hash IN (SELECT hash FROM manifest_chunks WHERE manifest_key = ?1) \
             AND c.hash NOT IN (SELECT hash FROM manifest_chunks WHERE manifest_key = ?2)",
        )
        .map_err(|e| format!("prepare selMarginal: {e}"))?
        .query_row(params![key, base_key], |row| row.get(0))
        .map_err(|e| format!("query selMarginal: {e}"))?;
    Ok(marginal.max(0) as usize)
}

pub fn snapshot_value(conn: &Connection, src_key: &str, dst_key: &str) -> Result<(), String> {
    if src_key == dst_key {
        return Ok(());
    }
    let raw: Option<Vec<u8>> = conn
        .prepare_cached("SELECT value FROM kv WHERE key = ?1")
        .map_err(|e| format!("prepare snapshotValue: {e}"))?
        .query_row(params![src_key], |row| row.get(0))
        .optional()
        .map_err(|e| format!("query snapshotValue: {e}"))?;

    let Some(val) = raw else {
        return Ok(());
    };
    conn.execute("DELETE FROM manifest_chunks WHERE manifest_key = ?1", params![dst_key])
        .map_err(|e| format!("del dst manifest: {e}"))?;
    let now = now_ms();
    if val.as_slice() == CHUNK_MARKER {
        conn.execute(
            "INSERT INTO manifest_chunks (manifest_key, seq, hash) \
             SELECT ?1, seq, hash FROM manifest_chunks WHERE manifest_key = ?2",
            params![dst_key, src_key],
        )
        .map_err(|e| format!("copy manifest: {e}"))?;
        conn.execute(
            "INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?1, ?2, ?3)",
            params![dst_key, CHUNK_MARKER, now],
        )
        .map_err(|e| format!("set dst marker: {e}"))?;
    } else {
        conn.execute(
            "INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?1, ?2, ?3)",
            params![dst_key, val, now],
        )
        .map_err(|e| format!("set dst raw: {e}"))?;
    }
    Ok(())
}

pub fn drop_value(conn: &Connection, key: &str) -> Result<(), String> {
    conn.execute("DELETE FROM manifest_chunks WHERE manifest_key = ?1", params![key])
        .map_err(|e| format!("drop manifest: {e}"))?;
    conn.execute("DELETE FROM kv WHERE key = ?1", params![key])
        .map_err(|e| format!("drop kv: {e}"))?;
    Ok(())
}

pub fn gc(conn: &Connection) -> Result<usize, String> {
    conn.execute(
        "DELETE FROM manifest_chunks WHERE NOT EXISTS (\
            SELECT 1 FROM kv WHERE kv.key = manifest_chunks.manifest_key AND kv.value = ?1)",
        params![CHUNK_MARKER],
    )
    .map_err(|e| format!("gc stale manifests: {e}"))?;
    let changes = conn
        .execute(
            "DELETE FROM chunks WHERE hash NOT IN (SELECT hash FROM manifest_chunks)",
            [],
        )
        .map_err(|e| format!("gc sweep chunks: {e}"))?;
    Ok(changes)
}

pub fn reclaimable_bytes(conn: &Connection) -> Result<usize, String> {
    let b: i64 = conn
        .prepare_cached(
            "SELECT COALESCE(SUM(LENGTH(data)), 0) AS b FROM chunks WHERE hash NOT IN \
             (SELECT hash FROM manifest_chunks mc \
              WHERE EXISTS (SELECT 1 FROM kv WHERE kv.key = mc.manifest_key AND kv.value = ?1))",
        )
        .map_err(|e| format!("prepare reclaimable: {e}"))?
        .query_row(params![CHUNK_MARKER], |row| row.get(0))
        .map_err(|e| format!("query reclaimable: {e}"))?;
    Ok(b.max(0) as usize)
}

pub fn is_chunked_key(conn: &Connection, key: &str) -> Result<bool, String> {
    let raw: Option<Vec<u8>> = conn
        .prepare_cached("SELECT value FROM kv WHERE key = ?1")
        .map_err(|e| format!("prepare isChunkedKey: {e}"))?
        .query_row(params![key], |row| row.get(0))
        .optional()
        .map_err(|e| format!("query isChunkedKey: {e}"))?;
    Ok(raw.as_deref() == Some(CHUNK_MARKER))
}
