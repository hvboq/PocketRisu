use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use url::Url;

pub const DEFAULT_BACKEND_URL: &str = "http://127.0.0.1:6001";
pub const ENV_BACKEND_URL: &str = "POCKETRISU_BACKEND_URL";
pub const ENV_CONFIG_DIR: &str = "POCKETRISU_DESKTOP_CONFIG_DIR";
pub const ENV_WEBVIEW_DATA_DIR: &str = "POCKETRISU_DESKTOP_WEBVIEW_DATA_DIR";
pub const ENV_BRIDGE_PORT: &str = "POCKETRISU_DESKTOP_BRIDGE_PORT";
pub const ENV_BRIDGE_ADDR_FILE: &str = "POCKETRISU_DESKTOP_BRIDGE_ADDR_FILE";

const CONFIG_FILENAME: &str = "backend.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BackendConfig {
    pub backend_url: String,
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

    let parsed = Url::parse(trimmed)
        .map_err(|err| format!("Invalid backend URL '{trimmed}': {err}"))?;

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

pub fn config_file_path(config_dir: &Path) -> PathBuf {
    config_dir.join(CONFIG_FILENAME)
}

pub fn load_saved_config(config_dir: &Path) -> Option<BackendConfig> {
    let path = config_file_path(config_dir);
    let raw = fs::read_to_string(path).ok()?;
    let parsed: BackendConfig = serde_json::from_str(&raw).ok()?;
    let normalized = validate_and_normalize_backend_url(&parsed.backend_url).ok()?;
    Some(BackendConfig {
        backend_url: normalized,
    })
}

pub fn save_config(config_dir: &Path, backend_url: &str) -> Result<BackendConfig, String> {
    let normalized = validate_and_normalize_backend_url(backend_url)?;
    fs::create_dir_all(config_dir).map_err(|err| {
        format!(
            "Failed to create config directory '{}': {err}",
            config_dir.display()
        )
    })?;

    let cfg = BackendConfig {
        backend_url: normalized,
    };
    let serialized = serde_json::to_string_pretty(&cfg)
        .map_err(|err| format!("Failed to serialize backend config: {err}"))?;

    let path = config_file_path(config_dir);
    fs::write(&path, format!("{serialized}\n")).map_err(|err| {
        format!(
            "Failed to write backend config '{}': {err}",
            path.display()
        )
    })?;

    Ok(cfg)
}

pub fn remove_saved_config(config_dir: &Path) -> Result<(), String> {
    let path = config_file_path(config_dir);
    if path.exists() {
        fs::remove_file(&path).map_err(|err| {
            format!(
                "Failed to remove backend config '{}': {err}",
                path.display()
            )
        })?;
    }
    Ok(())
}

pub fn resolve_backend_config(
    config_dir: &Path,
    env_override_raw: Option<&str>,
) -> ResolvedBackendConfig {
    let saved_url = load_saved_config(config_dir).map(|c| c.backend_url);
    let env_override = env_override_raw
        .and_then(|raw| validate_and_normalize_backend_url(raw).ok());

    if let Some(ref url) = env_override {
        return ResolvedBackendConfig {
            backend_url: url.clone(),
            source: ConfigSource::Env,
            env_override,
            saved_url,
        };
    }

    if let Some(ref url) = saved_url {
        return ResolvedBackendConfig {
            backend_url: url.clone(),
            source: ConfigSource::Saved,
            env_override: None,
            saved_url,
        };
    }

    ResolvedBackendConfig {
        backend_url: DEFAULT_BACKEND_URL.to_string(),
        source: ConfigSource::Default,
        env_override: None,
        saved_url: None,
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
    fn resolves_env_saved_default_precedence() {
        let dir = tempfile::tempdir().unwrap();

        let default_res = resolve_backend_config(dir.path(), None);
        assert_eq!(default_res.source, ConfigSource::Default);
        assert_eq!(default_res.backend_url, DEFAULT_BACKEND_URL);

        save_config(dir.path(), "http://127.0.0.1:6123/").unwrap();
        let saved_res = resolve_backend_config(dir.path(), None);
        assert_eq!(saved_res.source, ConfigSource::Saved);
        assert_eq!(saved_res.backend_url, "http://127.0.0.1:6123");

        let env_res = resolve_backend_config(dir.path(), Some("http://127.0.0.1:6999/"));
        assert_eq!(env_res.source, ConfigSource::Env);
        assert_eq!(env_res.backend_url, "http://127.0.0.1:6999");
        assert_eq!(env_res.saved_url.as_deref(), Some("http://127.0.0.1:6123"));

        remove_saved_config(dir.path()).unwrap();
        let after_reset = resolve_backend_config(dir.path(), None);
        assert_eq!(after_reset.source, ConfigSource::Default);
    }
}
