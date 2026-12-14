// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Env-init: seed the standard lending products.
//!
//! `service-registration.json` declares `seed_loan_products` on
//! `sentin8:sys:service:updated`, and NOTHING implemented it. A fresh
//! environment therefore had no loan products, so:
//!
//! * the Products page rendered its empty state,
//! * an application could not name a product to apply for, and
//! * every scenario had to create its own product before it could test
//!   anything - which is why the defect went unnoticed while looking like
//!   "the specs just do setup".
//!
//! Env-init is event-driven, not an RPC (same pattern as ledger and branch):
//! Sentin8:Sys emits the event when the service is enabled for an env, this
//! service's Bus consumer receives it, and the seed below runs idempotently
//! so a re-enable never duplicates a product or bumps a version.

use sqlx::PgPool;
use uuid::Uuid;

use crate::handlers::set_tenant_context;

/// The event payload Sentin8:Sys publishes.
#[derive(Debug, serde::Deserialize)]
pub struct ServiceUpdatedPayload {
    pub env_id: Uuid,
    pub service: String,
    pub enabled: bool,
    #[serde(default)]
    pub config: serde_json::Value,
}

/// One seeded product: a name, a rate band, and the term it is sold on.
struct SeedProduct {
    name: &'static str,
    description: &'static str,
    annual_rate: &'static str,
    min_term_months: i32,
    max_term_months: i32,
    min_principal: &'static str,
    max_principal: Option<&'static str>,
}

/// The products a bank opens with.
///
/// Deliberately a SHORT, real list rather than a catalogue: these are the
/// shapes the rest of the suite and a branch teller actually use. A product
/// the seed invents and nothing can originate is worse than no product.
const PRODUCTS: &[SeedProduct] = &[
    SeedProduct {
        name: "Personal Loan",
        description: "Unsecured instalment loan for a retail customer.",
        annual_rate: "0.1199",
        min_term_months: 6,
        max_term_months: 60,
        min_principal: "1000.00",
        max_principal: Some("50000.00"),
    },
    SeedProduct {
        name: "Auto Loan",
        description: "Secured instalment loan against a vehicle.",
        annual_rate: "0.0749",
        min_term_months: 12,
        max_term_months: 84,
        min_principal: "5000.00",
        max_principal: Some("150000.00"),
    },
    SeedProduct {
        name: "Mortgage",
        description: "Residential mortgage amortised over a long term.",
        annual_rate: "0.0599",
        min_term_months: 60,
        max_term_months: 360,
        min_principal: "50000.00",
        max_principal: None,
    },
];

/// Seed one env's loan products. Idempotent.
///
/// Two levels, both keyed on the env:
///   * `loan_products` - one row per name;
///   * `loan_product_versions` - version 1 with the commercial terms.
///
/// `ON CONFLICT DO NOTHING` on both means re-enabling the service leaves an
/// operator's edits (a changed rate, a retired product) exactly as they are.
pub async fn seed_env(pool: &PgPool, env_id: Uuid) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    set_tenant_context(&mut tx, env_id).await;

    let mut created = 0u64;
    for product in PRODUCTS {
        // The product row. `status` starts active: a product nobody can
        // originate is not a seed, it is clutter.
        let product_id: Option<Uuid> = sqlx::query_scalar(
            r#"INSERT INTO loan_products (env_id, name, description, status)
               VALUES ($1, $2, $3, 'active')
               ON CONFLICT (env_id, name) DO NOTHING
               RETURNING id"#,
        )
        .bind(env_id)
        .bind(product.name)
        .bind(product.description)
        .fetch_optional(&mut *tx)
        .await?;

        // Already present: leave it (and its versions) untouched.
        let Some(product_id) = product_id else {
            continue;
        };

        // Version 1: the commercial terms, in the SAME vocabulary the create
        // path validates (`equal_installment`, `declining_balance`, `30_360`,
        // and an allocation order the payment splitter parses).
        //
        // Rates and principals are bound as Decimals, NOT strings: Postgres
        // infers `text` for a `&str` parameter and refuses to assign it to a
        // `numeric` column, which is a runtime error rather than a compile
        // one. (The same mistake bit the branch denomination seed.)
        let annual_rate: rust_decimal::Decimal = product
            .annual_rate
            .parse()
            .expect("seed annual_rate must be a decimal literal");
        let min_principal: rust_decimal::Decimal = product
            .min_principal
            .parse()
            .expect("seed min_principal must be a decimal literal");
        let max_principal: Option<rust_decimal::Decimal> = product.max_principal.map(|v| {
            v.parse()
                .expect("seed max_principal must be a decimal literal")
        });
        sqlx::query(
            r#"INSERT INTO loan_product_versions
                   (env_id, loan_product_id, version, amortization_method,
                    interest_method, day_count, annual_rate, min_term_months,
                    max_term_months, min_principal, max_principal,
                    allocation_order, grace_days, allow_tranche_disbursement)
               VALUES ($1, $2, 1, 'equal_installment', 'declining_balance',
                       '30_360', $3, $4, $5, $6, $7,
                       'penalty,fee,interest,principal', 0, false)
               -- The unique key is (loan_product_id, version), WITHOUT env_id
               -- - a product id already scopes to one env, and an ON CONFLICT
               -- target that names a column set no unique index covers is a
               -- hard error at run time, not a silent no-op.
               ON CONFLICT (loan_product_id, version) DO NOTHING"#,
        )
        .bind(env_id)
        .bind(product_id)
        .bind(annual_rate)
        .bind(product.min_term_months)
        .bind(product.max_term_months)
        .bind(min_principal)
        .bind(max_principal)
        .execute(&mut *tx)
        .await?;

        created += 1;
    }

    // Borrowing base: a DRAFT LTV ladder - the shape an operator authors
    // before deciding values. It ships DRAFT, never active: the LTV values
    // are the operator's product decision (the private IP), and bank8
    // never ships someone else's risk appetite as a default.
    //
    // The parameters are the ENGINE's own type (an object with `entries`,
    // `combined_ceiling`, `stale_after_hours`), because that is what the
    // recompute parses: a seed written as a list of loose objects was
    // stored happily and then failed at the first recompute with "the
    // active policy is malformed". A seed that cannot be consumed is not a
    // seed. The ceiling is a conservative fraction, not a null, because
    // the engine (correctly) refuses a policy whose ceiling is not in
    // (0, 1] - it is a DRAFT for the operator to review and replace.
    let policy_seeded = sqlx::query(
        r#"INSERT INTO credit_ltv_policies (env_id, name, status, parameters)
           VALUES ($1, 'draft-ladder', 'draft', $2::jsonb)
           ON CONFLICT (env_id, name) DO UPDATE
             SET parameters = EXCLUDED.parameters,
                 updated_at = now()
             WHERE credit_ltv_policies.status = 'draft'"#,
    )
    .bind(env_id)
    .bind(serde_json::json!({
        "entries": [
            {"class": "securities", "ltv": "0.50", "cap_pct": null},
            {"class": "property", "ltv": "0.75", "cap_pct": null},
            {"class": "cash", "ltv": "1.00", "cap_pct": null}
        ],
        "combined_ceiling": "0.50",
        "stale_after_hours": 24
    }))
    .execute(&mut *tx)
    .await?;
    let policy_rows = policy_seeded.rows_affected();

    // The sweep-source CATALOG the deployment offers. A deployment declares
    // its product vocabulary (a policy pack, applied at enrolment); the open
    // engine's built-in pair is only the fallback when nothing is declared.
    // `ON CONFLICT DO NOTHING` keeps a re-seed from overwriting a catalog an
    // operator has since curated.
    let mut catalog_rows = 0u64;
    for (order, (source, label)) in crate::handlers::borrowing_base::SWEEP_SOURCES
        .iter()
        .enumerate()
    {
        catalog_rows += sqlx::query(
            r#"INSERT INTO credit_sweep_catalog
                 (env_id, source, label, enabled_by_default, display_order)
               VALUES ($1, $2, $3, false, $4)
               ON CONFLICT (env_id, source) DO NOTHING"#,
        )
        .bind(env_id)
        .bind(source)
        .bind(label)
        .bind(order as i32)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    }

    tx.commit().await?;
    tracing::info!(
        env_id = %env_id,
        products = created,
        ltv_policy = policy_rows,
        sweep_catalog = catalog_rows,
        "env-init: loan products + borrowing base seeded"
    );
    Ok(())
}

/// Handle one `sentin8:sys:service:updated` message.
pub async fn seed_for_service_event(pool: &PgPool, msg: &sentin8::bus::contracts::Message) {
    if msg.event_type != "sentin8:sys:service:updated" {
        return;
    }
    let parsed: ServiceUpdatedPayload = match serde_json::from_value(msg.payload.clone()) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "lending env-init: malformed sys:service:updated payload");
            return;
        }
    };
    if parsed.service != "lending" || !parsed.enabled {
        return;
    }
    // Only the platform may mint `sentin8:sys:*` events. The Bus produce-side
    // gate is the structural control; this is defence in depth before writing
    // into a tenant env.
    if let Err(reason) = sentin8::bus::client::BusClient::require_publisher(msg) {
        // A message minted BEFORE the publisher stamp was introduced can
        // never pass this check, and the consumer replays the whole stream on
        // every reconnect - so a per-message warning would emit the same line
        // forever and bury the real signal. Warn ONCE per process, then stay
        // quiet: the skip itself is still enforced for every message.
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                reason = %reason,
                "lending env-init: skipping messages that predate the publisher \
                 stamp (expected on a replayed stream; logged once)"
            );
        });
        return;
    }
    if let Err(e) = seed_env(pool, parsed.env_id).await {
        tracing::warn!(error = %e, env_id = %parsed.env_id, "lending env-init: seed failed");
    }
}
