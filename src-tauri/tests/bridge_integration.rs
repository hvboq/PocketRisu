use axum::body::Body;
use axum::extract::ws::{CloseFrame as AxumCloseFrame, Message, WebSocketUpgrade};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use pocketrisu_desktop_lib::bridge::{
    start_bridge, AssetSource, BridgeOptions, DESKTOP_TOKEN_HEADER,
};
use pocketrisu_desktop_lib::config::{
    backend_cookie_prefix, load_saved_config, persist_backend_port, save_config,
};
use serde_json::{json, Value};
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as TungsteniteMsg;

async fn spawn_mock_server(router: Router) -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    addr
}

fn build_mock_pocketrisu_backend(session_value: &str) -> Router {
    let valid_session = Arc::new(session_value.to_string());
    let session_for_post = Arc::clone(&valid_session);
    let session_for_asset = Arc::clone(&valid_session);

    Router::new()
        .route(
            "/api/test_auth",
            get(|| async { Json(json!({ "status": "incorrect" })) }),
        )
        .route(
            "/api/asset-manifests/stats",
            get(|| async { Json(json!({ "total": 0 })) }),
        )
        .route(
            "/api/risu-account/config",
            get(|| async { Json(json!({ "enabled": true })) }),
        )
        .route(
            "/api/echo-cookie",
            get(|headers: HeaderMap| async move {
                let cookie = headers
                    .get(header::COOKIE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let origin = headers
                    .get(header::ORIGIN)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                Json(json!({ "cookie": cookie, "origin": origin }))
            }),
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
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({ "error": "Invalid Signature" })),
                        )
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
                ws.protocols(["chat", "binary"]).on_upgrade(|mut socket| async move {
                    let _ = socket
                        .send(Message::Text("{\"type\":\"job_accepted\"}".into()))
                        .await;
                    while let Some(Ok(msg)) = socket.next().await {
                        match msg {
                            Message::Text(text) if text.as_str() == "close-me" => {
                                let _ = socket
                                    .send(Message::Close(Some(AxumCloseFrame {
                                        code: 4001,
                                        reason: "custom reason".into(),
                                    })))
                                    .await;
                                break;
                            }
                            Message::Text(text) => {
                                let _ = socket
                                    .send(Message::Text(format!("echo:{text}").into()))
                                    .await;
                            }
                            Message::Close(_) => break,
                            _ => {}
                        }
                    }
                })
            }),
        )
}

fn build_mock_limited_rust_server() -> Router {
    Router::new().route(
        "/healthz",
        get(|| async { Json(json!({ "status": "ok" })) }),
    )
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

fn extract_cookie_pair(set_cookie: &str) -> String {
    set_cookie
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

#[tokio::test]
async fn detects_limited_rust_backend_and_redirects_to_setup() {
    let rust_proto_addr = spawn_mock_server(build_mock_limited_rust_server()).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{rust_proto_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    assert!(bridge.has_active_app_listener());
    assert_eq!(bridge.initial_window_url(), format!("{}/", bridge.base_url));

    // GET / must redirect to the isolated control origin setup page when pointed at limited Rust server
    let root_resp = client
        .get(format!("{}/", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(root_resp.status(), StatusCode::FOUND);
    assert_eq!(
        root_resp.headers().get(header::LOCATION).unwrap(),
        &format!("{}/__desktop/setup", bridge.control_base_url)
    );

    // Status API reports limited_rust_backend explicitly
    let status_json: Value = client
        .get(format!("{}/__desktop/api/status", bridge.control_base_url))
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
    let backend_addr =
        spawn_mock_server(build_mock_pocketrisu_backend("mock-session-cookie-value")).await;
    let backend_url = format!("http://{backend_addr}");
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    // Start pointed at an unreachable port first
    let dead_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://127.0.0.1:{dead_port}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // 1. Unreachable backend redirects to control origin's /__desktop/setup
    let root_resp = client
        .get(format!("{}/", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(root_resp.status(), StatusCode::FOUND);
    assert_eq!(
        root_resp.headers().get(header::LOCATION).unwrap(),
        &format!("{}/__desktop/setup", bridge.control_base_url)
    );

    // 2. Setup page renders on control origin with strict headers and embedded token,
    //    and is NEVER exposed on the web app origin.
    let app_setup_resp = client
        .get(format!("{}/__desktop/setup", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(app_setup_resp.status(), StatusCode::NOT_FOUND);
    let app_status_resp = client
        .get(format!("{}/__desktop/api/status", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(app_status_resp.status(), StatusCode::NOT_FOUND);

    let setup_resp = client
        .get(format!("{}/__desktop/setup", bridge.control_base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(setup_resp.status(), StatusCode::OK);
    assert_eq!(
        setup_resp.headers().get(header::X_FRAME_OPTIONS).unwrap(),
        "DENY"
    );
    assert_eq!(
        setup_resp
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );
    assert_eq!(
        setup_resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    let csp = setup_resp
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.contains("frame-ancestors 'none'"));
    let setup_html = setup_resp.text().await.unwrap();
    assert!(setup_html.contains(&bridge.desktop_token));

    // 3. Desktop config mutation rejects missing token and cross-origin requests
    let no_token = client
        .post(format!("{}/__desktop/api/config", bridge.control_base_url))
        .json(&json!({ "backendUrl": &backend_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(no_token.status(), StatusCode::FORBIDDEN);

    let cross_origin = client
        .post(format!("{}/__desktop/api/config", bridge.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, "https://evil.example")
        .json(&json!({ "backendUrl": &backend_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(cross_origin.status(), StatusCode::FORBIDDEN);

    let app_origin_on_control = client
        .post(format!("{}/__desktop/api/config", bridge.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, &bridge.base_url)
        .json(&json!({ "backendUrl": &backend_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(app_origin_on_control.status(), StatusCode::FORBIDDEN);

    // 4. Valid config update persists backend.json and returns backend's dedicated stable origin
    let saved_resp = client
        .post(format!("{}/__desktop/api/config", bridge.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, &bridge.control_base_url)
        .json(&json!({ "backendUrl": &backend_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(saved_resp.status(), StatusCode::OK);
    let saved_json: Value = saved_resp.json().await.unwrap();
    assert_eq!(saved_json["saved"], true);
    assert_eq!(saved_json["probe"]["kind"], "compatible");
    assert_eq!(saved_json["probe"]["authStatus"], "incorrect");
    assert!(config_dir.path().join("backend.json").is_file());

    let target_origin = saved_json["targetOrigin"].as_str().unwrap().to_string();
    assert_ne!(target_origin, bridge.base_url);
    assert_ne!(target_origin, bridge.control_base_url);
    assert_eq!(bridge.active_base_url(), target_origin);

    // Loopback Origin is rewritten to upstream backend origin on proxied API requests
    let origin_echo: Value = client
        .get(format!("{target_origin}/api/echo-cookie"))
        .header(header::ORIGIN, &target_origin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(origin_echo["origin"], backend_url);

    // 5. GET / on the new backend's stable origin serves packaged index.html with injected globals
    let index_resp = client
        .get(format!("{target_origin}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(index_resp.status(), StatusCode::OK);
    let index_html = index_resp.text().await.unwrap();
    assert!(index_html.contains("globalThis.__NODE__ = true"));
    assert!(index_html.contains("globalThis.__PATCH_SYNC__ = true"));
    assert!(index_html.contains("globalThis.__POCKETRISU_DESKTOP__ = true"));

    // Static frontend asset served from packaged dist
    let js_resp = client
        .get(format!("{target_origin}/assets/app.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(js_resp.status(), StatusCode::OK);
    assert_eq!(js_resp.text().await.unwrap(), "console.log('pocketrisu');");

    // 1.18.0 API routes proxy cleanly
    let manifests_resp = client
        .get(format!("{target_origin}/api/asset-manifests/stats"))
        .send()
        .await
        .unwrap();
    assert_eq!(manifests_resp.status(), StatusCode::OK);
    let account_cfg_resp = client
        .get(format!("{target_origin}/api/risu-account/config"))
        .send()
        .await
        .unwrap();
    assert_eq!(account_cfg_resp.status(), StatusCode::OK);

    // 6. Session cookie issuance namespaces cookie per backend and strips Secure/Domain
    let session_resp = client
        .post(format!("{target_origin}/api/session"))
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
    let expected_prefix = backend_cookie_prefix(&backend_url);
    assert!(set_cookie.starts_with(&format!(
        "{expected_prefix}risu-session=mock-session-cookie-value"
    )));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));
    assert!(!set_cookie.to_ascii_lowercase().contains("secure"));
    assert!(!set_cookie.to_ascii_lowercase().contains("domain="));

    let namespaced_cookie_pair = extract_cookie_pair(&set_cookie);

    // 7. Cookie-authenticated asset request unwraps namespaced cookie cleanly
    let asset_resp = client
        .get(format!("{target_origin}/api/asset/6173736574"))
        .header(header::COOKIE, &namespaced_cookie_pair)
        .send()
        .await
        .unwrap();
    assert_eq!(asset_resp.status(), StatusCode::OK);
    assert_eq!(
        asset_resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(
        asset_resp.bytes().await.unwrap().as_ref(),
        &[0x89, 0x50, 0x4E, 0x47]
    );

    // 8. Custom headers (file-path, x-db-etag) preserved on /api/read
    let read_resp = client
        .get(format!("{target_origin}/api/read"))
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
        .get(format!("{target_origin}/api/model-jobs/job-1/stream"))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    assert_eq!(
        sse_resp
            .headers()
            .get("x-model-job-upstream-status")
            .unwrap(),
        "200"
    );
    let sse_text = sse_resp.text().await.unwrap();
    assert_eq!(sse_text, "data: chunk-1\n\ndata: chunk-2\n\n");

    // 10. WebSocket relay on /proxy-stream-jobs/:id/ws works bidirectionally
    let ws_port = url::Url::parse(&target_origin).unwrap().port().unwrap();
    let ws_url = format!("ws://127.0.0.1:{ws_port}/proxy-stream-jobs/job-1/ws?risu-auth=valid-jwt");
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

#[tokio::test]
async fn preserves_stable_origin_across_relaunch_and_isolates_cookies_across_backends() {
    let backend_a_addr = spawn_mock_server(build_mock_pocketrisu_backend("session-token-A")).await;
    let backend_b_addr = spawn_mock_server(build_mock_pocketrisu_backend("session-token-B")).await;
    let backend_a_url = format!("http://{backend_a_addr}");
    let backend_b_url = format!("http://{backend_b_addr}");

    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // Launch 1 against Backend A
    let mut bridge1 = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_a_url.clone()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();
    let origin_a_first = bridge1.base_url.clone();

    let session_a_resp = client
        .post(format!("{origin_a_first}/api/session"))
        .header("risu-auth", "valid-jwt")
        .send()
        .await
        .unwrap();
    assert_eq!(session_a_resp.status(), StatusCode::OK);
    let cookie_a = extract_cookie_pair(
        session_a_resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap(),
    );

    // Save Backend A explicitly and shut down Launch 1 (simulate app quit)
    let save_a = client
        .post(format!("{}/__desktop/api/config", bridge1.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge1.desktop_token)
        .header(header::ORIGIN, &bridge1.control_base_url)
        .json(&json!({ "backendUrl": &backend_a_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(save_a.status(), StatusCode::OK);
    bridge1.shutdown();
    drop(bridge1);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Launch 2 (relaunch without env override — loads saved backend.json)
    let bridge2 = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: None,
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    // Same backend MUST bind the exact same stable origin across relaunches
    assert_eq!(bridge2.base_url, origin_a_first);

    // Persisted Backend A cookie still authenticates Backend A after relaunch
    let asset_a_after_relaunch = client
        .get(format!("{}/api/asset/6173736574", bridge2.base_url))
        .header(header::COOKIE, &cookie_a)
        .send()
        .await
        .unwrap();
    assert_eq!(asset_a_after_relaunch.status(), StatusCode::OK);

    // Switch to Backend B via Setup API on control origin
    let switch_to_b = client
        .post(format!("{}/__desktop/api/config", bridge2.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge2.desktop_token)
        .header(header::ORIGIN, &bridge2.control_base_url)
        .json(&json!({ "backendUrl": &backend_b_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(switch_to_b.status(), StatusCode::OK);
    let switch_b_json: Value = switch_to_b.json().await.unwrap();
    let origin_b = switch_b_json["targetOrigin"].as_str().unwrap().to_string();
    assert_ne!(origin_b, origin_a_first);

    // Superseded Backend A app listener is retired cleanly
    match client
        .get(format!("{origin_a_first}/api/test_auth"))
        .send()
        .await
    {
        Ok(resp) => panic!(
            "Expected retired origin {origin_a_first} to reject connections, but got status {}",
            resp.status()
        ),
        Err(_) => {}
    }

    // Simulate WebView2 sending Backend A's host-scoped loopback cookie + an unprefixed cookie to Backend B
    let leak_probe: Value = client
        .get(format!("{origin_b}/api/echo-cookie"))
        .header(header::COOKIE, format!("{cookie_a}; risu-session=raw-leak"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        leak_probe["cookie"], "",
        "Backend B must never receive Backend A or unprefixed cookies"
    );

    let asset_b_unauth = client
        .get(format!("{origin_b}/api/asset/6173736574"))
        .header(header::COOKIE, &cookie_a)
        .send()
        .await
        .unwrap();
    assert_eq!(asset_b_unauth.status(), StatusCode::UNAUTHORIZED);

    // Authenticate on Backend B and verify both cookies coexist cleanly with strict per-backend filtering
    let session_b_resp = client
        .post(format!("{origin_b}/api/session"))
        .header("risu-auth", "valid-jwt")
        .send()
        .await
        .unwrap();
    assert_eq!(session_b_resp.status(), StatusCode::OK);
    let cookie_b = extract_cookie_pair(
        session_b_resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap(),
    );

    let combined_jar = format!("{cookie_a}; {cookie_b}");
    let echo_b: Value = client
        .get(format!("{origin_b}/api/echo-cookie"))
        .header(header::COOKIE, &combined_jar)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(echo_b["cookie"], "risu-session=session-token-B");

    // Switching back to Backend A returns its exact original stable origin and forwards ONLY Backend A's cookie
    let switch_back_a = client
        .post(format!("{}/__desktop/api/config", bridge2.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge2.desktop_token)
        .header(header::ORIGIN, &bridge2.control_base_url)
        .json(&json!({ "backendUrl": &backend_a_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(switch_back_a.status(), StatusCode::OK);
    let switch_a_json: Value = switch_back_a.json().await.unwrap();
    assert_eq!(switch_a_json["targetOrigin"], origin_a_first);

    let echo_a: Value = client
        .get(format!("{origin_a_first}/api/echo-cookie"))
        .header(header::COOKIE, &combined_jar)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(echo_a["cookie"], "risu-session=session-token-A");
}

#[tokio::test]
async fn handles_saved_port_collision_gracefully_and_reassigns_port() {
    let backend_addr = spawn_mock_server(build_mock_pocketrisu_backend("tok")).await;
    let backend_url = format!("http://{backend_addr}");
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let occupied = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let busy_port = occupied.local_addr().unwrap().port();
    save_config(config_dir.path(), &backend_url).unwrap();
    persist_backend_port(config_dir.path(), &backend_url, busy_port).unwrap();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: None,
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    assert!(!bridge.has_active_app_listener());
    assert!(bridge.base_url.is_empty());
    assert_eq!(
        bridge.initial_window_url(),
        format!("{}/__desktop/setup", bridge.control_base_url)
    );

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let status_json: Value = client
        .get(format!("{}/__desktop/api/status", bridge.control_base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status_json["portConflict"]["port"], busy_port);
    assert_eq!(status_json["portConflict"]["backendUrl"], backend_url);

    let reassign_resp = client
        .post(format!(
            "{}/__desktop/api/reassign-port",
            bridge.control_base_url
        ))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, &bridge.control_base_url)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(reassign_resp.status(), StatusCode::OK);
    let reassigned: Value = reassign_resp.json().await.unwrap();
    assert!(reassigned.get("portConflict").is_none());
    let new_origin = reassigned["targetOrigin"].as_str().unwrap().to_string();
    assert!(!new_origin.is_empty());
    assert!(bridge.has_active_app_listener());
    assert_eq!(bridge.active_base_url(), new_origin);

    let index_resp = client.get(format!("{new_origin}/")).send().await.unwrap();
    assert_eq!(index_resp.status(), StatusCode::OK);

    drop(occupied);
}

#[tokio::test]
async fn config_probes_before_saving_unless_forced() {
    let backend_addr = spawn_mock_server(build_mock_pocketrisu_backend("tok")).await;
    let backend_url = format!("http://{backend_addr}");
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let dead_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);
    let unreachable_url = format!("http://127.0.0.1:{dead_port}");

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_url.clone()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();
    let initial_origin = bridge.base_url.clone();

    let initial_saved = load_saved_config(config_dir.path()).unwrap();
    assert_eq!(initial_saved.backend_url, None);
    assert!(initial_saved.backend_ports.contains_key(&backend_url));

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // Without force, an unreachable backend must NOT overwrite config or active origin
    let unforced_resp = client
        .post(format!("{}/__desktop/api/config", bridge.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, &bridge.control_base_url)
        .json(&json!({ "backendUrl": &unreachable_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(unforced_resp.status(), StatusCode::OK);
    let unforced: Value = unforced_resp.json().await.unwrap();
    assert_eq!(unforced["saved"], false);
    assert_eq!(unforced["probe"]["kind"], "unreachable");
    assert_eq!(unforced["targetOrigin"], initial_origin);
    assert_eq!(bridge.active_backend_url(), backend_url);
    let after_unforced = load_saved_config(config_dir.path()).unwrap();
    assert_eq!(after_unforced, initial_saved);
    assert!(!after_unforced.backend_ports.contains_key(&unreachable_url));

    // With force: true, the unreachable URL is persisted and activated
    let forced_resp = client
        .post(format!("{}/__desktop/api/config", bridge.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, &bridge.control_base_url)
        .json(&json!({ "backendUrl": &unreachable_url, "force": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(forced_resp.status(), StatusCode::OK);
    let forced: Value = forced_resp.json().await.unwrap();
    assert_eq!(forced["saved"], true);
    let forced_origin = forced["targetOrigin"].as_str().unwrap().to_string();
    assert_ne!(forced_origin, initial_origin);
    assert_eq!(bridge.active_backend_url(), unreachable_url);
    assert!(config_dir.path().join("backend.json").is_file());

    // ?force_app=1 opens frontend even when backend probe fails
    let force_app_resp = client
        .get(format!("{forced_origin}/?force_app=1"))
        .send()
        .await
        .unwrap();
    assert_eq!(force_app_resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn websocket_proxy_enforces_origin_negotiates_subprotocol_and_preserves_close_frame() {
    let backend_addr = spawn_mock_server(build_mock_pocketrisu_backend("tok")).await;
    let backend_url = format!("http://{backend_addr}");
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_url),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let ws_port = url::Url::parse(&bridge.base_url).unwrap().port().unwrap();
    let ws_url = format!("ws://127.0.0.1:{ws_port}/proxy-stream-jobs/job-1/ws");

    // 1. Cross-origin WebSocket upgrade must be rejected with 403
    let mut bad_origin_req = ws_url.clone().into_client_request().unwrap();
    bad_origin_req
        .headers_mut()
        .insert("origin", "https://evil.example".parse().unwrap());
    let err = tokio_tungstenite::connect_async(bad_origin_req)
        .await
        .unwrap_err();
    match err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status(), 403);
        }
        other => panic!("Expected HTTP 403 rejection, got: {other:?}"),
    }

    // 2. Cross-site Sec-Fetch-Site must be rejected with 403
    let mut bad_site_req = ws_url.clone().into_client_request().unwrap();
    bad_site_req
        .headers_mut()
        .insert("sec-fetch-site", "cross-site".parse().unwrap());
    let err = tokio_tungstenite::connect_async(bad_site_req)
        .await
        .unwrap_err();
    match err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status(), 403);
        }
        other => panic!("Expected HTTP 403 rejection, got: {other:?}"),
    }

    // 3. Valid Origin + multiple offered protocols selects the upstream-chosen protocol ("chat")
    let mut valid_req = ws_url.into_client_request().unwrap();
    valid_req
        .headers_mut()
        .insert("origin", bridge.base_url.parse().unwrap());
    valid_req
        .headers_mut()
        .insert("sec-websocket-protocol", "foo, chat".parse().unwrap());
    let (mut ws_stream, ws_resp) = tokio_tungstenite::connect_async(valid_req).await.unwrap();
    assert_eq!(
        ws_resp
            .headers()
            .get("sec-websocket-protocol")
            .unwrap()
            .to_str()
            .unwrap(),
        "chat"
    );

    let first = ws_stream.next().await.unwrap().unwrap();
    assert_eq!(first.to_text().unwrap(), "{\"type\":\"job_accepted\"}");

    // 4. Close frame code + reason from upstream are preserved across the bridge
    ws_stream
        .send(TungsteniteMsg::Text("close-me".into()))
        .await
        .unwrap();
    let close_msg = ws_stream.next().await.unwrap().unwrap();
    match close_msg {
        TungsteniteMsg::Close(Some(frame)) => {
            assert_eq!(u16::from(frame.code), 4001);
            assert_eq!(frame.reason.as_str(), "custom reason");
        }
        other => panic!("Expected CloseFrame(4001), got: {other:?}"),
    }
}
