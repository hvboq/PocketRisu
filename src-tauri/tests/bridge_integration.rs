use axum::body::Body;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use pocketrisu_desktop_lib::bridge::{start_bridge, AssetSource, BridgeOptions, DESKTOP_TOKEN_HEADER};
use pocketrisu_desktop_lib::config::{
    backend_cookie_prefix, deterministic_port_for_backend, load_saved_config, persist_backend_port,
    save_config, DEFAULT_BACKEND_URL,
};
use serde_json::{json, Value};
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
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
                Json(json!({ "cookie": cookie }))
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
    let backend_addr = spawn_mock_server(build_mock_pocketrisu_backend("mock-session-cookie-value")).await;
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
        .json(&json!({ "backendUrl": &backend_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(no_token.status(), StatusCode::FORBIDDEN);

    let cross_origin = client
        .post(format!("{}/__desktop/api/config", bridge.base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, "https://evil.example")
        .json(&json!({ "backendUrl": &backend_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(cross_origin.status(), StatusCode::FORBIDDEN);

    // 4. Valid config update persists backend.json and returns backend's dedicated stable origin
    let saved_resp = client
        .post(format!("{}/__desktop/api/config", bridge.base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, &bridge.base_url)
        .json(&json!({ "backendUrl": &backend_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(saved_resp.status(), StatusCode::OK);
    let saved_json: Value = saved_resp.json().await.unwrap();
    assert_eq!(saved_json["probe"]["kind"], "compatible");
    assert_eq!(saved_json["probe"]["authStatus"], "incorrect");
    assert!(config_dir.path().join("backend.json").is_file());

    let target_origin = saved_json["targetOrigin"].as_str().unwrap().to_string();
    assert_ne!(target_origin, bridge.base_url);
    assert_eq!(bridge.active_base_url(), target_origin);

    // 5. GET / on the new backend's stable origin serves packaged index.html with injected globals
    let index_resp = client.get(format!("{target_origin}/")).send().await.unwrap();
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
    assert!(set_cookie.starts_with(&format!("{expected_prefix}risu-session=mock-session-cookie-value")));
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
    assert_eq!(asset_resp.headers().get(header::CONTENT_TYPE).unwrap(), "image/png");
    assert_eq!(asset_resp.bytes().await.unwrap().as_ref(), &[0x89, 0x50, 0x4E, 0x47]);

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
        sse_resp.headers().get("x-model-job-upstream-status").unwrap(),
        "200"
    );
    let sse_text = sse_resp.text().await.unwrap();
    assert_eq!(sse_text, "data: chunk-1\n\ndata: chunk-2\n\n");

    // 10. WebSocket relay on /proxy-stream-jobs/:id/ws works bidirectionally
    let ws_port = url::Url::parse(&target_origin).unwrap().port().unwrap();
    let ws_url = format!(
        "ws://127.0.0.1:{ws_port}/proxy-stream-jobs/job-1/ws?risu-auth=valid-jwt"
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
        .post(format!("{origin_a_first}/__desktop/api/config"))
        .header(DESKTOP_TOKEN_HEADER, &bridge1.desktop_token)
        .header(header::ORIGIN, &origin_a_first)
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

    // Switch to Backend B via Setup API
    let switch_to_b = client
        .post(format!("{}/__desktop/api/config", bridge2.base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge2.desktop_token)
        .header(header::ORIGIN, &bridge2.base_url)
        .json(&json!({ "backendUrl": &backend_b_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(switch_to_b.status(), StatusCode::OK);
    let switch_b_json: Value = switch_to_b.json().await.unwrap();
    let origin_b = switch_b_json["targetOrigin"].as_str().unwrap().to_string();
    assert_ne!(origin_b, origin_a_first);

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
    assert_eq!(leak_probe["cookie"], "", "Backend B must never receive Backend A or unprefixed cookies");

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
        .post(format!("{origin_b}/__desktop/api/config"))
        .header(DESKTOP_TOKEN_HEADER, &bridge2.desktop_token)
        .header(header::ORIGIN, &origin_b)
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
async fn skips_ports_reserved_by_other_backends_on_preferred_port_collision() {
    let backend_a_url = "http://127.0.0.1:16101".to_string();
    let backend_b_url = "http://127.0.0.1:16102".to_string();

    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    // Deliberately pre-assign Backend B's preferred deterministic port to Backend A
    // (simulating a hash collision across separate launches where port is currently free).
    let preferred_b = deterministic_port_for_backend(&backend_b_url);
    persist_backend_port(config_dir.path(), &backend_a_url, preferred_b).unwrap();

    // Launch for Backend B MUST skip preferred_b even though preferred_b is not bound!
    let mut bridge_b = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_b_url.clone()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let port_b = bridge_b.addr.port();
    assert_ne!(
        port_b, preferred_b,
        "Backend B must skip port already persisted for Backend A"
    );

    let saved = load_saved_config(config_dir.path()).unwrap();
    assert_eq!(saved.backend_ports.get(&backend_a_url).copied(), Some(preferred_b));
    assert_eq!(saved.backend_ports.get(&backend_b_url).copied(), Some(port_b));

    bridge_b.shutdown();
    drop(bridge_b);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Subsequent launch for Backend B MUST keep its own distinct persisted port_b
    let bridge_b_relaunch = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_b_url),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();
    assert_eq!(bridge_b_relaunch.addr.port(), port_b);
}

#[tokio::test]
async fn rejects_occupied_persisted_port_without_silently_replacing_saved_origin() {
    let backend_a_url = "http://127.0.0.1:16103".to_string();
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let mut bridge_first = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_a_url.clone()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();
    let saved_port = bridge_first.addr.port();
    bridge_first.shutdown();
    drop(bridge_first);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Occupy the saved port with an unrelated listener
    let blocker = TcpListener::bind(("127.0.0.1", saved_port)).await.unwrap();

    let err = match start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_a_url.clone()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    {
        Ok(_) => panic!("Expected error when persisted origin port is occupied"),
        Err(e) => e,
    };

    assert!(err.contains("already in use"), "Unexpected error: {err}");
    assert!(err.contains(&saved_port.to_string()), "Error should cite saved port: {err}");

    // Verify saved port mapping was NOT silently replaced
    let saved = load_saved_config(config_dir.path()).unwrap();
    assert_eq!(saved.backend_ports.get(&backend_a_url).copied(), Some(saved_port));

    drop(blocker);
}

#[tokio::test]
async fn subpath_backend_rewrites_cookie_paths_origin_referer_and_redirects() {
    let addr_cell = Arc::new(std::sync::OnceLock::<SocketAddr>::new());
    let addr_for_redirect = Arc::clone(&addr_cell);

    let router = Router::new()
        .route(
            "/subpath/api/test_auth",
            get(|| async { Json(json!({ "status": "incorrect" })) }),
        )
        .route(
            "/subpath/api/session",
            post(|| async {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(
                        header::SET_COOKIE,
                        "risu-session=subtok; HttpOnly; SameSite=Strict; Secure; Path=/subpath",
                    )
                    .body(Body::from(r#"{"ok":true}"#))
                    .unwrap()
            }),
        )
        .route(
            "/subpath/api/echo-headers",
            get(|headers: HeaderMap| async move {
                let get_h = |name: header::HeaderName| {
                    headers
                        .get(&name)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string()
                };
                Json(json!({
                    "origin": get_h(header::ORIGIN),
                    "referer": get_h(header::REFERER),
                    "cookie": get_h(header::COOKIE),
                }))
            }),
        )
        .route(
            "/subpath/api/redirect",
            get(move || {
                let addr = addr_for_redirect.get().copied().unwrap();
                async move {
                    Response::builder()
                        .status(StatusCode::FOUND)
                        .header(header::LOCATION, format!("http://{addr}/subpath/api/done?ok=1"))
                        .body(Body::empty())
                        .unwrap()
                }
            }),
        );

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let backend_addr = listener.local_addr().unwrap();
    let _ = addr_cell.set(backend_addr);
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let backend_url = format!("http://{backend_addr}/subpath");
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();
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

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // 1. Cookie Path=/subpath is rewritten to Path=/
    let session_resp = client
        .post(format!("{}/api/session", bridge.base_url))
        .send()
        .await
        .unwrap();
    let set_cookie = session_resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let expected_prefix = backend_cookie_prefix(&backend_url);
    assert!(set_cookie.starts_with(&format!("{expected_prefix}risu-session=subtok")));
    assert!(set_cookie.contains("Path=/"), "cookie was: {set_cookie}");
    assert!(!set_cookie.contains("Path=/subpath"), "cookie was: {set_cookie}");

    // 2. Loopback Origin is rewritten to upstream origin and loopback Referer is stripped
    let cookie_pair = extract_cookie_pair(&set_cookie);
    let echo: Value = client
        .get(format!("{}/api/echo-headers", bridge.base_url))
        .header(header::ORIGIN, &bridge.base_url)
        .header(header::REFERER, format!("{}/chat/1", bridge.base_url))
        .header(header::COOKIE, &cookie_pair)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(echo["origin"], format!("http://{backend_addr}"));
    assert_eq!(echo["referer"], "");
    assert_eq!(echo["cookie"], "risu-session=subtok");

    // 3. Backend 302 Location targeting the subpath is rewritten to relative bridge path
    let redir_resp = client
        .get(format!("{}/api/redirect", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(redir_resp.status(), StatusCode::FOUND);
    assert_eq!(
        redir_resp.headers().get(header::LOCATION).unwrap(),
        "/api/done?ok=1"
    );
}

#[tokio::test]
async fn reset_preserves_saved_config_when_default_backend_port_is_occupied() {
    let saved_backend = "http://127.0.0.1:16105".to_string();
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let blocker = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let occupied_default_port = blocker.local_addr().unwrap().port();
    persist_backend_port(config_dir.path(), DEFAULT_BACKEND_URL, occupied_default_port).unwrap();
    save_config(config_dir.path(), &saved_backend).unwrap();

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

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let reset_resp = client
        .post(format!("{}/__desktop/api/reset", bridge.base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, &bridge.base_url)
        .send()
        .await
        .unwrap();
    assert_eq!(reset_resp.status(), StatusCode::CONFLICT);

    let saved = load_saved_config(config_dir.path()).unwrap();
    assert_eq!(saved.backend_url.as_deref(), Some(saved_backend.as_str()));
    assert_eq!(bridge.active_backend_url(), saved_backend);
    drop(blocker);
}

#[tokio::test]
async fn negotiates_only_upstream_selected_websocket_subprotocol() {
    let ws_router = Router::new().route(
        "/proxy-stream-jobs/{id}/ws",
        get(|ws: WebSocketUpgrade| async move {
            ws.protocols(["proto-b"]).on_upgrade(|mut socket| async move {
                let _ = socket.send(Message::Text("ok".into())).await;
            })
        }),
    );
    let backend_addr = spawn_mock_server(ws_router).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{backend_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let ws_url = format!(
        "ws://127.0.0.1:{}/proxy-stream-jobs/job-subproto/ws",
        bridge.addr.port()
    );
    let mut req = ws_url.into_client_request().unwrap();
    req.headers_mut()
        .insert("sec-websocket-protocol", "proto-a, proto-b".parse().unwrap());

    let (mut stream, resp) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(
        resp.headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok()),
        Some("proto-b")
    );
    let msg = stream.next().await.unwrap().unwrap();
    assert_eq!(msg.to_text().unwrap(), "ok");
}

#[tokio::test]
async fn rejects_missing_or_mismatched_host_header_on_bridge() {
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some("http://127.0.0.1:16106".to_string()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    for raw_req in [
        "GET /__desktop/api/status HTTP/1.1\r\nConnection: close\r\n\r\n".to_string(),
        "GET /__desktop/api/status HTTP/1.1\r\nHost: 127.0.0.1:9999\r\nConnection: close\r\n\r\n"
            .to_string(),
    ] {
        let mut sock = TcpStream::connect(bridge.addr).await.unwrap();
        sock.write_all(raw_req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        sock.read_to_end(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf);
        assert!(
            resp.starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 for bad Host, got: {resp}"
        );
    }
}
