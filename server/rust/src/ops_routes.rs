use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use bytes::Bytes;
use futures_util::{stream, StreamExt};
use regex::Regex;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use url::Url;

use crate::auth::{check_active_session, check_auth};
use crate::chat_store::queue_db_flush;
use crate::chunk_store::now_ms;
use crate::http_utils::{read_body_bytes, JSON_TEXT_LIMIT_BYTES};
use crate::state::AppState;

const DEFAULT_UPDATE_URL: &str = "https://risu-update-worker.nodridan.workers.dev/check";
const GITHUB_REPO: &str = "PocketRisu/PocketRisu";

pub fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        "linux" => "linux",
        "android" => "android",
        other => other,
    }
}

pub fn node_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

fn safe_semver_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$").expect("valid regex"))
}

fn tunnel_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"https://[a-zA-Z0-9-]+\.trycloudflare\.com").expect("valid regex"))
}

fn update_check_disabled() -> bool {
    std::env::var("RISU_UPDATE_CHECK")
        .map(|v| v == "false")
        .unwrap_or(false)
}

fn update_check_url() -> String {
    std::env::var("RISU_UPDATE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_UPDATE_URL.to_string())
}

fn replace_check_suffix(base: &str, replacement: &str) -> String {
    match base.strip_suffix("/check") {
        Some(prefix) => format!("{prefix}{replacement}"),
        None => format!("{base}{replacement}"),
    }
}

fn public_stats_url() -> String {
    replace_check_suffix(&update_check_url(), "/api/public-stats")
}

fn supporters_url() -> String {
    replace_check_suffix(&update_check_url(), "/supporters")
}

fn supporter_name_url() -> String {
    replace_check_suffix(&update_check_url(), "/patreon/name")
}

fn package_version(raw: &str) -> Option<String> {
    let package: Value = serde_json::from_str(raw).ok()?;
    let version = package.get("version")?.as_str()?;
    (!version.is_empty()).then(|| version.to_owned())
}

pub fn get_current_version(cwd: &Path) -> String {
    fs::read_to_string(cwd.join("package.json"))
        .ok()
        .and_then(|raw| package_version(&raw))
        .unwrap_or_else(|| {
            package_version(include_str!("../../../package.json"))
                .expect("PocketRisu package.json must declare a version")
        })
}

pub fn deployment_type(cwd: &Path) -> &'static str {
    if cwd.join(".portable").exists() {
        return "portable";
    }
    if cwd.join(".git").exists() {
        return "git";
    }
    if Path::new("/.dockerenv").exists() {
        return "docker";
    }
    if let Ok(cgroup) = fs::read_to_string("/proc/1/cgroup") {
        if cgroup.contains("docker") || cgroup.contains("containerd") {
            return "docker";
        }
    }
    if cfg!(target_os = "android") {
        return "termux";
    }
    "unknown"
}

#[derive(Debug, Clone)]
struct SelfUpdateAssetInfo {
    filename: String,
    url: String,
}

fn get_self_update_asset_info(version: &str) -> Option<SelfUpdateAssetInfo> {
    if !safe_semver_re().is_match(version) {
        return None;
    }
    let platform_name = match node_platform() {
        "win32" => "win",
        "linux" => "linux",
        "darwin" => "macos",
        _ => return None,
    };
    let arch = node_arch();
    let ext = if cfg!(windows) { "zip" } else { "tar.gz" };
    let filename = format!("PocketRisu-v{version}-{platform_name}-{arch}.{ext}");
    let url = format!("https://github.com/{GITHUB_REPO}/releases/download/v{version}/{filename}");
    Some(SelfUpdateAssetInfo { filename, url })
}

#[derive(Default)]
pub struct SupportersCache {
    pub at_ms: i64,
    pub data: Option<Value>,
}

fn tunnel_disabled() -> bool {
    std::env::var("RISU_TUNNEL_DISABLED")
        .map(|v| v == "true")
        .unwrap_or(false)
}

#[derive(Default)]
struct TunnelInner {
    generation: u64,
    status: String,
    url: Option<String>,
    error: Option<String>,
    child_pid: Option<u32>,
}

pub struct TunnelManager {
    inner: Mutex<TunnelInner>,
}

impl Default for TunnelManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TunnelManager {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(TunnelInner {
                generation: 1,
                status: "off".to_string(),
                url: None,
                error: None,
                child_pid: None,
            }),
        }
    }

    pub fn status_json(&self) -> Value {
        let inner = self.inner.lock().expect("tunnel lock");
        json!({
            "disabled": tunnel_disabled(),
            "status": inner.status,
            "url": inner.url,
            "error": inner.error,
            "platform": node_platform(),
        })
    }

    pub fn stop(&self) {
        let pid_opt = {
            let mut inner = self.inner.lock().expect("tunnel lock");
            inner.generation += 1;
            inner.status = "off".to_string();
            inner.url = None;
            inner.error = None;
            inner.child_pid.take()
        };
        if let Some(pid) = pid_opt {
            kill_pid(pid);
        }
    }
}

fn kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

pub async fn post_termux_notify(
    State(state): State<Arc<AppState>>,
    req: Request,
) -> Response {
    let client_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let (parts, body) = req.into_parts();
    let headers = parts.headers;

    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }

    let forwarded = headers.contains_key("x-forwarded-for");
    if forwarded || !is_loopback_ip(client_ip) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "localhost only" })),
        )
            .into_response();
    }

    let prefix = std::env::var("PREFIX").unwrap_or_default();
    if prefix.is_empty() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "Termux environment not available" })),
        )
            .into_response();
    }
    let bin = Path::new(&prefix).join("bin").join("termux-notification");
    if !bin.exists() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "termux-notification not installed" })),
        )
            .into_response();
    }

    let raw_bytes = match read_body_bytes(&headers, body, JSON_TEXT_LIMIT_BYTES).await {
        Ok(b) => b,
        Err((c, e)) => return (c, e).into_response(),
    };
    let body_json: Value = if raw_bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&raw_bytes).unwrap_or_else(|_| json!({}))
    };

    let elapsed_text = body_json
        .get("elapsedMs")
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite())
        .map(|n| format!("{:.1}s", n / 1000.0))
        .unwrap_or_else(|| "time unavailable".to_string());

    let character = body_json
        .get("character")
        .and_then(|v| v.as_str())
        .map(|s| crate::logs::char_slice(s.trim(), 80))
        .unwrap_or_default();
    let title = if character.is_empty() {
        "PocketRisu".to_string()
    } else {
        format!("PocketRisu · {character}")
    };

    match Command::new(&bin)
        .args([
            "--id",
            "8472",
            "--title",
            &title,
            "--content",
            &format!("Response complete · {elapsed_text}"),
            "--priority",
            "high",
            "--sound",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
    {
        Ok(st) => {
            let ok = st.success();
            let code = if ok {
                StatusCode::OK
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (code, Json(json!({ "ok": ok }))).into_response()
        }
        Err(e) => {
            eprintln!("[TermuxNotify] {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "notification failed" })),
            )
                .into_response()
        }
    }
}

pub async fn get_public_stats(State(state): State<Arc<AppState>>) -> Response {
    let url = public_stats_url();
    let Ok(res) = state.proxy_client.get(&url).send().await else {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "fetch failed" })),
        )
            .into_response();
    };
    if !res.status().is_success() {
        let code = StatusCode::from_u16(res.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        return (code, Json(json!({ "error": "upstream error" }))).into_response();
    }
    match res.json::<Value>().await {
        Ok(data) => (StatusCode::OK, Json(data)).into_response(),
        Err(_) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "fetch failed" })),
        )
            .into_response(),
    }
}

pub async fn get_supporters(State(state): State<Arc<AppState>>) -> Response {
    if update_check_disabled() {
        return (
            StatusCode::OK,
            Json(json!({ "disabled": true, "supporters": [], "tiers": [] })),
        )
            .into_response();
    }
    let now = now_ms();
    {
        let cache = state.supporters_cache.lock().await;
        if let Some(ref data) = cache.data {
            if now - cache.at_ms < 60_000 {
                return (StatusCode::OK, Json(data.clone())).into_response();
            }
        }
    }

    let url = supporters_url();
    let Ok(res) = state.proxy_client.get(&url).send().await else {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "fetch failed" })),
        )
            .into_response();
    };
    if !res.status().is_success() {
        let code = StatusCode::from_u16(res.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        return (code, Json(json!({ "error": "upstream error" }))).into_response();
    }
    match res.json::<Value>().await {
        Ok(mut data) => {
            if let Some(obj) = data.as_object_mut() {
                obj.insert("nameUrl".to_string(), Value::String(supporter_name_url()));
            }
            let mut cache = state.supporters_cache.lock().await;
            cache.at_ms = now_ms();
            cache.data = Some(data.clone());
            (StatusCode::OK, Json(data)).into_response()
        }
        Err(_) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "fetch failed" })),
        )
            .into_response(),
    }
}

async fn fetch_latest_release(state: &AppState, lang: Option<&str>) -> Option<Value> {
    if update_check_disabled() {
        return None;
    }
    let current_version = get_current_version(&state.cwd);
    let dep = deployment_type(&state.cwd);
    let os = format!("{}-{}", node_platform(), node_arch());
    let mut url = Url::parse(&update_check_url()).ok()?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("v", &current_version);
        pairs.append_pair("d", dep);
        pairs.append_pair("os", &os);
        pairs.append_pair("id", &state.instance_id);
        if let Some(l) = lang.filter(|s| !s.is_empty()) {
            pairs.append_pair("l", &crate::logs::char_slice(l, 16));
        }
    }
    let res = state.proxy_client.get(url.as_str()).send().await.ok()?;
    if !res.status().is_success() {
        return None;
    }
    let data = res.json::<Value>().await.ok()?;
    if data.get("hasUpdate").and_then(|v| v.as_bool()) == Some(true) {
        let latest = data
            .get("latestVersion")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let severity = data
            .get("severity")
            .and_then(|v| v.as_str())
            .unwrap_or("normal");
        println!("[Update] New version available: v{latest} (current: v{current_version}, {severity})");
    }
    Some(data)
}

pub async fn get_update_check(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let current_version = get_current_version(&state.cwd);
    let dep = deployment_type(&state.cwd);
    if update_check_disabled() {
        return (
            StatusCode::OK,
            Json(json!({
                "currentVersion": current_version,
                "hasUpdate": false,
                "severity": "none",
                "disabled": true,
                "deploymentType": dep,
                "canSelfUpdate": false,
            })),
        )
            .into_response();
    }

    let mut response = fetch_latest_release(&state, q.get("lang").map(|s| s.as_str()))
        .await
        .unwrap_or_else(|| {
            json!({
                "currentVersion": current_version,
                "hasUpdate": false,
                "severity": "none",
            })
        });
    if let Some(obj) = response.as_object_mut() {
        let has_update = obj
            .get("hasUpdate")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let manual_only = obj
            .get("manualOnly")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let asset_ok = obj
            .get("latestVersion")
            .and_then(|v| v.as_str())
            .and_then(get_self_update_asset_info)
            .is_some();
        obj.insert("deploymentType".to_string(), json!(dep));
        obj.insert(
            "canSelfUpdate".to_string(),
            json!(dep == "portable" && has_update && !manual_only && asset_ok),
        );
    }
    (StatusCode::OK, Json(response)).into_response()
}

struct SelfUpdateGuard {
    state: Arc<AppState>,
}

impl Drop for SelfUpdateGuard {
    fn drop(&mut self) {
        self.state
            .cache
            .lock()
            .expect("cache lock")
            .self_update_in_progress = false;
    }
}

pub async fn post_self_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let _write_guard = match check_active_session(&state, &headers, false, false) {
        Ok(g) => g,
        Err((code, err)) => return (code, err).into_response(),
    };
    {
        let cache = state.cache.lock().expect("cache lock");
        if cache.import_in_progress {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "Another import is already in progress" })),
            )
                .into_response();
        }
    }
    if deployment_type(&state.cwd) != "portable" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Self-update is only available for portable deployments" })),
        )
            .into_response();
    }
    {
        let mut cache = state.cache.lock().expect("cache lock");
        if cache.self_update_in_progress {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "Update already in progress" })),
            )
                .into_response();
        }
        cache.self_update_in_progress = true;
    }
    let update_guard = SelfUpdateGuard {
        state: Arc::clone(&state),
    };

    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    let state_task = Arc::clone(&state);
    tokio::spawn(async move {
        let _ug = update_guard;
        let send = |step: &str, progress: Option<i64>, message: &str| {
            let line = json!({ "step": step, "progress": progress, "message": message }).to_string()
                + "\n";
            let _ = tx.try_send(Ok(Bytes::from(line)));
        };

        let mut tmp_dir: Option<PathBuf> = None;
        let run: Result<Option<String>, String> = async {
            send("checking", Some(0), "Checking for updates...");
            let update_info = fetch_latest_release(&state_task, None).await;
            let has_update = update_info
                .as_ref()
                .and_then(|v| v.get("hasUpdate"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !has_update {
                send("done", Some(100), "Already up to date.");
                return Ok(None);
            }

            let target_version = update_info
                .as_ref()
                .and_then(|v| v.get("latestVersion"))
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            if !safe_semver_re().is_match(&target_version) {
                return Err("Invalid update version format".to_string());
            }
            let Some(asset_info) = get_self_update_asset_info(&target_version) else {
                return Err(format!(
                    "No release asset for {}-{}",
                    node_platform(),
                    node_arch()
                ));
            };

            let tdir = std::env::temp_dir().join(format!("risu-update-{}", now_ms()));
            fs::create_dir_all(&tdir).map_err(|e| e.to_string())?;
            tmp_dir = Some(tdir.clone());
            let archive_path = tdir.join(&asset_info.filename);

            send("downloading", Some(0), "Starting download...");
            let dl_res = state_task
                .proxy_client
                .get(&asset_info.url)
                .send()
                .await
                .map_err(|e| format!("Download failed: {e}"))?;
            if !dl_res.status().is_success() {
                return Err(format!("Download failed: HTTP {}", dl_res.status()));
            }
            let total_size = dl_res.content_length().unwrap_or(0);
            let mut file = fs::File::create(&archive_path).map_err(|e| e.to_string())?;
            let mut body_stream = dl_res.bytes_stream();
            let mut downloaded: u64 = 0;
            let mut last_pct: i64 = -1;
            while let Some(chunk_res) = body_stream.next().await {
                if tx.is_closed() {
                    return Err("Client disconnected".to_string());
                }
                let chunk = chunk_res.map_err(|e| e.to_string())?;
                file.write_all(&chunk).map_err(|e| e.to_string())?;
                downloaded = downloaded.saturating_add(chunk.len() as u64);
                if total_size > 0 {
                    let pct = ((downloaded as f64 / total_size as f64) * 100.0).round() as i64;
                    if pct >= last_pct + 5 {
                        last_pct = pct;
                        let dl_mb = (downloaded as f64 / 1_048_576.0).round() as u64;
                        let tot_mb = (total_size as f64 / 1_048_576.0).round() as u64;
                        send(
                            "downloading",
                            Some(pct),
                            &format!("Downloading... {pct}% ({dl_mb}/{tot_mb} MB)"),
                        );
                    }
                }
            }
            drop(file);
            send("downloading", Some(100), "Download complete.");

            send("extracting", None, "Extracting...");
            let extract_dir = tdir.join("extracted");
            fs::create_dir_all(&extract_dir).map_err(|e| e.to_string())?;
            if cfg!(windows) {
                extract_archive_windows(&archive_path, &extract_dir).await?;
            } else {
                let status = Command::new("tar")
                    .args([
                        "-xzf",
                        archive_path.to_string_lossy().as_ref(),
                        "-C",
                        extract_dir.to_string_lossy().as_ref(),
                    ])
                    .status()
                    .await
                    .map_err(|e| format!("tar failed: {e}"))?;
                if !status.success() {
                    return Err(format!("tar extraction exited with {status}"));
                }
            }

            let mut source_dir = extract_dir.clone();
            let entries: Vec<PathBuf> = fs::read_dir(&extract_dir)
                .map_err(|e| e.to_string())?
                .flatten()
                .map(|e| e.path())
                .collect();
            if entries.len() == 1 && entries[0].is_dir() {
                source_dir = entries[0].clone();
            }

            for req_entry in ["dist", "server", "package.json"] {
                if !source_dir.join(req_entry).exists() {
                    return Err(format!(
                        "Downloaded package is missing required entry: {req_entry}"
                    ));
                }
            }
            if !source_dir.join("dist").join("index.html").exists() {
                return Err("Downloaded package is missing dist/index.html".to_string());
            }
            if cfg!(windows) && !source_dir.join("bin").exists() {
                return Err("Downloaded Windows package is missing bin/".to_string());
            }

            state_task.tunnel.stop();
            send("replacing", None, "Replacing files...");
            apply_extracted_update(&state_task.cwd, &source_dir, &target_version)?;
            let _ = fs::remove_dir_all(&tdir);
            tmp_dir = None;

            send("restarting", Some(100), "Update complete. Restarting...");
            Ok(Some(target_version))
        }
        .await;

        match run {
            Ok(Some(target_version)) => {
                let app_dir = state_task.cwd.clone();
                let st_clone = Arc::clone(&state_task);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    println!("[Update] Self-update to v{target_version} complete. Restarting...");
                    let _ = queue_db_flush(&st_clone, "self-update").await;
                    if let Ok(db) = st_clone.db.lock() {
                        let _ = db.checkpoint_wal("TRUNCATE");
                    }
                    spawn_detached_restart(&app_dir, st_clone.port, st_clone.dist_dir.as_deref());
                    std::process::exit(0);
                });
            }
            Ok(None) => {}
            Err(msg) => {
                eprintln!("[Update] Self-update failed: {msg}");
                send("error", None, &format!("Update failed: {msg}"));
                if let Some(d) = tmp_dir {
                    let _ = fs::remove_dir_all(d);
                }
            }
        }
    });

    let body_stream = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let mut resp = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::CACHE_CONTROL, "no-cache"),
            (
                header::HeaderName::from_static("x-accel-buffering"),
                "no",
            ),
        ],
        Body::from_stream(body_stream),
    )
        .into_response();
    resp.extensions_mut().insert(crate::router::SkipCompression);
    resp
}

async fn extract_archive_windows(archive_path: &Path, extract_dir: &Path) -> Result<(), String> {
    let tar_res = Command::new("tar")
        .args([
            "-xf",
            archive_path.to_string_lossy().as_ref(),
            "-C",
            extract_dir.to_string_lossy().as_ref(),
        ])
        .status()
        .await;
    if tar_res.is_ok_and(|s| s.success()) {
        return Ok(());
    }
    let ps_res = Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "Expand-Archive -Force -LiteralPath $env:PR_ARCHIVE -DestinationPath $env:PR_DEST",
        ])
        .env("PR_ARCHIVE", archive_path)
        .env("PR_DEST", extract_dir)
        .status()
        .await
        .map_err(|e| format!("Expand-Archive failed: {e}"))?;
    if ps_res.success() {
        Ok(())
    } else {
        Err(format!("Expand-Archive exited with {ps_res}"))
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(src).map_err(|e| e.to_string())?.flatten() {
        let s = entry.path();
        let d = dst.join(entry.file_name());
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            copy_dir_recursive(&s, &d)?;
        } else {
            fs::copy(&s, &d).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn move_across_volumes(src: &Path, dst: &Path) -> Result<(), String> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    if src.is_dir() {
        copy_dir_recursive(src, dst)?;
        fs::remove_dir_all(src).map_err(|e| e.to_string())?;
    } else {
        fs::copy(src, dst).map_err(|e| e.to_string())?;
        fs::remove_file(src).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn restore_backup_dir(backup_dir: &Path, root_dir: &Path) {
    let Ok(entries) = fs::read_dir(backup_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let dest = root_dir.join(name);
        let _ = if dest.is_dir() {
            fs::remove_dir_all(&dest)
        } else {
            fs::remove_file(&dest)
        };
        let _ = move_across_volumes(&entry.path(), &dest);
    }
}

fn custom_backup_keep_entry(app_dir: &Path) -> Result<Option<String>, String> {
    let marker = app_dir.join("save").join("__backup_path");
    let raw = match fs::read_to_string(&marker) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Failed to read custom backup path marker: {e}")),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let app_real = crate::backup::resolve_real_ancestor_path(&crate::backup::lexical_resolve_path(app_dir, "."));
    let target_lexical = crate::backup::lexical_resolve_path(&app_real, trimmed);
    let target_real = crate::backup::resolve_real_ancestor_path(&target_lexical);

    let app_comps: Vec<Component<'_>> = app_real.components().collect();
    let tgt_comps: Vec<Component<'_>> = target_real.components().collect();
    if tgt_comps.len() < app_comps.len() {
        return Ok(None);
    }
    for (a, b) in app_comps.iter().zip(tgt_comps.iter()) {
        let eq = if cfg!(windows) {
            a.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
        } else {
            a == b
        };
        if !eq {
            return Ok(None);
        }
    }

    let rest = &tgt_comps[app_comps.len()..];
    let Some(first) = rest.first() else {
        return Err("Custom backup directory points at the PocketRisu app root. Move it to a separate folder before updating.".to_string());
    };
    let top = first.as_os_str().to_string_lossy().into_owned();
    let rel_display: String = rest
        .iter()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    let top_cmp = if cfg!(windows) {
        top.to_ascii_lowercase()
    } else {
        top.clone()
    };
    if matches!(
        top_cmp.as_str(),
        "server" | "dist" | "scripts" | "bin" | "node_modules" | ".update-tmp"
    ) {
        return Err(format!(
            "Custom backup directory is inside PocketRisu app files ({rel_display}). Move it to a separate folder such as data/backups before updating."
        ));
    }
    Ok(Some(top))
}

fn keep_set_contains(keep: &HashSet<String>, name: &str) -> bool {
    if keep.contains(name) {
        return true;
    }
    if cfg!(windows) {
        return keep.iter().any(|k| k.eq_ignore_ascii_case(name));
    }
    false
}

fn conflict_dest(conflict_dir: &Path, name: &str) -> PathBuf {
    let initial = conflict_dir.join(name);
    if fs::symlink_metadata(&initial).is_err() {
        return initial;
    }
    let mut n = 1usize;
    loop {
        let candidate = conflict_dir.join(format!("{name}.{n}"));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
        n += 1;
    }
}

fn apply_extracted_update(app_dir: &Path, source_dir: &Path, target_version: &str) -> Result<(), String> {
    let custom_keep = custom_backup_keep_entry(app_dir)?;

    let update_tmp = app_dir.join(".update-tmp");
    let prev_backup = update_tmp.join("backup");
    let marker = update_tmp.join("in-progress");
    if marker.exists() && prev_backup.exists() {
        restore_backup_dir(&prev_backup, app_dir);
    }
    let _ = fs::remove_dir_all(&update_tmp);
    fs::create_dir_all(&update_tmp).map_err(|e| e.to_string())?;

    let ssl_src = app_dir.join("server").join("node").join("ssl").join("certificate");
    if ssl_src.exists() {
        let ssl_dst = source_dir.join("server").join("node").join("ssl").join("certificate");
        let _ = copy_dir_recursive(&ssl_src, &ssl_dst);
    }

    let mut keep: HashSet<String> = [
        "save",
        "backups",
        ".installed-version",
        ".installed-manifest",
        ".update-tmp",
        "scripts",
        ".env",
        ".npmrc",
        ".portable",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    if cfg!(windows) {
        keep.insert("bin".to_string());
    }
    if let Some(top) = custom_keep {
        keep.insert(top);
    }

    let manifest_path = app_dir.join(".installed-manifest");
    let (has_old_manifest, old_manifest) = match fs::read_to_string(&manifest_path) {
        Ok(raw) => (
            true,
            raw.lines()
                .map(|l| l.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>(),
        ),
        Err(_) => (false, Vec::new()),
    };
    let old_manifest_set: HashSet<String> = old_manifest.iter().cloned().collect();
    let new_entries: Vec<String> = fs::read_dir(source_dir)
        .map_err(|e| e.to_string())?
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
        .collect();
    let new_entries_set: HashSet<String> = new_entries.iter().cloned().collect();
    let managed: HashSet<String> = old_manifest
        .into_iter()
        .chain(new_entries.iter().cloned())
        .collect();

    let backup_dir = update_tmp.join("backup");
    fs::create_dir_all(&backup_dir).map_err(|e| e.to_string())?;
    fs::write(&marker, format!("v{target_version}")).map_err(|e| e.to_string())?;

    let conflict_dir = app_dir
        .join("backups")
        .join(format!("update-conflict-v{target_version}"));
    if let Ok(old_entries) = fs::read_dir(app_dir) {
        for entry in old_entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(|s| s.to_string()) else {
                continue;
            };
            if keep_set_contains(&keep, &name) || !managed.contains(&name) {
                continue;
            }
            if has_old_manifest
                && !old_manifest_set.contains(&name)
                && new_entries_set.contains(&name)
            {
                if let Err(e) = fs::create_dir_all(&conflict_dir)
                    .map_err(|err| err.to_string())
                    .and_then(|()| move_across_volumes(&entry.path(), &conflict_dest(&conflict_dir, &name)))
                {
                    restore_backup_dir(&backup_dir, app_dir);
                    return Err(format!("Failed to evacuate colliding file {name}: {e}"));
                }
                continue;
            }
            if let Err(e) = fs::rename(entry.path(), backup_dir.join(&name)) {
                restore_backup_dir(&backup_dir, app_dir);
                return Err(format!("Failed to back up {name}: {e}"));
            }
        }
    }

    let mut skip_move: HashSet<&str> = ["save", "scripts"].into_iter().collect();
    if cfg!(windows) {
        skip_move.insert("bin");
    }
    let move_res: Result<(), String> = (|| {
        for name in &new_entries {
            if skip_move.contains(name.as_str()) {
                continue;
            }
            let dest = app_dir.join(name);
            if keep_set_contains(&keep, name) && dest.exists() {
                continue;
            }
            let _ = if dest.is_dir() {
                fs::remove_dir_all(&dest)
            } else {
                fs::remove_file(&dest)
            };
            move_across_volumes(&source_dir.join(name), &dest)?;
        }
        for req_entry in ["dist", "server", "package.json"] {
            if !app_dir.join(req_entry).exists() {
                return Err(format!("Required entry was not installed: {req_entry}"));
            }
        }
        if !app_dir.join("dist").join("index.html").is_file() {
            return Err("Required file was not installed: dist/index.html".to_string());
        }
        Ok(())
    })();

    if let Err(e) = move_res {
        restore_backup_dir(&backup_dir, app_dir);
        return Err(e);
    }

    let new_scripts = source_dir.join("scripts");
    if new_scripts.is_dir() {
        let _ = copy_dir_recursive(&new_scripts, &app_dir.join("scripts"));
    }

    let _ = fs::write(&manifest_path, format!("{}\n", new_entries.join("\n")));
    let _ = fs::remove_file(&marker);
    if cfg!(windows) {
        let new_bin = source_dir.join("bin");
        let staged_bin = update_tmp.join("new-bin");
        let _ = fs::remove_dir_all(&staged_bin);
        let _ = copy_dir_recursive(&new_bin, &staged_bin);
        let _ = fs::write(update_tmp.join("latest-version"), format!("v{target_version}"));
    } else {
        let _ = fs::write(app_dir.join(".installed-version"), format!("v{target_version}"));
        let _ = fs::remove_dir_all(&update_tmp);
    }
    Ok(())
}

fn spawn_detached_restart(app_dir: &Path, port: u16, explicit_dist: Option<&Path>) {
    let exe_path = std::env::current_exe().unwrap_or_else(|_| app_dir.join("bin").join("pocketrisu-server.exe"));
    let extra_dist = explicit_dist.filter(|d| *d != app_dir.join("dist"));
    let port_str = port.to_string();
    if cfg!(windows) {
        let bat_script = std::env::temp_dir().join(format!("risu-restart-{}.bat", now_ms()));
        let utmp = app_dir.join(".update-tmp");
        let lines = [
            "@echo off",
            "ping -n 4 127.0.0.1 >nul",
            "if exist \"%RISU_UTMP%\\new-bin\\\" (",
            "  if exist \"%RISU_APP_DIR%\\bin\\\" (",
            "    xcopy /E /I /Y \"%RISU_APP_DIR%\\bin\\*\" \"%RISU_UTMP%\\old-bin\\\" >nul",
            "  )",
            "  xcopy /E /I /Y \"%RISU_UTMP%\\new-bin\\*\" \"%RISU_APP_DIR%\\bin\\\" >nul",
            "  if errorlevel 1 (",
            "    if exist \"%RISU_UTMP%\\old-bin\\\" (",
            "      xcopy /E /I /Y \"%RISU_UTMP%\\old-bin\\*\" \"%RISU_APP_DIR%\\bin\\\" >nul",
            "    )",
            "    goto start",
            "  )",
            ")",
            "if exist \"%RISU_UTMP%\\latest-version\" (",
            "  copy /Y \"%RISU_UTMP%\\latest-version\" \"%RISU_APP_DIR%\\.installed-version\" >nul",
            ")",
            "rmdir /s /q \"%RISU_UTMP%\" 2>nul",
            ":start",
            "cd /d \"%RISU_APP_DIR%\"",
            "if defined RISU_DIST (",
            "  start \"\" \"%RISU_EXE%\" --port %RISU_PORT% --dist \"%RISU_DIST%\"",
            ") else (",
            "  start \"\" \"%RISU_EXE%\" --port %RISU_PORT%",
            ")",
            "exit /b 0",
        ];
        if fs::write(&bat_script, lines.join("\r\n")).is_ok() {
            let mut cmd = std::process::Command::new("cmd.exe");
            cmd.arg("/c")
                .arg(&bat_script)
                .env("RISU_APP_DIR", app_dir)
                .env("RISU_UTMP", &utmp)
                .env("RISU_EXE", &exe_path)
                .env("RISU_PORT", &port_str)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if let Some(dist) = extra_dist {
                cmd.env("RISU_DIST", dist);
            } else {
                cmd.env_remove("RISU_DIST");
            }
            let _ = cmd.spawn();
        }
    } else {
        let mut cmd = std::process::Command::new("sh");
        cmd.args([
            "-c",
            "sleep 3 && if [ -n \"$RISU_DIST\" ]; then exec \"$RISU_EXE\" --port \"$RISU_PORT\" --dist \"$RISU_DIST\"; else exec \"$RISU_EXE\" --port \"$RISU_PORT\"; fi",
        ])
        .current_dir(app_dir)
        .env("RISU_EXE", &exe_path)
        .env("RISU_PORT", &port_str)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        if let Some(dist) = extra_dist {
            cmd.env("RISU_DIST", dist);
        } else {
            cmd.env_remove("RISU_DIST");
        }
        let _ = cmd.spawn();
    }
}

pub async fn get_tunnel_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    (StatusCode::OK, Json(state.tunnel.status_json())).into_response()
}

pub async fn post_tunnel_start(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    if tunnel_disabled() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Tunnel is disabled via RISU_TUNNEL_DISABLED" })),
        )
            .into_response();
    }

    let cf_opt = find_cloudflared_binary(&state.cwd);
    let gen = {
        let mut inner = state.tunnel.inner.lock().expect("tunnel lock");
        if matches!(inner.status.as_str(), "running" | "starting" | "downloading") {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": format!("Tunnel is already {}", inner.status) })),
            )
                .into_response();
        }
        inner.generation += 1;
        inner.error = None;
        inner.url = None;
        inner.status = if cf_opt.is_some() {
            "starting".to_string()
        } else {
            "downloading".to_string()
        };
        inner.generation
    };

    if let Some(cf_path) = cf_opt {
        start_tunnel_process(Arc::clone(&state), cf_path, gen);
        return (StatusCode::OK, Json(json!({ "status": "starting" }))).into_response();
    }

    let state_dl = Arc::clone(&state);
    tokio::spawn(async move {
        match download_cloudflared(&state_dl).await {
            Ok(cf_path) => {
                let should_start = {
                    let inner = state_dl.tunnel.inner.lock().expect("tunnel lock");
                    inner.generation == gen && inner.status == "downloading"
                };
                if should_start {
                    start_tunnel_process(state_dl, cf_path, gen);
                }
            }
            Err(e) => {
                eprintln!("[Tunnel] Download failed: {e}");
                let mut inner = state_dl.tunnel.inner.lock().expect("tunnel lock");
                if inner.generation == gen {
                    inner.status = "error".to_string();
                    inner.error = Some(format!("Failed to download cloudflared: {e}"));
                }
            }
        }
    });

    (StatusCode::OK, Json(json!({ "status": "downloading" }))).into_response()
}

pub async fn post_tunnel_stop(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    state.tunnel.stop();
    (StatusCode::OK, Json(json!({ "status": "off" }))).into_response()
}

fn find_cloudflared_binary(cwd: &Path) -> Option<String> {
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let bundled = cwd.join("bin").join(format!("cloudflared{ext}"));
    if bundled.exists() {
        return Some(bundled.to_string_lossy().into_owned());
    }
    let locator = if cfg!(windows) { "where" } else { "which" };
    if std::process::Command::new(locator)
        .arg("cloudflared")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        return Some("cloudflared".to_string());
    }
    None
}

async fn download_cloudflared(state: &AppState) -> Result<String, String> {
    let key = format!("{}-{}", node_platform(), node_arch());
    let (url, is_tgz) = match key.as_str() {
        "darwin-arm64" => ("https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-darwin-arm64.tgz", true),
        "darwin-x64" => ("https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-darwin-amd64.tgz", true),
        "linux-x64" => ("https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-amd64", false),
        "linux-arm64" | "android-arm64" => ("https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-arm64", false),
        "win32-x64" => ("https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-amd64.exe", false),
        _ => return Err(format!("Unsupported platform: {key}")),
    };

    let ext = if cfg!(windows) { ".exe" } else { "" };
    let bin_dir = state.cwd.join("bin");
    fs::create_dir_all(&bin_dir).map_err(|e| e.to_string())?;
    let dest = bin_dir.join(format!("cloudflared{ext}"));
    let tmp = bin_dir.join(format!("_cloudflared-{}{}.tmp", now_ms(), if is_tgz { ".tgz" } else { ext }));

    println!("[Tunnel] Downloading cloudflared for {key}...");
    let res = state
        .proxy_client
        .get(url)
        .header(reqwest::header::USER_AGENT, "pocketrisu")
        .timeout(Duration::from_millis(120_000))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("HTTP {}", res.status()));
    }
    let bytes = res.bytes().await.map_err(|e| e.to_string())?;
    fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;

    if is_tgz {
        let status = Command::new("tar")
            .args([
                "-xzf",
                tmp.to_string_lossy().as_ref(),
                "-C",
                bin_dir.to_string_lossy().as_ref(),
            ])
            .status()
            .await
            .map_err(|e| e.to_string())?;
        let _ = fs::remove_file(&tmp);
        if !status.success() {
            return Err(format!("tar exited with {status}"));
        }
    } else if let Err(e) = crate::inlays::atomic_rename(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o755));
    }
    println!("[Tunnel] cloudflared downloaded successfully.");
    Ok(dest.to_string_lossy().into_owned())
}

fn start_tunnel_process(state: Arc<AppState>, cf_path: String, gen: u64) {
    let scheme = if state.https_mode { "https" } else { "http" };
    let target = format!("{scheme}://localhost:{}", state.port);
    let mut args = vec!["tunnel"];
    if state.https_mode {
        args.push("--no-tls-verify");
    }
    args.push("--url");
    args.push(&target);

    {
        let mut inner = state.tunnel.inner.lock().expect("tunnel lock");
        if inner.generation != gen {
            return;
        }
        inner.status = "starting".to_string();
        inner.error = None;
        inner.url = None;
    }

    let mut cmd = Command::new(&cf_path);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let mut inner = state.tunnel.inner.lock().expect("tunnel lock");
            if inner.generation == gen {
                inner.status = "error".to_string();
                inner.error = Some(e.to_string());
            }
            return;
        }
    };

    let pid = child.id();
    {
        let mut inner = state.tunnel.inner.lock().expect("tunnel lock");
        if inner.generation != gen {
            if let Some(p) = pid {
                kill_pid(p);
            }
            return;
        }
        inner.child_pid = pid;
    }

    let stderr = child.stderr.take();
    let state_watch = Arc::clone(&state);
    tokio::spawn(async move {
        if let Some(err_stream) = stderr {
            let st_reader = Arc::clone(&state_watch);
            tokio::spawn(async move {
                let mut reader = BufReader::new(err_stream).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    if let Some(m) = tunnel_url_re().find(&line) {
                        let url_found = m.as_str().to_string();
                        let mut inner = st_reader.tunnel.inner.lock().expect("tunnel lock");
                        if inner.generation == gen && inner.status == "starting" {
                            inner.url = Some(url_found.clone());
                            inner.status = "running".to_string();
                            println!("[Tunnel] Quick tunnel URL: {url_found}");
                        }
                    }
                }
            });
        }

        let st_timeout = Arc::clone(&state_watch);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let pid_to_kill = {
                let mut inner = st_timeout.tunnel.inner.lock().expect("tunnel lock");
                if inner.generation == gen && inner.status == "starting" {
                    inner.status = "error".to_string();
                    inner.error = Some("Tunnel failed to start within 30 seconds".to_string());
                    inner.child_pid.take()
                } else {
                    None
                }
            };
            if let Some(p) = pid_to_kill {
                kill_pid(p);
            }
        });

        let exit_res = child.wait().await;
        let mut inner = state_watch.tunnel.inner.lock().expect("tunnel lock");
        if inner.generation == gen {
            inner.child_pid = None;
            if matches!(inner.status.as_str(), "running" | "starting") {
                let code_str = exit_res
                    .ok()
                    .and_then(|s| s.code())
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "null".to_string());
                println!("[Tunnel] Process exited with code {code_str}");
                inner.status = "error".to_string();
                inner.error = Some(format!("cloudflared exited unexpectedly (code {code_str})"));
            }
            inner.url = None;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static OPS_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let id = OPS_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "pr-ops-{label}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn custom_backup_keep_entry_checks_root_and_managed_dirs() {
        let tmp = TestDir::new("keep-entry");
        let app_dir = tmp.path().join("app");
        let outside = tmp.path().join("outside-backups");
        fs::create_dir_all(app_dir.join("save")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        assert_eq!(custom_backup_keep_entry(&app_dir).unwrap(), None);

        fs::write(
            app_dir.join("save").join("__backup_path"),
            outside.to_string_lossy().as_ref(),
        )
        .unwrap();
        assert_eq!(custom_backup_keep_entry(&app_dir).unwrap(), None);

        fs::write(
            app_dir.join("save").join("__backup_path"),
            app_dir.join("data").join("backups").to_string_lossy().as_ref(),
        )
        .unwrap();
        assert_eq!(
            custom_backup_keep_entry(&app_dir).unwrap(),
            Some("data".to_string())
        );

        fs::write(
            app_dir.join("save").join("__backup_path"),
            app_dir.to_string_lossy().as_ref(),
        )
        .unwrap();
        assert!(custom_backup_keep_entry(&app_dir).is_err());

        fs::write(
            app_dir.join("save").join("__backup_path"),
            app_dir.join("dist").join("backups").to_string_lossy().as_ref(),
        )
        .unwrap();
        assert!(custom_backup_keep_entry(&app_dir).is_err());
    }

    #[test]
    fn apply_extracted_update_preserves_custom_backups_evacuates_conflicts_and_syncs_scripts() {
        let tmp = TestDir::new("apply-update");
        let app_dir = tmp.path().join("app");
        let src_dir = tmp.path().join("source");

        fs::create_dir_all(app_dir.join("save")).unwrap();
        fs::create_dir_all(app_dir.join("data").join("backups")).unwrap();
        fs::create_dir_all(app_dir.join("dist")).unwrap();
        fs::create_dir_all(app_dir.join("server")).unwrap();
        fs::create_dir_all(app_dir.join("scripts")).unwrap();
        fs::write(app_dir.join("dist").join("index.html"), "old-html").unwrap();
        fs::write(app_dir.join("package.json"), "{\"version\":\"1.18.0\"}").unwrap();
        fs::write(app_dir.join("scripts").join("updater.cjs"), "old-updater").unwrap();
        fs::write(
            app_dir.join("data").join("backups").join("my-backup.bin"),
            b"keep-me",
        )
        .unwrap();
        fs::write(
            app_dir.join("save").join("__backup_path"),
            app_dir.join("data").join("backups").to_string_lossy().as_ref(),
        )
        .unwrap();
        fs::write(
            app_dir.join(".installed-manifest"),
            "dist\nserver\npackage.json\nscripts\n",
        )
        .unwrap();
        fs::write(app_dir.join("notes.txt"), "user-notes").unwrap();

        fs::create_dir_all(src_dir.join("dist")).unwrap();
        fs::create_dir_all(src_dir.join("server")).unwrap();
        fs::create_dir_all(src_dir.join("scripts")).unwrap();
        fs::write(src_dir.join("dist").join("index.html"), "new-html").unwrap();
        fs::write(src_dir.join("server").join("marker.txt"), "new-server").unwrap();
        fs::write(src_dir.join("package.json"), "{\"version\":\"1.18.1\"}").unwrap();
        fs::write(src_dir.join("scripts").join("updater.cjs"), "new-updater").unwrap();
        fs::write(src_dir.join("notes.txt"), "release-notes").unwrap();
        if cfg!(windows) {
            fs::create_dir_all(src_dir.join("bin")).unwrap();
            fs::write(src_dir.join("bin").join("pocketrisu-server.exe"), b"new-bin").unwrap();
        }

        apply_extracted_update(&app_dir, &src_dir, "1.18.1").unwrap();

        assert_eq!(
            fs::read(app_dir.join("data").join("backups").join("my-backup.bin")).unwrap(),
            b"keep-me"
        );
        assert_eq!(
            fs::read_to_string(
                app_dir
                    .join("backups")
                    .join("update-conflict-v1.18.1")
                    .join("notes.txt")
            )
            .unwrap(),
            "user-notes"
        );
        assert_eq!(
            fs::read_to_string(app_dir.join("notes.txt")).unwrap(),
            "release-notes"
        );
        assert_eq!(
            fs::read_to_string(app_dir.join("scripts").join("updater.cjs")).unwrap(),
            "new-updater"
        );
        assert_eq!(
            fs::read_to_string(app_dir.join("dist").join("index.html")).unwrap(),
            "new-html"
        );
        if cfg!(windows) {
            assert_eq!(
                fs::read(
                    app_dir
                        .join(".update-tmp")
                        .join("new-bin")
                        .join("pocketrisu-server.exe")
                )
                .unwrap(),
                b"new-bin"
            );
            assert_eq!(
                fs::read_to_string(app_dir.join(".update-tmp").join("latest-version")).unwrap(),
                "v1.18.1"
            );
        }
    }
}
