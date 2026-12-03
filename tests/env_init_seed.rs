// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! DB-backed tests for env-init seeding and the operator list queries.
//!
//! `service-registration.json` declared `seed_loan_products` and nothing
//! implemented it, so a fresh environment had no product to apply for and
//! every scenario created its own - which is why the gap looked like normal
//! test setup. These tests hold the seed to its promise and pin the shape the
//! operator pages read.

use sqlx::Row;
use uuid::Uuid;

fn allow_db_skip() -> bool {
    if matches!(
        std::env::var("BANK8_TEST_ALLOW_DB_SKIP").as_deref(),
        Ok("1") | Ok("true")
    ) {
        return true;
    }
    std::env::var("CI").is_ok()
}

async fn pool() -> Option<sqlx::PgPool> {
    let raw = std::env::var("BANK8_LENDING_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_default();
    if raw.trim().is_empty() {
        if allow_db_skip() {
            eprintln!("skipping: no lending database configured");
            return None;
        }
        panic!("BANK8_LENDING_DATABASE_URL is not set. This suite asserts the env-init seed against a live database.");
    }
    Some(
        sqlx::PgPool::connect(&raw)
            .await
            .expect("connect to the lending database"),
    )
}

fn tenant_sql() -> &'static str {
    "SELECT sentin8_set_tenant_context($1, NULL, NULL, NULL, false, false, false, NULL, 'lending')"
}

/// Count inside a tenant-context transaction.
///
/// Counting from the bare pool returns 0 under FORCE RLS - the context is
/// transaction-local - so a naive assertion is a false green.
async fn count_in_env(pool: &sqlx::PgPool, env_id: Uuid, table: &str) -> i64 {
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query(tenant_sql())
        .bind(env_id)
        .execute(&mut *tx)
        .await
        .expect("tenant context");
    let sql = format!("SELECT count(*) FROM {table} WHERE env_id = $1");
    let n: i64 = sqlx::query_scalar(&sql)
        .bind(env_id)
        .fetch_one(&mut *tx)
        .await
        .expect("count");
    tx.rollback().await.ok();
    n
}

/// The seed creates the standard products with a version 1, and re-running it
/// duplicates nothing.
#[tokio::test]
async fn seed_creates_loan_products_idempotently() {
    let Some(pool) = pool().await else { return };
    let env_id = Uuid::new_v4();

    if let Err(e) = bank8_lending_server::seed::seed_env(&pool, env_id).await {
        panic!("first seed must succeed: {e:?}");
    }

    let products = count_in_env(&pool, env_id, "lending.loan_products").await;
    assert!(
        products >= 3,
        "the seed must create the standard products, got {products}"
    );

    let versions = count_in_env(&pool, env_id, "lending.loan_product_versions").await;
    assert_eq!(
        versions, products,
        "every seeded product must have exactly its version 1"
    );

    // A seeded product is originateable: version 1 carries the terms the
    // product create path validates, and the allocation order the payment
    // splitter parses.
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query(tenant_sql())
        .bind(env_id)
        .execute(&mut *tx)
        .await
        .expect("tenant context");
    let row = sqlx::query(
        "SELECT v.amortization_method, v.interest_method, v.day_count,
                v.allocation_order, v.min_term_months, v.max_term_months
           FROM lending.loan_product_versions v
          WHERE v.env_id = $1 AND v.version = 1
          LIMIT 1",
    )
    .bind(env_id)
    .fetch_one(&mut *tx)
    .await
    .expect("a version 1 row");
    assert_eq!(
        row.get::<String, _>("amortization_method"),
        "equal_installment"
    );
    assert_eq!(row.get::<String, _>("interest_method"), "declining_balance");
    assert_eq!(row.get::<String, _>("day_count"), "30_360");
    assert_eq!(
        row.get::<String, _>("allocation_order"),
        "penalty,fee,interest,principal",
        "the split order must be one the payment splitter understands"
    );
    assert!(
        row.get::<i32, _>("min_term_months") <= row.get::<i32, _>("max_term_months"),
        "a product whose term band is inverted cannot be originated"
    );
    tx.rollback().await.ok();

    // Idempotent: a re-enable event re-runs the seed and must add nothing.
    bank8_lending_server::seed::seed_env(&pool, env_id)
        .await
        .expect("second seed must succeed");
    assert_eq!(
        products,
        count_in_env(&pool, env_id, "lending.loan_products").await,
        "re-seeding must not duplicate products"
    );
    assert_eq!(
        versions,
        count_in_env(&pool, env_id, "lending.loan_product_versions").await,
        "re-seeding must not bump a version"
    );
}

/// Every product the operator page lists must resolve.
///
/// The page reads `/v1/admin/loan-products`; the handler selects a fixed
/// column list, so a renamed column becomes a runtime 500 rather than a
/// compile error. Running the same SELECT here catches that.
#[tokio::test]
async fn the_operator_page_query_returns_seeded_products() {
    let Some(pool) = pool().await else { return };
    let env_id = Uuid::new_v4();
    if let Err(e) = bank8_lending_server::seed::seed_env(&pool, env_id).await {
        panic!("seed: {e:?}");
    }

    let mut tx = pool.begin().await.expect("begin");
    sqlx::query(tenant_sql())
        .bind(env_id)
        .execute(&mut *tx)
        .await
        .expect("tenant context");
    let rows = sqlx::query(
        "SELECT id, name, ledger_product_id, status, description
           FROM loan_products WHERE env_id = $1 ORDER BY name",
    )
    .bind(env_id)
    .fetch_all(&mut *tx)
    .await
    .expect("the list-products query must run");
    assert!(
        !rows.is_empty(),
        "the Products page must have something to render"
    );
    assert!(
        rows.iter()
            .all(|r| r.get::<String, _>("status") == "active"),
        "a product nobody can originate is not a seed"
    );
    tx.rollback().await.ok();
}
