//! Thin Plaid REST client. Plaid ships no official Rust SDK, so this wraps the JSON API.
//! Secrets travel in headers and are never logged; we log path + request_id + error codes only.

use crate::config::Config;
use rand::Rng;
use serde_json::Value;
use std::{fmt, time::Duration};
use tracing::{debug, warn};

const API_VERSION: &str = "2020-09-14";
const MAX_ATTEMPTS: u32 = 5;

#[derive(Clone)]
pub struct Plaid {
    http: reqwest::Client,
    base: String,
    client_id: String,
    secret: String,
}

#[derive(Debug, Clone)]
pub struct PlaidError {
    pub http_status: u16,
    pub error_type: String,
    pub error_code: String,
    pub request_id: Option<String>,
    #[allow(dead_code)] // Preserve Plaid error details without logging potentially sensitive text.
    pub display_message: Option<String>,
}

impl fmt::Display for PlaidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "plaid error {}/{} (http {}, request_id {})",
            self.error_type,
            self.error_code,
            self.http_status,
            self.request_id.as_deref().unwrap_or("-")
        )
    }
}
impl std::error::Error for PlaidError {}

impl PlaidError {
    pub fn is(&self, code: &str) -> bool {
        self.error_code == code
    }

    /// Transient conditions worth retrying with backoff. Branches on type/code, never on
    /// message text. PRODUCT_NOT_READY is NOT retried here: callers wait for the webhook.
    fn retryable(&self) -> bool {
        self.error_type == "RATE_LIMIT_EXCEEDED"
            || matches!(
                self.error_code.as_str(),
                "INSTITUTION_DOWN" | "INSTITUTION_NOT_RESPONDING"
            )
            || self.http_status == 0
            || self.http_status >= 500
    }
}

fn backoff(attempt: u32) -> Duration {
    // capped exponential backoff with jitter
    let base = 500u64 * 2u64.pow(attempt.min(5));
    let jitter = rand::thread_rng().gen_range(0..400);
    Duration::from_millis(base.min(15_000) + jitter)
}

impl Plaid {
    pub fn new(cfg: &Config) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            // balance/get can take 30s+; first sync after historical update can be very slow
            .timeout(Duration::from_secs(180))
            .build()?;
        Ok(Self {
            http,
            base: cfg.plaid_base.to_string(),
            client_id: cfg.client_id.clone(),
            secret: cfg.secret.clone(),
        })
    }

    pub async fn post(&self, path: &str, body: Value) -> Result<Value, PlaidError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.once(path, &body).await {
                Ok(v) => return Ok(v),
                Err(e) if e.retryable() && attempt < MAX_ATTEMPTS => {
                    let wait = backoff(attempt);
                    warn!(path, code = %e.error_code, attempt, ?wait, request_id = ?e.request_id, "retrying plaid call");
                    tokio::time::sleep(wait).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn once(&self, path: &str, body: &Value) -> Result<Value, PlaidError> {
        let resp = self
            .http
            .post(format!("{}{}", self.base, path))
            .header("PLAID-CLIENT-ID", &self.client_id)
            .header("PLAID-SECRET", &self.secret)
            .header("Plaid-Version", API_VERSION)
            .json(body)
            .send()
            .await
            .map_err(|e| PlaidError {
                http_status: 0,
                error_type: "TRANSPORT".into(),
                error_code: if e.is_timeout() {
                    "TIMEOUT"
                } else {
                    "REQUEST_FAILED"
                }
                .into(),
                request_id: None,
                display_message: None,
            })?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|_| PlaidError {
            http_status: status,
            error_type: "TRANSPORT".into(),
            error_code: "BODY_READ_FAILED".into(),
            request_id: None,
            display_message: None,
        })?;
        let json: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if (200..300).contains(&status) {
            debug!(
                path,
                request_id = json["request_id"].as_str().unwrap_or("-"),
                "plaid ok"
            );
            return Ok(json);
        }
        Err(PlaidError {
            http_status: status,
            error_type: json["error_type"].as_str().unwrap_or("UNKNOWN").into(),
            error_code: json["error_code"].as_str().unwrap_or("UNKNOWN").into(),
            request_id: json["request_id"].as_str().map(String::from),
            display_message: json["display_message"].as_str().map(String::from),
        })
    }
}

/// Extract the Plaid error code from an anyhow error, if it wraps one.
pub fn code_of(e: &anyhow::Error) -> Option<&str> {
    e.downcast_ref::<PlaidError>()
        .map(|p| p.error_code.as_str())
}
