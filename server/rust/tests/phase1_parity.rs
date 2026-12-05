use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::any;
use axum::Router;
use flate2::write::GzEncoder;
use flate2::Compression;
use pocketrisu_server::chat_fingerprint::{message_fingerprints, prefix_fingerprint};
use pocketrisu_server::chunk_store::cdc_split;
use pocketrisu_server::db::KvDb;
use pocketrisu_server::hash::calculate_hash_hex;
use pocketrisu_server::risu_save::{
    decode_risu_save, decode_risu_save_with_remote, encode_risu_save_legacy, has_remote_blocks,
    normalize_json, RisuSaveType, MAGIC_RISU_SAVE_HEADER,
};
use pocketrisu_server::{build_router, AppState};
use serde_json::{json, Value};
use tokio::net::TcpListener;

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("pr-phase1-{label}-{pid}-{id}"));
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

async fn spawn_test_server(cwd: &Path) -> (String, Arc<AppState>, tokio::task::JoinHandle<()>) {
    let state = AppState::init(cwd.to_path_buf(), None, 0).expect("init AppState");
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let app = build_router(Arc::clone(&state));
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await;
    });
    (format!("http://{addr}"), state, handle)
}

#[test]
fn node_hash_and_fingerprint_and_cdc_oracle_parity() {
    let sample = json!({
        "characters": [{
            "chaId": "char-1",
            "name": "테스트😀",
            "score": 1.25,
            "negZero": -0.0,
            "bigNum": 1e25,
            "bigInt": 9007199254740991i64,
            "negInt": -2147483648i64,
            "overInt": 2147483648i64,
            "flags": [true, false, null],
            "chats": [{
                "id": "c1",
                "name": "채팅1",
                "_stub": true,
                "message": [
                    { "role": "user", "data": "안녕😀", "swipes": null },
                    { "role": "char", "data": "반가워!", "id": "m2" }
                ]
            }]
        }],
        "apiType": "openai",
        "z~1/a": 42
    });
    let norm = normalize_json(&sample);
    assert_eq!(calculate_hash_hex(&norm), "ce81bf92");
    assert_eq!(
        calculate_hash_hex(&norm["characters"][0]),
        "c2bd415a"
    );
    assert_eq!(calculate_hash_hex(&json!("Hello 한국어 😀")), "9bc6c878");
    assert_eq!(calculate_hash_hex(&json!(1.2345678901234567)), "326c0509");
    assert_eq!(calculate_hash_hex(&json!(1e-7)), "5228e952");
    assert_eq!(calculate_hash_hex(&json!(1e21)), "b6a7b578");
    assert_eq!(calculate_hash_hex(&json!(9007199254740991i64)), "acb18d2e");
    assert_eq!(calculate_hash_hex(&json!({})), "11");

    let msgs = sample["characters"][0]["chats"][0]["message"]
        .as_array()
        .unwrap();
    let fps = message_fingerprints(msgs);
    assert_eq!(fps, vec!["fda65b64601862ee", "30aca1d5c007e9f8"]);
    assert_eq!(prefix_fingerprint(&fps, 2), "0965ed0242165181");

    // Simple pattern CDC split (hits forced 65536 max size)
    let mut buf1 = vec![0u8; 100_000];
    for (i, b) in buf1.iter_mut().enumerate() {
        *b = ((i * 131 + 17) & 0xff) as u8;
    }
    let chunks1 = cdc_split(&buf1);
    assert_eq!(chunks1.len(), 2);
    assert_eq!(chunks1[0].data.len(), 65536);
    assert_eq!(
        chunks1[0].hash,
        "d8f32a3b4c195f65444e342b0c61bdaf114802e84ab7821a1f88e3f66ea15100"
    );
    assert_eq!(chunks1[1].data.len(), 34464);
    assert_eq!(
        chunks1[1].hash,
        "9ffe9c3b98f46516bdb4da3c4555736c6eba4cfe84d61c1a1a78ee5a8bd9c8e5"
    );

    // PRNG pattern CDC split (hits FastCDC gear cut points)
    let mut buf2 = vec![0u8; 120_000];
    let mut s: u32 = 123456789;
    for b in buf2.iter_mut() {
        s = s.wrapping_mul(1664525).wrapping_add(1013904223);
        *b = (s >> 24) as u8;
    }
    let chunks2 = cdc_split(&buf2);
    assert_eq!(chunks2.len(), 4);
    assert_eq!(
        chunks2
            .iter()
            .map(|c| (c.data.len(), c.hash.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (19402, "3f1c1147c4b74eb69f68f8d1e9304487e4dd2404cae8804264e4ad429345af26"),
            (65536, "d8986d67f296f14db56c3a2bd23344962f716d6a8500b6ab01f6d2f1f6bbe66d"),
            (22238, "425ae4c65794619102c98eae718e921f14c810bcc9fe250ce4345b2263794e19"),
            (12824, "1b13a4e529ae82a14dc024e2862e02ae2bdb7898e957b77780116b1804ea911b"),
        ]
    );
}

#[test]
fn kv_db_chunking_prefix_escape_and_remote_block_decode() {
    let mut db = KvDb::open_in_memory().expect("in-mem db");
    db.set_chunk_threshold(4096);

    let big_payload = vec![b'A'; 100_000];
    db.kv_set("database/database.bin", &big_payload)
        .expect("chunked set");
    assert!(db.is_db_blob_chunked().expect("chunked check"));
    assert_eq!(db.kv_size("database/database.bin").unwrap(), Some(100_000));
    assert_eq!(
        db.kv_get("database/database.bin").unwrap(),
        Some(big_payload.clone())
    );

    // Prefix escape parity for %, _, \
    db.kv_set("p%1/a", b"1").unwrap();
    db.kv_set("p_1/b", b"2").unwrap();
    db.kv_set("px1/c", b"3").unwrap();
    let mut list_pct = db.kv_list(Some("p%1/")).unwrap();
    list_pct.sort();
    assert_eq!(list_pct, vec!["p%1/a"]);

    // GC after deleting blob
    db.kv_del("database/database.bin").unwrap();
    let reclaimed = db.gc_chunks().unwrap();
    assert!(reclaimed >= 1);

    // Encode/decode legacy uncompressed & compressed + RISUSAVE\0 REMOTE block
    let doc = json!({ "characters": [{ "chaId": "c1", "name": "C1" }], "botPresets": [] });
    let raw_enc = encode_risu_save_legacy(&doc, false).unwrap();
    let cmp_enc = encode_risu_save_legacy(&doc, true).unwrap();
    assert_eq!(decode_risu_save(&raw_enc).unwrap()["characters"][0]["chaId"], "c1");
    assert_eq!(decode_risu_save(&cmp_enc).unwrap()["characters"][0]["chaId"], "c1");

    let mut block_buf = Vec::from(MAGIC_RISU_SAVE_HEADER.as_slice());
    let push_block = |out: &mut Vec<u8>, btype: u8, name: &str, body: &str| {
        out.push(btype);
        out.push(0);
        out.push(name.len() as u8);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(body.as_bytes());
    };
    push_block(
        &mut block_buf,
        RisuSaveType::Root as u8,
        "root",
        r#"{"apiType":"openai"}"#,
    );
    push_block(
        &mut block_buf,
        RisuSaveType::Remote as u8,
        "alpha",
        r#"{"v":1,"type":2,"name":"alpha"}"#,
    );
    assert!(has_remote_blocks(&block_buf));
    let mut resolver = |name: &str, _ty: u8| {
        if name == "alpha" {
            Some(br#"{"chaId":"alpha","name":"Alpha","chats":[]}"#.to_vec())
        } else {
            None
        }
    };
    let resolved_db = decode_risu_save_with_remote(&block_buf, Some(&mut resolver)).unwrap();
    assert_eq!(resolved_db["characters"][0]["chaId"], "alpha");
    assert_eq!(resolved_db["apiType"], "openai");
}

#[tokio::test]
async fn phase1_http_routes_end_to_end() {
    let dir = TempDir::new("e2e");
    let (base, state, _srv_handle) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::builder()
        .build()
        .expect("reqwest client");

    // 1. Auth flow & session
    let r = client.get(format!("{base}/api/test_auth")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["status"], "unset");

    let r = client
        .post(format!("{base}/api/set_password"))
        .json(&json!({ "password": "secret-pw" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    let r = client.get(format!("{base}/api/test_auth")).send().await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap()["status"], "incorrect");

    let r = client
        .post(format!("{base}/api/login"))
        .json(&json!({ "password": "secret-pw" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let token = r.json::<Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    let r = client
        .post(format!("{base}/api/token/refresh"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let token = r.json::<Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    let r = client
        .post(format!("{base}/api/crypto"))
        .json(&json!({ "data": "abc" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.text().await.unwrap(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    let r = client
        .post(format!("{base}/api/session"))
        .header("risu-auth", &token)
        .header("x-session-id", "home")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let set_cookie = r
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let cookie_pair = set_cookie.split(';').next().unwrap().to_string();

    // 2. Write & read database.bin + /api/patch + guards + flush
    let db_hex = hex::encode("database/database.bin");
    let full_db = json!({
        "characters": [{
            "chaId": "cha-0",
            "name": "Initial",
            "chats": [{
                "id": "chat-0",
                "name": "Chat 0",
                "lastDate": 1000,
                "folderId": null,
                "note": "",
                "localLore": [],
                "message": [
                    { "role": "user", "data": "msg0" },
                    { "role": "char", "data": "msg1" }
                ]
            }]
        }],
        "botPresets": [{ "id": "p0", "name": "Default" }],
        "pluginCustomStorage": { "legacyKey": "hello-plugin" }
    });
    let full_bin = encode_risu_save_legacy(&full_db, false).unwrap();

    let w_res = client
        .post(format!("{base}/api/write"))
        .header("risu-auth", &token)
        .header("x-session-id", "home")
        .header("file-path", &db_hex)
        .header("content-type", "application/octet-stream")
        .body(full_bin)
        .send()
        .await
        .unwrap();
    assert_eq!(w_res.status(), 200);
    let w_json = w_res.json::<Value>().await.unwrap();
    assert_eq!(w_json["success"], true);
    let etag1 = w_json["etag"].as_str().unwrap().to_string();

    // Verify plugin storage was split into kv
    let ps_idx = client
        .get(format!("{base}/api/plugin-storage/index"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(ps_idx["migrated"], true);
    assert_eq!(ps_idx["entries"][0]["key"], "legacyKey");

    let ps_all = client
        .get(format!("{base}/api/plugin-storage/all"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(ps_all.contains(r#"["legacyKey","\"hello-plugin\""]"#));

    // Read DB -> stripped view + 304 ETag check
    let r_res = client
        .get(format!("{base}/api/read"))
        .header("risu-auth", &token)
        .header("file-path", &db_hex)
        .send()
        .await
        .unwrap();
    assert_eq!(r_res.status(), 200);
    let read_etag = r_res
        .headers()
        .get("x-db-etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(read_etag, etag1);
    let stripped_bytes = r_res.bytes().await.unwrap();
    let stripped_db = normalize_json(&decode_risu_save(&stripped_bytes).unwrap());
    assert_eq!(stripped_db["characters"][0]["chats"][0]["_stub"], true);
    assert!(stripped_db["pluginCustomStorage"].as_object().unwrap().is_empty());

    let r_304 = client
        .get(format!("{base}/api/read"))
        .header("risu-auth", &token)
        .header("file-path", &db_hex)
        .header("if-none-match", &read_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(r_304.status(), 304);

    // /api/patch success + stale hash 409 + chat guard 409 + invalid root 400 + failing patch 500
    let h1 = calculate_hash_hex(&stripped_db);
    let p_res = client
        .post(format!("{base}/api/patch"))
        .header("risu-auth", &token)
        .header("x-session-id", "home")
        .header("file-path", &db_hex)
        .json(&json!({
            "patch": [{ "op": "replace", "path": "/characters/0/name", "value": "Patched" }],
            "expectedHash": h1
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(p_res.status(), 200);
    let p_json = p_res.json::<Value>().await.unwrap();
    let etag2 = p_json["etag"].as_str().unwrap().to_string();
    assert_ne!(etag2, etag1);

    let stale = client
        .post(format!("{base}/api/patch"))
        .header("risu-auth", &token)
        .header("x-session-id", "home")
        .header("file-path", &db_hex)
        .json(&json!({
            "patch": [{ "op": "replace", "path": "/characters/0/name", "value": "Stale" }],
            "expectedHash": h1
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), 409);
    let stale_json = stale.json::<Value>().await.unwrap();
    assert_eq!(stale_json["code"], "HASH_MISMATCH");
    assert_eq!(stale_json["currentEtag"], etag2);

    let chat_guard = client
        .post(format!("{base}/api/patch"))
        .header("risu-auth", &token)
        .header("x-session-id", "home")
        .header("file-path", &db_hex)
        .json(&json!({
            "patch": [{ "op": "remove", "path": "/characters/0/chats/0/_stub" }],
            "expectedHash": stale_json["serverHash"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(chat_guard.status(), 409);
    assert_eq!(
        chat_guard.json::<Value>().await.unwrap()["code"],
        "CHAT_GUARD_REJECTED"
    );

    let bad_root = client
        .post(format!("{base}/api/patch"))
        .header("risu-auth", &token)
        .header("x-session-id", "home")
        .header("file-path", &db_hex)
        .json(&json!({
            "patch": [{ "op": "replace", "path": "", "value": [1, 2] }],
            "expectedHash": stale_json["serverHash"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_root.status(), 400);

    // Flush DB (session cookie auth only)
    let flush = client
        .post(format!("{base}/api/db/flush"))
        .header(header::COOKIE, &cookie_pair)
        .send()
        .await
        .unwrap();
    assert_eq!(flush.status(), 200);

    // 3. Chat content full + delta + gzip upload + 409 mismatch
    let chat_full_res = client
        .get(format!("{base}/api/chat-content/cha-0/0"))
        .header("risu-auth", &token)
        .header("x-chat-id", "chat-0")
        .send()
        .await
        .unwrap();
    assert_eq!(chat_full_res.status(), 200);
    let chat_full = normalize_json(&decode_risu_save(&chat_full_res.bytes().await.unwrap()).unwrap());
    let msgs = chat_full["message"].as_array().unwrap();
    assert_eq!(msgs.len(), 2);

    let base_fps = message_fingerprints(&msgs[..1]);
    let base_fp = prefix_fingerprint(&base_fps, 1);
    let chat_delta_get = client
        .get(format!("{base}/api/chat-content/cha-0/0"))
        .header("risu-auth", &token)
        .header("x-chat-id", "chat-0")
        .header("x-chat-base-count", "1")
        .header("x-chat-base-fp", &base_fp)
        .send()
        .await
        .unwrap();
    assert_eq!(chat_delta_get.status(), 200);
    assert_eq!(
        chat_delta_get
            .headers()
            .get("x-chat-delta-base")
            .unwrap()
            .to_str()
            .unwrap(),
        "1"
    );
    let delta_obj = decode_risu_save(&chat_delta_get.bytes().await.unwrap()).unwrap();
    assert_eq!(delta_obj["message"].as_array().unwrap().len(), 1);
    assert_eq!(delta_obj["message"][0]["data"], "msg1");

    // Gzip delta POST
    let base_fps_2 = message_fingerprints(msgs);
    let base_fp_2 = prefix_fingerprint(&base_fps_2, 2);
    let tail_chat = json!({
        "id": "chat-0",
        "name": "Chat 0",
        "message": [{ "role": "user", "data": "msg2-gzip" }]
    });
    let tail_bin = encode_risu_save_legacy(&tail_chat, false).unwrap();
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&tail_bin).unwrap();
    let tail_gz = gz.finish().unwrap();

    let delta_post = client
        .post(format!("{base}/api/chat-content/cha-0/0"))
        .header("risu-auth", &token)
        .header("x-session-id", "home")
        .header("x-chat-id", "chat-0")
        .header("x-chat-base-count", "2")
        .header("x-chat-base-fp", &base_fp_2)
        .header("content-type", "application/octet-stream")
        .header("content-encoding", "gzip")
        .body(tail_gz)
        .send()
        .await
        .unwrap();
    assert_eq!(delta_post.status(), 200);

    let after_chat_res = client
        .get(format!("{base}/api/chat-content/cha-0/0"))
        .header("risu-auth", &token)
        .header("x-chat-id", "chat-0")
        .send()
        .await
        .unwrap();
    let after_chat = decode_risu_save(&after_chat_res.bytes().await.unwrap()).unwrap();
    assert_eq!(after_chat["message"].as_array().unwrap().len(), 3);
    assert_eq!(after_chat["message"][2]["data"], "msg2-gzip");

    let bad_delta = client
        .post(format!("{base}/api/chat-content/cha-0/0"))
        .header("risu-auth", &token)
        .header("x-session-id", "home")
        .header("x-chat-id", "chat-0")
        .header("x-chat-base-count", "2")
        .header("x-chat-base-fp", "wrongfp")
        .header("content-type", "application/octet-stream")
        .body(encode_risu_save_legacy(&tail_chat, false).unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(bad_delta.status(), 409);
    assert_eq!(
        bad_delta.json::<Value>().await.unwrap()["code"],
        "CHAT_DELTA_BASE_MISMATCH"
    );

    // 4. Asset serving + removal guard
    let asset_hex = hex::encode("assets/test-img.svg");
    client
        .post(format!("{base}/api/write"))
        .header("risu-auth", &token)
        .header("x-session-id", "home")
        .header("file-path", &asset_hex)
        .header("content-type", "application/octet-stream")
        .body(b"<svg/>".to_vec())
        .send()
        .await
        .unwrap();

    // Without session cookie -> 401
    let no_cookie = client
        .get(format!("{base}/api/asset/{asset_hex}"))
        .send()
        .await
        .unwrap();
    assert_eq!(no_cookie.status(), 401);

    let asset_ok = client
        .get(format!("{base}/api/asset/{asset_hex}"))
        .header(header::COOKIE, &cookie_pair)
        .send()
        .await
        .unwrap();
    assert_eq!(asset_ok.status(), 200);
    assert_eq!(
        asset_ok
            .headers()
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap(),
        "default-src 'none'; sandbox"
    );

    let rm_asset = client
        .get(format!("{base}/api/remove"))
        .header("risu-auth", &token)
        .header("x-session-id", "home")
        .header("file-path", &asset_hex)
        .send()
        .await
        .unwrap();
    assert_eq!(rm_asset.status(), 409);

    // 5. Session claim flow
    client
        .post(format!("{base}/api/session"))
        .header("risu-auth", &token)
        .header("x-session-id", "phone")
        .send()
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    // home writes again, turning phone stale
    assert_eq!(
        client
            .post(format!("{base}/api/write"))
            .header("risu-auth", &token)
            .header("x-session-id", "home")
            .header("file-path", hex::encode("other/k.txt"))
            .header("content-type", "application/octet-stream")
            .body(b"1".to_vec())
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .post(format!("{base}/api/write"))
            .header("risu-auth", &token)
            .header("x-session-id", "phone")
            .header("x-user-active", "1")
            .header("file-path", hex::encode("other/k.txt"))
            .header("content-type", "application/octet-stream")
            .body(b"2".to_vec())
            .send()
            .await
            .unwrap()
            .status(),
        423
    );
    assert_eq!(
        client
            .post(format!("{base}/api/session/claim"))
            .header("risu-auth", &token)
            .header("x-session-id", "phone-next")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    client
        .post(format!("{base}/api/session"))
        .header("risu-auth", &token)
        .header("x-session-id", "phone-next")
        .send()
        .await
        .unwrap();
    let lock_st = client
        .get(format!("{base}/api/session/lock-status"))
        .header("risu-auth", &token)
        .header("x-session-id", "phone-next")
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(lock_st["state"], "active");

    // 6. Proxy2 & Model Jobs against local mock upstream
    let seen_headers: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let seen_headers_clone = Arc::clone(&seen_headers);
    let mock_upstream = Router::new().route(
        "/{*rest}",
        any(move |req: Request| {
            let sh = Arc::clone(&seen_headers_clone);
            async move {
                let mut m = sh.lock().unwrap();
                m.clear();
                for (k, v) in req.headers() {
                    if let Ok(s) = v.to_str() {
                        m.insert(k.as_str().to_ascii_lowercase(), s.to_string());
                    }
                }
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    Body::from("data: hello\n\ndata: [DONE]\n\n"),
                )
                    .into_response()
            }
        }),
    );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_upstream).await;
    });
    let up_url = format!("http://{up_addr}/v1/chat");

    // Blocked metadata host
    let meta_block = client
        .post(format!("{base}/proxy2"))
        .header("risu-auth", &token)
        .header("risu-url", "http://169.254.169.254/latest/meta-data/")
        .send()
        .await
        .unwrap();
    assert_eq!(meta_block.status(), 400);

    // Valid proxy2 with risu-header (risu-auth stripped!)
    let hdr_json = url::form_urlencoded::byte_serialize(
        br#"{"authorization":"Bearer up-secret","risu-auth":"leak","x-custom":"ok"}"#,
    )
    .collect::<String>();
    let prox = client
        .post(format!("{base}/proxy2"))
        .header("risu-auth", &token)
        .header("risu-url", &up_url)
        .header("risu-header", &hdr_json)
        .body("{\"hi\":1}")
        .send()
        .await
        .unwrap();
    assert_eq!(prox.status(), 200);
    assert!(prox.text().await.unwrap().contains("data: hello"));
    {
        let h = seen_headers.lock().unwrap();
        assert_eq!(h.get("x-custom").map(String::as_str), Some("ok"));
        assert!(!h.contains_key("risu-auth"));
    }

    // Model Jobs + Pending Sends
    let mj_create = client
        .post(format!("{base}/api/model-jobs"))
        .header("risu-auth", &token)
        .json(&json!({
            "targetUrl": format!("{up_url}?key=topsecret"),
            "method": "POST",
            "headers": {
                "Authorization": "Bearer sk-secret-must-not-save",
                "x-api-key": "secret-key"
            },
            "body": "{\"prompt\":\"hi\"}",
            "chatId": "mj-chat-1",
            "generationId": "g-1",
            "adapterKind": "openai",
            "streaming": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(mj_create.status(), 200);
    let job_id = mj_create.json::<Value>().await.unwrap()["jobId"]
        .as_str()
        .unwrap()
        .to_string();

    let stream_res = client
        .get(format!("{base}/api/model-jobs/{job_id}/stream"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(stream_res.status(), 200);
    let stream_text = stream_res.text().await.unwrap();
    assert_eq!(stream_text, "data: hello\n\ndata: [DONE]\n\n");

    let job_meta = client
        .get(format!("{base}/api/model-jobs/{job_id}"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(job_meta["status"], "done");
    // targetOrigin strips query string secrets
    assert!(!job_meta["targetOrigin"].as_str().unwrap().contains("topsecret"));

    // Pending sends CRUD + atomic claim
    assert_eq!(
        client
            .post(format!("{base}/api/pending-sends"))
            .header("risu-auth", &token)
            .json(&json!({ "chatId": "pc-1", "generationId": "g-99" }))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let ps_list = client
        .get(format!("{base}/api/pending-sends"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(ps_list["pendingSends"].as_array().unwrap().len(), 1);
    let c1 = client
        .post(format!("{base}/api/pending-sends/pc-1/claim"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(c1["claimed"], true);
    let c2 = client
        .post(format!("{base}/api/pending-sends/pc-1/claim"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(c2["claimed"], false);

    // Claim & delete job
    assert_eq!(
        client
            .post(format!("{base}/api/model-jobs/{job_id}/claim"))
            .header("risu-auth", &token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .delete(format!("{base}/api/model-jobs/{job_id}"))
            .header("risu-auth", &token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    state.shutdown_flush().await;
}
