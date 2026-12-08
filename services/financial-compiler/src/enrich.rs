//! Import your own transaction data (bank CSV exports etc.) and enrich it through Plaid's
//! /transactions/enrich. No Link, no Items. Plaid's Enrich amount convention is the OPPOSITE
//! of the Transactions product: amount is absolute (>= 0) and `direction` carries the sign.

use crate::{
    canon,
    sync::{upsert_txn, Ctx},
    val::*,
};
use anyhow::{bail, Context, Result};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, str::FromStr};

struct Row {
    id: String,
    date: NaiveDate,
    description: String,
    signed: Decimal, // OUR convention: negative = money out
}

/// CSV columns: date (YYYY-MM-DD), description, amount. `negative_is_outflow=false` flips
/// the sign for exports where purchases are positive (common for credit cards).
pub async fn import_csv(
    ctx: &Ctx,
    path: &str,
    account_name: &str,
    account_type: &str,
    negative_is_outflow: bool,
) -> Result<usize> {
    if !matches!(account_type, "depository" | "credit") {
        bail!("account type must be 'depository' or 'credit'");
    }
    let account_id = format!("csv:{}", account_name.to_lowercase().replace(' ', "-"));
    let rows = read_rows(path, &account_id, negative_is_outflow)?;

    sqlx::query(
        "INSERT INTO accounts (account_id, item_id, source, name, type) VALUES ($1, NULL, 'csv', $2, $3)
         ON CONFLICT (account_id) DO UPDATE SET name=EXCLUDED.name, type=EXCLUDED.type, updated_at=now()",
    )
    .bind(&account_id)
    .bind(account_name)
    .bind(account_type)
    .execute(&ctx.pool)
    .await?;

    let mut total = 0;
    for chunk in rows.chunks(100) {
        let txns: Vec<Value> = chunk
            .iter()
            .map(|r| {
                json!({
                    "id": r.id,
                    "description": r.description,
                    "amount": r.signed.abs().to_string().parse::<f64>().unwrap_or(0.0),
                    "direction": if r.signed.is_sign_negative() { "OUTFLOW" } else { "INFLOW" },
                    "iso_currency_code": "USD",
                    "date_posted": r.date.to_string(),
                })
            })
            .collect();
        let resp = ctx
            .plaid
            .post(
                "/transactions/enrich",
                json!({"account_type": account_type, "transactions": txns,
                       "options": {"personal_finance_category_version": "v2"}}),
            )
            .await?;
        // Index by our id: it is the join key echoed back by Plaid.
        let by_id: HashMap<String, Value> = arr(&resp, "enriched_transactions")
            .iter()
            .filter_map(|e| {
                let id = s(e, "id")?;
                Some((
                    id,
                    e.get("enrichments").cloned().unwrap_or_else(|| e.clone()),
                ))
            })
            .collect();

        let mut tx = ctx.pool.begin().await?;
        for r in chunk {
            let empty = Value::Null;
            let enr = by_id.get(&r.id).unwrap_or(&empty);
            let t = canon::from_enriched(
                r.id.clone(),
                account_id.clone(),
                r.date,
                r.description.clone(),
                r.signed,
                "USD".into(),
                enr,
            );
            upsert_txn(&mut tx, &t).await?;
            total += 1;
        }
        tx.commit().await?;
    }
    Ok(total)
}

fn read_rows(path: &str, account_id: &str, negative_is_outflow: bool) -> Result<Vec<Row>> {
    let mut rdr = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_path(path)
        .with_context(|| format!("cannot open {path}"))?;
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::new();
    for (i, rec) in rdr.records().enumerate() {
        let rec = rec?;
        let line = i + 2;
        let date = NaiveDate::parse_from_str(rec.get(0).unwrap_or(""), "%Y-%m-%d")
            .with_context(|| format!("line {line}: date must be YYYY-MM-DD"))?;
        let description = rec.get(1).unwrap_or("").to_string();
        let raw = rec.get(2).unwrap_or("").replace(['$', ','], "");
        let mut signed =
            Decimal::from_str(&raw).with_context(|| format!("line {line}: bad amount '{raw}'"))?;
        if !negative_is_outflow {
            signed = -signed;
        }
        // Stable id so re-importing the same file is idempotent; occurrence index
        // distinguishes genuinely identical rows within one file.
        let key = format!("{account_id}|{date}|{description}|{signed}");
        let n = seen.entry(key.clone()).or_insert(0);
        *n += 1;
        let id = format!(
            "csv-{}",
            &hex::encode(Sha256::digest(format!("{key}|{n}")))[..24]
        );
        out.push(Row {
            id,
            date,
            description,
            signed,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn ids_are_stable_and_duplicates_distinct() {
        let dir = std::env::temp_dir().join(format!("fc-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.csv");
        let mut f = std::fs::File::create(&p).unwrap();
        writeln!(f, "date,description,amount\n2026-01-01,COFFEE,-4.50\n2026-01-01,COFFEE,-4.50\n2026-01-02,PAYROLL,\"1,000.00\"").unwrap();
        let a = read_rows(p.to_str().unwrap(), "csv:x", true).unwrap();
        let b = read_rows(p.to_str().unwrap(), "csv:x", true).unwrap();
        assert_eq!(a.len(), 3);
        assert_ne!(a[0].id, a[1].id);
        assert_eq!(a[0].id, b[0].id);
        assert!(a[0].signed.is_sign_negative() && a[2].signed.is_sign_positive());
        let flipped = read_rows(p.to_str().unwrap(), "csv:x", false).unwrap();
        assert!(flipped[0].signed.is_sign_positive());
    }
}
