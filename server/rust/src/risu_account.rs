use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use bytes::Bytes;
use flate2::read::GzDecoder;
use futures_util::stream;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{watch, Mutex as AsyncMutex};
use tokio::task::JoinHandle;
use url::Url;

use crate::auth::{check_active_session_opts, check_auth};
use crate::backup::{encode_backup_entry, import_backup_from_stream, ImportFlagGuard, BACKUP_DISK_HEADROOM};
use crate::chunk_store::now_ms;
use crate::disk_space::check_disk_space;
use crate::http_utils::read_body_bytes;
use crate::http_utils::JSON_TEXT_LIMIT_BYTES;
use crate::risu_save::{decode_risu_save_with_hooks, encode_risu_save_legacy, list_remote_blocks};
use crate::state::AppState;

const DEFAULT_ACCOUNT_URL: &str = "https://sv.risuai.xyz";
const COLD_STORAGE_HEADER: &str = "\u{EF01}COLDSTORAGE\u{EF01}";
const PLUGIN_STORAGE_INDEX_TYPE: &str = "risu-plugin-storage-index";
const DATABASE_KEY: &str = "database/database.bin";
const REQUEST_TIMEOUT_MS: u64 = 120_000;
const MAX_LISTED_MISSING: usize = 200;
const MAX_COLD_ITEM_BYTES: u64 = 512 * 1024 * 1024;
const DISK_RESERVE_BYTES: u64 = 256 * 1024 * 1024;
const RETRY_DELAYS_MS: &[u64] = &[2000, 5000, 15000];
const MAX_RETRY_AFTER_MS: u64 = 60_000;

fn safe_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,199}$").expect("valid regex"))
}

fn hashed_asset_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^([0-9a-f]{64})\.[A-Za-z0-9]+$").expect("valid regex"))
}

fn is_valid_token_format(token: &str) -> bool {
    let len = token.len();
    (8..=4096).contains(&len) && token.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

#[derive(Debug, Default, Clone)]
struct OrderedSet {
    items: Vec<String>,
    seen: HashSet<String>,
}

impl OrderedSet {
    fn insert(&mut self, value: String) -> bool {
        if self.seen.insert(value.clone()) {
            self.items.push(value);
            true
        } else {
            false
        }
    }

    fn len(&self) -> usize {
        self.items.len()
    }

    fn as_slice(&self) -> &[String] {
        &self.items
    }
}

#[derive(Debug, Clone)]
pub struct AccountError {
    status: StatusCode,
    code: Option<String>,
    message: String,
}

impl AccountError {
    fn new(message: impl Into<String>, code: impl Into<String>, status: StatusCode) -> Self {
        Self {
            status,
            code: Some(code.into()),
            message: message.into(),
        }
    }

    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({ "error": self.message, "code": self.code })),
        )
            .into_response()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartedMeta {
    account_id: String,
    started_at: i64,
    summary: Option<Value>,
    files: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StagedMetaFile {
    account_id: Option<String>,
    prepared_at: Option<i64>,
    started_at: Option<i64>,
    summary: Option<Value>,
    files: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct MissingItem {
    kind: String,
    key: String,
    status: u16,
    reason: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct StepProgress {
    done: usize,
    total: usize,
    bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ApplyProgress {
    done: usize,
    total: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct StepsState {
    cold: StepProgress,
    assets: StepProgress,
    apply: Option<ApplyProgress>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PrepareProgress {
    phase: String,
    done: usize,
    total: Option<usize>,
    bytes: u64,
}

#[derive(Debug, Clone)]
struct JobPlan {
    account_id: String,
    assets: OrderedSet,
    cold: OrderedSet,
    plugin_cold: HashSet<String>,
    summary: Value,
    phase: Option<String>,
    steps: Option<StepsState>,
    missing: Vec<MissingItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportState {
    Idle,
    Preparing,
    Ready,
    Downloading,
    Paused,
    NeedsLogin,
    Downloaded,
    Applying,
}

impl ImportState {
    fn as_str(self) -> &'static str {
        match self {
            ImportState::Idle => "idle",
            ImportState::Preparing => "preparing",
            ImportState::Ready => "ready",
            ImportState::Downloading => "downloading",
            ImportState::Paused => "paused",
            ImportState::NeedsLogin => "needs-login",
            ImportState::Downloaded => "downloaded",
            ImportState::Applying => "applying",
        }
    }
}

struct AccountInner {
    generation: u64,
    state: ImportState,
    token: Option<String>,
    job: Option<JobPlan>,
    prepare_progress: Option<PrepareProgress>,
    prepare_abort: Option<watch::Sender<bool>>,
    download_abort: Option<watch::Sender<bool>>,
    cancelling: bool,
    last_error: Option<Value>,
    last_result: Option<Value>,
    next_request_at: Option<Instant>,
    started: Option<StartedMeta>,
}

pub struct RisuAccountManager {
    base_url: String,
    origin: String,
    request_gap_ms: u64,
    save_dir: PathBuf,
    staging_dir: PathBuf,
    assets_dir: PathBuf,
    cold_dir: PathBuf,
    database_path: PathBuf,
    meta_path: PathBuf,
    blocking_flag: Arc<AtomicBool>,
    inner: Mutex<AccountInner>,
    bg_handle: AsyncMutex<Option<JoinHandle<()>>>,
}

impl RisuAccountManager {
    pub fn init(save_dir: &Path, blocking_flag: Arc<AtomicBool>) -> Self {
        let base_url = std::env::var("POCKETRISU_RISU_ACCOUNT_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_ACCOUNT_URL.to_string());

        let origin = Url::parse(&base_url)
            .ok()
            .map(|u| {
                let scheme = u.scheme();
                let host = u.host_str().unwrap_or("sv.risuai.xyz");
                match u.port() {
                    Some(p) => format!("{scheme}://{host}:{p}"),
                    None => format!("{scheme}://{host}"),
                }
            })
            .unwrap_or_else(|| DEFAULT_ACCOUNT_URL.to_string());

        let request_gap_ms = std::env::var("POCKETRISU_RISU_ACCOUNT_GAP_MS")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(|n| n.trunc() as u64)
            .unwrap_or(1000);

        let staging_dir = save_dir.join("account_import_staging");
        let assets_dir = staging_dir.join("assets");
        let cold_dir = staging_dir.join("cold");
        let database_path = staging_dir.join("database.risudat");
        let meta_path = staging_dir.join("meta.json");

        let mut init_state = ImportState::Idle;
        let mut init_started = None;
        let mut init_error = None;

        if let Ok(raw) = fs::read_to_string(&meta_path) {
            if let Ok(meta) = serde_json::from_str::<StagedMetaFile>(&raw) {
                if let Some(started_at) = meta.started_at {
                    init_started = Some(StartedMeta {
                        account_id: meta.account_id.unwrap_or_default(),
                        started_at,
                        summary: meta.summary,
                        files: meta.files,
                    });
                    init_state = ImportState::NeedsLogin;
                    init_error = Some(json!({
                        "message": "The server restarted during the import. Log in again to continue.",
                        "code": "ACCOUNT_IMPORT_INTERRUPTED",
                    }));
                    blocking_flag.store(true, Ordering::SeqCst);
                } else {
                    let _ = fs::remove_dir_all(&staging_dir);
                }
            } else {
                let _ = fs::remove_dir_all(&staging_dir);
            }
        }

        Self {
            base_url,
            origin,
            request_gap_ms,
            save_dir: save_dir.to_path_buf(),
            staging_dir,
            assets_dir,
            cold_dir,
            database_path,
            meta_path,
            blocking_flag,
            inner: Mutex::new(AccountInner {
                generation: 1,
                state: init_state,
                token: None,
                job: None,
                prepare_progress: None,
                prepare_abort: None,
                download_abort: None,
                cancelling: false,
                last_error: init_error,
                last_result: None,
                next_request_at: None,
                started: init_started,
            }),
            bg_handle: AsyncMutex::new(None),
        }
    }

    pub fn config_json(&self) -> Value {
        json!({
            "loginUrl": format!("{}/hub/login", self.base_url),
            "loginOrigin": self.origin,
        })
    }

    pub fn status_json(&self) -> Value {
        let inner = self.inner.lock().expect("account lock");
        let remaining_seconds = match (inner.state, &inner.job) {
            (ImportState::Downloading, Some(job)) => job.steps.as_ref().map(|steps| {
                let rem = steps.cold.total.saturating_sub(steps.cold.done)
                    + steps.assets.total.saturating_sub(steps.assets.done);
                self.estimate_seconds(rem)
            }),
            _ => None,
        };
        let account_id = inner
            .job
            .as_ref()
            .map(|j| j.account_id.clone())
            .or_else(|| inner.started.as_ref().map(|s| s.account_id.clone()));
        let summary = inner
            .job
            .as_ref()
            .map(|j| j.summary.clone())
            .or_else(|| inner.started.as_ref().and_then(|s| s.summary.clone()));
        let missing_count = inner.job.as_ref().map(|j| j.missing.len()).unwrap_or(0);
        let missing: Vec<MissingItem> = inner
            .job
            .as_ref()
            .map(|j| j.missing.iter().take(MAX_LISTED_MISSING).cloned().collect())
            .unwrap_or_default();
        let staged = match (&inner.started, &inner.job) {
            (Some(started), None) => Some(json!({
                "files": self.count_staged_files(),
                "total": started.files,
            })),
            _ => None,
        };

        json!({
            "state": inner.state.as_str(),
            "blocking": inner.started.is_some(),
            "error": inner.last_error,
            "accountId": account_id,
            "summary": summary,
            "progress": inner.prepare_progress,
            "phase": inner.job.as_ref().and_then(|j| j.phase.clone()),
            "steps": inner.job.as_ref().and_then(|j| j.steps.as_ref().and_then(|s| serde_json::to_value(s).ok())),
            "remainingSeconds": remaining_seconds,
            "missingCount": missing_count,
            "missing": missing,
            "result": inner.last_result,
            "staged": staged,
        })
    }

    fn estimate_seconds(&self, requests: usize) -> u64 {
        let per_req_ms = self.request_gap_ms + 700;
        ((requests as u64).saturating_mul(per_req_ms) + 999) / 1000
    }

    fn count_staged_files(&self) -> usize {
        let mut count = 0usize;
        for dir in [&self.assets_dir, &self.cold_dir] {
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        if !name.ends_with(".tmp") {
                            count += 1;
                        }
                    }
                }
            }
        }
        count
    }

    fn set_blocking(&self, blocking: bool) {
        self.blocking_flag.store(blocking, Ordering::SeqCst);
    }

    fn redact(&self, message: &str) -> String {
        let tok_opt = self.inner.lock().expect("account lock").token.clone();
        match tok_opt {
            Some(tok) if !tok.is_empty() => message.replace(&tok, "<token>"),
            _ => message.to_string(),
        }
    }

    fn write_meta_sync(&self, account_id: &str, started: Option<&StartedMeta>) -> Result<(), AccountError> {
        let meta = match started {
            Some(s) => json!({
                "accountId": account_id,
                "preparedAt": now_ms(),
                "startedAt": s.started_at,
                "summary": s.summary,
                "files": s.files,
            }),
            None => json!({
                "accountId": account_id,
                "preparedAt": now_ms(),
            }),
        };
        let bytes = serde_json::to_vec(&meta)
            .map_err(|e| AccountError::new(format!("serialize meta: {e}"), "ACCOUNT_IO_ERROR", StatusCode::INTERNAL_SERVER_ERROR))?;
        write_file_atomic(&self.meta_path, &bytes)
    }

    fn ensure_disk_space(&self, bytes: u64) -> Result<(), AccountError> {
        let req = bytes.saturating_add(DISK_RESERVE_BYTES);
        let (ok, _) = check_disk_space(&self.save_dir, req);
        if !ok {
            return Err(AccountError::new(
                "Not enough free disk space to keep downloading",
                "ACCOUNT_DISK_FULL",
                StatusCode::INSUFFICIENT_STORAGE,
            ));
        }
        Ok(())
    }

    pub async fn start_prepare(
        &self,
        state: Arc<AppState>,
        new_token: Option<String>,
        id_opt: Option<String>,
    ) -> Result<(), AccountError> {
        let token_str = new_token.unwrap_or_default();
        let (gen, abort_tx, abort_rx) = {
            let mut inner = self.inner.lock().expect("account lock");
            if inner.cancelling
                || matches!(
                    inner.state,
                    ImportState::Preparing | ImportState::Downloading | ImportState::Applying
                )
            {
                let why = if inner.cancelling {
                    "cancelling"
                } else {
                    inner.state.as_str()
                };
                return Err(AccountError::new(
                    format!("An account import is {why}"),
                    "ACCOUNT_IMPORT_BUSY",
                    StatusCode::CONFLICT,
                ));
            }
            if inner.started.is_some() && inner.state != ImportState::NeedsLogin {
                return Err(AccountError::new(
                    format!("Cannot log in again while {}", inner.state.as_str()),
                    "ACCOUNT_IMPORT_STATE",
                    StatusCode::CONFLICT,
                ));
            }
            if !is_valid_token_format(&token_str) {
                return Err(AccountError::new(
                    "Invalid RisuAI login token",
                    "ACCOUNT_TOKEN_INVALID",
                    StatusCode::BAD_REQUEST,
                ));
            }

            inner.generation += 1;
            let gen = inner.generation;
            let (tx, rx) = watch::channel(false);
            inner.job = None;
            inner.state = ImportState::Preparing;
            inner.last_error = None;
            inner.last_result = None;
            inner.token = Some(token_str);
            inner.prepare_progress = Some(PrepareProgress {
                phase: "database".to_string(),
                done: 0,
                total: None,
                bytes: 0,
            });
            inner.prepare_abort = Some(tx.clone());
            (gen, tx, rx)
        };
        drop(abort_tx);

        let handle = tokio::spawn(async move {
            let mgr = Arc::clone(&state.risu_account);
            if let Err(err) = mgr.run_prepare(&state, gen, id_opt, abort_rx).await {
                let mut inner = mgr.inner.lock().expect("account lock");
                if inner.generation == gen {
                    let err_val = json!({
                        "message": match inner.token.as_deref() {
                            Some(t) if !t.is_empty() => err.message.replace(t, "<token>"),
                            _ => err.message.clone(),
                        },
                        "code": err.code,
                    });
                    inner.last_error = Some(err_val);
                    inner.prepare_progress = None;
                    inner.prepare_abort = None;
                    inner.token = None;
                    inner.state = if inner.started.is_some() {
                        ImportState::NeedsLogin
                    } else {
                        ImportState::Idle
                    };
                }
            }
        });
        *self.bg_handle.lock().await = Some(handle);
        Ok(())
    }

    async fn run_prepare(
        &self,
        state: &Arc<AppState>,
        gen: u64,
        id_opt: Option<String>,
        mut abort_rx: watch::Receiver<bool>,
    ) -> Result<(), AccountError> {
        let db_res = self
            .with_retry(
                state,
                gen,
                "database",
                &mut abort_rx,
                || self.read_key_req(state, DATABASE_KEY),
                None::<fn(&AccountHttpResponse) -> bool>,
            )
            .await?;

        if db_res.status == 403 {
            return Err(AccountError::new(
                "The RisuAI account rejected the login.",
                "ACCOUNT_LOGIN_FAILED",
                StatusCode::BAD_REQUEST,
            ));
        }
        if db_res.status == 204 {
            return Err(AccountError::new(
                "This RisuAI account has no saved data. Turn on \"Save data in account\" in RisuAI first.",
                "ACCOUNT_NO_DATA",
                StatusCode::BAD_REQUEST,
            ));
        }
        if db_res.status != 200 {
            return Err(unexpected_status("database", db_res.status));
        }

        let started_opt = self.inner.lock().expect("account lock").started.clone();
        let plan = if let Some(ref started) = started_opt {
            self.read_approved_database(started, id_opt.as_deref(), &db_res.body, &abort_rx)?
        } else {
            self.read_account_database(state, gen, id_opt.as_deref(), &db_res.body, &mut abort_rx)
                .await?
        };

        let mut assets = OrderedSet::default();
        let mut skipped_count = 0usize;
        for key in list_account_asset_keys(&plan.db) {
            if safe_name_re().is_match(&key["assets/".len()..]) {
                assets.insert(key);
            } else {
                skipped_count += 1;
            }
        }
        let mut cold = OrderedSet::default();
        for key in list_account_cold_keys(&plan.db) {
            if safe_name_re().is_match(&key) {
                cold.insert(key);
            } else {
                skipped_count += 1;
            }
        }

        if started_opt.is_none() {
            let prev_account = fs::read_to_string(&self.meta_path)
                .ok()
                .and_then(|s| serde_json::from_str::<StagedMetaFile>(&s).ok())
                .and_then(|m| m.account_id);
            if prev_account.as_deref() != Some(plan.account_id.as_str()) {
                let _ = fs::remove_dir_all(&self.staging_dir);
            }
        }
        fs::create_dir_all(&self.assets_dir).map_err(|e| {
            AccountError::new(format!("create assets staging dir: {e}"), "ACCOUNT_IO_ERROR", StatusCode::INTERNAL_SERVER_ERROR)
        })?;
        fs::create_dir_all(&self.cold_dir).map_err(|e| {
            AccountError::new(format!("create cold staging dir: {e}"), "ACCOUNT_IO_ERROR", StatusCode::INTERNAL_SERVER_ERROR)
        })?;

        if started_opt.is_none() {
            let encoded = encode_risu_save_legacy(&plan.db, true).map_err(|e| {
                AccountError::new(format!("encode database: {e}"), "ACCOUNT_IO_ERROR", StatusCode::INTERNAL_SERVER_ERROR)
            })?;
            self.ensure_disk_space(encoded.len() as u64)?;
            write_file_atomic(&self.database_path, &encoded)?;
        }

        let assets_staged = assets
            .as_slice()
            .iter()
            .filter(|k| self.assets_dir.join(&k["assets/".len()..]).exists())
            .count();
        let cold_staged = cold
            .as_slice()
            .iter()
            .filter(|id| self.cold_dir.join(id).exists())
            .count();

        let requests = (assets.len().saturating_sub(assets_staged))
            + (cold.len().saturating_sub(cold_staged));
        let chars_arr = plan
            .db
            .get("characters")
            .and_then(|v| v.as_array())
            .map(|a| a.as_slice())
            .unwrap_or(&[]);
        let total_chats: usize = chars_arr
            .iter()
            .map(|c| {
                c.get("chats")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0)
            })
            .sum();

        let summary = json!({
            "accountId": plan.account_id,
            "characters": chars_arr.len(),
            "chats": total_chats,
            "assets": assets.len(),
            "assetsStaged": assets_staged,
            "cold": cold.len(),
            "coldStaged": cold_staged,
            "skipped": skipped_count,
            "unresolvedRemotes": plan.unresolved_remotes,
            "damaged": plan.damaged_count,
            "damagedNames": plan.damaged_names,
            "estimatedSeconds": self.estimate_seconds(requests),
        });

        let plugin_cold: HashSet<String> = list_account_plugin_cold_keys(&plan.db).into_iter().collect();
        let updated_started = started_opt.map(|mut s| {
            s.summary = Some(summary.clone());
            s
        });
        self.write_meta_sync(&plan.account_id, updated_started.as_ref())?;

        if *abort_rx.borrow() {
            return Err(aborted_err());
        }

        let should_auto_resume = {
            let mut inner = self.inner.lock().expect("account lock");
            if inner.generation != gen {
                return Ok(());
            }
            if let Some(s) = updated_started {
                inner.started = Some(s);
            }
            inner.job = Some(JobPlan {
                account_id: plan.account_id,
                assets,
                cold,
                plugin_cold,
                summary: summary.clone(),
                phase: None,
                steps: None,
                missing: Vec::new(),
            });
            inner.prepare_progress = None;
            inner.prepare_abort = None;
            inner.state = ImportState::Ready;
            inner.started.is_some()
        };

        println!(
            "[AccountImport] Prepared: {} characters, {} assets ({} staged), {} cold items",
            chars_arr.len(),
            summary["assets"],
            assets_staged,
            summary["cold"]
        );

        if should_auto_resume {
            let _ = self.start_download_internal(Arc::clone(state), false).await;
        }
        Ok(())
    }

    async fn read_account_database(
        &self,
        state: &Arc<AppState>,
        gen: u64,
        explicit_id: Option<&str>,
        body: &[u8],
        abort_rx: &mut watch::Receiver<bool>,
    ) -> Result<PreparedDbPlan, AccountError> {
        let remotes = list_remote_blocks(body);
        let mut unresolved_remotes = 0usize;
        let mut resolved_names = HashSet::<String>::new();
        let mut fetched_remotes = HashMap::<String, Vec<u8>>::new();

        for (name, rtype) in remotes {
            if *abort_rx.borrow() {
                return Err(aborted_err());
            }
            if !safe_name_re().is_match(&name)
                || !matches!(rtype, 2 | 7)
                || !resolved_names.insert(name.clone())
            {
                unresolved_remotes += 1;
                continue;
            }
            let key = format!("remotes/{name}.local.bin");
            let label = format!("remote {name}");
            let res = self
                .with_retry(
                    state,
                    gen,
                    &label,
                    abort_rx,
                    || self.read_key_req(state, &key),
                    None::<fn(&AccountHttpResponse) -> bool>,
                )
                .await?;
            {
                let mut inner = self.inner.lock().expect("account lock");
                if let Some(ref mut p) = inner.prepare_progress {
                    p.phase = "remotes".to_string();
                    p.done += 1;
                    p.bytes = p.bytes.saturating_add(res.body.len() as u64);
                }
            }
            if res.status == 403 {
                return Err(login_expired());
            }
            if res.status == 204 {
                unresolved_remotes += 1;
                continue;
            }
            if res.status != 200 {
                return Err(unexpected_status(&label, res.status));
            }
            fetched_remotes.insert(name, res.body);
        }

        if *abort_rx.borrow() {
            return Err(aborted_err());
        }

        let mut damaged_names = Vec::<String>::new();
        let mut resolver = |name: &str, rtype: u8| -> Option<Vec<u8>> {
            if !safe_name_re().is_match(name) || !matches!(rtype, 2 | 7) {
                return None;
            }
            fetched_remotes.remove(name)
        };
        let mut on_err = |name: &str, rtype: u8| {
            let label = if name.is_empty() {
                format!("#{rtype}")
            } else {
                name.to_string()
            };
            damaged_names.push(label);
        };

        let mut db = decode_risu_save_with_hooks(body, Some(&mut resolver), Some(&mut on_err))
            .map_err(|_| {
                AccountError::new(
                    "The RisuAI account database could not be read.",
                    "ACCOUNT_DB_UNREADABLE",
                    StatusCode::UNPROCESSABLE_ENTITY,
                )
            })?;

        if !db.is_object() || !db.get("characters").is_some_and(|c| c.is_array()) {
            return Err(AccountError::new(
                "The RisuAI account database could not be read.",
                "ACCOUNT_DB_UNREADABLE",
                StatusCode::UNPROCESSABLE_ENTITY,
            ));
        }

        let raw_id = explicit_id
            .filter(|s| !s.is_empty())
            .or_else(|| {
                db.get("account")
                    .and_then(|a| a.get("id"))
                    .and_then(|v| v.as_str())
            })
            .unwrap_or("");
        let account_id: String = raw_id.chars().take(100).collect();
        if let Some(obj) = db.as_object_mut() {
            obj.remove("account");
        }

        let damaged_count = damaged_names.len();
        damaged_names.truncate(20);
        Ok(PreparedDbPlan {
            db,
            account_id,
            unresolved_remotes,
            damaged_count,
            damaged_names,
        })
    }

    fn read_approved_database(
        &self,
        started: &StartedMeta,
        explicit_id: Option<&str>,
        body: &[u8],
        abort_rx: &watch::Receiver<bool>,
    ) -> Result<PreparedDbPlan, AccountError> {
        let mut account_id = explicit_id.unwrap_or("").to_string();
        if account_id.is_empty() {
            let mut noop_remote: Option<&mut fn(&str, u8) -> Option<Vec<u8>>> = None;
            let mut noop_err = |_: &str, _: u8| {};
            if let Ok(account_db) =
                decode_risu_save_with_hooks(body, noop_remote.as_deref_mut(), Some(&mut noop_err))
            {
                if let Some(id) = account_db
                    .get("account")
                    .and_then(|a| a.get("id"))
                    .and_then(|v| v.as_str())
                {
                    account_id = id.to_string();
                }
            }
        }
        account_id = account_id.chars().take(100).collect();
        if account_id != started.account_id {
            return Err(AccountError::new(
                "This is not the account the import started with",
                "ACCOUNT_MISMATCH",
                StatusCode::CONFLICT,
            ));
        }

        let staged_raw = fs::read(&self.database_path).map_err(|_| {
            AccountError::new(
                "The downloaded account data cannot be read. Cancel the import and start again.",
                "ACCOUNT_STAGED_UNREADABLE",
                StatusCode::CONFLICT,
            )
        })?;
        let mut noop_remote: Option<&mut fn(&str, u8) -> Option<Vec<u8>>> = None;
        let mut noop_err: Option<&mut fn(&str, u8)> = None;
        let db = decode_risu_save_with_hooks(
            &staged_raw,
            noop_remote.as_deref_mut(),
            noop_err.as_deref_mut(),
        )
        .map_err(|_| {
            AccountError::new(
                "The downloaded account data cannot be read. Cancel the import and start again.",
                "ACCOUNT_STAGED_UNREADABLE",
                StatusCode::CONFLICT,
            )
        })?;

        if *abort_rx.borrow() {
            return Err(aborted_err());
        }
        if !db.is_object() || !db.get("characters").is_some_and(|c| c.is_array()) {
            return Err(AccountError::new(
                "The downloaded account data cannot be read. Cancel the import and start again.",
                "ACCOUNT_STAGED_UNREADABLE",
                StatusCode::CONFLICT,
            ));
        }

        let sum = started.summary.as_ref();
        Ok(PreparedDbPlan {
            db,
            account_id,
            unresolved_remotes: sum
                .and_then(|v| v.get("unresolvedRemotes"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize,
            damaged_count: sum
                .and_then(|v| v.get("damaged"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize,
            damaged_names: sum
                .and_then(|v| v.get("damagedNames"))
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    pub async fn start_download(&self, state: Arc<AppState>) -> Result<(), AccountError> {
        self.start_download_internal(state, true).await
    }

    async fn start_download_internal(
        &self,
        state: Arc<AppState>,
        store_bg_handle: bool,
    ) -> Result<(), AccountError> {
        let (gen, abort_rx) = {
            let mut inner = self.inner.lock().expect("account lock");
            if inner.job.is_none() || !matches!(inner.state, ImportState::Ready | ImportState::Paused)
            {
                return Err(AccountError::new(
                    format!("Cannot start downloading while {}", inner.state.as_str()),
                    "ACCOUNT_IMPORT_STATE",
                    StatusCode::CONFLICT,
                ));
            }
            if inner.token.as_ref().is_none_or(|t| t.is_empty()) {
                return Err(login_expired());
            }

            if inner.started.is_none() {
                let job = inner.job.as_ref().expect("job");
                let next = StartedMeta {
                    account_id: job.account_id.clone(),
                    started_at: now_ms(),
                    summary: Some(job.summary.clone()),
                    files: Some(job.cold.len() + job.assets.len()),
                };
                self.write_meta_sync(&job.account_id, Some(&next))?;
                inner.started = Some(next);
                self.set_blocking(true);
                println!("[AccountImport] Started; PocketRisu is blocked until the import ends");
            }

            let job = inner.job.as_mut().expect("job");
            let cold_total = job.cold.len();
            let assets_total = job.assets.len();
            job.missing.clear();
            job.phase = Some("cold".to_string());
            job.steps = Some(StepsState {
                cold: StepProgress {
                    done: 0,
                    total: cold_total,
                    bytes: 0,
                },
                assets: StepProgress {
                    done: 0,
                    total: assets_total,
                    bytes: 0,
                },
                apply: None,
            });
            inner.state = ImportState::Downloading;
            inner.last_error = None;
            let (tx, rx) = watch::channel(false);
            inner.download_abort = Some(tx);
            (inner.generation, rx)
        };

        let task = async move {
            let mgr = Arc::clone(&state.risu_account);
            if let Err(err) = mgr.run_download(&state, gen, abort_rx).await {
                let mut inner = mgr.inner.lock().expect("account lock");
                if inner.generation != gen
                    || inner
                        .download_abort
                        .as_ref()
                        .is_some_and(|tx| *tx.borrow())
                {
                    return;
                }
                let code = err.code.clone();
                let ev = json!({
                    "message": match inner.token.as_deref() {
                        Some(t) if !t.is_empty() => err.message.replace(t, "<token>"),
                        _ => err.message.clone(),
                    },
                    "code": err.code,
                });
                inner.last_error = Some(ev);
                if code.as_deref() == Some("ACCOUNT_LOGIN_EXPIRED") {
                    inner.token = None;
                    inner.state = ImportState::NeedsLogin;
                } else {
                    inner.state = ImportState::Paused;
                }
                eprintln!("[AccountImport] Download stopped ({}): {}", inner.state.as_str(), err.message);
            }
        };

        if store_bg_handle {
            let handle = tokio::spawn(task);
            *self.bg_handle.lock().await = Some(handle);
        } else {
            tokio::spawn(task);
        }
        Ok(())
    }

    async fn run_download(
        &self,
        state: &Arc<AppState>,
        gen: u64,
        mut abort_rx: watch::Receiver<bool>,
    ) -> Result<(), AccountError> {
        self.download_cold(state, gen, &mut abort_rx).await?;
        {
            let mut inner = self.inner.lock().expect("account lock");
            if inner.generation != gen {
                return Ok(());
            }
            let files_count = inner.job.as_ref().map(|j| j.cold.len() + j.assets.len());
            if let Some(ref mut s) = inner.started {
                s.files = files_count;
                self.write_meta_sync(&s.account_id, Some(s))?;
            }
        }
        self.download_assets(state, gen, &mut abort_rx).await?;

        let should_auto_apply = {
            let mut inner = self.inner.lock().expect("account lock");
            if inner.generation != gen {
                return Ok(());
            }
            inner.state = ImportState::Downloaded;
            let missing_len = inner.job.as_ref().map(|j| j.missing.len()).unwrap_or(0);
            println!("[AccountImport] Downloaded; {missing_len} item(s) missing on the account");
            missing_len == 0
        };

        if should_auto_apply {
            let _ = self.start_apply_internal(Arc::clone(state), false).await;
        }
        Ok(())
    }

    async fn download_cold(
        &self,
        state: &Arc<AppState>,
        gen: u64,
        abort_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), AccountError> {
        let (mut queue, mut seen, plugin_cold) = {
            let inner = self.inner.lock().expect("account lock");
            let Some(ref job) = inner.job else {
                return Ok(());
            };
            let mut list: Vec<String> = job.cold.as_slice().to_vec();
            list.sort_by_key(|id| if job.plugin_cold.contains(id) { 0usize } else { 1usize });
            let seen: HashSet<String> = list.iter().cloned().collect();
            (VecDeque::from(list), seen, job.plugin_cold.clone())
        };

        while let Some(id) = queue.pop_front() {
            if *abort_rx.borrow() {
                return Err(aborted_err());
            }
            let is_plugin = {
                let inner = self.inner.lock().expect("account lock");
                if inner.generation != gen {
                    return Ok(());
                }
                inner
                    .job
                    .as_ref()
                    .map(|j| j.plugin_cold.contains(&id))
                    .unwrap_or_else(|| plugin_cold.contains(&id))
            };

            let cold_file = self.cold_dir.join(&id);
            let mut parsed_item = fs::read(&cold_file)
                .ok()
                .and_then(|b| parse_cold_item(&b))
                .filter(|item| is_valid_cold_item(item, is_plugin));

            if parsed_item.is_none() {
                let _ = fs::remove_file(&cold_file);
                let label = format!("cold {id}");
                let resp = self
                    .with_retry(
                        state,
                        gen,
                        &label,
                        abort_rx,
                        || self.read_cold_req(state, &id),
                        Some(|r: &AccountHttpResponse| {
                            parse_cold_item(&r.body)
                                .is_some_and(|v| is_valid_cold_item(&v, is_plugin))
                        }),
                    )
                    .await?;

                if resp.status == 403 {
                    return Err(login_expired());
                } else if resp.status == 404 {
                    let mut inner = self.inner.lock().expect("account lock");
                    if let Some(ref mut job) = inner.job {
                        job.missing.push(MissingItem {
                            kind: "cold".to_string(),
                            key: id.clone(),
                            status: 404,
                            reason: "not-found".to_string(),
                        });
                    }
                } else if resp.status != 200 {
                    return Err(unexpected_status(&label, resp.status));
                } else if resp.unreadable {
                    let mut inner = self.inner.lock().expect("account lock");
                    if let Some(ref mut job) = inner.job {
                        job.missing.push(MissingItem {
                            kind: "cold".to_string(),
                            key: id.clone(),
                            status: 200,
                            reason: "unreadable".to_string(),
                        });
                    }
                } else {
                    self.ensure_disk_space(resp.body.len() as u64)?;
                    write_file_atomic(&cold_file, &resp.body)?;
                    parsed_item = parse_cold_item(&resp.body);
                    let mut inner = self.inner.lock().expect("account lock");
                    if let Some(ref mut job) = inner.job {
                        if let Some(ref mut steps) = job.steps {
                            steps.cold.bytes = steps.cold.bytes.saturating_add(resp.body.len() as u64);
                        }
                    }
                }
            }

            {
                let mut inner = self.inner.lock().expect("account lock");
                if inner.generation != gen {
                    return Ok(());
                }
                if let Some(ref mut job) = inner.job {
                    if let Some(ref item) = parsed_item {
                        for ref_id in list_plugin_index_cold_keys(item) {
                            if !safe_name_re().is_match(&ref_id) {
                                continue;
                            }
                            job.plugin_cold.insert(ref_id.clone());
                            if seen.insert(ref_id.clone()) {
                                queue.push_back(ref_id.clone());
                                job.cold.insert(ref_id);
                            }
                        }
                        if let Some(ch) = item.get("character") {
                            let mut extra_assets = Vec::new();
                            collect_character_assets(ch, &mut extra_assets);
                            for k in extra_assets {
                                if safe_name_re().is_match(&k["assets/".len()..]) {
                                    job.assets.insert(k);
                                }
                            }
                        }
                    }
                    let assets_len = job.assets.len();
                    if let Some(ref mut steps) = job.steps {
                        steps.cold.done += 1;
                        steps.cold.total = steps.cold.done + queue.len();
                        steps.assets.total = assets_len;
                    }
                }
            }
        }
        Ok(())
    }

    async fn download_assets(
        &self,
        state: &Arc<AppState>,
        gen: u64,
        abort_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), AccountError> {
        let keys = {
            let mut inner = self.inner.lock().expect("account lock");
            let Some(ref mut job) = inner.job else {
                return Ok(());
            };
            let list = job.assets.as_slice().to_vec();
            job.phase = Some("assets".to_string());
            if let Some(ref mut steps) = job.steps {
                steps.assets = StepProgress {
                    done: 0,
                    total: list.len(),
                    bytes: 0,
                };
            }
            list
        };

        for key in keys {
            if *abort_rx.borrow() {
                return Err(aborted_err());
            }
            let name = &key["assets/".len()..];
            let asset_file = self.assets_dir.join(name);
            let staged_ok = hashed_asset_re()
                .captures(name)
                .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
                .is_some_and(|expected_hash| {
                    fs::read(&asset_file)
                        .ok()
                        .is_some_and(|bytes| sha256_hex(&bytes) == expected_hash)
                });

            if staged_ok {
                let mut inner = self.inner.lock().expect("account lock");
                if let Some(ref mut job) = inner.job {
                    if let Some(ref mut steps) = job.steps {
                        steps.assets.done += 1;
                    }
                }
                continue;
            }

            let _ = fs::remove_file(&asset_file);
            let expected_hash = hashed_asset_re()
                .captures(name)
                .and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
            let label = format!("asset {name}");

            let resp = self
                .with_retry(
                    state,
                    gen,
                    &label,
                    abort_rx,
                    || self.read_key_req(state, &key),
                    Some(|r: &AccountHttpResponse| match &expected_hash {
                        Some(h) => sha256_hex(&r.body) == *h,
                        None => true,
                    }),
                )
                .await?;

            if resp.status == 403 {
                return Err(login_expired());
            } else if resp.status == 204 {
                let mut inner = self.inner.lock().expect("account lock");
                if let Some(ref mut job) = inner.job {
                    job.missing.push(MissingItem {
                        kind: "asset".to_string(),
                        key: key.clone(),
                        status: 204,
                        reason: "not-found".to_string(),
                    });
                }
            } else if resp.status != 200 {
                return Err(unexpected_status(&label, resp.status));
            } else if resp.unreadable {
                let mut inner = self.inner.lock().expect("account lock");
                if let Some(ref mut job) = inner.job {
                    job.missing.push(MissingItem {
                        kind: "asset".to_string(),
                        key: key.clone(),
                        status: 200,
                        reason: "unreadable".to_string(),
                    });
                }
            } else {
                self.ensure_disk_space(resp.body.len() as u64)?;
                write_file_atomic(&asset_file, &resp.body)?;
                let mut inner = self.inner.lock().expect("account lock");
                if let Some(ref mut job) = inner.job {
                    if let Some(ref mut steps) = job.steps {
                        steps.assets.bytes =
                            steps.assets.bytes.saturating_add(resp.body.len() as u64);
                    }
                }
            }

            let mut inner = self.inner.lock().expect("account lock");
            if inner.generation != gen {
                return Ok(());
            }
            if let Some(ref mut job) = inner.job {
                if let Some(ref mut steps) = job.steps {
                    steps.assets.done += 1;
                }
            }
        }
        Ok(())
    }

    pub async fn start_apply(&self, state: Arc<AppState>) -> Result<(), AccountError> {
        self.start_apply_internal(state, true).await
    }

    async fn start_apply_internal(
        &self,
        state: Arc<AppState>,
        store_bg_handle: bool,
    ) -> Result<(), AccountError> {
        let gen = {
            let mut inner = self.inner.lock().expect("account lock");
            if inner.job.is_none() || inner.state != ImportState::Downloaded {
                return Err(AccountError::new(
                    format!("Nothing downloaded to apply ({})", inner.state.as_str()),
                    "ACCOUNT_IMPORT_STATE",
                    StatusCode::CONFLICT,
                ));
            }
            inner.state = ImportState::Applying;
            inner.last_error = None;
            if let Some(ref mut job) = inner.job {
                job.phase = Some("apply".to_string());
            }
            inner.generation
        };

        let task = async move {
            let mgr = Arc::clone(&state.risu_account);
            let res = mgr.run_apply(&state, gen).await;
            match res {
                Ok((apply_res, missing_len)) => {
                    {
                        let mut inner = mgr.inner.lock().expect("account lock");
                        if inner.generation != gen {
                            return;
                        }
                        inner.last_result = Some(json!({
                            "ok": true,
                            "assetsRestored": apply_res.assets_restored,
                            "coldStorageFailed": apply_res.cold_storage_failed,
                            "pluginStorageColdFailed": apply_res.plugin_storage_cold_failed,
                            "missing": missing_len,
                        }));
                        inner.token = None;
                        inner.job = None;
                        inner.started = None;
                    }
                    let _ = fs::remove_file(&mgr.meta_path);
                    mgr.set_blocking(false);
                    println!("[AccountImport] Applied");
                    let _ = fs::remove_dir_all(&mgr.staging_dir);
                    let mut inner = mgr.inner.lock().expect("account lock");
                    if inner.generation == gen {
                        inner.state = ImportState::Idle;
                    }
                }
                Err(err) => {
                    let mut inner = mgr.inner.lock().expect("account lock");
                    if inner.generation != gen {
                        return;
                    }
                    let ev = json!({
                        "message": match inner.token.as_deref() {
                            Some(t) if !t.is_empty() => err.message.replace(t, "<token>"),
                            _ => err.message.clone(),
                        },
                        "code": err.code,
                    });
                    inner.state = ImportState::Downloaded;
                    inner.last_error = Some(ev);
                    eprintln!("[AccountImport] Apply failed: {}", err.message);
                }
            }
        };

        if store_bg_handle {
            let handle = tokio::spawn(task);
            *self.bg_handle.lock().await = Some(handle);
        } else {
            tokio::spawn(task);
        }
        Ok(())
    }

    async fn run_apply(
        &self,
        state: &Arc<AppState>,
        gen: u64,
    ) -> Result<(crate::backup::ImportResult, usize), AccountError> {
        let Some(_import_guard) = ImportFlagGuard::try_acquire(state) else {
            return Err(AccountError::new(
                "Another import is already in progress",
                "ACCOUNT_IMPORT_BUSY",
                StatusCode::CONFLICT,
            ));
        };

        // Drain earlier accepted storage queue operations before replacing data.
        let _q = state.storage_queue.lock().await;
        drop(_q);

        let (asset_keys, cold_keys, missing_len) = {
            let inner = self.inner.lock().expect("account lock");
            let Some(ref job) = inner.job else {
                return Err(AccountError::new(
                    "Nothing downloaded to apply",
                    "ACCOUNT_IMPORT_STATE",
                    StatusCode::CONFLICT,
                ));
            };
            let missing_set: HashSet<String> = job
                .missing
                .iter()
                .map(|m| format!("{}:{}", m.kind, m.key))
                .collect();
            let assets: Vec<String> = job
                .assets
                .as_slice()
                .iter()
                .filter(|k| !missing_set.contains(&format!("asset:{k}")))
                .cloned()
                .collect();
            let cold: Vec<String> = job
                .cold
                .as_slice()
                .iter()
                .filter(|id| !missing_set.contains(&format!("cold:{id}")))
                .cloned()
                .collect();
            (assets, cold, job.missing.len())
        };

        let mut total_bytes = fs::metadata(&self.database_path).map(|m| m.len()).unwrap_or(0);
        for k in &asset_keys {
            total_bytes = total_bytes.saturating_add(
                fs::metadata(self.assets_dir.join(&k["assets/".len()..]))
                    .map(|m| m.len())
                    .unwrap_or(0),
            );
        }
        for id in &cold_keys {
            total_bytes = total_bytes.saturating_add(
                fs::metadata(self.cold_dir.join(id))
                    .map(|m| m.len())
                    .unwrap_or(0),
            );
        }

        let (ok, _) = check_disk_space(
            &state.save_dir,
            total_bytes.saturating_mul(BACKUP_DISK_HEADROOM),
        );
        if !ok {
            return Err(AccountError::new(
                "Not enough free disk space to apply the import",
                "ACCOUNT_DISK_FULL",
                StatusCode::INSUFFICIENT_STORAGE,
            ));
        }

        {
            let mut inner = self.inner.lock().expect("account lock");
            if let Some(ref mut job) = inner.job {
                if let Some(ref mut steps) = job.steps {
                    steps.apply = Some(ApplyProgress {
                        done: 0,
                        total: total_bytes,
                    });
                }
            }
        }

        enum StageItem {
            Asset(String, PathBuf),
            Cold(String, PathBuf),
            Database(PathBuf),
        }
        let mut plan_items = Vec::with_capacity(asset_keys.len() + cold_keys.len() + 1);
        for k in asset_keys {
            let name = k["assets/".len()..].to_string();
            plan_items.push(StageItem::Asset(name.clone(), self.assets_dir.join(name)));
        }
        for id in cold_keys {
            plan_items.push(StageItem::Cold(format!("coldstorage/{id}"), self.cold_dir.join(id)));
        }
        plan_items.push(StageItem::Database(self.database_path.clone()));

        let data_stream = stream::iter(plan_items).map(|item| -> Result<Bytes, String> {
            match item {
                StageItem::Asset(name, path) | StageItem::Cold(name, path) => {
                    let bytes =
                        fs::read(&path).map_err(|e| format!("read staged {name}: {e}"))?;
                    Ok(Bytes::from(encode_backup_entry(&name, &bytes)))
                }
                StageItem::Database(path) => {
                    let bytes = fs::read(&path)
                        .map_err(|e| format!("read staged database.risudat: {e}"))?;
                    Ok(Bytes::from(encode_backup_entry("database.risudat", &bytes)))
                }
            }
        });

        let import_res = import_backup_from_stream(
            Arc::clone(state),
            data_stream,
            0,
            None,
            |received| {
                let mut inner = self.inner.lock().expect("account lock");
                if inner.generation == gen {
                    if let Some(ref mut job) = inner.job {
                        if let Some(ref mut steps) = job.steps {
                            if let Some(ref mut apply) = steps.apply {
                                apply.done = received;
                            }
                        }
                    }
                }
            },
        )
        .await;

        state.session_lock.revoke_all();

        match import_res {
            Ok(res) => Ok((res, missing_len)),
            Err(err) => Err(AccountError {
                status: StatusCode::BAD_REQUEST,
                code: err.code.map(str::to_string),
                message: err.message,
            }),
        }
    }

    pub async fn cancel(&self) -> Result<(), AccountError> {
        let handle_opt = {
            let mut inner = self.inner.lock().expect("account lock");
            if inner.state == ImportState::Applying || inner.cancelling {
                let why = if inner.cancelling {
                    "cancelling"
                } else {
                    inner.state.as_str()
                };
                return Err(AccountError::new(
                    format!("Cannot cancel while {why}"),
                    "ACCOUNT_IMPORT_BUSY",
                    StatusCode::CONFLICT,
                ));
            }
            inner.generation += 1;
            let _ = fs::remove_file(&self.meta_path);
            inner.started = None;
            self.set_blocking(false);
            if let Some(tx) = inner.prepare_abort.take() {
                let _ = tx.send(true);
            }
            if let Some(tx) = inner.download_abort.take() {
                let _ = tx.send(true);
            }
            inner.job = None;
            inner.prepare_progress = None;
            inner.token = None;
            inner.state = ImportState::Idle;
            inner.last_error = None;
            inner.last_result = None;
            inner.cancelling = true;
            self.bg_handle.try_lock().ok().and_then(|mut g| g.take())
        };

        if let Some(handle) = handle_opt {
            let _ = handle.await;
        }
        let mut bg = self.bg_handle.lock().await;
        if let Some(h) = bg.take() {
            let _ = h.await;
        }
        let _ = fs::remove_dir_all(&self.staging_dir);
        self.inner.lock().expect("account lock").cancelling = false;
        Ok(())
    }

    async fn read_key_req(&self, state: &Arc<AppState>, key: &str) -> Result<AccountHttpResponse, String> {
        let suffix = if key.contains("database") {
            format!("|{}", uuid::Uuid::new_v4())
        } else {
            String::new()
        };
        let path = format!("/api/account/read/{}{}", hex::encode(key.as_bytes()), suffix);
        self.request(state, &path, &[("x-risu-key", key), ("x-risu-save-date", "0")])
            .await
    }

    async fn read_cold_req(&self, state: &Arc<AppState>, id: &str) -> Result<AccountHttpResponse, String> {
        self.request(state, "/hub/account/coldstorage", &[("x-risu-key", id)])
            .await
    }

    async fn request(
        &self,
        state: &Arc<AppState>,
        url_path: &str,
        extra_headers: &[(&str, &str)],
    ) -> Result<AccountHttpResponse, String> {
        let (wait_dur, token_str) = {
            let inner = self.inner.lock().expect("account lock");
            let wait = inner
                .next_request_at
                .and_then(|t| t.checked_duration_since(Instant::now()));
            (wait, inner.token.clone().unwrap_or_default())
        };
        if let Some(dur) = wait_dur {
            tokio::time::sleep(dur).await;
        }

        let full_url = format!("{}{url_path}", self.base_url);
        let mut req = state
            .hub_client
            .get(&full_url)
            .timeout(Duration::from_millis(REQUEST_TIMEOUT_MS))
            .header("x-risu-auth", token_str);
        for (k, v) in extra_headers {
            req = req.header(*k, *v);
        }
        let res = req.send().await;
        {
            let mut inner = self.inner.lock().expect("account lock");
            inner.next_request_at =
                Some(Instant::now() + Duration::from_millis(self.request_gap_ms));
        }
        let resp = res.map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let body = resp.bytes().await.map_err(|e| e.to_string())?.to_vec();
        Ok(AccountHttpResponse {
            status,
            retry_after,
            body,
            unreadable: false,
        })
    }

    async fn with_retry<Fut, Check>(
        &self,
        _state: &Arc<AppState>,
        gen: u64,
        label: &str,
        abort_rx: &mut watch::Receiver<bool>,
        mut send: impl FnMut() -> Fut,
        mut check: Option<Check>,
    ) -> Result<AccountHttpResponse, AccountError>
    where
        Fut: std::future::Future<Output = Result<AccountHttpResponse, String>>,
        Check: FnMut(&AccountHttpResponse) -> bool,
    {
        let mut attempt = 0usize;
        loop {
            if *abort_rx.borrow() || self.inner.lock().expect("account lock").generation != gen {
                return Err(aborted_err());
            }
            let (mut resp_opt, fail_opt, bad_content) = match send().await {
                Ok(r) => {
                    let bad = r.status == 200
                        && check.as_mut().is_some_and(|chk| !chk(&r));
                    (Some(r), None, bad)
                }
                Err(e) => {
                    if *abort_rx.borrow() {
                        return Err(aborted_err());
                    }
                    (None, Some(e), false)
                }
            };

            let status = resp_opt.as_ref().map(|r| r.status).unwrap_or(0);
            let retryable = fail_opt.is_some() || bad_content || status == 429 || status >= 500;
            if !retryable {
                return Ok(resp_opt.expect("response"));
            }

            if attempt >= RETRY_DELAYS_MS.len() {
                if bad_content {
                    let mut r = resp_opt.expect("response");
                    r.unreadable = true;
                    return Ok(r);
                }
                let reason = match fail_opt {
                    Some(msg) => self.redact(&msg),
                    None => format!("HTTP {status}"),
                };
                return Err(AccountError::new(
                    format!("RisuAI account request failed ({label}): {reason}"),
                    "ACCOUNT_REQUEST_FAILED",
                    StatusCode::FAILED_DEPENDENCY,
                ));
            }

            let mut delay = RETRY_DELAYS_MS[attempt];
            attempt += 1;
            if let Some(ra_ms) = resp_opt
                .take()
                .and_then(|r| r.retry_after)
                .and_then(|v| parse_retry_after_ms(&v))
            {
                if ra_ms > MAX_RETRY_AFTER_MS {
                    let mins = (ra_ms + 59_999) / 60_000;
                    return Err(AccountError::new(
                        format!("RisuAI asked to wait {mins} min before more requests"),
                        "ACCOUNT_RATE_LIMITED",
                        StatusCode::FAILED_DEPENDENCY,
                    ));
                }
                delay = delay.max(ra_ms);
            }

            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                _ = abort_rx.changed() => return Err(aborted_err()),
            }
        }
    }
}

struct PreparedDbPlan {
    db: Value,
    account_id: String,
    unresolved_remotes: usize,
    damaged_count: usize,
    damaged_names: Vec<String>,
}

struct AccountHttpResponse {
    status: u16,
    retry_after: Option<String>,
    body: Vec<u8>,
    unreadable: bool,
}

fn login_expired() -> AccountError {
    AccountError::new(
        "The RisuAI account rejected the login. Log in again to continue.",
        "ACCOUNT_LOGIN_EXPIRED",
        StatusCode::CONFLICT,
    )
}

fn unexpected_status(label: &str, status: u16) -> AccountError {
    AccountError::new(
        format!("RisuAI account returned HTTP {status} ({label})"),
        "ACCOUNT_REQUEST_FAILED",
        StatusCode::FAILED_DEPENDENCY,
    )
}

fn aborted_err() -> AccountError {
    AccountError::new("aborted", "ACCOUNT_ABORTED", StatusCode::CONFLICT)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn write_file_atomic(file_path: &Path, data: &[u8]) -> Result<(), AccountError> {
    let parent = file_path.parent().ok_or_else(|| {
        AccountError::new("Invalid staging file path", "ACCOUNT_IO_ERROR", StatusCode::INTERNAL_SERVER_ERROR)
    })?;
    let name = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmp");
    let temp = parent.join(format!("{name}.{}.tmp", std::process::id()));
    fs::write(&temp, data).map_err(|e| {
        let _ = fs::remove_file(&temp);
        AccountError::new(format!("write staged file: {e}"), "ACCOUNT_IO_ERROR", StatusCode::INTERNAL_SERVER_ERROR)
    })?;
    crate::inlays::atomic_rename(&temp, file_path).map_err(|e| {
        let _ = fs::remove_file(&temp);
        AccountError::new(e, "ACCOUNT_IO_ERROR", StatusCode::INTERNAL_SERVER_ERROR)
    })
}

fn parse_retry_after_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(sec) = s.parse::<f64>() {
        if sec.is_finite() && sec >= 0.0 {
            return Some((sec * 1000.0).trunc() as u64);
        }
    }
    let norm = if s.ends_with(" GMT") {
        format!("{} +0000", &s[..s.len() - 4])
    } else {
        s.to_string()
    };
    let dt = chrono::DateTime::parse_from_rfc2822(&norm).ok()?;
    let target_ms = dt.timestamp_millis();
    let diff = target_ms.saturating_sub(now_ms());
    Some(diff.max(0) as u64)
}

fn collect_character_assets(character: &Value, out: &mut Vec<String>) {
    let Some(obj) = character.as_object() else {
        return;
    };
    let push_if_asset = |v: Option<&Value>, out: &mut Vec<String>| {
        if let Some(s) = v.and_then(|x| x.as_str()) {
            if s.starts_with("assets/") {
                out.push(s.to_string());
            }
        }
    };
    push_if_asset(obj.get("image"), out);
    if let Some(emotions) = obj.get("emotionImages").and_then(|v| v.as_array()) {
        for item in emotions {
            push_if_asset(item.get(1), out);
        }
    }
    if obj.get("type").and_then(|v| v.as_str()) == Some("group") {
        return;
    }
    if let Some(add_assets) = obj.get("additionalAssets").and_then(|v| v.as_array()) {
        for item in add_assets {
            push_if_asset(item.get(1), out);
        }
    }
    if let Some(vits_files) = obj
        .get("vits")
        .and_then(|v| v.get("files"))
        .and_then(|v| v.as_object())
    {
        for val in vits_files.values() {
            push_if_asset(Some(val), out);
        }
    }
    if let Some(cc) = obj.get("ccAssets").and_then(|v| v.as_array()) {
        for asset in cc {
            push_if_asset(asset.get("uri"), out);
        }
    }
}

fn add_asset_key(keys: &mut OrderedSet, v: Option<&Value>) {
    if let Some(s) = v.and_then(|x| x.as_str()) {
        if s.starts_with("assets/") {
            keys.insert(s.to_string());
        }
    }
}

pub fn list_account_asset_keys(db: &Value) -> Vec<String> {
    let mut keys = OrderedSet::default();
    add_asset_key(&mut keys, db.get("customBackground"));
    add_asset_key(&mut keys, db.get("userIcon"));
    if let Some(chars) = db.get("characters").and_then(|v| v.as_array()) {
        for ch in chars {
            let mut list = Vec::new();
            collect_character_assets(ch, &mut list);
            for k in list {
                keys.insert(k);
            }
        }
    }
    if let Some(mods) = db.get("modules").and_then(|v| v.as_array()) {
        for m in mods {
            if let Some(assets) = m.get("assets").and_then(|v| v.as_array()) {
                for a in assets {
                    add_asset_key(&mut keys, a.get(1));
                }
            }
            add_asset_key(&mut keys, m.get("icon"));
        }
    }
    if let Some(personas) = db.get("personas").and_then(|v| v.as_array()) {
        for p in personas {
            add_asset_key(&mut keys, p.get("icon"));
            if let Some(emb) = p.get("embeddedModule") {
                if let Some(assets) = emb.get("assets").and_then(|v| v.as_array()) {
                    for a in assets {
                        add_asset_key(&mut keys, a.get(1));
                    }
                }
                add_asset_key(&mut keys, emb.get("icon"));
            }
        }
    }
    if let Some(order) = db.get("characterOrder").and_then(|v| v.as_array()) {
        for item in order {
            add_asset_key(&mut keys, item.get("imgFile"));
        }
    }
    keys.items
}

pub fn list_account_plugin_cold_keys(db: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(pcs) = db.get("pluginCustomStorage").and_then(|v| v.as_object()) else {
        return out;
    };
    if let Some(cp) = pcs.get("_coldplugin").and_then(|v| v.as_object()) {
        for val in cp.values() {
            if let Some(s) = val.as_str() {
                if !s.is_empty() {
                    out.push(s.to_string());
                }
            }
        }
    }
    if let Some(ptr) = pcs.get("_coldpluginIndex").and_then(|v| v.as_str()) {
        if !ptr.is_empty() {
            out.push(ptr.to_string());
        }
    }
    out
}

pub fn list_account_cold_keys(db: &Value) -> Vec<String> {
    let mut keys = OrderedSet::default();
    if let Some(chars) = db.get("characters").and_then(|v| v.as_array()) {
        for ch in chars {
            if !ch.is_object() {
                continue;
            }
            if let Some(cs) = ch.get("coldstorage").and_then(|v| v.as_str()) {
                if !cs.is_empty() {
                    keys.insert(cs.to_string());
                }
                if let Some(chats) = ch.get("coldStoragedChats").and_then(|v| v.as_array()) {
                    for id in chats {
                        if let Some(s) = id.as_str() {
                            if !s.is_empty() {
                                keys.insert(s.to_string());
                            }
                        }
                    }
                }
            }
            if let Some(chats) = ch.get("chats").and_then(|v| v.as_array()) {
                for chat in chats {
                    if let Some(data) = chat
                        .get("message")
                        .and_then(|m| m.get(0))
                        .and_then(|m0| m0.get("data"))
                        .and_then(|v| v.as_str())
                    {
                        if let Some(rest) = data.strip_prefix(COLD_STORAGE_HEADER) {
                            if !rest.is_empty() {
                                keys.insert(rest.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    for k in list_account_plugin_cold_keys(db) {
        keys.insert(k);
    }
    keys.items
}

pub fn is_valid_cold_item(item: &Value, is_plugin_storage: bool) -> bool {
    if is_plugin_storage {
        return true;
    }
    if item.is_array() {
        return true;
    }
    item.as_object()
        .is_some_and(|o| o.contains_key("character") || o.contains_key("message"))
}

pub fn list_plugin_index_cold_keys(item: &Value) -> Vec<String> {
    let Some(obj) = item.as_object() else {
        return Vec::new();
    };
    if obj.get("type").and_then(|v| v.as_str()) != Some(PLUGIN_STORAGE_INDEX_TYPE) {
        return Vec::new();
    }
    let Some(entries) = obj.get("entries").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|e| e.get("l").and_then(|v| v.as_str()))
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

pub fn parse_cold_item(bytes: &[u8]) -> Option<Value> {
    let mut gz = GzDecoder::new(bytes).take(MAX_COLD_ITEM_BYTES + 1);
    let mut dec = Vec::new();
    if gz.read_to_end(&mut dec).is_ok() && (dec.len() as u64) <= MAX_COLD_ITEM_BYTES {
        if let Ok(v) = serde_json::from_slice::<Value>(&dec) {
            return Some(v);
        }
    }
    if let Ok(v) = serde_json::from_slice::<Value>(bytes) {
        return Some(v);
    }
    None
}

use futures_util::StreamExt as _;

async fn read_optional_json(headers: &HeaderMap, body: Body) -> Result<Value, (StatusCode, Json<Value>)> {
    let bytes = read_body_bytes(headers, body, JSON_TEXT_LIMIT_BYTES).await?;
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("Invalid JSON body: {e}") })),
        )
    })
}

pub async fn get_risu_account_config(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    (StatusCode::OK, Json(state.risu_account.config_json())).into_response()
}

pub async fn get_risu_account_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    (StatusCode::OK, Json(state.risu_account.status_json())).into_response()
}

pub async fn post_risu_account_prepare(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let _write_guard = match check_active_session_opts(&state, &headers, true, false, true) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    let body_json = match read_optional_json(&headers, body).await {
        Ok(v) => v,
        Err((c, e)) => return (c, e).into_response(),
    };
    let token = body_json
        .get("token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let id = body_json
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    match state
        .risu_account
        .start_prepare(Arc::clone(&state), token, id)
        .await
    {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(err) => err.into_response(),
    }
}

pub async fn post_risu_account_download(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let _write_guard = match check_active_session_opts(&state, &headers, true, false, true) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    match state.risu_account.start_download(Arc::clone(&state)).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(err) => err.into_response(),
    }
}

pub async fn post_risu_account_cancel(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let _write_guard = match check_active_session_opts(&state, &headers, true, false, true) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    match state.risu_account.cancel().await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(err) => err.into_response(),
    }
}

pub async fn post_risu_account_apply(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let _write_guard = match check_active_session_opts(&state, &headers, true, false, true) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    match state.risu_account.start_apply(Arc::clone(&state)).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(err) => err.into_response(),
    }
}
