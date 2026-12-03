use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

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

pub fn build_probe_client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| format!("Failed to construct HTTP probe client: {err}"))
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
