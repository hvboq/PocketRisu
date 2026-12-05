use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use reqwest::Method;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, Notify};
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

struct ActiveJobHandle {
    aborted: Arc<AtomicBool>,
    abort_notify: Arc<Notify>,
    bytes_written: Arc<AtomicUsize>,
    waiter_notify: Arc<Notify>,
}

pub struct ModelJobsManager {
    save_dir: PathBuf,
    journal_dir: PathBuf,
    db: Mutex<Connection>,
    active_jobs: Mutex<HashMap<String, ActiveJobHandle>>,
    client: reqwest::Client,
}

impl ModelJobsManager {
    pub fn open_in(save_dir: &Path) -> Result<Arc<Self>, String> {
        let journal_dir = save_dir.join("model-jobs");
        fs::create_dir_all(&journal_dir)
            .map_err(|e| format!("create model-jobs journal dir: {e}"))?;

        let db_path = save_dir.join("model-jobs.db");
        let conn = Connection::open(&db_path)
            .map_err(|e| format!("open {}: {e}", db_path.display()))?;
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
                chat_id TEXT PRIMARY KEY,
                generation_id TEXT,
                created_at INTEGER NOT NULL
            );
            ",
        )
        .map_err(|e| format!("init model-jobs schema: {e}"))?;

        for stmt in [
            "ALTER TABLE model_jobs ADD COLUMN kind TEXT NOT NULL DEFAULT 'main'",
            "ALTER TABLE model_jobs ADD COLUMN model TEXT",
            "ALTER TABLE model_jobs ADD COLUMN target_origin TEXT",
            "ALTER TABLE model_jobs ADD COLUMN model_label TEXT",
            "ALTER TABLE model_jobs ADD COLUMN input_tokens INTEGER",
            "ALTER TABLE model_jobs ADD COLUMN output_tokens INTEGER",
            "ALTER TABLE model_jobs ADD COLUMN max_context INTEGER",
        ] {
            let _ = conn.execute(stmt, []);
        }

        let client = reqwest::Client::builder()
            .no_gzip()
            .no_deflate()
            .build()
            .map_err(|e| format!("build model-jobs reqwest client: {e}"))?;

        let mgr = Arc::new(Self {
            save_dir: save_dir.to_path_buf(),
            journal_dir,
            db: Mutex::new(conn),
            active_jobs: Mutex::new(HashMap::new()),
            client,
        });

        mgr.mark_running_jobs_failed("server restart");
        mgr.cleanup_terminal_jobs();

        let mgr_bg = Arc::clone(&mgr);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(10 * 60));
            interval.tick().await;
            loop {
                interval.tick().await;
                mgr_bg.cleanup_terminal_jobs();
            }
        });

        Ok(mgr)
    }

    pub fn journal_path(&self, job_id: &str) -> PathBuf {
        let _ = &self.save_dir;
        self.journal_dir.join(format!("{job_id}.journal"))
    }

    pub fn mark_running_jobs_failed(&self, reason: &str) {
        if let Ok(db) = self.db.lock() {
            let _ = db.execute(
                "UPDATE model_jobs SET status = 'failed', error = ?1, ended_at = ?2 WHERE status = 'running'",
                params![reason, now_ms()],
            );
        }
    }

    pub fn cleanup_terminal_jobs(&self) {
        let now = now_ms();
        let Ok(db) = self.db.lock() else {
            return;
        };
        let mut ids = HashSet::new();
        if let Ok(mut stmt) = db.prepare_cached(
            "SELECT id FROM model_jobs WHERE status IN ('done', 'failed', 'aborted') \
             AND (claimed = 1 OR kind = 'aux' OR status = 'aborted') AND ended_at < ?1",
        ) {
            if let Ok(rows) = stmt.query_map(params![now - MODEL_JOB_MAX_RETAINED_AGE_MS], |r| r.get::<_, String>(0)) {
                for r in rows.flatten() {
                    ids.insert(r);
                }
            }
        }
        if let Ok(mut stmt) = db.prepare_cached(
            "SELECT id FROM model_jobs WHERE status IN ('done', 'failed', 'aborted') \
             ORDER BY (CASE WHEN claimed = 0 AND kind = 'main' AND status != 'aborted' THEN 0 ELSE 1 END) ASC, ended_at DESC \
             LIMIT -1 OFFSET ?1",
        ) {
            if let Ok(rows) = stmt.query_map(params![MODEL_JOB_MAX_RETAINED_TERMINAL], |r| r.get::<_, String>(0)) {
                for r in rows.flatten() {
                    ids.insert(r);
                }
            }
        }
        for id in ids {
            let _ = db.execute("DELETE FROM model_jobs WHERE id = ?1", params![id]);
            let _ = fs::remove_file(self.journal_path(&id));
        }
        let _ = db.execute(
            "DELETE FROM pending_sends WHERE created_at < ?1",
            params![now - PENDING_SEND_MAX_AGE_MS],
        );
    }

    fn get_job_row(&self, job_id: &str) -> Option<JobRow> {
        let db = self.db.lock().ok()?;
        db.query_row(
            "SELECT id, chat_id, generation_id, adapter_kind, model, model_label, target_origin, \
             kind, streaming, input_tokens, output_tokens, max_context, status, upstream_status, \
             content_type, error, created_at, ended_at, bytes, claimed \
             FROM model_jobs WHERE id = ?1",
            params![job_id],
            JobRow::from_row,
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn get_job_json(&self, job_id: &str) -> Option<Value> {
        let row = self.get_job_row(job_id)?;
        let active_bytes = self
            .active_jobs
            .lock()
            .ok()
            .and_then(|m| m.get(job_id).map(|h| h.bytes_written.load(Ordering::Relaxed)));
        Some(row.to_json(active_bytes))
    }

    pub fn list_jobs_json(&self, filter: &str) -> Option<Vec<Value>> {
        let sql = match filter {
            "active" => {
                "SELECT id, chat_id, generation_id, adapter_kind, model, model_label, target_origin, \
                 kind, streaming, input_tokens, output_tokens, max_context, status, upstream_status, \
                 content_type, error, created_at, ended_at, bytes, claimed \
                 FROM model_jobs WHERE status = 'running' AND kind = 'main' ORDER BY created_at DESC"
            }
            "unclaimed" => {
                "SELECT id, chat_id, generation_id, adapter_kind, model, model_label, target_origin, \
                 kind, streaming, input_tokens, output_tokens, max_context, status, upstream_status, \
                 content_type, error, created_at, ended_at, bytes, claimed \
                 FROM model_jobs WHERE status IN ('done', 'failed') AND claimed = 0 AND kind = 'main' ORDER BY created_at ASC"
            }
            _ => return None,
        };
        let db = self.db.lock().ok()?;
        let mut stmt = db.prepare(sql).ok()?;
        let rows: Vec<JobRow> = stmt
            .query_map([], JobRow::from_row)
            .ok()?
            .flatten()
            .collect();
        let active_map: HashMap<String, usize> = self
            .active_jobs
            .lock()
            .ok()
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.bytes_written.load(Ordering::Relaxed)))
                    .collect()
            })
            .unwrap_or_default();
        Some(
            rows.into_iter()
                .map(|r| {
                    let live = active_map.get(&r.id).copied();
                    r.to_json(live)
                })
                .collect(),
        )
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
            id: r.get(0)?,
            chat_id: r.get(1)?,
            generation_id: r.get(2)?,
            adapter_kind: r.get(3)?,
            model: r.get(4)?,
            model_label: r.get(5)?,
            target_origin: r.get(6)?,
            kind: r.get(7)?,
            streaming: r.get(8)?,
            input_tokens: r.get(9)?,
            output_tokens: r.get(10)?,
            max_context: r.get(11)?,
            status: r.get(12)?,
            upstream_status: r.get(13)?,
            content_type: r.get(14)?,
            error: r.get(15)?,
            created_at: r.get(16)?,
            ended_at: r.get(17)?,
            bytes: r.get(18)?,
            claimed: r.get(19)?,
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
        map.insert("createdAt".to_string(), Value::Number(self.created_at.into()));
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
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let mgr = &state.model_jobs;

    let chat_id = body
        .get("chatId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if chat_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "chatId is required" })),
        )
            .into_response();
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
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Invalid target URL" })),
            )
                .into_response();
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
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid target URL" })),
        )
            .into_response();
    }

    let method = body
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or("POST")
        .to_ascii_uppercase();
    if method != "POST" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid method" })),
        )
            .into_response();
    }

    let body_bytes: Option<Vec<u8>> = match body.get("body") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_bytes().to_vec()),
        Some(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Body must be a string" })),
            )
                .into_response();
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
    let upstream_headers = normalize_upstream_headers(body.get("headers").and_then(|v| v.as_object()));

    let job_id = uuid::Uuid::new_v4().to_string();
    {
        let db = mgr.db.lock().expect("model_jobs db");
        if kind == "main" {
            let existing: Option<(String, Option<String>)> = db
                .query_row(
                    "SELECT id, generation_id FROM model_jobs WHERE chat_id = ?1 AND status = 'running' AND kind = 'main' LIMIT 1",
                    params![chat_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .ok()
                .flatten();
            if let Some((eid, egen)) = existing {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "A job is already running for this chat",
                        "jobId": eid,
                        "generationId": egen
                    })),
                )
                    .into_response();
            }
        }
        if let Err(e) = db.execute(
            "INSERT INTO model_jobs (id, chat_id, generation_id, adapter_kind, model, model_label, \
             target_origin, kind, streaming, input_tokens, output_tokens, max_context, status, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'running', ?13)",
            params![
                job_id,
                chat_id,
                generation_id,
                adapter_kind,
                model,
                model_label,
                target_origin,
                kind,
                if streaming { 1 } else { 0 },
                input_tokens,
                output_tokens,
                max_context,
                now_ms()
            ],
        ) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Failed to create job: {e}") })),
            )
                .into_response();
        }
    }

    if let Err(e) = File::create(mgr.journal_path(&job_id)) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Failed to create job journal: {e}") })),
        )
            .into_response();
    }

    let aborted = Arc::new(AtomicBool::new(false));
    let abort_notify = Arc::new(Notify::new());
    let bytes_written = Arc::new(AtomicUsize::new(0));
    let waiter_notify = Arc::new(Notify::new());

    {
        let mut active = mgr.active_jobs.lock().expect("active_jobs");
        active.insert(
            job_id.clone(),
            ActiveJobHandle {
                aborted: Arc::clone(&aborted),
                abort_notify: Arc::clone(&abort_notify),
                bytes_written: Arc::clone(&bytes_written),
                waiter_notify: Arc::clone(&waiter_notify),
            },
        );
    }

    let mgr_run = Arc::clone(mgr);
    let job_id_run = job_id.clone();
    tokio::spawn(async move {
        run_model_job(
            mgr_run,
            job_id_run,
            target_url,
            upstream_headers,
            body_bytes,
            timeout_ms,
            aborted,
            abort_notify,
            bytes_written,
            waiter_notify,
        )
        .await;
    });

    (StatusCode::OK, Json(json!({ "jobId": job_id }))).into_response()
}

#[allow(clippy::too_many_arguments)]
async fn run_model_job(
    mgr: Arc<ModelJobsManager>,
    job_id: String,
    target_url: String,
    headers: HeaderMap,
    body_bytes: Option<Vec<u8>>,
    timeout_ms: u64,
    aborted: Arc<AtomicBool>,
    abort_notify: Arc<Notify>,
    bytes_written: Arc<AtomicUsize>,
    waiter_notify: Arc<Notify>,
) {
    let journal_path = mgr.journal_path(&job_id);
    let mut file_opt = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&journal_path)
        .ok();

    let mut req = mgr.client.request(Method::POST, &target_url).headers(headers);
    if let Some(b) = body_bytes {
        req = req.body(b);
    }

    let timeout_fut = tokio::time::sleep(Duration::from_millis(timeout_ms));
    tokio::pin!(timeout_fut);

    let outcome: Result<(), (bool, String)> = async {
        let mut file = file_opt
            .take()
            .ok_or_else(|| (false, "Failed to open job journal".to_string()))?;

        let resp = tokio::select! {
            r = req.send() => r.map_err(|e| (false, e.to_string()))?,
            _ = abort_notify.notified() => return Err((true, "Model job aborted".to_string())),
            _ = &mut timeout_fut => return Err((false, format!("Upstream request timed out after {timeout_ms}ms"))),
        };

        let upstream_status = resp.status().as_u16() as i64;
        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        if let Ok(db) = mgr.db.lock() {
            let _ = db.execute(
                "UPDATE model_jobs SET upstream_status = ?1, content_type = ?2 WHERE id = ?3",
                params![upstream_status, content_type, job_id],
            );
        }
        waiter_notify.notify_waiters();

        let mut stream = resp.bytes_stream();
        loop {
            if aborted.load(Ordering::Relaxed) {
                return Err((true, "Model job aborted".to_string()));
            }
            let next_item = tokio::select! {
                item = stream.next() => item,
                _ = abort_notify.notified() => return Err((true, "Model job aborted".to_string())),
                _ = &mut timeout_fut => return Err((false, format!("Upstream request timed out after {timeout_ms}ms"))),
            };
            let Some(chunk_res) = next_item else {
                break;
            };
            let chunk = chunk_res.map_err(|e| (false, e.to_string()))?;
            if chunk.is_empty() {
                continue;
            }
            let cur_total = bytes_written.load(Ordering::Relaxed);
            if cur_total + chunk.len() > MODEL_JOB_MAX_JOURNAL_BYTES {
                return Err((
                    false,
                    format!("Model job journal exceeded max size ({MODEL_JOB_MAX_JOURNAL_BYTES} bytes)"),
                ));
            }
            file.write_all(&chunk).map_err(|e| (false, e.to_string()))?;
            file.flush().map_err(|e| (false, e.to_string()))?;
            bytes_written.fetch_add(chunk.len(), Ordering::Relaxed);
            waiter_notify.notify_waiters();
        }
        let _ = file.flush();
        Ok(())
    }
    .await;

    let (status, error_msg) = match outcome {
        Ok(()) => {
            if aborted.load(Ordering::Relaxed) {
                ("aborted", None)
            } else {
                ("done", None)
            }
        }
        Err((is_abort, msg)) => {
            if is_abort || aborted.load(Ordering::Relaxed) {
                ("aborted", None)
            } else {
                ("failed", Some(msg))
            }
        }
    };

    let final_bytes = bytes_written.load(Ordering::Relaxed) as i64;
    if let Ok(db) = mgr.db.lock() {
        let _ = db.execute(
            "UPDATE model_jobs SET status = ?1, error = ?2, ended_at = ?3, bytes = ?4 WHERE id = ?5",
            params![status, error_msg, now_ms(), final_bytes, job_id],
        );
    }
    if let Ok(mut active) = mgr.active_jobs.lock() {
        active.remove(&job_id);
    }
    waiter_notify.notify_waiters();
}

pub async fn get_model_jobs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let filter = if query.contains_key("active") && !query["active"].is_empty() {
        "active"
    } else if query.contains_key("unclaimed") && !query["unclaimed"].is_empty() {
        "unclaimed"
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "active=1 or unclaimed=1 filter is required" })),
        )
            .into_response();
    };
    let jobs = state.model_jobs.list_jobs_json(filter).unwrap_or_default();
    (StatusCode::OK, Json(json!({ "jobs": jobs }))).into_response()
}

pub async fn get_model_job_by_id(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    match state.model_jobs.get_job_json(&id) {
        Some(job) => (StatusCode::OK, Json(job)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Job not found" })),
        )
            .into_response(),
    }
}

pub async fn get_model_job_stream(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let mgr = Arc::clone(&state.model_jobs);
    let mut row = match mgr.get_job_row(&id) {
        Some(r) => r,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Job not found" })),
            )
                .into_response();
        }
    };

    while row.status == "running" && row.upstream_status.is_none() {
        let notify_opt = mgr
            .active_jobs
            .lock()
            .ok()
            .and_then(|m| m.get(&id).map(|h| Arc::clone(&h.waiter_notify)));
        let Some(notify) = notify_opt else {
            break;
        };
        let _ = tokio::time::timeout(Duration::from_millis(25), notify.notified()).await;
        match mgr.get_job_row(&id) {
            Some(r) => row = r,
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "Job not found" })),
                )
                    .into_response();
            }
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

    let journal_path = mgr.journal_path(&id);
    if !journal_path.exists() {
        return (StatusCode::OK, resp_headers, Body::empty()).into_response();
    }

    let (tx, rx) = mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(16);
    tokio::spawn(async move {
        let mut file = match File::open(&journal_path) {
            Ok(f) => f,
            Err(_) => return,
        };
        let mut offset: u64 = 0;
        let mut saw_terminal = false;
        let mut buf = vec![0u8; 64 * 1024];

        loop {
            if file.seek(SeekFrom::Start(offset)).is_err() {
                break;
            }
            match file.read(&mut buf) {
                Ok(n) if n > 0 => {
                    offset += n as u64;
                    let chunk = bytes::Bytes::copy_from_slice(&buf[..n]);
                    if tx.send(Ok(chunk)).await.is_err() {
                        break;
                    }
                    continue;
                }
                Ok(_) => {}
                Err(_) => break,
            }
            if saw_terminal {
                break;
            }
            let notify_opt = mgr
                .active_jobs
                .lock()
                .ok()
                .and_then(|m| m.get(&id).map(|h| Arc::clone(&h.waiter_notify)));
            let Some(notify) = notify_opt else {
                saw_terminal = true;
                continue;
            };
            let _ = tokio::time::timeout(
                Duration::from_millis(MODEL_JOB_TAIL_FALLBACK_MS),
                notify.notified(),
            )
            .await;
        }
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    (StatusCode::OK, resp_headers, Body::from_stream(stream)).into_response()
}

pub async fn post_model_job_claim(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let Some(row) = state.model_jobs.get_job_row(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Job not found" })),
        )
            .into_response();
    };
    if row.status == "running" {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "Job is still running" })),
        )
            .into_response();
    }
    if let Ok(db) = state.model_jobs.db.lock() {
        let _ = db.execute("UPDATE model_jobs SET claimed = 1 WHERE id = ?1", params![id]);
    }
    (StatusCode::OK, Json(json!({ "success": true }))).into_response()
}

pub async fn delete_model_job(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    if state.model_jobs.get_job_row(&id).is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Job not found" })),
        )
            .into_response();
    }
    let active_opt = state
        .model_jobs
        .active_jobs
        .lock()
        .ok()
        .and_then(|m| {
            m.get(&id)
                .map(|h| (Arc::clone(&h.aborted), Arc::clone(&h.abort_notify)))
        });
    if let Some((aborted, notify)) = active_opt {
        aborted.store(true, Ordering::Relaxed);
        notify.notify_waiters();
        return (
            StatusCode::OK,
            Json(json!({ "success": true, "aborted": true })),
        )
            .into_response();
    }
    if let Ok(db) = state.model_jobs.db.lock() {
        let _ = db.execute("DELETE FROM model_jobs WHERE id = ?1", params![id]);
    }
    let _ = fs::remove_file(state.model_jobs.journal_path(&id));
    (
        StatusCode::OK,
        Json(json!({ "success": true, "deleted": true })),
    )
        .into_response()
}

pub async fn post_pending_sends(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let chat_id = body
        .get("chatId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if chat_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "chatId is required" })),
        )
            .into_response();
    }
    let gen_id = body
        .get("generationId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    if let Ok(db) = state.model_jobs.db.lock() {
        let _ = db.execute(
            "INSERT INTO pending_sends (chat_id, generation_id, created_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT(chat_id) DO UPDATE SET generation_id = excluded.generation_id, created_at = excluded.created_at",
            params![chat_id, gen_id, now_ms()],
        );
    }
    (StatusCode::OK, Json(json!({ "success": true }))).into_response()
}

pub async fn get_pending_sends(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let mut pending = Vec::new();
    if let Ok(db) = state.model_jobs.db.lock() {
        if let Ok(mut stmt) = db.prepare_cached(
            "SELECT chat_id, generation_id, created_at FROM pending_sends ORDER BY created_at ASC",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok(json!({
                    "chatId": r.get::<_, String>(0)?,
                    "generationId": r.get::<_, Option<String>>(1)?,
                    "createdAt": r.get::<_, i64>(2)?,
                }))
            }) {
                pending = rows.flatten().collect();
            }
        }
    }
    (StatusCode::OK, Json(json!({ "pendingSends": pending }))).into_response()
}

pub async fn delete_pending_send(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(chat_id): AxumPath<String>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    if let Ok(db) = state.model_jobs.db.lock() {
        let _ = db.execute("DELETE FROM pending_sends WHERE chat_id = ?1", params![chat_id]);
    }
    (StatusCode::OK, Json(json!({ "success": true }))).into_response()
}

pub async fn post_claim_pending_send(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(chat_id): AxumPath<String>,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let changes = state
        .model_jobs
        .db
        .lock()
        .ok()
        .and_then(|db| {
            db.execute("DELETE FROM pending_sends WHERE chat_id = ?1", params![chat_id])
                .ok()
        })
        .unwrap_or(0);
    (StatusCode::OK, Json(json!({ "claimed": changes > 0 }))).into_response()
}
