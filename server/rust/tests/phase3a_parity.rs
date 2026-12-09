use std::fs;
use std::io::{Cursor, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::http::header;
use axum::routing::post as axum_post;
use axum::{body::Body, Router};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use futures_util::stream;
use pocketrisu_server::risu_save::encode_risu_save_legacy;
use pocketrisu_server::{build_router, AppState};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

static P3A_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = P3A_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("pr-phase3a-{label}-{pid}-{id}"));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

async fn spawn_test_server(cwd: &Path) -> (String, SocketAddr, Arc<AppState>, tokio::task::JoinHandle<()>) {
    let state = AppState::init(cwd.to_path_buf(), None, 0).expect("init AppState");
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let app = build_router(Arc::clone(&state));
    let handle = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    (format!("http://{addr}"), addr, state, handle)
}

async fn auth_session(client: &reqwest::Client, base: &str) -> (String, String, String) {
    let r = client
        .post(format!("{base}/api/set_password"))
        .json(&json!({ "password": "test-pw" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    let r = client
        .post(format!("{base}/api/login"))
        .json(&json!({ "password": "test-pw" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let token = r.json::<Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    let id = P3A_COUNTER.fetch_add(1, Ordering::Relaxed);
    let sid = format!("p3a-session-{id}");
    let sres = client
        .post(format!("{base}/api/session"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(sres.status(), 200);
    let cookie = sres
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    (token, sid, cookie)
}

#[tokio::test]
async fn phase3a_logs_and_request_logs_e2e() {
    let dir = TempDir::new("logs");
    let (base, _addr, state, _srv) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();
    let (token, sid, _) = auth_session(&client, &base).await;

    // Masking of sensitive patterns in /api/logs
    let pem = "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG\n-----END PRIVATE KEY-----";
    let msg = "jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.abcDEF123456 Bearer supersecret12345 sk-ant-abcdefghijklmnopqrst AIzaSyD123456789012345678901234567890123 ya29.a0AfH6SMBx1234567890abcd https://api.example.com?key=secret999";
    let desc = json!({
        "authorization": "Bearer xyz",
        "x-api-key": "top-secret",
        "cookie": "sid=abc",
        "private_key": pem
    })
    .to_string();

    let post_res = client
        .post(format!("{base}/api/logs"))
        .header("risu-auth", &token)
        .json(&json!([
            { "level": "error", "source": "app", "message": msg, "description": desc, "timestamp": 1000 },
            { "level": "info", "source": "console", "message": "bg log", "timestamp": 2000 }
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(post_res.status(), 200);
    assert_eq!(post_res.json::<Value>().await.unwrap()["written"], 2);

    // > 1000 entries -> 413
    let too_many: Vec<Value> = (0..1001).map(|i| json!({ "message": format!("m{i}") })).collect();
    let over_res = client
        .post(format!("{base}/api/logs"))
        .header("risu-auth", &token)
        .json(&too_many)
        .send()
        .await
        .unwrap();
    assert_eq!(over_res.status(), 413);

    // Query with exclude_background & exclude_levels
    let q_res = client
        .get(format!(
            "{base}/api/logs?exclude_background=1&exclude_levels=info"
        ))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(q_res["total"], 1);
    let row = &q_res["content"][0];
    let saved_msg = row["message"].as_str().unwrap();
    assert!(saved_msg.contains("[REDACTED_JWT]"));
    assert!(saved_msg.contains("Bearer [REDACTED_TOKEN]"));
    assert!(saved_msg.contains("[REDACTED_API_KEY]"));
    assert!(saved_msg.contains("[REDACTED_TOKEN]"));
    assert!(!saved_msg.contains("secret999"));
    assert!(!saved_msg.contains("sk-ant-"));
    let saved_desc = row["description"].as_str().unwrap();
    assert!(!saved_desc.contains("top-secret"));
    assert!(!saved_desc.contains("sid=abc"));
    assert!(!saved_desc.contains("PRIVATE KEY"));

    // Pagination via before_id & since
    let all_logs = client
        .get(format!("{base}/api/logs?since=1500"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(all_logs["total"], 1);
    assert_eq!(all_logs["content"][0]["source"], "console");
    let max_id = all_logs["content"][0]["id"].as_i64().unwrap();
    let page2 = client
        .get(format!("{base}/api/logs?before_id={max_id}"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(page2["total"], 2);
    assert_eq!(page2["content"].as_array().unwrap().len(), 1);

    // DELETE with stale session id fails 423, with active session succeeds
    let bad_del = client
        .delete(format!("{base}/api/logs"))
        .header("risu-auth", &token)
        .header("x-session-id", "stale-session")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_del.status(), 423);
    let ok_del = client
        .delete(format!("{base}/api/logs"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(ok_del.status(), 200);

    // Request logs + usage
    let rpost = client
        .post(format!("{base}/api/request-logs"))
        .header("risu-auth", &token)
        .json(&json!([
            {
                "timestamp": 1_700_000_000_000i64,
                "category": "llm",
                "source": "main",
                "model": "gpt-4o",
                "provider": "openai",
                "url": "https://generativelanguage.googleapis.com/v1?key=secret-gem",
                "method": "POST",
                "status": 200,
                "success": true,
                "durationMs": 120,
                "inputTokens": 100,
                "outputTokens": 50,
                "requestHeaders": "{\"authorization\":\"Bearer tok-secret-12345\"}",
                "requestBody": "hello",
                "responseBody": "world"
            },
            {
                "timestamp": 1_700_000_010_000i64,
                "category": "tts",
                "source": "tts",
                "url": "https://tts.example.com/speak",
                "status": 500,
                "success": false,
                "durationMs": 40
            }
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(rpost.json::<Value>().await.unwrap()["written"], 2);

    // List omits bodies by default
    let list = client
        .get(format!("{base}/api/request-logs?bodies=0"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(list["total"], 2);
    assert!(list["content"][0].get("requestBody").is_none());

    let list_bodies = client
        .get(format!("{base}/api/request-logs?bodies=1&categories=llm"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(list_bodies["total"], 1);
    let llm_entry = &list_bodies["content"][0];
    assert!(!llm_entry["url"].as_str().unwrap().contains("secret-gem"));
    assert_eq!(llm_entry["requestBody"], "hello");
    let llm_id = llm_entry["id"].as_i64().unwrap();

    let by_id = client
        .get(format!("{base}/api/request-logs/{llm_id}"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(by_id.status(), 200);
    assert_eq!(
        by_id.json::<Value>().await.unwrap()["content"]["responseBody"],
        "world"
    );
    assert_eq!(
        client
            .get(format!("{base}/api/request-logs/999999"))
            .header("risu-auth", &token)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );

    let usage = client
        .get(format!("{base}/api/request-logs/usage"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(usage["total"]["requests"], 1);
    assert_eq!(usage["total"]["inputTokens"], 100);
    assert_eq!(usage["total"]["outputTokens"], 50);

    let stats = client
        .get(format!("{base}/api/request-logs/stats"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(stats["requestCount"], 2);
    assert_eq!(stats["usageCount"], 1);

    // Clear requests only, usage remains
    assert_eq!(
        client
            .delete(format!("{base}/api/request-logs"))
            .header("risu-auth", &token)
            .header("x-session-id", &sid)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let usage_after = client
        .get(format!("{base}/api/request-logs/usage"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(usage_after["total"]["requests"], 1);

    assert_eq!(
        client
            .delete(format!("{base}/api/request-logs?usage=1"))
            .header("risu-auth", &token)
            .header("x-session-id", &sid)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let usage_wiped = client
        .get(format!("{base}/api/request-logs/usage"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(usage_wiped["total"]["requests"], 0);

    state.shutdown_flush().await;
}

async fn connect_ws(addr: SocketAddr, path_and_query: &str) -> (u16, Option<WsTestStream>) {
    let mut stream = TcpStream::connect(addr).await.expect("connect ws tcp");
    let req = format!(
        "GET {path_and_query} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.unwrap();

    let mut raw = Vec::new();
    let header_end;
    loop {
        let mut buf = [0u8; 2048];
        let n = stream.read(&mut buf).await.unwrap();
        assert!(n > 0, "EOF before HTTP upgrade headers");
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let hdr_str = String::from_utf8_lossy(&raw[..header_end]);
    let status: u16 = hdr_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if status != 101 {
        return (status, None);
    }
    (
        status,
        Some(WsTestStream {
            stream,
            frame_buf: raw[header_end..].to_vec(),
            pos: 0,
        }),
    )
}

struct WsTestStream {
    stream: TcpStream,
    frame_buf: Vec<u8>,
    pos: usize,
}

impl WsTestStream {
    async fn next_text_json(&mut self) -> Option<Value> {
        loop {
            while self.frame_buf.len() - self.pos < 2 {
                let mut tmp = [0u8; 2048];
                let n = self.stream.read(&mut tmp).await.unwrap();
                if n == 0 {
                    return None;
                }
                self.frame_buf.extend_from_slice(&tmp[..n]);
            }
            let b0 = self.frame_buf[self.pos];
            let b1 = self.frame_buf[self.pos + 1];
            let opcode = b0 & 0x0f;
            let len7 = (b1 & 0x7f) as usize;
            let mut cursor = self.pos + 2;
            let payload_len = if len7 < 126 {
                len7
            } else if len7 == 126 {
                while self.frame_buf.len() - cursor < 2 {
                    let mut tmp = [0u8; 2048];
                    let n = self.stream.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        return None;
                    }
                    self.frame_buf.extend_from_slice(&tmp[..n]);
                }
                let l = u16::from_be_bytes([self.frame_buf[cursor], self.frame_buf[cursor + 1]]) as usize;
                cursor += 2;
                l
            } else {
                while self.frame_buf.len() - cursor < 8 {
                    let mut tmp = [0u8; 2048];
                    let n = self.stream.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        return None;
                    }
                    self.frame_buf.extend_from_slice(&tmp[..n]);
                }
                let l = u64::from_be_bytes(self.frame_buf[cursor..cursor + 8].try_into().unwrap()) as usize;
                cursor += 8;
                l
            };
            while self.frame_buf.len() - cursor < payload_len {
                let mut tmp = [0u8; 4096];
                let n = self.stream.read(&mut tmp).await.unwrap();
                if n == 0 {
                    return None;
                }
                self.frame_buf.extend_from_slice(&tmp[..n]);
            }
            let payload = &self.frame_buf[cursor..cursor + payload_len];
            self.pos = cursor + payload_len;

            if opcode == 0x8 {
                return None;
            }
            if opcode == 0x1 {
                if let Ok(v) = serde_json::from_slice::<Value>(payload) {
                    return Some(v);
                }
            }
        }
    }
}

async fn read_ws_text_messages(
    addr: SocketAddr,
    path_and_query: &str,
) -> (u16, Vec<Value>) {
    let (status, Some(mut ws)) = connect_ws(addr, path_and_query).await else {
        return (401, Vec::new());
    };
    let mut events = Vec::new();
    while let Some(v) = ws.next_text_json().await {
        let is_done = v.get("type").and_then(|t| t.as_str()) == Some("done");
        events.push(v);
        if is_done {
            break;
        }
    }
    (status, events)
}

#[tokio::test]
async fn phase3a_proxy_json_compressed_to_eof_e2e() {
    let dir = TempDir::new("proxy-json-eof");
    let (base, _addr, state, _srv) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::builder().no_gzip().build().unwrap();
    let (token, _, _) = auth_session(&client, &base).await;

    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let upstream_task = tokio::spawn(async move {
        let app = Router::new().route(
            "/suggestions",
            axum_post(|| async { axum::Json(json!({ "suggestion": "Local proxy response" })) }),
        );
        axum::serve(upstream, app).await.unwrap();
    });

    let response = client
        .post(format!("{base}/proxy2"))
        .header("risu-auth", &token)
        .header("risu-url", format!("http://{upstream_addr}/suggestions"))
        .header(header::ACCEPT_ENCODING, "gzip")
        .json(&json!({ "prompt": "Local proxy request" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");

    let compressed = response.bytes().await.expect("read the complete proxy response");
    let decoded = flate2::read::GzDecoder::new(compressed.as_ref());
    let body: Value = serde_json::from_reader(decoded).expect("decode the entire gzip body");
    assert_eq!(body, json!({ "suggestion": "Local proxy response" }));

    upstream_task.abort();
    state.shutdown_flush().await;
}

#[tokio::test]
async fn phase3a_proxy_stream_jobs_and_ws_e2e() {
    let dir = TempDir::new("proxystream");
    let (base, addr, state, _srv) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();
    let (token, _, _) = auth_session(&client, &base).await;

    // Mock local upstream HTTP streaming target
    let mock_app = Router::new().route(
        "/stream",
        axum_post(|| async {
            let s = stream::iter(vec![
                Ok::<_, std::convert::Infallible>(axum::body::Bytes::from_static(b"chunk-1-")),
                Ok(axum::body::Bytes::from_static(b"chunk-2")),
            ]);
            (
                axum::http::StatusCode::OK,
                [
                    ("content-type", "text/plain"),
                    ("content-security-policy", "should-strip"),
                ],
                Body::from_stream(s),
            )
        }),
    );
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_app).await;
    });

    // Reject public non-local URL
    let bad_url = client
        .post(format!("{base}/proxy-stream-jobs"))
        .header("risu-auth", &token)
        .json(&json!({ "url": "https://example.com/v1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_url.status(), 400);

    // Start valid local stream job
    let job_res = client
        .post(format!("{base}/proxy-stream-jobs"))
        .header("risu-auth", &token)
        .json(&json!({
            "url": format!("http://{mock_addr}/stream"),
            "method": "POST",
            "bodyBase64": STANDARD.encode(b"req-body"),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(job_res.status(), 200);
    let job_id = job_res.json::<Value>().await.unwrap()["jobId"]
        .as_str()
        .unwrap()
        .to_string();

    // Missing auth on WS returns 401
    let (unauth_status, _) =
        read_ws_text_messages(addr, &format!("/proxy-stream-jobs/{job_id}/ws")).await;
    assert_eq!(unauth_status, 401);

    // Authorized WS receives job_accepted + upstream_headers + chunks + done
    let (ws_status, events) = read_ws_text_messages(
        addr,
        &format!("/proxy-stream-jobs/{job_id}/ws?risu-auth={token}"),
    )
    .await;
    assert_eq!(ws_status, 101);
    assert_eq!(events[0]["type"], "job_accepted");
    let hdr_evt = events
        .iter()
        .find(|e| e["type"] == "upstream_headers")
        .unwrap();
    assert_eq!(hdr_evt["status"], 200);
    assert!(hdr_evt["headers"].get("content-security-policy").is_none());
    let mut assembled = Vec::new();
    for evt in &events {
        if evt["type"] == "chunk" {
            assembled.extend_from_slice(
                &STANDARD
                    .decode(evt["dataBase64"].as_str().unwrap())
                    .unwrap(),
            );
        }
    }
    assert_eq!(assembled, b"chunk-1-chunk-2");
    assert_eq!(events.last().unwrap()["type"], "done");

    // DELETE unknown/finished job succeeds idempotently
    let del = client
        .delete(format!("{base}/proxy-stream-jobs/{job_id}"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 200);

    state.shutdown_flush().await;
}

#[tokio::test]
async fn phase3a_save_folder_migrate_and_inlays_compress_e2e() {
    let dir = TempDir::new("savefolder");
    let (base, _addr, state, _srv) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();
    let (token, sid, cookie) = auth_session(&client, &base).await;

    // Put a hex DB in dir/old-save for scan + execute + cleanup
    let db_blob = encode_risu_save_legacy(
        &json!({ "apiType": "openai", "characters": [{ "chaId": "c1", "name": "Mig", "chats": [] }] }),
        false,
    )
    .unwrap();
    let db_hex = hex::encode("database/database.bin");
    let reserved_hex = hex::encode("config/evil");
    let src_dir = dir.path().join("old-save");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join(&db_hex), &db_blob).unwrap();

    let scan = client
        .post(format!("{base}/api/migrate/save-folder/scan"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .json(&json!({ "path": src_dir.to_string_lossy() }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(scan["count"], 1);
    assert_eq!(scan["hasDatabase"], true);

    // Put a hex file in save/ to test cleanup scan & execute after upload
    fs::write(dir.path().join("save").join(&db_hex), &db_blob).unwrap();

    // Build zip with database.bin + reserved config/evil
    let mut zip_cursor = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut zip_cursor);
        let opts = SimpleFileOptions::default();
        zw.start_file(&db_hex, opts).unwrap();
        zw.write_all(&db_blob).unwrap();
        zw.start_file(&reserved_hex, opts).unwrap();
        zw.write_all(b"should-ignore").unwrap();
        zw.finish().unwrap();
    }
    let up = client
        .post(format!("{base}/api/migrate/save-folder/upload"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .header("content-type", "application/zip")
        .body(zip_cursor.into_inner())
        .send()
        .await
        .unwrap();
    assert_eq!(up.status(), 200);
    assert_eq!(up.json::<Value>().await.unwrap()["imported"], 1);

    // Re-register session (upload revoked sessions)
    let id = P3A_COUNTER.fetch_add(1, Ordering::Relaxed);
    let sid = format!("p3a-session-{id}");
    assert_eq!(
        client
            .post(format!("{base}/api/session"))
            .header("risu-auth", &token)
            .header("x-session-id", &sid)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    let cscan = client
        .post(format!("{base}/api/migrate/save-folder/cleanup/scan"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(cscan["count"], 1);

    let cexec = client
        .post(format!("{base}/api/migrate/save-folder/cleanup/execute"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(cexec["removed"], 1);

    // Create a large uncompressed BMP image (64x64) as an inlay -> /api/inlays/compress shrinks it to WebP
    let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(64, 64, |x, y| {
        image::Rgb([(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8])
    }));
    let mut bmp_bytes = Cursor::new(Vec::new());
    img.write_to(&mut bmp_bytes, image::ImageFormat::Bmp).unwrap();
    let bmp_payload = json!({
        "data": format!("data:image/bmp;base64,{}", STANDARD.encode(bmp_bytes.into_inner())),
        "ext": "bmp",
        "type": "image",
        "name": "sample"
    });
    assert_eq!(
        client
            .post(format!("{base}/api/write"))
            .header("risu-auth", &token)
            .header("x-session-id", &sid)
            .header("content-type", "application/octet-stream")
            .header("file-path", hex::encode("inlay/bmp-1"))
            .body(bmp_payload.to_string().into_bytes())
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    let comp_res = client
        .post(format!("{base}/api/inlays/compress"))
        .header(header::COOKIE, &cookie)
        .header("x-session-id", &sid)
        .json(&json!({ "quality": 85 }))
        .send()
        .await
        .unwrap();
    assert_eq!(comp_res.status(), 200);
    let sse = comp_res.text().await.unwrap();
    assert!(sse.contains("\"type\":\"done\""));
    assert!(sse.contains("\"compressed\":1"));

    // Thumbnail fetch returns WebP
    let thumb_res = client
        .get(format!("{base}/api/asset/{}", hex::encode("inlay_thumb/bmp-1")))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(thumb_res.status(), 200);
    assert_eq!(
        thumb_res.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/webp"
    );
    state.shutdown_flush().await;
}

#[tokio::test]
async fn translation_cache_kv_etag_and_conditional_writes_parity() {
    let dir = TempDir::new("kv-cas");
    let (base, _addr, state, _srv) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();
    let (token, sid, _) = auth_session(&client, &base).await;

    let cache_hex = hex::encode("cache/llm-translate/conditional-write.json");
    let other_hex = hex::encode("cache/other/plain.json");

    let empty = client
        .get(format!("{base}/api/read"))
        .header("risu-auth", &token)
        .header("file-path", &cache_hex)
        .send()
        .await
        .unwrap();
    assert_eq!(empty.status(), 200);
    assert_eq!(empty.headers().get("x-kv-etag").unwrap(), "missing");
    assert!(!empty.headers().contains_key("x-db-etag"));
    assert!(empty.bytes().await.unwrap().is_empty());

    // Non-translation generic keys do not emit x-kv-etag
    let other_write = client
        .post(format!("{base}/api/write"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .header("file-path", &other_hex)
        .header("content-type", "application/octet-stream")
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(other_write.status(), 200);
    let other_read = client
        .get(format!("{base}/api/read"))
        .header("risu-auth", &token)
        .header("file-path", &other_hex)
        .send()
        .await
        .unwrap();
    assert_eq!(other_read.status(), 200);
    assert!(!other_read.headers().contains_key("x-kv-etag"));
    assert!(!other_read.headers().contains_key("x-db-etag"));

    let create_res = client
        .post(format!("{base}/api/write"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .header("file-path", &cache_hex)
        .header("content-type", "application/octet-stream")
        .header("x-if-match", "missing")
        .body("original")
        .send()
        .await
        .unwrap();
    assert_eq!(create_res.status(), 200);

    let orig_res = client
        .get(format!("{base}/api/read"))
        .header("risu-auth", &token)
        .header("file-path", &cache_hex)
        .send()
        .await
        .unwrap();
    assert_eq!(orig_res.status(), 200);
    assert!(!orig_res.headers().contains_key("x-db-etag"));
    let version = orig_res
        .headers()
        .get("x-kv-etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(version.len(), 32);
    assert!(version.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    assert_eq!(orig_res.text().await.unwrap(), "original");

    // Unconditional manual edit succeeds and bumps ETag
    let manual_res = client
        .post(format!("{base}/api/write"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .header("file-path", &cache_hex)
        .header("content-type", "application/octet-stream")
        .body("manual edit")
        .send()
        .await
        .unwrap();
    assert_eq!(manual_res.status(), 200);

    // Stale conditional write fails with 409 KV_ETAG_MISMATCH without overwriting manual edit
    let stale_res = client
        .post(format!("{base}/api/write"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .header("file-path", &cache_hex)
        .header("content-type", "application/octet-stream")
        .header("x-if-match", &version)
        .body("late translation")
        .send()
        .await
        .unwrap();
    assert_eq!(stale_res.status(), 409);
    let stale_json = stale_res.json::<Value>().await.unwrap();
    assert_eq!(stale_json["code"], "KV_ETAG_MISMATCH");

    let edited_res = client
        .get(format!("{base}/api/read"))
        .header("risu-auth", &token)
        .header("file-path", &cache_hex)
        .send()
        .await
        .unwrap();
    assert_eq!(edited_res.status(), 200);
    let edited_version = edited_res
        .headers()
        .get("x-kv-etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(edited_res.text().await.unwrap(), "manual edit");

    // Concurrent CAS writes race atomically: one 200, one 409
    let write_cas = |body: &'static str, expected: &str| {
        client
            .post(format!("{base}/api/write"))
            .header("risu-auth", &token)
            .header("x-session-id", &sid)
            .header("file-path", &cache_hex)
            .header("content-type", "application/octet-stream")
            .header("x-if-match", expected)
            .body(body)
            .send()
    };
    let (r1, r2) = tokio::join!(
        write_cas("first", &edited_version),
        write_cas("second", &edited_version),
    );
    let r1 = r1.unwrap();
    let r2 = r2.unwrap();
    let mut statuses = vec![r1.status().as_u16(), r2.status().as_u16()];
    statuses.sort_unstable();
    assert_eq!(statuses, vec![200, 409]);
    let expected_winner = if r1.status() == 200 { "first" } else { "second" };

    let winner_res = client
        .get(format!("{base}/api/read"))
        .header("risu-auth", &token)
        .header("file-path", &cache_hex)
        .send()
        .await
        .unwrap();
    let winner_version = winner_res
        .headers()
        .get("x-kv-etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(winner_res.text().await.unwrap(), expected_winner);

    // Deleting the entry prevents stale pre-delete ETag writes from resurrecting it
    let remove_res = client
        .get(format!("{base}/api/remove"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .header("file-path", &cache_hex)
        .send()
        .await
        .unwrap();
    assert_eq!(remove_res.status(), 200);

    let resurrect = client
        .post(format!("{base}/api/write"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .header("file-path", &cache_hex)
        .header("content-type", "application/octet-stream")
        .header("x-if-match", &winner_version)
        .body("resurrected")
        .send()
        .await
        .unwrap();
    assert_eq!(resurrect.status(), 409);
    let resurrect_json = resurrect.json::<Value>().await.unwrap();
    assert_eq!(resurrect_json["code"], "KV_ETAG_MISMATCH");
    assert_eq!(resurrect_json["currentEtag"], "missing");

    let after_remove = client
        .get(format!("{base}/api/read"))
        .header("risu-auth", &token)
        .header("file-path", &cache_hex)
        .send()
        .await
        .unwrap();
    assert_eq!(after_remove.status(), 200);
    assert_eq!(after_remove.headers().get("x-kv-etag").unwrap(), "missing");
    assert!(after_remove.bytes().await.unwrap().is_empty());

    state.shutdown_flush().await;
}

#[tokio::test]
async fn inlays_create_and_remove_with_draft_check_parity() {
    let dir = TempDir::new("inlays-draft");
    let (base, _addr, state, _srv) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();
    let (token, sid, _) = auth_session(&client, &base).await;

    let inlay_payload = json!({
        "data": format!("data:image/png;base64,{}", STANDARD.encode(b"\x89PNG\r\n\x1a\nfake-png")),
        "ext": "png",
        "type": "image",
        "name": "sample"
    })
    .to_string()
    .into_bytes();

    let create1 = client
        .post(format!("{base}/api/inlays/create"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .header("content-type", "application/octet-stream")
        .header("file-path", hex::encode("inlay/test-inlay-1"))
        .body(inlay_payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(create1.status(), 200);

    let duplicate = client
        .post(format!("{base}/api/inlays/create"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .header("content-type", "application/octet-stream")
        .header("file-path", hex::encode("inlay/test-inlay-1"))
        .body(inlay_payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate.status(), 412);

    let bad_id = client
        .post(format!("{base}/api/inlays/create"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .header("content-type", "application/octet-stream")
        .header("file-path", hex::encode("inlay/../bad"))
        .body(inlay_payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(bad_id.status(), 400);

    let write2 = client
        .post(format!("{base}/api/write"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .header("content-type", "application/octet-stream")
        .header("file-path", hex::encode("inlay/test-inlay-2"))
        .body(inlay_payload)
        .send()
        .await
        .unwrap();
    assert_eq!(write2.status(), 200);

    let draft_write = client
        .post(format!("{base}/api/write"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .header("content-type", "application/octet-stream")
        .header("file-path", hex::encode("drafts/chat-1.json"))
        .body(json!({ "text": "draft", "files": ["test-inlay-1"] }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(draft_write.status(), 200);

    let remove_res = client
        .post(format!("{base}/api/inlays/remove-with-draft-check"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .json(&json!({ "ids": ["test-inlay-1", "test-inlay-2"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(remove_res.status(), 200);
    let body = remove_res.json::<Value>().await.unwrap();
    assert_eq!(body["removed"], json!(["test-inlay-2"]));
    assert_eq!(body["referenced"], json!(["test-inlay-1"]));

    let kept = client
        .get(format!("{base}/api/read"))
        .header("risu-auth", &token)
        .header("file-path", hex::encode("inlay/test-inlay-1"))
        .send()
        .await
        .unwrap();
    assert_eq!(kept.status(), 200);
    assert!(!kept.bytes().await.unwrap().is_empty());

    let deleted = client
        .get(format!("{base}/api/read"))
        .header("risu-auth", &token)
        .header("file-path", hex::encode("inlay/test-inlay-2"))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200);
    assert!(deleted.bytes().await.unwrap().is_empty());

    state.shutdown_flush().await;
}

#[tokio::test]
async fn delete_proxy_stream_job_closes_stalled_upstream_socket() {
    let dir = TempDir::new("proxystream-cancel");
    let (base, addr, state, _srv) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();
    let (token, _, _) = auth_session(&client, &base).await;

    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let (closed_tx, mut closed_rx) = tokio::sync::oneshot::channel::<()>();
    let upstream_task = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let mut req_buf = Vec::new();
        loop {
            let mut tmp = [0u8; 1024];
            let n = socket.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            req_buf.extend_from_slice(&tmp[..n]);
            if req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\ndata: first\n\n",
            )
            .await
            .unwrap();
        socket.flush().await.unwrap();

        let mut drain = [0u8; 256];
        loop {
            match socket.read(&mut drain).await {
                Ok(0) | Err(_) => {
                    let _ = closed_tx.send(());
                    break;
                }
                Ok(_) => {}
            }
        }
    });

    let job_res = client
        .post(format!("{base}/proxy-stream-jobs"))
        .header("risu-auth", &token)
        .json(&json!({
            "url": format!("http://{upstream_addr}/stalled-stream"),
            "method": "GET",
            "timeoutMs": 15_000,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(job_res.status(), 200);
    let job_id = job_res.json::<Value>().await.unwrap()["jobId"]
        .as_str()
        .unwrap()
        .to_string();

    let (ws_status, Some(mut ws)) = connect_ws(
        addr,
        &format!("/proxy-stream-jobs/{job_id}/ws?risu-auth={token}"),
    )
    .await
    else {
        panic!("expected WebSocket 101 upgrade");
    };
    assert_eq!(ws_status, 101);

    let wait_headers = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Some(evt) = ws.next_text_json().await {
            if evt.get("type").and_then(|v| v.as_str()) == Some("upstream_headers") {
                return evt;
            }
        }
        panic!("WebSocket ended before upstream_headers");
    })
    .await
    .expect("timed out waiting for upstream_headers");
    assert_eq!(wait_headers["status"], 200);
    assert!(closed_rx.try_recv().is_err());

    let cancelled = client
        .delete(format!("{base}/proxy-stream-jobs/{job_id}"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(cancelled.status(), 200);
    assert_eq!(cancelled.json::<Value>().await.unwrap(), json!({ "success": true }));

    tokio::time::timeout(std::time::Duration::from_secs(2), &mut closed_rx)
        .await
        .expect("stalled upstream socket was not closed within 2s after DELETE")
        .unwrap();

    upstream_task.abort();
    state.shutdown_flush().await;
}
