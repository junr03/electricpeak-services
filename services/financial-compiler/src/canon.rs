//! Homogenization: map every source into one canonical transaction shape.
//! Our convention: signed_amount < 0 = money out, > 0 = money in. Plaid's transaction
//! and investment amounts are the reverse (positive = out), so we flip exactly once, here.

use crate::val::*;
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct CanonTxn {
    pub txn_id: String,
    pub account_id: String,
    pub source: &'static str,
    pub kind: &'static str,
    pub posted_date: Option<NaiveDate>,
    pub authorized_date: Option<NaiveDate>,
    pub signed_amount: Decimal,
    pub currency: Option<String>,
    pub name: Option<String>,
    pub merchant_name: Option<String>,
    pub category_primary: Option<String>,
    pub category_detailed: Option<String>,
    pub category_confidence: Option<String>,
    pub payment_channel: Option<String>,
    pub pending: bool,
    pub pending_transaction_id: Option<String>,
    pub counterparties: Option<Value>,
    pub security_id: Option<String>,
    pub quantity: Option<Decimal>,
    pub price: Option<Decimal>,
    pub raw: Value,
}

/// Map a /transactions/sync entry. `kind` is 'credit' for credit accounts, else 'cash'.
pub fn from_plaid_txn(v: &Value, kind: &'static str) -> Option<CanonTxn> {
    let pfc = v.get("personal_finance_category");
    Some(CanonTxn {
        txn_id: s(v, "transaction_id")?,
        account_id: s(v, "account_id")?,
        source: "plaid",
        kind,
        posted_date: date(v, "date"),
        authorized_date: date(v, "authorized_date"),
        signed_amount: -dec(v, "amount")?,
        currency: currency(v),
        // `name` is deprecated; prefer merchant_name, then the raw institution string.
        name: s(v, "merchant_name")
            .or_else(|| s(v, "original_description"))
            .or_else(|| s(v, "name")),
        merchant_name: s(v, "merchant_name"),
        category_primary: pfc.and_then(|p| s(p, "primary")),
        category_detailed: pfc.and_then(|p| s(p, "detailed")),
        category_confidence: pfc.and_then(|p| s(p, "confidence_level")),
        payment_channel: s(v, "payment_channel"),
        pending: b(v, "pending").unwrap_or(false),
        pending_transaction_id: s(v, "pending_transaction_id"),
        counterparties: f(v, "counterparties").cloned(),
        security_id: None,
        quantity: None,
        price: None,
        raw: v.clone(),
    })
}

/// Map a /investments/transactions/get entry.
pub fn from_plaid_investment_txn(v: &Value) -> Option<CanonTxn> {
    Some(CanonTxn {
        txn_id: s(v, "investment_transaction_id")?,
        account_id: s(v, "account_id")?,
        source: "plaid",
        kind: "investment",
        posted_date: date(v, "date"),
        authorized_date: None,
        signed_amount: -dec(v, "amount")?,
        currency: currency(v),
        name: s(v, "name"),
        merchant_name: None,
        category_primary: s(v, "type").map(|t| t.to_uppercase()),
        category_detailed: s(v, "subtype").map(|t| t.to_uppercase()),
        category_confidence: None,
        payment_channel: None,
        pending: false,
        pending_transaction_id: None,
        counterparties: None,
        security_id: s(v, "security_id"),
        quantity: dec(v, "quantity"),
        price: dec(v, "price"),
        raw: v.clone(),
    })
}

/// Map an Enrich result for a CSV row. `signed` is already in OUR convention.
pub fn from_enriched(
    id: String,
    account_id: String,
    date: NaiveDate,
    description: String,
    signed: Decimal,
    currency: String,
    enrichments: &Value,
) -> CanonTxn {
    let pfc = enrichments.get("personal_finance_category");
    CanonTxn {
        txn_id: id,
        account_id,
        source: "csv",
        kind: "imported",
        posted_date: Some(date),
        authorized_date: None,
        signed_amount: signed,
        currency: Some(currency),
        name: s(enrichments, "merchant_name").or(Some(description)),
        merchant_name: s(enrichments, "merchant_name"),
        category_primary: pfc.and_then(|p| s(p, "primary")),
        category_detailed: pfc.and_then(|p| s(p, "detailed")),
        category_confidence: pfc.and_then(|p| s(p, "confidence_level")),
        payment_channel: s(enrichments, "payment_channel"),
        pending: false,
        pending_transaction_id: None,
        counterparties: f(enrichments, "counterparties").cloned(),
        security_id: None,
        quantity: None,
        price: None,
        raw: enrichments.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plaid_outflow_becomes_negative() {
        let t = from_plaid_txn(
            &json!({"transaction_id":"t1","account_id":"a1","amount":12.34,"date":"2026-01-02",
                    "merchant_name":"Coffee","iso_currency_code":"USD","pending":false}),
            "cash",
        )
        .unwrap();
        assert_eq!(t.signed_amount.to_string(), "-12.34");
        assert_eq!(t.name.as_deref(), Some("Coffee"));
    }

    #[test]
    fn plaid_inflow_becomes_positive() {
        let t = from_plaid_txn(
            &json!({"transaction_id":"t2","account_id":"a1","amount":-500.0,"date":"2026-01-03"}),
            "cash",
        )
        .unwrap();
        assert!(t.signed_amount.is_sign_positive());
    }

    #[test]
    fn investment_sale_is_inflow() {
        // sale: negative quantity AND negative Plaid amount -> cash in for us
        let t = from_plaid_investment_txn(
            &json!({"investment_transaction_id":"i1","account_id":"a2","amount":-1000.0,
                    "quantity":-10.0,"date":"2026-01-04","type":"sell"}),
        )
        .unwrap();
        assert!(t.signed_amount.is_sign_positive());
        assert_eq!(t.category_primary.as_deref(), Some("SELL"));
    }

    #[test]
    fn nullable_fields_do_not_panic() {
        let t = from_plaid_txn(
            &json!({"transaction_id":"t3","account_id":"a1","amount":1,"merchant_name":null,
                    "personal_finance_category":null,"counterparties":null}),
            "credit",
        )
        .unwrap();
        assert!(t.category_primary.is_none() && t.merchant_name.is_none());
    }
}
