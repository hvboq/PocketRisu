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
    let msg = format!(
        "jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.abcDEF123456 Bearer supersecret12345 sk-ant-abcdefghijklmnopqrst AIzaSyD123456789012345678901234567890123 ya29.a0AfH6SMBx1234567890abcd https://api.example.com?key=secret999"
    );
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

async fn read_ws_text_messages(
    addr: SocketAddr,
    path_and_query: &str,
) -> (u16, Vec<Value>) {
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
        return (status, Vec::new());
    }

    let mut frame_buf = raw[header_end..].to_vec();
    let mut events = Vec::new();
    let mut pos = 0usize;

    loop {
        while frame_buf.len() - pos < 2 {
            let mut tmp = [0u8; 2048];
            let n = stream.read(&mut tmp).await.unwrap();
            if n == 0 {
                return (status, events);
            }
            frame_buf.extend_from_slice(&tmp[..n]);
        }
        let b0 = frame_buf[pos];
        let b1 = frame_buf[pos + 1];
        let opcode = b0 & 0x0f;
        let len7 = (b1 & 0x7f) as usize;
        let mut cursor = pos + 2;
        let payload_len = if len7 < 126 {
            len7
        } else if len7 == 126 {
            while frame_buf.len() - cursor < 2 {
                let mut tmp = [0u8; 2048];
                let n = stream.read(&mut tmp).await.unwrap();
                frame_buf.extend_from_slice(&tmp[..n]);
            }
            let l = u16::from_be_bytes([frame_buf[cursor], frame_buf[cursor + 1]]) as usize;
            cursor += 2;
            l
        } else {
            while frame_buf.len() - cursor < 8 {
                let mut tmp = [0u8; 2048];
                let n = stream.read(&mut tmp).await.unwrap();
                frame_buf.extend_from_slice(&tmp[..n]);
            }
            let l = u64::from_be_bytes(frame_buf[cursor..cursor + 8].try_into().unwrap()) as usize;
            cursor += 8;
            l
        };
        while frame_buf.len() - cursor < payload_len {
            let mut tmp = [0u8; 4096];
            let n = stream.read(&mut tmp).await.unwrap();
            frame_buf.extend_from_slice(&tmp[..n]);
        }
        let payload = &frame_buf[cursor..cursor + payload_len];
        pos = cursor + payload_len;

        if opcode == 0x8 {
            break;
        }
        if opcode == 0x1 {
            if let Ok(v) = serde_json::from_slice::<Value>(payload) {
                let is_done = v.get("type").and_then(|t| t.as_str()) == Some("done");
                events.push(v);
                if is_done {
                    break;
                }
            }
        }
    }
    (status, events)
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
