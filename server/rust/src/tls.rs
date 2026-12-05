use std::fs;
use std::future::Future;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ConnectInfo;
use axum::Router;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

pub const SSL_CERT_REL_DIR: &str = "server/node/ssl/certificate";

pub fn try_load_tls_acceptor(cwd: &Path) -> Option<TlsAcceptor> {
    let cert_dir = cwd.join(SSL_CERT_REL_DIR);
    let key_path = cert_dir.join("server.key");
    let crt_path = cert_dir.join("server.crt");

    if !key_path.exists() || !crt_path.exists() {
        println!("[Server] No SSL certificate found, starting with HTTP");
        return None;
    }

    match load_tls_acceptor_from_paths(&crt_path, &key_path) {
        Ok(acceptor) => Some(acceptor),
        Err(err) => {
            eprintln!("[Server] SSL setup errors: {err}");
            None
        }
    }
}

fn load_tls_acceptor_from_paths(crt_path: &Path, key_path: &Path) -> Result<TlsAcceptor, String> {
    let crt_bytes = fs::read(crt_path).map_err(|e| format!("failed to read server.crt: {e}"))?;
    let key_bytes = fs::read(key_path).map_err(|e| format!("failed to read server.key: {e}"))?;

    let certs: Vec<CertificateDer<'static>> =
        rustls_pemfile::certs(&mut Cursor::new(&crt_bytes))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("failed to parse server.crt: {e}"))?;
    if certs.is_empty() {
        return Err("no certificates found in server.crt".to_string());
    }

    let key: PrivateKeyDer<'static> =
        rustls_pemfile::private_key(&mut Cursor::new(&key_bytes))
            .map_err(|e| format!("failed to parse server.key: {e}"))?
            .ok_or_else(|| "no private key found in server.key".to_string())?;

    let provider = Arc::new(rustls_rustcrypto::provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("failed to configure TLS versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("invalid TLS certificate or private key: {e}"))?;

    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

pub async fn serve_https(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    app: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (drain_tx, mut drain_rx) = tokio::sync::mpsc::channel::<()>(1);
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => {
                let _ = shutdown_tx.send(true);
                break;
            }
            accept_res = listener.accept() => {
                let (tcp_stream, remote_addr) = match accept_res {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("[Server] HTTPS accept error: {err}");
                        continue;
                    }
                };

                let acceptor = acceptor.clone();
                let app_for_conn = app.clone();
                let mut conn_shutdown = shutdown_rx.clone();
                let conn_drain = drain_tx.clone();

                tokio::spawn(async move {
                    let _conn_drain = conn_drain;
                    let tls_stream = match acceptor.accept(tcp_stream).await {
                        Ok(s) => s,
                        Err(_) => return,
                    };

                    let service = tower::service_fn(move |mut req: axum::http::Request<Incoming>| {
                        let svc = app_for_conn.clone();
                        req.extensions_mut().insert(ConnectInfo(remote_addr));
                        let req = req.map(axum::body::Body::new);
                        async move { svc.oneshot(req).await }
                    });

                    let hyper_service = TowerToHyperService::new(service);
                    let io = TokioIo::new(tls_stream);
                    let conn = http1::Builder::new()
                        .serve_connection(io, hyper_service)
                        .with_upgrades();
                    tokio::pin!(conn);

                    tokio::select! {
                        res = conn.as_mut() => {
                            let _ = res;
                        }
                        _ = conn_shutdown.changed() => {
                            conn.as_mut().graceful_shutdown();
                            let _ = conn.await;
                        }
                    }
                });
            }
        }
    }

    drop(drain_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), drain_rx.recv()).await;
    Ok(())
}
