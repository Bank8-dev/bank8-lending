// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Axum server setup for Lending - shell boot composition.
//! See `services/lending/DESIGN.md` §2.

use crate::handlers::{self, AppState};
use axum::routing::{get, post};
use std::sync::Arc;

/// Build a certificate-presenting HTTP client for one workload
/// (CERTFREE-4V: the TLS handshake IS the identity - no token ever moves).
async fn build_workload_http(auth_issuer: &str, workload: &str) -> anyhow::Result<reqwest::Client> {
    let cert = sentin8::auth::m2m::ensure_workload_certificate(
        auth_issuer,
        workload,
        &sentin8::auth::m2m::platform_ca_path(),
    )
    .await?;
    let mtls = sentin8::middleware::mtls::MtlsConfig::new(
        &cert.ca_cert_path,
        &cert.cert_path,
        &cert.key_path,
    );
    sentin8::middleware::mtls::build_mtls_client(&mtls)
        .map_err(|e| anyhow::anyhow!("workload '{workload}' transport: {e}"))
}

pub async fn build_state(core: sentin8::shell::ServiceCore) -> anyhow::Result<AppState> {
    let mut config = crate::config::LendingConfig::from_env();

    // The ledger posting transport: the `bank8:lending` workload
    // certificate presents in the TLS handshake and the registry map
    // authorizes `bank8:ledger:postings:write` (registration.rs::M2M_GRANTS).
    // A failed mint leaves the transport absent so the money path fails
    // closed with a 503 instead of degrading to a weaker channel.
    match build_workload_http(&config.sentin8_auth_issuer, "bank8:lending").await {
        Ok(http) => config.ledger_http = Some(http),
        Err(e) => {
            tracing::warn!(error = %e, "lending ledger transport unavailable - money movements will 503")
        }
    }
    let config = Arc::new(config);

    // ── Sentin8:Policy (§4.2b - shell-owned boot). Step 5 is the ONLY gate.
    let policy_engine = core.admin.policy.clone();

    // ── MemBus (principles §4.7 - membus → bus → API). Fail-soft.
    let membus =
        sentin8::membus::ServiceBus::connect("bank8:lending", &core.config.valkey_url).await;

    // ── Bus client (env-init).
    //
    // `service-registration.json` declares `seed_loan_products` on
    // `sentin8:sys:service:updated`, so the consumer needs a certificate-
    // presenting Bus client. Retries while the fleet boots; a missing client
    // would silently disable env-init again, which is the defect this fixes.
    let bus_client = loop {
        match sentin8::bus::client::BusClient::for_workload(
            &config.sentin8_bus_url,
            &config.sentin8_auth_issuer,
            "bank8:lending",
        )
        .await
        {
            Ok(c) => break c,
            Err(e) => {
                tracing::debug!(error = %e, "lending bus client: certificate not ready yet");
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
    };

    let state = AppState {
        config,
        pool: core.pool.clone(),
        policy: policy_engine.clone(),
        admin: sentin8::shield::admin::SharedAdminState {
            service: "bank8:lending".to_string(),
            pool: core.pool.clone(),
            policy: policy_engine,
            auth_client: Arc::new(core.config.sentin8_auth_client.clone()),
        },
        membus,
        bus_client,
        // Certificate-workload map (auth DESIGN §4.3f): the authorization
        // switch presents its workload certificate and no bearer, so the
        // decision and hold routes need this map to resolve its identity
        // (the same fallback the ledger's posting routes carry).
        workload_registry: match sentin8::auth::workload_registry::WorkloadMap::boot_load(
            "bank8:lending",
        )
        .await
        {
            Ok(map) => map,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "lending: workload registry map unavailable at boot - certificate-workload calls fail-closed until next boot"
                );
                sentin8::auth::workload_registry::WorkloadMap::boot_load_empty("bank8:lending")
            }
        },
    };

    // Env-init consumer. Spawned AFTER the state is built so a Bus outage can
    // never keep the router from binding.
    crate::event_consumer::spawn(state.pool.clone(), state.bus_client.clone());

    Ok(state)
}

/// Add this service's routes onto the shell-provided router.
pub fn routes(router: axum::Router<AppState>, state: AppState) -> axum::Router<AppState> {
    router
        .route("/v1/health", get(handlers::health))
        // The platform Cron's proxy-back fire. Lending declares no schedule
        // yet, so nothing fires this automatically; the route is the contract
        // a schedule will call, and it is reachable the moment one is declared.
        .route(
            "/v1/internal/schedules/run",
            post(handlers::borrowing_base::internal_schedule_run),
        )
        // ── Products & templates ───────────────────────────────────────
        .route(
            "/v1/loan-products",
            get(handlers::list_loan_products).post(handlers::create_loan_product),
        )
        .route(
            "/v1/loan-products/{id}/versions",
            post(handlers::create_loan_product_version),
        )
        .route(
            "/v1/loans/schedule/preview",
            post(handlers::preview_schedule),
        )
        // ── Origination ────────────────────────────────────────────────
        .route(
            "/v1/applications",
            get(handlers::list_applications).post(handlers::create_application),
        )
        .route(
            "/v1/applications/{id}/approve",
            post(handlers::approve_application),
        )
        .route(
            "/v1/applications/{id}/reject",
            post(handlers::reject_application),
        )
        // ── Loans ──────────────────────────────────────────────────────
        .route(
            "/v1/loans",
            get(handlers::list_loans).post(handlers::open_loan),
        )
        .route("/v1/loans/{id}", get(handlers::get_loan))
        .route("/v1/loans/{id}/schedule", get(handlers::get_loan_schedule))
        .route("/v1/loans/{id}/arrears", get(handlers::get_loan_arrears))
        // ── Money movement ─────────────────────────────────────────────
        .route("/v1/loans/{id}/disburse", post(handlers::disburse_loan))
        .route("/v1/loans/{id}/repay", post(handlers::repay_loan))
        .route("/v1/loans/{id}/write-off", post(handlers::write_off_loan))
        .route(
            "/v1/loans/{id}/reduce-commitment",
            post(handlers::reduce_commitment),
        )
        // ── Borrowing base ────────────────────────────────────────
        // The credit-decisioning surface: the daily certificate, the JIT
        // decision, the sweep. The card product's engine - open, like the
        // amortization engine beside it; the authored policy VALUES are
        // the operator's data, never bank8 defaults.
        .route(
            "/v1/credit-lines",
            get(handlers::borrowing_base::list_lines).post(handlers::borrowing_base::open_line),
        )
        .route(
            "/v1/credit-lines/{id}",
            get(handlers::borrowing_base::get_line),
        )
        .route(
            "/v1/credit-lines/{id}/certificate",
            get(handlers::borrowing_base::get_certificate),
        )
        .route(
            "/v1/credit-lines/{id}/recompute",
            post(handlers::borrowing_base::recompute_certificate),
        )
        .route("/v1/authorisations", post(handlers::borrowing_base::decide))
        // The switch records the hold an approved decision reserved (DESIGN.md
        // "Capture and the draw").
        .route(
            "/v1/authorisations/{id}/hold",
            post(handlers::borrowing_base::record_decision_hold),
        )
        // A settled purchase turns an approved decision into a draw
        // (DESIGN.md "Capture and the draw").
        .route(
            "/v1/authorisations/{id}/capture",
            post(handlers::borrowing_base::capture_decision),
        )
        .route(
            "/v1/credit-lines/{id}/sweeps",
            get(handlers::borrowing_base::list_sweeps),
        )
        .route(
            "/v1/credit-lines/{id}/repayment-status",
            get(handlers::borrowing_base::get_repayment_status),
        )
        .route(
            "/v1/credit-lines/{id}/sweeps/{source}",
            axum::routing::put(handlers::borrowing_base::update_sweep),
        )
        // The deployment's sweep vocabulary: what a NEW line copies. A
        // policy pack applies its sources here at enrolment.
        .route(
            "/v1/credit-sweeps/catalog",
            get(handlers::borrowing_base::list_sweep_catalog)
                .put(handlers::borrowing_base::replace_sweep_catalog),
        )
        .route("/v1/draws", get(handlers::borrowing_base::list_draws))
        .route(
            "/v1/credit-lines/{id}/readings",
            post(handlers::borrowing_base::land_reading),
        )
        .route(
            "/v1/credit-lines/{id}/charge",
            post(handlers::borrowing_base::register_property_charge),
        )
        // Collateral readings from positions and prices (BRD-9): the feed's
        // own surface. The reading's value is units * price; the older of the
        // two observation times is carried so a stale half makes it stale.
        .route(
            "/v1/internal/collateral/position-readings",
            post(handlers::borrowing_base::land_position_reading),
        )
        // A band change on a line: recorded as history and announced to the
        // customer (BRD-13, DESIGN.md "Band changes and the notice").
        .route(
            "/v1/credit-lines/{id}/adjustments",
            post(handlers::borrowing_base::record_band_change),
        )
        .route(
            "/v1/ltv-policies/{name}",
            axum::routing::put(handlers::borrowing_base::upsert_policy),
        )
        .route(
            "/v1/ltv-policies/{name}/activate",
            axum::routing::post(handlers::borrowing_base::activate_policy),
        )
        // ── Collateral and coverage ────────────────────────────────────
        .route(
            "/v1/loans/{id}/collateral",
            get(handlers::list_collateral).post(handlers::create_collateral),
        )
        .route(
            "/v1/loans/{id}/collateral/{collateral_id}/refresh",
            post(handlers::refresh_collateral),
        )
        .route(
            "/v1/loans/{id}/collateral/{collateral_id}/lien",
            post(handlers::register_lien),
        )
        .route("/v1/loans/{id}/coverage", get(handlers::get_coverage))
        // ── Floating-rate repricing ────────────────────────────────────
        .route(
            "/v1/loans/{id}/rate-changes",
            post(handlers::create_rate_change),
        )
        // ── Collections ────────────────────────────────────────────────
        .route("/v1/collections/queue", get(handlers::collections_queue))
        .route(
            "/v1/schedule-templates",
            get(handlers::list_schedule_templates),
        )
        .route("/v1/collateral", get(handlers::list_all_collateral))
        // ── Admin UI (SDUI) + policy admin (§3.6) ───────────────────────
        .route("/v1/admin/ui/{*page}", get(crate::admin_ui::get_admin_ui))
        .route("/v1/admin/overview", get(crate::admin_ui::admin_overview))
        // Admin DATA endpoints the SDUI DataTable widgets fetch (the renderer
        // calls `/v1/admin{data_endpoint}`). Without these the operator pages
        // had nothing to render, so a headed admin run showed prose and no
        // loan book. They alias the public list handlers, so the UI and the
        // API cannot disagree about the shape of a loan.
        .route("/v1/admin/loan-products", get(handlers::list_loan_products))
        .route("/v1/admin/loans", get(handlers::list_loans))
        .route("/v1/admin/collections", get(handlers::collections_queue))
        .route(
            "/v1/admin/schedule-templates",
            get(handlers::list_schedule_templates),
        )
        .route("/v1/admin/applications", get(handlers::list_applications))
        .route("/v1/admin/collateral", get(handlers::list_all_collateral))
        .route(
            "/v1/admin/policy-sets",
            get(sentin8::shield::admin::list_policy_sets::<AppState>),
        )
        .route(
            "/v1/admin/policy-sets/{name}",
            get(sentin8::shield::admin::get_policy_set::<AppState>)
                .put(sentin8::shield::admin::put_policy_set::<AppState>)
                .delete(sentin8::shield::admin::delete_policy_set::<AppState>),
        )
        .route(
            "/v1/admin/policy-sets/{name}/test",
            post(sentin8::shield::admin::test_policy_set::<AppState>),
        )
        .route(
            "/v1/admin/policy-sets/enforce",
            post(sentin8::shield::admin::admin_enforce_policy_set::<AppState>),
        )
        .route(
            "/v1/admin/policy-sets/shadow",
            post(sentin8::shield::admin::admin_shadow_policy_set::<AppState>),
        )
        .route(
            "/v1/admin/policy-sets/disable",
            post(sentin8::shield::admin::admin_disable_policy_set::<AppState>),
        )
        .route(
            "/v1/admin/relations",
            get(sentin8::shield::admin::list_relations::<AppState>)
                .put(sentin8::shield::admin::put_relation::<AppState>)
                .delete(sentin8::shield::admin::delete_relation::<AppState>),
        )
        .route(
            "/v1/admin/relations/check",
            get(sentin8::shield::admin::check_relation::<AppState>),
        )
        .route(
            "/v1/admin/attributes",
            get(sentin8::shield::admin::list_attributes::<AppState>)
                .put(sentin8::shield::admin::put_attribute::<AppState>)
                .delete(sentin8::shield::admin::delete_attribute::<AppState>),
        )
        .with_state(state)
}

/// Shared policy-admin surface accessor (§3.6).
impl sentin8::shield::admin::HasPolicyAdmin for AppState {
    fn policy_admin(&self) -> &sentin8::shield::admin::SharedAdminState {
        &self.admin
    }
}
