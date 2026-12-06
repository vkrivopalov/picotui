use crate::models::*;
use crate::tokens;
use std::sync::mpsc::{Receiver, Sender};
use std::thread;
use std::time::Duration;

/// Requests that can be sent to the API worker
#[derive(Debug)]
pub enum ApiRequest {
    GetConfig,
    Login {
        username: String,
        password: String,
        remember_me: bool,
    },
    SetToken {
        auth: String,
        refresh: String,
    },
    GetClusterInfo,
    GetTiers,
    GetHealthStatus {
        http_address: String,
    },
    /// Revoke the refresh token on the server. Best-effort, no response.
    Logout,
    Shutdown,
}

/// Responses from the API worker
#[derive(Debug)]
pub enum ApiResponse {
    Config(Result<UiConfig, String>),
    Login(Result<TokenResponse, String>),
    ClusterInfo(Result<ClusterInfo, String>),
    Tiers(Result<Vec<TierInfo>, String>),
    HealthStatus(Result<Box<HealthStatus>, String>),
}

/// Session state held by the API worker.
struct Session {
    auth: Option<String>,
    refresh: Option<String>,
    /// Whether renewed tokens are written back to the tokens file
    /// (tokens loaded from disk, or login with "remember me").
    remember: bool,
}

impl Session {
    /// GET `url` with the auth token. On 401 the session is renewed once and
    /// the request retried; if renewing fails, the original 401 is returned.
    fn get(
        &mut self,
        client: &ureq::Agent,
        base_url: &str,
        url: &str,
        debug: bool,
    ) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
        let Some(token) = self.auth.clone() else {
            return client.get(url).call();
        };
        let attempt = |token: &str| {
            client
                .get(url)
                .header("Authorization", format!("Bearer {}", token))
                .call()
        };
        match attempt(&token) {
            Err(e @ ureq::Error::StatusCode(401)) if self.refresh.is_some() => {
                log_debug(debug, "  401: renewing session");
                match self.renew(client, base_url, debug) {
                    Some(token) => attempt(&token),
                    None => Err(e),
                }
            }
            other => other,
        }
    }

    /// Exchanges the refresh token for a new session via `GET /api/v1/session`.
    /// Returns the new auth token. A rejected refresh token ends the session.
    fn renew(&mut self, client: &ureq::Agent, base_url: &str, debug: bool) -> Option<String> {
        let refresh = self.refresh.clone()?;
        let url = format!("{}/api/v1/session", base_url);
        log_debug(debug, &format!("GET {} (renew)", url));
        let result = client
            .get(&url)
            .header("Authorization", format!("Bearer {}", refresh))
            .call();
        match result {
            Ok(resp) => match resp.into_body().read_json::<TokenResponse>() {
                Ok(tokens) => {
                    log_debug(debug, "  OK: session renewed");
                    self.auth = Some(tokens.auth.clone());
                    self.refresh = Some(tokens.refresh.clone());
                    if self.remember {
                        self.store(base_url, debug);
                    }
                    Some(tokens.auth)
                }
                Err(e) => {
                    log_debug(debug, &format!("  PARSE ERROR: {}", e));
                    None
                }
            },
            Err(ureq::Error::StatusCode(401)) => {
                log_debug(debug, "  ERROR: refresh token rejected");
                self.auth = None;
                self.refresh = None;
                None
            }
            Err(e) => {
                log_debug(debug, &format!("  ERROR: {}", e));
                None
            }
        }
    }

    /// Writes the current tokens to the tokens file (best-effort).
    fn store(&self, base_url: &str, debug: bool) {
        let (Some(auth), Some(refresh)) = (&self.auth, &self.refresh) else {
            return;
        };
        match tokens::save_tokens(base_url, auth, refresh) {
            Ok(()) => log_debug(debug, "  OK: tokens saved to disk"),
            Err(e) => log_debug(debug, &format!("  WARN: failed to save tokens: {}", e)),
        }
    }
}

/// Spawns a background thread that handles all HTTP requests.
/// The handle lets the caller wait for a queued logout to be sent before exiting.
pub fn spawn_api_worker(
    base_url: String,
    request_rx: Receiver<ApiRequest>,
    response_tx: Sender<ApiResponse>,
    debug: bool,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let config = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_recv_response(Some(Duration::from_secs(10)))
            .build();
        let client = config.new_agent();

        let base_url = base_url.trim_end_matches('/').to_string();
        let mut session = Session {
            auth: None,
            refresh: None,
            remember: false,
        };

        for request in request_rx {
            match request {
                ApiRequest::Shutdown => break,

                ApiRequest::Logout => {
                    // Best-effort: the app clears the local tokens whatever the outcome.
                    if let Some(refresh) = session.refresh.take() {
                        let url = format!("{}/api/v1/session", base_url);
                        log_debug(debug, &format!("DELETE {}", url));
                        if let Err(e) = client
                            .delete(&url)
                            .header("Authorization", format!("Bearer {}", refresh))
                            .call()
                        {
                            log_debug(debug, &format!("  WARN: {}", e));
                        }
                    }
                    session.auth = None;
                }

                ApiRequest::GetConfig => {
                    let url = format!("{}/api/v1/config", base_url);
                    log_debug(debug, &format!("GET {}", url));

                    let result = client.get(&url).call();
                    let response = match result {
                        Ok(resp) => match resp.into_body().read_json::<UiConfig>() {
                            Ok(config) => {
                                log_debug(debug, "  OK: config received");
                                Ok(config)
                            }
                            Err(e) => {
                                log_debug(debug, &format!("  PARSE ERROR: {}", e));
                                Err(format!("Failed to parse config: {}", e))
                            }
                        },
                        Err(e) => {
                            log_debug(debug, &format!("  ERROR: {}", e));
                            Err(format!("Failed to get config: {}", e))
                        }
                    };
                    let _ = response_tx.send(ApiResponse::Config(response));
                }

                ApiRequest::Login {
                    username,
                    password,
                    remember_me,
                } => {
                    let url = format!("{}/api/v1/session", base_url);
                    log_debug(
                        debug,
                        &format!("POST {} (user={}, remember={})", url, username, remember_me),
                    );

                    let req_body = LoginRequest { username, password };
                    let result = client
                        .post(&url)
                        .header("Content-Type", "application/json")
                        .send_json(&req_body);

                    let response = match result {
                        Ok(resp) => match resp.into_body().read_json::<TokenResponse>() {
                            Ok(token_resp) => {
                                log_debug(debug, "  OK: tokens received");
                                session.auth = Some(token_resp.auth.clone());
                                session.refresh = Some(token_resp.refresh.clone());
                                session.remember = remember_me;

                                // Save tokens to disk only if remember_me is enabled
                                if remember_me {
                                    session.store(&base_url, debug);
                                } else {
                                    log_debug(debug, "  OK: tokens not saved (remember_me=false)");
                                }

                                Ok(token_resp)
                            }
                            Err(e) => {
                                log_debug(debug, &format!("  PARSE ERROR: {}", e));
                                Err(format!("Failed to parse tokens: {}", e))
                            }
                        },
                        Err(ureq::Error::StatusCode(status)) => {
                            let msg = if status == 401 {
                                "Invalid username or password. Try again.".to_string()
                            } else {
                                format!("Login failed: HTTP {}", status)
                            };
                            log_debug(debug, &format!("  ERROR: HTTP {}", status));
                            Err(msg)
                        }
                        Err(e) => {
                            log_debug(debug, &format!("  ERROR: {}", e));
                            Err(format!("Login failed: {}", e))
                        }
                    };
                    let _ = response_tx.send(ApiResponse::Login(response));
                }

                ApiRequest::SetToken { auth, refresh } => {
                    log_debug(debug, "Setting token from saved session");
                    session.auth = Some(auth);
                    session.refresh = Some(refresh);
                    // Tokens came from disk: keep the stored copy current after renewals.
                    session.remember = true;
                }

                ApiRequest::GetClusterInfo => {
                    let url = format!("{}/api/v1/cluster", base_url);
                    log_debug(debug, &format!("GET {}", url));

                    let result = session.get(&client, &base_url, &url, debug);
                    let response = match result {
                        Ok(resp) => match resp.into_body().read_json::<ClusterInfo>() {
                            Ok(info) => {
                                log_debug(debug, "  OK: cluster info received");
                                Ok(info)
                            }
                            Err(e) => {
                                log_debug(debug, &format!("  PARSE ERROR: {}", e));
                                Err(format!("Failed to parse cluster info: {}", e))
                            }
                        },
                        Err(e) => {
                            log_debug(debug, &format!("  ERROR: {}", e));
                            Err(format!("Failed to get cluster info: {}", e))
                        }
                    };
                    let _ = response_tx.send(ApiResponse::ClusterInfo(response));
                }

                ApiRequest::GetTiers => {
                    let url = format!("{}/api/v1/tiers", base_url);
                    log_debug(debug, &format!("GET {}", url));

                    let result = session.get(&client, &base_url, &url, debug);
                    let response = match result {
                        Ok(resp) => match resp.into_body().read_json::<Vec<TierInfo>>() {
                            Ok(tiers) => {
                                log_debug(debug, &format!("  OK: {} tiers received", tiers.len()));
                                Ok(tiers)
                            }
                            Err(e) => {
                                log_debug(debug, &format!("  PARSE ERROR: {}", e));
                                Err(format!("Failed to parse tiers: {}", e))
                            }
                        },
                        Err(e) => {
                            log_debug(debug, &format!("  ERROR: {}", e));
                            Err(format!("Failed to get tiers: {}", e))
                        }
                    };
                    let _ = response_tx.send(ApiResponse::Tiers(response));
                }

                ApiRequest::GetHealthStatus { http_address } => {
                    // Health status is fetched directly from the instance's HTTP address
                    let url = format!("http://{}/api/v1/health/status", http_address);
                    log_debug(debug, &format!("GET {}", url));

                    let result = session.get(&client, &base_url, &url, debug);
                    let response = match result {
                        Ok(resp) => match resp.into_body().read_json::<HealthStatus>() {
                            Ok(status) => {
                                log_debug(
                                    debug,
                                    &format!("  OK: health status {:?}", status.status),
                                );
                                Ok(Box::new(status))
                            }
                            Err(e) => {
                                log_debug(debug, &format!("  PARSE ERROR: {}", e));
                                Err(format!("Failed to parse health status: {}", e))
                            }
                        },
                        Err(e) => {
                            log_debug(debug, &format!("  ERROR: {}", e));
                            Err(format!("Failed to get health status: {}", e))
                        }
                    };
                    let _ = response_tx.send(ApiResponse::HealthStatus(response));
                }
            }
        }
    })
}

fn log_debug(debug: bool, message: &str) {
    if debug {
        use std::fs::OpenOptions;
        use std::io::Write;
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open("picotui.log")
        {
            let elapsed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            let secs = elapsed.as_secs() % 86400;
            let hours = secs / 3600;
            let mins = (secs % 3600) / 60;
            let secs = secs % 60;
            let millis = elapsed.subsec_millis();
            let _ = writeln!(
                file,
                "[{:02}:{:02}:{:02}.{:03}] {}",
                hours, mins, secs, millis, message
            );
        }
    }
}
