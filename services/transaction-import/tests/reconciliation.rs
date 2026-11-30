use std::{
    env,
    time::{SystemTime, UNIX_EPOCH},
};

use postgres::{Client, NoTls};
use transaction_import::{ImportOutcome, import_csv};

fn fixture(label: &str) -> (Client, String, String) {
    let client = Client::connect(&env::var("TEST_DATABASE_URL").unwrap(), NoTls).unwrap();
    let marker = format!(
        "{label}-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let csv = include_str!("../examples/transactions.csv")
        .replace("Example Store", &marker)
        .replace("Example Card", &format!("{marker}-card"));
    (client, marker, csv)
}

fn import(client: &mut Client, csv: &str, inserted: usize, skipped: usize, reconciled: usize) {
    assert_eq!(
        import_csv(client, "fixture.csv", csv.as_bytes()).unwrap(),
        ImportOutcome::Imported {
            inserted,
            skipped,
            reconciled
        }
    );
}

#[test]
#[ignore = "requires TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
fn posted_replaces_pending_and_retains_annotations_and_audit() {
    let (mut client, marker, pending) = fixture("replace");
    import(&mut client, &pending, 1, 0, 0);
    let id: i64 = client.query_one(
        "UPDATE transaction_import.transactions SET category = 'Reviewed', parent_category = 'Parent',
         subcategory = 'Keep subcategory', tags = 'Keep tags', note = 'Keep note', recurring = 'monthly',
         excluded = false, is_extraordinary = true WHERE name = $1 RETURNING id", &[&marker]
    ).unwrap().get(0);
    let posted = pending
        .replace("pending", "posted")
        .replace(&format!("\"{marker}\""), &format!("\"{marker}-posted\""));
    import(&mut client, &posted, 1, 0, 1);
    assert!(
        client
            .query(
                "SELECT id FROM transaction_import.transactions WHERE id = $1",
                &[&id]
            )
            .unwrap()
            .is_empty()
    );
    let row = client.query_one(
        "SELECT s.id, s.status, s.name, s.amount::text, s.category, s.parent_category, s.subcategory,
         s.tags, s.note, s.recurring, s.excluded, s.is_extraordinary, a.pending_row->>'status',
         a.posted_row_before->>'category', s.row_number
         FROM transaction_import.pending_reconciliations a
         JOIN transaction_import.transactions s ON s.id = a.posted_id WHERE a.pending_id = $1", &[&id]
    ).unwrap();
    assert_ne!(row.get::<_, i64>(0), id);
    assert_eq!(row.get::<_, String>(1), "posted");
    assert_eq!(row.get::<_, String>(2), format!("{marker}-posted"));
    assert_eq!(row.get::<_, String>(3), "12.34");
    for (column, expected) in [
        (4, "Reviewed"),
        (5, "Parent"),
        (6, "Keep subcategory"),
        (7, "Keep tags"),
        (8, "Keep note"),
        (9, "monthly"),
        (12, "pending"),
        (13, "Returns"),
    ] {
        assert_eq!(row.get::<_, String>(column), expected);
    }
    assert!(!row.get::<_, bool>(10));
    assert!(row.get::<_, bool>(11));
    assert_eq!(row.get::<_, i64>(14), 1);
    // New file bytes with a stale pending description cannot resurrect the row.
    import(&mut client, &pending.replace('\n', "\r\n"), 0, 1, 0);
    assert_eq!(
        import_csv(&mut client, "same.csv", posted.as_bytes()).unwrap(),
        ImportOutcome::AlreadyImported
    );
}

#[test]
#[ignore = "requires TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
fn pending_and_posted_in_one_file_prefer_posted_in_either_order() {
    for pending_first in [true, false] {
        let (mut client, marker, pending) = fixture("file-order");
        let (header, row) = pending.split_once('\n').unwrap();
        let posted = row.replace("pending", "posted");
        let csv = if pending_first {
            format!("{header}\n{row}{posted}")
        } else {
            format!("{header}\n{posted}{row}")
        };
        import(&mut client, &csv, 1, 1, 0);
        let row = client
            .query_one(
                "SELECT count(*), min(status) FROM transaction_import.transactions WHERE name = $1",
                &[&marker],
            )
            .unwrap();
        assert_eq!(row.get::<_, i64>(0), 1);
        assert_eq!(row.get::<_, String>(1), "posted");
    }
}

#[test]
#[ignore = "requires TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
fn ambiguous_repeated_amounts_and_changed_amounts_are_retained() {
    let (mut client, marker, pending) = fixture("ambiguous");
    let (header, row) = pending.split_once('\n').unwrap();
    import(
        &mut client,
        &format!(
            "{header}\n{row}{}",
            row.replace(&format!("\"{marker}\""), &format!("\"{marker}-other\""))
        ),
        2,
        0,
        0,
    );
    import(
        &mut client,
        &pending
            .replace("pending", "posted")
            .replace(&format!("\"{marker}\""), &format!("\"{marker}-settled\"")),
        1,
        0,
        0,
    );
    assert_eq!(client.query_one("SELECT count(*) FROM transaction_import.transactions WHERE name LIKE $1 AND status = 'pending'", &[&format!("{marker}%")]).unwrap().get::<_, i64>(0), 2);

    let (mut client, marker, pending) = fixture("different-fields");
    import(&mut client, &pending, 1, 0, 0);
    for variant in [
        pending.replace("12.34", "13.34"),
        pending.replace("12.34", "-12.34"),
        pending.replace("2026-01-15", "2026-01-16"),
        pending.replace(&format!("{marker}-card"), "Other Card"),
        pending.replace("0007", "0008"),
    ] {
        import(&mut client, &variant.replace("pending", "posted"), 1, 0, 0);
    }
    assert_eq!(client.query_one("SELECT count(*) FROM transaction_import.transactions WHERE name = $1 AND status = 'pending'", &[&marker]).unwrap().get::<_, i64>(0), 1);
}

#[test]
#[ignore = "requires TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
fn existing_posted_row_survives_legacy_pending_duplicate() {
    let (mut client, marker, pending) = fixture("legacy");
    import(&mut client, &pending, 1, 0, 0);
    client
        .execute(
            "UPDATE transaction_import.transactions SET subcategory = 'Reviewed' WHERE name = $1",
            &[&marker],
        )
        .unwrap();
    // Model a database populated by the earlier importer that retained both states.
    let posted_id: i64 = client.query_one(
        "INSERT INTO transaction_import.transactions
         (import_sha256,row_number,date,name,amount,status,category,excluded,transaction_type,account,account_mask)
         SELECT import_sha256,2,date,name,amount,'posted',category,excluded,transaction_type,account,account_mask
         FROM transaction_import.transactions WHERE name = $1 RETURNING id", &[&marker]).unwrap().get(0);
    import(&mut client, &pending.replace("pending", "posted"), 0, 1, 1);
    let row = client
        .query_one(
            "SELECT id, status, subcategory FROM transaction_import.transactions WHERE name = $1",
            &[&marker],
        )
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), posted_id);
    assert_eq!(row.get::<_, String>(1), "posted");
    assert_eq!(row.get::<_, String>(2), "Reviewed");
}

#[test]
#[ignore = "requires TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
fn reconciliation_and_audit_roll_back_with_a_later_insert_failure() {
    let (mut client, marker, pending) = fixture("rollback");
    import(&mut client, &pending, 1, 0, 0);
    let id: i64 = client
        .query_one(
            "SELECT id FROM transaction_import.transactions WHERE name = $1",
            &[&marker],
        )
        .unwrap()
        .get(0);
    let posted = pending.replace("pending", "posted");
    let (_, row) = posted.split_once('\n').unwrap();
    let bad = format!(
        "{posted}{}",
        row.replace(&marker, "bad\0name").replace("12.34", "99.00")
    );
    assert!(import_csv(&mut client, "bad.csv", bad.as_bytes()).is_err());
    assert_eq!(
        client
            .query_one(
                "SELECT status FROM transaction_import.transactions WHERE id = $1",
                &[&id]
            )
            .unwrap()
            .get::<_, String>(0),
        "pending"
    );
    assert_eq!(client.query_one("SELECT count(*) FROM transaction_import.pending_reconciliations WHERE pending_id = $1", &[&id]).unwrap().get::<_, i64>(0), 0);
}
