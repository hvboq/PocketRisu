use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::http::header;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use pocketrisu_server::backup::encode_backup_entry;
use pocketrisu_server::chat_store::hydrate_database_for_disk;
use pocketrisu_server::db::DB_BLOB_KEY;
use pocketrisu_server::plugin_storage;
use pocketrisu_server::risu_save::{decode_risu_save, encode_risu_save_legacy, normalize_json};
use pocketrisu_server::{build_router, AppState};
use serde_json::{json, Value};
use tokio::net::TcpListener;

static P2_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = P2_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("pr-phase2-{label}-{pid}-{id}"));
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
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    (format!("http://{addr}"), state, handle)
}

async fn new_session(client: &reqwest::Client, base: &str, token: &str) -> (String, String) {
    let id = P2_COUNTER.fetch_add(1, Ordering::Relaxed);
    let sid = format!("test-session-{id}");
    let r = client
        .post(format!("{base}/api/session"))
        .header("risu-auth", token)
        .header("x-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let cookie = r
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    (sid, cookie)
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

    let (sid, cookie) = new_session(client, base, &token).await;
    (token, sid, cookie)
}

fn decode_backup_entries(bytes: &[u8]) -> HashMap<String, Vec<u8>> {
    let mut out = HashMap::new();
    let mut off = 0usize;
    while off + 4 <= bytes.len() {
        let nlen = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
        off += 4;
        let name = String::from_utf8(bytes[off..off + nlen].to_vec()).unwrap();
        off += nlen;
        let dlen = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
        off += 4;
        let data = bytes[off..off + dlen].to_vec();
        off += dlen;
        out.insert(name, data);
    }
    assert_eq!(off, bytes.len(), "trailing bytes in backup");
    out
}

async fn import_backup(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    sid: &str,
    bin: Vec<u8>,
) -> (String, Value) {
    let prep = client
        .post(format!("{base}/api/backup/import/prepare"))
        .header("risu-auth", token)
        .header("x-session-id", sid)
        .header("x-user-active", "1")
        .json(&json!({ "size": bin.len() }))
        .send()
        .await
        .unwrap();
    assert_eq!(prep.status(), 200);

    let imp = client
        .post(format!("{base}/api/backup/import"))
        .header("risu-auth", token)
        .header("x-session-id", sid)
        .header("x-user-active", "1")
        .header("content-type", "application/x-risu-backup")
        .body(bin)
        .send()
        .await
        .unwrap();
    assert_eq!(imp.status(), 200);
    let body = imp.json::<Value>().await.unwrap();
    let (next_sid, _) = new_session(client, base, token).await;
    (next_sid, body)
}

#[tokio::test]
async fn phase2_asset_manifests_and_bulk_assets_e2e() {
    let dir = TempDir::new("manifests");
    let (base, state, _srv) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();
    let (token, sid, cookie) = auth_session(&client, &base).await;

    let db = json!({
        "apiType": "openai",
        "characters": [{
            "chaId": "c1",
            "name": "Char 1",
            "chats": [{
                "id": "chat-c1",
                "name": "Main",
                "message": [{"role": "char", "data": "Keep this conversation."}]
            }],
            "additionalAssets": [
                ["happy.png", "assets/h.png", "png"],
                ["sad.png", "assets/s.png", "png"]
            ]
        }],
        "modules": [{
            "id": "m1",
            "name": "Pack",
            "assets": [
                ["Hero Stand.png", "assets/hero.png", "png"],
                ["other.png", "assets/other.png", "png"]
            ]
        }],
        "personas": [{
            "id": "p1",
            "name": "Persona",
            "embeddedModule": {
                "assets": [["pimg.png", "assets/pimg.png", "png"]]
            }
        }]
    });
    let seed = [
        encode_backup_entry(
            "database.risudat",
            &encode_risu_save_legacy(&db, false).unwrap(),
        ),
        encode_backup_entry("h.png", b"png-h"),
        encode_backup_entry("s.png", b"png-s"),
    ]
    .concat();
    let (sid, seed_imp) = import_backup(&client, &base, &token, &sid, seed).await;
    assert_eq!(seed_imp["ok"], true);

    let db_hex = hex::encode(DB_BLOB_KEY);
    let read_res = client
        .get(format!("{base}/api/read"))
        .header("risu-auth", &token)
        .header("file-path", &db_hex)
        .send()
        .await
        .unwrap();
    assert_eq!(read_res.status(), 200);
    let read_db = normalize_json(&decode_risu_save(&read_res.bytes().await.unwrap()).unwrap());
    let mod_desc = read_db["modules"][0]["assetManifest"].clone();
    assert!(mod_desc["id"].as_str().is_some());
    assert!(read_db["modules"][0].get("assets").is_none());
    assert!(read_db["characters"][0]["additionalAssetManifest"]["id"].is_string());
    assert!(read_db["personas"][0]["embeddedModule"]["assetManifest"]["id"].is_string());
    assert_eq!(read_db["characters"][0]["chats"][0]["_stub"], true);

    let mut invalid_db = read_db.clone();
    invalid_db["personas"][0]["embeddedModule"]["assetManifest"]["id"] =
        json!("missing-persona-manifest");
    let err = hydrate_database_for_disk(&state, &invalid_db, None).unwrap_err();
    assert_eq!(
        err,
        "Asset manifest is unavailable or corrupt: missing-persona-manifest"
    );

    let stats_res = client
        .get(format!("{base}/api/asset-manifests/stats"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(stats_res.status(), 200);
    let stats_json = stats_res.json::<Value>().await.unwrap();
    assert_eq!(stats_json["liveManifests"], 3);
    assert_eq!(stats_json["runtime"]["manifests"], 3);

    let owner_res = client
        .get(format!("{base}/api/asset-manifests/owner/module/m1"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(owner_res.status(), 200);
    assert_eq!(owner_res.json::<Value>().await.unwrap()["count"], 2);

    let missing_owner = client
        .get(format!("{base}/api/asset-manifests/owner/module/nope"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(missing_owner.status(), 404);

    let page_url = format!(
        "{base}/api/asset-manifests/{}?offset=0&limit=500&search=hero",
        mod_desc["id"].as_str().unwrap()
    );
    let page_res = client
        .get(page_url)
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(page_res.status(), 200);
    assert_eq!(
        page_res.headers().get(header::CACHE_CONTROL).unwrap(),
        "private, max-age=31536000, immutable"
    );
    let page_json = page_res.json::<Value>().await.unwrap();
    assert_eq!(page_json["total"], 1);
    assert_eq!(page_json["items"][0][0], "Hero Stand.png");

    let miss_page = client
        .get(format!("{base}/api/asset-manifests/does-not-exist"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(miss_page.status(), 404);
    assert_eq!(
        miss_page.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );

    let resolve_res = client
        .post(format!("{base}/api/asset-manifests/resolve"))
        .header("risu-auth", &token)
        .json(&json!({
            "owners": [{ "kind": "module", "ownerId": "m1" }],
            "names": ["hero stand.png", "HeroStand1.png"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resolve_res.status(), 200);
    let resolved = resolve_res.json::<Value>().await.unwrap();
    assert_eq!(resolved["resolved"]["hero stand.png"], "assets/hero.png");
    assert_eq!(resolved["resolved"]["herostand1.png"], "assets/hero.png");
    assert_eq!(resolved["fuzzy"], json!(["herostand1.png"]));

    // Patch validation 400
    let bad_patch = client
        .patch(format!("{base}/api/asset-manifests/owner/module/m1"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .json(&json!({
            "expectedManifestId": mod_desc["id"],
            "operations": [{ "type": "rename", "index": -1, "name": "x" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_patch.status(), 400);

    // Patch success -> stale conflict 409
    let ok_patch = client
        .patch(format!("{base}/api/asset-manifests/owner/module/m1"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .json(&json!({
            "expectedManifestId": mod_desc["id"],
            "operations": [{ "type": "append", "item": ["b.png", "assets/b.png", "png"] }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_patch.status(), 200);
    assert_eq!(ok_patch.json::<Value>().await.unwrap()["count"], 3);

    let conflict_patch = client
        .patch(format!("{base}/api/asset-manifests/owner/module/m1"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .json(&json!({
            "expectedManifestId": mod_desc["id"],
            "operations": [{ "type": "remove", "index": 0 }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict_patch.status(), 409);

    let flush = client
        .post(format!("{base}/api/db/flush"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(flush.status(), 200);
    let stored_bytes = state
        .db
        .lock()
        .unwrap()
        .kv_get(DB_BLOB_KEY)
        .unwrap()
        .unwrap();
    let stored = decode_risu_save(&stored_bytes).unwrap();
    let mut expected_module_assets = db["modules"][0]["assets"].clone();
    expected_module_assets
        .as_array_mut()
        .unwrap()
        .push(json!(["b.png", "assets/b.png", "png"]));
    assert_eq!(stored["modules"][0]["assets"], expected_module_assets);
    assert!(stored["modules"][0].get("assetManifest").is_none());
    assert_eq!(
        stored["characters"][0]["additionalAssets"],
        db["characters"][0]["additionalAssets"]
    );
    assert!(stored["characters"][0]
        .get("additionalAssetManifest")
        .is_none());
    let embedded = &stored["personas"][0]["embeddedModule"];
    assert_eq!(
        embedded["assets"],
        db["personas"][0]["embeddedModule"]["assets"]
    );
    assert!(embedded.get("assetManifest").is_none());
    assert_eq!(
        stored["characters"][0]["chats"],
        db["characters"][0]["chats"]
    );

    // Bulk write + read
    let bad_bw = client
        .post(format!("{base}/api/assets/bulk-write"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .json(&json!([{ "key": "database/database.bin", "value": STANDARD.encode(b"no") }]))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_bw.status(), 400);

    let ok_bw = client
        .post(format!("{base}/api/assets/bulk-write"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .json(&json!([{ "key": "assets/new.png", "value": STANDARD.encode(b"new-img") }]))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_bw.status(), 200);
    assert_eq!(ok_bw.json::<Value>().await.unwrap()["count"], 1);

    let br_json = client
        .post(format!("{base}/api/assets/bulk-read"))
        .header("risu-auth", &token)
        .json(&json!(["assets/h.png", "assets/new.png"]))
        .send()
        .await
        .unwrap();
    assert_eq!(br_json.status(), 200);
    let br_arr = br_json.json::<Value>().await.unwrap();
    assert_eq!(br_arr.as_array().unwrap().len(), 2);

    let br_bin = client
        .post(format!("{base}/api/assets/bulk-read"))
        .header("risu-auth", &token)
        .header("accept", "application/octet-stream")
        .json(&json!(["assets/h.png"]))
        .send()
        .await
        .unwrap();
    assert_eq!(br_bin.status(), 200);
    let bin_bytes = br_bin.bytes().await.unwrap();
    assert_eq!(
        u32::from_be_bytes(bin_bytes[0..4].try_into().unwrap()),
        1
    );

    state.shutdown_flush().await;
}

#[tokio::test]
async fn phase2_backup_export_import_and_server_backup_e2e() {
    let dir = TempDir::new("backups");
    let (base, state, _srv) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();
    let (token, sid, cookie) = auth_session(&client, &base).await;

    let db = json!({
        "apiType": "openai",
        "customBackground": "assets/bg.png",
        "characters": [{
            "chaId": "c1",
            "name": "Char 1",
            "image": "assets/ch.png",
            "chats": []
        }],
        "modules": [{
            "id": "m1",
            "name": "Mod",
            "assets": [["mod", "assets/mod.png", "png"]]
        }]
    });
    let seed = [
        encode_backup_entry(
            "database.risudat",
            &encode_risu_save_legacy(&db, false).unwrap(),
        ),
        encode_backup_entry("bg.png", b"bg-bytes"),
        encode_backup_entry("ch.png", b"ch-bytes"),
        encode_backup_entry("mod.png", b"mod-bytes"),
        encode_backup_entry("inlay/in1.png", b"inlay-bytes"),
        encode_backup_entry(
            "inlay_sidecar/in1",
            serde_json::to_string(&json!({ "ext": "png", "name": "in1", "type": "image" }))
                .unwrap()
                .as_bytes(),
        ),
    ]
    .concat();
    let (sid, seed_imp) = import_backup(&client, &base, &token, &sid, seed).await;
    assert_eq!(seed_imp["ok"], true);

    let est = client
        .get(format!("{base}/api/backup/export/settings-estimate"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(est.status(), 200);
    let est_j = est.json::<Value>().await.unwrap();
    assert_eq!(est_j["baseAssets"]["count"], 1);
    assert_eq!(est_j["moduleAssets"]["count"], 1);

    let upstream_exp = client
        .get(format!("{base}/api/backup/export?target=upstream"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(upstream_exp.status(), 200);
    let up_entries = decode_backup_entries(&upstream_exp.bytes().await.unwrap());
    assert!(up_entries.contains_key("database.risudat"));
    assert!(!up_entries.keys().any(|k| k.starts_with("inlay/")));

    let settings_exp = client
        .get(format!("{base}/api/backup/export?mode=settings&moduleAssets=0"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(settings_exp.status(), 200);
    let set_entries = decode_backup_entries(&settings_exp.bytes().await.unwrap());
    assert!(set_entries.contains_key("bg.png"));
    assert!(!set_entries.contains_key("ch.png"));
    assert!(!set_entries.contains_key("mod.png"));

    // Encrypted backup rejected via NDJSON with prior data preserved
    let encrypted = [
        encode_backup_entry(
            "encryption.risudat",
            br#"{"time":1700000000000,"type":"account"}"#,
        ),
        encode_backup_entry("database.risudat", &[1, 2, 3, 4, 5, 6]),
    ]
    .concat();
    let enc_res = client
        .post(format!("{base}/api/backup/import"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .header("x-user-active", "1")
        .header("content-type", "application/x-risu-backup")
        .header("accept", "application/x-ndjson")
        .body(encrypted)
        .send()
        .await
        .unwrap();
    let enc_text = enc_res.text().await.unwrap();
    assert!(enc_text.contains("BACKUP_ENCRYPTED"));

    // Boot reminder & server backup path
    let br_put = client
        .put(format!("{base}/api/backup/boot-reminder"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .json(&json!({ "enabled": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(br_put.json::<Value>().await.unwrap()["enabled"], true);
    let br_get = client
        .get(format!("{base}/api/backup/boot-reminder"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(br_get.json::<Value>().await.unwrap()["enabled"], true);

    let managed = dir.path().join("server").join("backups");
    let bad_path = client
        .put(format!("{base}/api/backup/server/path"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .json(&json!({ "path": managed.to_string_lossy() }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_path.status(), 400);

    let safe_dir = dir.path().join("custom-backups");
    let ok_path = client
        .put(format!("{base}/api/backup/server/path"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .json(&json!({ "path": safe_dir.to_string_lossy() }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_path.status(), 200);
    assert!(dir.path().join("save").join("__backup_path").exists());

    // Server backup save / list / download (via cookie) / restore / delete
    let save_res = client
        .post(format!("{base}/api/backup/server/save"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(save_res.status(), 200);
    let save_ndjson = save_res.text().await.unwrap();
    let done_line: Value = save_ndjson
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["type"] == "done")
        .unwrap();
    let fname = done_line["filename"].as_str().unwrap().to_string();

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        let _inlay_lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(state.inlay_dir.join("in1.png"))
            .expect("lock existing inlay against backup reads");
        let failed_save = client
            .post(format!("{base}/api/backup/server/save"))
            .header("risu-auth", &token)
            .header("x-session-id", &sid)
            .send()
            .await
            .unwrap();
        assert_eq!(failed_save.status(), 200);
        let failure_events: Vec<Value> = failed_save
            .text()
            .await
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let failure = failure_events.last().unwrap();
        assert_eq!(failure["type"], "error");
        assert!(failure["message"].as_str().unwrap().contains("inlay/in1.png"));
        assert!(!failure_events.iter().any(|event| event["type"] == "done"));
        let files: Vec<_> = fs::read_dir(&safe_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(files, [std::ffi::OsString::from(fname.as_str())]);
    }

    let list_res = client
        .get(format!("{base}/api/backup/server/list"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(list_res.json::<Value>().await.unwrap()["backups"][0]["filename"], fname);

    let dl_res = client
        .get(format!("{base}/api/backup/server/download/{fname}"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(dl_res.status(), 200);
    let dl_bytes = dl_res.bytes().await.unwrap();
    assert!(decode_backup_entries(&dl_bytes).contains_key("database.risudat"));

    let rest_res = client
        .post(format!("{base}/api/backup/server/restore"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .header("x-user-active", "1")
        .json(&json!({ "filename": fname }))
        .send()
        .await
        .unwrap();
    assert_eq!(rest_res.status(), 200);
    assert!(rest_res.text().await.unwrap().contains("\"type\":\"done\""));
    let (sid, _) = new_session(&client, &base, &token).await;

    let del_res = client
        .delete(format!("{base}/api/backup/server/{fname}"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(del_res.status(), 200);

    state.shutdown_flush().await;
}

#[tokio::test]
async fn phase2_character_archive_and_inlay_references_e2e() {
    let dir = TempDir::new("archive");
    let (base, state, _srv) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();
    let (token, sid, _) = auth_session(&client, &base).await;

    let db = json!({
        "apiType": "openai",
        "characters": [
            {
                "chaId": "a1",
                "name": "Alpha",
                "image": "assets/a1.png",
                "chats": [{
                    "id": "chat-a1",
                    "name": "Main",
                    "lastDate": 1,
                    "localLore": [],
                    "scriptstate": { "$bg": "{{inlay::inl-var}}" },
                    "message": [{
                        "role": "char",
                        "data": "hi {{inlay::inl-data}}",
                        "swipes": ["old {{inlay::inl-swipe}}"]
                    }]
                }]
            },
            {
                "chaId": "a2",
                "name": "BetaLost",
                "image": "",
                "chats": [{ "id": "chat-lost", "name": "Lost", "_stub": true }]
            }
        ]
    });
    let seed = [
        encode_backup_entry(
            "database.risudat",
            &encode_risu_save_legacy(&db, false).unwrap(),
        ),
        encode_backup_entry("a1.png", b"a1-data"),
        encode_backup_entry("orphan.png", b"orphan-data"),
    ]
    .concat();
    let (sid, seed_imp) = import_backup(&client, &base, &token, &sid, seed).await;
    assert_eq!(seed_imp["ok"], true);

    let refs = client
        .get(format!("{base}/api/inlays/references"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(refs["refCounts"]["inl-data"], 1);
    assert_eq!(refs["refCounts"]["inl-swipe"], 1);
    assert_eq!(refs["refCounts"]["inl-var"], 1);

    // Refuses bodiless chat by default
    let refuse_lost = client
        .post(format!("{base}/api/characters/a2/archive"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(refuse_lost.status(), 409);

    let batch = client
        .post(format!("{base}/api/characters/archive-batch"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .json(&json!({ "chaIds": ["a1", "a2"], "acceptLostChats": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(batch.status(), 200);
    let batch_json = batch.json::<Value>().await.unwrap();
    let stub1 = batch_json["results"][0]["stub"].clone();
    let stub2 = batch_json["results"][1]["stub"].clone();

    let db_hex = hex::encode("database/database.bin");
    let read_res = client
        .get(format!("{base}/api/read"))
        .header("risu-auth", &token)
        .header("file-path", &db_hex)
        .send()
        .await
        .unwrap();
    let read_db =
        normalize_json(&decode_risu_save(&read_res.bytes().await.unwrap()).unwrap());
    let expected_hash = pocketrisu_server::hash::calculate_hash_hex(&read_db);

    let patch_res = client
        .post(format!("{base}/api/patch"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .header("file-path", &db_hex)
        .json(&json!({
            "patch": [
                { "op": "replace", "path": "/characters", "value": [] },
                { "op": "add", "path": "/nodeOnlyArchivedCharacters", "value": [stub1, stub2] }
            ],
            "expectedHash": expected_hash,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(patch_res.status(), 200);

    let inline_res = client
        .get(format!("{base}/api/characters/archived/inline"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(inline_res.status(), 200);
    let inlined = decode_risu_save(&inline_res.bytes().await.unwrap()).unwrap();
    assert_eq!(inlined["characters"].as_array().unwrap().len(), 2);

    let act_res = client
        .post(format!("{base}/api/characters/a1/activate"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(act_res.status(), 200);
    assert_eq!(act_res.json::<Value>().await.unwrap()["character"]["chaId"], "a1");

    // Permanent delete while a1 is still in stub list succeeds
    let del_arch = client
        .delete(format!("{base}/api/characters/a1/archive"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(del_arch.status(), 200);

    state.shutdown_flush().await;
}

#[tokio::test]
async fn phase2_chat_stubs_without_bodies_report_not_found() {
    let dir = TempDir::new("missing-chat-body");
    let (base, state, _srv) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();
    let (token, _, _) = auth_session(&client, &base).await;
    let db = json!({
        "characters": [{
            "chaId": "character",
            "chats": [
                { "id": "missing", "name": "Missing", "_stub": true },
                { "id": "empty", "name": "Empty", "message": [] },
                { "id": "malformed", "name": "Malformed", "message": null }
            ]
        }]
    });
    let bytes = encode_risu_save_legacy(&db, false).unwrap();
    state.db.lock().unwrap().kv_set(DB_BLOB_KEY, &bytes).unwrap();

    for (index, expected_id, status) in [
        (0, Some("missing"), 404),
        (0, None, 404),
        (0, Some("wrong"), 409),
        (1, Some("empty"), 200),
        (2, Some("malformed"), 500),
    ] {
        let request = client
            .get(format!("{base}/api/chat-content/character/{index}"))
            .header("risu-auth", &token);
        let request = match expected_id {
            Some(id) => request.header("x-chat-id", id),
            None => request,
        };
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), status, "chat {index} with {expected_id:?}");
        if status == 404 {
            let error: Value = response.json().await.unwrap();
            assert_eq!(error["error"], "Chat body not found");
        }
    }
}

#[tokio::test]
async fn phase2_invalid_snapshot_keeps_live_database_and_plugins() {
    let dir = TempDir::new("invalid-snapshot");
    let (base, state, _srv) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();
    let (token, sid, _) = auth_session(&client, &base).await;

    let live =
        encode_risu_save_legacy(&json!({ "characters": [{ "chaId": "live" }] }), false).unwrap();
    let invalid_snapshots = [
        ("database/dbbackup-1.bin", vec![0xc1; 5]),
        (
            "database/dbbackup-2.bin",
            encode_risu_save_legacy(&json!("not a database object"), false).unwrap(),
        ),
        ("database/dbbackup-3.bin", b"RISUSAVE\0".to_vec()),
        (
            "database/dbbackup-4.bin",
            b"RISUSAVE\0\x01\0\x04root\x02\0\0\0{}\x02\0".to_vec(),
        ),
        (
            "database/dbbackup-5.bin",
            b"RISUSAVE\0\x01\0\x04root\x02\0\0\0[]".to_vec(),
        ),
    ];
    {
        let db = state.db.lock().unwrap();
        db.kv_set(DB_BLOB_KEY, &live).unwrap();
        plugin_storage::set(&db, "qa/value", &json!("keep")).unwrap();
        for (key, bytes) in &invalid_snapshots {
            db.kv_set(key, bytes).unwrap();
        }
    }

    for (key, _) in invalid_snapshots {
        let res = client
            .post(format!("{base}/api/db/snapshots/restore"))
            .header("risu-auth", &token)
            .header("x-session-id", &sid)
            .json(&json!({ "key": key }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 422, "{key}");
        assert!(res.json::<Value>().await.unwrap()["error"]
            .as_str()
            .unwrap()
            .starts_with("Invalid database snapshot"));

        let db = state.db.lock().unwrap();
        assert_eq!(
            db.kv_get(DB_BLOB_KEY).unwrap().as_deref(),
            Some(live.as_slice())
        );
        assert_eq!(
            plugin_storage::get(&db, "qa/value").unwrap(),
            Some(json!("keep"))
        );
    }
    state.shutdown_flush().await;
}

#[tokio::test]
async fn phase2_snapshots_and_stats_maintenance_e2e() {
    let dir = TempDir::new("stats");
    let (base, state, _srv) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();
    let (token, sid, _) = auth_session(&client, &base).await;

    let db1 = json!({
        "apiType": "openai",
        "characters": [{ "chaId": "s1", "name": "One", "image": "assets/keep.png", "chats": [] }],
        "modules": [{ "id": "m1", "name": "Mod1", "assets": [["k", "assets/keep.png", "png"]] }]
    });
    let seed1 = [
        encode_backup_entry("database.risudat", &encode_risu_save_legacy(&db1, false).unwrap()),
        encode_backup_entry("keep.png", b"keep"),
    ]
    .concat();
    let (sid, seed1_imp) = import_backup(&client, &base, &token, &sid, seed1).await;
    assert_eq!(seed1_imp["ok"], true);

    let db2 = json!({
        "apiType": "openai",
        "characters": [
            { "chaId": "s1", "name": "One", "image": "assets/keep.png", "chats": [] },
            { "chaId": "s2", "name": "Two", "image": "", "chats": [] }
        ],
        "modules": [{ "id": "m1", "name": "Mod1", "assets": [["k", "assets/keep.png", "png"]] }]
    });
    let seed2 = [
        encode_backup_entry("database.risudat", &encode_risu_save_legacy(&db2, false).unwrap()),
        encode_backup_entry("keep.png", b"keep"),
        encode_backup_entry("orphan.png", b"dropme"),
    ]
    .concat();
    let (sid, seed2_imp) = import_backup(&client, &base, &token, &sid, seed2).await;
    assert_eq!(seed2_imp["ok"], true);

    let snaps = client
        .get(format!("{base}/api/db/snapshots"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let snap_arr = snaps["snapshots"].as_array().unwrap();
    assert!(!snap_arr.is_empty());
    let snap_key = snap_arr[0]["key"].as_str().unwrap().to_string();

    let limits = client
        .put(format!("{base}/api/db/snapshots/limits"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .json(&json!({ "maxCount": 5, "maxBytes": 20 * 1024 * 1024 }))
        .send()
        .await
        .unwrap();
    assert_eq!(limits.status(), 200);

    // Warm cache for /api/db/stats
    let db_hex = hex::encode("database/database.bin");
    let _ = client
        .get(format!("{base}/api/read"))
        .header("risu-auth", &token)
        .header("file-path", &db_hex)
        .send()
        .await
        .unwrap();

    let stats = client
        .get(format!("{base}/api/db/stats"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(stats["orphan"]["available"], true);
    assert_eq!(stats["orphan"]["count"], 1);

    let cstats = client
        .get(format!("{base}/api/db/stats/characters"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(cstats["characters"].as_array().unwrap().len(), 2);

    let mstats = client
        .get(format!("{base}/api/db/stats/modules"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(mstats["modules"].as_array().unwrap().len(), 1);

    let purge = client
        .post(format!("{base}/api/db/assets/purge-orphans"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(purge["deleted"], 1);

    let sweep = client
        .post(format!("{base}/api/db/assets/auto-sweep"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .json(&json!({ "assets": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(sweep.status(), 200);

    let wal = client
        .post(format!("{base}/api/db/wal-checkpoint"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(wal.status(), 200);

    let opt = client
        .post(format!("{base}/api/db/optimize"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(opt.status(), 200);

    let rest = client
        .post(format!("{base}/api/db/snapshots/restore"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .json(&json!({ "key": snap_key }))
        .send()
        .await
        .unwrap();
    assert_eq!(rest.status(), 200);

    let cstats_after = client
        .get(format!("{base}/api/db/stats/characters"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(cstats_after["characters"].as_array().unwrap().len(), 1);

    state.shutdown_flush().await;
}
