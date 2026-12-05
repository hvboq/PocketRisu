use std::collections::{HashMap, VecDeque};
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Notify;

use crate::chunk_store::now_ms;
use crate::db::KvDb;
use crate::inlays::atomic_rename;

pub const MAX_SESSIONS: usize = 64;
pub const SESSION_LOCK_KEY: &str = "config/session-lock";
const MAX_TRACKED_BOOTS: usize = 50;
pub const SESSION_IDLE_WAIT_MS: u64 = 10 * 1000;

pub fn session_write_max_ms() -> u64 {
    std::env::var("POCKETRISU_SESSION_WRITE_MAX_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(5 * 60 * 1000)
}

#[derive(Debug, Clone)]
pub struct SessionStore {
    file_path: PathBuf,
    tokens: VecDeque<(String, i64)>,
}

impl SessionStore {
    pub fn load(save_dir: &Path) -> Self {
        let file_path = save_dir.join("__sessions");
        let mut tokens = VecDeque::new();
        if let Ok(raw) = fs::read_to_string(&file_path) {
            if let Ok(parsed) = serde_json::from_str::<Vec<(String, i64)>>(&raw) {
                let now = now_ms();
                for (tok, exp) in parsed {
                    if exp > now {
                        tokens.push_back((tok, exp));
                    }
                }
                while tokens.len() > MAX_SESSIONS {
                    tokens.pop_front();
                }
            }
        }
        Self { file_path, tokens }
    }

    pub fn is_valid(&self, token: &str) -> bool {
        let now = now_ms();
        self.tokens
            .iter()
            .any(|(t, exp)| t == token && *exp > now)
    }

    pub fn insert_and_save(&mut self, token: String, expires_at: i64) {
        let now = now_ms();
        self.tokens.retain(|(_, exp)| *exp >= now);
        while self.tokens.len() >= MAX_SESSIONS {
            self.tokens.pop_front();
        }
        self.tokens.push_back((token, expires_at));
        self.save();
    }

    pub fn save(&self) {
        let Ok(json) = serde_json::to_string(&self.tokens) else {
            return;
        };
        let tmp = self
            .file_path
            .with_extension(format!("{}.tmp", std::process::id()));
        if fs::write(&tmp, json.as_bytes()).is_ok() {
            let _ = atomic_rename(&tmp, &self.file_path);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredLockHolder {
    pub id: Option<String>,
    pub last_write_at: i64,
}

fn parse_stored_holder(val: &Value) -> Option<StoredLockHolder> {
    let obj = val.as_object()?;
    let id = match obj.get("id") {
        Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => return None,
    };
    let last_write_at = obj.get("lastWriteAt").and_then(|v| v.as_i64())?;
    Some(StoredLockHolder { id, last_write_at })
}

pub fn read_stored_session_holder(db: &KvDb) -> Option<StoredLockHolder> {
    let raw = db.kv_get(SESSION_LOCK_KEY).ok().flatten()?;
    let val: Value = serde_json::from_slice(&raw).ok()?;
    parse_stored_holder(&val)
}

fn persist_holder(db: &KvDb, holder: Option<&StoredLockHolder>) {
    let serialized = match holder {
        Some(h) => serde_json::to_vec(h),
        None => Ok(b"null".to_vec()),
    };
    if let Ok(bytes) = serialized {
        if let Err(e) = db.kv_set(SESSION_LOCK_KEY, &bytes) {
            eprintln!("[Session] Could not store the write lock holder: {e}");
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteCheckStatus {
    Ok { took_over: bool, passive: bool },
    Rejected,
}

struct SessionLockInner {
    active: Option<StoredLockHolder>,
    boots: VecDeque<(String, i64)>,
    claimed_from: VecDeque<(String, Option<StoredLockHolder>)>,
    running: usize,
}

pub struct SessionLock {
    inner: Mutex<SessionLockInner>,
    idle_notify: Notify,
    db: Arc<Mutex<KvDb>>,
}

impl SessionLock {
    pub fn new(db: Arc<Mutex<KvDb>>) -> Self {
        let initial_active = {
            let guard = db.lock().expect("db mutex poisoned");
            read_stored_session_holder(&guard)
        };
        Self {
            inner: Mutex::new(SessionLockInner {
                active: initial_active,
                boots: VecDeque::new(),
                claimed_from: VecDeque::new(),
                running: 0,
            }),
            idle_notify: Notify::new(),
            db,
        }
    }

    fn set_active_locked(&self, inner: &mut SessionLockInner, next: Option<StoredLockHolder>) {
        inner.active = next;
        let snapshot = inner.active.clone();
        if let Ok(guard) = self.db.lock() {
            persist_holder(&guard, snapshot.as_ref());
        }
    }

    fn touch_active_locked(&self, inner: &mut SessionLockInner) {
        if let Some(ref mut a) = inner.active {
            a.last_write_at = now_ms();
        }
        let snapshot = inner.active.clone();
        if let Ok(guard) = self.db.lock() {
            persist_holder(&guard, snapshot.as_ref());
        }
    }

    pub fn register(&self, id: &str, missed_writes: bool) {
        if id.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().expect("session lock poisoned");
        inner.boots.retain(|(k, _)| k != id);
        inner.claimed_from.retain(|(k, _)| k != id);
        let ts = if missed_writes { 0 } else { now_ms() };
        inner.boots.push_back((id.to_string(), ts));
        while inner.boots.len() > MAX_TRACKED_BOOTS {
            inner.boots.pop_front();
        }
        if missed_writes {
            if inner
                .active
                .as_ref()
                .and_then(|a| a.id.as_deref())
                == Some(id)
            {
                let next = Some(StoredLockHolder {
                    id: None,
                    last_write_at: now_ms(),
                });
                self.set_active_locked(&mut inner, next);
            }
            return;
        }
        if inner.active.is_none() {
            let next = Some(StoredLockHolder {
                id: Some(id.to_string()),
                last_write_at: now_ms(),
            });
            self.set_active_locked(&mut inner, next);
        }
    }

    pub fn check_write(&self, id: &str, user_active: bool) -> WriteCheckStatus {
        if id.is_empty() {
            return WriteCheckStatus::Ok {
                took_over: false,
                passive: false,
            };
        }
        let mut inner = self.inner.lock().expect("session lock poisoned");
        let boot_ts = inner.boots.iter().find(|(k, _)| k == id).map(|(_, ts)| *ts);

        let active_clone = inner.active.clone();
        let Some(active) = active_clone else {
            if boot_ts == Some(0) {
                return WriteCheckStatus::Rejected;
            }
            let next = Some(StoredLockHolder {
                id: Some(id.to_string()),
                last_write_at: now_ms(),
            });
            self.set_active_locked(&mut inner, next);
            return WriteCheckStatus::Ok {
                took_over: false,
                passive: false,
            };
        };

        if active.id.as_deref() == Some(id) {
            self.touch_active_locked(&mut inner);
            return WriteCheckStatus::Ok {
                took_over: false,
                passive: false,
            };
        }

        let fresh = boot_ts.map(|b| b > active.last_write_at).unwrap_or(false);
        if fresh && user_active {
            let next = Some(StoredLockHolder {
                id: Some(id.to_string()),
                last_write_at: now_ms(),
            });
            self.set_active_locked(&mut inner, next);
            return WriteCheckStatus::Ok {
                took_over: true,
                passive: false,
            };
        }
        if fresh {
            return WriteCheckStatus::Ok {
                took_over: false,
                passive: true,
            };
        }
        WriteCheckStatus::Rejected
    }

    pub fn revoke_all(&self) {
        let mut inner = self.inner.lock().expect("session lock poisoned");
        let next = Some(StoredLockHolder {
            id: None,
            last_write_at: now_ms(),
        });
        self.set_active_locked(&mut inner, next);
    }

    pub fn claim(&self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        let mut inner = self.inner.lock().expect("session lock poisoned");
        if inner.boots.iter().any(|(k, _)| k == id) {
            return false;
        }
        let prev = inner.active.clone();
        inner.claimed_from.push_back((id.to_string(), prev));
        while inner.claimed_from.len() > MAX_TRACKED_BOOTS {
            inner.claimed_from.pop_front();
        }
        let next = Some(StoredLockHolder {
            id: Some(id.to_string()),
            last_write_at: now_ms(),
        });
        self.set_active_locked(&mut inner, next);
        true
    }

    pub fn unclaim(&self, id: &str) {
        let mut inner = self.inner.lock().expect("session lock poisoned");
        let Some(pos) = inner.claimed_from.iter().position(|(k, _)| k == id) else {
            return;
        };
        let (_, replaced) = inner.claimed_from.remove(pos).expect("valid idx");
        if inner
            .active
            .as_ref()
            .and_then(|a| a.id.as_deref())
            == Some(id)
        {
            self.set_active_locked(&mut inner, replaced);
            return;
        }
        for (_, holder) in inner.claimed_from.iter_mut() {
            if holder
                .as_ref()
                .and_then(|h| h.id.as_deref())
                == Some(id)
            {
                *holder = replaced.clone();
            }
        }
    }

    pub fn write_started(&self) {
        let mut inner = self.inner.lock().expect("session lock poisoned");
        inner.running += 1;
    }

    pub fn write_ended(&self) {
        let notify = {
            let mut inner = self.inner.lock().expect("session lock poisoned");
            if inner.running > 0 {
                inner.running -= 1;
            }
            inner.running == 0
        };
        if notify {
            self.idle_notify.notify_waiters();
        }
    }

    pub fn is_idle(&self) -> bool {
        self.inner.lock().expect("session lock poisoned").running == 0
    }

    pub async fn when_writes_idle_and<F>(&self, on_idle: F) -> bool
    where
        F: FnOnce(&Self),
    {
        let deadline = Instant::now() + Duration::from_millis(SESSION_IDLE_WAIT_MS);
        loop {
            let notified = self.idle_notify.notified();
            {
                let inner = self.inner.lock().expect("session lock poisoned");
                if inner.running == 0 {
                    drop(inner);
                    on_idle(self);
                    return true;
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline - now;
            if tokio::time::timeout(remaining, notified).await.is_err() {
                let inner = self.inner.lock().expect("session lock poisoned");
                if inner.running == 0 {
                    drop(inner);
                    on_idle(self);
                    return true;
                }
                return false;
            }
        }
    }

    pub fn peek(&self, id: &str) -> &'static str {
        if id.is_empty() {
            return "active";
        }
        let inner = self.inner.lock().expect("session lock poisoned");
        let boot_ts = inner.boots.iter().find(|(k, _)| k == id).map(|(_, ts)| *ts);
        let Some(ref active) = inner.active else {
            return if boot_ts == Some(0) { "stale" } else { "free" };
        };
        if active.id.as_deref() == Some(id) {
            return "active";
        }
        match boot_ts {
            None => "unknown",
            Some(b) if b > active.last_write_at => "fresh",
            Some(_) => "stale",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteGuardState {
    Running,
    Released,
    Ended,
}

pub struct SessionWriteGuard {
    lock: Arc<SessionLock>,
    state: Arc<Mutex<WriteGuardState>>,
}

impl SessionWriteGuard {
    pub fn start(
        lock: Arc<SessionLock>,
        storage_queue: Option<Arc<tokio::sync::Mutex<()>>>,
        replaces_data: bool,
    ) -> Self {
        lock.write_started();
        let state = Arc::new(Mutex::new(WriteGuardState::Running));

        if !replaces_data {
            let state_clone = Arc::clone(&state);
            let lock_clone = Arc::clone(&lock);
            let max_ms = session_write_max_ms();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(max_ms)).await;
                if let Some(q) = storage_queue {
                    let _g = q.lock().await;
                }
                let should_end = {
                    let mut st = state_clone.lock().expect("write guard state poisoned");
                    if *st == WriteGuardState::Running {
                        *st = WriteGuardState::Released;
                        true
                    } else {
                        false
                    }
                };
                if should_end {
                    lock_clone.write_ended();
                }
            });
        }

        Self { lock, state }
    }

    pub fn finish(self) {
        drop(self);
    }
}

impl Drop for SessionWriteGuard {
    fn drop(&mut self) {
        let prev = {
            let mut st = self.state.lock().expect("write guard state poisoned");
            let prev = *st;
            *st = WriteGuardState::Ended;
            prev
        };
        match prev {
            WriteGuardState::Running => self.lock.write_ended(),
            WriteGuardState::Released => self.lock.revoke_all(),
            WriteGuardState::Ended => {}
        }
    }
}

pub struct IpRateLimiter {
    window: Duration,
    max: usize,
    hits: Mutex<HashMap<IpAddr, (Instant, usize)>>,
}

impl IpRateLimiter {
    pub fn new(window: Duration, max: usize) -> Self {
        Self {
            window,
            max,
            hits: Mutex::new(HashMap::new()),
        }
    }

    pub fn check_and_increment(&self, ip: IpAddr) -> Option<u64> {
        let now = Instant::now();
        let mut map = self.hits.lock().expect("rate limiter poisoned");
        let entry = map.entry(ip).or_insert((now, 0));
        if now.duration_since(entry.0) >= self.window {
            *entry = (now, 0);
        }
        entry.1 += 1;
        if entry.1 > self.max {
            let reset = self.window.saturating_sub(now.duration_since(entry.0));
            Some(reset.as_secs().max(1))
        } else {
            None
        }
    }
}
