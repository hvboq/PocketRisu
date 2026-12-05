use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Mutex as AsyncMutex;

use crate::asset_manifests::AssetManifestStore;
use crate::auth::{load_or_init_instance_id, load_or_init_jwt_secret, load_or_init_password};
use crate::chat_store;
use crate::db::KvDb;
use crate::hash::PatchHashCache;
use crate::inlays;
use crate::model_jobs::ModelJobsManager;
use crate::session::{IpRateLimiter, SessionLock, SessionStore};

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistFailure {
    pub timestamp: i64,
    pub message: String,
    pub attempted_size: Option<usize>,
    pub source: String,
}

pub struct UnlistedChatPost {
    pub cha_id: String,
    pub chat_id: String,
    pub at: i64,
}

#[derive(Default)]
pub struct DbRuntimeCache {
    pub db_cache: HashMap<String, serde_json::Value>,
    pub db_etag: Option<String>,
    pub full_chat_store: Option<HashMap<String, HashMap<String, serde_json::Value>>>,
    pub pending_activations: HashMap<String, i64>,
    pub unlisted_chat_posts: HashMap<String, UnlistedChatPost>,
    pub patch_hash_cache: PatchHashCache,
    pub last_persist_failure: Option<PersistFailure>,
    pub last_db_persist_ms: Option<u64>,
    pub save_timer_gens: HashMap<String, u64>,
    pub next_timer_gen: u64,
    pub import_in_progress: bool,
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

pub struct AppState {
    pub cwd: PathBuf,
    pub save_dir: PathBuf,
    pub backups_dir: PathBuf,
    pub inlay_dir: PathBuf,
    pub dist_dir: Option<PathBuf>,
    pub port: u16,
    pub https_mode: bool,
    pub enable_patch_sync: bool,

    pub db: Arc<Mutex<KvDb>>,
    pub asset_manifests: Mutex<AssetManifestStore>,
    pub storage_queue: Arc<AsyncMutex<()>>,
    pub flush_lock: AsyncMutex<()>,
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
    pub proxy_client: reqwest::Client,
    pub hub_client: reqwest::Client,

    pub account_import_blocking: std::sync::atomic::AtomicBool,
}

impl AppState {
    pub fn init(cwd: PathBuf, dist_dir: Option<PathBuf>, port: u16) -> Result<Arc<Self>, String> {
        let save_dir = cwd.join("save");
        let backups_dir = cwd.join("backups");
        let inlay_dir = save_dir.join("inlays");
        std::fs::create_dir_all(&save_dir)
            .map_err(|e| format!("create save dir: {e}"))?;
        let _ = std::fs::create_dir_all(&backups_dir);

        let kv_db = KvDb::open_in(&save_dir)?;
        let asset_manifests = AssetManifestStore::init(kv_db.conn())?;
        let db_arc = Arc::new(Mutex::new(kv_db));

        let password = load_or_init_password(&save_dir);
        let jwt_secret = load_or_init_jwt_secret(&save_dir)?;
        let instance_id = load_or_init_instance_id(&save_dir)?;
        let sessions = SessionStore::load(&save_dir);
        let session_lock = Arc::new(SessionLock::new(Arc::clone(&db_arc)));
        let model_jobs = ModelJobsManager::open_in(&save_dir)?;

        let proxy_client = reqwest::Client::builder()
            .build()
            .map_err(|e| format!("build proxy reqwest client: {e}"))?;
        let hub_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("build hub reqwest client: {e}"))?;

        let state = Arc::new(Self {
            cwd,
            save_dir: save_dir.clone(),
            backups_dir,
            inlay_dir: inlay_dir.clone(),
            dist_dir,
            port,
            https_mode: false,
            enable_patch_sync: true,
            db: db_arc,
            asset_manifests: Mutex::new(asset_manifests),
            storage_queue: Arc::new(AsyncMutex::new(())),
            flush_lock: AsyncMutex::new(()),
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
            proxy_client,
            hub_client,
            account_import_blocking: std::sync::atomic::AtomicBool::new(false),
        });

        {
            let db = state.db.lock().expect("db lock");
            inlays::migrate_inlays_to_filesystem(&db, &inlay_dir)?;
        }
        chat_store::migrate_remote_blocks_if_needed(&state)?;

        Ok(state)
    }

    pub fn is_account_import_blocking(&self) -> bool {
        self.account_import_blocking
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub async fn shutdown_flush(self: &Arc<Self>) {
        {
            let _q = self.storage_queue.lock().await;
            let _ = chat_store::flush_pending_db(self, "shutdown").await;
        }
        if let Ok(db) = self.db.lock() {
            let _ = db.checkpoint_wal("TRUNCATE");
        }
        self.model_jobs.checkpoint_and_close_info();
    }
}
