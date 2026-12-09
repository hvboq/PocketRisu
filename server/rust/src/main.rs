use std::io::Write;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;

use pocketrisu_server::{build_router, resolve_dist_dir, usage, AppState, Config};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> ExitCode {
    let config = match Config::parse_args_os(std::env::args_os().skip(1)) {
        Ok(Some(cfg)) => cfg,
        Ok(None) => {
            print!("{}", usage());
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("error: {err}\n\n{}", usage());
            return ExitCode::from(2);
        }
    };

    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(err) => {
            eprintln!("error: failed to get current working directory: {err}");
            return ExitCode::FAILURE;
        }
    };

    let dist_dir = match resolve_dist_dir(config.dist.as_deref(), &cwd) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let tls_acceptor = pocketrisu_server::tls::try_load_tls_acceptor(&cwd);
    let https_mode = tls_acceptor.is_some();

    let listener = match TcpListener::bind(config.bind_addr()).await {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("error: failed to bind {}: {err}", config.bind_addr());
            return ExitCode::FAILURE;
        }
    };

    let local_addr = match listener.local_addr() {
        Ok(addr) => addr,
        Err(err) => {
            eprintln!("error: failed to read listen address: {err}");
            return ExitCode::FAILURE;
        }
    };

    let state = match AppState::init_with_https(cwd, dist_dir, local_addr.port(), https_mode) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error: failed to initialize backend state: {err}");
            return ExitCode::FAILURE;
        }
    };

    if https_mode {
        println!("listening on https://{local_addr}");
        println!("[Server] HTTPS server is running.");
        println!("[Server] https://localhost:{}/", local_addr.port());
    } else {
        println!("listening on http://{local_addr}");
        println!("[Server] HTTP server is running.");
        println!("[Server] http://localhost:{}/", local_addr.port());
    }
    let _ = std::io::stdout().flush();

    let app = build_router(Arc::clone(&state));
    let shutdown_state = Arc::clone(&state);
    let wal_state = Arc::clone(&state);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(5 * 60));
        interval.tick().await;
        loop {
            interval.tick().await;
            if let Ok(db) = wal_state.db.lock() {
                let _ = db.checkpoint_wal("TRUNCATE");
            }
        }
    });
    let ps_state = Arc::clone(&state);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(
            pocketrisu_server::proxy_stream::PROXY_STREAM_GC_INTERVAL_MS,
        ));
        interval.tick().await;
        loop {
            interval.tick().await;
            ps_state.proxy_streams.gc_tick();
        }
    });

    let shutdown_fut = async move {
        let sig = shutdown_signal().await;
        println!("[Server] Received {sig}, flushing pending data...");
        let _ = std::io::stdout().flush();
        shutdown_state.shutdown_flush().await;
    };

    let serve_result: Result<(), String> = if let Some(acceptor) = tls_acceptor {
        pocketrisu_server::tls::serve_https(listener, acceptor, app, shutdown_fut).await
    } else {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown_fut)
        .await
        .map_err(|e| e.to_string())
    };

    if let Err(err) = serve_result {
        eprintln!("error: server failed: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

async fn shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut sighup = signal(SignalKind::hangup()).expect("install SIGHUP handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => "SIGINT",
            _ = sigterm.recv() => "SIGTERM",
            _ = sighup.recv() => "SIGHUP",
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "SIGINT"
    }
}
