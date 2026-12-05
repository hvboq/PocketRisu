use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{Datelike, Local, TimeZone};
use rusqlite::types::Value as SqlValue;
use rusqlite::{params_from_iter, Connection, OptionalExtension, Row};
use serde_json::{json, Map, Value};

use crate::auth::{check_active_session, check_auth};
use crate::chunk_store::now_ms;
use crate::http_utils::read_json_body;
use crate::logs::{char_slice, mask_sensitive, truncate_utf8_tail};
use crate::state::AppState;

pub const MAX_TOTAL_BYTES: i64 = 256 * 1024 * 1024;
pub const MAX_PLUGIN_BYTES: i64 = 32 * 1024 * 1024;
pub const MIN_ROWS: i64 = 50;
pub const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_BATCH_SIZE: usize = 50;
const ROTATE_EVERY_N_ROWS: usize = 20;

const CATEGORIES: &[&str] = &["llm", "tts", "image", "translate", "embedding", "other"];
const ROUTES: &[&str] = &["direct", "proxy", "job"];
const SOURCES: &[&str] = &[
    "main",
    "translate",
    "memory",
    "emotion",
    "sub",
    "preview",
    "test",
    "tts",
    "image",
    "plugin",
    "other",
];

fn value_as_string_coerce(v: &Value) -> Option<String> {
    if v.is_null() {
        return None;
    }
    if let Some(s) = v.as_str() {
        return Some(s.to_string());
    }
    Some(match v {
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    })
}

fn to_opt_int(v: Option<&Value>) -> Option<i64> {
    let f = v?.as_f64()?;
    if f.is_finite() {
        Some(f.round() as i64)
    } else {
        None
    }
}

fn to_non_neg_int(v: Option<i64>) -> i64 {
    match v {
        Some(n) if n >= 0 => n,
        _ => 0,
    }
}

fn opt_str_limit(v: Option<&Value>, max_chars: usize) -> Option<String> {
    let s = value_as_string_coerce(v?)?;
    Some(char_slice(&s, max_chars))
}

fn truncate_body(value: &str, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value.to_string(), false);
    }
    let half = max_bytes / 2;
    let mut head_end = half.min(value.len());
    while head_end > 0 && !value.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = value.len().saturating_sub(half);
    while tail_start < value.len() && !value.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let omitted = ((value.len() - max_bytes) as f64 / 1024.0).round() as usize;
    (
        format!(
            "{}\n\n...[{omitted} KB omitted]...\n\n{}",
            &value[..head_end],
            &value[tail_start..]
        ),
        true,
    )
}

fn day_key(timestamp_ms: i64) -> String {
    if let Some(dt) = Local.timestamp_millis_opt(timestamp_ms).single() {
        return format!("{:04}-{:02}-{:02}", dt.year(), dt.month(), dt.day());
    }
    "1970-01-01".to_string()
}

struct NormalizedRequest {
    timestamp: i64,
    category: String,
    source: String,
    chat_id: Option<String>,
    generation_id: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    url: String,
    method: Option<String>,
    status: Option<i64>,
    success: i64,
    aborted: i64,
    route: Option<String>,
    streaming: i64,
    duration_ms: Option<i64>,
    first_token_ms: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cached_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    request_headers: Option<String>,
    request_body: Option<String>,
    response_body: Option<String>,
    response_type: Option<String>,
    error_message: Option<String>,
    truncated: i64,
    size_bytes: i64,
    client_id: Option<String>,
}

fn normalize_entry(obj: &Map<String, Value>) -> NormalizedRequest {
    let now = now_ms();
    let timestamp = obj
        .get("timestamp")
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite())
        .map(|n| n.trunc() as i64)
        .unwrap_or(now);

    let category = obj
        .get("category")
        .and_then(|v| v.as_str())
        .filter(|c| CATEGORIES.contains(c))
        .unwrap_or("other")
        .to_string();
    let source = obj
        .get("source")
        .and_then(|v| v.as_str())
        .filter(|s| SOURCES.contains(s))
        .unwrap_or("other")
        .to_string();
    let route = obj
        .get("route")
        .and_then(|v| v.as_str())
        .filter(|r| ROUTES.contains(r))
        .map(|r| r.to_string());

    let headers_pair = obj
        .get("requestHeaders")
        .and_then(value_as_string_coerce)
        .map(|s| {
            let masked = mask_sensitive(&char_slice(&s, MAX_HEADER_BYTES * 2));
            truncate_utf8_tail(&masked, MAX_HEADER_BYTES)
        });

    let body_pair = obj
        .get("requestBody")
        .and_then(value_as_string_coerce)
        .map(|s| {
            let (pre, pre_t) = truncate_body(&s, MAX_BODY_BYTES);
            let masked = mask_sensitive(&pre);
            let (final_s, m_t) = truncate_body(&masked, MAX_BODY_BYTES);
            (final_s, pre_t || m_t)
        });

    let response_pair = obj
        .get("responseBody")
        .and_then(value_as_string_coerce)
        .map(|s| {
            let masked = mask_sensitive(&char_slice(&s, MAX_BODY_BYTES * 2));
            truncate_utf8_tail(&masked, MAX_BODY_BYTES)
        });

    let request_headers = headers_pair.as_ref().map(|(s, _)| s.clone());
    let request_body = body_pair.as_ref().map(|(s, _)| s.clone());
    let response_body = response_pair.as_ref().map(|(s, _)| s.clone());
    let truncated = (headers_pair.as_ref().is_some_and(|(_, t)| *t)
        || body_pair.as_ref().is_some_and(|(_, t)| *t)
        || response_pair.as_ref().is_some_and(|(_, t)| *t)) as i64;

    let size_bytes = request_headers.as_deref().map_or(0, str::len) as i64
        + request_body.as_deref().map_or(0, str::len) as i64
        + response_body.as_deref().map_or(0, str::len) as i64;

    let raw_url = obj
        .get("url")
        .and_then(value_as_string_coerce)
        .unwrap_or_default();
    let url = char_slice(&mask_sensitive(&char_slice(&raw_url, 8192)), 2048);

    let error_message = obj
        .get("errorMessage")
        .and_then(value_as_string_coerce)
        .map(|s| char_slice(&mask_sensitive(&char_slice(&s, 8000)), 2000));

    let truthy = |k: &str| -> i64 {
        match obj.get(k) {
            Some(Value::Bool(b)) => *b as i64,
            Some(Value::Number(n)) => (n.as_f64().unwrap_or(0.0) != 0.0) as i64,
            Some(Value::String(s)) => (!s.is_empty()) as i64,
            Some(Value::Array(_)) | Some(Value::Object(_)) => 1,
            _ => 0,
        }
    };

    NormalizedRequest {
        timestamp,
        category,
        source,
        chat_id: opt_str_limit(obj.get("chatId"), 128),
        generation_id: opt_str_limit(obj.get("generationId"), 128),
        model: opt_str_limit(obj.get("model"), 128),
        provider: opt_str_limit(obj.get("provider"), 64),
        url,
        method: opt_str_limit(obj.get("method"), 16),
        status: to_opt_int(obj.get("status")),
        success: truthy("success"),
        aborted: truthy("aborted"),
        route,
        streaming: truthy("streaming"),
        duration_ms: to_opt_int(obj.get("durationMs")),
        first_token_ms: to_opt_int(obj.get("firstTokenMs")),
        input_tokens: to_opt_int(obj.get("inputTokens")),
        output_tokens: to_opt_int(obj.get("outputTokens")),
        cached_tokens: to_opt_int(obj.get("cachedTokens")),
        reasoning_tokens: to_opt_int(obj.get("reasoningTokens")),
        request_headers,
        request_body,
        response_body,
        response_type: opt_str_limit(obj.get("responseType"), 32),
        error_message,
        truncated,
        size_bytes,
        client_id: opt_str_limit(obj.get("clientId"), 64),
    }
}

const LIST_COLUMNS: &str = "id, timestamp, category, source, chat_id, generation_id, model, provider, url, method, status, success, aborted, route, streaming, duration_ms, first_token_ms, input_tokens, output_tokens, cached_tokens, reasoning_tokens, response_type, error_message, truncated, size_bytes, client_id";

const FULL_COLUMNS: &str = "id, timestamp, category, source, chat_id, generation_id, model, provider, url, method, status, success, aborted, route, streaming, duration_ms, first_token_ms, input_tokens, output_tokens, cached_tokens, reasoning_tokens, response_type, error_message, truncated, size_bytes, client_id, request_headers, request_body, response_body";

fn row_to_entry(r: &Row<'_>, with_bodies: bool) -> rusqlite::Result<Value> {
    let mut map = Map::new();
    map.insert("id".to_string(), json!(r.get::<_, i64>(0)?));
    map.insert("timestamp".to_string(), json!(r.get::<_, i64>(1)?));
    map.insert("category".to_string(), json!(r.get::<_, String>(2)?));
    map.insert("source".to_string(), json!(r.get::<_, String>(3)?));
    map.insert("chatId".to_string(), json!(r.get::<_, Option<String>>(4)?));
    map.insert("generationId".to_string(), json!(r.get::<_, Option<String>>(5)?));
    map.insert("model".to_string(), json!(r.get::<_, Option<String>>(6)?));
    map.insert("provider".to_string(), json!(r.get::<_, Option<String>>(7)?));
    map.insert("url".to_string(), json!(r.get::<_, String>(8)?));
    map.insert("method".to_string(), json!(r.get::<_, Option<String>>(9)?));
    map.insert("status".to_string(), json!(r.get::<_, Option<i64>>(10)?));
    map.insert("success".to_string(), json!(r.get::<_, i64>(11)? != 0));
    map.insert("aborted".to_string(), json!(r.get::<_, i64>(12)? != 0));
    map.insert("route".to_string(), json!(r.get::<_, Option<String>>(13)?));
    map.insert("streaming".to_string(), json!(r.get::<_, i64>(14)? != 0));
    map.insert("durationMs".to_string(), json!(r.get::<_, Option<i64>>(15)?));
    map.insert("firstTokenMs".to_string(), json!(r.get::<_, Option<i64>>(16)?));
    map.insert("inputTokens".to_string(), json!(r.get::<_, Option<i64>>(17)?));
    map.insert("outputTokens".to_string(), json!(r.get::<_, Option<i64>>(18)?));
    map.insert("cachedTokens".to_string(), json!(r.get::<_, Option<i64>>(19)?));
    map.insert("reasoningTokens".to_string(), json!(r.get::<_, Option<i64>>(20)?));
    if with_bodies {
        map.insert(
            "requestHeaders".to_string(),
            json!(r.get::<_, Option<String>>(26)?),
        );
        map.insert(
            "requestBody".to_string(),
            json!(r.get::<_, Option<String>>(27)?),
        );
        map.insert(
            "responseBody".to_string(),
            json!(r.get::<_, Option<String>>(28)?),
        );
    }
    map.insert("responseType".to_string(), json!(r.get::<_, Option<String>>(21)?));
    map.insert("errorMessage".to_string(), json!(r.get::<_, Option<String>>(22)?));
    map.insert("truncated".to_string(), json!(r.get::<_, i64>(23)? != 0));
    map.insert("sizeBytes".to_string(), json!(r.get::<_, i64>(24)?));
    map.insert("clientId".to_string(), json!(r.get::<_, Option<String>>(25)?));
    Ok(Value::Object(map))
}

const SUMS_SQL: &str = "
    COALESCE(COUNT(*), 0) AS requests,
    COALESCE(SUM(CASE WHEN success = 0 THEN 1 ELSE 0 END), 0) AS failed,
    COALESCE(SUM(input_tokens), 0) AS inputTokens,
    COALESCE(SUM(output_tokens), 0) AS outputTokens,
    COALESCE(SUM(cached_tokens), 0) AS cachedTokens,
    COALESCE(SUM(reasoning_tokens), 0) AS reasoningTokens,
    AVG(duration_ms) AS avgDurationMs
";

fn read_sums(r: &Row<'_>, offset: usize) -> rusqlite::Result<(i64, i64, i64, i64, i64, i64, Option<i64>)> {
    let avg: Option<f64> = r.get(offset + 6)?;
    Ok((
        r.get(offset)?,
        r.get(offset + 1)?,
        r.get(offset + 2)?,
        r.get(offset + 3)?,
        r.get(offset + 4)?,
        r.get(offset + 5)?,
        avg.filter(|n| n.is_finite()).map(|n| n.round() as i64),
    ))
}

fn sums_to_map(
    target: &mut Map<String, Value>,
    sums: (i64, i64, i64, i64, i64, i64, Option<i64>),
) {
    target.insert("requests".to_string(), json!(sums.0));
    target.insert("failed".to_string(), json!(sums.1));
    target.insert("inputTokens".to_string(), json!(sums.2));
    target.insert("outputTokens".to_string(), json!(sums.3));
    target.insert("cachedTokens".to_string(), json!(sums.4));
    target.insert("reasoningTokens".to_string(), json!(sums.5));
    target.insert("avgDurationMs".to_string(), json!(sums.6));
}

#[derive(Default)]
struct RequestFilter {
    categories: Vec<String>,
    sources: Vec<String>,
    chat_id: Option<String>,
    success_only: bool,
    failed_only: bool,
    since: Option<i64>,
    until: Option<i64>,
}

#[derive(Default)]
struct UsageFilter {
    categories: Vec<String>,
    sources: Vec<String>,
    models: Vec<String>,
    since: Option<i64>,
    until: Option<i64>,
    success_only: bool,
}

pub struct RequestLogsStore {
    conn: Connection,
    inserted_since_rotate: usize,
}

impl RequestLogsStore {
    pub fn open_in(save_dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(save_dir).map_err(|e| format!("create save dir: {e}"))?;
        let db_path = save_dir.join("request-logs.db");
        let conn =
            Connection::open(&db_path).map_err(|e| format!("open request-logs.db: {e}"))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 5000;
            PRAGMA journal_size_limit = 67108864;
            PRAGMA auto_vacuum = INCREMENTAL;

            CREATE TABLE IF NOT EXISTS requests (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp INTEGER NOT NULL,
                category TEXT NOT NULL,
                source TEXT NOT NULL DEFAULT 'other',
                chat_id TEXT,
                generation_id TEXT,
                model TEXT,
                provider TEXT,
                url TEXT NOT NULL,
                method TEXT,
                status INTEGER,
                success INTEGER NOT NULL,
                aborted INTEGER NOT NULL DEFAULT 0,
                route TEXT,
                streaming INTEGER NOT NULL DEFAULT 0,
                duration_ms INTEGER,
                first_token_ms INTEGER,
                input_tokens INTEGER,
                output_tokens INTEGER,
                cached_tokens INTEGER,
                reasoning_tokens INTEGER,
                request_headers TEXT,
                request_body TEXT,
                response_body TEXT,
                response_type TEXT,
                error_message TEXT,
                truncated INTEGER NOT NULL DEFAULT 0,
                size_bytes INTEGER NOT NULL DEFAULT 0,
                client_id TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_requests_timestamp ON requests(timestamp DESC);
            CREATE INDEX IF NOT EXISTS idx_requests_chat ON requests(chat_id);
            CREATE INDEX IF NOT EXISTS idx_requests_category ON requests(category);

            CREATE TABLE IF NOT EXISTS usage (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp INTEGER NOT NULL,
                day TEXT NOT NULL,
                category TEXT NOT NULL,
                source TEXT NOT NULL DEFAULT 'other',
                model TEXT,
                provider TEXT,
                success INTEGER NOT NULL,
                streaming INTEGER NOT NULL DEFAULT 0,
                duration_ms INTEGER,
                input_tokens INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                cached_tokens INTEGER NOT NULL DEFAULT 0,
                reasoning_tokens INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_usage_day ON usage(day);
            CREATE INDEX IF NOT EXISTS idx_usage_timestamp ON usage(timestamp DESC);
            CREATE INDEX IF NOT EXISTS idx_usage_model ON usage(model);
            ",
        )
        .map_err(|e| format!("init request-logs.db schema: {e}"))?;

        let mut store = Self {
            conn,
            inserted_since_rotate: 0,
        };
        store.remask_legacy_urls();
        store.rotate_now();
        Ok(store)
    }

    pub fn checkpoint_wal(&self) {
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }

    fn remask_legacy_urls(&self) {
        let Ok(mut stmt) = self
            .conn
            .prepare("SELECT id, url FROM requests WHERE url LIKE '%key=%' OR url LIKE '%token=%'")
        else {
            return;
        };
        let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        else {
            return;
        };
        let pairs: Vec<(i64, String)> = rows.flatten().collect();
        drop(stmt);
        if pairs.is_empty() {
            return;
        }
        let Ok(tx) = self.conn.unchecked_transaction() else {
            return;
        };
        if let Ok(mut fix) = tx.prepare("UPDATE requests SET url = ?1 WHERE id = ?2") {
            for (id, url) in pairs {
                let masked = mask_sensitive(&url);
                if masked != url {
                    let _ = fix.execute(rusqlite::params![masked, id]);
                }
            }
        }
        let _ = tx.commit();
    }

    fn reclaim_free_pages(&self) {
        let _ = self.conn.execute_batch("PRAGMA incremental_vacuum;");
    }

    pub fn rotate_now(&mut self) {
        self.inserted_since_rotate = 0;
        let _ = self.conn.execute(
            "DELETE FROM requests WHERE id IN (
                SELECT id FROM (
                    SELECT id, SUM(size_bytes) OVER (ORDER BY id DESC) AS running
                    FROM requests
                    WHERE source = 'plugin'
                ) WHERE running > ?1
            )",
            [MAX_PLUGIN_BYTES],
        );
        let _ = self.conn.execute(
            "DELETE FROM requests WHERE id IN (
                SELECT id FROM (
                    SELECT id,
                           SUM(size_bytes) OVER (ORDER BY id DESC) AS running,
                           ROW_NUMBER() OVER (ORDER BY id DESC) AS rn
                    FROM requests
                ) WHERE running > ?1 AND rn > ?2
            )",
            [MAX_TOTAL_BYTES, MIN_ROWS],
        );
        self.reclaim_free_pages();
    }

    pub fn add_batch(&mut self, entries: &[Value]) -> Result<usize, String> {
        if entries.is_empty() {
            return Ok(0);
        }
        let capped = if entries.len() > MAX_BATCH_SIZE {
            &entries[entries.len() - MAX_BATCH_SIZE..]
        } else {
            entries
        };
        let rows: Vec<NormalizedRequest> = capped
            .iter()
            .filter_map(|e| e.as_object())
            .filter(|o| o.get("url").is_some_and(|u| u.is_string()))
            .map(normalize_entry)
            .collect();
        if rows.is_empty() {
            return Ok(0);
        }

        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("begin request log tx: {e}"))?;
        {
            let mut stmt_req = tx
                .prepare_cached(
                    "INSERT INTO requests (
                        timestamp, category, source, chat_id, generation_id, model, provider,
                        url, method, status, success, aborted, route, streaming,
                        duration_ms, first_token_ms,
                        input_tokens, output_tokens, cached_tokens, reasoning_tokens,
                        request_headers, request_body, response_body, response_type,
                        error_message, truncated, size_bytes, client_id
                    ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                        ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                        ?15, ?16,
                        ?17, ?18, ?19, ?20,
                        ?21, ?22, ?23, ?24,
                        ?25, ?26, ?27, ?28
                    )",
                )
                .map_err(|e| format!("prepare req insert: {e}"))?;
            let mut stmt_usg = tx
                .prepare_cached(
                    "INSERT INTO usage (
                        timestamp, day, category, source, model, provider, success, streaming, duration_ms,
                        input_tokens, output_tokens, cached_tokens, reasoning_tokens
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                )
                .map_err(|e| format!("prepare usage insert: {e}"))?;

            for r in &rows {
                stmt_req
                    .execute(rusqlite::params![
                        r.timestamp,
                        r.category,
                        r.source,
                        r.chat_id,
                        r.generation_id,
                        r.model,
                        r.provider,
                        r.url,
                        r.method,
                        r.status,
                        r.success,
                        r.aborted,
                        r.route,
                        r.streaming,
                        r.duration_ms,
                        r.first_token_ms,
                        r.input_tokens,
                        r.output_tokens,
                        r.cached_tokens,
                        r.reasoning_tokens,
                        r.request_headers,
                        r.request_body,
                        r.response_body,
                        r.response_type,
                        r.error_message,
                        r.truncated,
                        r.size_bytes,
                        r.client_id,
                    ])
                    .map_err(|e| format!("exec req insert: {e}"))?;
                if r.category == "llm" {
                    stmt_usg
                        .execute(rusqlite::params![
                            r.timestamp,
                            day_key(r.timestamp),
                            r.category,
                            r.source,
                            r.model,
                            r.provider,
                            r.success,
                            r.streaming,
                            r.duration_ms,
                            to_non_neg_int(r.input_tokens),
                            to_non_neg_int(r.output_tokens),
                            to_non_neg_int(r.cached_tokens),
                            to_non_neg_int(r.reasoning_tokens),
                        ])
                        .map_err(|e| format!("exec usage insert: {e}"))?;
                }
            }
        }
        tx.commit().map_err(|e| format!("commit request log tx: {e}"))?;

        let count = rows.len();
        self.inserted_since_rotate += count;
        if self.inserted_since_rotate >= ROTATE_EVERY_N_ROWS {
            self.rotate_now();
        }
        Ok(count)
    }

    fn query_requests(
        &self,
        filter: &RequestFilter,
        before_id: Option<i64>,
        limit: Option<i64>,
        with_bodies: bool,
    ) -> Result<Vec<Value>, String> {
        let (mut conditions, mut params) = build_request_where(filter);
        if let Some(bid) = before_id {
            conditions.push("id < ?".to_string());
            params.push(SqlValue::Integer(bid));
        }
        let where_sql = if conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conditions.join(" AND "))
        };
        let lim = limit.unwrap_or(50).clamp(1, 500);
        params.push(SqlValue::Integer(lim));
        let cols = if with_bodies {
            FULL_COLUMNS
        } else {
            LIST_COLUMNS
        };
        let sql = format!("SELECT {cols} FROM requests {where_sql} ORDER BY id DESC LIMIT ?");
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| format!("prepare query requests: {e}"))?;
        let rows = stmt
            .query_map(params_from_iter(params.iter()), |r| row_to_entry(r, with_bodies))
            .map_err(|e| format!("query requests: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("collect requests: {e}"))
    }

    fn count_requests(&self, filter: &RequestFilter) -> Result<i64, String> {
        let (conditions, params) = build_request_where(filter);
        let where_sql = if conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conditions.join(" AND "))
        };
        let sql = format!("SELECT COUNT(*) FROM requests {where_sql}");
        self.conn
            .query_row(&sql, params_from_iter(params.iter()), |r| r.get(0))
            .map_err(|e| format!("count requests: {e}"))
    }

    fn get_request(&self, id: i64) -> Result<Option<Value>, String> {
        let sql = format!("SELECT {FULL_COLUMNS} FROM requests WHERE id = ?1");
        self.conn
            .query_row(&sql, [id], |r| row_to_entry(r, true))
            .optional()
            .map_err(|e| format!("get request {id}: {e}"))
    }

    fn clear_requests(&mut self) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM requests", [])
            .map_err(|e| format!("clear requests: {e}"))?;
        self.inserted_since_rotate = 0;
        self.reclaim_free_pages();
        Ok(())
    }

    fn clear_usage(&mut self) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM usage", [])
            .map_err(|e| format!("clear usage: {e}"))?;
        self.reclaim_free_pages();
        Ok(())
    }

    fn query_usage(&self, filter: &UsageFilter) -> Result<Map<String, Value>, String> {
        let (conditions, params) = build_usage_where(filter);
        let where_sql = if conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conditions.join(" AND "))
        };

        let total_sql = format!("SELECT {SUMS_SQL} FROM usage {where_sql}");
        let total_sums = self
            .conn
            .query_row(&total_sql, params_from_iter(params.iter()), |r| read_sums(r, 0))
            .map_err(|e| format!("query total usage: {e}"))?;
        let mut total_map = Map::new();
        sums_to_map(&mut total_map, total_sums);

        let daily_sql =
            format!("SELECT day, {SUMS_SQL} FROM usage {where_sql} GROUP BY day ORDER BY day ASC");
        let daily: Vec<Value> = {
            let mut stmt = self
                .conn
                .prepare(&daily_sql)
                .map_err(|e| format!("prepare daily usage: {e}"))?;
            let rows = stmt
                .query_map(params_from_iter(params.iter()), |r| {
                    let mut m = Map::new();
                    m.insert("day".to_string(), json!(r.get::<_, String>(0)?));
                    sums_to_map(&mut m, read_sums(r, 1)?);
                    Ok(Value::Object(m))
                })
                .map_err(|e| format!("query daily usage: {e}"))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("collect daily usage: {e}"))?
        };

        let model_sql = format!(
            "SELECT model, provider, {SUMS_SQL} FROM usage {where_sql} GROUP BY model, provider ORDER BY (SUM(input_tokens) + SUM(output_tokens)) DESC"
        );
        let by_model: Vec<Value> = {
            let mut stmt = self
                .conn
                .prepare(&model_sql)
                .map_err(|e| format!("prepare model usage: {e}"))?;
            let rows = stmt
                .query_map(params_from_iter(params.iter()), |r| {
                    let mut m = Map::new();
                    m.insert("model".to_string(), json!(r.get::<_, Option<String>>(0)?));
                    m.insert("provider".to_string(), json!(r.get::<_, Option<String>>(1)?));
                    sums_to_map(&mut m, read_sums(r, 2)?);
                    Ok(Value::Object(m))
                })
                .map_err(|e| format!("query model usage: {e}"))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("collect model usage: {e}"))?
        };

        let source_sql = format!(
            "SELECT source, {SUMS_SQL} FROM usage {where_sql} GROUP BY source ORDER BY (SUM(input_tokens) + SUM(output_tokens)) DESC"
        );
        let by_source: Vec<Value> = {
            let mut stmt = self
                .conn
                .prepare(&source_sql)
                .map_err(|e| format!("prepare source usage: {e}"))?;
            let rows = stmt
                .query_map(params_from_iter(params.iter()), |r| {
                    let mut m = Map::new();
                    m.insert("source".to_string(), json!(r.get::<_, String>(0)?));
                    sums_to_map(&mut m, read_sums(r, 1)?);
                    Ok(Value::Object(m))
                })
                .map_err(|e| format!("query source usage: {e}"))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("collect source usage: {e}"))?
        };

        let models = self.distinct_col("SELECT DISTINCT model FROM usage WHERE model IS NOT NULL ORDER BY model")?;
        let categories = self.distinct_col("SELECT DISTINCT category FROM usage ORDER BY category")?;
        let sources = self.distinct_col("SELECT DISTINCT source FROM usage ORDER BY source")?;

        let mut out = Map::new();
        out.insert("total".to_string(), Value::Object(total_map));
        out.insert("daily".to_string(), Value::Array(daily));
        out.insert("byModel".to_string(), Value::Array(by_model));
        out.insert("bySource".to_string(), Value::Array(by_source));
        out.insert(
            "dimensions".to_string(),
            json!({
                "models": models,
                "categories": categories,
                "sources": sources,
            }),
        );
        Ok(out)
    }

    fn distinct_col(&self, sql: &str) -> Result<Vec<String>, String> {
        let mut stmt = self.conn.prepare(sql).map_err(|e| format!("prepare dim: {e}"))?;
        let rows = stmt
            .query_map([], |r| r.get(0))
            .map_err(|e| format!("query dim: {e}"))?;
        rows.collect::<Result<Vec<String>, _>>()
            .map_err(|e| format!("collect dim: {e}"))
    }

    fn storage_stats(&self) -> Result<Value, String> {
        let (req_count, req_bytes): (i64, i64) = self
            .conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0) FROM requests",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| format!("query request stats: {e}"))?;
        let usage_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM usage", [], |r| r.get(0))
            .map_err(|e| format!("query usage count: {e}"))?;
        Ok(json!({
            "success": true,
            "requestCount": req_count,
            "requestBytes": req_bytes,
            "usageCount": usage_count,
            "maxTotalBytes": MAX_TOTAL_BYTES,
            "maxPluginBytes": MAX_PLUGIN_BYTES,
        }))
    }
}

fn build_request_where(filter: &RequestFilter) -> (Vec<String>, Vec<SqlValue>) {
    let mut conditions = Vec::new();
    let mut params = Vec::new();
    if !filter.categories.is_empty() {
        let qs = vec!["?"; filter.categories.len()].join(",");
        conditions.push(format!("category IN ({qs})"));
        for c in &filter.categories {
            params.push(SqlValue::Text(c.clone()));
        }
    }
    if !filter.sources.is_empty() {
        let qs = vec!["?"; filter.sources.len()].join(",");
        conditions.push(format!("source IN ({qs})"));
        for s in &filter.sources {
            params.push(SqlValue::Text(s.clone()));
        }
    }
    if let Some(ref cid) = filter.chat_id {
        conditions.push("chat_id = ?".to_string());
        params.push(SqlValue::Text(cid.clone()));
    }
    if filter.success_only {
        conditions.push("success = 1".to_string());
    }
    if filter.failed_only {
        conditions.push("success = 0".to_string());
    }
    if let Some(since) = filter.since {
        conditions.push("timestamp >= ?".to_string());
        params.push(SqlValue::Integer(since));
    }
    if let Some(until) = filter.until {
        conditions.push("timestamp <= ?".to_string());
        params.push(SqlValue::Integer(until));
    }
    (conditions, params)
}

fn build_usage_where(filter: &UsageFilter) -> (Vec<String>, Vec<SqlValue>) {
    let mut conditions = Vec::new();
    let mut params = Vec::new();
    if !filter.categories.is_empty() {
        let qs = vec!["?"; filter.categories.len()].join(",");
        conditions.push(format!("category IN ({qs})"));
        for c in &filter.categories {
            params.push(SqlValue::Text(c.clone()));
        }
    }
    if !filter.sources.is_empty() {
        let qs = vec!["?"; filter.sources.len()].join(",");
        conditions.push(format!("source IN ({qs})"));
        for s in &filter.sources {
            params.push(SqlValue::Text(s.clone()));
        }
    }
    if !filter.models.is_empty() {
        let qs = vec!["?"; filter.models.len()].join(",");
        conditions.push(format!("model IN ({qs})"));
        for m in &filter.models {
            params.push(SqlValue::Text(m.clone()));
        }
    }
    if let Some(since) = filter.since {
        conditions.push("timestamp >= ?".to_string());
        params.push(SqlValue::Integer(since));
    }
    if let Some(until) = filter.until {
        conditions.push("timestamp <= ?".to_string());
        params.push(SqlValue::Integer(until));
    }
    if filter.success_only {
        conditions.push("success = 1".to_string());
    }
    (conditions, params)
}

fn parse_csv(q: &HashMap<String, String>, key: &str) -> Vec<String> {
    q.get(key)
        .map(|s| {
            s.split(',')
                .filter(|p| !p.is_empty())
                .map(|p| p.to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn parse_opt_num(q: &HashMap<String, String>, key: &str) -> Option<i64> {
    let raw = q.get(key)?.trim();
    if raw.is_empty() {
        return None;
    }
    raw.parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .map(|n| n.trunc() as i64)
}

pub async fn post_request_logs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let body_json = match read_json_body(&headers, body).await {
        Ok(v) => v,
        Err((c, e)) => return (c, e).into_response(),
    };
    let entries: Vec<Value> = match body_json {
        Value::Array(arr) => arr,
        other => vec![other],
    };
    match state
        .request_logs
        .lock()
        .expect("request logs lock")
        .add_batch(&entries)
    {
        Ok(written) => (
            StatusCode::OK,
            Json(json!({ "success": true, "written": written })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response(),
    }
}

pub async fn get_request_logs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let filter = RequestFilter {
        categories: parse_csv(&q, "categories"),
        sources: parse_csv(&q, "sources"),
        chat_id: q.get("chat_id").filter(|s| !s.is_empty()).cloned(),
        success_only: q.get("success").map(|s| s == "1").unwrap_or(false),
        failed_only: q.get("failed").map(|s| s == "1").unwrap_or(false),
        since: parse_opt_num(&q, "since"),
        until: parse_opt_num(&q, "until"),
    };
    let before_id = parse_opt_num(&q, "before_id");
    let limit = parse_opt_num(&q, "limit").filter(|&n| n != 0);
    let with_bodies = q.get("bodies").map(|s| s == "1").unwrap_or(false);

    let store = state.request_logs.lock().expect("request logs lock");
    let content = match store.query_requests(&filter, before_id, limit, with_bodies) {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
    };
    let total = match store.count_requests(&filter) {
        Ok(t) => t,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
    };
    (
        StatusCode::OK,
        Json(json!({ "success": true, "content": content, "total": total })),
    )
        .into_response()
}

pub async fn get_request_logs_usage(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let filter = UsageFilter {
        categories: parse_csv(&q, "categories"),
        sources: parse_csv(&q, "sources"),
        models: parse_csv(&q, "models"),
        since: parse_opt_num(&q, "since"),
        until: parse_opt_num(&q, "until"),
        success_only: q.get("success").map(|s| s == "1").unwrap_or(false),
    };
    match state
        .request_logs
        .lock()
        .expect("request logs lock")
        .query_usage(&filter)
    {
        Ok(mut map) => {
            map.insert("success".to_string(), Value::Bool(true));
            (StatusCode::OK, Json(Value::Object(map))).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response(),
    }
}

pub async fn get_request_logs_stats(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    match state
        .request_logs
        .lock()
        .expect("request logs lock")
        .storage_stats()
    {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response(),
    }
}

pub async fn get_request_log_by_id(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(id_str): AxumPath<String>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let Ok(id) = id_str.trim().parse::<i64>() else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response();
    };
    match state
        .request_logs
        .lock()
        .expect("request logs lock")
        .get_request(id)
    {
        Ok(Some(entry)) => (
            StatusCode::OK,
            Json(json!({ "success": true, "content": entry })),
        )
            .into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response(),
    }
}

pub async fn delete_request_logs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let _write_guard = match check_active_session(&state, &headers, true, false) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    let mut store = state.request_logs.lock().expect("request logs lock");
    if let Err(e) = store.clear_requests() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response();
    }
    if q.get("usage").map(|s| s == "1").unwrap_or(false) {
        if let Err(e) = store.clear_usage() {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
    }
    (StatusCode::OK, Json(json!({ "success": true }))).into_response()
}
