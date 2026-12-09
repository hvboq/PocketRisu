use crate::config::ENV_BACKEND_CA_CERT;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio_tungstenite::Connector;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProbeOutcome {
    Compatible {
        #[serde(rename = "authStatus")]
        auth_status: String,
        #[serde(rename = "latencyMs")]
        latency_ms: u64,
        detail: String,
    },
    LimitedRustBackend {
        #[serde(rename = "statusCode")]
        status_code: u16,
        #[serde(rename = "latencyMs")]
        latency_ms: u64,
        detail: String,
    },
    Incompatible {
        #[serde(rename = "statusCode")]
        status_code: u16,
        #[serde(rename = "latencyMs")]
        latency_ms: u64,
        detail: String,
    },
    Unreachable {
        reason: String,
        #[serde(rename = "latencyMs")]
        latency_ms: u64,
        detail: String,
    },
}

impl ProbeOutcome {
    pub fn is_compatible(&self) -> bool {
        matches!(self, ProbeOutcome::Compatible { .. })
    }
}

#[derive(Debug, Deserialize)]
struct TestAuthPayload {
    status: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HealthzPayload {
    status: Option<String>,
}

pub(crate) struct BackendCa {
    pub(crate) certificate: reqwest::Certificate,
    pub(crate) websocket_connector: Connector,
}

pub(crate) fn load_backend_ca(path: &Path) -> Result<BackendCa, String> {
    let pem = std::fs::read(path).map_err(|err| {
        format!(
            "Failed to read custom CA certificate '{}': {err}",
            path.display()
        )
    })?;
    let parse_error = |err: String| {
        format!(
            "Failed to parse PEM CA certificate '{}': {err}",
            path.display()
        )
    };
    let certificate =
        reqwest::Certificate::from_pem(&pem).map_err(|err| parse_error(err.to_string()))?;
    let websocket_connector = build_websocket_connector(&pem).map_err(parse_error)?;
    Ok(BackendCa {
        certificate,
        websocket_connector,
    })
}

#[cfg(windows)]
fn build_websocket_connector(pem: &[u8]) -> Result<Connector, String> {
    let cert = native_tls::Certificate::from_pem(pem).map_err(|err| err.to_string())?;
    let mut builder = native_tls::TlsConnector::builder();
    builder.add_root_certificate(cert);
    builder
        .build()
        .map(Connector::NativeTls)
        .map_err(|err| err.to_string())
}

#[cfg(not(windows))]
fn build_websocket_connector(pem: &[u8]) -> Result<Connector, String> {
    use rustls::pki_types::{pem::PemObject, CertificateDer};

    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(pem) {
        roots
            .add(cert.map_err(|err| err.to_string())?)
            .map_err(|err| err.to_string())?;
    }
    if roots.is_empty() {
        return Err("no certificates found in PEM".into());
    }
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Connector::Rustls(std::sync::Arc::new(config)))
}

pub fn load_custom_ca_cert(path: &Path) -> Result<reqwest::Certificate, String> {
    load_backend_ca(path).map(|ca| ca.certificate)
}

pub(crate) fn load_backend_ca_from_env() -> Result<Option<BackendCa>, String> {
    let Ok(raw) = std::env::var(ENV_BACKEND_CA_CERT) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    load_backend_ca(Path::new(trimmed)).map(Some)
}

pub fn load_custom_ca_cert_from_env() -> Result<Option<reqwest::Certificate>, String> {
    load_backend_ca_from_env().map(|ca| ca.map(|ca| ca.certificate))
}

pub fn build_probe_client_with_ca(
    timeout: Duration,
    ca_cert: Option<reqwest::Certificate>,
) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none());
    if let Some(cert) = ca_cert {
        builder = builder.add_root_certificate(cert);
    }
    builder
        .build()
        .map_err(|err| format!("Failed to construct HTTP probe client: {err}"))
}

pub fn build_probe_client(timeout: Duration) -> Result<reqwest::Client, String> {
    let ca_cert = load_custom_ca_cert_from_env()?;
    build_probe_client_with_ca(timeout, ca_cert)
}

pub async fn probe_backend(client: &reqwest::Client, base_url: &str) -> ProbeOutcome {
    let base = base_url.trim_end_matches('/');
    let auth_url = format!("{base}/api/test_auth");
    let started = Instant::now();

    let response = match client.get(&auth_url).send().await {
        Ok(resp) => resp,
        Err(err) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            let (reason, detail) = classify_reqwest_error(&err, base);
            return ProbeOutcome::Unreachable {
                reason,
                latency_ms,
                detail,
            };
        }
    };

    let status = response.status();
    let status_code = status.as_u16();
    let latency_ms = started.elapsed().as_millis() as u64;

    if status.is_success() {
        match response.json::<TestAuthPayload>().await {
            Ok(payload) => {
                if let Some(auth_status) = payload.status {
                    if matches!(auth_status.as_str(), "unset" | "incorrect" | "success") {
                        let detail = match auth_status.as_str() {
                            "unset" => "Connected to PocketRisu backend (first-time password setup required).".to_string(),
                            "incorrect" => "Connected to PocketRisu backend (password login required).".to_string(),
                            _ => "Connected to PocketRisu backend.".to_string(),
                        };
                        return ProbeOutcome::Compatible {
                            auth_status,
                            latency_ms,
                            detail,
                        };
                    }
                }
                return ProbeOutcome::Incompatible {
                    status_code,
                    latency_ms,
                    detail: format!(
                        "Endpoint {auth_url} returned HTTP {status_code}, but the JSON payload did not match PocketRisu's auth handshake."
                    ),
                };
            }
            Err(_) => {
                return ProbeOutcome::Incompatible {
                    status_code,
                    latency_ms,
                    detail: format!(
                        "Endpoint {auth_url} returned HTTP {status_code}, but the body was not valid PocketRisu JSON."
                    ),
                };
            }
        }
    }

    if status_code == 404 {
        // Distinguish the limited prototype Rust server (which only exposes /healthz + static dist)
        // from an arbitrary 404 endpoint so users receive actionable setup guidance.
        let healthz_url = format!("{base}/healthz");
        if let Ok(health_resp) = client.get(&healthz_url).send().await {
            if health_resp.status().is_success() {
                if let Ok(health) = health_resp.json::<HealthzPayload>().await {
                    if health.status.as_deref() == Some("ok") {
                        return ProbeOutcome::LimitedRustBackend {
                            status_code,
                            latency_ms,
                            detail: format!(
                                "{base} answered /healthz with {{\"status\":\"ok\"}}, but /api/test_auth returned HTTP 404. \
                                 The prototype Rust server does not implement PocketRisu's application API (auth, SQLite storage, assets, proxy) yet. \
                                 Connect PocketRisu Desktop to a full PocketRisu backend such as server/node/server.cjs."
                            ),
                        };
                    }
                }
            }
        }
    }

    ProbeOutcome::Incompatible {
        status_code,
        latency_ms,
        detail: format!(
            "Server at {base} responded to /api/test_auth with HTTP {status_code}. Expected a PocketRisu backend returning HTTP 200."
        ),
    }
}

fn classify_reqwest_error(err: &reqwest::Error, base_url: &str) -> (String, String) {
    if err.is_timeout() {
        return (
            "timeout".to_string(),
            format!("Timed out waiting for PocketRisu backend at {base_url}."),
        );
    }
    if err.is_connect() {
        return (
            "connection_refused".to_string(),
            format!(
                "Could not connect to PocketRisu backend at {base_url}. Make sure the server is running and listening on that address."
            ),
        );
    }
    (
        "network_error".to_string(),
        format!("Request to {base_url} failed: {err}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const TEST_CA_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIDITCCAgmgAwIBAgIUaFOmS1TOkFlWzXGMMqHidDsCmLAwDQYJKoZIhvcNAQEL
BQAwIDEeMBwGA1UEAwwVcG9ja2V0cmlzdS10ZXN0LmxvY2FsMB4XDTI2MTIwNDA4
NTg0MFoXDTM2MTIwMTA4NTg0MFowIDEeMBwGA1UEAwwVcG9ja2V0cmlzdS10ZXN0
LmxvY2FsMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAtWi0vlfrPZN5
ws8+TrjR2KR7FyGmrEVG/88KeHEWoJrwlu5SehFqoCtneKzx8EZ//VodBNHBpFKR
UN8fCQ/8qfNVuFElBEZStonNQvRyYa9+H/W1omasBff+OXYQ3qf3QhyFEiHWzMM3
VcAZxd01/Iup/x1UtNYjvQ8mk6JU8H227azNpKjQbipw07BSNVN5O/J8ZvdajXnw
HAFWed98z69DXU37cYic54GotQR5IWV2WfEO1AtrZIV8GZ45Vkl45CtDaATtRbqe
BKQqdZCzI5fzpBkWjm/jSLzKCQVZolmaPAA1BSSR3DpXovwFRIniyxkW4BpG90oC
jWgugZGPvwIDAQABo1MwUTAdBgNVHQ4EFgQU5NYVJQHQgjPIMoEPJ/CMOqhoirow
HwYDVR0jBBgwFoAU5NYVJQHQgjPIMoEPJ/CMOqhoirowDwYDVR0TAQH/BAUwAwEB
/zANBgkqhkiG9w0BAQsFAAOCAQEATPs2RIyaWCqXv7qgh0idjnaDYjPtR1CC1fJ4
4Oqx09dABufMK1wA5X7i2X/Rc0usWaqieuqA98vg5fbS4i8xKkU1EGrYG0JuIYSQ
qAP/bwdJVKwQHLIJqeODV27YN+Ou+pB/eRndIgZtGq0DAUQ/TdmGOFzLqKy66gkI
IENyrdOQjVklOvkbfUZAumMN0rwxCsQpn4I+OV9fePsPlTS1TdWeynJMop7PK1Lt
FKVtv8xGNsAAHjsw7luGngVPrawuX8GZ55m/GTRoCgTFVCN2rjNqHbWfODdTY0su
20ogQqRkGwSumYZ/hhq60dQT5aeKJ7ySDWlpK1CqaWsjGm9fbg==
-----END CERTIFICATE-----
";

    #[test]
    fn loads_valid_pem_ca_cert_and_rejects_missing_or_invalid_files() {
        let dir = tempfile::tempdir().unwrap();
        let valid_path = dir.path().join("ca.pem");
        fs::write(&valid_path, TEST_CA_PEM).unwrap();

        let cert = load_custom_ca_cert(&valid_path).expect("valid PEM should parse");
        build_probe_client_with_ca(Duration::from_secs(4), Some(cert))
            .expect("client with custom CA should build");

        let missing_err = load_custom_ca_cert(&dir.path().join("missing.pem")).unwrap_err();
        assert!(missing_err.contains("Failed to read custom CA certificate"));

        let invalid_path = dir.path().join("bad.pem");
        fs::write(&invalid_path, "not a pem certificate").unwrap();
        let invalid_err = load_custom_ca_cert(&invalid_path).unwrap_err();
        assert!(invalid_err.contains("Failed to parse PEM CA certificate"));
    }
}
