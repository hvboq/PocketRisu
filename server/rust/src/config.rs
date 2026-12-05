use std::ffi::OsString;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};

pub const DEFAULT_PORT: u16 = 6001;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub port: u16,
    pub dist: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: default_port_from_env(),
            dist: None,
        }
    }
}

pub fn default_port_from_env() -> u16 {
    if let Ok(raw) = std::env::var("PORT") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if let Ok(p) = trimmed.parse::<u16>() {
                return p;
            }
        }
    }
    DEFAULT_PORT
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
        Self::parse_args_os(args.into_iter().map(|s| OsString::from(s.as_ref())))
    }

    /// Parses OS-native CLI arguments without panicking on non-UTF-8 paths.
    /// Returns `Ok(None)` when help was requested.
    pub fn parse_args_os<I, S>(args: I) -> Result<Option<Self>, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let mut port_override: Option<u16> = None;
        let mut dist: Option<PathBuf> = None;
        let mut iter = args.into_iter();

        while let Some(raw) = iter.next() {
            let raw_os: OsString = raw.into();
            let Some(arg) = raw_os.to_str() else {
                return Err(format!("unknown argument: {}", raw_os.to_string_lossy()));
            };
            if arg == "-h" || arg == "--help" {
                return Ok(None);
            }
            if arg == "--port" {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing value for --port".to_string())?;
                let value_os: OsString = value.into();
                let value_str = value_os
                    .to_str()
                    .ok_or_else(|| format!("invalid --port value: {}", value_os.to_string_lossy()))?;
                port_override = Some(parse_port(value_str)?);
                continue;
            }
            if let Some(value) = arg.strip_prefix("--port=") {
                port_override = Some(parse_port(value)?);
                continue;
            }
            if arg == "--dist" {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing value for --dist".to_string())?;
                let value_os: OsString = value.into();
                if value_os.is_empty() {
                    return Err("--dist value must not be empty".to_string());
                }
                dist = Some(PathBuf::from(value_os));
                continue;
            }
            if let Some(value) = arg.strip_prefix("--dist=") {
                dist = Some(parse_dist(value)?);
                continue;
            }
            return Err(format!("unknown argument: {arg}"));
        }

        Ok(Some(Self {
            port: port_override.unwrap_or_else(default_port_from_env),
            dist,
        }))
    }
}

pub fn usage() -> &'static str {
    "Usage: pocketrisu-server [--port <PORT>] [--dist <DIR>]\n\
     \n\
     Options:\n\
       --port <PORT>  TCP port on 127.0.0.1 (default: PORT env or 6001; 0 for ephemeral)\n\
       --dist <DIR>   Explicit prebuilt static dist directory to serve (default: <cwd>/dist if present)\n\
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

pub fn resolve_dist_dir(explicit: Option<&Path>, cwd: &Path) -> Result<Option<PathBuf>, String> {
    if let Some(p) = explicit {
        validate_dist_dir(p)?;
        return Ok(Some(p.to_path_buf()));
    }
    let default_dist = cwd.join("dist");
    if default_dist.is_dir() {
        Ok(Some(default_dist))
    } else {
        Ok(None)
    }
}

pub fn is_canonical_path(path: &str) -> bool {
    let Some(path) = path.strip_prefix('/') else {
        return false;
    };
    if path.is_empty() {
        return true;
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    let mut segments = path.split('/');
    let first = segments.next().unwrap_or_default();
    if ["api", "healthz", "proxy", "proxy2", "hub-proxy", "proxy-stream-jobs"]
        .iter()
        .any(|name| first.eq_ignore_ascii_case(name))
    {
        return false;
    }
    std::iter::once(first).chain(segments).all(|part| {
        !part.is_empty()
            && !part.starts_with('.')
            && !part.ends_with('.')
            && part.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'@' | b'+' | b'~')
            })
    })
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
