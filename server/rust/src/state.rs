use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use tokio::sync::Mutex as AsyncMutex;

use crate::asset_manifests::AssetManifestStore;
use crate::auth::{load_or_init_instance_id, load_or_init_jwt_secret, load_or_init_password};
use crate::chat_fingerprint::StoredChat;
use crate::chat_store;
use crate::db::KvDb;
use crate::hash::PatchHashCache;
use crate::inlays;
use crate::logs::LogsStore;
use crate::model_jobs::ModelJobsManager;
use crate::ops_routes::{SupportersCache, TunnelManager};
use crate::proxy_stream::ProxyStreamManager;
use crate::request_logs::RequestLogsStore;
use crate::risu_account::RisuAccountManager;
use crate::session::{IpRateLimiter, SessionLock, SessionStore};

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistFailure {
    pub timestamp: i64,
    pub message: String,
    pub attempted_size: Option<usize>,
    pub source: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnlistedChatPost {
    pub cha_id: String,
    pub chat_id: String,
    pub at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_slot_index: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ObligationLoadState {
    #[default]
    Unloaded,
    Loaded,
    ReadError(String),
}

pub type FullChatStore = HashMap<String, HashMap<String, Arc<StoredChat>>>;

#[derive(Default)]
pub struct DbRuntimeCache {
    pub db_cache: HashMap<String, serde_json::Value>,
    pub db_etag: Option<String>,
    pub full_chat_store: Option<FullChatStore>,
    pub committed_chat_ids: HashSet<String>,
    pub committed_chats_loaded: bool,
    pub pending_activations: HashMap<String, i64>,
    pub pending_activation_slots: HashMap<String, HashMap<String, (i64, usize)>>,
    pub unlisted_chat_posts: HashMap<String, UnlistedChatPost>,
    pub deleted_chat_ids: HashMap<String, i64>,
    pub unlisted_posts_state: ObligationLoadState,
    pub deleted_chats_state: ObligationLoadState,
    pub patch_hash_cache: PatchHashCache,
    pub last_persist_failure: Option<PersistFailure>,
    pub root_persist_failure: Option<PersistFailure>,
    pub last_db_persist_ms: Option<u64>,
    pub save_timer_gens: HashMap<String, u64>,
    pub next_timer_gen: u64,
    pub import_in_progress: bool,
    pub inlay_compress_in_progress: bool,
    pub self_update_in_progress: bool,
    pub restoring_snapshot_key: Option<String>,
    pub pre_import_snapshot_key: Option<String>,
    pub last_backup_time: Option<i64>,
    pub last_snapshot_stamp: i64,
    pub reported_unresolved_archive_chats: HashSet<String>,
}

pub struct SionywTokenCache {
    pub token: Option<String>,
    pub expiry: i64,
}

pub const BACKUP_PATH_CONFIG_KEY: &str = "config/server-backup-path";

pub struct AppState {
    pub cwd: PathBuf,
    pub save_dir: PathBuf,
    pub default_backups_dir: PathBuf,
    pub backups_dir: Mutex<PathBuf>,
    pub inlay_dir: PathBuf,
    pub dist_dir: Option<PathBuf>,
    pub port: u16,
    pub https_mode: bool,
    pub enable_patch_sync: bool,

    pub db: Arc<Mutex<KvDb>>,
    pub logs: Mutex<LogsStore>,
    pub request_logs: Mutex<RequestLogsStore>,
    pub asset_manifests: Mutex<AssetManifestStore>,
    pub storage_queue: Arc<AsyncMutex<()>>,
    pub flush_lock: AsyncMutex<()>,
    pub thumbnail_queue: AsyncMutex<()>,
    pub cache: Mutex<DbRuntimeCache>,

    pub password: Mutex<String>,
    pub jwt_secret: Mutex<String>,
    pub instance_id: String,
    pub sessions: Mutex<SessionStore>,
    pub session_lock: Arc<SessionLock>,
    pub login_limiter: IpRateLimiter,
    pub refresh_limiter: IpRateLimiter,
    pub sionyw_token_cache: AsyncMutex<SionywTokenCache>,

    pub model_jobs: Arc<ModelJobsManager>,
    pub proxy_streams: Arc<ProxyStreamManager>,
    pub proxy_client: reqwest::Client,
    pub hub_client: reqwest::Client,
    pub risu_account: Arc<RisuAccountManager>,
    pub tunnel: Arc<TunnelManager>,
    pub supporters_cache: AsyncMutex<SupportersCache>,

    pub account_import_blocking: Arc<std::sync::atomic::AtomicBool>,
}

impl AppState {
    pub fn init(cwd: PathBuf, dist_dir: Option<PathBuf>, port: u16) -> Result<Arc<Self>, String> {
        Self::init_with_https(cwd, dist_dir, port, false)
    }

    pub fn init_with_https(
        cwd: PathBuf,
        dist_dir: Option<PathBuf>,
        port: u16,
        https_mode: bool,
    ) -> Result<Arc<Self>, String> {
        let save_dir = cwd.join("save");
        let default_backups_dir = cwd.join("backups");
        let inlay_dir = save_dir.join("inlays");
        std::fs::create_dir_all(&save_dir)
            .map_err(|e| format!("create save dir: {e}"))?;

        let kv_db = KvDb::open_in(&save_dir)?;
        let mut backups_dir = read_backups_dir_config(&kv_db, &default_backups_dir);
        if !backups_dir.exists() && std::fs::create_dir_all(&backups_dir).is_err() {
            backups_dir = default_backups_dir.clone();
            let _ = std::fs::create_dir_all(&backups_dir);
        }
        write_backup_path_marker(&save_dir, &backups_dir);
        sweep_stale_backup_tmp(&backups_dir);

        let logs = LogsStore::open_in(&save_dir)?;
        let request_logs = RequestLogsStore::open_in(&save_dir)?;
        let asset_manifests = AssetManifestStore::init(kv_db.conn())?;
        let db_arc = Arc::new(Mutex::new(kv_db));

        let password = load_or_init_password(&save_dir);
        let jwt_secret = load_or_init_jwt_secret(&save_dir)?;
        let instance_id = load_or_init_instance_id(&save_dir)?;
        let sessions = SessionStore::load(&save_dir);
        let session_lock = Arc::new(SessionLock::new(Arc::clone(&db_arc)));
        let model_jobs = ModelJobsManager::open_in(&save_dir)?;
        let proxy_streams = Arc::new(ProxyStreamManager::new());

        let proxy_client = reqwest::Client::builder()
            .build()
            .map_err(|e| format!("build proxy reqwest client: {e}"))?;
        let hub_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("build hub reqwest client: {e}"))?;

        let account_import_blocking = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let risu_account = Arc::new(RisuAccountManager::init(
            &save_dir,
            Arc::clone(&account_import_blocking),
        ));
        let tunnel = Arc::new(TunnelManager::new());

        let state = Arc::new(Self {
            cwd,
            save_dir: save_dir.clone(),
            default_backups_dir,
            backups_dir: Mutex::new(backups_dir),
            inlay_dir: inlay_dir.clone(),
            dist_dir,
            port,
            https_mode,
            enable_patch_sync: true,
            db: db_arc,
            logs: Mutex::new(logs),
            request_logs: Mutex::new(request_logs),
            asset_manifests: Mutex::new(asset_manifests),
            storage_queue: Arc::new(AsyncMutex::new(())),
            flush_lock: AsyncMutex::new(()),
            thumbnail_queue: AsyncMutex::new(()),
            cache: Mutex::new(DbRuntimeCache::default()),
            password: Mutex::new(password),
            jwt_secret: Mutex::new(jwt_secret),
            instance_id,
            sessions: Mutex::new(sessions),
            session_lock,
            login_limiter: IpRateLimiter::new(Duration::from_secs(30), 10),
            refresh_limiter: IpRateLimiter::new(Duration::from_secs(30), 30),
            sionyw_token_cache: AsyncMutex::new(SionywTokenCache {
                token: None,
                expiry: 0,
            }),
            model_jobs,
            proxy_streams,
            proxy_client,
            hub_client,
            risu_account,
            tunnel,
            supporters_cache: AsyncMutex::new(SupportersCache::default()),
            account_import_blocking,
        });

        {
            let db = state.db.lock().expect("db lock");
            inlays::migrate_inlays_to_filesystem(&db, &inlay_dir)?;
        }
        chat_store::migrate_remote_blocks_if_needed(&state)?;
        chat_store::load_obligations(&state);

        Ok(state)
    }

    pub fn current_backups_dir(&self) -> PathBuf {
        self.backups_dir
            .lock()
            .expect("backups_dir lock")
            .clone()
    }

    pub fn is_account_import_blocking(&self) -> bool {
        self.account_import_blocking
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub async fn shutdown_flush(self: &Arc<Self>) {
        self.tunnel.stop();
        self.proxy_streams.shutdown_all();
        {
            let _q = self.storage_queue.lock().await;
            let _ = chat_store::flush_pending_db(self, "shutdown").await;
        }
        if let Ok(db) = self.db.lock() {
            let _ = db.checkpoint_wal("TRUNCATE");
        }
        if let Ok(logs) = self.logs.lock() {
            logs.checkpoint_wal();
        }
        if let Ok(req_logs) = self.request_logs.lock() {
            req_logs.checkpoint_wal();
        }
        self.model_jobs.checkpoint_and_close_info();
    }
}

pub fn read_backups_dir_config(db: &KvDb, default_dir: &Path) -> PathBuf {
    let Ok(Some(raw)) = db.kv_get(BACKUP_PATH_CONFIG_KEY) else {
        return default_dir.to_path_buf();
    };
    let text = String::from_utf8_lossy(&raw).trim().to_string();
    if text.is_empty() {
        default_dir.to_path_buf()
    } else {
        PathBuf::from(text)
    }
}

pub fn write_backup_path_marker(save_dir: &Path, abs_path: &Path) {
    let marker = save_dir.join("__backup_path");
    let _ = std::fs::write(marker, abs_path.to_string_lossy().as_bytes());
}

pub fn sweep_stale_backup_tmp(backups_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(backups_dir) else {
        return;
    };
    let stale_dur = Duration::from_secs(60 * 60);
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(|s| s.to_string()) else {
            continue;
        };
        if !name.starts_with("risu-backup-") || !name.ends_with(".bin.tmp") {
            continue;
        }
        let middle = &name["risu-backup-".len()..name.len() - ".bin.tmp".len()];
        if middle.is_empty() || !middle.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let full = entry.path();
        if let Ok(meta) = std::fs::metadata(&full) {
            if let Ok(mtime) = meta.modified() {
                if let Ok(age) = now.duration_since(mtime) {
                    if age >= stale_dur && std::fs::remove_file(&full).is_ok() {
                        println!("[Server Backup] Removed stale temp file: {name}");
                    }
                }
            }
        }
    }
}
