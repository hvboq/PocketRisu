use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use url::Url;

pub const DEFAULT_BACKEND_URL: &str = "http://127.0.0.1:6001";
pub const ENV_BACKEND_URL: &str = "POCKETRISU_BACKEND_URL";
pub const ENV_CONFIG_DIR: &str = "POCKETRISU_DESKTOP_CONFIG_DIR";
pub const ENV_WEBVIEW_DATA_DIR: &str = "POCKETRISU_DESKTOP_WEBVIEW_DATA_DIR";
pub const ENV_BRIDGE_PORT: &str = "POCKETRISU_DESKTOP_BRIDGE_PORT";
pub const ENV_BRIDGE_ADDR_FILE: &str = "POCKETRISU_DESKTOP_BRIDGE_ADDR_FILE";

const CONFIG_FILENAME: &str = "backend.json";

/// Stable non-privileged loopback port band below the IANA/Windows ephemeral port range (49152..65535).
pub const STABLE_ORIGIN_PORT_BASE: u16 = 31_000;
pub const STABLE_ORIGIN_PORT_SPAN: u16 = 16_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BackendConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub backend_ports: BTreeMap<String, u16>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSource {
    Env,
    Saved,
    Default,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedBackendConfig {
    pub backend_url: String,
    pub source: ConfigSource,
    pub env_override: Option<String>,
    pub saved_url: Option<String>,
    pub backend_ports: BTreeMap<String, u16>,
}

/// Validates and normalizes a self-hosted PocketRisu backend base URL.
///
/// Accepts `http://` and `https://` URLs with a valid host, optional port, and optional
/// base path (trailing slashes stripped). Rejects embedded credentials, query strings,
/// and URL fragments.
pub fn validate_and_normalize_backend_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Backend URL cannot be empty.".to_string());
    }

    let parsed =
        Url::parse(trimmed).map_err(|err| format!("Invalid backend URL '{trimmed}': {err}"))?;

    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "Unsupported URL scheme '{other}'. Use http:// or https://."
            ));
        }
    }

    if parsed.host_str().is_none() {
        return Err("Backend URL must include a hostname or IP address.".to_string());
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Backend URL must not include embedded credentials.".to_string());
    }

    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("Backend URL must not include a query string or fragment.".to_string());
    }

    let mut normalized = parsed.to_string();
    while normalized.ends_with('/') {
        normalized.pop();
    }

    Ok(normalized)
}

/// Stable 64-bit FNV-1a hash used to derive deterministic per-backend origin ports and cookie namespaces.
fn fnv1a_64(input: &str) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut hash = OFFSET_BASIS;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// Returns the deterministic preferred loopback port for a normalized backend URL.
pub fn deterministic_port_for_backend(normalized_backend_url: &str) -> u16 {
    let offset = (fnv1a_64(normalized_backend_url) % u64::from(STABLE_ORIGIN_PORT_SPAN)) as u16;
    STABLE_ORIGIN_PORT_BASE + offset
}

/// Returns the deterministic per-backend cookie name prefix (`__pr_<16hex>_`).
///
/// RFC 6265 scopes browser cookies by host rather than port, so prefixing cookies per backend
/// guarantees session cookies from one self-hosted server can never be forwarded to another.
pub fn backend_cookie_prefix(normalized_backend_url: &str) -> String {
    format!("__pr_{:016x}_", fnv1a_64(normalized_backend_url))
}

pub fn config_file_path(config_dir: &Path) -> PathBuf {
    config_dir.join(CONFIG_FILENAME)
}

pub fn load_saved_config(config_dir: &Path) -> Option<BackendConfig> {
    let path = config_file_path(config_dir);
    let raw = fs::read_to_string(path).ok()?;
    let parsed: BackendConfig = serde_json::from_str(&raw).ok()?;
    let normalized = parsed
        .backend_url
        .as_deref()
        .map(validate_and_normalize_backend_url)
        .transpose()
        .ok()?;
    let mut normalized_ports = BTreeMap::new();
    for (url_key, port) in parsed.backend_ports {
        if port >= 1024 {
            if let Ok(clean_key) = validate_and_normalize_backend_url(&url_key) {
                normalized_ports.insert(clean_key, port);
            }
        }
    }
    Some(BackendConfig {
        backend_url: normalized,
        backend_ports: normalized_ports,
    })
}

fn write_config_file(config_dir: &Path, cfg: &BackendConfig) -> Result<(), String> {
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fs::create_dir_all(config_dir).map_err(|err| {
        format!(
            "Failed to create config directory '{}': {err}",
            config_dir.display()
        )
    })?;

    let serialized = serde_json::to_string_pretty(cfg)
        .map_err(|err| format!("Failed to serialize backend config: {err}"))?;
    let payload = format!("{serialized}\n");

    let path = config_file_path(config_dir);
    let pid = std::process::id();
    let (tmp_path, mut tmp_file) = loop {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = config_dir.join(format!("{CONFIG_FILENAME}.tmp.{pid}.{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "Failed to create temporary backend config '{}': {err}",
                    candidate.display()
                ));
            }
        }
    };

    let write_result = (|| -> std::io::Result<()> {
        tmp_file.write_all(payload.as_bytes())?;
        tmp_file.sync_all()?;
        Ok(())
    })();
    drop(tmp_file);

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed to write temporary backend config '{}': {err}",
            tmp_path.display()
        ));
    }

    if let Err(err) = fs::rename(&tmp_path, &path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed to write backend config '{}': {err}",
            path.display()
        ));
    }

    Ok(())
}

pub fn save_config(config_dir: &Path, backend_url: &str) -> Result<BackendConfig, String> {
    let normalized = validate_and_normalize_backend_url(backend_url)?;
    let existing_ports = load_saved_config(config_dir)
        .map(|c| c.backend_ports)
        .unwrap_or_default();

    let cfg = BackendConfig {
        backend_url: Some(normalized),
        backend_ports: existing_ports,
    };
    write_config_file(config_dir, &cfg)?;
    Ok(cfg)
}

/// Persists a backend's stable loopback port without altering the saved active `backend_url`.
pub fn persist_backend_port(config_dir: &Path, backend_url: &str, port: u16) -> Result<(), String> {
    let normalized = validate_and_normalize_backend_url(backend_url)?;
    let mut cfg = load_saved_config(config_dir).unwrap_or_else(|| BackendConfig {
        backend_url: None,
        backend_ports: BTreeMap::new(),
    });
    if cfg.backend_ports.get(&normalized).copied() == Some(port) {
        return Ok(());
    }
    cfg.backend_ports.insert(normalized, port);
    write_config_file(config_dir, &cfg)
}

pub fn remove_saved_config(config_dir: &Path) -> Result<(), String> {
    if let Some(mut cfg) = load_saved_config(config_dir) {
        cfg.backend_url = None;
        write_config_file(config_dir, &cfg)?;
    }
    Ok(())
}

/// Removes a reserved loopback port assignment for `backend_url` without altering `backend_url`.
pub fn remove_backend_port(config_dir: &Path, backend_url: &str) -> Result<bool, String> {
    let normalized = validate_and_normalize_backend_url(backend_url)?;
    let Some(mut cfg) = load_saved_config(config_dir) else {
        return Ok(false);
    };
    if cfg.backend_ports.remove(&normalized).is_none() {
        return Ok(false);
    }
    write_config_file(config_dir, &cfg)?;
    Ok(true)
}

pub fn resolve_backend_config(
    config_dir: &Path,
    env_override_raw: Option<&str>,
) -> ResolvedBackendConfig {
    let saved = load_saved_config(config_dir);
    let saved_url = saved.as_ref().and_then(|c| c.backend_url.clone());
    let backend_ports = saved.map(|c| c.backend_ports).unwrap_or_default();
    let env_override =
        env_override_raw.and_then(|raw| validate_and_normalize_backend_url(raw).ok());

    if let Some(ref url) = env_override {
        return ResolvedBackendConfig {
            backend_url: url.clone(),
            source: ConfigSource::Env,
            env_override,
            saved_url,
            backend_ports,
        };
    }

    if let Some(ref url) = saved_url {
        return ResolvedBackendConfig {
            backend_url: url.clone(),
            source: ConfigSource::Saved,
            env_override: None,
            saved_url,
            backend_ports,
        };
    }

    ResolvedBackendConfig {
        backend_url: DEFAULT_BACKEND_URL.to_string(),
        source: ConfigSource::Default,
        env_override: None,
        saved_url: None,
        backend_ports,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_valid_urls() {
        assert_eq!(
            validate_and_normalize_backend_url(" http://127.0.0.1:6001/ ").unwrap(),
            "http://127.0.0.1:6001"
        );
        assert_eq!(
            validate_and_normalize_backend_url("https://risu.example.com/subpath///").unwrap(),
            "https://risu.example.com/subpath"
        );
    }

    #[test]
    fn rejects_invalid_urls() {
        assert!(validate_and_normalize_backend_url("").is_err());
        assert!(validate_and_normalize_backend_url("ftp://127.0.0.1:6001").is_err());
        assert!(validate_and_normalize_backend_url("http://user:pass@127.0.0.1:6001").is_err());
        assert!(validate_and_normalize_backend_url("http://127.0.0.1:6001?foo=bar").is_err());
        assert!(validate_and_normalize_backend_url("http://127.0.0.1:6001#frag").is_err());
        assert!(validate_and_normalize_backend_url("not-a-url").is_err());
    }

    #[test]
    fn derives_stable_distinct_ports_and_cookie_prefixes() {
        let a = "http://127.0.0.1:6001";
        let b = "http://127.0.0.1:6002";

        let port_a = deterministic_port_for_backend(a);
        let port_b = deterministic_port_for_backend(b);
        assert_eq!(port_a, deterministic_port_for_backend(a));
        assert!(port_a >= STABLE_ORIGIN_PORT_BASE);
        assert!(port_a < STABLE_ORIGIN_PORT_BASE + STABLE_ORIGIN_PORT_SPAN);
        assert_ne!(port_a, port_b);

        let prefix_a = backend_cookie_prefix(a);
        let prefix_b = backend_cookie_prefix(b);
        assert_eq!(prefix_a, backend_cookie_prefix(a));
        assert!(prefix_a.starts_with("__pr_"));
        assert!(prefix_a.ends_with('_'));
        assert_ne!(prefix_a, prefix_b);
    }

    #[test]
    fn resolves_env_saved_default_precedence_and_preserves_port_map() {
        let dir = tempfile::tempdir().unwrap();

        let default_res = resolve_backend_config(dir.path(), None);
        assert_eq!(default_res.source, ConfigSource::Default);
        assert_eq!(default_res.backend_url, DEFAULT_BACKEND_URL);

        save_config(dir.path(), "http://127.0.0.1:6123/").unwrap();
        persist_backend_port(dir.path(), "http://127.0.0.1:6123", 35123).unwrap();
        save_config(dir.path(), "http://127.0.0.1:6124/").unwrap();
        persist_backend_port(dir.path(), "http://127.0.0.1:6124", 35124).unwrap();

        let saved_res = resolve_backend_config(dir.path(), None);
        assert_eq!(saved_res.source, ConfigSource::Saved);
        assert_eq!(saved_res.backend_url, "http://127.0.0.1:6124");
        assert_eq!(
            saved_res
                .backend_ports
                .get("http://127.0.0.1:6123")
                .copied(),
            Some(35123)
        );
        assert_eq!(
            saved_res
                .backend_ports
                .get("http://127.0.0.1:6124")
                .copied(),
            Some(35124)
        );

        let env_res = resolve_backend_config(dir.path(), Some("http://127.0.0.1:6999/"));
        assert_eq!(env_res.source, ConfigSource::Env);
        assert_eq!(env_res.backend_url, "http://127.0.0.1:6999");
        assert_eq!(env_res.saved_url.as_deref(), Some("http://127.0.0.1:6124"));

        remove_saved_config(dir.path()).unwrap();
        let after_reset = resolve_backend_config(dir.path(), None);
        assert_eq!(after_reset.source, ConfigSource::Default);
    }

    #[test]
    fn writes_atomically_and_removes_single_backend_port() {
        let dir = tempfile::tempdir().unwrap();

        save_config(dir.path(), "http://127.0.0.1:6123").unwrap();
        persist_backend_port(dir.path(), "http://127.0.0.1:6123", 35123).unwrap();
        persist_backend_port(dir.path(), "http://127.0.0.1:6124", 35124).unwrap();

        let leftover_temps: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftover_temps.is_empty());

        assert!(remove_backend_port(dir.path(), "http://127.0.0.1:6123/").unwrap());
        assert!(!remove_backend_port(dir.path(), "http://127.0.0.1:6123").unwrap());

        let reloaded = load_saved_config(dir.path()).unwrap();
        assert_eq!(
            reloaded.backend_url.as_deref(),
            Some("http://127.0.0.1:6123")
        );
        assert!(!reloaded.backend_ports.contains_key("http://127.0.0.1:6123"));
        assert_eq!(
            reloaded.backend_ports.get("http://127.0.0.1:6124").copied(),
            Some(35124)
        );
    }
}
