use std::fs;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};

use crate::chunk_store::{self, now_ms};

pub const DB_BLOB_KEY: &str = "database/database.bin";
pub const ARCHIVE_CHUNKED_PREFIX: &str = "archive/";

#[derive(Debug, Clone)]
pub struct KvEntrySize {
    pub key: String,
    pub size: usize,
}

#[derive(Debug, Clone)]
pub struct SqliteStats {
    pub page_size: i64,
    pub page_count: i64,
    pub freelist_count: i64,
    pub reclaimable: i64,
    pub journal_mode: String,
    pub auto_vacuum: i64,
    pub chunk_count: i64,
    pub chunk_bytes: i64,
    pub kv_rows: i64,
    pub kv_total_bytes: i64,
}

pub struct KvDb {
    conn: Connection,
    chunk_threshold: usize,
    tx_depth: usize,
}

impl KvDb {
    pub fn open_in(save_dir: &Path) -> Result<Self, String> {
        if !save_dir.exists() {
            fs::create_dir_all(save_dir)
                .map_err(|e| format!("failed to create save dir {}: {e}", save_dir.display()))?;
        }
        if std::env::var_os("SQLITE_TMPDIR").is_none() {
            // Safe single-threaded init or harmless process env default for SQLite temp files.
            #[allow(unused_unsafe)]
            unsafe {
                std::env::set_var("SQLITE_TMPDIR", save_dir);
            }
        }
        let db_path = save_dir.join("risuai.db");
        let conn = Connection::open(&db_path)
            .map_err(|e| format!("failed to open {}: {e}", db_path.display()))?;

        let mut db = Self::from_conn(conn)?;
        db.migrate_from_save_dir(save_dir)?;
        Ok(db)
    }

    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory()
            .map_err(|e| format!("failed to open in-memory sqlite: {e}"))?;
        Self::from_conn_no_wal(conn)
    }

    fn from_conn(conn: Connection) -> Result<Self, String> {
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA cache_size = -64000;
            PRAGMA temp_store = MEMORY;
            PRAGMA busy_timeout = 5000;
            PRAGMA mmap_size = 268435456;
            PRAGMA journal_size_limit = 268435456;
            ",
        )
        .map_err(|e| format!("failed to apply SQLite PRAGMAs: {e}"))?;
        Self::init_tables(conn)
    }

    fn from_conn_no_wal(conn: Connection) -> Result<Self, String> {
        conn.execute_batch("PRAGMA busy_timeout = 5000;")
            .map_err(|e| format!("failed to set busy_timeout: {e}"))?;
        Self::init_tables(conn)
    }

    fn init_tables(conn: Connection) -> Result<Self, String> {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS kv (
                key        TEXT    PRIMARY KEY,
                value      BLOB    NOT NULL,
                updated_at INTEGER NOT NULL DEFAULT (CAST(strftime('%s','now') AS INTEGER) * 1000)
            );
            ",
        )
        .map_err(|e| format!("failed to initialize kv table: {e}"))?;
        chunk_store::init_schema(&conn)
            .map_err(|e| format!("failed to initialize chunk schema: {e}"))?;
        Ok(Self {
            conn,
            chunk_threshold: chunk_store::threshold_from_env(),
            tx_depth: 0,
        })
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn set_chunk_threshold(&mut self, threshold: usize) {
        self.chunk_threshold = threshold;
    }

    pub fn with_transaction<T, F>(&mut self, f: F) -> Result<T, String>
    where
        F: FnOnce(&mut Self) -> Result<T, String>,
    {
        let depth = self.tx_depth;
        let sp = format!("pr_tx_{depth}");
        let owns_transaction = self.conn.is_autocommit();
        self.conn
            .execute_batch(&format!("SAVEPOINT {sp};"))
            .map_err(|e| format!("begin savepoint: {e}"))?;
        self.tx_depth += 1;
        let result = f(self);
        self.tx_depth -= 1;
        finish_savepoint(&self.conn, &sp, owns_transaction, result)
    }

    fn migrate_from_save_dir(&mut self, save_dir: &Path) -> Result<(), String> {
        let marker = save_dir.join(".migrated_to_sqlite");
        if marker.exists() {
            return Ok(());
        }
        let Ok(entries) = fs::read_dir(save_dir) else {
            return Ok(());
        };
        let mut hex_files = Vec::new();
        for entry in entries.flatten() {
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if is_hex_str(name_str) {
                hex_files.push(name_str.to_string());
            }
        }
        if hex_files.is_empty() {
            return Ok(());
        }

        println!("[DB] Migrating {} file(s) from /save/ to SQLite...", hex_files.len());
        let threshold = self.chunk_threshold;
        self.with_transaction(|db| {
            let now = now_ms();
            for hex_name in &hex_files {
                let Ok(key_bytes) = hex::decode(hex_name) else {
                    continue;
                };
                let key = String::from_utf8_lossy(&key_bytes).to_string();
                let value = fs::read(save_dir.join(hex_name))
                    .map_err(|e| format!("read legacy hex file {hex_name}: {e}"))?;
                if key == DB_BLOB_KEY {
                    let exists: Option<i64> = db
                        .conn
                        .query_row("SELECT 1 FROM kv WHERE key = ?1", params![DB_BLOB_KEY], |r| r.get(0))
                        .optional()
                        .map_err(|e| format!("check DB_BLOB_KEY: {e}"))?;
                    if exists.is_none() {
                        chunk_store::put_value(&db.conn, threshold, &key, &value)?;
                    }
                } else {
                    db.conn
                        .execute(
                            "INSERT OR IGNORE INTO kv (key, value, updated_at) VALUES (?1, ?2, ?3)",
                            params![key, value, now],
                        )
                        .map_err(|e| format!("insert migrated hex file: {e}"))?;
                }
            }
            Ok(())
        })?;

        fs::write(&marker, chrono::Utc::now().to_rfc3339())
            .map_err(|e| format!("write migration marker: {e}"))?;
        println!("[DB] Migration complete. {} files preserved in /save/.", hex_files.len());
        Ok(())
    }

    pub fn kv_get(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        chunk_store::get_value(&self.conn, key)
    }

    pub fn kv_set(&self, key: &str, value: &[u8]) -> Result<(), String> {
        let should_chunk = key == DB_BLOB_KEY || key.starts_with(ARCHIVE_CHUNKED_PREFIX);
        if should_chunk {
            self.with_chunk_write(|conn| chunk_store::put_value(conn, self.chunk_threshold, key, value))
        } else {
            self.conn
                .prepare_cached("INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?1, ?2, ?3)")
                .map_err(|e| format!("prepare kv_set: {e}"))?
                .execute(params![key, value, now_ms()])
                .map_err(|e| format!("kv_set: {e}"))?;
            Ok(())
        }
    }

    pub fn kv_del(&self, key: &str) -> Result<(), String> {
        self.with_chunk_write(|conn| chunk_store::drop_value(conn, key))
    }

    pub fn kv_size(&self, key: &str) -> Result<Option<usize>, String> {
        chunk_store::size_value(&self.conn, key)
    }

    pub fn kv_get_updated_at(&self, key: &str) -> Result<Option<i64>, String> {
        self.conn
            .prepare_cached("SELECT updated_at FROM kv WHERE key = ?1")
            .map_err(|e| format!("prepare updated_at: {e}"))?
            .query_row(params![key], |row| row.get(0))
            .optional()
            .map_err(|e| format!("query updated_at: {e}"))
    }

    pub fn kv_copy_value(&self, src_key: &str, dst_key: &str) -> Result<(), String> {
        self.with_chunk_write(|conn| chunk_store::snapshot_value(conn, src_key, dst_key))
    }

    fn with_chunk_write<T>(
        &self,
        write: impl FnOnce(&Connection) -> Result<T, String>,
    ) -> Result<T, String> {
        // The value and its chunk manifest must change together, even for a raw replacement.
        let owns_transaction = self.conn.is_autocommit();
        self.conn
            .execute_batch("SAVEPOINT pr_chunk_write;")
            .map_err(|e| format!("begin chunk savepoint: {e}"))?;
        let result = write(&self.conn);
        finish_savepoint(&self.conn, "pr_chunk_write", owns_transaction, result)
    }

    pub fn kv_del_prefix(&self, prefix: &str) -> Result<(), String> {
        if let Some((lo, hi)) = prefix_range(prefix) {
            self.conn
                .prepare_cached("DELETE FROM kv WHERE key >= ?1 AND key < ?2")
                .map_err(|e| format!("prepare del range: {e}"))?
                .execute(params![lo, hi])
                .map_err(|e| format!("exec del range: {e}"))?;
        } else {
            let pat = like_prefix(prefix);
            self.conn
                .prepare_cached("DELETE FROM kv WHERE key LIKE ?1 ESCAPE '\\'")
                .map_err(|e| format!("prepare del like: {e}"))?
                .execute(params![pat])
                .map_err(|e| format!("exec del like: {e}"))?;
        }
        Ok(())
    }

    pub fn kv_list(&self, prefix: Option<&str>) -> Result<Vec<String>, String> {
        match prefix {
            Some(p) if !p.is_empty() => {
                if let Some((lo, hi)) = prefix_range(p) {
                    let mut stmt = self
                        .conn
                        .prepare_cached("SELECT key FROM kv WHERE key >= ?1 AND key < ?2")
                        .map_err(|e| format!("prepare list range: {e}"))?;
                    let rows = stmt
                        .query_map(params![lo, hi], |r| r.get(0))
                        .map_err(|e| format!("query list range: {e}"))?;
                    rows.collect::<Result<Vec<String>, _>>()
                        .map_err(|e| format!("collect list range: {e}"))
                } else {
                    let pat = like_prefix(p);
                    let mut stmt = self
                        .conn
                        .prepare_cached("SELECT key FROM kv WHERE key LIKE ?1 ESCAPE '\\'")
                        .map_err(|e| format!("prepare list like: {e}"))?;
                    let rows = stmt
                        .query_map(params![pat], |r| r.get(0))
                        .map_err(|e| format!("query list like: {e}"))?;
                    rows.collect::<Result<Vec<String>, _>>()
                        .map_err(|e| format!("collect list like: {e}"))
                }
            }
            _ => {
                let mut stmt = self
                    .conn
                    .prepare_cached("SELECT key FROM kv")
                    .map_err(|e| format!("prepare list all: {e}"))?;
                let rows = stmt
                    .query_map([], |r| r.get(0))
                    .map_err(|e| format!("query list all: {e}"))?;
                rows.collect::<Result<Vec<String>, _>>()
                    .map_err(|e| format!("collect list all: {e}"))
            }
        }
    }

    pub fn kv_list_with_sizes(&self, prefix: &str) -> Result<Vec<KvEntrySize>, String> {
        if let Some((lo, hi)) = prefix_range(prefix) {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT key, LENGTH(value) as size FROM kv WHERE key >= ?1 AND key < ?2")
                .map_err(|e| format!("prepare list sizes range: {e}"))?;
            let rows = stmt
                .query_map(params![lo, hi], |r| {
                    let key: String = r.get(0)?;
                    let size: i64 = r.get(1)?;
                    Ok(KvEntrySize {
                        key,
                        size: size.max(0) as usize,
                    })
                })
                .map_err(|e| format!("query list sizes range: {e}"))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("collect list sizes range: {e}"))
        } else {
            let pat = like_prefix(prefix);
            let mut stmt = self
                .conn
                .prepare_cached("SELECT key, LENGTH(value) as size FROM kv WHERE key LIKE ?1 ESCAPE '\\'")
                .map_err(|e| format!("prepare list sizes like: {e}"))?;
            let rows = stmt
                .query_map(params![pat], |r| {
                    let key: String = r.get(0)?;
                    let size: i64 = r.get(1)?;
                    Ok(KvEntrySize {
                        key,
                        size: size.max(0) as usize,
                    })
                })
                .map_err(|e| format!("query list sizes like: {e}"))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("collect list sizes like: {e}"))
        }
    }

    pub fn checkpoint_wal(&self, mode: &str) -> Result<(), String> {
        let mode_norm = match mode.to_ascii_uppercase().as_str() {
            "PASSIVE" | "FULL" | "RESTART" | "TRUNCATE" => mode.to_ascii_uppercase(),
            _ => "TRUNCATE".to_string(),
        };
        let _ = self
            .conn
            .execute_batch(&format!("PRAGMA wal_checkpoint({mode_norm});"));
        Ok(())
    }

    pub fn gc_chunks(&mut self) -> Result<usize, String> {
        self.with_transaction(|db| chunk_store::gc(&db.conn))
    }

    pub fn reclaimable_chunk_bytes(&self) -> Result<usize, String> {
        chunk_store::reclaimable_bytes(&self.conn)
    }

    pub fn is_db_blob_chunked(&self) -> Result<bool, String> {
        chunk_store::is_chunked_key(&self.conn, DB_BLOB_KEY)
    }

    pub fn snapshot_footprint(&self, key: &str) -> Result<usize, String> {
        chunk_store::snapshot_cost(&self.conn, key, DB_BLOB_KEY)
    }

    pub fn clear_entities(&self) {
        let _ = self.conn.execute_batch(
            "DELETE FROM characters; DELETE FROM chats; DELETE FROM settings; DELETE FROM presets; DELETE FROM modules;",
        );
    }

    pub fn sqlite_stats(&self) -> Result<SqliteStats, String> {
        let page_size: i64 = self
            .conn
            .pragma_query_value(None, "page_size", |r| r.get(0))
            .map_err(|e| format!("pragma page_size: {e}"))?;
        let page_count: i64 = self
            .conn
            .pragma_query_value(None, "page_count", |r| r.get(0))
            .map_err(|e| format!("pragma page_count: {e}"))?;
        let freelist_count: i64 = self
            .conn
            .pragma_query_value(None, "freelist_count", |r| r.get(0))
            .map_err(|e| format!("pragma freelist_count: {e}"))?;
        let journal_mode: String = self
            .conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .map_err(|e| format!("pragma journal_mode: {e}"))?;
        let auto_vacuum: i64 = self
            .conn
            .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
            .map_err(|e| format!("pragma auto_vacuum: {e}"))?;
        let (chunk_count, chunk_bytes): (i64, i64) = self
            .conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(data)), 0) FROM chunks",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| format!("query chunk stats: {e}"))?;
        let kv_rows: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM kv", [], |r| r.get(0))
            .map_err(|e| format!("query kv rows: {e}"))?;
        let kv_total_bytes: i64 = self
            .conn
            .query_row("SELECT COALESCE(SUM(LENGTH(value)), 0) FROM kv", [], |r| {
                r.get(0)
            })
            .map_err(|e| format!("query kv total bytes: {e}"))?;

        Ok(SqliteStats {
            page_size,
            page_count,
            freelist_count,
            reclaimable: freelist_count.saturating_mul(page_size),
            journal_mode,
            auto_vacuum,
            chunk_count,
            chunk_bytes,
            kv_rows,
            kv_total_bytes,
        })
    }

    pub fn vacuum_with_file_temp_store(&self) -> Result<(), String> {
        self.conn
            .execute_batch("PRAGMA temp_store = FILE;")
            .map_err(|e| format!("pragma temp_store=FILE: {e}"))?;
        let res = self
            .conn
            .execute_batch("VACUUM;")
            .map_err(|e| format!("VACUUM failed: {e}"));
        let _ = self.conn.execute_batch("PRAGMA temp_store = MEMORY;");
        res
    }
}

fn finish_savepoint<T>(
    conn: &Connection,
    name: &str,
    owns_transaction: bool,
    result: Result<T, String>,
) -> Result<T, String> {
    let error = match result {
        Ok(value) => match conn.execute_batch(&format!("RELEASE SAVEPOINT {name};")) {
            Ok(()) => return Ok(value),
            Err(error) => format!("commit savepoint {name}: {error}"),
        },
        Err(error) => error,
    };
    // SQLite may already have rolled back the transaction after an execution error.
    if !conn.is_autocommit() {
        let cleanup = if owns_transaction {
            conn.execute_batch("ROLLBACK;")
        } else {
            conn.execute_batch(&format!("ROLLBACK TO SAVEPOINT {name}; RELEASE SAVEPOINT {name};"))
        };
        if let Err(cleanup_error) = cleanup {
            return Err(format!("{error} (rollback savepoint {name}: {cleanup_error})"));
        }
    }
    Err(error)
}

pub fn prefix_range(prefix: &str) -> Option<(String, String)> {
    let mut chars = prefix.chars();
    let last = chars.next_back()?;
    let code = last as u32;
    if !(0x20..=0x7e).contains(&code) {
        return None;
    }
    let next = char::from_u32(code + 1)?;
    let mut hi = String::with_capacity(prefix.len());
    hi.push_str(&prefix[..prefix.len() - last.len_utf8()]);
    hi.push(next);
    Some((prefix.to_string(), hi))
}

pub fn like_prefix(prefix: &str) -> String {
    let mut out = String::with_capacity(prefix.len() + 4);
    for ch in prefix.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

pub fn is_hex_str(s: &str) -> bool {
    let trimmed = s.trim();
    !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db_with_deferred_constraint() -> KvDb {
        let db = KvDb::open_in_memory().unwrap();
        db.conn()
            .execute_batch(
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE parent (id INTEGER PRIMARY KEY);
                 CREATE TABLE child (parent_id INTEGER
                    REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);",
            )
            .unwrap();
        db
    }

    #[test]
    fn failed_commit_rolls_back_before_next_transaction() {
        let mut db = db_with_deferred_constraint();
        let error = db
            .with_transaction(|db| {
                db.conn()
                    .execute_batch("INSERT INTO child VALUES (1);")
                    .unwrap();
                db.kv_set("failed", b"pending")
            })
            .unwrap_err();

        assert!(error.contains("FOREIGN KEY constraint failed"));
        assert!(db.conn().is_autocommit());
        assert_eq!(db.tx_depth, 0);
        assert_eq!(db.kv_get("failed").unwrap(), None);
        let children: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM child", [], |row| row.get(0))
            .unwrap();
        assert_eq!(children, 0);

        db.with_transaction(|db| db.kv_set("next", b"saved")).unwrap();
        assert_eq!(db.kv_get("next").unwrap().as_deref(), Some(&b"saved"[..]));
        assert!(db.conn().is_autocommit());
    }

    #[test]
    fn failed_chunk_commit_rolls_back_and_can_be_retried() {
        let mut db = db_with_deferred_constraint();
        db.set_chunk_threshold(1);
        db.conn()
            .execute_batch(
                "CREATE TRIGGER require_chunk_parent AFTER INSERT ON kv
                 WHEN NEW.key = 'database/database.bin'
                 BEGIN
                    INSERT INTO child VALUES (1);
                 END;",
            )
            .unwrap();

        let error = db.kv_set(DB_BLOB_KEY, b"chunk payload").unwrap_err();
        assert!(error.contains("FOREIGN KEY constraint failed"));
        assert!(db.conn().is_autocommit());
        assert_eq!(db.kv_get(DB_BLOB_KEY).unwrap(), None);
        let stats = db.sqlite_stats().unwrap();
        assert_eq!((stats.chunk_count, stats.kv_rows), (0, 0));

        db.conn().execute_batch("INSERT INTO parent VALUES (1);").unwrap();
        db.kv_set(DB_BLOB_KEY, b"chunk payload").unwrap();
        assert_eq!(db.kv_get(DB_BLOB_KEY).unwrap().as_deref(), Some(&b"chunk payload"[..]));
    }

    #[test]
    fn nested_failure_rolls_back_only_its_own_savepoint() {
        let mut db = KvDb::open_in_memory().unwrap();
        db.with_transaction(|db| {
            db.kv_set("before", b"outer")?;
            let inner: Result<(), String> = db.with_transaction(|db| {
                db.kv_set("discarded", b"inner")?;
                Err("inner write failed".to_string())
            });
            assert_eq!(inner.unwrap_err(), "inner write failed");
            assert!(!db.conn().is_autocommit());
            db.kv_set("after", b"outer")
        })
        .unwrap();

        assert!(db.conn().is_autocommit());
        assert_eq!(db.kv_get("discarded").unwrap(), None);
        assert_eq!(db.kv_get("before").unwrap().as_deref(), Some(&b"outer"[..]));
        assert_eq!(db.kv_get("after").unwrap().as_deref(), Some(&b"outer"[..]));
    }

    fn chunked_db() -> KvDb {
        let mut db = KvDb::open_in_memory().unwrap();
        db.set_chunk_threshold(4);
        db.kv_set(DB_BLOB_KEY, b"old chunks").unwrap();
        db
    }

    #[test]
    fn failed_raw_replacement_preserves_chunked_value() {
        let db = chunked_db();
        db.conn().execute_batch(
            "CREATE TRIGGER reject_write BEFORE INSERT ON kv
             WHEN NEW.key = 'database/database.bin'
             BEGIN SELECT RAISE(ABORT, 'reject raw overwrite'); END;",
        ).unwrap();

        let error = db.kv_set(DB_BLOB_KEY, b"new").unwrap_err();
        assert!(error.contains("reject raw overwrite"));
        assert_eq!(db.kv_get(DB_BLOB_KEY).unwrap().as_deref(), Some(&b"old chunks"[..]));

        db.conn().execute_batch("DROP TRIGGER reject_write;").unwrap();
        db.kv_set(DB_BLOB_KEY, b"new").unwrap();
        assert_eq!(db.kv_get(DB_BLOB_KEY).unwrap().as_deref(), Some(&b"new"[..]));
    }

    #[test]
    fn failed_deletion_preserves_chunked_value() {
        let db = chunked_db();
        db.conn().execute_batch(
            "CREATE TRIGGER reject_delete BEFORE DELETE ON kv
             WHEN OLD.key = 'database/database.bin'
             BEGIN SELECT RAISE(ABORT, 'reject deletion'); END;",
        ).unwrap();

        let error = db.kv_del(DB_BLOB_KEY).unwrap_err();
        assert!(error.contains("reject deletion"));
        assert_eq!(db.kv_get(DB_BLOB_KEY).unwrap().as_deref(), Some(&b"old chunks"[..]));

        db.conn().execute_batch("DROP TRIGGER reject_delete;").unwrap();
        db.kv_del(DB_BLOB_KEY).unwrap();
        assert_eq!(db.kv_get(DB_BLOB_KEY).unwrap(), None);
    }

    #[test]
    fn failed_snapshot_replacement_preserves_both_values() {
        let db = chunked_db();
        let snapshot = "database/dbbackup-1.bin";
        db.kv_copy_value(DB_BLOB_KEY, snapshot).unwrap();
        db.kv_set(DB_BLOB_KEY, b"new source chunks").unwrap();
        db.conn().execute_batch(
            "CREATE TRIGGER reject_snapshot BEFORE INSERT ON kv
             WHEN NEW.key = 'database/dbbackup-1.bin'
             BEGIN SELECT RAISE(ABORT, 'reject snapshot copy'); END;",
        ).unwrap();

        let error = db.kv_copy_value(DB_BLOB_KEY, snapshot).unwrap_err();
        assert!(error.contains("reject snapshot copy"));
        assert_eq!(db.kv_get(snapshot).unwrap().as_deref(), Some(&b"old chunks"[..]));
        assert_eq!(db.kv_get(DB_BLOB_KEY).unwrap().as_deref(), Some(&b"new source chunks"[..]));

        db.conn().execute_batch("DROP TRIGGER reject_snapshot;").unwrap();
        db.kv_copy_value(DB_BLOB_KEY, snapshot).unwrap();
        assert_eq!(db.kv_get(snapshot).unwrap().as_deref(), Some(&b"new source chunks"[..]));
    }

    #[test]
    fn copying_chunked_value_to_itself_preserves_chunks() {
        let db = chunked_db();
        db.kv_copy_value(DB_BLOB_KEY, DB_BLOB_KEY).unwrap();
        assert_eq!(db.kv_get(DB_BLOB_KEY).unwrap().as_deref(), Some(&b"old chunks"[..]));
    }
}
