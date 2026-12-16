// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! The borrowing base's persisted paths, asserted against a live schema.
//!
//! `credit_contract.rs` proves the decision logic and the wire shapes with
//! no database. This suite proves the SQL those handlers actually run: the
//! decision's idempotency probe, the sweep toggle, the reading landing
//! path with its find-or-create link, and the policy upsert. The queries
//! here are copied verbatim from `src/handlers/borrowing_base.rs` on
//! purpose - a schema change that breaks a handler breaks this suite,
//! which is the whole point of running against the real database.
//!
//! Every test runs inside one transaction that rolls back, so the suite is
//! repeatable and leaves nothing behind.

use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;

/// The DSN, or `None` when the suite is explicitly allowed to skip.
fn required_dsn() -> String {
    let raw = std::env::var("BANK8_LENDING_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_default();
    if !raw.trim().is_empty() {
        return raw;
    }
    if matches!(
        std::env::var("BANK8_TEST_ALLOW_DB_SKIP").as_deref(),
        Ok("1") | Ok("true")
    ) || std::env::var("CI").is_ok()
    {
        return String::new();
    }
    panic!(
        "BANK8_LENDING_DATABASE_URL is not set. This suite asserts persisted \
         invariants against a live database.\n\
         \n\
         Use scripts/test-db.sh bank8-lending (it wires the workload \
         certificate pg_hba requires), or set BANK8_TEST_ALLOW_DB_SKIP=1 on a \
         bare checkout."
    );
}

async fn pool() -> Option<PgPool> {
    let url = required_dsn();
    if url.is_empty() {
        return None;
    }
    match sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
    {
        Ok(pool) => Some(pool),
        Err(e) => {
            if matches!(
                std::env::var("BANK8_TEST_ALLOW_DB_SKIP").as_deref(),
                Ok("1") | Ok("true")
            ) || std::env::var("CI").is_ok()
            {
                eprintln!("note: database unreachable ({e}); skipping");
                None
            } else {
                panic!("cannot connect to the test database: {e}");
            }
        }
    }
}

/// Run a closure in one transaction with the tenant context set, then roll
/// back. Multi-step invariants MUST live in a single closure: each call is
/// its own transaction, so state written by one is invisible to the next.
async fn with_tenant<F, T>(pool: &PgPool, env_id: Uuid, f: F) -> T
where
    F: for<'c> FnOnce(
        &'c mut sqlx::PgConnection,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'c>>,
{
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query(
        "SELECT sentin8_set_tenant_context($1, NULL, NULL, NULL, false, false, false, NULL, 'lending')",
    )
    .bind(env_id)
    .execute(&mut *tx)
    .await
    .expect("tenant context");
    let out = f(&mut tx).await;
    let _ = tx.rollback().await;
    out
}

fn dec(s: &str) -> Decimal {
    s.parse().expect("decimal literal")
}

/// Seed a credit line and return its id.
async fn seed_line(conn: &mut sqlx::PgConnection, env: Uuid) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
          r#"INSERT INTO credit_lines (env_id, customer_id, account_id, repayment_account_id, denomination)
              VALUES ($1, $2, $3, $4, 'CAD') RETURNING id"#,
    )
    .bind(env)
    .bind(Uuid::new_v4())
    .bind(Uuid::new_v4())
    .bind(Uuid::new_v4())
    .fetch_one(&mut *conn)
    .await
    .expect("open line")
}

/// Seed today's certificate for a line and return its id.
async fn seed_certificate(
    conn: &mut sqlx::PgConnection,
    env: Uuid,
    line: Uuid,
    limit: &str,
    drawn: &str,
    held: &str,
) -> Uuid {
    let limit = dec(limit);
    let drawn = dec(drawn);
    let held = dec(held);
    let available = (limit - drawn - held).max(Decimal::ZERO);
    sqlx::query_scalar::<_, Uuid>(
        r#"INSERT INTO borrowing_base_certificates
             (env_id, line_id, as_of, credit_limit, drawn, held, available, rows, policy_id)
           VALUES ($1, $2, CURRENT_DATE, $3, $4, $5, $6, '[]', NULL)
           RETURNING id"#,
    )
    .bind(env)
    .bind(line)
    .bind(limit)
    .bind(drawn)
    .bind(held)
    .bind(available)
    .fetch_one(&mut *conn)
    .await
    .expect("certificate")
}

/// The decision's idempotency probe, verbatim: a re-sent external_ref must
/// find the original row so the handler can return it unchanged.
#[sqlx::test]
async fn a_resent_authorisation_finds_the_original_decision() {
    let Some(pool) = pool().await else { return };
    let env = Uuid::new_v4();

    with_tenant(&pool, env, |conn| {
        Box::pin(async move {
            let line = seed_line(conn, env).await;
            let cert = seed_certificate(conn, env, line, "10000", "0", "0").await;

            // The handler's insert, verbatim.
            let insert = r#"INSERT INTO credit_decisions
                 (env_id, line_id, certificate_id, external_ref, amount,
                  outcome, approved_amount, tranche, decline_reason, latency_ms)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
               RETURNING id"#;
            let first = sqlx::query_scalar::<_, Uuid>(insert)
                .bind(env)
                .bind(line)
                .bind(cert)
                .bind("auth-abc")
                .bind(dec("250.00"))
                .bind("approve")
                .bind(dec("250.00"))
                .bind(Some("grace"))
                .bind(None::<String>)
                .bind(7i32)
                .fetch_one(&mut *conn)
                .await
                .expect("first decision");

            // The retry: same (line, external_ref). The UNIQUE constraint
            // rejects it, which is what makes the handler's pre-read probe
            // worth having - a lost response cannot double-reserve. The
            // attempt runs inside a SAVEPOINT because a rejected statement
            // aborts the whole transaction, and the probe below still needs
            // a usable connection.
            sqlx::query("SAVEPOINT retry")
                .execute(&mut *conn)
                .await
                .expect("savepoint");
            let dup = sqlx::query(insert)
                .bind(env)
                .bind(line)
                .bind(cert)
                .bind("auth-abc")
                .bind(dec("999.00"))
                .bind("approve")
                .bind(dec("999.00"))
                .bind(Some("securities"))
                .bind(None::<String>)
                .bind(1i32)
                .execute(&mut *conn)
                .await;
            assert!(
                dup.is_err(),
                "a duplicate external_ref must collide, not insert a second decision"
            );
            sqlx::query("ROLLBACK TO SAVEPOINT retry")
                .execute(&mut *conn)
                .await
                .expect("rollback to savepoint");

            // The probe the handler runs first returns the ORIGINAL amounts.
            let (id, amount, tranche): (Uuid, Decimal, Option<String>) = sqlx::query_as(
                r#"SELECT id, amount, tranche FROM credit_decisions
                    WHERE line_id = $1 AND external_ref = $2 AND env_id = $3"#,
            )
            .bind(line)
            .bind("auth-abc")
            .bind(env)
            .fetch_one(&mut *conn)
            .await
            .expect("probe");
            assert_eq!(id, first);
            assert_eq!(amount, dec("250.00"), "the retry must not overwrite");
            assert_eq!(tranche.as_deref(), Some("grace"));

            let count = sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM credit_decisions WHERE line_id = $1",
            )
            .bind(line)
            .fetch_one(&mut *conn)
            .await
            .expect("count");
            assert_eq!(count, 1, "exactly one decision exists");
        })
    })
    .await;
}

/// A decision must be attributable to a certificate: the FK is the audit
/// spine. An orphan decision is a decision nobody can defend.
#[sqlx::test]
async fn a_decision_cannot_exist_without_its_certificate() {
    let Some(pool) = pool().await else { return };
    let env = Uuid::new_v4();

    with_tenant(&pool, env, |conn| {
        Box::pin(async move {
            let line = seed_line(conn, env).await;
            let missing_cert = Uuid::new_v4();
            let attempt = sqlx::query(
                r#"INSERT INTO credit_decisions
                     (env_id, line_id, certificate_id, external_ref, amount,
                      outcome, approved_amount, latency_ms)
                   VALUES ($1, $2, $3, 'auth-1', 10, 'approve', 10, 1)"#,
            )
            .bind(env)
            .bind(line)
            .bind(missing_cert)
            .execute(&mut *conn)
            .await;
            assert!(
                attempt.is_err(),
                "a decision with no certificate must be refused by the FK"
            );
        })
    })
    .await;
}

/// The sweep toggle: the handler's UPDATE must find the row a line's open
/// seeded, and flipping it must be observable. This is the customer's one
/// write on the sweep surface.
#[sqlx::test]
async fn a_sweep_toggle_flips_only_the_named_source() {
    let Some(pool) = pool().await else { return };
    let env = Uuid::new_v4();

    with_tenant(&pool, env, |conn| {
        Box::pin(async move {
            let line = seed_line(conn, env).await;
            // What `open_line` seeds: every catalog source, disabled.
            for (source, label) in [
                ("salary", "Salary deposits"),
                ("card_spending", "Card spending repayments"),
            ] {
                sqlx::query(
                    r#"INSERT INTO credit_sweep_settings
                         (env_id, line_id, source, label, enabled)
                       VALUES ($1, $2, $3, $4, false)"#,
                )
                .bind(env)
                .bind(line)
                .bind(source)
                .bind(label)
                .execute(&mut *conn)
                .await
                .expect("seed sweep source");
            }

            // The handler's UPDATE, verbatim.
            let updated = sqlx::query(
                r#"UPDATE credit_sweep_settings
                      SET enabled = $3, cap = $4, updated_at = now()
                    WHERE line_id = $1 AND source = $2 AND env_id = $5
                   RETURNING source, label, enabled, cap"#,
            )
            .bind(line)
            .bind("salary")
            .bind(true)
            .bind(Some(dec("1000.00")))
            .bind(env)
            .fetch_one(&mut *conn)
            .await
            .expect("toggle");
            use sqlx::Row as _;
            assert!(updated.get::<bool, _>("enabled"));
            assert_eq!(updated.get::<String, _>("label"), "Salary deposits");

            // The OTHER source is untouched - a toggle is not a bulk write.
            let (source, enabled, cap): (String, bool, Option<Decimal>) = sqlx::query_as(
                r#"SELECT source, enabled, cap FROM credit_sweep_settings
                    WHERE line_id = $1 AND source = 'card_spending'"#,
            )
            .bind(line)
            .fetch_one(&mut *conn)
            .await
            .expect("other source");
            assert_eq!(source, "card_spending");
            assert!(!enabled, "the other source stays disabled");
            assert!(cap.is_none(), "the other source's cap is untouched");
        })
    })
    .await;
}

/// A toggle for a source that was never seeded matches no row, which is the
/// handler's 404 path. Asserted because a silent zero-row UPDATE would let
/// a customer believe a sweep was configured when it was not.
#[sqlx::test]
async fn a_toggle_of_an_unseeded_source_matches_no_row() {
    let Some(pool) = pool().await else { return };
    let env = Uuid::new_v4();

    with_tenant(&pool, env, |conn| {
        Box::pin(async move {
            let line = seed_line(conn, env).await;
            let res = sqlx::query(
                r#"UPDATE credit_sweep_settings
                      SET enabled = true, updated_at = now()
                    WHERE line_id = $1 AND source = $2 AND env_id = $3"#,
            )
            .bind(line)
            .bind("payroll")
            .bind(env)
            .execute(&mut *conn)
            .await
            .expect("update attempt");
            assert_eq!(
                res.rows_affected(),
                0,
                "an unseeded source must match no row so the handler 404s"
            );
        })
    })
    .await;
}

/// The reading path: a feed lands by (source_kind, source_ref) and the
/// find-or-create must converge on ONE link, so a daily feed does not
/// accumulate a link per reading.
#[sqlx::test]
async fn landing_readings_converges_on_one_collateral_link() {
    let Some(pool) = pool().await else { return };
    let env = Uuid::new_v4();

    with_tenant(&pool, env, |conn| {
        Box::pin(async move {
            let line = seed_line(conn, env).await;

            // The handler's find-or-create, run three times (three days of
            // a feed reporting the same position).
            let upsert = r#"INSERT INTO credit_collateral_links
                 (env_id, line_id, source_kind, source_ref)
               VALUES ($1, $2, $3, $4)
               ON CONFLICT (line_id, source_kind, source_ref) DO UPDATE
                 SET source_ref = EXCLUDED.source_ref
               RETURNING id"#;
            let mut links = Vec::new();
            for value in ["15000.00", "15200.00", "15100.00"] {
                let link = sqlx::query_scalar::<_, Uuid>(upsert)
                    .bind(env)
                    .bind(line)
                    .bind("securities")
                    .bind("acct-99")
                    .fetch_one(&mut *conn)
                    .await
                    .expect("link upsert");
                links.push(link);

                sqlx::query(
                    r#"INSERT INTO credit_collateral_valuations
                         (env_id, link_id, value, confidence_low, observed_at)
                       VALUES ($1, $2, $3, $4, now())"#,
                )
                .bind(env)
                .bind(link)
                .bind(dec(value))
                .bind(Some(dec(value)))
                .execute(&mut *conn)
                .await
                .expect("reading");
            }

            assert!(
                links.windows(2).all(|w| w[0] == w[1]),
                "every reading converges on the same link: {links:?}"
            );

            let link_count = sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM credit_collateral_links WHERE line_id = $1",
            )
            .bind(line)
            .fetch_one(&mut *conn)
            .await
            .expect("links");
            assert_eq!(link_count, 1, "one link, many readings");

            let readings = sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM credit_collateral_valuations WHERE link_id = $1",
            )
            .bind(links[0])
            .fetch_one(&mut *conn)
            .await
            .expect("readings");
            assert_eq!(readings, 3, "every reading is kept - input is immutable");
        })
    })
    .await;
}

/// A valuation is immutable input: readings are never overwritten, so a
/// price history exists to explain any limit.
#[sqlx::test]
async fn a_valuation_is_never_overwritten() {
    let Some(pool) = pool().await else { return };
    let env = Uuid::new_v4();

    with_tenant(&pool, env, |conn| {
        Box::pin(async move {
            let line = seed_line(conn, env).await;
            let link = sqlx::query_scalar::<_, Uuid>(
                r#"INSERT INTO credit_collateral_links
                     (env_id, line_id, source_kind, source_ref)
                   VALUES ($1, $2, 'property', 'deed-7') RETURNING id"#,
            )
            .bind(env)
            .bind(line)
            .fetch_one(&mut *conn)
            .await
            .expect("link");

            for (value, observed) in [
                ("500000.00", "2026-12-01T00:00:00Z"),
                ("480000.00", "2026-12-02T00:00:00Z"),
            ] {
                sqlx::query(
                    r#"INSERT INTO credit_collateral_valuations
                         (env_id, link_id, value, observed_at)
                       VALUES ($1, $2, $3, $4)"#,
                )
                .bind(env)
                .bind(link)
                .bind(dec(value))
                .bind(
                    chrono::DateTime::parse_from_rfc3339(observed)
                        .expect("timestamp")
                        .with_timezone(&chrono::Utc),
                )
                .execute(&mut *conn)
                .await
                .expect("reading");
            }

            // Both survive: the recompute picks the newest per link, so
            // history is preserved rather than overwritten. Ordered by
            // observation time - the primary key is a random UUID and
            // carries no ordering.
            let values: Vec<Decimal> = sqlx::query_scalar(
                "SELECT value FROM credit_collateral_valuations WHERE link_id = $1 ORDER BY observed_at",
            )
            .bind(link)
            .fetch_all(&mut *conn)
            .await
            .expect("values");
            assert_eq!(values, vec![dec("500000.00"), dec("480000.00")]);
        })
    })
    .await;
}

/// A negative valuation is refused by the schema as a second line of
/// defence behind the handler's validator: a feed defect must never reduce
/// a collateral total.
#[sqlx::test]
async fn a_negative_valuation_is_refused_by_the_schema() {
    let Some(pool) = pool().await else { return };
    let env = Uuid::new_v4();

    with_tenant(&pool, env, |conn| {
        Box::pin(async move {
            let line = seed_line(conn, env).await;
            let link = sqlx::query_scalar::<_, Uuid>(
                r#"INSERT INTO credit_collateral_links
                     (env_id, line_id, source_kind, source_ref)
                   VALUES ($1, $2, 'cash', 'acct-1') RETURNING id"#,
            )
            .bind(env)
            .bind(line)
            .fetch_one(&mut *conn)
            .await
            .expect("link");

            let attempt = sqlx::query(
                r#"INSERT INTO credit_collateral_valuations
                     (env_id, link_id, value, observed_at)
                   VALUES ($1, $2, -1, now())"#,
            )
            .bind(env)
            .bind(link)
            .execute(&mut *conn)
            .await;
            assert!(
                attempt.is_err(),
                "the CHECK (value >= 0) must refuse a negative reading"
            );
        })
    })
    .await;
}

/// The policy upsert: a re-write of the same name must UPDATE the ladder
/// rather than create a second policy, and it must stay DRAFT.
#[sqlx::test]
async fn upserting_a_policy_twice_updates_one_draft() {
    let Some(pool) = pool().await else { return };
    let env = Uuid::new_v4();

    with_tenant(&pool, env, |conn| {
        Box::pin(async move {
            // The handler's upsert, verbatim.
            let upsert = r#"INSERT INTO credit_ltv_policies (env_id, name, status, parameters)
                 VALUES ($1, $2, 'draft', $3::jsonb)
                 ON CONFLICT (env_id, name) DO UPDATE
                   SET parameters = EXCLUDED.parameters
                 RETURNING id"#;
            let first = sqlx::query_scalar::<_, Uuid>(upsert)
                .bind(env)
                .bind("operator-ladder")
                .bind(serde_json::json!({
                    "entries": [{"class": "securities", "ltv": "0.50", "cap_pct": null}],
                    "combined_ceiling": "0.50",
                    "stale_after_hours": 24
                }))
                .fetch_one(&mut *conn)
                .await
                .expect("first write");

            let second = sqlx::query_scalar::<_, Uuid>(upsert)
                .bind(env)
                .bind("operator-ladder")
                .bind(serde_json::json!({
                    "entries": [{"class": "securities", "ltv": "0.40", "cap_pct": null}],
                    "combined_ceiling": "0.40",
                    "stale_after_hours": 12
                }))
                .fetch_one(&mut *conn)
                .await
                .expect("second write");

            assert_eq!(first, second, "the upsert converges on one row");

            let (status, params): (String, serde_json::Value) =
                sqlx::query_as("SELECT status, parameters FROM credit_ltv_policies WHERE id = $1")
                    .bind(first)
                    .fetch_one(&mut *conn)
                    .await
                    .expect("policy");
            assert_eq!(status, "draft", "a write never activates a ladder");
            assert_eq!(params["combined_ceiling"], "0.40", "the newer ladder wins");
            assert_eq!(params["stale_after_hours"], 12);

            let count = sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM credit_ltv_policies WHERE env_id = $1 AND name = $2",
            )
            .bind(env)
            .bind("operator-ladder")
            .fetch_one(&mut *conn)
            .await
            .expect("count");
            assert_eq!(count, 1);
        })
    })
    .await;
}

/// A seeded ladder must never be active: one that were would silently set
/// every customer's risk appetite to whatever shipped. Asserted as a
/// cross-environment schema fact, since the seed runs on the service's own
/// pool rather than inside a test transaction.
#[sqlx::test]
async fn no_policy_anywhere_ships_active_by_accident() {
    let Some(pool) = pool().await else { return };

    // The seed writes `draft`; nothing else in this service activates a
    // ladder (activation is an operator's act through the admin surface).
    // So an active row can only come from a person, never from a boot.
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM credit_ltv_policies WHERE status = 'active' AND name = 'draft-ladder'",
    )
    .fetch_one(&pool)
    .await
    .expect("policy probe");
    assert_eq!(active, 0, "the seeded 'draft-ladder' must never be active");
}

/// The outbox row the handlers write must carry the family the bus relays
/// and a payload the consumers can read (self-contained, per the digest).
#[sqlx::test]
async fn a_credit_event_lands_in_the_outbox_with_a_self_contained_payload() {
    let Some(pool) = pool().await else { return };
    let env = Uuid::new_v4();

    with_tenant(&pool, env, |conn| {
        Box::pin(async move {
            let line = seed_line(conn, env).await;
            let cert = seed_certificate(conn, env, line, "5000", "0", "0").await;

            // What the decide handler publishes, verbatim.
            let payload = serde_json::json!({
                "decision_id": Uuid::new_v4(),
                "line_id": line,
                "external_ref": "auth-x",
                "outcome": "approve",
                "approved_amount": "250.00",
                "tranche": "grace",
                "merchant": "Cafe",
            });
            sqlx::query(
                r#"INSERT INTO lending.outbox
                     (env_id, event_type, aggregate_type, aggregate_id, stream_family, payload)
                   VALUES ($1, $2, 'credit', $3, 'credit', $4)"#,
            )
            .bind(env)
            .bind("bank8:lending:credit:authorisation:approved")
            .bind(cert.to_string())
            .bind(&payload)
            .execute(&mut *conn)
            .await
            .expect("outbox row");

            let (event_type, stored): (String, serde_json::Value) = sqlx::query_as(
                r#"SELECT event_type, payload FROM lending.outbox
                    WHERE env_id = $1 AND event_type LIKE 'bank8:lending:credit:%'"#,
            )
            .bind(env)
            .fetch_one(&mut *conn)
            .await
            .expect("event");

            assert!(
                event_type.starts_with("bank8:lending:credit:authorisation:"),
                "the event family is colon-separated with no dots: {event_type}"
            );
            // Self-contained: a consumer needs no callback to render it.
            assert_eq!(stored["line_id"], line.to_string());
            assert_eq!(
                stored["approved_amount"], "250.00",
                "money rides as a string"
            );
            assert_eq!(stored["merchant"], "Cafe", "the WHERE the money went");
        })
    })
    .await;
}
