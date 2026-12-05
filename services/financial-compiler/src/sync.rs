//! Sync engine. Everything is idempotent (webhooks are at-least-once, unordered) and
//! serialized per Item (rate limits are per Item, and parallel first-fetches self-throttle).

use crate::{
    canon::{self, CanonTxn},
    config::Config,
    crypto,
    plaid::{code_of, Plaid},
    val::*,
};
use anyhow::{Context, Result};
use chrono::{Duration as CDuration, NaiveDate, Utc};
use serde_json::{json, Value};
use sqlx::{PgConnection, PgPool, Row};
use std::{collections::HashMap, sync::Arc};
use tracing::{info, warn};

pub struct Ctx {
    pub cfg: Config,
    pub pool: PgPool,
    pub plaid: Plaid,
    pub item_locks: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub jwk_cache: std::sync::Mutex<HashMap<String, crate::webhook::CachedKey>>,
}

impl Ctx {
    pub fn new(cfg: Config, pool: PgPool, plaid: Plaid) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            pool,
            plaid,
            item_locks: Default::default(),
            jwk_cache: Default::default(),
        })
    }

    fn lock_for(&self, item_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.item_locks
            .lock()
            .unwrap()
            .entry(item_id.to_string())
            .or_default()
            .clone()
    }

    pub async fn access_token(&self, item_id: &str) -> Result<String> {
        let enc: Vec<u8> =
            sqlx::query_scalar("SELECT access_token_enc FROM items WHERE item_id = $1")
                .bind(item_id)
                .fetch_one(&self.pool)
                .await
                .with_context(|| format!("unknown item {item_id}"))?;
        crypto::decrypt(&self.cfg.token_key, &enc)
    }

    pub async fn all_item_ids(&self) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar("SELECT item_id FROM items WHERE status NOT IN ('revoked','removed') ORDER BY created_at")
            .fetch_all(&self.pool)
            .await?)
    }

    pub async fn set_status(&self, item_id: &str, status: &str, err: Option<Value>) -> Result<()> {
        sqlx::query("UPDATE items SET status=$2, last_error=$3, updated_at=now() WHERE item_id=$1")
            .bind(item_id)
            .bind(status)
            .bind(err)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
pub struct Scope {
    pub accounts: bool,
    pub transactions: bool,
    pub holdings: bool,
    pub investment_txns: bool,
    pub liabilities: bool,
    pub recurring: bool,
}

impl Scope {
    pub fn all() -> Self {
        Self {
            accounts: true,
            transactions: true,
            holdings: true,
            investment_txns: true,
            liabilities: true,
            recurring: true,
        }
    }
}

/// Serialize per Item, run the requested steps in order, and never let one product's
/// "not ready / not supported" abort the rest.
pub async fn sync_item(ctx: &Ctx, item_id: &str, scope: Scope) -> Result<()> {
    let lock = ctx.lock_for(item_id);
    let _guard = lock.lock().await;
    let token = ctx.access_token(item_id).await?;

    macro_rules! step {
        ($name:expr, $fut:expr) => {
            match $fut.await {
                Ok(()) => {}
                Err(e) => match code_of(&e) {
                    Some("ITEM_LOGIN_REQUIRED") => {
                        warn!(item_id, step = $name, "login required; run `reconnect`");
                        ctx.set_status(item_id, "login_required", Some(json!({"error_code":"ITEM_LOGIN_REQUIRED"}))).await?;
                        return Ok(());
                    }
                    Some(c @ ("PRODUCT_NOT_READY" | "NO_INVESTMENT_ACCOUNTS" | "NO_LIABILITY_ACCOUNTS"
                        | "PRODUCTS_NOT_SUPPORTED" | "ADDITIONAL_CONSENT_REQUIRED" | "INVALID_PRODUCT"
                        | "PRODUCT_NOT_ENABLED")) => {
                        info!(item_id, step = $name, code = c, "skipped (not ready / not available for this item)");
                    }
                    _ => return Err(e.context(format!("{} failed for item {item_id}", $name))),
                },
            }
        };
    }

    if scope.accounts || scope.transactions {
        step!("accounts", sync_accounts(ctx, item_id, &token));
    }
    if scope.transactions {
        step!("transactions", sync_transactions(ctx, item_id, &token));
    }
    if scope.holdings {
        step!("holdings", sync_holdings(ctx, item_id, &token));
    }
    if scope.investment_txns {
        step!(
            "investment transactions",
            sync_investment_txns(ctx, item_id, &token)
        );
    }
    if scope.liabilities {
        step!("liabilities", sync_liabilities(ctx, item_id, &token));
    }
    if scope.recurring {
        step!("recurring", sync_recurring(ctx, item_id, &token));
    }
    Ok(())
}

// ---------------------------------------------------------------- accounts

pub async fn sync_accounts(ctx: &Ctx, item_id: &str, token: &str) -> Result<()> {
    // /accounts/get is the authoritative account list and returns cached balances for free.
    let resp = ctx
        .plaid
        .post("/accounts/get", json!({"access_token": token}))
        .await?;
    write_accounts(ctx, item_id, &resp, "cached").await
}

async fn write_accounts(
    ctx: &Ctx,
    item_id: &str,
    resp: &Value,
    balance_source: &str,
) -> Result<()> {
    let mut tx = ctx.pool.begin().await?;
    for a in arr(resp, "accounts") {
        let Some(account_id) = s(a, "account_id") else {
            continue;
        };
        let bal = a.get("balances").cloned().unwrap_or(Value::Null);
        sqlx::query(
            "INSERT INTO accounts (account_id,item_id,name,official_name,mask,type,subtype,currency,
                                   current_balance,available_balance,credit_limit,persistent_account_id)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)
             ON CONFLICT (account_id) DO UPDATE SET
               item_id=EXCLUDED.item_id, name=EXCLUDED.name, official_name=EXCLUDED.official_name,
               mask=EXCLUDED.mask, type=EXCLUDED.type, subtype=EXCLUDED.subtype, currency=EXCLUDED.currency,
               current_balance=EXCLUDED.current_balance, available_balance=EXCLUDED.available_balance,
               credit_limit=EXCLUDED.credit_limit, persistent_account_id=EXCLUDED.persistent_account_id,
               updated_at=now()",
        )
        .bind(&account_id)
        .bind(item_id)
        .bind(s(a, "name"))
        .bind(s(a, "official_name"))
        .bind(s(a, "mask"))
        .bind(s(a, "type"))
        .bind(s(a, "subtype"))
        .bind(currency(&bal))
        .bind(dec(&bal, "current"))
        .bind(dec(&bal, "available"))
        .bind(dec(&bal, "limit"))
        .bind(s(a, "persistent_account_id"))
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO balance_history (account_id,current_balance,available_balance,source) VALUES ($1,$2,$3,$4)")
            .bind(&account_id)
            .bind(dec(&bal, "current"))
            .bind(dec(&bal, "available"))
            .bind(balance_source)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(exp) = resp
        .pointer("/item/consent_expiration_time")
        .and_then(|v| v.as_str())
    {
        sqlx::query("UPDATE items SET consent_expiration_time=$2::timestamptz WHERE item_id=$1")
            .bind(item_id)
            .bind(exp)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Explicit user action only: live, billed, slow (3-11s), 30 calls/hour per Item.
pub async fn refresh_balance(ctx: &Ctx, item_id: &str) -> Result<()> {
    let lock = ctx.lock_for(item_id);
    let _g = lock.lock().await;
    let token = ctx.access_token(item_id).await?;
    let inst: Option<String> =
        sqlx::query_scalar("SELECT institution_id FROM items WHERE item_id=$1")
            .bind(item_id)
            .fetch_one(&ctx.pool)
            .await?;
    let mut body = json!({"access_token": token});
    // Capital One and Apple Card require min_last_updated_datetime; others ignore it.
    if matches!(inst.as_deref(), Some("ins_128026") | Some("ins_136439")) {
        let min =
            (Utc::now() - CDuration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        body["options"] = json!({"min_last_updated_datetime": min});
    }
    let resp = ctx.plaid.post("/accounts/balance/get", body).await?;
    write_accounts(ctx, item_id, &resp, "live").await
}

// ---------------------------------------------------------------- transactions

async fn account_types(pool: &PgPool, item_id: &str) -> Result<HashMap<String, String>> {
    let rows =
        sqlx::query("SELECT account_id, COALESCE(type,'') AS t FROM accounts WHERE item_id=$1")
            .bind(item_id)
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get("account_id"), r.get("t")))
        .collect())
}

pub async fn sync_transactions(ctx: &Ctx, item_id: &str, token: &str) -> Result<()> {
    let start_cursor: Option<String> =
        sqlx::query_scalar("SELECT cursor FROM items WHERE item_id=$1")
            .bind(item_id)
            .fetch_one(&ctx.pool)
            .await?;

    'restart: for _ in 0..5 {
        let mut cursor = start_cursor.clone();
        let (mut added, mut modified, mut removed) = (
            Vec::<Value>::new(),
            Vec::<Value>::new(),
            Vec::<String>::new(),
        );
        let mut update_status: Option<String> = None;
        loop {
            let mut body = json!({
                "access_token": token,
                "count": 500,
                "options": {"include_original_description": true, "personal_finance_category_version": "v2"}
            });
            if let Some(c) = &cursor {
                body["cursor"] = json!(c);
            }
            let resp = match ctx.plaid.post("/transactions/sync", body).await {
                Ok(r) => r,
                // Data changed mid-pagination: restart from the cursor we STARTED with.
                Err(e) if e.is("TRANSACTIONS_SYNC_MUTATION_DURING_PAGINATION") => continue 'restart,
                Err(e) => return Err(e.into()),
            };
            added.extend(arr(&resp, "added").iter().cloned());
            modified.extend(arr(&resp, "modified").iter().cloned());
            removed.extend(
                arr(&resp, "removed")
                    .iter()
                    .filter_map(|r| s(r, "transaction_id")),
            );
            update_status = s(&resp, "transactions_update_status").or(update_status);
            cursor = s(&resp, "next_cursor");
            if !b(&resp, "has_more").unwrap_or(false) {
                break;
            }
        }

        // Persist data AND cursor atomically, only from a terminal page.
        let types = account_types(&ctx.pool, item_id).await?;
        let mut tx = ctx.pool.begin().await?;
        let mut n = 0usize;
        for v in added.iter().chain(modified.iter()) {
            let kind = match types
                .get(s(v, "account_id").unwrap_or_default().as_str())
                .map(String::as_str)
            {
                Some("credit") => "credit",
                _ => "cash",
            };
            if let Some(t) = canon::from_plaid_txn(v, kind) {
                upsert_txn(&mut tx, &t).await?;
                n += 1;
            }
        }
        for id in &removed {
            sqlx::query("DELETE FROM transactions WHERE txn_id=$1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        let hist = update_status.as_deref() == Some("HISTORICAL_UPDATE_COMPLETE");
        sqlx::query(
            "UPDATE items SET cursor=$2, historical_update_complete = historical_update_complete OR $3, updated_at=now() WHERE item_id=$1",
        )
        .bind(item_id)
        .bind(&cursor)
        .bind(hist)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        info!(item_id, upserted = n, removed = removed.len(), status = ?update_status, "transactions synced");
        return Ok(());
    }
    anyhow::bail!("transactions sync kept mutating during pagination")
}

pub async fn upsert_txn(conn: &mut PgConnection, t: &CanonTxn) -> Result<()> {
    // Carry user edits from the pending row to its posted successor (pending->posted
    // arrives as remove + add with a NEW id).
    let carry: (Option<String>, Option<String>) = match &t.pending_transaction_id {
        Some(pid) => {
            sqlx::query("SELECT user_category, user_notes FROM transactions WHERE txn_id=$1")
                .bind(pid)
                .fetch_optional(&mut *conn)
                .await?
                .map(|r| (r.get(0), r.get(1)))
                .unwrap_or((None, None))
        }
        None => (None, None),
    };
    sqlx::query(
        "INSERT INTO transactions (txn_id,account_id,source,kind,posted_date,authorized_date,signed_amount,currency,
            name,merchant_name,category_primary,category_detailed,category_confidence,payment_channel,pending,
            pending_transaction_id,counterparties,security_id,quantity,price,user_category,user_notes,raw)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23)
         ON CONFLICT (txn_id) DO UPDATE SET
            account_id=EXCLUDED.account_id, kind=EXCLUDED.kind, posted_date=EXCLUDED.posted_date,
            authorized_date=EXCLUDED.authorized_date, signed_amount=EXCLUDED.signed_amount,
            currency=EXCLUDED.currency, name=EXCLUDED.name, merchant_name=EXCLUDED.merchant_name,
            category_primary=EXCLUDED.category_primary, category_detailed=EXCLUDED.category_detailed,
            category_confidence=EXCLUDED.category_confidence, payment_channel=EXCLUDED.payment_channel,
            pending=EXCLUDED.pending, pending_transaction_id=EXCLUDED.pending_transaction_id,
            counterparties=EXCLUDED.counterparties, security_id=EXCLUDED.security_id,
            quantity=EXCLUDED.quantity, price=EXCLUDED.price,
            user_category=COALESCE(transactions.user_category, EXCLUDED.user_category),
            user_notes=COALESCE(transactions.user_notes, EXCLUDED.user_notes),
            raw=EXCLUDED.raw, updated_at=now()",
    )
    .bind(&t.txn_id)
    .bind(&t.account_id)
    .bind(t.source)
    .bind(t.kind)
    .bind(t.posted_date)
    .bind(t.authorized_date)
    .bind(t.signed_amount)
    .bind(&t.currency)
    .bind(&t.name)
    .bind(&t.merchant_name)
    .bind(&t.category_primary)
    .bind(&t.category_detailed)
    .bind(&t.category_confidence)
    .bind(&t.payment_channel)
    .bind(t.pending)
    .bind(&t.pending_transaction_id)
    .bind(&t.counterparties)
    .bind(&t.security_id)
    .bind(t.quantity)
    .bind(t.price)
    .bind(carry.0)
    .bind(carry.1)
    .bind(&t.raw)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------- investments

pub async fn sync_holdings(ctx: &Ctx, item_id: &str, token: &str) -> Result<()> {
    let resp = ctx
        .plaid
        .post("/investments/holdings/get", json!({"access_token": token}))
        .await?;
    let mut tx = ctx.pool.begin().await?;
    for sec in arr(&resp, "securities") {
        let Some(id) = s(sec, "security_id") else {
            continue;
        };
        sqlx::query(
            "INSERT INTO securities (security_id,name,ticker,type,figi,currency,close_price,raw)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8)
             ON CONFLICT (security_id) DO UPDATE SET name=EXCLUDED.name, ticker=EXCLUDED.ticker, type=EXCLUDED.type,
               figi=EXCLUDED.figi, currency=EXCLUDED.currency, close_price=EXCLUDED.close_price,
               raw=EXCLUDED.raw, updated_at=now()",
        )
        .bind(id)
        .bind(s(sec, "name"))
        .bind(s(sec, "ticker_symbol"))
        .bind(s(sec, "type"))
        .bind(s(sec, "fix_figi").or_else(|| s(sec, "proxy_security_id")).or_else(|| s(sec, "figi")))
        .bind(currency(sec))
        .bind(dec(sec, "close_price"))
        .bind(sec)
        .execute(&mut *tx)
        .await?;
    }
    // Holdings are a point-in-time snapshot: replace this Item's set.
    sqlx::query("DELETE FROM holdings WHERE account_id IN (SELECT account_id FROM accounts WHERE item_id=$1)")
        .bind(item_id)
        .execute(&mut *tx)
        .await?;
    for h in arr(&resp, "holdings") {
        let (Some(a), Some(sid)) = (s(h, "account_id"), s(h, "security_id")) else {
            continue;
        };
        sqlx::query(
            "INSERT INTO holdings (account_id,security_id,quantity,cost_basis,institution_price,institution_value,currency,as_of,raw)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)
             ON CONFLICT (account_id,security_id) DO UPDATE SET quantity=EXCLUDED.quantity, cost_basis=EXCLUDED.cost_basis,
               institution_price=EXCLUDED.institution_price, institution_value=EXCLUDED.institution_value,
               currency=EXCLUDED.currency, as_of=EXCLUDED.as_of, raw=EXCLUDED.raw, updated_at=now()",
        )
        .bind(a)
        .bind(sid)
        .bind(dec(h, "quantity"))
        .bind(dec(h, "cost_basis"))
        .bind(dec(h, "institution_price"))
        .bind(dec(h, "institution_value"))
        .bind(currency(h))
        .bind(date(h, "institution_price_as_of"))
        .bind(h)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn sync_investment_txns(ctx: &Ctx, item_id: &str, token: &str) -> Result<()> {
    let today = Utc::now().date_naive();
    let last: Option<NaiveDate> = sqlx::query_scalar(
        "SELECT max(posted_date) FROM transactions WHERE kind='investment'
           AND account_id IN (SELECT account_id FROM accounts WHERE item_id=$1)",
    )
    .bind(item_id)
    .fetch_one(&ctx.pool)
    .await?;
    // History caps at 24 months; on incremental runs re-query a short overlap only.
    let start = last
        .map(|d| d - CDuration::days(14))
        .unwrap_or(today - CDuration::days(729));

    let mut all = Vec::<Value>::new();
    let mut offset = 0usize;
    loop {
        let resp = ctx
            .plaid
            .post(
                "/investments/transactions/get",
                json!({"access_token": token, "start_date": start.to_string(), "end_date": today.to_string(),
                       "options": {"count": 500, "offset": offset}}),
            )
            .await?;
        let page = arr(&resp, "investment_transactions");
        all.extend(page.iter().cloned());
        offset += page.len();
        let total = resp["total_investment_transactions"].as_u64().unwrap_or(0) as usize;
        if page.is_empty() || offset >= total {
            break;
        }
    }
    let mut tx = ctx.pool.begin().await?;
    for v in &all {
        if let Some(t) = canon::from_plaid_investment_txn(v) {
            upsert_txn(&mut tx, &t).await?;
        }
    }
    tx.commit().await?;
    info!(item_id, count = all.len(), "investment transactions synced");
    Ok(())
}

// ---------------------------------------------------------------- liabilities

pub async fn sync_liabilities(ctx: &Ctx, item_id: &str, token: &str) -> Result<()> {
    let _ = item_id;
    let resp = ctx
        .plaid
        .post("/liabilities/get", json!({"access_token": token}))
        .await?;
    let l = resp.get("liabilities").cloned().unwrap_or(Value::Null);
    let mut tx = ctx.pool.begin().await?;
    for kind in ["credit", "mortgage", "student", "loan", "line_of_credit"] {
        for row in arr(&l, kind) {
            let Some(account_id) = s(row, "account_id") else {
                continue;
            };
            // field names differ per liability kind; every one is nullable
            let min_payment =
                dec(row, "minimum_payment_amount").or_else(|| dec(row, "next_monthly_payment"));
            let rate = row
                .pointer("/interest_rate/percentage")
                .and_then(|v| v.as_f64())
                .and_then(rust_decimal::Decimal::from_f64_retain)
                .or_else(|| dec(row, "interest_rate_percentage"));
            sqlx::query(
                "INSERT INTO liabilities (account_id,kind,next_payment_due_date,minimum_payment,last_payment_amount,
                    last_payment_date,interest_rate,aprs,is_overdue,raw)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
                 ON CONFLICT (account_id) DO UPDATE SET kind=EXCLUDED.kind, next_payment_due_date=EXCLUDED.next_payment_due_date,
                   minimum_payment=EXCLUDED.minimum_payment, last_payment_amount=EXCLUDED.last_payment_amount,
                   last_payment_date=EXCLUDED.last_payment_date, interest_rate=EXCLUDED.interest_rate,
                   aprs=EXCLUDED.aprs, is_overdue=EXCLUDED.is_overdue, raw=EXCLUDED.raw, updated_at=now()",
            )
            .bind(account_id)
            .bind(kind)
            .bind(date(row, "next_payment_due_date"))
            .bind(min_payment)
            .bind(dec(row, "last_payment_amount"))
            .bind(date(row, "last_payment_date"))
            .bind(rate)
            .bind(f(row, "aprs").cloned()) // array by apr_type, may be empty
            .bind(b(row, "is_overdue"))
            .bind(row)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------- recurring

pub async fn sync_recurring(ctx: &Ctx, item_id: &str, token: &str) -> Result<()> {
    // Streams computed on partial history are wrong: wait for the historical update.
    let ready: bool =
        sqlx::query_scalar("SELECT historical_update_complete FROM items WHERE item_id=$1")
            .bind(item_id)
            .fetch_one(&ctx.pool)
            .await?;
    if !ready {
        info!(
            item_id,
            "recurring skipped: historical update not complete yet"
        );
        return Ok(());
    }
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT account_id FROM accounts WHERE item_id=$1 AND type IN ('depository','credit')",
    )
    .bind(item_id)
    .fetch_all(&ctx.pool)
    .await?;
    if ids.is_empty() {
        return Ok(());
    }
    let resp = ctx
        .plaid
        .post(
            "/transactions/recurring/get",
            json!({"access_token": token, "account_ids": ids,
            "options": {"personal_finance_category_version": "v2"}}),
        )
        .await?;
    let mut tx = ctx.pool.begin().await?;
    for (key, dir, sign) in [
        ("inflow_streams", "inflow", 1i64),
        ("outflow_streams", "outflow", -1i64),
    ] {
        for st in arr(&resp, key) {
            let Some(id) = s(st, "stream_id") else {
                continue;
            };
            let avg = st
                .pointer("/average_amount/amount")
                .and_then(|v| v.as_f64())
                .and_then(rust_decimal::Decimal::from_f64_retain);
            let last = st
                .pointer("/last_amount/amount")
                .and_then(|v| v.as_f64())
                .and_then(rust_decimal::Decimal::from_f64_retain);
            // Plaid stream amounts are positive for outflow; normalize to OUR sign convention.
            let norm = |d: rust_decimal::Decimal| d.abs() * rust_decimal::Decimal::from(sign);
            sqlx::query(
                "INSERT INTO recurring_streams (stream_id,account_id,direction,description,merchant_name,frequency,
                    average_amount,last_amount,first_date,last_date,predicted_next_date,status,is_active,category_primary,raw)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)
                 ON CONFLICT (stream_id) DO UPDATE SET account_id=EXCLUDED.account_id, direction=EXCLUDED.direction,
                    description=EXCLUDED.description, merchant_name=EXCLUDED.merchant_name, frequency=EXCLUDED.frequency,
                    average_amount=EXCLUDED.average_amount, last_amount=EXCLUDED.last_amount, first_date=EXCLUDED.first_date,
                    last_date=EXCLUDED.last_date, predicted_next_date=EXCLUDED.predicted_next_date, status=EXCLUDED.status,
                    is_active=EXCLUDED.is_active, category_primary=EXCLUDED.category_primary, raw=EXCLUDED.raw, updated_at=now()",
            )
            .bind(id)
            .bind(s(st, "account_id").unwrap_or_default())
            .bind(dir)
            .bind(s(st, "description"))
            .bind(s(st, "merchant_name"))
            .bind(s(st, "frequency"))
            .bind(avg.map(norm))
            .bind(last.map(norm))
            .bind(date(st, "first_date"))
            .bind(date(st, "last_date"))
            .bind(date(st, "predicted_next_date"))
            .bind(s(st, "status"))
            .bind(b(st, "is_active"))
            .bind(st.pointer("/personal_finance_category/primary").and_then(|v| v.as_str()).map(String::from))
            .bind(st)
            .execute(&mut *tx)
            .await?;
        }
    }
    sqlx::query("UPDATE items SET recurring_synced=true WHERE item_id=$1")
        .bind(item_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}
