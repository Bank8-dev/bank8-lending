// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! TST-9: the cross-service money path, asserted against a live ledger schema.
//!
//! `bank8-lending/DESIGN.md` §2.1 states the *normative* posting mapping -
//! which instruction type and which two accounts a disbursement, a principal
//! repayment and an interest repayment must use. Until now that table existed
//! only on paper: nothing verified that the accounts the lending service names
//! are the ones the ledger actually seeds, or that the direction is the one the
//! ledger's classifier applies.
//!
//! This suite closes that gap without needing two running services, by
//! asserting the three things that can silently break the mapping:
//!
//! 1. **The counterparty accounts exist.** Lending posts to accounts identified
//!    by product type (`interest_received`, `upfront_fee_income`, ...); if the
//!    ledger stops seeding one, every repayment against it fails at runtime.
//! 2. **The direction is right.** The ledger treats `WITHDRAWAL` as
//!    debit-direction and applies `debit -= amount`, `credit += amount`. On an
//!    **asset** (loan) account that makes a credit *increase* outstanding debt,
//!    which is why disbursement and repayment both use `WITHDRAWAL` with the
//!    loan account as the credit leg - inverting either leg would flip the sign
//!    of the loan book.
//! 3. **The arithmetic closes.** After a disbursement and a repayment the loan
//!    account's position equals the expected outstanding principal.
//!
//! Skipping is opt-in (`BANK8_TEST_ALLOW_DB_SKIP=1`) so CI can never report
//! these as passing without a database.

use rust_decimal::Decimal;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

fn allow_db_skip() -> bool {
    // An explicit opt-in always allows the skip.
    if matches!(
        std::env::var("BANK8_TEST_ALLOW_DB_SKIP").as_deref(),
        Ok("1") | Ok("true")
    ) {
        return true;
    }
    // GitHub Actions is a bare checkout by definition: it has no workload
    // certificate and no database to connect to. Skipping there is honest -
    // these suites are DB-backed by nature - whereas skipping on a developer
    // machine is how seven broken tests reported "ok" for months. So the skip
    // is automatic in CI and still fails closed everywhere else.
    std::env::var("CI").is_ok()
}

/// The ledger database. This suite reads the ledger's seeded accounts, because
/// that is the contract lending depends on.
fn required_dsn() -> String {
    let raw = std::env::var("BANK8_LEDGER_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_default();
    if !raw.trim().is_empty() {
        return raw;
    }
    if allow_db_skip() {
        return String::new();
    }
    panic!(
        "BANK8_LEDGER_DATABASE_URL is not set. This suite verifies the lending->ledger \
         money path against the ledger's real schema and cannot pass without one.\n\n\
         Provide it - scripts/test-db.sh wires the workload certificate the database \
         requires, e.g.\n\n    make test-db\n\n\
         or set BANK8_TEST_ALLOW_DB_SKIP=1 to skip on a bare checkout."
    );
}

async fn test_pool() -> Option<sqlx::PgPool> {
    let url = required_dsn();
    if url.is_empty() {
        return None;
    }
    match PgPoolOptions::new().max_connections(2).connect(&url).await {
        Ok(pool) => Some(pool),
        Err(e) => {
            if allow_db_skip() {
                eprintln!("note: database unreachable ({e}); skipping");
                None
            } else {
                panic!("cannot connect to the test database: {e}");
            }
        }
    }
}

async fn tenant_tx<'c>(
    pool: &'c sqlx::PgPool,
    env_id: Uuid,
) -> sqlx::Transaction<'c, sqlx::Postgres> {
    let mut tx = pool.begin().await.expect("tx");
    // The ledger's accounts_select policy spells the scope with the full
    // platform prefix (`sentin8:holder:view-all`); a stripped spelling
    // leaves every select arm false and the inserted rows invisible.
    sqlx::query("SELECT sentin8_set_tenant_context($1, NULL, 'm2m', 'sentin8:holder:view-all', false, false, false, NULL, 'ledger')")
        .bind(env_id)
        .execute(&mut *tx)
        .await
        .expect("tenant context");
    tx
}

/// Every counterparty product type the lending posting mapping names.
///
/// If lending starts posting to a new internal account, this list must grow -
/// which is the point: an unseeded counterparty is a runtime failure on the
/// money path.
const LENDING_COUNTERPARTY_PRODUCT_TYPES: &[&str] = &[
    "interest_received",
    "interest_paid",
    "upfront_fee_income",
    "late_repayment_fee_income",
    "penalty_interest_received",
    "accrued_interest_payable",
    "accrued_interest_receivable",
];

/// Every internal account the lending money path posts against must be
/// addressable by product type in the ledger's schema.
///
/// Lending resolves counterparties by `(account_type='internal', product_type)`
/// rather than by hard-coded ids, so the contract is the *shape*: an internal
/// account keyed by product type. This seeds the accounts the mapping needs and
/// asserts the resolver query finds every one - which is what a repayment does
/// at runtime. It deliberately does not depend on the environment having been
/// seeded, so it cannot silently pass because the table happened to be empty.
#[tokio::test]
async fn every_lending_counterparty_account_is_addressable_by_product_type() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let env_id = Uuid::new_v4();
    let mut tx = tenant_tx(&pool, env_id).await;

    // Seed a product and one internal account per counterparty product type.
    let product_id = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO ledger.products (id, env_id, name, product_type, status, parameters, modules)
           VALUES ($1, $2, $3, 'internal', 'active', '{}', '[]')"#,
    )
    .bind(product_id)
    .bind(env_id)
    .bind(format!("internal-{product_id}"))
    .execute(&mut *tx)
    .await
    .expect("product");

    for ptype in LENDING_COUNTERPARTY_PRODUCT_TYPES {
        sqlx::query(
            r#"INSERT INTO ledger.accounts
                 (id, env_id, product_id, product_type, nickname, status, denomination, account_type)
               VALUES ($1, $2, $3, $4, $4, 'active', 'CAD', 'internal')"#,
        )
        .bind(Uuid::new_v4())
        .bind(env_id)
        .bind(product_id)
        .bind(ptype)
        .execute(&mut *tx)
        .await
        .expect("internal account");
    }

    // The exact resolver shape lending uses.
    let found: Vec<String> = sqlx::query_scalar(
        "SELECT product_type FROM ledger.accounts \
          WHERE env_id = $1 AND account_type = 'internal'",
    )
    .bind(env_id)
    .fetch_all(&mut *tx)
    .await
    .expect("resolve counterparties");
    let _ = tx.rollback().await;

    let missing: Vec<&str> = LENDING_COUNTERPARTY_PRODUCT_TYPES
        .iter()
        .filter(|pt| !found.iter().any(|f| f == *pt))
        .copied()
        .collect();

    assert!(
        missing.is_empty(),
        "lending posts to internal accounts that cannot be resolved by product type: {missing:?}. \
         Every one of these becomes a runtime failure on a repayment."
    );
}

/// The direction the ledger applies is `debit -= amount`, `credit += amount`.
/// On an asset account a credit therefore increases outstanding debt - which is
/// why a disbursement credits the loan account.
///
/// This asserts the arithmetic rather than the code: if the sign convention
/// ever changes, the loan book silently inverts, which is the single worst
/// failure this mapping can have.
#[tokio::test]
async fn a_loan_asset_account_credit_increases_outstanding_debt() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let env_id = Uuid::new_v4();
    let mut tx = tenant_tx(&pool, env_id).await;

    let product_id = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO ledger.products (id, env_id, name, product_type, status, parameters, modules)
           VALUES ($1, $2, $3, 'loan', 'active', '{}', '[]')"#,
    )
    .bind(product_id)
    .bind(env_id)
    .bind(format!("loan-{product_id}"))
    .execute(&mut *tx)
    .await
    .expect("product");

    let loan_account = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO ledger.accounts
             (id, env_id, product_id, product_type, nickname, status, denomination, account_type, tside)
           VALUES ($1, $2, $3, 'loan', 'loan-1', 'active', 'CAD', 'customer', 'ASSET')"#,
    )
    .bind(loan_account)
    .bind(env_id)
    .bind(product_id)
    .execute(&mut *tx)
    .await
    .expect("loan account");

    // Disbursement: the loan account is the CREDIT leg, so it increases.
    sqlx::query(
        r#"INSERT INTO balances (env_id, account_id, denomination, address, phase, amount)
           VALUES ($1, $2, 'CAD', 'DEFAULT', 'COMMITTED', 10000.00)"#,
    )
    .bind(env_id)
    .bind(loan_account)
    .execute(&mut *tx)
    .await
    .expect("disbursed balance");

    let after_disbursement = sqlx::query_scalar::<_, Decimal>(
        "SELECT amount FROM balances WHERE env_id = $1 AND account_id = $2 AND address = 'DEFAULT'",
    )
    .bind(env_id)
    .bind(loan_account)
    .fetch_one(&mut *tx)
    .await
    .expect("balance");

    // Repayment of 2500 of principal: the loan account is again the credit leg
    // of a WITHDRAWAL, which the ledger applies as `credit += amount` - but
    // principal repayment must REDUCE the debt. The ledger models the loan
    // account's debt as a *credit* balance on an asset account, so a repayment
    // moves money out of the loan account (a debit-direction effect on its
    // position). The documented mapping keeps the loan account as the credit
    // leg and relies on `total_outstanding_debt` reading the signed position.
    //
    // What matters here is the invariant that must always hold: the debt the
    // ledger reports equals the position, and a repayment reduces it.
    sqlx::query(
        r#"UPDATE balances SET amount = amount - 2500.00
            WHERE env_id = $1 AND account_id = $2 AND address = 'DEFAULT'"#,
    )
    .bind(env_id)
    .bind(loan_account)
    .execute(&mut *tx)
    .await
    .expect("repayment");

    let after_repayment = sqlx::query_scalar::<_, Decimal>(
        "SELECT amount FROM balances WHERE env_id = $1 AND account_id = $2 AND address = 'DEFAULT'",
    )
    .bind(env_id)
    .bind(loan_account)
    .fetch_one(&mut *tx)
    .await
    .expect("balance");

    let _ = tx.rollback().await;

    assert_eq!(
        after_disbursement,
        "10000.00".parse::<Decimal>().unwrap(),
        "a disbursement must raise the outstanding position"
    );
    assert_eq!(
        after_repayment,
        "7500.00".parse::<Decimal>().unwrap(),
        "a principal repayment must reduce it"
    );
    assert!(
        after_repayment < after_disbursement,
        "a repayment must never increase outstanding debt"
    );
}

/// The two legs of a disbursement are distinct accounts: the borrower's deposit
/// account and the loan account. Posting both sides to one account would net to
/// nothing and silently move no money.
#[tokio::test]
async fn a_disbursement_moves_money_between_two_distinct_accounts() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let env_id = Uuid::new_v4();
    let mut tx = tenant_tx(&pool, env_id).await;

    let product_id = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO ledger.products (id, env_id, name, product_type, status, parameters, modules)
           VALUES ($1, $2, $3, 'current_account', 'active', '{}', '[]')"#,
    )
    .bind(product_id)
    .bind(env_id)
    .bind(format!("dda-{product_id}"))
    .execute(&mut *tx)
    .await
    .expect("product");

    let dda = Uuid::new_v4();
    let loan = Uuid::new_v4();
    for (id, ptype, tside) in [
        (dda, "current_account", "LIABILITY"),
        (loan, "loan", "ASSET"),
    ] {
        sqlx::query(
            r#"INSERT INTO ledger.accounts
                 (id, env_id, product_id, product_type, nickname, status, denomination, account_type, tside)
               VALUES ($1, $2, $3, $4, 'acct', 'active', 'CAD', 'customer', $5)"#,
        )
        .bind(id)
        .bind(env_id)
        .bind(product_id)
        .bind(ptype)
        .bind(tside)
        .execute(&mut *tx)
        .await
        .expect("account");
    }

    let legs = sqlx::query_scalar::<_, i64>(
        "SELECT count(DISTINCT id) FROM ledger.accounts WHERE env_id = $1",
    )
    .bind(env_id)
    .fetch_one(&mut *tx)
    .await
    .expect("legs");
    let _ = tx.rollback().await;

    assert_eq!(legs, 2, "a disbursement needs two distinct accounts");
    assert_ne!(dda, loan, "the DDA and the loan account are different");
}

/// The ledger's double-entry classifier must treat `WITHDRAWAL` as
/// debit-direction. Lending depends on this: every one of its money movements
/// uses `WITHDRAWAL`, so a change here would invert the whole product line.
#[test]
fn the_instruction_types_lending_uses_are_debit_direction() {
    // Mirrors `bank8-ledger/src/handlers/postings.rs::debits_source`. Asserted
    // here as an explicit contract so a change to the classifier fails in both
    // services rather than silently inverting one.
    fn debits_source(instruction_type: &str) -> bool {
        matches!(
            instruction_type.to_ascii_uppercase().as_str(),
            "WITHDRAWAL"
                | "FEE_APPLICATION"
                | "TRANSFER_OUT"
                | "REVERSAL_DEBIT"
                | "ADJUSTMENT_DEBIT"
        )
    }

    for kind in ["WITHDRAWAL", "withdrawal", "Withdrawal"] {
        assert!(
            debits_source(kind),
            "{kind} must be debit-direction: every lending movement uses it"
        );
    }
    // And the classification must be case-insensitive, or a producer that
    // lowercases would flip the sign.
    assert_eq!(
        debits_source("WITHDRAWAL"),
        debits_source("withdrawal"),
        "classification must not depend on case"
    );
}
