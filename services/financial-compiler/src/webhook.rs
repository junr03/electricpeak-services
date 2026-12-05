//! Webhook receiver. Verifies Plaid's ES256 JWT (Plaid-Verification header) and the SHA-256 of
//! the RAW body, acks fast, and does the work in a background task. Webhooks are triggers only:
//! we always re-fetch current state from the API rather than trusting payload contents.

use crate::{
    link,
    sync::{sync_item, Ctx, Scope},
    val::*,
};
use anyhow::{anyhow, bail, Result};
use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use chrono::Utc;
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use subtle::ConstantTimeEq;
use tracing::{error, info, warn};

#[derive(Clone)]
pub struct CachedKey {
    key: DecodingKey,
    expired_at: Option<i64>,
}

#[derive(Deserialize)]
struct Claims {
    iat: i64,
    request_body_sha256: String,
}

const MAX_AGE_SECS: i64 = 300;

pub async fn handler(State(ctx): State<Arc<Ctx>>, headers: HeaderMap, body: Bytes) -> StatusCode {
    let Some(jwt) = headers
        .get("plaid-verification")
        .and_then(|v| v.to_str().ok())
    else {
        warn!("webhook without Plaid-Verification header rejected");
        return StatusCode::UNAUTHORIZED;
    };
    if let Err(e) = verify(&ctx, jwt, &body).await {
        warn!(error = %e, "webhook verification failed");
        return StatusCode::UNAUTHORIZED;
    }
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    // Ack within 10s; do the real work asynchronously. Everything below is idempotent.
    tokio::spawn(async move {
        if let Err(e) = dispatch(ctx, payload).await {
            error!(error = %format!("{e:#}"), "webhook handling failed (run `sync --all` to reconcile)");
        }
    });
    StatusCode::OK
}

async fn verify(ctx: &Ctx, jwt: &str, body: &[u8]) -> Result<()> {
    let header = decode_header(jwt)?;
    if header.alg != Algorithm::ES256 {
        bail!("unexpected JWT alg {:?}", header.alg);
    }
    let kid = header.kid.ok_or_else(|| anyhow!("JWT has no kid"))?;
    let key = get_key(ctx, &kid).await?;

    let mut v = Validation::new(Algorithm::ES256);
    v.required_spec_claims.clear();
    v.validate_exp = false;
    let claims = decode::<Claims>(jwt, &key, &v)?.claims;
    check_claims(&claims, body, Utc::now().timestamp())
}

fn check_claims(claims: &Claims, body: &[u8], now: i64) -> Result<()> {
    if now - claims.iat > MAX_AGE_SECS || claims.iat - now > MAX_AGE_SECS {
        bail!("webhook token outside the 5 minute window");
    }
    // Hash the RAW bytes; never re-serialize the JSON.
    let actual = hex::encode(Sha256::digest(body));
    if actual
        .as_bytes()
        .ct_eq(claims.request_body_sha256.as_bytes())
        .unwrap_u8()
        != 1
    {
        bail!("request body hash mismatch");
    }
    Ok(())
}

async fn get_key(ctx: &Ctx, kid: &str) -> Result<DecodingKey> {
    let now = Utc::now().timestamp();
    if let Some(c) = ctx.jwk_cache.lock().unwrap().get(kid) {
        if c.expired_at.map(|e| e > now).unwrap_or(true) {
            return Ok(c.key.clone());
        }
    }
    let r = ctx
        .plaid
        .post("/webhook_verification_key/get", json!({"key_id": kid}))
        .await?;
    let k = r.get("key").ok_or_else(|| anyhow!("no key in response"))?;
    let (x, y) = (
        s(k, "x").ok_or_else(|| anyhow!("jwk missing x"))?,
        s(k, "y").ok_or_else(|| anyhow!("jwk missing y"))?,
    );
    let expired_at = k.get("expired_at").and_then(|v| v.as_i64());
    if expired_at.map(|e| e <= now).unwrap_or(false) {
        bail!("verification key expired");
    }
    let key = DecodingKey::from_ec_components(&x, &y)?;
    ctx.jwk_cache.lock().unwrap().insert(
        kid.to_string(),
        CachedKey {
            key: key.clone(),
            expired_at,
        },
    );
    Ok(key)
}

async fn dispatch(ctx: Arc<Ctx>, p: Value) -> Result<()> {
    let wtype = s(&p, "webhook_type").unwrap_or_default();
    let wcode = s(&p, "webhook_code").unwrap_or_default();
    let item_id = s(&p, "item_id");
    sqlx::query(
        "INSERT INTO webhook_events (webhook_type, webhook_code, item_id) VALUES ($1,$2,$3)",
    )
    .bind(&wtype)
    .bind(&wcode)
    .bind(&item_id)
    .execute(&ctx.pool)
    .await?;
    info!(
        wtype,
        wcode,
        item_id = item_id.as_deref().unwrap_or("-"),
        "webhook received"
    );

    let scope = |f: fn(&mut Scope)| {
        let mut sc = Scope::default();
        f(&mut sc);
        sc
    };
    match (wtype.as_str(), wcode.as_str(), item_id.as_deref()) {
        ("LINK", "SESSION_FINISHED", _) => {
            if s(&p, "status").as_deref() == Some("SUCCESS") {
                let tokens: Vec<String> = arr(&p, "public_tokens")
                    .iter()
                    .filter_map(|t| t.as_str().map(String::from))
                    .collect();
                // Update-mode sessions carry no new public_token: nothing to exchange.
                link::handle_public_tokens(&ctx, &tokens).await?;
            } else {
                info!("link session finished without success");
            }
        }
        ("TRANSACTIONS", "SYNC_UPDATES_AVAILABLE", Some(id)) => {
            sync_item(
                &ctx,
                id,
                scope(|s| {
                    s.accounts = true;
                    s.transactions = true;
                    s.recurring = true
                }),
            )
            .await?
        }
        ("TRANSACTIONS", "RECURRING_TRANSACTIONS_UPDATE", Some(id)) => {
            sync_item(&ctx, id, scope(|s| s.recurring = true)).await?
        }
        ("HOLDINGS", "DEFAULT_UPDATE", Some(id)) => {
            sync_item(&ctx, id, scope(|s| s.holdings = true)).await?
        }
        ("INVESTMENTS_TRANSACTIONS", "DEFAULT_UPDATE" | "HISTORICAL_UPDATE", Some(id)) => {
            sync_item(&ctx, id, scope(|s| s.investment_txns = true)).await?
        }
        ("LIABILITIES", "DEFAULT_UPDATE", Some(id)) => {
            sync_item(&ctx, id, scope(|s| s.liabilities = true)).await?
        }
        ("ITEM", code, Some(id)) => match code {
            "ERROR" => {
                let err = p.get("error").cloned();
                ctx.set_status(id, "error", err).await?; // usually ITEM_LOGIN_REQUIRED -> `reconnect`
            }
            "LOGIN_REPAIRED" => ctx.set_status(id, "good", None).await?,
            "USER_PERMISSION_REVOKED" => ctx.set_status(id, "revoked", None).await?,
            "PENDING_DISCONNECT" | "PENDING_EXPIRATION" => {
                warn!(
                    item_id = id,
                    "consent expiring within 7 days: run `reconnect --item {id}`"
                );
                ctx.set_status(id, "pending_expiration", None).await?;
            }
            _ => {}
        },
        _ => info!(wtype, wcode, "webhook ignored"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims_for(body: &[u8], iat: i64) -> Claims {
        Claims {
            iat,
            request_body_sha256: hex::encode(Sha256::digest(body)),
        }
    }

    #[test]
    fn accepts_fresh_matching_body() {
        let body = br#"{"webhook_type":"ITEM"}"#;
        assert!(check_claims(&claims_for(body, 1000), body, 1100).is_ok());
    }

    #[test]
    fn rejects_tampered_body() {
        let c = claims_for(b"{\"a\":1}", 1000);
        assert!(check_claims(&c, b"{\"a\": 1}", 1000).is_err()); // whitespace changes the hash
    }

    #[test]
    fn rejects_stale_token() {
        let body = b"{}";
        assert!(check_claims(&claims_for(body, 1000), body, 1000 + MAX_AGE_SECS + 1).is_err());
    }
}
