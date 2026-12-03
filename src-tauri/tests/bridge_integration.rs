use axum::body::Body;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use pocketrisu_desktop_lib::bridge::{start_bridge, AssetSource, BridgeOptions, DESKTOP_TOKEN_HEADER};
use serde_json::{json, Value};
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as TungsteniteMsg;

async fn spawn_mock_server(router: Router) -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    addr
}

fn build_mock_pocketrisu_backend() -> Router {
    let valid_session = Arc::new("mock-session-cookie-value".to_string());
    let session_for_post = Arc::clone(&valid_session);
    let session_for_asset = Arc::clone(&valid_session);

    Router::new()
        .route(
            "/api/test_auth",
            get(|| async { Json(json!({ "status": "incorrect" })) }),
        )
        .route(
            "/api/session",
            post(move |headers: HeaderMap| {
                let token = Arc::clone(&session_for_post);
                async move {
                    let auth = headers
                        .get("risu-auth")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth != "valid-jwt" {
                        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Invalid Signature" })))
                            .into_response();
                    }
                    let cookie = format!(
                        "risu-session={}; HttpOnly; SameSite=Strict; Secure; Domain=risu.example.com; Max-Age=604800; Path=/",
                        token
                    );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::SET_COOKIE, cookie)
                        .body(Body::from(r#"{"ok":true}"#))
                        .unwrap()
                }
            }),
        )
        .route(
            "/api/asset/{hex}",
            get(move |headers: HeaderMap| {
                let expected = Arc::clone(&session_for_asset);
                async move {
                    let cookie = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if !cookie.contains(&format!("risu-session={}", expected)) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "image/png")
                        .body(Body::from(vec![0x89, 0x50, 0x4E, 0x47]))
                        .unwrap()
                }
            }),
        )
        .route(
            "/api/read",
            get(|headers: HeaderMap| async move {
                let fp = headers
                    .get("file-path")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                Response::builder()
                    .status(StatusCode::OK)
                    .header("x-db-etag", "etag-12345")
                    .header("x-echo-file-path", fp)
                    .body(Body::from(vec![1u8, 2, 3, 4]))
                    .unwrap()
            }),
        )
        .route(
            "/api/model-jobs/{id}/stream",
            get(|| async {
                let chunks = vec![
                    Ok::<_, std::io::Error>(axum::body::Bytes::from("data: chunk-1\n\n")),
                    Ok::<_, std::io::Error>(axum::body::Bytes::from("data: chunk-2\n\n")),
                ];
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .header("x-model-job-upstream-status", "200")
                    .body(Body::from_stream(futures_util::stream::iter(chunks)))
                    .unwrap()
            }),
        )
        .route(
            "/proxy-stream-jobs/{id}/ws",
            get(|ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|mut socket| async move {
                    let _ = socket
                        .send(Message::Text("{\"type\":\"job_accepted\"}".into()))
                        .await;
                    if let Some(Ok(Message::Text(text))) = socket.next().await {
                        let _ = socket.send(Message::Text(format!("echo:{text}").into())).await;
                    }
                })
            }),
        )
}

fn build_mock_limited_rust_server() -> Router {
    Router::new().route("/healthz", get(|| async { Json(json!({ "status": "ok" })) }))
}

fn create_temp_dist() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("index.html"),
        "<!DOCTYPE html><html><head><title>PocketRisu</title></head><body><div id=\"app\"></div></body></html>",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("assets")).unwrap();
    fs::write(
        dir.path().join("assets").join("app.js"),
        "console.log('pocketrisu');",
    )
    .unwrap();
    dir
}

#[tokio::test]
async fn detects_limited_rust_backend_and_redirects_to_setup() {
    let rust_proto_addr = spawn_mock_server(build_mock_limited_rust_server()).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        bind_port: 0,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{rust_proto_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.10.0-test".to_string(),
    })
    .await
    .unwrap();

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // GET / must redirect to setup when pointed at limited Rust server
    let root_resp = client.get(format!("{}/", bridge.base_url)).send().await.unwrap();
    assert_eq!(root_resp.status(), StatusCode::FOUND);
    assert_eq!(
        root_resp.headers().get(header::LOCATION).unwrap(),
        "/__desktop/setup"
    );

    // Status API reports limited_rust_backend explicitly
    let status_json: Value = client
        .get(format!("{}/__desktop/api/status", bridge.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status_json["probe"]["kind"], "limited_rust_backend");
    assert_eq!(status_json["probe"]["statusCode"], 404);
}

#[tokio::test]
async fn switches_backend_via_protected_setup_api_and_proxies_auth_assets_sse_and_ws() {
    let backend_addr = spawn_mock_server(build_mock_pocketrisu_backend()).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    // Start pointed at an unreachable port first
    let dead_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);

    let bridge = start_bridge(BridgeOptions {
        bind_port: 0,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://127.0.0.1:{dead_port}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.10.0-test".to_string(),
    })
    .await
    .unwrap();

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // 1. Unreachable backend redirects to /__desktop/setup
    let root_resp = client.get(format!("{}/", bridge.base_url)).send().await.unwrap();
    assert_eq!(root_resp.status(), StatusCode::FOUND);

    // 2. Setup page renders with embedded token
    let setup_html = client
        .get(format!("{}/__desktop/setup", bridge.base_url))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(setup_html.contains(&bridge.desktop_token));

    // 3. Desktop config mutation rejects missing token and cross-origin requests
    let no_token = client
        .post(format!("{}/__desktop/api/config", bridge.base_url))
        .json(&json!({ "backendUrl": format!("http://{backend_addr}") }))
        .send()
        .await
        .unwrap();
    assert_eq!(no_token.status(), StatusCode::FORBIDDEN);

    let cross_origin = client
        .post(format!("{}/__desktop/api/config", bridge.base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, "https://evil.example")
        .json(&json!({ "backendUrl": format!("http://{backend_addr}") }))
        .send()
        .await
        .unwrap();
    assert_eq!(cross_origin.status(), StatusCode::FORBIDDEN);

    // 4. Valid config update persists backend.json and switches live bridge target
    let saved_resp = client
        .post(format!("{}/__desktop/api/config", bridge.base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, &bridge.base_url)
        .json(&json!({ "backendUrl": format!("http://{backend_addr}") }))
        .send()
        .await
        .unwrap();
    assert_eq!(saved_resp.status(), StatusCode::OK);
    let saved_json: Value = saved_resp.json().await.unwrap();
    assert_eq!(saved_json["probe"]["kind"], "compatible");
    assert_eq!(saved_json["probe"]["authStatus"], "incorrect");
    assert!(config_dir.path().join("backend.json").is_file());

    // 5. GET / now serves packaged index.html with injected Node/PatchSync/Desktop globals
    let index_resp = client.get(format!("{}/", bridge.base_url)).send().await.unwrap();
    assert_eq!(index_resp.status(), StatusCode::OK);
    let index_html = index_resp.text().await.unwrap();
    assert!(index_html.contains("globalThis.__NODE__ = true"));
    assert!(index_html.contains("globalThis.__PATCH_SYNC__ = true"));
    assert!(index_html.contains("globalThis.__POCKETRISU_DESKTOP__ = true"));

    // Static frontend asset served from packaged dist
    let js_resp = client
        .get(format!("{}/assets/app.js", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(js_resp.status(), StatusCode::OK);
    assert_eq!(js_resp.text().await.unwrap(), "console.log('pocketrisu');");

    // 6. Session cookie issuance strips Secure/Domain while preserving HttpOnly + SameSite=Strict
    let session_resp = client
        .post(format!("{}/api/session", bridge.base_url))
        .header("risu-auth", "valid-jwt")
        .send()
        .await
        .unwrap();
    assert_eq!(session_resp.status(), StatusCode::OK);
    let set_cookie = session_resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(set_cookie.contains("risu-session=mock-session-cookie-value"));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));
    assert!(!set_cookie.to_ascii_lowercase().contains("secure"));
    assert!(!set_cookie.to_ascii_lowercase().contains("domain="));

    // 7. Cookie-authenticated asset request works through bridge
    let asset_resp = client
        .get(format!("{}/api/asset/6173736574", bridge.base_url))
        .header(header::COOKIE, "risu-session=mock-session-cookie-value")
        .send()
        .await
        .unwrap();
    assert_eq!(asset_resp.status(), StatusCode::OK);
    assert_eq!(asset_resp.headers().get(header::CONTENT_TYPE).unwrap(), "image/png");
    assert_eq!(asset_resp.bytes().await.unwrap().as_ref(), &[0x89, 0x50, 0x4E, 0x47]);

    // 8. Custom headers (file-path, x-db-etag) preserved on /api/read
    let read_resp = client
        .get(format!("{}/api/read", bridge.base_url))
        .header("file-path", "6461746162617365")
        .send()
        .await
        .unwrap();
    assert_eq!(read_resp.status(), StatusCode::OK);
    assert_eq!(read_resp.headers().get("x-db-etag").unwrap(), "etag-12345");
    assert_eq!(
        read_resp.headers().get("x-echo-file-path").unwrap(),
        "6461746162617365"
    );

    // 9. SSE streaming preserves headers and chunks
    let sse_resp = client
        .get(format!("{}/api/model-jobs/job-1/stream", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    assert_eq!(
        sse_resp.headers().get("x-model-job-upstream-status").unwrap(),
        "200"
    );
    let sse_text = sse_resp.text().await.unwrap();
    assert_eq!(sse_text, "data: chunk-1\n\ndata: chunk-2\n\n");

    // 10. WebSocket relay on /proxy-stream-jobs/:id/ws works bidirectionally
    let ws_url = format!(
        "ws://127.0.0.1:{}/proxy-stream-jobs/job-1/ws?risu-auth=valid-jwt",
        bridge.addr.port()
    );
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let first = ws_stream.next().await.unwrap().unwrap();
    assert_eq!(first.to_text().unwrap(), "{\"type\":\"job_accepted\"}");

    ws_stream
        .send(TungsteniteMsg::Text("hello".into()))
        .await
        .unwrap();
    let echoed = ws_stream.next().await.unwrap().unwrap();
    assert_eq!(echoed.to_text().unwrap(), "echo:hello");
}
