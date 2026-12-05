use std::fs;
use std::net::SocketAddr;
use std::path::Path;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::chunk_store::now_ms;
use crate::session::{SessionWriteGuard, WriteCheckStatus};
use crate::state::AppState;

type HmacSha256 = Hmac<Sha256>;

pub fn load_or_init_password(save_dir: &Path) -> String {
    let p = save_dir.join("__password");
    fs::read_to_string(p).unwrap_or_default()
}

pub fn load_or_init_jwt_secret(save_dir: &Path) -> Result<String, String> {
    let p = save_dir.join("__jwt_secret");
    if let Ok(raw) = fs::read_to_string(&p) {
        let trimmed = raw.trim().to_string();
        if !trimmed.is_empty() {
            return Ok(trimmed);
        }
    }
    let mut bytes = [0u8; 64];
    rand::thread_rng().fill_bytes(&mut bytes);
    let secret = hex::encode(bytes);
    write_secret_file(&p, &secret)?;
    Ok(secret)
}

pub fn load_or_init_instance_id(save_dir: &Path) -> Result<String, String> {
    let p = save_dir.join("__instance_id");
    if let Ok(raw) = fs::read_to_string(&p) {
        let trimmed = raw.trim().to_string();
        if !trimmed.is_empty() {
            return Ok(trimmed);
        }
    }
    let id = uuid::Uuid::new_v4().to_string();
    fs::write(&p, id.as_bytes()).map_err(|e| format!("write __instance_id: {e}"))?;
    Ok(id)
}

pub fn write_secret_file(path: &Path, content: &str) -> Result<(), String> {
    fs::write(path, content.as_bytes())
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub fn timing_safe_string_equal(a: &str, b: &str) -> bool {
    let ha = Sha256::digest(a.as_bytes());
    let hb = Sha256::digest(b.as_bytes());
    bool::from(ha.ct_eq(&hb))
}

pub fn create_server_jwt(jwt_secret: &str) -> String {
    let now = chrono::Utc::now().timestamp();
    let header_json = serde_json::json!({ "alg": "HS256", "typ": "JWT" });
    let payload_json = serde_json::json!({ "iat": now, "exp": now + 5 * 60 });
    let h_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header_json).unwrap_or_default());
    let p_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload_json).unwrap_or_default());
    let signing_input = format!("{h_b64}.{p_b64}");
    let mut mac = HmacSha256::new_from_slice(jwt_secret.as_bytes()).expect("HMAC accepts any key");
    mac.update(signing_input.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!("{signing_input}.{sig_b64}")
}

pub fn parse_session_cookie(headers: &HeaderMap) -> Option<String> {
    let cookie_header = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in cookie_header.split(';') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        if k.trim() == "risu-session" {
            return Some(v.trim().to_string());
        }
    }
    None
}

pub fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

pub fn verify_jwt(
    jwt_secret: &str,
    auth_header: Option<&str>,
    allow_expired: bool,
    max_expired_age_sec: i64,
) -> Result<(), (StatusCode, &'static str)> {
    if jwt_secret.is_empty() {
        return Err((StatusCode::INTERNAL_SERVER_ERROR, "Server auth misconfigured"));
    }
    let Some(token) = auth_header.filter(|s| !s.is_empty()) else {
        return Err((StatusCode::BAD_REQUEST, "No auth header"));
    };
    let mut parts = token.split('.');
    let (Some(h_b64), Some(p_b64), Some(s_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err((StatusCode::BAD_REQUEST, "Invalid Token"));
    };
    if h_b64.is_empty() || p_b64.is_empty() || s_b64.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Invalid Token"));
    }

    let mut mac = HmacSha256::new_from_slice(jwt_secret.as_bytes()).expect("HMAC key");
    mac.update(format!("{h_b64}.{p_b64}").as_bytes());
    let expected_sig = mac.finalize().into_bytes();

    let Ok(actual_sig) = decode_base64url_lenient(s_b64) else {
        return Err((StatusCode::BAD_REQUEST, "Invalid Signature"));
    };

    if expected_sig.len() != actual_sig.len()
        || !bool::from(expected_sig.as_slice().ct_eq(&actual_sig))
    {
        return Err((StatusCode::BAD_REQUEST, "Invalid Signature"));
    }

    let Ok(h_bytes) = decode_base64url_lenient(h_b64) else {
        return Err((StatusCode::BAD_REQUEST, "Invalid Token"));
    };
    let Ok(p_bytes) = decode_base64url_lenient(p_b64) else {
        return Err((StatusCode::BAD_REQUEST, "Invalid Token"));
    };
    let Ok(json_header) = serde_json::from_slice::<Value>(&h_bytes) else {
        return Err((StatusCode::BAD_REQUEST, "Invalid Token"));
    };
    let Ok(json_payload) = serde_json::from_slice::<Value>(&p_bytes) else {
        return Err((StatusCode::BAD_REQUEST, "Invalid Token"));
    };

    if json_header.get("alg").and_then(|v| v.as_str()) != Some("HS256") {
        return Err((StatusCode::BAD_REQUEST, "Unsupported Algorithm"));
    }

    let Some(exp) = json_payload.get("exp").and_then(|v| v.as_f64()) else {
        return Err((StatusCode::BAD_REQUEST, "Invalid Token"));
    };
    if !exp.is_finite() {
        return Err((StatusCode::BAD_REQUEST, "Invalid Token"));
    }
    let exp_sec = exp as i64;
    let now = chrono::Utc::now().timestamp();
    if !allow_expired {
        if exp_sec < now {
            return Err((StatusCode::BAD_REQUEST, "Token Expired"));
        }
    } else if max_expired_age_sec > 0 && (now - exp_sec) > max_expired_age_sec {
        return Err((StatusCode::BAD_REQUEST, "Token Expired"));
    }

    Ok(())
}

fn decode_base64url_lenient(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    URL_SAFE_NO_PAD.decode(s.trim_end_matches('='))
}

pub fn check_auth(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(), (StatusCode, Json<Value>)> {
    let secret = state.jwt_secret.lock().expect("jwt secret").clone();
    let hdr = header_str(headers, "risu-auth");
    verify_jwt(&secret, hdr, false, 7 * 24 * 60 * 60)
        .map_err(|(code, msg)| (code, Json(json!({ "error": msg }))))
}

pub fn check_auth_allow_expired(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(), (StatusCode, Json<Value>)> {
    let secret = state.jwt_secret.lock().expect("jwt secret").clone();
    let hdr = header_str(headers, "risu-auth");
    verify_jwt(&secret, hdr, true, 7 * 24 * 60 * 60)
        .map_err(|(code, msg)| (code, Json(json!({ "error": msg }))))
}

pub fn check_session_cookie_only(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(tok) = parse_session_cookie(headers) else {
        return false;
    };
    let sessions = state.sessions.lock().expect("sessions mutex");
    sessions.is_valid(&tok)
}

pub fn check_backup_download_auth(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(), (StatusCode, Json<Value>)> {
    if check_session_cookie_only(state, headers) {
        return Ok(());
    }
    check_auth(state, headers)
}

pub async fn session_auth_middleware(
    State(state): State<std::sync::Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    if check_session_cookie_only(&state, request.headers()) {
        next.run(request).await
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

pub fn check_active_session(
    state: &AppState,
    headers: &HeaderMap,
    changes_data: bool,
    replaces_data: bool,
) -> Result<Option<SessionWriteGuard>, (StatusCode, Json<Value>)> {
    check_active_session_opts(state, headers, changes_data, replaces_data, false)
}

pub fn check_active_session_opts(
    state: &AppState,
    headers: &HeaderMap,
    changes_data: bool,
    replaces_data: bool,
    allow_during_account_import: bool,
) -> Result<Option<SessionWriteGuard>, (StatusCode, Json<Value>)> {
    if state.is_account_import_blocking() && !allow_during_account_import {
        return Err((
            StatusCode::LOCKED,
            Json(json!({
                "error": "A RisuAI account import is in progress",
                "code": "ACCOUNT_IMPORT_ACTIVE"
            })),
        ));
    }

    let client_session_id = header_str(headers, "x-session-id").unwrap_or("");
    let user_active = header_str(headers, "x-user-active") == Some("1");

    match state.session_lock.check_write(client_session_id, user_active) {
        WriteCheckStatus::Ok { took_over, .. } => {
            if took_over {
                println!("[Session] Write lock taken over by a freshly-booted session");
            }
            if !changes_data {
                return Ok(None);
            }
            Ok(Some(SessionWriteGuard::start(
                std::sync::Arc::clone(&state.session_lock),
                Some(std::sync::Arc::clone(&state.storage_queue)),
                replaces_data,
            )))
        }
        WriteCheckStatus::Rejected => Err((
            StatusCode::LOCKED,
            Json(json!({ "error": "Session deactivated" })),
        )),
    }
}

fn no_store_json(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(body),
    )
        .into_response()
}

pub async fn get_test_auth(State(state): State<std::sync::Arc<AppState>>, headers: HeaderMap) -> Response {
    let pw = state.password.lock().expect("pw mutex").clone();
    if pw.is_empty() {
        return no_store_json(StatusCode::OK, json!({ "status": "unset" }));
    }
    let jwt_ok = check_auth(&state, &headers).is_ok();
    if jwt_ok || check_session_cookie_only(&state, &headers) {
        let secret = state.jwt_secret.lock().expect("jwt secret").clone();
        return no_store_json(
            StatusCode::OK,
            json!({ "status": "success", "token": create_server_jwt(&secret) }),
        );
    }
    no_store_json(StatusCode::OK, json!({ "status": "incorrect" }))
}

pub async fn post_set_password(
    State(state): State<std::sync::Arc<AppState>>,
    Json(body): Json<Value>,
) -> Response {
    let mut pw_guard = state.password.lock().expect("pw mutex");
    if !pw_guard.is_empty() {
        return (StatusCode::BAD_REQUEST, "already set").into_response();
    }
    let raw_pw = body.get("password").and_then(|v| v.as_str()).unwrap_or("");
    if raw_pw.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid password" })),
        )
            .into_response();
    }
    let p = state.save_dir.join("__password");
    if let Err(e) = write_secret_file(&p, raw_pw) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response();
    }
    *pw_guard = raw_pw.to_string();
    (StatusCode::OK, Json(json!({ "status": "success" }))).into_response()
}

pub async fn post_login(
    State(state): State<std::sync::Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    if let Some(retry_after) = state.login_limiter.check_and_increment(addr.ip()) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [
                (header::CACHE_CONTROL, "no-store".to_string()),
                (header::RETRY_AFTER, retry_after.to_string()),
            ],
            Json(json!({ "error": "Too many attempts. Please wait and try again later." })),
        )
            .into_response();
    }

    let stored = state.password.lock().expect("pw mutex").clone();
    if stored.is_empty() {
        return no_store_json(StatusCode::BAD_REQUEST, json!({ "error": "Password not set" }));
    }
    let Some(candidate) = body.get("password").and_then(|v| v.as_str()) else {
        return no_store_json(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Password must be a string" }),
        );
    };
    if timing_safe_string_equal(candidate.trim(), stored.trim()) {
        let secret = state.jwt_secret.lock().expect("jwt secret").clone();
        no_store_json(
            StatusCode::OK,
            json!({ "status": "success", "token": create_server_jwt(&secret) }),
        )
    } else {
        no_store_json(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Password incorrect" }),
        )
    }
}

pub async fn post_token_refresh(
    State(state): State<std::sync::Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if let Some(retry_after) = state.refresh_limiter.check_and_increment(addr.ip()) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [
                (header::CACHE_CONTROL, "no-store".to_string()),
                (header::RETRY_AFTER, retry_after.to_string()),
            ],
            Json(json!({ "error": "Too many refresh attempts. Please wait and try again later." })),
        )
            .into_response();
    }
    if let Err((code, json_err)) = check_auth_allow_expired(&state, &headers) {
        return (code, [(header::CACHE_CONTROL, "no-store")], json_err).into_response();
    }
    let secret = state.jwt_secret.lock().expect("jwt secret").clone();
    no_store_json(StatusCode::OK, json!({ "token": create_server_jwt(&secret) }))
}

pub async fn post_crypto(Json(body): Json<Value>) -> Response {
    let Some(data) = body.get("data").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid input" })),
        )
            .into_response();
    };
    if data.encode_utf16().count() > 1024 * 1024 {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": "Input too large" })),
        )
            .into_response();
    }
    let digest = hex::encode(Sha256::digest(data.as_bytes()));
    (StatusCode::OK, digest).into_response()
}

pub async fn get_session_lock_status(
    State(state): State<std::sync::Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    let id = header_str(&headers, "x-session-id").unwrap_or("");
    let state_str = if state.is_account_import_blocking() {
        "stale"
    } else {
        state.session_lock.peek(id)
    };
    (StatusCode::OK, Json(json!({ "state": state_str }))).into_response()
}

pub async fn post_session_claim(
    State(state): State<std::sync::Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    if state.is_account_import_blocking() {
        return (
            StatusCode::LOCKED,
            Json(json!({
                "error": "A RisuAI account import is in progress",
                "code": "ACCOUNT_IMPORT_ACTIVE"
            })),
        )
            .into_response();
    }
    let id = header_str(&headers, "x-session-id").unwrap_or("");
    if id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing session id" })),
        )
            .into_response();
    }
    if !state.session_lock.claim(id) {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "Session id already in use" })),
        )
            .into_response();
    }
    let idle = state.session_lock.when_writes_idle_and(|_| {}).await;
    if !idle {
        state.session_lock.unclaim(id);
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "Earlier writes are still in progress" })),
        )
            .into_response();
    }
    let _q = state.storage_queue.lock().await;
    println!("[Session] Write lock claimed by user request");
    (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
}

pub async fn post_session(
    State(state): State<std::sync::Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err((code, err)) = check_auth(&state, &headers) {
        return (code, err).into_response();
    }
    if let Some(client_session_id) = header_str(&headers, "x-session-id") {
        let id_owned = client_session_id.to_string();
        let idle = state
            .session_lock
            .when_writes_idle_and(|lock| lock.register(&id_owned, false))
            .await;
        if !idle {
            state.session_lock.register(&id_owned, true);
        }
        println!("[Session] Session boot registered");
    }

    let mut raw_tok = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut raw_tok);
    let token = hex::encode(raw_tok);
    let expires_at = now_ms() + 7 * 24 * 60 * 60 * 1000;
    {
        let mut sessions = state.sessions.lock().expect("sessions mutex");
        sessions.insert_and_save(token.clone(), expires_at);
    }

    let max_age = 7 * 24 * 60 * 60;
    let is_https = header_str(&headers, "x-forwarded-proto")
        .and_then(|v| v.split(',').next())
        .map(|s| s.trim().eq_ignore_ascii_case("https"))
        .unwrap_or(false)
        || state.https_mode;
    let secure_flag = if is_https { "; Secure" } else { "" };
    let cookie = format!(
        "risu-session={token}; HttpOnly; SameSite=Strict{secure_flag}; Max-Age={max_age}; Path=/"
    );

    (
        StatusCode::OK,
        [(header::SET_COOKIE, cookie)],
        Json(json!({ "ok": true })),
    )
        .into_response()
}
