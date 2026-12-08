mod matching;

use anyhow::{Context, Result, bail};
use chrono::NaiveDate;
use matching::{StoredTransaction, TransactionKey, plan_import};
use postgres::Client;
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, de};
use sha2::{Digest, Sha256};

pub const HEADERS: [&str; 13] = [
    "date",
    "name",
    "amount",
    "status",
    "category",
    "parent category",
    "excluded",
    "tags",
    "type",
    "account",
    "account mask",
    "note",
    "recurring",
];

#[derive(Debug, Deserialize)]
pub struct Transaction {
    pub date: NaiveDate,
    pub name: String,
    #[serde(deserialize_with = "decimal")]
    pub amount: Decimal,
    pub status: String,
    pub category: Option<String>,
    #[serde(rename = "parent category")]
    pub parent_category: Option<String>,
    pub excluded: bool,
    pub tags: Option<String>,
    #[serde(rename = "type")]
    pub transaction_type: String,
    pub account: String,
    #[serde(rename = "account mask")]
    pub account_mask: Option<String>,
    pub note: Option<String>,
    pub recurring: Option<String>,
}

fn decimal<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Decimal, D::Error> {
    let value = String::deserialize(deserializer)?;
    Decimal::from_str_exact(&value).map_err(|_| {
        de::Error::custom("amount must be an exact decimal with at most 28 fractional digits")
    })
}

pub fn parse_csv(data: &[u8]) -> Result<Vec<Transaction>> {
    let mut reader = csv::ReaderBuilder::new().from_reader(data);
    let mut headers: Vec<_> = reader
        .headers()
        .context("Cannot read CSV header")?
        .iter()
        .collect();
    let mut expected = HEADERS.to_vec();
    headers.sort_unstable();
    expected.sort_unstable();
    if headers != expected {
        bail!(
            "CSV must contain exactly these headers (in any order): {}",
            HEADERS.join(", ")
        );
    }

    reader
        .deserialize()
        .enumerate()
        .map(|(index, record)| {
            record.with_context(|| format!("Invalid CSV data record {}", index + 1))
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub enum ImportOutcome {
    Imported {
        inserted: usize,
        skipped: usize,
        reconciled: usize,
    },
    AlreadyImported,
}

/// Validate before opening a DB transaction, then commit the entire file at once.
/// Match existing transactions one for one, preserving repeated purchases in an export.
pub fn import_csv(client: &mut Client, source_file: &str, data: &[u8]) -> Result<ImportOutcome> {
    let records = parse_csv(data)?;
    let hash = Sha256::digest(data).to_vec();
    let mut tx = client.transaction().context("Cannot begin import")?;
    // Serialize schema initialization and imports, including concurrent first runs.
    tx.query_one("SELECT pg_advisory_xact_lock(76523190428901)", &[])?;
    tx.batch_execute(include_str!("../migrations/001_initial.sql"))
        .context("Cannot initialize transaction_import schema")?;
    tx.batch_execute(include_str!("../migrations/002_pending_reconciliation.sql"))
        .context("Cannot initialize pending reconciliation metadata")?;
    let inserted = tx.execute(
        "INSERT INTO transaction_import.imports (sha256, source_file, row_count)
         VALUES ($1, $2, $3) ON CONFLICT (sha256) DO NOTHING",
        &[&hash, &source_file, &(records.len() as i64)],
    )?;
    if inserted == 0 {
        tx.commit()?;
        return Ok(ImportOutcome::AlreadyImported);
    }

    let mut stored = Vec::new();
    if let (Some(first), Some(last)) = (
        records.iter().map(|record| record.date).min(),
        records.iter().map(|record| record.date).max(),
    ) {
        for row in tx.query(
            "SELECT id, date, amount, name, account, account_mask, status
             FROM transaction_import.transactions WHERE date BETWEEN $1 AND $2
             ORDER BY id FOR UPDATE",
            &[&first, &last],
        )? {
            stored.push(StoredTransaction {
                id: row.get(0),
                key: TransactionKey {
                    date: row.get(1),
                    amount: row.get(2),
                    name: row.get(3),
                    account: row.get(4),
                    account_mask: row.get(5),
                },
                status: row.get(6),
            });
        }
    }
    let actions = plan_import(&records, stored);

    let statement = tx.prepare(
        "INSERT INTO transaction_import.transactions
         (import_sha256, row_number, date, name, amount, status, category,
          parent_category, excluded, tags, transaction_type, account, account_mask, note, recurring)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15) RETURNING id",
    )?;
    let mut skipped = 0;
    let mut reconciled = 0;
    // Execute posted rows first, consistent with the matching plan.
    let mut order: Vec<_> = (0..records.len()).collect();
    order.sort_by_key(|&index| records[index].status != "posted");
    for index in order {
        let record = &records[index];
        let action = actions[index];
        let posted_id = if action.skip {
            skipped += 1;
            action.existing_id
        } else {
            Some(
                tx.query_one(
                    &statement,
                    &[
                        &hash,
                        &((index + 1) as i64),
                        &record.date,
                        &record.name,
                        &record.amount,
                        &record.status,
                        &record.category,
                        &record.parent_category,
                        &record.excluded,
                        &record.tags,
                        &record.transaction_type,
                        &record.account,
                        &record.account_mask,
                        &record.note,
                        &record.recurring,
                    ],
                )
                .with_context(|| format!("Cannot insert CSV data record {}", index + 1))?
                .get::<_, i64>(0),
            )
        };
        if let Some(pending_id) = action.pending_id {
            merge_pending(
                &mut tx,
                pending_id,
                posted_id.context("Reconciliation requires a retained posted row")?,
            )?;
            reconciled += 1;
        }
    }
    tx.commit().context("Cannot commit import")?;
    Ok(ImportOutcome::Imported {
        inserted: records.len() - skipped,
        skipped,
        reconciled,
    })
}

fn merge_pending(
    tx: &mut postgres::Transaction<'_>,
    pending_id: i64,
    posted_id: i64,
) -> Result<()> {
    let archived = tx.execute(
        "INSERT INTO transaction_import.pending_reconciliations
         (pending_id, posted_id, pending_row, posted_row_before)
         SELECT p.id, s.id, to_jsonb(p), to_jsonb(s)
         FROM transaction_import.transactions p, transaction_import.transactions s
         WHERE p.id = $1 AND s.id = $2 AND p.status = 'pending' AND s.status = 'posted'",
        &[&pending_id, &posted_id],
    )?;
    if archived != 1 {
        bail!("Pending reconciliation no longer has both expected rows");
    }
    tx.execute(
        "UPDATE transaction_import.transactions s SET
           category = COALESCE(p.category, s.category),
           parent_category = CASE WHEN p.category IS NOT NULL THEN p.parent_category ELSE s.parent_category END,
           subcategory = CASE WHEN p.subcategory IS NOT NULL THEN p.subcategory
             WHEN p.category IS NOT NULL AND p.category IS DISTINCT FROM s.category THEN NULL
             ELSE s.subcategory END,
           excluded = p.excluded,
           tags = COALESCE(p.tags, s.tags), note = COALESCE(p.note, s.note),
           recurring = COALESCE(p.recurring, s.recurring),
           is_extraordinary = p.is_extraordinary
         FROM transaction_import.transactions p WHERE p.id = $1 AND s.id = $2",
        &[&pending_id, &posted_id],
    )?;
    tx.execute(
        "DELETE FROM transaction_import.transactions WHERE id = $1",
        &[&pending_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = include_str!("../examples/transactions.csv");

    #[test]
    fn reads_export_without_losing_precision_or_optional_values() {
        let records = parse_csv(SAMPLE.as_bytes()).unwrap();
        let row = &records[0];
        assert_eq!(row.date, NaiveDate::from_ymd_opt(2026, 1, 15).unwrap());
        assert_eq!(row.amount.to_string(), "12.34");
        assert_eq!(row.category.as_deref(), Some("Returns"));
        assert!(row.excluded);
        assert_eq!(row.parent_category, None);
        assert_eq!(row.tags, None);
        assert_eq!(row.note, None);
        assert_eq!(row.recurring, None);
        assert_eq!(row.account_mask.as_deref(), Some("0007"));
    }

    #[test]
    fn preserves_negative_amounts_leading_zeroes_and_quoted_text() {
        let data = SAMPLE
            .replace("12.34", "-0.1234567890123456789012345678")
            .replace("0007", "0019")
            .replace("Example Store", "Café, \"\"books\"\"\nshop");
        let row = parse_csv(data.as_bytes()).unwrap().remove(0);
        assert_eq!(row.amount.to_string(), "-0.1234567890123456789012345678");
        assert_eq!(row.account_mask.as_deref(), Some("0019"));
        assert_eq!(row.name, "Café, \"books\"\nshop");
    }

    #[test]
    fn rejects_invalid_values_and_inexact_amounts() {
        for data in [
            SAMPLE.replace("2026-01-15", "2026-02-30"),
            SAMPLE.replace("12.34", "NaN"),
            SAMPLE.replace("12.34", "0.12345678901234567890123456789"),
            SAMPLE.replace("true", "maybe"),
            SAMPLE.replace("12.34", ""),
            format!("{SAMPLE}too,few,columns\n"),
        ] {
            assert!(parse_csv(data.as_bytes()).is_err());
        }
    }

    #[test]
    fn requires_the_complete_header_even_for_empty_exports() {
        for data in ["", "date,name\n", "date,date\n"] {
            assert!(parse_csv(data.as_bytes()).is_err());
        }
        assert!(
            parse_csv(format!("{}\n", HEADERS.join(",")).as_bytes())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn matches_columns_by_header_in_any_order() {
        let mut reader = csv::Reader::from_reader(SAMPLE.as_bytes());
        let mut writer = csv::Writer::from_writer(Vec::new());
        writer
            .write_record(reader.headers().unwrap().iter().rev())
            .unwrap();
        for record in reader.records() {
            writer.write_record(record.unwrap().iter().rev()).unwrap();
        }
        let rows = parse_csv(&writer.into_inner().unwrap()).unwrap();
        assert_eq!(rows[0].name, "Example Store");
    }
}
