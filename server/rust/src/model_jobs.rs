use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use reqwest::Method;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, watch, Notify};
use url::Url;

use crate::auth::check_auth;
use crate::chunk_store::now_ms;
use crate::proxy::FORWARD_HEADER_STRIP_LIST;
use crate::state::AppState;

pub const MODEL_JOB_DEFAULT_TIMEOUT_MS: u64 = 600_000;
pub const MODEL_JOB_MAX_TIMEOUT_MS: u64 = 3_600_000;
pub const MODEL_JOB_MAX_JOURNAL_BYTES: usize = 256 * 1024 * 1024;
pub const MODEL_JOB_TAIL_FALLBACK_MS: u64 = 1000;
pub const MODEL_JOB_MAX_RETAINED_TERMINAL: i64 = 50;
pub const MODEL_JOB_MAX_RETAINED_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub const PENDING_SEND_MAX_AGE_MS: i64 = 48 * 60 * 60 * 1000;
const CANCELLED_GENERATION_TTL: Duration = Duration::from_secs(300);
const CANCELLED_GENERATION_CAP: usize = 512;

pub fn normalize_timeout_ms(v: Option<f64>) -> u64 {
    match v {
        Some(n) if n.is_finite() && n > 0.0 => {
            (n.floor() as u64).clamp(1, MODEL_JOB_MAX_TIMEOUT_MS)
        }
        _ => MODEL_JOB_DEFAULT_TIMEOUT_MS,
    }
}

pub fn normalize_upstream_headers(input: Option<&Map<String, Value>>) -> HeaderMap {
    let mut out = HeaderMap::new();
    if let Some(map) = input {
        for (k, v) in map {
            let Some(val_str) = v.as_str() else {
                continue;
            };
            let lower = k.to_ascii_lowercase();
            if FORWARD_HEADER_STRIP_LIST.contains(&lower.as_str()) {
                continue;
            }
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(lower.as_bytes()),
                HeaderValue::from_str(val_str),
            ) {
                out.insert(hn, hv);
            }
        }
    }
    out.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("identity"),
    );
    out
}

#[derive(Default)]
struct Progress {
    bytes: usize,
    aborted: bool,
    finalize_error: Option<String>,
}

struct ActiveJobHandle {
    progress: Mutex<Progress>,
    abort: Notify,
    events: watch::Sender<()>,
}

type ApiError = (StatusCode, Json<Value>);
type JsonResult = Result<Json<Value>, ApiError>;
type CancelledGenerations = HashMap<(String, String), (Option<String>, Instant)>;

fn internal(error: impl std::fmt::Display) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": error.to_string() })),
    )
}

fn not_found() -> ApiError {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "Job not found" })),
    )
}

pub struct ModelJobsManager {
    journal_dir: PathBuf,
    db: Mutex<Connection>,
    active_jobs: Mutex<HashMap<String, Arc<ActiveJobHandle>>>,
    cancelled_generations: Mutex<CancelledGenerations>,
    client: reqwest::Client,
}

impl ModelJobsManager {
    pub fn open_in(save_dir: &Path) -> Result<Arc<Self>, String> {
        let journal_dir = save_dir.join("model-jobs");
        fs::create_dir_all(&journal_dir)
            .map_err(|e| format!("create model-jobs journal dir: {e}"))?;

        let db_path = save_dir.join("model-jobs.db");
        let conn =
            Connection::open(&db_path).map_err(|e| format!("open {}: {e}", db_path.display()))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 5000;
            CREATE TABLE IF NOT EXISTS model_jobs (
                id TEXT PRIMARY KEY,
                chat_id TEXT NOT NULL,
                generation_id TEXT,
                adapter_kind TEXT,
                model TEXT,
                model_label TEXT,
                target_origin TEXT,
                kind TEXT NOT NULL DEFAULT 'main',
                streaming INTEGER NOT NULL DEFAULT 0,
                input_tokens INTEGER,
                output_tokens INTEGER,
                max_context INTEGER,
                status TEXT NOT NULL,
                upstream_status INTEGER,
                content_type TEXT,
                error TEXT,
                created_at INTEGER NOT NULL,
                ended_at INTEGER,
                bytes INTEGER NOT NULL DEFAULT 0,
                claimed INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_model_jobs_chat ON model_jobs(chat_id, status);
            CREATE TABLE IF NOT EXISTS pending_sends (
                chat_id TEXT NOT NULL,
                char_id TEXT NOT NULL DEFAULT '',
                generation_id TEXT,
                user_message_id TEXT,
                created_at INTEGER NOT NULL,
                PRIMARY KEY (chat_id, char_id)
            );
            ",
        )
        .map_err(|e| format!("init model-jobs schema: {e}"))?;

        let mut columns = conn
            .prepare("PRAGMA table_info(model_jobs)")
            .map_err(|e| e.to_string())?;
        let existing = columns
            .query_map([], |r| r.get::<_, String>(1))
            .and_then(|rows| rows.collect::<rusqlite::Result<HashSet<_>>>())
            .map_err(|e| e.to_string())?;
        drop(columns);
        for (name, definition) in [
            ("kind", "TEXT NOT NULL DEFAULT 'main'"),
            ("model", "TEXT"),
            ("target_origin", "TEXT"),
            ("model_label", "TEXT"),
            ("input_tokens", "INTEGER"),
            ("output_tokens", "INTEGER"),
            ("max_context", "INTEGER"),
            ("char_id", "TEXT"),
        ] {
            if !existing.contains(name) {
                conn.execute(
                    &format!("ALTER TABLE model_jobs ADD COLUMN {name} {definition}"),
                    [],
                )
                .map_err(|e| format!("migrate model_jobs.{name}: {e}"))?;
            }
        }
        let mut ps_cols = conn
            .prepare("PRAGMA table_info(pending_sends)")
            .map_err(|e| e.to_string())?;
        let ps_info = ps_cols
            .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(3)?, r.get::<_, i64>(5)?)))
            .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
            .map_err(|e| e.to_string())?;
        drop(ps_cols);
        let char_col = ps_info.iter().find(|(n, _, _)| n == "char_id");
        let has_msg_col = ps_info.iter().any(|(n, _, _)| n == "user_message_id");
        if char_col.map(|(_, notnull, pk)| *notnull == 0 || *pk == 0).unwrap_or(true) || !has_msg_col {
            let char_expr = if char_col.is_some() { "COALESCE(char_id, '')" } else { "''" };
            let msg_expr = if has_msg_col { "user_message_id" } else { "NULL" };
            let migrate_sql = format!(
                "BEGIN IMMEDIATE;
                 CREATE TABLE pending_sends_v2 (
                     chat_id TEXT NOT NULL,
                     char_id TEXT NOT NULL DEFAULT '',
                     generation_id TEXT,
                     user_message_id TEXT,
                     created_at INTEGER NOT NULL,
                     PRIMARY KEY (chat_id, char_id)
                 );
                 INSERT OR REPLACE INTO pending_sends_v2 (chat_id, char_id, generation_id, user_message_id, created_at)
                 SELECT chat_id, {char_expr}, generation_id, {msg_expr}, created_at FROM pending_sends;
                 DROP TABLE pending_sends;
                 ALTER TABLE pending_sends_v2 RENAME TO pending_sends;
                 COMMIT;"
            );
            if let Err(e) = conn.execute_batch(&migrate_sql) {
                let _ = conn.execute_batch("ROLLBACK;");
                return Err(format!("migrate pending_sends: {e}"));
            }
        }

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .no_deflate()
            .build()
            .map_err(|e| format!("build model-jobs reqwest client: {e}"))?;

        let mgr = Arc::new(Self {
            journal_dir,
            db: Mutex::new(conn),
            active_jobs: Mutex::new(HashMap::new()),
            cancelled_generations: Mutex::new(HashMap::new()),
            client,
        });

        mgr.mark_running_jobs_failed("server restart")
            .map_err(|e| e.to_string())?;
        mgr.db
            .lock()
            .expect("model_jobs db")
            .execute_batch(
                "CREATE UNIQUE INDEX IF NOT EXISTS idx_running_main_chat ON model_jobs(chat_id)
             WHERE kind = 'main' AND status = 'running';
             CREATE UNIQUE INDEX IF NOT EXISTS idx_running_main_char ON model_jobs(char_id)
             WHERE kind = 'main' AND status = 'running' AND char_id IS NOT NULL;",
            )
            .map_err(|e| format!("create model job admission indexes: {e}"))?;
        mgr.cleanup_terminal_jobs().map_err(|e| e.to_string())?;

        let mgr_bg = Arc::downgrade(&mgr);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(10 * 60));
            interval.tick().await;
            loop {
                interval.tick().await;
                let Some(mgr) = mgr_bg.upgrade() else { break };
                if let Err(e) = mgr.cleanup_terminal_jobs() {
                    eprintln!("Model job cleanup failed: {e}");
                }
            }
        });

        Ok(mgr)
    }

    pub fn journal_path(&self, job_id: &str) -> PathBuf {
        self.journal_dir.join(format!("{job_id}.journal"))
    }

    fn record_cancelled_generation(
        &self,
        generation_id: &str,
        chat_id: &str,
        owner_char_id: Option<&str>,
    ) {
        let mut map = self
            .cancelled_generations
            .lock()
            .expect("cancelled generations");
        map.retain(|_, (_, at)| at.elapsed() < CANCELLED_GENERATION_TTL);
        let key = (generation_id.to_string(), chat_id.to_string());
        map.remove(&key);
        while map.len() >= CANCELLED_GENERATION_CAP {
            let Some(oldest) = map
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            map.remove(&oldest);
        }
        map.insert(
            key,
            (owner_char_id.map(str::to_string), Instant::now()),
        );
    }

    fn is_generation_cancelled(
        &self,
        generation_id: &str,
        chat_id: &str,
        owner_char_id: Option<&str>,
    ) -> bool {
        let mut map = self
            .cancelled_generations
            .lock()
            .expect("cancelled generations");
        map.retain(|_, (_, at)| at.elapsed() < CANCELLED_GENERATION_TTL);
        let Some((recorded_owner, _)) =
            map.get(&(generation_id.to_string(), chat_id.to_string()))
        else {
            return false;
        };
        recorded_owner.is_none() || recorded_owner.as_deref() == owner_char_id
    }

    pub fn mark_running_jobs_failed(&self, reason: &str) -> rusqlite::Result<usize> {
        self.db.lock().expect("model_jobs db").execute(
            "UPDATE model_jobs SET status = 'failed', error = ?1, ended_at = ?2 WHERE status = 'running'",
            params![reason, now_ms()],
        )
    }

    pub fn cleanup_terminal_jobs(&self) -> rusqlite::Result<()> {
        let now = now_ms();
        let db = self.db.lock().expect("model_jobs db");
        let mut ids = HashSet::new();
        for (query, limit) in [
            ("SELECT id FROM model_jobs WHERE status IN ('done', 'failed', 'aborted')
              AND (claimed = 1 OR kind = 'aux' OR status = 'aborted') AND ended_at < ?1",
                now - MODEL_JOB_MAX_RETAINED_AGE_MS),
            ("SELECT id FROM model_jobs WHERE status IN ('done', 'failed', 'aborted')
              ORDER BY (CASE WHEN claimed = 0 AND kind = 'main' AND status != 'aborted' THEN 0 ELSE 1 END),
              ended_at DESC LIMIT -1 OFFSET ?1", MODEL_JOB_MAX_RETAINED_TERMINAL),
        ] {
            let mut stmt = db.prepare_cached(query)?;
            for id in stmt.query_map([limit], |r| r.get::<_, String>(0))? {
                ids.insert(id?);
            }
        }
        for id in ids {
            if db.execute("DELETE FROM model_jobs WHERE id = ?1", [&id])? != 0 {
                let _ = fs::remove_file(self.journal_path(&id));
            }
        }
        db.execute(
            "DELETE FROM pending_sends WHERE created_at < ?1",
            [now - PENDING_SEND_MAX_AGE_MS],
        )?;
        Ok(())
    }

    fn get_job_row(&self, id: &str) -> Result<JobRow, ApiError> {
        self.db
            .lock()
            .expect("model_jobs db")
            .query_row(
                "SELECT * FROM model_jobs WHERE id = ?1",
                [id],
                JobRow::from_row,
            )
            .optional()
            .map_err(internal)?
            .ok_or_else(not_found)
    }

    fn active(&self, id: &str) -> Option<Arc<ActiveJobHandle>> {
        self.active_jobs
            .lock()
            .expect("active jobs")
            .get(id)
            .cloned()
    }

    fn job_json(&self, row: JobRow) -> Result<Value, ApiError> {
        let mut bytes = None;
        if let Some(handle) = self.active(&row.id) {
            let progress = handle.progress.lock().expect("job progress");
            if let Some(err) = &progress.finalize_error {
                return Err(internal(err));
            }
            bytes = Some(progress.bytes);
        }
        Ok(row.to_json(bytes))
    }

    fn list_jobs_json(&self, filter: &str) -> JsonResult {
        let predicate = match filter {
            "active" => "status = 'running'",
            "unclaimed" => "status IN ('done','failed') AND claimed = 0",
            "snapshot" => "(status = 'running' OR (status IN ('done','failed') AND claimed = 0))",
            _ => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "active=1 or unclaimed=1 filter is required"})),
                ))
            }
        };
        let db = self.db.lock().expect("model_jobs db");
        let mut stmt = db.prepare_cached(&format!(
            "SELECT * FROM model_jobs WHERE kind = 'main' AND {predicate} ORDER BY created_at, rowid"
        )).map_err(internal)?;
        let rows = stmt.query_map([], JobRow::from_row).map_err(internal)?;
        let mut active = Vec::new();
        let mut unclaimed = Vec::new();
        for row in rows {
            let row = row.map_err(internal)?;
            let running = row.status == "running";
            let job = self.job_json(row)?;
            if running {
                active.push(job);
            } else {
                unclaimed.push(job);
            }
        }
        active.reverse();
        Ok(Json(match filter {
            "active" => json!({"jobs":active}),
            "unclaimed" => json!({"jobs":unclaimed}),
            _ => json!({"active":active,"unclaimed":unclaimed}),
        }))
    }

    fn find_by_generation_json(&self, generation_id: &str, chat_id: Option<&str>) -> JsonResult {
        let row_opt = {
            let db = self.db.lock().expect("model_jobs db");
            if let Some(chat) = chat_id {
                db.query_row(
                    "SELECT * FROM model_jobs WHERE generation_id = ?1 AND chat_id = ?2 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                    params![generation_id, chat],
                    JobRow::from_row,
                )
                .optional()
                .map_err(internal)?
            } else {
                db.query_row(
                    "SELECT * FROM model_jobs WHERE generation_id = ?1 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                    [generation_id],
                    JobRow::from_row,
                )
                .optional()
                .map_err(internal)?
            }
        };
        let jobs = match row_opt {
            Some(row) => vec![self.job_json(row)?],
            None => Vec::new(),
        };
        Ok(Json(json!({ "jobs": jobs })))
    }

    pub fn checkpoint_and_close_info(&self) {
        if let Ok(db) = self.db.lock() {
            let _ = db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }
}

struct JobRow {
    id: String,
    chat_id: String,
    char_id: Option<String>,
    generation_id: Option<String>,
    adapter_kind: Option<String>,
    model: Option<String>,
    model_label: Option<String>,
    target_origin: Option<String>,
    kind: String,
    streaming: i64,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    max_context: Option<i64>,
    status: String,
    upstream_status: Option<i64>,
    content_type: Option<String>,
    error: Option<String>,
    created_at: i64,
    ended_at: Option<i64>,
    bytes: i64,
    claimed: i64,
}

impl JobRow {
    fn from_row(r: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            chat_id: r.get("chat_id")?,
            char_id: r.get("char_id")?,
            generation_id: r.get("generation_id")?,
            adapter_kind: r.get("adapter_kind")?,
            model: r.get("model")?,
            model_label: r.get("model_label")?,
            target_origin: r.get("target_origin")?,
            kind: r.get("kind")?,
            streaming: r.get("streaming")?,
            input_tokens: r.get("input_tokens")?,
            output_tokens: r.get("output_tokens")?,
            max_context: r.get("max_context")?,
            status: r.get("status")?,
            upstream_status: r.get("upstream_status")?,
            content_type: r.get("content_type")?,
            error: r.get("error")?,
            created_at: r.get("created_at")?,
            ended_at: r.get("ended_at")?,
            bytes: r.get("bytes")?,
            claimed: r.get("claimed")?,
        })
    }

    fn to_json(&self, active_bytes: Option<usize>) -> Value {
        let mut map = Map::new();
        map.insert("id".to_string(), Value::String(self.id.clone()));
        map.insert("chatId".to_string(), Value::String(self.chat_id.clone()));
        map.insert(
            "generationId".to_string(),
            self.generation_id
                .as_ref()
                .map(|s| Value::String(s.clone()))
                .unwrap_or(Value::Null),
        );
        map.insert(
            "adapterKind".to_string(),
            self.adapter_kind
                .as_ref()
                .map(|s| Value::String(s.clone()))
                .unwrap_or(Value::Null),
        );
        if let Some(id) = &self.char_id {
            map.insert("ownerCharId".into(), json!(id));
        }
        if let Some(m) = &self.model {
            map.insert("model".to_string(), Value::String(m.clone()));
        }
        if let Some(ml) = &self.model_label {
            map.insert("modelLabel".to_string(), Value::String(ml.clone()));
        }
        if let Some(to) = &self.target_origin {
            map.insert("targetOrigin".to_string(), Value::String(to.clone()));
        }
        map.insert("kind".to_string(), Value::String(self.kind.clone()));
        map.insert("streaming".to_string(), Value::Bool(self.streaming != 0));
        map.insert("status".to_string(), Value::String(self.status.clone()));
        map.insert(
            "upstreamStatus".to_string(),
            self.upstream_status
                .map(|n| Value::Number(n.into()))
                .unwrap_or(Value::Null),
        );
        map.insert(
            "contentType".to_string(),
            self.content_type
                .as_ref()
                .map(|s| Value::String(s.clone()))
                .unwrap_or(Value::Null),
        );
        if let Some(err) = &self.error {
            map.insert("error".to_string(), Value::String(err.clone()));
        }
        map.insert(
            "createdAt".to_string(),
            Value::Number(self.created_at.into()),
        );
        if let Some(ea) = self.ended_at {
            map.insert("endedAt".to_string(), Value::Number(ea.into()));
        }
        let b = active_bytes.map(|v| v as i64).unwrap_or(self.bytes);
        map.insert("bytes".to_string(), Value::Number(b.into()));
        if let Some(it) = self.input_tokens {
            map.insert("inputTokens".to_string(), Value::Number(it.into()));
        }
        if let Some(ot) = self.output_tokens {
            map.insert("outputTokens".to_string(), Value::Number(ot.into()));
        }
        if let Some(mc) = self.max_context {
            map.insert("maxContext".to_string(), Value::Number(mc.into()));
        }
        map.insert("claimed".to_string(), Value::Bool(self.claimed != 0));
        Value::Object(map)
    }
}

pub async fn post_model_jobs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> JsonResult {
    check_auth(&state, &headers)?;
    let mgr = &state.model_jobs;

    let chat_id = body
        .get("chatId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if chat_id.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "chatId is required" })),
        ));
    }

    let target_url = body
        .get("targetUrl")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let parsed_target = match Url::parse(&target_url) {
        Ok(u) if u.scheme() == "http" || u.scheme() == "https" => u,
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Invalid target URL" })),
            ));
        }
    };
    let host_no_brackets = parsed_target
        .host_str()
        .unwrap_or("")
        .to_ascii_lowercase()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    if matches!(
        host_no_brackets.as_str(),
        "169.254.169.254" | "::ffff:169.254.169.254" | "::ffff:a9fe:a9fe"
    ) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid target URL" })),
        ));
    }

    let method = body
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or("POST")
        .to_ascii_uppercase();
    if method != "POST" {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid method" })),
        ));
    }

    let body_bytes: Option<Vec<u8>> = match body.get("body") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_bytes().to_vec()),
        Some(_) => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Body must be a string" })),
            ));
        }
    };

    let kind = if body.get("kind").and_then(|v| v.as_str()) == Some("aux") {
        "aux"
    } else {
        "main"
    };

    let target_origin = format!(
        "{}://{}{}{}",
        parsed_target.scheme(),
        parsed_target.host_str().unwrap_or(""),
        parsed_target
            .port()
            .map(|p| format!(":{p}"))
            .unwrap_or_default(),
        parsed_target.path()
    );

    let generation_id = body
        .get("generationId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let adapter_kind = body
        .get("adapterKind")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .map(|s| s.chars().take(128).collect::<String>());
    let model_label = body
        .get("modelLabel")
        .and_then(|v| v.as_str())
        .map(|s| s.chars().take(128).collect::<String>());
    let streaming = body
        .get("streaming")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let input_tokens = body
        .get("inputTokens")
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite())
        .map(|n| n.round().max(0.0) as i64);
    let output_tokens = body
        .get("outputTokens")
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite())
        .map(|n| n.round().max(0.0) as i64);
    let max_context = body
        .get("maxContext")
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite())
        .map(|n| n.round().max(0.0) as i64);
    let timeout_ms = normalize_timeout_ms(body.get("timeoutMs").and_then(|v| v.as_f64()));
    let upstream_headers =
        normalize_upstream_headers(body.get("headers").and_then(|v| v.as_object()));

    let char_id = body
        .get("ownerCharId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let job_id = uuid::Uuid::new_v4().to_string();
    let handle = Arc::new(ActiveJobHandle {
        progress: Mutex::new(Progress::default()),
        abort: Notify::new(),
        events: watch::channel(()).0,
    });
    let file = {
        let mut db = mgr.db.lock().expect("model_jobs db");
        if let Some(gen_id) = generation_id.as_deref().filter(|s| !s.is_empty()) {
            if mgr.is_generation_cancelled(gen_id, &chat_id, char_id) {
                return Err((
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "Generation was already cancelled",
                        "aborted": true
                    })),
                ));
            }
        }
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(internal)?;
        if kind == "main" {
            let existing = tx.query_row(
                "SELECT id, generation_id, chat_id FROM model_jobs
                 WHERE kind = 'main' AND status = 'running' AND (chat_id = ?1 OR char_id = ?2) LIMIT 1",
                params![chat_id, char_id],
                |r| Ok((r.get::<_,String>(0)?, r.get::<_,Option<String>>(1)?, r.get::<_,String>(2)?)),
            ).optional().map_err(internal)?;
            if let Some((id, generation, chat)) = existing {
                return Err((
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error":"A job is already running for this chat or character",
                        "jobId":id, "generationId":generation, "chatId":chat
                    })),
                ));
            }
        }
        tx.execute(
            "INSERT INTO model_jobs (id, chat_id, char_id, generation_id, adapter_kind, model,
             model_label, target_origin, kind, streaming, input_tokens, output_tokens, max_context,
             status, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'running', ?)",
            params![
                job_id,
                chat_id,
                char_id,
                generation_id,
                adapter_kind,
                model,
                model_label,
                target_origin,
                kind,
                streaming,
                input_tokens,
                output_tokens,
                max_context,
                now_ms()
            ],
        )
        .map_err(internal)?;
        // A journal failure rolls back the admission before any reader can discover it.
        let path = mgr.journal_path(&job_id);
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .map_err(|e| internal(format!("Failed to create job journal: {e}")))?;
        if let Err(error) = tx.commit() {
            drop(file);
            let _ = fs::remove_file(path);
            return Err(internal(error));
        }
        mgr.active_jobs
            .lock()
            .expect("active jobs")
            .insert(job_id.clone(), handle.clone());
        file
    };
    tokio::spawn(run_model_job(
        mgr.clone(),
        job_id.clone(),
        file,
        handle,
        target_url,
        upstream_headers,
        body_bytes,
        timeout_ms,
    ));
    Ok(Json(json!({ "jobId": job_id })))
}

#[allow(clippy::too_many_arguments)]
async fn run_model_job(
    mgr: Arc<ModelJobsManager>,
    job_id: String,
    mut file: File,
    handle: Arc<ActiveJobHandle>,
    target_url: String,
    headers: HeaderMap,
    body_bytes: Option<Vec<u8>>,
    timeout_ms: u64,
) {
    let mut req = mgr
        .client
        .request(Method::POST, &target_url)
        .headers(headers);
    if let Some(b) = body_bytes {
        req = req.body(b);
    }
    let idle_timeout = Duration::from_millis(timeout_ms);
    let relay = async {
        let resp = tokio::time::timeout(idle_timeout, req.send())
            .await
            .map_err(|_| format!("Upstream request timed out after {timeout_ms}ms"))?
            .map_err(|e| e.to_string())?;
        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok());
        mgr.db.lock().expect("model_jobs db").execute(
            "UPDATE model_jobs SET upstream_status = ?, content_type = ? WHERE id = ? AND status = 'running'",
            params![resp.status().as_u16(), content_type, job_id],
        ).map_err(|e| e.to_string())?;
        handle.events.send_replace(());
        let mut stream = resp.bytes_stream();
        loop {
            let next_chunk = tokio::time::timeout(idle_timeout, stream.next())
                .await
                .map_err(|_| format!("Upstream request timed out after {timeout_ms}ms"))?;
            let Some(chunk) = next_chunk else {
                break;
            };
            let chunk = chunk.map_err(|e| e.to_string())?;
            let mut progress = handle.progress.lock().expect("job progress");
            if progress.aborted {
                break;
            }
            if chunk.len() > MODEL_JOB_MAX_JOURNAL_BYTES - progress.bytes {
                return Err(format!(
                    "Model job journal exceeded max size ({MODEL_JOB_MAX_JOURNAL_BYTES} bytes)"
                ));
            }
            file.write_all(&chunk).map_err(|e| e.to_string())?;
            progress.bytes += chunk.len();
            handle.events.send_replace(());
        }
        Ok(())
    };
    let outcome = tokio::select! {
        biased;
        // notify_one retains the permit even if cancellation precedes this select.
        _ = handle.abort.notified() => Ok(()),
        result = relay => result,
    };
    drop(file);
    let mut delay = Duration::from_millis(100);
    loop {
        {
            let db = mgr.db.lock().expect("model_jobs db");
            let mut progress = handle.progress.lock().expect("job progress");
            let status = if outcome.is_ok() { "done" } else { "failed" };
            match db.execute(
                "UPDATE model_jobs SET status = ?, error = ?, ended_at = ?, bytes = ?
                 WHERE id = ? AND status = 'running'",
                params![
                    status,
                    outcome.as_ref().err(),
                    now_ms(),
                    progress.bytes,
                    job_id
                ],
            ) {
                Ok(_) => {
                    mgr.active_jobs.lock().expect("active jobs").remove(&job_id);
                    handle.events.send_replace(());
                    break;
                }
                Err(e) => {
                    let message = format!("Failed to finalize model job {job_id}: {e}");
                    eprintln!("{message}");
                    progress.finalize_error = Some(message);
                    handle.events.send_replace(());
                }
            }
        }
        // Keep ownership and expose the persistence error until the database recovers.
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

pub async fn get_model_jobs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> JsonResult {
    check_auth(&state, &headers)?;
    if let Some(gen_id) = query
        .get("generationId")
        .map(String::as_str)
        .filter(|v| !v.is_empty())
    {
        let chat_id = query
            .get("chatId")
            .map(String::as_str)
            .filter(|v| !v.is_empty());
        return state.model_jobs.find_by_generation_json(gen_id, chat_id);
    }
    let filter = if query.get("snapshot").is_some_and(|v| v == "1") {
        "snapshot"
    } else if query.get("active").is_some_and(|v| !v.is_empty()) {
        "active"
    } else if query.get("unclaimed").is_some_and(|v| !v.is_empty()) {
        "unclaimed"
    } else {
        ""
    };
    state.model_jobs.list_jobs_json(filter)
}

pub async fn get_model_job_by_id(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> JsonResult {
    check_auth(&state, &headers)?;
    let mgr = &state.model_jobs;
    mgr.job_json(mgr.get_job_row(&id)?).map(Json)
}

pub async fn get_model_job_stream(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    check_auth(&state, &headers)?;
    let mgr = Arc::clone(&state.model_jobs);
    let mut row = mgr.get_job_row(&id)?;
    let mut events = mgr.active(&id).map(|h| h.events.subscribe());
    if row.status == "running" {
        loop {
            // Subscribe before reading so a header or final update cannot slip past us.
            row = mgr.get_job_row(&id)?;
            if let Some(handle) = mgr.active(&id) {
                if let Some(error) = &handle.progress.lock().expect("job progress").finalize_error {
                    return Err(internal(error));
                }
            }
            if row.status != "running" || row.upstream_status.is_some() {
                break;
            }
            let Some(rx) = events.as_mut() else { break };
            let _ = tokio::time::timeout(
                Duration::from_millis(MODEL_JOB_TAIL_FALLBACK_MS),
                rx.changed(),
            )
            .await;
        }
    }
    let mut resp_headers = HeaderMap::new();
    let ct = row
        .content_type
        .as_deref()
        .unwrap_or("application/octet-stream");
    if let Ok(hv) = HeaderValue::from_str(ct) {
        resp_headers.insert(header::CONTENT_TYPE, hv);
    }
    resp_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    resp_headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    if let Ok(hv) = HeaderValue::from_str(&row.id) {
        resp_headers.insert(HeaderName::from_static("x-model-job-id"), hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&row.status) {
        resp_headers.insert(HeaderName::from_static("x-model-job-status"), hv);
    }
    if let Some(us) = row.upstream_status {
        if let Ok(hv) = HeaderValue::from_str(&us.to_string()) {
            resp_headers.insert(HeaderName::from_static("x-model-job-upstream-status"), hv);
        }
    }

    let mut file = match File::open(mgr.journal_path(&id)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((StatusCode::OK, resp_headers, Body::empty()).into_response());
        }
        Err(e) => return Err(internal(e)),
    };
    let (tx, rx) = mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(16);
    tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            // Observe ownership before reading. A terminal writer has already closed its file.
            let active = mgr.active(&id);
            if let Some(error) = active.as_ref().and_then(|h| {
                h.progress
                    .lock()
                    .expect("job progress")
                    .finalize_error
                    .clone()
            }) {
                let _ = tx.send(Err(std::io::Error::other(error))).await;
                break;
            }
            match file.read(&mut buf) {
                Ok(0) if active.is_none() => break,
                Ok(0) => {
                    let Some(rx) = events.as_mut() else { break };
                    tokio::select! {
                        _ = tx.closed() => break,
                        _ = tokio::time::timeout(Duration::from_millis(MODEL_JOB_TAIL_FALLBACK_MS), rx.changed()) => {}
                    }
                }
                Ok(n) => {
                    if tx
                        .send(Ok(bytes::Bytes::copy_from_slice(&buf[..n])))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    break;
                }
            }
        }
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Ok((StatusCode::OK, resp_headers, Body::from_stream(stream)).into_response())
}

pub async fn post_model_job_claim(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> JsonResult {
    check_auth(&state, &headers)?;
    let parsed_body = serde_json::from_slice::<Value>(&body).ok();
    let claim_reason = parsed_body
        .as_ref()
        .and_then(|v| v.get("reason"))
        .and_then(Value::as_str)
        .map(|s| s.to_string());
    let claim_owner_char_id = parsed_body
        .as_ref()
        .and_then(|v| v.get("ownerCharId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let (kind, chat_id, char_id) = {
        let db = state.model_jobs.db.lock().expect("model_jobs db");
        let row: Option<(String, String, String, Option<String>)> = db
            .query_row(
                "SELECT status, kind, chat_id, char_id FROM model_jobs WHERE id = ?",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(internal)?;
        let Some((status, kind, chat_id, char_id)) = row else {
            return Err(not_found());
        };
        if let Some(handle) = state.model_jobs.active(&id) {
            if let Some(error) = &handle.progress.lock().expect("job progress").finalize_error {
                return Err(internal(error));
            }
        }
        if status == "running" {
            return Err((
                StatusCode::CONFLICT,
                Json(json!({ "error": "Job is still running" })),
            ));
        }
        (kind, chat_id, char_id)
    };
    crate::chat_store::flush_pending_db_for_claim(
        &state,
        kind == "main",
        char_id.as_deref(),
        &chat_id,
        claim_reason.as_deref(),
        claim_owner_char_id.as_deref(),
    )
    .await
    .map_err(|(code, err_code, msg)| {
        let mut body = json!({ "error": msg });
        if let Some(c) = err_code {
            body["code"] = json!(c);
        }
        (code, Json(body))
    })?;

    let db = state.model_jobs.db.lock().expect("model_jobs db");
    if db
        .execute(
            "UPDATE model_jobs SET claimed = 1 WHERE id = ? AND status != 'running'",
            [&id],
        )
        .map_err(internal)?
        == 0
    {
        let exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM model_jobs WHERE id = ?)",
                [&id],
                |r| r.get(0),
            )
            .map_err(internal)?;
        if !exists {
            return Err(not_found());
        }
        if let Some(handle) = state.model_jobs.active(&id) {
            if let Some(error) = &handle.progress.lock().expect("job progress").finalize_error {
                return Err(internal(error));
            }
        }
        return Err((
            StatusCode::CONFLICT,
            Json(json!({ "error": "Job is still running" })),
        ));
    }
    Ok(Json(json!({ "success": true })))
}

fn cancel_or_delete(mgr: &ModelJobsManager, id: &str, delete_terminal: bool) -> JsonResult {
    let mut db = mgr.db.lock().expect("model_jobs db");
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(internal)?;
    let status: String = tx
        .query_row("SELECT status FROM model_jobs WHERE id = ?", [id], |r| {
            r.get(0)
        })
        .optional()
        .map_err(internal)?
        .ok_or_else(not_found)?;
    if status == "running" {
        let handle = mgr.active(id);
        let mut progress = handle
            .as_ref()
            .map(|h| h.progress.lock().expect("job progress"));
        tx.execute(
            "UPDATE model_jobs SET status = 'aborted', ended_at = ?, bytes = ? WHERE id = ?",
            params![now_ms(), progress.as_ref().map_or(0, |p| p.bytes), id],
        )
        .map_err(internal)?;
        tx.commit().map_err(internal)?;
        if let Some(p) = &mut progress {
            p.aborted = true;
            p.finalize_error = None;
        }
        if let Some(h) = &handle {
            h.abort.notify_one();
            h.events.send_replace(());
        }
        return Ok(Json(if delete_terminal {
            json!({"success":true, "aborted":true})
        } else {
            json!({"success":true, "status":"aborted", "aborted":true})
        }));
    }
    if delete_terminal {
        tx.execute("DELETE FROM model_jobs WHERE id = ?", [id])
            .map_err(internal)?;
        tx.commit().map_err(internal)?;
        if let Err(e) = fs::remove_file(mgr.journal_path(id)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!("[ModelJobs] failed to remove journal for {id}: {e}");
            }
        }
        return Ok(Json(json!({"success":true, "deleted":true})));
    }
    Ok(Json(
        json!({"success":true, "status":status, "aborted":false}),
    ))
}

pub async fn post_model_job_cancel(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> JsonResult {
    check_auth(&state, &headers)?;
    cancel_or_delete(&state.model_jobs, &id, false)
}

pub async fn post_model_job_cancel_by_generation(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> JsonResult {
    check_auth(&state, &headers)?;
    let generation_id = body
        .get("generationId")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "generationId and chatId are required" })),
            )
        })?;
    let chat_id = body
        .get("chatId")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "generationId and chatId are required" })),
            )
        })?;
    let owner_char_id = body
        .get("ownerCharId")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty());

    let mgr = &state.model_jobs;
    let aborted_ids = {
        let mut db = mgr.db.lock().expect("model_jobs db");
        mgr.record_cancelled_generation(generation_id, chat_id, owner_char_id);
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(internal)?;
        let ids: Vec<String> = if let Some(char_id) = owner_char_id {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT id FROM model_jobs WHERE status = 'running' AND generation_id = ?1 AND chat_id = ?2 AND char_id = ?3",
                )
                .map_err(internal)?;
            stmt.query_map(params![generation_id, chat_id, char_id], |r| r.get(0))
                .and_then(|rows| rows.collect::<rusqlite::Result<Vec<String>>>())
                .map_err(internal)?
        } else {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT id FROM model_jobs WHERE status = 'running' AND generation_id = ?1 AND chat_id = ?2",
                )
                .map_err(internal)?;
            stmt.query_map(params![generation_id, chat_id], |r| r.get(0))
                .and_then(|rows| rows.collect::<rusqlite::Result<Vec<String>>>())
                .map_err(internal)?
        };
        let ended_at = now_ms();
        for id in &ids {
            let bytes = mgr
                .active(id)
                .map(|h| h.progress.lock().expect("job progress").bytes)
                .unwrap_or(0);
            tx.execute(
                "UPDATE model_jobs SET status = 'aborted', ended_at = ?, bytes = ? WHERE id = ? AND status = 'running'",
                params![ended_at, bytes, id],
            )
            .map_err(internal)?;
        }
        tx.commit().map_err(internal)?;
        ids
    };

    for id in &aborted_ids {
        if let Some(handle) = mgr.active(id) {
            {
                let mut progress = handle.progress.lock().expect("job progress");
                progress.aborted = true;
                progress.finalize_error = None;
            }
            handle.abort.notify_one();
            handle.events.send_replace(());
        }
    }

    Ok(Json(json!({
        "success": true,
        "aborted": aborted_ids.len(),
        "abortedIds": aborted_ids,
    })))
}

pub async fn delete_model_job(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> JsonResult {
    check_auth(&state, &headers)?;
    cancel_or_delete(&state.model_jobs, &id, true)
}

pub async fn post_pending_sends(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> JsonResult {
    check_auth(&state, &headers)?;
    let chat_id = body["chatId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"chatId is required"})),
            )
        })?;
    let owner_char_id = body["ownerCharId"].as_str().filter(|s| !s.is_empty()).unwrap_or("");
    let user_message_id = body["userMessageId"].as_str().filter(|s| !s.is_empty());
    state.model_jobs.db.lock().expect("model_jobs db").execute(
        "INSERT INTO pending_sends (chat_id, char_id, generation_id, user_message_id, created_at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(chat_id, char_id) DO UPDATE SET generation_id = excluded.generation_id, user_message_id = excluded.user_message_id, created_at = excluded.created_at",
        params![chat_id, owner_char_id, body["generationId"].as_str(), user_message_id, now_ms()],
    ).map_err(internal)?;
    Ok(Json(json!({ "success": true })))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingListQuery {
    chat_id: Option<String>,
    owner_char_id: Option<String>,
    generation_id: Option<String>,
    user_message_id: Option<String>,
}

pub async fn get_pending_sends(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<PendingListQuery>,
) -> JsonResult {
    check_auth(&state, &headers)?;
    let chat_filter = query.chat_id.as_deref().filter(|s| !s.is_empty());
    let owner_filter = query.owner_char_id.as_deref();
    let gen_filter = query.generation_id.as_deref().filter(|s| !s.is_empty());
    let msg_filter = query.user_message_id.as_deref().filter(|s| !s.is_empty());
    let db = state.model_jobs.db.lock().expect("model_jobs db");
    let mut stmt = db
        .prepare_cached(
            "SELECT chat_id, generation_id, char_id, user_message_id, created_at
             FROM pending_sends
             WHERE (?1 IS NULL OR chat_id = ?1)
               AND (?2 IS NULL OR char_id = ?2)
               AND (?3 IS NULL OR generation_id = ?3)
               AND (?4 IS NULL OR user_message_id = ?4)
             ORDER BY created_at ASC",
        )
        .map_err(internal)?;
    let pending = stmt
        .query_map(params![chat_filter, owner_filter, gen_filter, msg_filter], |r| {
            let char_id: String = r.get(2)?;
            let owner = (!char_id.is_empty()).then_some(char_id);
            Ok(json!({
                "chatId": r.get::<_, String>(0)?,
                "generationId": r.get::<_, Option<String>>(1)?,
                "ownerCharId": owner,
                "userMessageId": r.get::<_, Option<String>>(3)?,
                "createdAt": r.get::<_, i64>(4)?,
            }))
        })
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(internal)?;
    Ok(Json(json!({"pendingSends":pending})))
}

fn take_pending_send(
    mgr: &ModelJobsManager,
    chat: &str,
    generation: Option<&str>,
    owner_char_id: Option<&str>,
    user_message_id: Option<&str>,
    created_at: Option<i64>,
) -> Result<bool, ApiError> {
    let changed = mgr
        .db
        .lock()
        .expect("model_jobs db")
        .execute(
            "DELETE FROM pending_sends \
             WHERE chat_id = ?1 \
               AND (?2 IS NULL OR (?2 = '' AND (generation_id IS NULL OR generation_id = '')) OR (?2 <> '' AND generation_id = ?2)) \
               AND (?3 IS NULL OR char_id = ?3) \
               AND (?4 IS NULL OR (?4 = '' AND (user_message_id IS NULL OR user_message_id = '')) OR (?4 <> '' AND user_message_id = ?4)) \
               AND (?5 IS NULL OR created_at = ?5)",
            params![chat, generation, owner_char_id, user_message_id, created_at],
        )
        .map_err(internal)?;
    Ok(changed != 0)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingPredicate {
    generation_id: Option<String>,
    owner_char_id: Option<String>,
    user_message_id: Option<String>,
    created_at: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingClaimBody {
    generation_id: Option<String>,
    owner_char_id: Option<String>,
    user_message_id: Option<String>,
    created_at: Option<Value>,
}

fn parse_created_at_str(raw: Option<&str>) -> Result<Option<i64>, ApiError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(v) = s.parse::<i64>() {
            return Ok(Some(v));
        }
    }
    Err((
        StatusCode::BAD_REQUEST,
        Json(json!({"error": "Invalid createdAt"})),
    ))
}

fn parse_created_at_value(raw: Option<&Value>) -> Result<Option<i64>, ApiError> {
    let Some(val) = raw else {
        return Ok(None);
    };
    match val {
        Value::Number(n) => {
            if let Some(v) = n.as_i64().filter(|&v| v >= 0) {
                Ok(Some(v))
            } else {
                Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "Invalid createdAt"})),
                ))
            }
        }
        Value::String(s) => parse_created_at_str(Some(s.as_str())),
        _ => Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Invalid createdAt"})),
        )),
    }
}

pub async fn delete_pending_send(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(chat): AxumPath<String>,
    Query(query): Query<PendingPredicate>,
) -> JsonResult {
    check_auth(&state, &headers)?;
    let created_at = parse_created_at_str(query.created_at.as_deref())?;
    let owner = query.owner_char_id.as_deref();
    let generation = query.generation_id.as_deref();
    let user_msg = query.user_message_id.as_deref();
    take_pending_send(
        &state.model_jobs,
        &chat,
        generation,
        owner,
        user_msg,
        created_at,
    )?;
    Ok(Json(json!({"success":true})))
}

pub async fn post_claim_pending_send(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(chat): AxumPath<String>,
    Query(query): Query<PendingPredicate>,
    body: bytes::Bytes,
) -> JsonResult {
    check_auth(&state, &headers)?;
    // Legacy callers can send an empty body even with a JSON content type.
    let parsed = if body.is_empty() {
        None
    } else {
        Some(serde_json::from_slice::<PendingClaimBody>(&body).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": e.to_string()})),
            )
        })?)
    };
    let query_created_at = parse_created_at_str(query.created_at.as_deref())?;
    let body_created_at = parse_created_at_value(parsed.as_ref().and_then(|p| p.created_at.as_ref()))?;
    if let (Some(from_body), Some(from_query)) = (body_created_at, query_created_at) {
        if from_body != from_query {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"Conflicting createdAt"})),
            ));
        }
    }
    let body_gen = parsed.as_ref().and_then(|p| p.generation_id.clone());
    let query_gen = query.generation_id;
    if let (Some(from_body), Some(from_query)) = (&body_gen, &query_gen) {
        if from_body != from_query {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"Conflicting generationId"})),
            ));
        }
    }
    let body_owner = parsed.as_ref().and_then(|p| p.owner_char_id.clone());
    let query_owner = query.owner_char_id;
    if let (Some(from_body), Some(from_query)) = (&body_owner, &query_owner) {
        if from_body != from_query {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"Conflicting ownerCharId"})),
            ));
        }
    }
    let body_msg = parsed.and_then(|p| p.user_message_id);
    let query_msg = query.user_message_id;
    if let (Some(from_body), Some(from_query)) = (&body_msg, &query_msg) {
        if from_body != from_query {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"Conflicting userMessageId"})),
            ));
        }
    }
    let generation = body_gen.or(query_gen);
    let owner = body_owner.or(query_owner);
    let user_msg = body_msg.or(query_msg);
    let created_at = body_created_at.or(query_created_at);
    let claimed = take_pending_send(
        &state.model_jobs,
        &chat,
        generation.as_deref(),
        owner.as_deref(),
        user_msg.as_deref(),
        created_at,
    )?;
    Ok(Json(json!({"claimed":claimed})))
}
