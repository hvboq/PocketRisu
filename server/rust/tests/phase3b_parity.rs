use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use pocketrisu_server::tls::{serve_https, try_load_tls_acceptor, SSL_CERT_REL_DIR};
use pocketrisu_server::{build_router, AppState};
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
use rsa::signature::{SignatureEncoding, Signer};
use rsa::RsaPrivateKey;
use rustls::pki_types::{CertificateDer, ServerName};
use serde_json::{json, Value};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

static P3B_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = P3B_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("pr-phase3b-{label}-{pid}-{id}"));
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

async fn spawn_test_server(
    cwd: &Path,
) -> (
    String,
    SocketAddr,
    Arc<AppState>,
    tokio::task::JoinHandle<()>,
) {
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

async fn auth_session(client: &reqwest::Client, base: &str) -> (String, String) {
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

    let id = P3B_COUNTER.fetch_add(1, Ordering::Relaxed);
    let sid = format!("p3b-session-{id}");
    let sres = client
        .post(format!("{base}/api/session"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(sres.status(), 200);
    (token, sid)
}

fn der_len(len: usize) -> Vec<u8> {
    if len < 0x80 {
        vec![len as u8]
    } else if len <= 0xff {
        vec![0x81, len as u8]
    } else {
        vec![0x82, ((len >> 8) & 0xff) as u8, (len & 0xff) as u8]
    }
}

fn der_tlv(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.push(tag);
    out.extend_from_slice(&der_len(payload.len()));
    out.extend_from_slice(payload);
    out
}

fn der_seq(items: &[&[u8]]) -> Vec<u8> {
    let mut body = Vec::new();
    for item in items {
        body.extend_from_slice(item);
    }
    der_tlv(0x30, &body)
}

fn der_set(items: &[&[u8]]) -> Vec<u8> {
    let mut body = Vec::new();
    for item in items {
        body.extend_from_slice(item);
    }
    der_tlv(0x31, &body)
}

fn der_bitstring(bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(1 + bytes.len());
    body.push(0x00);
    body.extend_from_slice(bytes);
    der_tlv(0x03, &body)
}

fn encode_cert_pem(der: &[u8]) -> String {
    let b64 = STANDARD.encode(der);
    let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).expect("utf8"));
        out.push('\n');
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
}

fn generate_self_signed_localhost_pem() -> (String, String, Vec<u8>) {
    let mut rng = rand::thread_rng();
    let priv_key = RsaPrivateKey::new(&mut rng, 2048).expect("generate RSA-2048");
    let key_pem = priv_key
        .to_pkcs8_pem(LineEnding::LF)
        .expect("pkcs8 pem")
        .to_string();

    // OID 1.2.840.113549.1.1.11 (sha256WithRSAEncryption) + NULL
    let sig_alg = der_seq(&[
        &der_tlv(0x06, &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b]),
        &[0x05, 0x00],
    ]);
    // CN=localhost
    let cn_attr = der_seq(&[
        &der_tlv(0x06, &[0x55, 0x04, 0x03]),
        &der_tlv(0x0c, b"localhost"),
    ]);
    let name = der_seq(&[&der_set(&[&cn_attr])]);
    let validity = der_seq(&[
        &der_tlv(0x17, b"200101000000Z"),
        &der_tlv(0x17, b"491231235959Z"),
    ]);
    let spki = priv_key
        .to_public_key()
        .to_public_key_der()
        .expect("spki")
        .as_bytes()
        .to_vec();

    let dns_san = der_tlv(0x82, b"localhost");
    let ip_san = der_tlv(0x87, &[127, 0, 0, 1]);
    let san_seq = der_seq(&[&dns_san, &ip_san]);
    let san_ext = der_seq(&[
        &der_tlv(0x06, &[0x55, 0x1d, 0x11]),
        &der_tlv(0x04, &san_seq),
    ]);

    let bc_val = der_seq(&[]);
    let bc_ext = der_seq(&[
        &der_tlv(0x06, &[0x55, 0x1d, 0x13]),
        &[0x01, 0x01, 0xff],
        &der_tlv(0x04, &bc_val),
    ]);

    let eku_seq = der_seq(&[&der_tlv(0x06, &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01])]);
    let eku_ext = der_seq(&[
        &der_tlv(0x06, &[0x55, 0x1d, 0x25]),
        &der_tlv(0x04, &eku_seq),
    ]);

    let exts = der_tlv(0xa3, &der_seq(&[&san_ext, &bc_ext, &eku_ext]));
    let tbs = der_seq(&[
        &[0xa0, 0x03, 0x02, 0x01, 0x02],
        &[0x02, 0x01, 0x01],
        &sig_alg,
        &name,
        &validity,
        &name,
        &spki,
        &exts,
    ]);

    let signing_key = SigningKey::<Sha256>::new(priv_key);
    let sig = signing_key.sign(&tbs).to_bytes();
    let cert_der = der_seq(&[&tbs, &sig_alg, &der_bitstring(sig.as_ref())]);
    let cert_pem = encode_cert_pem(&cert_der);
    (key_pem, cert_pem, cert_der)
}

#[tokio::test]
async fn phase3b_risu_account_lock_and_basic_routes() {
    let dir = TempDir::new("risu-account");
    let (base, _addr, state, srv) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();

    // Unauthenticated / invalid-signature config -> 400 (matches check_auth contract)
    let r = client
        .get(format!("{base}/api/risu-account/config"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    let r_bad_sig = client
        .get(format!("{base}/api/risu-account/config"))
        .header(
            "risu-auth",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpYXQiOjB9.invalidsignature",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r_bad_sig.status(), 400);

    let (token, sid) = auth_session(&client, &base).await;

    // Authenticated config -> 200 with loginUrl and loginOrigin
    let cfg = client
        .get(format!("{base}/api/risu-account/config"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(cfg.status(), 200);
    let cfg_json: Value = cfg.json().await.unwrap();
    assert!(cfg_json["loginUrl"].as_str().is_some_and(|s| s.contains("/hub/login")));
    assert!(cfg_json["loginOrigin"].as_str().is_some());

    // Authenticated status -> idle & not blocking
    let st = client
        .get(format!("{base}/api/risu-account/status"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(st.status(), 200);
    let st_json: Value = st.json().await.unwrap();
    assert_eq!(st_json["state"], "idle");
    assert_eq!(st_json["blocking"], false);

    // Invalid token format -> 400
    let bad_tok = client
        .post(format!("{base}/api/risu-account/prepare"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .json(&json!({ "token": "bad tok" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_tok.status(), 400);

    // Blocking lock: /api/write -> 423 ACCOUNT_IMPORT_ACTIVE, while status + cancel work
    state.account_import_blocking.store(true, Ordering::SeqCst);
    assert!(state.is_account_import_blocking());

    let blocked_write = client
        .post(format!("{base}/api/write"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .header("content-type", "application/json")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked_write.status(), 423);
    let bw_json: Value = blocked_write.json().await.unwrap();
    assert_eq!(bw_json["code"], "ACCOUNT_IMPORT_ACTIVE");

    let st_locked = client
        .get(format!("{base}/api/risu-account/status"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(st_locked.status(), 200);

    let cancel_res = client
        .post(format!("{base}/api/risu-account/cancel"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(cancel_res.status(), 200);
    assert_eq!(cancel_res.json::<Value>().await.unwrap()["ok"], true);
    assert!(!state.is_account_import_blocking());

    srv.abort();
}

#[tokio::test]
async fn phase3b_ops_update_tunnel_and_termux_routes() {
    let dir = TempDir::new("ops");
    let bundled_package: Value =
        serde_json::from_str(include_str!("../../../package.json")).unwrap();
    assert_eq!(
        pocketrisu_server::ops_routes::get_current_version(dir.path()),
        bundled_package["version"].as_str().unwrap()
    );
    fs::write(
        dir.path().join("package.json"),
        json!({ "name": "pocketrisu", "version": "1.2.3" }).to_string(),
    )
    .unwrap();

    let (base, _addr, state, srv) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();

    // GET /api/update-check (unauthenticated)
    let upd = client
        .get(format!("{base}/api/update-check"))
        .send()
        .await
        .unwrap();
    assert_eq!(upd.status(), 200);
    let upd_json: Value = upd.json().await.unwrap();
    assert_eq!(upd_json["currentVersion"], "1.2.3");
    assert!(upd_json.get("deploymentType").and_then(|v| v.as_str()).is_some());
    assert!(upd_json.get("canSelfUpdate").and_then(|v| v.as_bool()).is_some());

    // Pre-seed SupportersCache on this isolated AppState so GET /api/supporters is deterministic offline
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    {
        let mut cache = state.supporters_cache.lock().await;
        cache.at_ms = now;
        cache.data = Some(json!({ "supporters": ["Alice", "Bob"], "tiers": [] }));
    }
    let sup = client
        .get(format!("{base}/api/supporters"))
        .send()
        .await
        .unwrap();
    assert_eq!(sup.status(), 200);
    let sup_json: Value = sup.json().await.unwrap();
    assert!(sup_json["supporters"].is_array());
    assert_eq!(sup_json["supporters"].as_array().unwrap().len(), 2);

    let (token, sid) = auth_session(&client, &base).await;

    // POST /api/self-update in non-portable directory -> 400
    let self_upd = client
        .post(format!("{base}/api/self-update"))
        .header("risu-auth", &token)
        .header("x-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(self_upd.status(), 400);
    let su_json: Value = self_upd.json().await.unwrap();
    assert!(su_json["error"]
        .as_str()
        .unwrap()
        .contains("portable"));

    // GET /api/tunnel/status & POST /api/tunnel/stop -> status "off"
    let ts = client
        .get(format!("{base}/api/tunnel/status"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(ts.status(), 200);
    assert_eq!(ts.json::<Value>().await.unwrap()["status"], "off");

    let tstop = client
        .post(format!("{base}/api/tunnel/stop"))
        .header("risu-auth", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(tstop.status(), 200);
    assert_eq!(tstop.json::<Value>().await.unwrap()["status"], "off");

    // POST /api/termux-notify
    let forwarded = client
        .post(format!("{base}/api/termux-notify"))
        .header("risu-auth", &token)
        .header("x-forwarded-for", "1.2.3.4")
        .json(&json!({ "title": "hi", "content": "test" }))
        .send()
        .await
        .unwrap();
    assert_eq!(forwarded.status(), 403);

    let local_termux = client
        .post(format!("{base}/api/termux-notify"))
        .header("risu-auth", &token)
        .json(&json!({ "title": "hi", "content": "test" }))
        .send()
        .await
        .unwrap();
    assert_eq!(local_termux.status(), 503);

    srv.abort();
}

#[tokio::test]
async fn phase3b_https_tls_load_and_serve() {
    let empty_dir = TempDir::new("tls-missing");
    assert!(
        try_load_tls_acceptor(empty_dir.path()).is_none(),
        "missing cert dir should fall back to HTTP"
    );

    let corrupt_dir = TempDir::new("tls-corrupt");
    let cert_subdir = corrupt_dir.path().join(SSL_CERT_REL_DIR);
    fs::create_dir_all(&cert_subdir).unwrap();
    fs::write(cert_subdir.join("server.key"), b"not a pem key").unwrap();
    fs::write(cert_subdir.join("server.crt"), b"not a pem cert").unwrap();
    assert!(
        try_load_tls_acceptor(corrupt_dir.path()).is_none(),
        "corrupt PEM should fall back cleanly"
    );

    let valid_dir = TempDir::new("tls-valid");
    let valid_cert_dir = valid_dir.path().join(SSL_CERT_REL_DIR);
    fs::create_dir_all(&valid_cert_dir).unwrap();
    let (key_pem, cert_pem, cert_der) = generate_self_signed_localhost_pem();
    fs::write(valid_cert_dir.join("server.key"), key_pem).unwrap();
    fs::write(valid_cert_dir.join("server.crt"), cert_pem).unwrap();

    let acceptor =
        try_load_tls_acceptor(valid_dir.path()).expect("valid self-signed cert should load");

    let state = AppState::init_with_https(valid_dir.path().to_path_buf(), None, 0, true)
        .expect("init AppState https");
    assert!(state.https_mode);

    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = build_router(state);

    let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
    let srv_handle = tokio::spawn(async move {
        serve_https(listener, acceptor, app, async move {
            let _ = (&mut rx).await;
        })
        .await
    });

    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from(cert_der))
        .expect("add root cert");
    let client_cfg =
        rustls::ClientConfig::builder_with_provider(Arc::new(rustls_rustcrypto::provider()))
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_cfg));

    let tcp = TcpStream::connect(addr).await.expect("connect");
    let server_name = ServerName::try_from("localhost").expect("server name");
    let mut tls = connector.connect(server_name, tcp).await.expect("tls connect");

    tls.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write");
    tls.flush().await.expect("flush");

    let mut resp = Vec::new();
    tls.read_to_end(&mut resp).await.expect("read");
    let resp_str = String::from_utf8_lossy(&resp);
    assert!(
        resp_str.starts_with("HTTP/1.1 200"),
        "expected 200 response, got: {resp_str}"
    );
    assert!(
        resp_str.contains("\"status\":\"ok\""),
        "expected healthz ok JSON, got: {resp_str}"
    );

    let _ = tx.send(());
    let srv_res = srv_handle.await.expect("join server");
    assert!(srv_res.is_ok(), "serve_https failed: {srv_res:?}");
}
