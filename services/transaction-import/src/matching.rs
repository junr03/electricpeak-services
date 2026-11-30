use std::collections::HashMap;

use chrono::NaiveDate;
use rust_decimal::Decimal;

use crate::Transaction;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct TransactionKey {
    pub date: NaiveDate,
    pub amount: Decimal,
    pub name: String,
    pub account: String,
    pub account_mask: Option<String>,
}

impl From<&Transaction> for TransactionKey {
    fn from(record: &Transaction) -> Self {
        Self {
            date: record.date,
            amount: record.amount,
            name: record.name.clone(),
            account: record.account.clone(),
            account_mask: record.account_mask.clone(),
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
struct SettlementKey {
    date: NaiveDate,
    amount: Decimal,
    account: String,
    account_mask: Option<String>,
}

impl From<&TransactionKey> for SettlementKey {
    fn from(key: &TransactionKey) -> Self {
        Self {
            date: key.date,
            amount: key.amount,
            account: key.account.clone(),
            account_mask: key.account_mask.clone(),
        }
    }
}

pub(crate) struct StoredTransaction {
    pub id: i64,
    pub key: TransactionKey,
    pub status: String,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ImportAction {
    pub skip: bool,
    /// An existing duplicate to retain instead of inserting this CSV row.
    pub existing_id: Option<i64>,
    /// A stored pending row whose annotations move to the retained posted row.
    pub pending_id: Option<i64>,
}

struct Candidate {
    id: Option<i64>,
    key: TransactionKey,
    status: String,
    used: bool,
    removed: bool,
}

/// Resolve posted rows first, then compare pending snapshots with the final
/// posted population. Never use a newly inserted row to collapse repeated
/// purchases of the same status within an export.
pub(crate) fn plan_import(
    records: &[Transaction],
    stored: Vec<StoredTransaction>,
) -> Vec<ImportAction> {
    let keys: Vec<_> = records.iter().map(TransactionKey::from).collect();
    let mut posted_counts = HashMap::new();
    let mut pending_counts = HashMap::new();
    for (record, key) in records.iter().zip(&keys) {
        let counts = match record.status.as_str() {
            "posted" => &mut posted_counts,
            "pending" => &mut pending_counts,
            _ => continue,
        };
        *counts.entry(SettlementKey::from(key)).or_insert(0usize) += 1;
    }
    let mut candidates: Vec<_> = stored
        .into_iter()
        .map(|row| Candidate {
            id: Some(row.id),
            key: row.key,
            status: row.status,
            used: false,
            removed: false,
        })
        .collect();
    let mut actions = vec![ImportAction::default(); records.len()];
    let mut new_posted = Vec::new();

    for (index, record) in records
        .iter()
        .enumerate()
        .filter(|(_, r)| r.status == "posted")
    {
        let key = &keys[index];
        let settlement = SettlementKey::from(key);
        let duplicate = candidates
            .iter()
            .position(|c| !c.used && !c.removed && c.status == "posted" && c.key == *key);
        let group: Vec<_> = candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| !c.removed && SettlementKey::from(&c.key) == settlement)
            .collect();
        let pending: Vec<_> = group
            .iter()
            .filter(|(_, c)| c.status == "pending")
            .collect();
        let posted = group.iter().filter(|(_, c)| c.status == "posted").count();
        // An amount/account/date match is not sufficient when either side has
        // multiple candidates. Keep those rows for explicit human review.
        let replacement = if posted_counts[&settlement] == 1
            && pending.len() == 1
            && group.len() == pending.len() + posted
            && (posted == 0 || (posted == 1 && duplicate.is_some()))
        {
            Some(pending[0].0)
        } else {
            None
        };
        if let Some(pending_index) = replacement {
            actions[index].pending_id = candidates[pending_index].id;
            candidates[pending_index].removed = true;
        }
        if let Some(existing_index) = duplicate {
            candidates[existing_index].used = true;
            actions[index].skip = true;
            actions[index].existing_id = candidates[existing_index].id;
        } else {
            new_posted.push(Candidate {
                id: None,
                key: TransactionKey::from(record),
                status: record.status.clone(),
                used: false,
                removed: false,
            });
        }
    }

    candidates.extend(new_posted);
    // A posted row can cover its own CSV occurrence and a pending version of
    // that occurrence. Independent counters prevent stale pending resurrection.
    for candidate in &mut candidates {
        candidate.used = false;
    }
    for (index, record) in records
        .iter()
        .enumerate()
        .filter(|(_, r)| r.status != "posted")
    {
        let key = &keys[index];
        let duplicate = if record.status == "pending" {
            candidates
                .iter()
                .position(|c| !c.used && !c.removed && c.status == "posted" && c.key == *key)
                .or_else(|| {
                    candidates.iter().position(|c| {
                        !c.used && !c.removed && c.status == "pending" && c.key == *key
                    })
                })
        } else {
            candidates
                .iter()
                .position(|c| !c.used && !c.removed && c.status == record.status && c.key == *key)
        };
        let duplicate = duplicate.or_else(|| {
            if record.status != "pending" {
                return None;
            }
            let settlement = SettlementKey::from(key);
            let group: Vec<_> = candidates
                .iter()
                .enumerate()
                .filter(|(_, c)| !c.removed && SettlementKey::from(&c.key) == settlement)
                .collect();
            if pending_counts[&settlement] == 1
                && group.len() == 1
                && group[0].1.status == "posted"
                && !group[0].1.used
            {
                Some(group[0].0)
            } else {
                None
            }
        });
        if let Some(existing_index) = duplicate {
            candidates[existing_index].used = true;
            actions[index].skip = true;
            actions[index].existing_id = candidates[existing_index].id;
        }
    }
    actions
}
