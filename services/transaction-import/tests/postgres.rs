use std::{
    env,
    sync::{Arc, Barrier},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use postgres::{Client, NoTls};
use transaction_import::{ImportOutcome, import_csv};

#[test]
#[ignore = "requires TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
fn imports_exact_values_deduplicates_files_and_rolls_back_failures() {
    let mut client = Client::connect(&env::var("TEST_DATABASE_URL").unwrap(), NoTls).unwrap();
    let marker = format!(
        "integration-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let sample = include_str!("../examples/transactions.csv")
        .replace("Example Store", &marker)
        .replace("Example Card", &format!("{marker}-card"));
    let (header, row) = sample.split_once('\n').unwrap();
    // Identical rows can represent separate purchases. Preserve both.
    let data = format!("{header}\n{row}{row}");
    assert_eq!(
        import_csv(
            &mut client,
            &format!("{marker}-sample.csv"),
            data.as_bytes()
        )
        .unwrap(),
        ImportOutcome::Imported {
            inserted: 2,
            skipped: 0,
            reconciled: 0
        }
    );
    assert_eq!(
        import_csv(
            &mut client,
            &format!("{marker}-renamed.csv"),
            data.as_bytes()
        )
        .unwrap(),
        ImportOutcome::AlreadyImported
    );
    let rows = client
        .query(
            "SELECT date::text, amount::text, excluded, account_mask, parent_category,
         tags, note, recurring, transaction_type, category, status, account
         FROM transaction_import.transactions WHERE name = $1 ORDER BY row_number",
            &[&marker],
        )
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get::<_, String>(0), "2026-01-15");
    assert_eq!(rows[0].get::<_, String>(1), "12.34");
    assert!(rows[0].get::<_, bool>(2));
    assert_eq!(rows[0].get::<_, String>(3), "0007");
    for column in 4..=7 {
        assert_eq!(rows[0].get::<_, Option<String>>(column), None);
    }
    assert_eq!(rows[0].get::<_, String>(8), "regular");
    assert_eq!(rows[0].get::<_, String>(9), "Returns");
    assert_eq!(rows[0].get::<_, String>(10), "pending");
    assert_eq!(rows[0].get::<_, String>(11), format!("{marker}-card"));

    let count = |client: &mut Client| -> (i64, i64) {
        let row = client
            .query_one(
                "SELECT (SELECT count(*) FROM transaction_import.imports WHERE source_file LIKE $1),
                    (SELECT count(*) FROM transaction_import.transactions t
                     JOIN transaction_import.imports i ON i.sha256 = t.import_sha256
                     WHERE i.source_file LIKE $1)",
                &[&format!("{marker}-%")],
            )
            .unwrap();
        (row.get(0), row.get(1))
    };
    let before = count(&mut client);
    let malformed = format!("{data}invalid,row\n");
    assert!(
        import_csv(
            &mut client,
            &format!("{marker}-invalid.csv"),
            malformed.as_bytes()
        )
        .is_err()
    );
    assert_eq!(count(&mut client), before);

    // NUL is valid UTF-8/CSV but forbidden by PostgreSQL TEXT. The first insert
    // succeeds before the second fails, proving the entire import rolls back.
    let db_failure = format!(
        "{header}\n{}{}",
        row.replace(&format!("\"{marker}\""), &format!("\"{marker}-new\"")),
        row.replace(&marker, "bad\0name")
    );
    assert!(
        import_csv(
            &mut client,
            &format!("{marker}-db-failure.csv"),
            db_failure.as_bytes()
        )
        .is_err()
    );
    assert_eq!(count(&mut client), before);

    let precise = sample
        .replace("12.34", "-0.1234567890123456789012345678")
        .replace("0007", "0019");
    assert_eq!(
        import_csv(
            &mut client,
            &format!("{marker}-precise.csv"),
            precise.as_bytes()
        )
        .unwrap(),
        ImportOutcome::Imported {
            inserted: 1,
            skipped: 0,
            reconciled: 0
        }
    );
    let row = client
        .query_one(
            "SELECT amount::text, account_mask FROM transaction_import.transactions
         WHERE name = $1 AND amount < 0",
            &[&marker],
        )
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "-0.1234567890123456789012345678");
    assert_eq!(row.get::<_, String>(1), "0019");
}

#[test]
#[ignore = "requires TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
fn skips_overlap_preserves_edits_and_matches_repeated_purchases_one_for_one() {
    let mut client = Client::connect(&env::var("TEST_DATABASE_URL").unwrap(), NoTls).unwrap();
    let marker = format!(
        "overlap-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let sample = include_str!("../examples/transactions.csv")
        .replace("Example Store", &marker)
        .replace("Example Card", &format!("{marker}-card"))
        .replace("pending", "posted");
    let (header, row) = sample.split_once('\n').unwrap();
    assert_eq!(
        import_csv(
            &mut client,
            &format!("{marker}-first.csv"),
            sample.as_bytes()
        )
        .unwrap(),
        ImportOutcome::Imported {
            inserted: 1,
            skipped: 0,
            reconciled: 0
        }
    );

    // Local edits survive later exports, and decimal scale does not change identity.
    client.execute(
        "UPDATE transaction_import.transactions SET category = 'Edited', note = 'Keep me' WHERE name = $1", &[&marker]).unwrap();
    let changed = row.replace("12.34", "12.3400");
    let extra = row.replace(&format!("\"{marker}\""), &format!("\"{marker}-new\""));
    let overlap = format!("{header}\n{changed}{extra}");
    assert_eq!(
        import_csv(
            &mut client,
            &format!("{marker}-overlap.csv"),
            overlap.as_bytes()
        )
        .unwrap(),
        ImportOutcome::Imported {
            inserted: 1,
            skipped: 1,
            reconciled: 0
        }
    );
    let stored = client
        .query_one(
            "SELECT category, note, status FROM transaction_import.transactions WHERE name = $1",
            &[&marker],
        )
        .unwrap();
    assert_eq!(stored.get::<_, String>(0), "Edited");
    assert_eq!(stored.get::<_, String>(1), "Keep me");
    assert_eq!(stored.get::<_, String>(2), "posted");

    // One existing occurrence matches just one of three CSV occurrences.
    let repeated = format!("{header}\n{row}{row}{row}");
    assert_eq!(
        import_csv(
            &mut client,
            &format!("{marker}-repeated.csv"),
            repeated.as_bytes()
        )
        .unwrap(),
        ImportOutcome::Imported {
            inserted: 2,
            skipped: 1,
            reconciled: 0
        }
    );
    // A shorter or reordered export cannot add another copy or remove stored rows.
    let subset = format!("{header}\n{extra}{changed}{changed}");
    assert_eq!(
        import_csv(
            &mut client,
            &format!("{marker}-subset.csv"),
            subset.as_bytes()
        )
        .unwrap(),
        ImportOutcome::Imported {
            inserted: 0,
            skipped: 3,
            reconciled: 0
        }
    );
    assert_eq!(
        import_csv(
            &mut client,
            &format!("{marker}-renamed.csv"),
            subset.as_bytes()
        )
        .unwrap(),
        ImportOutcome::AlreadyImported
    );
    assert_eq!(
        client
            .query_one(
                "SELECT count(*) FROM transaction_import.transactions WHERE name = $1",
                &[&marker]
            )
            .unwrap()
            .get::<_, i64>(0),
        3
    );

    let audit = client
        .query_one(
            "SELECT i.row_count, count(t.id) FROM transaction_import.imports i
         LEFT JOIN transaction_import.transactions t ON t.import_sha256 = i.sha256
         WHERE i.source_file = $1 GROUP BY i.sha256",
            &[&format!("{marker}-subset.csv")],
        )
        .unwrap();
    assert_eq!(audit.get::<_, i64>(0), 3);
    assert_eq!(audit.get::<_, i64>(1), 0);

    // Different merchants, accounts, masks, dates or signed amounts stay distinct.
    let variants = [
        row.replace(&format!("\"{marker}\""), &format!("\"{marker}-other\"")),
        row.replace(&format!("{marker}-card"), "Another Card"),
        row.replace("0007", "0008"),
        row.replace("\"0007\"", ""),
        row.replace("2026-01-15", "2026-01-16"),
        row.replace("12.34", "-12.34"),
        row.replace("12.34", "12.35"),
    ]
    .concat();
    let distinct = format!("{header}\n{variants}");
    assert_eq!(
        import_csv(
            &mut client,
            &format!("{marker}-distinct.csv"),
            distinct.as_bytes()
        )
        .unwrap(),
        ImportOutcome::Imported {
            inserted: 7,
            skipped: 0,
            reconciled: 0
        }
    );
    // Empty optional masks also match on subsequent exports.
    let reordered = format!("{header}\n{variants}{row}");
    assert_eq!(
        import_csv(
            &mut client,
            &format!("{marker}-again.csv"),
            reordered.as_bytes()
        )
        .unwrap(),
        ImportOutcome::Imported {
            inserted: 0,
            skipped: 8,
            reconciled: 0
        }
    );
    let empty = format!("{header}\n");
    assert!(matches!(
        import_csv(
            &mut client,
            &format!("{marker}-empty.csv"),
            empty.as_bytes()
        )
        .unwrap(),
        ImportOutcome::Imported {
            inserted: 0,
            skipped: 0,
            reconciled: 0
        } | ImportOutcome::AlreadyImported
    ));
}

#[test]
#[ignore = "requires TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
fn concurrent_overlapping_exports_do_not_duplicate_transactions() {
    let marker = format!(
        "concurrent-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let sample = include_str!("../examples/transactions.csv")
        .replace("Example Store", &marker)
        .replace("Example Card", &format!("{marker}-card"));
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = [sample.clone(), sample.replace("pending", "posted")]
        .into_iter()
        .map(|data| {
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let mut client =
                    Client::connect(&env::var("TEST_DATABASE_URL").unwrap(), NoTls).unwrap();
                barrier.wait();
                import_csv(&mut client, "concurrent.csv", data.as_bytes()).unwrap()
            })
        })
        .collect();
    let outcomes: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    let total = outcomes
        .iter()
        .map(|o| match o {
            ImportOutcome::Imported {
                inserted, skipped, ..
            } => inserted + skipped,
            ImportOutcome::AlreadyImported => 0,
        })
        .sum::<usize>();
    assert_eq!(total, 2);
    let mut client = Client::connect(&env::var("TEST_DATABASE_URL").unwrap(), NoTls).unwrap();
    assert_eq!(
        client
            .query_one(
                "SELECT count(*) FROM transaction_import.transactions WHERE name = $1",
                &[&marker]
            )
            .unwrap()
            .get::<_, i64>(0),
        1
    );
    assert_eq!(
        client
            .query_one(
                "SELECT count(*) FROM transaction_import.transactions WHERE name = $1 AND status = 'posted'",
                &[&marker]
            )
            .unwrap()
            .get::<_, i64>(0),
        1
    );
}
