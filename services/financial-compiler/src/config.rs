use anyhow::{anyhow, bail, Context, Result};

/// Runtime configuration. Deliberately has no `Debug` impl so secrets cannot be
/// printed by accident.
#[derive(Clone)]
pub struct Config {
    pub client_id: String,
    pub secret: String,
    pub plaid_base: &'static str,
    pub is_sandbox: bool,
    pub database_url: String,
    pub token_key: [u8; 32],
    pub public_base_url: Option<String>,
    pub redirect_uri: Option<String>,
    pub bind: String,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        // One source of truth for the environment: PLAID_ENV drives both the base URL
        // and what we tell the operator. Plaid has exactly two environments.
        let env = req("PLAID_ENV")?;
        let (plaid_base, is_sandbox) = match env.as_str() {
            "sandbox" => ("https://sandbox.plaid.com", true),
            "production" => ("https://production.plaid.com", false),
            other => bail!("PLAID_ENV must be 'sandbox' or 'production', got '{other}'"),
        };
        let key_bytes = hex::decode(req("TOKEN_ENCRYPTION_KEY")?.trim())
            .context("TOKEN_ENCRYPTION_KEY must be hex")?;
        let token_key: [u8; 32] = key_bytes
            .try_into()
            .map_err(|_| anyhow!("TOKEN_ENCRYPTION_KEY must be 32 bytes (64 hex chars)"))?;
        Ok(Self {
            client_id: req("PLAID_CLIENT_ID")?,
            secret: req("PLAID_SECRET")?,
            plaid_base,
            is_sandbox,
            database_url: req("DATABASE_URL")?,
            token_key,
            public_base_url: opt("PUBLIC_BASE_URL").map(|s| s.trim_end_matches('/').to_string()),
            redirect_uri: opt("PLAID_REDIRECT_URI"),
            bind: opt("BIND_ADDR").unwrap_or_else(|| "0.0.0.0:8080".into()),
        })
    }

    pub fn webhook_url(&self) -> Option<String> {
        self.public_base_url
            .as_ref()
            .map(|b| format!("{b}/webhooks/plaid"))
    }
}

fn req(name: &str) -> Result<String> {
    opt(name).with_context(|| format!("missing required env var {name}"))
}

fn opt(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}
