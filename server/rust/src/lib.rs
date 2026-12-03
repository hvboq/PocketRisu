use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, any_service, get};
use axum::Router;
use tower_http::services::ServeDir;

pub const DEFAULT_PORT: u16 = 16177;

const HEALTHZ_BODY: &str = "{\"status\":\"ok\"}\n";
const NOT_FOUND_BODY: &str = "{\"error\":\"not found\"}\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub port: u16,
    pub dist: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            dist: None,
        }
    }
}

impl Config {
    /// Always binds strictly to IPv4 loopback (`127.0.0.1`).
    pub fn bind_addr(&self) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.port))
    }

    /// Parses CLI arguments. Returns `Ok(None)` when help was requested.
    pub fn parse_args<I, S>(args: I) -> Result<Option<Self>, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut config = Self::default();
        let mut iter = args.into_iter();

        while let Some(raw) = iter.next() {
            let arg = raw.as_ref();
            if arg == "-h" || arg == "--help" {
                return Ok(None);
            }
            if arg == "--port" {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing value for --port".to_string())?;
                config.port = parse_port(value.as_ref())?;
                continue;
            }
            if let Some(value) = arg.strip_prefix("--port=") {
                config.port = parse_port(value)?;
                continue;
            }
            if arg == "--dist" {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing value for --dist".to_string())?;
                config.dist = Some(parse_dist(value.as_ref())?);
                continue;
            }
            if let Some(value) = arg.strip_prefix("--dist=") {
                config.dist = Some(parse_dist(value)?);
                continue;
            }
            return Err(format!("unknown argument: {arg}"));
        }

        Ok(Some(config))
    }
}

pub fn usage() -> &'static str {
    "Usage: pocketrisu-server [--port <PORT>] [--dist <DIR>]\n\
     \n\
     Options:\n\
       --port <PORT>  TCP port on 127.0.0.1 (default: 16177; 0 for ephemeral)\n\
       --dist <DIR>   Explicit prebuilt static dist directory to serve\n\
       -h, --help     Show this help message\n"
}

pub fn validate_dist_dir(path: &Path) -> Result<(), String> {
    let meta =
        std::fs::metadata(path).map_err(|err| format!("--dist path is not accessible: {err}"))?;
    if !meta.is_dir() {
        return Err("--dist path must be a directory".to_string());
    }
    Ok(())
}

pub fn build_router(dist: Option<&Path>) -> Router {
    // Register /healthz and /api/* before any static fallback so static files
    // can never shadow health checks or fake unported API responses.
    let router = Router::new()
        .route("/healthz", get(healthz))
        .route("/api", any(api_not_found))
        .route("/api/", any(api_not_found))
        .route("/api/{*path}", any(api_not_found));

    match dist {
        Some(dir) => router.fallback_service(
            any_service(ServeDir::new(dir)).layer(middleware::from_fn(require_canonical_path)),
        ),
        None => router,
    }
}

async fn require_canonical_path(request: Request, next: Next) -> Response {
    let path = request.uri().path();
    if is_canonical_path(path) {
        next.run(request).await
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

fn is_canonical_path(path: &str) -> bool {
    let Some(path) = path.strip_prefix('/') else {
        return false;
    };
    if path.is_empty() {
        return true;
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    let mut segments = path.split('/');
    let first = segments.next().unwrap_or_default();
    if ["api", "healthz"]
        .iter()
        .any(|name| first.eq_ignore_ascii_case(name))
    {
        return false;
    }
    // Accept Vite's portable filenames only. Avoid normalization aliases
    // before ServeDir interprets the path using host filesystem rules.
    std::iter::once(first).chain(segments).all(|part| {
        !part.is_empty()
            && !part.starts_with('.')
            && !part.ends_with('.')
            && part.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'@' | b'+' | b'~')
            })
    })
}

async fn healthz() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from(HEALTHZ_BODY),
    )
}

async fn api_not_found() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from(NOT_FOUND_BODY),
    )
}

fn parse_port(value: &str) -> Result<u16, String> {
    value
        .parse::<u16>()
        .map_err(|_| format!("invalid --port value: {value}"))
}

fn parse_dist(value: &str) -> Result<PathBuf, String> {
    if value.is_empty() {
        return Err("--dist value must not be empty".to_string());
    }
    Ok(PathBuf::from(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_port_and_dist_forms() {
        let cfg = Config::parse_args(["--port", "18080", "--dist", "synthetic-dist"])
            .expect("valid args")
            .expect("not help");
        assert_eq!(cfg.port, 18080);
        assert_eq!(cfg.dist, Some(PathBuf::from("synthetic-dist")));

        let cfg_eq = Config::parse_args(["--port=0", "--dist=other-dist"])
            .expect("valid = args")
            .expect("not help");
        assert_eq!(cfg_eq.port, 0);
        assert_eq!(cfg_eq.dist, Some(PathBuf::from("other-dist")));
    }

    #[test]
    fn help_returns_none() {
        assert_eq!(Config::parse_args(["--help"]), Ok(None));
        assert_eq!(Config::parse_args(["-h"]), Ok(None));
    }

    #[test]
    fn rejects_invalid_args() {
        assert!(Config::parse_args(["--host", "0.0.0.0"]).is_err());
        assert!(Config::parse_args(["--port"]).is_err());
        assert!(Config::parse_args(["--port", "abc"]).is_err());
        assert!(Config::parse_args(["--port", "70000"]).is_err());
        assert!(Config::parse_args(["--dist"]).is_err());
        assert!(Config::parse_args(["--dist="]).is_err());
    }
}
