//! Linking accounts. Hosted Link (no frontend): the server creates a link_token with a
//! hosted_link object, the user opens the returned URL, and completion arrives by the
//! SESSION_FINISHED webhook (with /link/token/get as backup).

use crate::{
    crypto,
    sync::{sync_item, Ctx, Scope},
    val::*,
};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tracing::{info, warn};

const CLIENT_NAME: &str = "Financial Compiler";

fn base_link_body(ctx: &Ctx) -> Value {
    let mut body = json!({
        "client_name": CLIENT_NAME,
        "language": "en",
        "country_codes": ["US"],
        "user": {"client_user_id": "personal-user"},
        "hosted_link": {},
    });
    if let Some(w) = ctx.cfg.webhook_url() {
        body["webhook"] = json!(w);
    }
    // redirect_uri must be sent on EVERY link token call (including update mode) for OAuth banks.
    if let Some(r) = &ctx.cfg.redirect_uri {
        body["redirect_uri"] = json!(r);
    }
    body
}

/// New Item. Transactions is the required product; investments and liabilities are
/// consented now and only billed when first called. 730 days gives Recurring enough history
/// (days_requested cannot be raised later without relinking).
pub async fn create_hosted_link(ctx: &Ctx) -> Result<(String, String)> {
    let mut body = base_link_body(ctx);
    body["products"] = json!(["transactions"]);
    body["additional_consented_products"] = json!(["investments", "liabilities"]);
    body["transactions"] = json!({"days_requested": 730});
    let resp = ctx.plaid.post("/link/token/create", body).await?;
    let token = s(&resp, "link_token").context("no link_token in response")?;
    let url =
        s(&resp, "hosted_link_url").context("no hosted_link_url (is Hosted Link enabled?)")?;
    sqlx::query(
        "INSERT INTO link_sessions (link_token, kind) VALUES ($1,'new') ON CONFLICT DO NOTHING",
    )
    .bind(&token)
    .execute(&ctx.pool)
    .await?;
    Ok((url, token))
}

/// Update mode: existing access_token, EMPTY products. Never delete-and-relink (duplicate billing).
pub async fn create_update_link(ctx: &Ctx, item_id: &str) -> Result<(String, String)> {
    let mut body = base_link_body(ctx);
    body["access_token"] = json!(ctx.access_token(item_id).await?);
    let resp = ctx.plaid.post("/link/token/create", body).await?;
    let token = s(&resp, "link_token").context("no link_token in response")?;
    let url = s(&resp, "hosted_link_url").context("no hosted_link_url")?;
    sqlx::query("INSERT INTO link_sessions (link_token, kind, item_id) VALUES ($1,'update',$2) ON CONFLICT DO NOTHING")
        .bind(&token)
        .bind(item_id)
        .execute(&ctx.pool)
        .await?;
    Ok((url, token))
}

/// Exchange a public_token (single use, short-lived; never persisted) and store the Item.
pub async fn exchange_and_store(ctx: &Ctx, public_token: &str) -> Result<String> {
    let ex = ctx
        .plaid
        .post(
            "/item/public_token/exchange",
            json!({"public_token": public_token}),
        )
        .await?;
    let access_token = s(&ex, "access_token").context("exchange returned no access_token")?;
    let item_id = s(&ex, "item_id").context("exchange returned no item_id")?;

    let known: Option<String> = sqlx::query_scalar("SELECT item_id FROM items WHERE item_id=$1")
        .bind(&item_id)
        .fetch_optional(&ctx.pool)
        .await?;
    if known.is_some() {
        info!(item_id, "item already stored (idempotent re-exchange)");
        return Ok(item_id);
    }

    let item = ctx
        .plaid
        .post("/item/get", json!({"access_token": access_token}))
        .await?;
    let institution_id = item
        .pointer("/item/institution_id")
        .and_then(|v| v.as_str())
        .map(String::from);

    // Display data comes from /institutions/get_by_id keyed on institution_id, not from Link metadata.
    let mut institution_name = None;
    if let Some(inst) = &institution_id {
        if let Ok(r) = ctx
            .plaid
            .post(
                "/institutions/get_by_id",
                json!({"institution_id": inst, "country_codes": ["US"], "options": {"include_optional_metadata": true}}),
            )
            .await
        {
            institution_name = r.pointer("/institution/name").and_then(|v| v.as_str()).map(String::from);
        }
        let dupes: i64 = sqlx::query_scalar("SELECT count(*) FROM items WHERE institution_id=$1 AND status NOT IN ('removed','revoked')")
            .bind(inst)
            .fetch_one(&ctx.pool)
            .await?;
        if dupes > 0 {
            // Plaid never dedupes and each Item bills. We warn rather than delete; fix repair flows with `reconnect`.
            warn!(institution_id = %inst, "another live item exists at this institution; use `reconnect` to repair rather than relinking (duplicates are billed)");
        }
    }

    let enc = crypto::encrypt(&ctx.cfg.token_key, &access_token)?;
    sqlx::query("INSERT INTO items (item_id, institution_id, institution_name, access_token_enc) VALUES ($1,$2,$3,$4)")
        .bind(&item_id)
        .bind(institution_id)
        .bind(institution_name)
        .bind(enc)
        .execute(&ctx.pool)
        .await?;
    info!(item_id, "item stored");
    Ok(item_id)
}

/// Link finished (webhook or poll): exchange every public token, then run the first sync.
pub async fn handle_public_tokens(ctx: &Ctx, tokens: &[String]) -> Result<()> {
    for pt in tokens {
        let item_id = exchange_and_store(ctx, pt).await?;
        // The first sync must happen at link time: SYNC_UPDATES_AVAILABLE only starts firing after it.
        // Other products are driven by readiness webhooks; sync_item skips anything not ready yet.
        sync_item(ctx, &item_id, Scope::all()).await?;
    }
    Ok(())
}

/// Backup completion path: /link/token/get (session results are kept only ~6 hours).
pub async fn poll_link_token(ctx: &Ctx, link_token: &str) -> Result<usize> {
    let resp = ctx
        .plaid
        .post("/link/token/get", json!({"link_token": link_token}))
        .await?;
    let mut tokens = Vec::new();
    for sess in resp
        .pointer("/link_token/link_sessions")
        .and_then(|v| v.as_array())
        .unwrap_or(&vec![])
    {
        for r in sess
            .pointer("/results/item_add_results")
            .and_then(|v| v.as_array())
            .unwrap_or(&vec![])
        {
            if let Some(t) = s(r, "public_token") {
                tokens.push(t);
            }
        }
    }
    if tokens.is_empty() {
        bail!("no completed Link session for this token yet (finish the hosted flow first)");
    }
    handle_public_tokens(ctx, &tokens).await?;
    sqlx::query("UPDATE link_sessions SET status='completed' WHERE link_token=$1")
        .bind(link_token)
        .execute(&ctx.pool)
        .await?;
    Ok(tokens.len())
}

/// Sandbox only: skip the Link UI entirely (backend tests / CI).
pub async fn sandbox_link(
    ctx: &Ctx,
    institution_id: &str,
    username: Option<&str>,
) -> Result<String> {
    if !ctx.cfg.is_sandbox {
        bail!("sandbox-link refuses to run outside PLAID_ENV=sandbox");
    }
    let mut options = json!({"transactions": {"days_requested": 730}});
    if let Some(w) = ctx.cfg.webhook_url() {
        options["webhook"] = json!(w);
    }
    if let Some(u) = username {
        // second persona (e.g. user_transactions_dynamic): data shapes differ from user_good
        options["override_username"] = json!(u);
        options["override_password"] = json!("pass_good");
    }
    let r = ctx
        .plaid
        .post(
            "/sandbox/public_token/create",
            json!({"institution_id": institution_id,
                   "initial_products": ["transactions", "investments", "liabilities"],
                   "options": options}),
        )
        .await?;
    let pt = s(&r, "public_token").context("no public_token")?;
    let item_id = exchange_and_store(ctx, &pt).await?;
    sync_item(ctx, &item_id, Scope::all()).await?;
    Ok(item_id)
}

/// Disconnect: /item/remove first (deleting only our row would leave the Item live and billed).
pub async fn remove_item(ctx: &Ctx, item_id: &str) -> Result<()> {
    let token = ctx.access_token(item_id).await?;
    ctx.plaid
        .post("/item/remove", json!({"access_token": token}))
        .await?;
    sqlx::query("DELETE FROM items WHERE item_id=$1")
        .bind(item_id)
        .execute(&ctx.pool)
        .await?;
    Ok(())
}
