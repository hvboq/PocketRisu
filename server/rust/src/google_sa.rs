use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::signature::{SignatureEncoding, Signer};
use rsa::RsaPrivateKey;
use serde_json::{json, Map, Value};
use sha2::Sha256;

use crate::auth::check_auth;
use crate::http_utils::read_json_body;
use crate::state::AppState;

pub const GOOGLE_OAUTH_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const DEFAULT_GOOGLE_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";

pub async fn post_google_service_account_token(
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

    let Some(sa_json_str) = body_json
        .get("serviceAccountJson")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "serviceAccountJson required" })),
        )
            .into_response();
    };

    let scope = body_json
        .get("scope")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_GOOGLE_SCOPE);

    let sa: Value = match serde_json::from_str(sa_json_str) {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "invalid service account JSON" })),
            )
                .into_response();
        }
    };

    let Some(client_email) = sa.get("client_email").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "service account missing client_email / private_key" })),
        )
            .into_response();
    };
    let Some(private_key_pem) = sa.get("private_key").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "service account missing client_email / private_key" })),
        )
            .into_response();
    };

    let token_uri = sa
        .get("token_uri")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(GOOGLE_OAUTH_TOKEN_URI);

    if token_uri != GOOGLE_OAUTH_TOKEN_URI {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "unsupported token_uri" })),
        )
            .into_response();
    }

    let now_sec = chrono::Utc::now().timestamp();
    let mut hdr_map = Map::new();
    hdr_map.insert("alg".to_string(), json!("RS256"));
    hdr_map.insert("typ".to_string(), json!("JWT"));
    if let Some(kid) = sa.get("private_key_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        hdr_map.insert("kid".to_string(), json!(kid));
    }

    let payload = json!({
        "iss": client_email,
        "scope": scope,
        "aud": token_uri,
        "iat": now_sec,
        "exp": now_sec + 3600,
    });

    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&Value::Object(hdr_map)).unwrap_or_default()),
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap_or_default()),
    );

    let key_res = RsaPrivateKey::from_pkcs8_pem(private_key_pem)
        .or_else(|_| RsaPrivateKey::from_pkcs1_pem(private_key_pem));
    let Ok(rsa_key) = key_res else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "failed to sign with the provided private key" })),
        )
            .into_response();
    };

    let signing_key = SigningKey::<Sha256>::new(rsa_key);
    let signature = signing_key.sign(signing_input.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(signature.to_bytes());
    let assertion = format!("{signing_input}.{sig_b64}");

    let form_body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer")
        .append_pair("assertion", &assertion)
        .finish();

    let google_res = match state
        .proxy_client
        .post(token_uri)
        .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(reqwest::header::ACCEPT, "application/json")
        .body(form_body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": "OAuth token endpoint unreachable" })),
            )
                .into_response();
        }
    };

    let status = StatusCode::from_u16(google_res.status().as_u16())
        .unwrap_or(StatusCode::BAD_GATEWAY);
    let ct = google_res
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let text = google_res.text().await.unwrap_or_default();

    let mut rh = HeaderMap::new();
    if let Some(ct_str) = ct {
        if let Ok(hv) = HeaderValue::from_str(&ct_str) {
            rh.insert(header::CONTENT_TYPE, hv);
        }
    }
    (status, rh, Body::from(text)).into_response()
}
