use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use regex::Regex;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params_from_iter, Connection};
use serde_json::{json, Value};

use crate::auth::{check_active_session, check_auth};
use crate::chunk_store::now_ms;
use crate::http_utils::read_json_body;
use crate::state::AppState;

pub const MAX_ROWS: usize = 5000;
pub const MAX_DESCRIPTION_BYTES: usize = 10 * 1024;
pub const LOGS_POST_MAX_ENTRIES: usize = 1000;
const ROTATE_EVERY_N_ROWS: usize = 100;
const BACKGROUND_SOURCES: &[&str] = &["console", "uncaught", "promise", "express"];

pub fn server_platform_label() -> &'static str {
    let os_label = match std::env::consts::OS {
        "macos" => "macOS",
        "linux" => "Linux",
        "windows" => "Windows",
        "android" => "Android",
        "freebsd" => "FreeBSD",
        "openbsd" => "OpenBSD",
        other => other,
    };
    static LABEL: OnceLock<String> = OnceLock::new();
    LABEL
        .get_or_init(|| format!("Node · {os_label}"))
        .as_str()
}

fn mask_rules() -> &'static [(Regex, &'static str)] {
    static RULES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    RULES.get_or_init(|| {
        let defs: &[(&str, &str)] = &[
            (
                r"eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+",
                "[REDACTED_JWT]",
            ),
            (
                r#"(?i)"((?:x-)?api[-_]?key)"\s*:\s*"[^"]*""#,
                r#""${1}":"[REDACTED_API_KEY]""#,
            ),
            (
                r#"(?i)"authorization"\s*:\s*"[^"]*""#,
                r#""authorization":"[REDACTED_TOKEN]""#,
            ),
            (
                r"(?i)Bearer\s+[A-Za-z0-9_.\-+/=]{10,}",
                "Bearer [REDACTED_TOKEN]",
            ),
            (
                r#"(?i)([?&](?:api[-_]?key|key|token|access[-_]?token|auth(?:[-_]?key)?|sig|signature)=)[^&#\s"'<>]+"#,
                "${1}[REDACTED_API_KEY]",
            ),
            (
                r"(?i)(Authorization\s*[:=]\s*)[^\s,;)}{&#]+",
                "${1}[REDACTED_TOKEN]",
            ),
            (
                r#"(?i)((?:x-goog-|x-)?api[-_]?key\s*[:=]\s*)['"]?[^'"\s,;)}{&#]+"#,
                "${1}[REDACTED_API_KEY]",
            ),
            (
                r#"(?i)"(x-goog-api-key|x-goog-iam-authorization-token)"\s*:\s*"[^"]*""#,
                r#""${1}":"[REDACTED_API_KEY]""#,
            ),
            (
                r#"(?i)"(x-amz-security-token|x-amz-credential|x-amz-signature)"\s*:\s*"[^"]*""#,
                r#""${1}":"[REDACTED_TOKEN]""#,
            ),
            (
                r#"(?i)"(cookie|set-cookie)"\s*:\s*"[^"]*""#,
                r#""${1}":"[REDACTED_COOKIE]""#,
            ),
            (
                r#"(?i)"([a-z0-9_-]*(?:secret|password|passwd|private[-_]?key|access[-_]?token|refresh[-_]?token|auth[-_]?key|session[-_]?key))"\s*:\s*"[^"]*""#,
                r#""${1}":"[REDACTED]""#,
            ),
            (r"ya29\.[A-Za-z0-9_\-]{20,}", "[REDACTED_TOKEN]"),
            (
                r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----",
                "[REDACTED_PRIVATE_KEY]",
            ),
            (r"sk-ant-[A-Za-z0-9_\-]{20,}", "[REDACTED_API_KEY]"),
            (r"AIza[0-9A-Za-z_\-]{35}", "[REDACTED_API_KEY]"),
            (r"sk-[A-Za-z0-9_\-]{20,}", "[REDACTED_API_KEY]"),
            (
                r#"(?i)([?&](?:api[-_]?key|key|token|access_token|auth)=)[^&\s"'<>]+"#,
                "${1}[REDACTED_API_KEY]",
            ),
        ];
        defs.iter()
            .map(|(pat, rep)| (Regex::new(pat).expect("valid log mask regex"), *rep))
            .collect()
    })
}

pub fn mask_sensitive(input: &str) -> String {
    let mut out = Cow::Borrowed(input);
    for (re, rep) in mask_rules() {
        let replaced = re.replace_all(out.as_ref(), *rep);
        if let Cow::Owned(s) = replaced {
            out = Cow::Owned(s);
        }
    }
    out.into_owned()
}

pub fn char_slice(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

pub fn truncate_utf8_tail(s: &str, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (format!("{}...[truncated]", &s[..end]), true)
}

pub struct LogInsert<'a> {
    pub timestamp: i64,
    pub level: &'a str,
    pub origin: &'a str,
    pub message: &'a str,
    pub description: Option<&'a str>,
    pub source: Option<&'a str>,
    pub count: i64,
    pub platform: Option<&'a str>,
    pub client_id: Option<&'a str>,
    pub user_agent: Option<&'a str>,
}

#[derive(Default)]
pub struct LogFilter {
    pub level: Option<String>,
    pub origin: Option<String>,
    pub since: Option<i64>,
    pub exclude_levels: Vec<String>,
    pub exclude_origins: Vec<String>,
    pub exclude_background: bool,
}

pub struct LogsStore {
    conn: Connection,
    inserted_since_rotate: usize,
}

impl LogsStore {
    pub fn open_in(save_dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(save_dir).map_err(|e| format!("create save dir: {e}"))?;
        let db_path = save_dir.join("logs.db");
        let conn = Connection::open(&db_path).map_err(|e| format!("open logs.db: {e}"))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 5000;
            CREATE TABLE IF NOT EXISTS logs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp INTEGER NOT NULL,
                level TEXT NOT NULL,
                origin TEXT NOT NULL,
                message TEXT NOT NULL,
                description TEXT,
                source TEXT,
                count INTEGER NOT NULL DEFAULT 1,
                platform TEXT,
                client_id TEXT,
                user_agent TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_logs_timestamp ON logs(timestamp DESC);
            CREATE INDEX IF NOT EXISTS idx_logs_level ON logs(level);
            ",
        )
        .map_err(|e| format!("init logs.db schema: {e}"))?;

        let platform = server_platform_label();
        let _ = conn.execute(
            "UPDATE logs SET platform = ?1 WHERE platform LIKE 'Node · %' AND platform != ?1",
            [platform],
        );

        Ok(Self {
            conn,
            inserted_since_rotate: 0,
        })
    }

    pub fn checkpoint_wal(&self) {
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }

    fn insert_one_stmt(&self, entry: &LogInsert<'_>) -> Result<(), String> {
        let level = match entry.level {
            "error" | "warning" | "info" => entry.level,
            _ => "info",
        };
        let origin = if entry.origin == "server" {
            "server"
        } else {
            "client"
        };
        let message = char_slice(&mask_sensitive(&char_slice(entry.message, 4000)), 1000);
        let description = entry.description.map(|d| {
            let sliced = char_slice(d, MAX_DESCRIPTION_BYTES * 2);
            let masked = mask_sensitive(&sliced);
            truncate_utf8_tail(&masked, MAX_DESCRIPTION_BYTES).0
        });
        let source = entry.source.filter(|s| !s.is_empty()).map(|s| char_slice(s, 64));
        let count = if entry.count > 0 { entry.count } else { 1 };
        let platform = entry.platform.filter(|s| !s.is_empty()).map(|s| char_slice(s, 128));
        let client_id = entry.client_id.filter(|s| !s.is_empty()).map(|s| char_slice(s, 64));
        let user_agent = entry
            .user_agent
            .filter(|s| !s.is_empty())
            .map(|s| char_slice(s, 512));

        self.conn
            .prepare_cached(
                "INSERT INTO logs (timestamp, level, origin, message, description, source, count, platform, client_id, user_agent)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )
            .map_err(|e| format!("prepare log insert: {e}"))?
            .execute(rusqlite::params![
                entry.timestamp,
                level,
                origin,
                message,
                description,
                source,
                count,
                platform,
                client_id,
                user_agent,
            ])
            .map_err(|e| format!("insert log: {e}"))?;
        Ok(())
    }

    pub fn add_log_batch(&mut self, entries: &[Value]) -> Result<usize, String> {
        let filtered: Vec<&Value> = entries
            .iter()
            .filter(|e| e.as_object().and_then(|o| o.get("message")).and_then(|m| m.as_str()).is_some())
            .collect();
        if filtered.is_empty() {
            return Ok(0);
        }
        let capped = if filtered.len() > LOGS_POST_MAX_ENTRIES {
            &filtered[filtered.len() - LOGS_POST_MAX_ENTRIES..]
        } else {
            &filtered[..]
        };

        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("begin log tx: {e}"))?;
        let now = now_ms();
        let mut written = 0usize;
        for item in capped {
            let obj = item.as_object().expect("object");
            let ts = obj
                .get("timestamp")
                .and_then(|v| v.as_f64())
                .filter(|n| n.is_finite())
                .map(|n| n.trunc() as i64)
                .unwrap_or(now);
            let level = obj.get("level").and_then(|v| v.as_str()).unwrap_or("info");
            let message = obj.get("message").and_then(|v| v.as_str()).unwrap_or("");
            let description = obj.get("description").and_then(|v| v.as_str());
            let source = obj.get("source").and_then(|v| v.as_str());
            let count = obj
                .get("count")
                .and_then(|v| v.as_i64())
                .filter(|&c| c > 0)
                .unwrap_or(1);
            let platform = obj.get("platform").and_then(|v| v.as_str());
            let client_id = obj.get("clientId").and_then(|v| v.as_str());
            let user_agent = obj.get("userAgent").and_then(|v| v.as_str());

            self.insert_one_stmt(&LogInsert {
                timestamp: ts,
                level,
                origin: "client",
                message,
                description,
                source,
                count,
                platform,
                client_id,
                user_agent,
            })?;
            written += 1;
        }
        tx.commit().map_err(|e| format!("commit log tx: {e}"))?;

        self.inserted_since_rotate += written;
        if self.inserted_since_rotate >= ROTATE_EVERY_N_ROWS {
            self.inserted_since_rotate = 0;
            let _ = self.conn.execute(
                "DELETE FROM logs WHERE id NOT IN (SELECT id FROM logs ORDER BY id DESC LIMIT ?1)",
                [MAX_ROWS as i64],
            );
        }
        Ok(written)
    }

    pub fn query_logs(
        &self,
        filter: &LogFilter,
        before_id: Option<i64>,
        limit: Option<i64>,
    ) -> Result<Vec<Value>, String> {
        let (mut conditions, mut params) = build_filter_where(filter);
        if let Some(bid) = before_id {
            conditions.push("id < ?".to_string());
            params.push(SqlValue::Integer(bid));
        }
        let where_sql = if conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conditions.join(" AND "))
        };
        let lim = limit.unwrap_or(500).clamp(1, 5000);
        params.push(SqlValue::Integer(lim));

        let sql = format!("SELECT id, timestamp, level, origin, message, description, source, count, platform, client_id, user_agent FROM logs {where_sql} ORDER BY id DESC LIMIT ?");
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| format!("prepare query logs: {e}"))?;
        let rows = stmt
            .query_map(params_from_iter(params.iter()), |r| {
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "timestamp": r.get::<_, i64>(1)?,
                    "level": r.get::<_, String>(2)?,
                    "origin": r.get::<_, String>(3)?,
                    "message": r.get::<_, String>(4)?,
                    "description": r.get::<_, Option<String>>(5)?,
                    "source": r.get::<_, Option<String>>(6)?,
                    "count": r.get::<_, i64>(7)?,
                    "platform": r.get::<_, Option<String>>(8)?,
                    "clientId": r.get::<_, Option<String>>(9)?,
                    "userAgent": r.get::<_, Option<String>>(10)?,
                }))
            })
            .map_err(|e| format!("exec query logs: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("collect query logs: {e}"))
    }

    pub fn count_logs(&self, filter: &LogFilter) -> Result<i64, String> {
        let (conditions, params) = build_filter_where(filter);
        let where_sql = if conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conditions.join(" AND "))
        };
        let sql = format!("SELECT COUNT(*) FROM logs {where_sql}");
        self.conn
            .query_row(&sql, params_from_iter(params.iter()), |r| r.get(0))
            .map_err(|e| format!("count logs: {e}"))
    }

    pub fn clear_logs(&mut self) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM logs", [])
            .map_err(|e| format!("clear logs: {e}"))?;
        self.inserted_since_rotate = 0;
        Ok(())
    }
}

fn build_filter_where(filter: &LogFilter) -> (Vec<String>, Vec<SqlValue>) {
    let mut conditions = Vec::new();
    let mut params = Vec::new();
    if let Some(ref level) = filter.level {
        conditions.push("level = ?".to_string());
        params.push(SqlValue::Text(level.clone()));
    }
    if let Some(ref origin) = filter.origin {
        conditions.push("origin = ?".to_string());
        params.push(SqlValue::Text(origin.clone()));
    }
    if let Some(since) = filter.since {
        conditions.push("timestamp >= ?".to_string());
        params.push(SqlValue::Integer(since));
    }
    if !filter.exclude_levels.is_empty() {
        let qs = vec!["?"; filter.exclude_levels.len()].join(",");
        conditions.push(format!("level NOT IN ({qs})"));
        for v in &filter.exclude_levels {
            params.push(SqlValue::Text(v.clone()));
        }
    }
    if !filter.exclude_origins.is_empty() {
        let qs = vec!["?"; filter.exclude_origins.len()].join(",");
        conditions.push(format!("origin NOT IN ({qs})"));
        for v in &filter.exclude_origins {
            params.push(SqlValue::Text(v.clone()));
        }
    }
    if filter.exclude_background {
        let qs = vec!["?"; BACKGROUND_SOURCES.len()].join(",");
        conditions.push(format!("(source IS NULL OR source NOT IN ({qs}))"));
        for s in BACKGROUND_SOURCES {
            params.push(SqlValue::Text((*s).to_string()));
        }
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

fn parse_opt_i64(q: &HashMap<String, String>, key: &str) -> Option<i64> {
    let raw = q.get(key)?.trim();
    if raw.is_empty() {
        return None;
    }
    raw.parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .map(|n| n.trunc() as i64)
}

pub async fn post_logs(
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
    if entries.is_empty() {
        return (StatusCode::OK, Json(json!({ "success": true, "written": 0 }))).into_response();
    }
    if entries.len() > LOGS_POST_MAX_ENTRIES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": format!("too many entries (max {LOGS_POST_MAX_ENTRIES})") })),
        )
            .into_response();
    }

    let res = state
        .logs
        .lock()
        .expect("logs lock")
        .add_log_batch(&entries);
    match res {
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

pub async fn get_logs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let filter = LogFilter {
        level: q.get("level").filter(|s| !s.is_empty()).cloned(),
        origin: q.get("origin").filter(|s| !s.is_empty()).cloned(),
        since: parse_opt_i64(&q, "since"),
        exclude_levels: parse_csv(&q, "exclude_levels"),
        exclude_origins: parse_csv(&q, "exclude_origins"),
        exclude_background: q.get("exclude_background").map(|s| s == "1").unwrap_or(false),
    };
    let before_id = parse_opt_i64(&q, "before_id");
    let limit = parse_opt_i64(&q, "limit").filter(|&n| n != 0);

    let store = state.logs.lock().expect("logs lock");
    let rows = match store.query_logs(&filter, before_id, limit) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e })),
            )
                .into_response();
        }
    };
    let total = match store.count_logs(&filter) {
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
        Json(json!({
            "success": true,
            "content": rows,
            "total": total,
        })),
    )
        .into_response()
}

pub async fn delete_logs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let _write_guard = match check_active_session(&state, &headers, true, false) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    match state.logs.lock().expect("logs lock").clear_logs() {
        Ok(()) => (StatusCode::OK, Json(json!({ "success": true }))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response(),
    }
}
