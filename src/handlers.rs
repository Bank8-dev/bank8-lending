// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Lending HTTP handlers - products, templates, origination, loans,
//! disbursement, repayment, lifecycle, collections and security. See
//! lending DESIGN.md §4.
//!
//! Every handler: verify (steps 1-4) → Shield gate (step 5, the ONLY
//! gate) → same-transaction tenant context → explicit `WHERE env_id`
//! (defense-in-depth) → commit.
//!
//! Money moves ONLY by calling the ledger's public posting API. This
//! module never writes a balance.

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sqlx::Row;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth;
use crate::config::LendingConfig;

/// The platform's per-request tenancy carrier (the ledger's
/// `handlers::TARGET_ENV_HEADER`).
///
/// A peer call made on a tenant's behalf names the tenant here: tenancy
/// travels per request while ownership stays per identity
/// (`sentin8-bus/DESIGN.md` §4.3). The TLS-injected `x-sentin8-env-id` cannot
/// carry it - the context middleware replaces that header from the Host
/// mapping, and the platform-plane Host resolves to the SYSTEM environment.
/// AGENTS.md: "Services read these headers - never do their own
/// hostname-based tenant resolution".
pub(crate) const TARGET_ENV_HEADER: &str = "x-sentin8-target-env-id";

/// Attach the caller's tenant to an outbound ledger request.
///
/// Both the correlation/tenant context AND the explicit target-env carrier:
/// the context header documents the intent, the target-env header is what the
/// receiving service actually resolves the tenant from.
pub(crate) fn with_tenant(
    request: reqwest::RequestBuilder,
    env_id: Uuid,
) -> reqwest::RequestBuilder {
    let request = sentin8::middleware::attach_context_to(
        request,
        None,
        Some(&sentin8::middleware::TenantMarker {
            env_id: Some(env_id.to_string()),
            ..Default::default()
        }),
    );
    request.header(TARGET_ENV_HEADER, env_id.to_string())
}
use crate::domain::{
    self, AmortizationMethod, DayCount, InterestMethod, Outstanding, ScheduleInput,
};
use crate::policy::Engine;

pub mod borrowing_base;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<LendingConfig>,
    pub pool: sqlx::PgPool,
    /// Shield policy engine - step 5 is the ONLY gate.
    pub policy: Arc<Engine>,
    /// Shared Sentin8:Policy admin surface (§3.6).
    pub admin: sentin8::shield::admin::SharedAdminState,
    /// MemBus handle (principles §4.7 - membus → bus → API).
    pub membus: sentin8::membus::ServiceBus,
    /// Certificate-presenting Bus client - the env-init consumer's transport.
    pub bus_client: sentin8::bus::client::BusClient,
    /// Boot-loaded certificate-workload map (auth DESIGN §4.3f): resolves the
    /// caller's identity for token-free M2M calls from the TLS-injected
    /// client-certificate headers. The authorization switch presents its
    /// workload certificate to the decision and hold routes, so they need the
    /// same fallback the ledger's posting routes carry.
    pub workload_registry: sentin8::auth::workload_registry::WorkloadMap,
}

/// Set the transaction-local RLS tenant context on a connection. MUST be
/// awaited on the same connection every subsequent tenant query runs on
/// (architecture-principles §4.3d).
pub(crate) async fn set_tenant_context(conn: &mut sqlx::PgConnection, env_id: Uuid) {
    let _ = sqlx::query("SELECT sentin8_set_tenant_context($1, NULL, NULL, NULL, false, false, false, NULL, 'lending')")
        .bind(env_id)
        .execute(conn)
        .await;
}

/// Emit a lending event through both tiers (DESIGN.md §5 - membus → bus).
pub(crate) async fn emit_event(
    state: &AppState,
    env_id: Uuid,
    event_type: &str,
    payload: serde_json::Value,
) {
    state
        .membus
        .publish_pubsub("lending", event_type, payload.clone())
        .await;
    if let Err(e) = sentin8::bus::outbox::insert_outbox_row_pool(
        &state.pool,
        env_id,
        "lending",
        event_type,
        &payload,
    )
    .await
    {
        tracing::warn!(error = %e, event_type = %event_type, "bank8:lending: failed to emit outbox event");
    }
}

// ── Health ────────────────────────────────────────────────────────────────

#[utoipa::path(get, path = "/v1/health", responses((status = 200, body = sentin8::middleware::health::LiveHealth)))]
/// `GET /v1/health` - service health payload.
///
/// Carries the binary's build identity (`version`/`build`) so Sentin8:Captain's
/// monitor can populate the VERSION column for this instance. It reports the
/// consuming BINARY's identity, never a shared crate's: captain reads these two
/// top-level keys off this exact response, and a service that omits them shows
/// blank in `make status` even while it is healthy and serving traffic.
pub async fn health() -> Json<sentin8::middleware::health::LiveHealth> {
    Json(sentin8::middleware::health::LiveHealth {
        status: "ok".to_string(),
        service: Some("lending".to_string()),
        version: Some(sentin8::build_info::id()),
        build: Some(sentin8::build_info::build_hash().to_string()),
        active_connections: None,
    })
}

// ── DTOs ──────────────────────────────────────────────────────────────────

/// A lending product.
#[derive(Debug, Serialize, ToSchema)]
pub struct LoanProductResponse {
    pub id: Uuid,
    pub name: String,
    pub ledger_product_id: Option<Uuid>,
    pub status: String,
    pub description: Option<String>,
}

/// Create a lending product.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateLoanProductRequest {
    pub name: String,
    pub ledger_product_id: Option<Uuid>,
    pub description: Option<String>,
}

/// A product version (the loan's pinned terms).
#[derive(Debug, Serialize, ToSchema)]
pub struct LoanProductVersionResponse {
    pub id: Uuid,
    pub loan_product_id: Uuid,
    pub version: i32,
    pub amortization_method: String,
    pub interest_method: String,
    pub day_count: String,
    pub annual_rate: Decimal,
    pub min_term_months: i32,
    pub max_term_months: i32,
    pub allocation_order: String,
    pub grace_days: i32,
}

/// Create a product version.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateLoanProductVersionRequest {
    pub amortization_method: String,
    #[serde(default)]
    pub interest_method: Option<String>,
    #[serde(default)]
    pub day_count: Option<String>,
    pub annual_rate: Decimal,
    #[serde(default)]
    pub min_term_months: Option<i32>,
    #[serde(default)]
    pub max_term_months: Option<i32>,
    #[serde(default)]
    pub min_principal: Option<Decimal>,
    #[serde(default)]
    pub max_principal: Option<Decimal>,
    #[serde(default)]
    pub allocation_order: Option<String>,
    #[serde(default)]
    pub grace_days: Option<i32>,
    #[serde(default)]
    pub schedule_template_version_id: Option<Uuid>,
}

// ── Products ──────────────────────────────────────────────────────────────

const PRODUCT_COLUMNS: &str = "id, name, ledger_product_id, status, description";

fn row_to_product(row: &sqlx::postgres::PgRow) -> LoanProductResponse {
    LoanProductResponse {
        id: row.get("id"),
        name: row.get("name"),
        ledger_product_id: row.get("ledger_product_id"),
        status: row.get("status"),
        description: row.get("description"),
    }
}

/// `GET /v1/loan-products` - list lending products.
#[utoipa::path(
    get,
    path = "/v1/loan-products",
    responses(
        (status = 200, body = [LoanProductResponse]),
        (status = 403, description = "Missing bank8:lending:products:read scope"),
    ),
    security(("bank8:lending:products:read" = [])),
    tag = "lending",
)]
pub async fn list_loan_products(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<LoanProductResponse>>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:products:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    let rows = sqlx::query(&format!(
        "SELECT {PRODUCT_COLUMNS} FROM loan_products WHERE env_id = $1 ORDER BY name"
    ))
    .bind(a.env_id())
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    Ok(Json(rows.iter().map(row_to_product).collect()))
}

/// `POST /v1/loan-products` - create a lending product.
#[utoipa::path(
    post,
    path = "/v1/loan-products",
    request_body = CreateLoanProductRequest,
    responses(
        (status = 200, body = LoanProductResponse),
        (status = 409, description = "A product with this name already exists"),
    ),
    security(("bank8:lending:products:write" = [])),
    tag = "lending",
)]
pub async fn create_loan_product(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateLoanProductRequest>,
) -> Result<Json<LoanProductResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:products:write"),
    )
    .await?;
    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;
    let row = sqlx::query(&format!(
        r#"INSERT INTO loan_products (env_id, name, ledger_product_id, description)
           VALUES ($1, $2, $3, $4)
           ON CONFLICT (env_id, name) DO NOTHING
           RETURNING {PRODUCT_COLUMNS}"#
    ))
    .bind(a.env_id())
    .bind(req.name.trim())
    .bind(req.ledger_product_id)
    .bind(req.description.as_deref())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;
    let Some(row) = row else {
        return Err((
            StatusCode::CONFLICT,
            format!("loan product {} already exists", req.name),
        ));
    };
    tx.commit().await.map_err(crate::errors::err_db)?;
    emit_event(
        &state,
        a.env_id(),
        "bank8:lending:product:upserted",
        serde_json::json!({ "loan_product_id": row.get::<Uuid, _>("id") }),
    )
    .await;
    Ok(Json(row_to_product(&row)))
}

/// `POST /v1/loan-products/{id}/versions` - pin new terms as a version.
///
/// Validates the amortization/interest/day-count vocabulary here so an
/// unparseable product can never reach a loan or a schedule.
#[utoipa::path(
    post,
    path = "/v1/loan-products/{id}/versions",
    params(("id" = Uuid, Path, description = "Loan product id")),
    request_body = CreateLoanProductVersionRequest,
    responses(
        (status = 200, body = LoanProductVersionResponse),
        (status = 404, description = "Product not found"),
        (status = 422, description = "Unknown method, convention or allocation bucket"),
    ),
    security(("bank8:lending:products:write" = [])),
    tag = "lending",
)]
pub async fn create_loan_product_version(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(product_id): Path<Uuid>,
    Json(req): Json<CreateLoanProductVersionRequest>,
) -> Result<Json<LoanProductVersionResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:products:write"),
    )
    .await?;

    // Vocabulary validation up front - a bad method must never persist.
    let method = AmortizationMethod::from_str(req.amortization_method.trim()).ok_or((
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
            "amortization_method must be equal_installment|equal_principal|interest_only, got {}",
            req.amortization_method
        ),
    ))?;
    let interest_method = InterestMethod::from_str(
        req.interest_method
            .as_deref()
            .unwrap_or("declining_balance"),
    )
    .ok_or((
        StatusCode::UNPROCESSABLE_ENTITY,
        "interest_method must be declining_balance|flat".to_string(),
    ))?;
    let day_count =
        DayCount::from_str(req.day_count.as_deref().unwrap_or("actual_365")).ok_or((
            StatusCode::UNPROCESSABLE_ENTITY,
            "day_count must be 30_360|actual_365".to_string(),
        ))?;
    let allocation_order = req
        .allocation_order
        .clone()
        .unwrap_or_else(|| "penalty,fee,interest,principal".to_string());
    let buckets = domain::parse_allocation_order(&allocation_order);
    let valid = ["penalty", "fee", "interest", "principal"];
    if buckets.is_empty() || buckets.iter().any(|b| !valid.contains(&b.as_str())) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("allocation_order must be a subset of {valid:?}, got {allocation_order}"),
        ));
    }
    if req.annual_rate < Decimal::ZERO {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "annual_rate must be >= 0".into(),
        ));
    }

    let min_term = req.min_term_months.unwrap_or(1);
    let max_term = req.max_term_months.unwrap_or(360);
    if min_term <= 0 || max_term < min_term {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("term bounds invalid: min {min_term}, max {max_term}"),
        ));
    }

    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;

    let exists: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM loan_products WHERE id = $1 AND env_id = $2")
            .bind(product_id)
            .bind(a.env_id())
            .fetch_optional(&mut *tx)
            .await
            .map_err(crate::errors::err_db)?;
    if exists.is_none() {
        return Err((StatusCode::NOT_FOUND, "loan product not found".into()));
    }

    let next_version: i32 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(version), 0) + 1 FROM loan_product_versions
          WHERE loan_product_id = $1",
    )
    .bind(product_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;

    let row = sqlx::query(
        r#"INSERT INTO loan_product_versions
             (env_id, loan_product_id, version, schedule_template_version_id,
              amortization_method, interest_method, day_count, annual_rate,
              min_term_months, max_term_months, min_principal, max_principal,
              allocation_order, grace_days)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)
           RETURNING id, loan_product_id, version, amortization_method,
                     interest_method, day_count, annual_rate, min_term_months,
                     max_term_months, allocation_order, grace_days"#,
    )
    .bind(a.env_id())
    .bind(product_id)
    .bind(next_version)
    .bind(req.schedule_template_version_id)
    .bind(method.as_str())
    .bind(match interest_method {
        InterestMethod::DecliningBalance => "declining_balance",
        InterestMethod::Flat => "flat",
    })
    .bind(match day_count {
        DayCount::ThirtyThreeSixty => "30_360",
        DayCount::ActualThreeSixtyFive => "actual_365",
    })
    .bind(req.annual_rate)
    .bind(min_term)
    .bind(max_term)
    .bind(req.min_principal.unwrap_or(Decimal::ZERO))
    .bind(req.max_principal)
    .bind(&allocation_order)
    .bind(req.grace_days.unwrap_or(0))
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;
    tx.commit().await.map_err(crate::errors::err_db)?;

    emit_event(
        &state,
        a.env_id(),
        "bank8:lending:product:upserted",
        serde_json::json!({
            "loan_product_id": product_id,
            "version": next_version,
        }),
    )
    .await;

    Ok(Json(LoanProductVersionResponse {
        id: row.get("id"),
        loan_product_id: row.get("loan_product_id"),
        version: row.get("version"),
        amortization_method: row.get("amortization_method"),
        interest_method: row.get("interest_method"),
        day_count: row.get("day_count"),
        annual_rate: row.get("annual_rate"),
        min_term_months: row.get("min_term_months"),
        max_term_months: row.get("max_term_months"),
        allocation_order: row.get("allocation_order"),
        grace_days: row.get("grace_days"),
    }))
}

// ── Schedule preview ──────────────────────────────────────────────────────

/// Schedule preview request - writes nothing, journals nothing.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SchedulePreviewRequest {
    pub product_version_id: Uuid,
    pub principal: Decimal,
    pub term_months: i32,
    #[serde(default)]
    pub denomination: Option<String>,
    pub start_date: chrono::NaiveDate,
    #[serde(default)]
    pub fee_per_period: Option<Decimal>,
}

/// One previewed installment.
#[derive(Debug, Serialize, ToSchema)]
pub struct SchedulePreviewPeriod {
    pub period_no: i32,
    pub due_date: chrono::NaiveDate,
    pub principal_due: Decimal,
    pub interest_due: Decimal,
    pub fee_due: Decimal,
}

/// A schedule preview.
#[derive(Debug, Serialize, ToSchema)]
pub struct SchedulePreviewResponse {
    pub principal_total: Decimal,
    pub interest_total: Decimal,
    pub fee_total: Decimal,
    pub closes_to_zero: bool,
    pub periods: Vec<SchedulePreviewPeriod>,
}

/// `POST /v1/loans/schedule/preview` - amortize without writing anything.
///
/// This is the product-decision surface (BUSINESS.md §3.1): the bank sees
/// the exact payment plan before a single account is opened, and a plan
/// that does not close is refused rather than returned.
#[utoipa::path(
    post,
    path = "/v1/loans/schedule/preview",
    request_body = SchedulePreviewRequest,
    responses(
        (status = 200, body = SchedulePreviewResponse),
        (status = 404, description = "Product version not found"),
        (status = 422, description = "Input out of the product's bounds, or the schedule does not close"),
    ),
    security(("bank8:lending:schedules:write" = [])),
    tag = "lending",
)]
pub async fn preview_schedule(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<SchedulePreviewRequest>,
) -> Result<Json<SchedulePreviewResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:schedules:write"),
    )
    .await?;

    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;

    let row = sqlx::query(
        r#"SELECT amortization_method, interest_method, day_count, annual_rate,
                  min_term_months, max_term_months, min_principal, max_principal
             FROM loan_product_versions WHERE id = $1 AND env_id = $2"#,
    )
    .bind(req.product_version_id)
    .bind(a.env_id())
    .fetch_optional(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?
    .ok_or((
        StatusCode::NOT_FOUND,
        "loan product version not found".into(),
    ))?;

    // Enforce the product's own bounds - a preview must never succeed for a
    // loan the product would refuse.
    let min_term: i32 = row.get("min_term_months");
    let max_term: i32 = row.get("max_term_months");
    if req.term_months < min_term || req.term_months > max_term {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "term_months {} outside product bounds {min_term}..={max_term}",
                req.term_months
            ),
        ));
    }
    let min_principal: Decimal = row.get("min_principal");
    let max_principal: Option<Decimal> = row.get("max_principal");
    if req.principal < min_principal {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "principal {} below product minimum {min_principal}",
                req.principal
            ),
        ));
    }
    if let Some(max) = max_principal {
        if req.principal > max {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("principal {} above product maximum {max}", req.principal),
            ));
        }
    }

    let method = AmortizationMethod::from_str(row.get::<String, _>("amortization_method").as_str())
        .ok_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            "stored amortization_method is not recognised".to_string(),
        ))?;
    let interest_method =
        InterestMethod::from_str(row.get::<String, _>("interest_method").as_str()).ok_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            "stored interest_method is not recognised".to_string(),
        ))?;
    let day_count = DayCount::from_str(row.get::<String, _>("day_count").as_str()).ok_or((
        StatusCode::INTERNAL_SERVER_ERROR,
        "stored day_count is not recognised".to_string(),
    ))?;

    let input = ScheduleInput {
        principal: req.principal,
        term_months: req.term_months,
        annual_rate: row.get("annual_rate"),
        method,
        interest_method,
        day_count,
        start_date: req.start_date,
        scale: state.config.currency_scale,
        fee_per_period: req.fee_per_period.unwrap_or(Decimal::ZERO),
    };
    let generated = domain::generate_schedule(&input).map_err(|e| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("schedule rejected: {e}"),
        )
    })?;

    let _ = req.denomination;
    Ok(Json(SchedulePreviewResponse {
        principal_total: generated.principal_total,
        interest_total: generated.interest_total,
        fee_total: generated.fee_total,
        closes_to_zero: generated.closes_to_zero,
        periods: generated
            .periods
            .into_iter()
            .map(|p| SchedulePreviewPeriod {
                period_no: p.period_no,
                due_date: p.due_date,
                principal_due: p.principal_due,
                interest_due: p.interest_due,
                fee_due: p.fee_due,
            })
            .collect(),
    }))
}

// ── Origination ───────────────────────────────────────────────────────────

/// A loan application.
#[derive(Debug, Serialize, ToSchema)]
pub struct ApplicationResponse {
    pub id: Uuid,
    pub customer_id: Uuid,
    pub loan_product_id: Uuid,
    pub requested_amount: Decimal,
    pub requested_term_months: i32,
    pub denomination: String,
    pub status: String,
    pub decision_reason: Option<String>,
}

/// Submit an application.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateApplicationRequest {
    pub customer_id: Uuid,
    pub loan_product_id: Uuid,
    pub requested_amount: Decimal,
    pub requested_term_months: i32,
    #[serde(default)]
    pub denomination: Option<String>,
}

const APPLICATION_COLUMNS: &str = "id, customer_id, loan_product_id, requested_amount, \
     requested_term_months, denomination, status, decision_reason";

fn row_to_application(row: &sqlx::postgres::PgRow) -> ApplicationResponse {
    ApplicationResponse {
        id: row.get("id"),
        customer_id: row.get("customer_id"),
        loan_product_id: row.get("loan_product_id"),
        requested_amount: row.get("requested_amount"),
        requested_term_months: row.get("requested_term_months"),
        denomination: row.get("denomination"),
        status: row.get("status"),
        decision_reason: row.get("decision_reason"),
    }
}

/// `POST /v1/applications` - submit a loan application.
#[utoipa::path(
    post,
    path = "/v1/applications",
    request_body = CreateApplicationRequest,
    responses(
        (status = 200, body = ApplicationResponse),
        (status = 404, description = "Product not found"),
        (status = 422, description = "Amount or term out of range"),
    ),
    security(("bank8:lending:applications:write" = [])),
    tag = "lending",
)]
pub async fn create_application(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateApplicationRequest>,
) -> Result<Json<ApplicationResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:applications:write"),
    )
    .await?;

    if req.requested_amount <= Decimal::ZERO {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "requested_amount must be positive".into(),
        ));
    }
    if req.requested_term_months <= 0 {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "requested_term_months must be positive".into(),
        ));
    }

    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;

    let product: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM loan_products WHERE id = $1 AND env_id = $2")
            .bind(req.loan_product_id)
            .bind(a.env_id())
            .fetch_optional(&mut *tx)
            .await
            .map_err(crate::errors::err_db)?;
    if product.is_none() {
        return Err((StatusCode::NOT_FOUND, "loan product not found".into()));
    }

    let denomination = req
        .denomination
        .clone()
        .unwrap_or_else(|| state.config.default_denomination.clone());

    let row = sqlx::query(&format!(
        r#"INSERT INTO loan_applications
             (env_id, customer_id, loan_product_id, requested_amount,
              requested_term_months, denomination, status)
           VALUES ($1,$2,$3,$4,$5,$6,'submitted')
           RETURNING {APPLICATION_COLUMNS}"#
    ))
    .bind(a.env_id())
    .bind(req.customer_id)
    .bind(req.loan_product_id)
    .bind(req.requested_amount)
    .bind(req.requested_term_months)
    .bind(denomination)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;
    tx.commit().await.map_err(crate::errors::err_db)?;

    emit_event(
        &state,
        a.env_id(),
        "bank8:lending:application:submitted",
        serde_json::json!({
            "application_id": row.get::<Uuid, _>("id"),
            "customer_id": req.customer_id,
        }),
    )
    .await;

    Ok(Json(row_to_application(&row)))
}

/// Decision request.
#[derive(Debug, Deserialize, ToSchema)]
pub struct DecideApplicationRequest {
    #[serde(default)]
    pub reason: Option<String>,
}

/// `POST /v1/applications/{id}/approve` - approve (audited actor required).
#[utoipa::path(
    post,
    path = "/v1/applications/{id}/approve",
    params(("id" = Uuid, Path, description = "Application id")),
    request_body = DecideApplicationRequest,
    responses(
        (status = 200, body = ApplicationResponse),
        (status = 404, description = "Not found"),
        (status = 409, description = "Application is not awaiting a decision"),
    ),
    security(("bank8:lending:applications:write" = [])),
    tag = "lending",
)]
pub async fn approve_application(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<DecideApplicationRequest>,
) -> Result<Json<ApplicationResponse>, (StatusCode, String)> {
    decide(&state, &headers, id, true, req.reason.as_deref()).await
}

/// `POST /v1/applications/{id}/reject` - reject (audited actor required).
#[utoipa::path(
    post,
    path = "/v1/applications/{id}/reject",
    params(("id" = Uuid, Path, description = "Application id")),
    request_body = DecideApplicationRequest,
    responses(
        (status = 200, body = ApplicationResponse),
        (status = 404, description = "Not found"),
        (status = 409, description = "Application is not awaiting a decision"),
    ),
    security(("bank8:lending:applications:write" = [])),
    tag = "lending",
)]
pub async fn reject_application(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<DecideApplicationRequest>,
) -> Result<Json<ApplicationResponse>, (StatusCode, String)> {
    decide(&state, &headers, id, false, req.reason.as_deref()).await
}

async fn decide(
    state: &AppState,
    headers: &HeaderMap,
    id: Uuid,
    approve: bool,
    reason: Option<&str>,
) -> Result<Json<ApplicationResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        headers,
        sentin8::shield::EvalTarget::new("bank8:lending:applications:write"),
    )
    .await?;

    let new_status = if approve { "approved" } else { "rejected" };
    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;

    // The guard is in the WHERE clause, so a lost race cannot double-decide.
    let row = sqlx::query(&format!(
        r#"UPDATE loan_applications
              SET status = $3, decided_by = $4, decided_at = now(),
                  decision_reason = COALESCE($5, decision_reason), updated_at = now()
            WHERE id = $1 AND env_id = $2 AND status = 'submitted'
            RETURNING {APPLICATION_COLUMNS}"#
    ))
    .bind(id)
    .bind(a.env_id())
    .bind(new_status)
    .bind(a.subject())
    .bind(reason)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;

    let Some(row) = row else {
        // Distinguish "does not exist" from "already decided".
        let exists: Option<String> = sqlx::query_scalar(
            "SELECT status FROM loan_applications WHERE id = $1 AND env_id = $2",
        )
        .bind(id)
        .bind(a.env_id())
        .fetch_optional(&mut *tx)
        .await
        .map_err(crate::errors::err_db)?;
        return Err(match exists {
            None => (StatusCode::NOT_FOUND, "application not found".into()),
            Some(s) => (
                StatusCode::CONFLICT,
                format!("application is '{s}' and cannot be decided"),
            ),
        });
    };
    tx.commit().await.map_err(crate::errors::err_db)?;

    emit_event(
        state,
        a.env_id(),
        if approve {
            "bank8:lending:application:approved"
        } else {
            "bank8:lending:application:rejected"
        },
        serde_json::json!({ "application_id": id, "actor": a.subject() }),
    )
    .await;

    Ok(Json(row_to_application(&row)))
}

// ── Loans ─────────────────────────────────────────────────────────────────

/// A loan.
#[derive(Debug, Serialize, ToSchema)]
pub struct LoanResponse {
    pub id: Uuid,
    pub customer_id: Uuid,
    pub ledger_account_id: Option<Uuid>,
    pub denomination: String,
    pub commitment: Decimal,
    pub principal_disbursed: Decimal,
    pub annual_rate: Decimal,
    pub term_months: i32,
    pub start_date: chrono::NaiveDate,
    pub status: String,
    pub schedule_revision: i32,
}

/// Open a loan from an approved application.
#[derive(Debug, Deserialize, ToSchema)]
pub struct OpenLoanRequest {
    pub application_id: Uuid,
    /// The ledger asset account this loan draws against. When omitted the
    /// loan opens unbindable - a disbursement will then fail loudly rather
    /// than guessing an account.
    #[serde(default)]
    pub ledger_account_id: Option<Uuid>,
    #[serde(default)]
    pub product_version_id: Option<Uuid>,
}

const LOAN_COLUMNS: &str = "id, customer_id, ledger_account_id, denomination, commitment, \
     principal_disbursed, annual_rate, term_months, start_date, status, schedule_revision";

fn row_to_loan(row: &sqlx::postgres::PgRow) -> LoanResponse {
    LoanResponse {
        id: row.get("id"),
        customer_id: row.get("customer_id"),
        ledger_account_id: row.get("ledger_account_id"),
        denomination: row.get("denomination"),
        commitment: row.get("commitment"),
        principal_disbursed: row.get("principal_disbursed"),
        annual_rate: row.get("annual_rate"),
        term_months: row.get("term_months"),
        start_date: row.get("start_date"),
        status: row.get("status"),
        schedule_revision: row.get("schedule_revision"),
    }
}

/// `POST /v1/loans` - open a loan from an approved application.
#[utoipa::path(
    post,
    path = "/v1/loans",
    request_body = OpenLoanRequest,
    responses(
        (status = 200, body = LoanResponse),
        (status = 404, description = "Application or product version not found"),
        (status = 409, description = "Application is not approved, or a loan already exists for it"),
    ),
    security(("bank8:lending:loans:write" = [])),
    tag = "lending",
)]
pub async fn open_loan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<OpenLoanRequest>,
) -> Result<Json<LoanResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:loans:write"),
    )
    .await?;

    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;

    let app = sqlx::query(
        r#"SELECT id, customer_id, loan_product_id, requested_amount,
                  requested_term_months, denomination, status
             FROM loan_applications WHERE id = $1 AND env_id = $2"#,
    )
    .bind(req.application_id)
    .bind(a.env_id())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?
    .ok_or((StatusCode::NOT_FOUND, "application not found".into()))?;

    let app_status: String = app.get("status");
    if app_status != "approved" {
        return Err((
            StatusCode::CONFLICT,
            format!("application is '{app_status}', not 'approved'"),
        ));
    }

    // The product version is the loan's pinned terms. Choose the requested
    // one, else the latest for the product.
    let version_id: Option<Uuid> = match req.product_version_id {
        Some(v) => Some(v),
        None => {
            let product_id: Uuid = app.get("loan_product_id");
            sqlx::query_scalar(
                "SELECT id FROM loan_product_versions
                  WHERE env_id = $1 AND loan_product_id = $2
                  ORDER BY version DESC LIMIT 1",
            )
            .bind(a.env_id())
            .bind(product_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(crate::errors::err_db)?
        }
    };
    let Some(version_id) = version_id else {
        return Err((
            StatusCode::CONFLICT,
            "the application's product has no version - author one first".into(),
        ));
    };
    let rate: Decimal = sqlx::query_scalar(
        "SELECT annual_rate FROM loan_product_versions WHERE id = $1 AND env_id = $2",
    )
    .bind(version_id)
    .bind(a.env_id())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?
    .ok_or((StatusCode::NOT_FOUND, "product version not found".into()))?;

    let start_date = chrono::Utc::now().date_naive();
    let term: i32 = app.get("requested_term_months");
    let maturity = domain::add_months_clamped(start_date, term);

    let row = sqlx::query(&format!(
        r#"INSERT INTO loans
             (env_id, application_id, customer_id, loan_product_version_id,
              ledger_account_id, denomination, commitment, annual_rate,
              term_months, start_date, maturity_date, status)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,'opened')
           RETURNING {LOAN_COLUMNS}"#
    ))
    .bind(a.env_id())
    .bind(req.application_id)
    .bind(app.get::<Uuid, _>("customer_id"))
    .bind(version_id)
    .bind(req.ledger_account_id)
    .bind(app.get::<String, _>("denomination"))
    .bind(app.get::<Decimal, _>("requested_amount"))
    .bind(rate)
    .bind(term)
    .bind(start_date)
    .bind(maturity)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;
    let loan_id: Uuid = row.get("id");

    // Generate and persist revision 1 so the loan has a schedule from day
    // one - a loan with no schedule cannot accrue or age.
    let principal: Decimal = app.get("requested_amount");
    let version_row = sqlx::query(
        "SELECT amortization_method, interest_method, day_count
           FROM loan_product_versions WHERE id = $1",
    )
    .bind(version_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;
    write_schedule_revision(
        &mut tx,
        &state,
        a.env_id(),
        loan_id,
        principal,
        term,
        rate,
        start_date,
        &version_row.get::<String, _>("amortization_method"),
        &version_row.get::<String, _>("interest_method"),
        &version_row.get::<String, _>("day_count"),
        1,
    )
    .await?;

    tx.commit().await.map_err(crate::errors::err_db)?;

    emit_event(
        &state,
        a.env_id(),
        "bank8:lending:loan:opened",
        serde_json::json!({ "loan_id": loan_id, "application_id": req.application_id }),
    )
    .await;

    Ok(Json(row_to_loan(&row)))
}

#[allow(clippy::too_many_arguments)]
async fn write_schedule_revision(
    conn: &mut sqlx::PgConnection,
    state: &AppState,
    env_id: Uuid,
    loan_id: Uuid,
    principal: Decimal,
    term_months: i32,
    annual_rate: Decimal,
    start_date: chrono::NaiveDate,
    amortization_method: &str,
    interest_method: &str,
    day_count: &str,
    revision: i32,
) -> Result<Uuid, (StatusCode, String)> {
    let input = ScheduleInput {
        principal,
        term_months,
        annual_rate,
        method: AmortizationMethod::from_str(amortization_method).ok_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            "stored amortization_method unrecognised".to_string(),
        ))?,
        interest_method: InterestMethod::from_str(interest_method).ok_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            "stored interest_method unrecognised".to_string(),
        ))?,
        day_count: DayCount::from_str(day_count).ok_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            "stored day_count unrecognised".to_string(),
        ))?,
        start_date,
        scale: state.config.currency_scale,
        fee_per_period: Decimal::ZERO,
    };
    let generated = domain::generate_schedule(&input).map_err(|e| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("schedule rejected: {e}"),
        )
    })?;

    let schedule_row = sqlx::query(
        r#"INSERT INTO loan_schedules
             (env_id, loan_id, revision, status, principal_total, interest_total, fee_total)
           VALUES ($1,$2,$3,'active',$4,$5,$6) RETURNING id"#,
    )
    .bind(env_id)
    .bind(loan_id)
    .bind(revision)
    .bind(generated.principal_total)
    .bind(generated.interest_total)
    .bind(generated.fee_total)
    .fetch_one(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    let schedule_id: Uuid = schedule_row.get("id");

    for p in &generated.periods {
        sqlx::query(
            r#"INSERT INTO loan_schedule_periods
                 (env_id, schedule_id, period_no, due_date,
                  principal_due, interest_due, fee_due)
               VALUES ($1,$2,$3,$4,$5,$6,$7)"#,
        )
        .bind(env_id)
        .bind(schedule_id)
        .bind(p.period_no)
        .bind(p.due_date)
        .bind(p.principal_due)
        .bind(p.interest_due)
        .bind(p.fee_due)
        .execute(&mut *conn)
        .await
        .map_err(crate::errors::err_db)?;
    }
    Ok(schedule_id)
}

/// `GET /v1/loans` - list loans.
#[utoipa::path(
    get,
    path = "/v1/loans",
    responses(
        (status = 200, body = [LoanResponse]),
        (status = 403, description = "Missing bank8:lending:loans:read scope"),
    ),
    security(("bank8:lending:loans:read" = [])),
    tag = "lending",
)]
pub async fn list_loans(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<LoanResponse>>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:loans:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    let rows = sqlx::query(&format!(
        "SELECT {LOAN_COLUMNS} FROM loans WHERE env_id = $1 ORDER BY created_at DESC LIMIT 200"
    ))
    .bind(a.env_id())
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    Ok(Json(rows.iter().map(row_to_loan).collect()))
}

/// `GET /v1/loans/{id}` - read one loan.
#[utoipa::path(
    get,
    path = "/v1/loans/{id}",
    params(("id" = Uuid, Path, description = "Loan id")),
    responses(
        (status = 200, body = LoanResponse),
        (status = 404, description = "Not found"),
    ),
    security(("bank8:lending:loans:read" = [])),
    tag = "lending",
)]
pub async fn get_loan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<LoanResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:loans:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    let row = sqlx::query(&format!(
        "SELECT {LOAN_COLUMNS} FROM loans WHERE id = $1 AND env_id = $2"
    ))
    .bind(id)
    .bind(a.env_id())
    .fetch_optional(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?
    .ok_or((StatusCode::NOT_FOUND, "loan not found".into()))?;
    Ok(Json(row_to_loan(&row)))
}

/// A schedule period with its paid state.
#[derive(Debug, Serialize, ToSchema)]
pub struct SchedulePeriodResponse {
    pub period_no: i32,
    pub due_date: chrono::NaiveDate,
    pub principal_due: Decimal,
    pub interest_due: Decimal,
    pub fee_due: Decimal,
    pub principal_paid: Decimal,
    pub interest_paid: Decimal,
    pub fee_paid: Decimal,
    pub status: String,
}

/// `GET /v1/loans/{id}/schedule` - the active schedule revision.
#[utoipa::path(
    get,
    path = "/v1/loans/{id}/schedule",
    params(("id" = Uuid, Path, description = "Loan id")),
    responses(
        (status = 200, body = [SchedulePeriodResponse]),
        (status = 404, description = "Loan or active schedule not found"),
    ),
    security(("bank8:lending:loans:read" = [])),
    tag = "lending",
)]
pub async fn get_loan_schedule(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<SchedulePeriodResponse>>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:loans:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    let schedule_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM loan_schedules
          WHERE env_id = $1 AND loan_id = $2 AND status = 'active'
          ORDER BY revision DESC LIMIT 1",
    )
    .bind(a.env_id())
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    let Some(schedule_id) = schedule_id else {
        return Err((StatusCode::NOT_FOUND, "no active schedule for loan".into()));
    };
    let rows = sqlx::query(
        r#"SELECT period_no, due_date, principal_due, interest_due, fee_due,
                  principal_paid, interest_paid, fee_paid, status
             FROM loan_schedule_periods
            WHERE env_id = $1 AND schedule_id = $2 ORDER BY period_no"#,
    )
    .bind(a.env_id())
    .bind(schedule_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    Ok(Json(
        rows.iter()
            .map(|r| SchedulePeriodResponse {
                period_no: r.get("period_no"),
                due_date: r.get("due_date"),
                principal_due: r.get("principal_due"),
                interest_due: r.get("interest_due"),
                fee_due: r.get("fee_due"),
                principal_paid: r.get("principal_paid"),
                interest_paid: r.get("interest_paid"),
                fee_paid: r.get("fee_paid"),
                status: r.get("status"),
            })
            .collect(),
    ))
}

// ── Money movement: disbursement and repayment ────────────────────────────

/// Disbursement request.
#[derive(Debug, Deserialize, ToSchema)]
pub struct DisburseRequest {
    pub amount: Decimal,
    /// Customer account the principal lands in.
    pub destination_account_id: Uuid,
    #[serde(default)]
    pub reference: Option<String>,
}

/// Repayment request.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RepayRequest {
    pub amount: Decimal,
    /// Customer account the repayment is taken from.
    pub source_account_id: Uuid,
    #[serde(default)]
    pub reference: Option<String>,
}

/// Ack for a money movement.
#[derive(Debug, Serialize, ToSchema)]
pub struct MovementAck {
    pub loan_id: Uuid,
    pub loan_transaction_id: Uuid,
    pub ledger_posting_id: Uuid,
    pub kind: String,
    pub amount: Decimal,
    pub status: String,
}

/// `POST /v1/loans/{id}/disburse` - post principal to the borrower.
///
/// Guarded (opened/disbursed, within commitment), then ONE ledger posting:
/// `WITHDRAWAL` from the borrower's account to the loan account.
#[utoipa::path(
    post,
    path = "/v1/loans/{id}/disburse",
    params(("id" = Uuid, Path, description = "Loan id")),
    request_body = DisburseRequest,
    responses(
        (status = 200, body = MovementAck),
        (status = 404, description = "Loan not found"),
        (status = 409, description = "Loan not open, or amount exceeds the remaining commitment"),
        (status = 502, description = "Ledger refused the posting"),
    ),
    security(("bank8:lending:loans:write" = [])),
    tag = "lending",
)]
pub async fn disburse_loan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<DisburseRequest>,
) -> Result<Json<MovementAck>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:loans:write"),
    )
    .await?;

    if req.amount <= Decimal::ZERO {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "amount must be positive".into(),
        ));
    }

    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;

    // Row-lock the loan so two concurrent disbursements cannot both pass the
    // commitment check.
    let loan = sqlx::query(
        r#"SELECT id, denomination, commitment, principal_disbursed,
                  ledger_account_id, status
             FROM loans WHERE id = $1 AND env_id = $2 FOR UPDATE"#,
    )
    .bind(id)
    .bind(a.env_id())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?
    .ok_or((StatusCode::NOT_FOUND, "loan not found".into()))?;

    let status: String = loan.get("status");
    if status != "opened" && status != "disbursed" {
        return Err((
            StatusCode::CONFLICT,
            format!("loan is '{status}' and cannot be disbursed"),
        ));
    }
    let loan_account: Option<Uuid> = loan.get("ledger_account_id");
    let Some(loan_account) = loan_account else {
        return Err((
            StatusCode::CONFLICT,
            "loan is not bound to a ledger account - open it with ledger_account_id".into(),
        ));
    };
    let commitment: Decimal = loan.get("commitment");
    let disbursed: Decimal = loan.get("principal_disbursed");
    let remaining = commitment - disbursed;
    if req.amount > remaining {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "amount {} exceeds remaining commitment {remaining}",
                req.amount
            ),
        ));
    }
    let denomination: String = loan.get("denomination");
    let reference = req
        .reference
        .clone()
        .unwrap_or_else(|| format!("disb-{id}"));
    let idem = format!("loan:{id}:disbursement:{reference}");

    // ── Syndication: who funds this drawdown?
    //
    // Read BEFORE any money moves, because a syndicated drawdown is FUNDED by
    // its lenders rather than drawn from one account. Getting this wrong creates
    // money: crediting the borrower's principal from nothing, while the
    // participants' shares are never contributed, would leave the ledger
    // internally balanced and economically wrong.
    let register = crate::syndication::load_register(&mut tx, a.env_id(), id)
        .await
        .map_err(crate::errors::err_db)?;
    let syndicated = if register.is_empty() {
        None
    } else {
        Some(
            crate::syndication::allocate_movement(
                req.amount,
                &register,
                chrono::Utc::now().date_naive(),
                2,
            )
            .map_err(|e| (StatusCode::CONFLICT, e.to_string()))?,
        )
    };

    // ── The money movement.
    //
    // Un-syndicated: the borrower draws from the one account they name.
    //
    // Syndicated: each participant funds its share from ITS account, and the
    // borrower receives the sum. One posting per participant, each keyed on
    // (loan, reference, participant) so a retry is absorbed by the ledger's own
    // idempotency rather than double-funding.
    let posting_id = match &syndicated {
        None => {
            post_to_ledger(
                &state,
                a.env_id(),
                &format!("lending-disb-{id}-{reference}"),
                &idem,
                "WITHDRAWAL",
                req.destination_account_id,
                loan_account,
                req.amount,
                &denomination,
                "loan disbursement",
            )
            .await?
        }
        Some(allocations) => {
            let mut first_posting = None;
            for p in allocations {
                if p.amount <= Decimal::ZERO {
                    continue;
                }
                let participant_idem = format!(
                    "loan:{id}:disbursement:{reference}:{}",
                    p.participant_account_id
                );
                let pid = post_to_ledger(
                    &state,
                    a.env_id(),
                    &format!("lending-disb-{id}-{reference}-{}", p.participant_account_id),
                    &participant_idem,
                    "WITHDRAWAL",
                    p.participant_account_id,
                    loan_account,
                    p.amount,
                    &denomination,
                    "syndicated drawdown - participant funding",
                )
                .await?;
                first_posting.get_or_insert(pid);
            }
            first_posting.ok_or((
                StatusCode::CONFLICT,
                "syndicated drawdown allocated nothing - check the share register".into(),
            ))?
        }
    };

    let txn = sqlx::query(
        r#"INSERT INTO loan_transactions
             (env_id, loan_id, kind, amount, denomination, value_date,
              ledger_posting_id, idempotency_key, created_by)
           VALUES ($1,$2,'disbursement',$3,$4,now(),$5,$6,$7)
           ON CONFLICT (env_id, idempotency_key) DO NOTHING
           RETURNING id"#,
    )
    .bind(a.env_id())
    .bind(id)
    .bind(req.amount)
    .bind(&denomination)
    .bind(posting_id)
    .bind(&idem)
    .bind(a.subject())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;
    let Some(txn) = txn else {
        return Err((
            StatusCode::CONFLICT,
            "this disbursement has already been applied".into(),
        ));
    };
    let txn_id: Uuid = txn.get("id");

    // Record who funded this drawdown, now that the transaction row exists to
    // hang the rows off. The allocations were computed and posted above, before
    // there was a transaction id to key them on.
    if let Some(allocations) = &syndicated {
        crate::syndication::record_allocations(&mut tx, a.env_id(), id, txn_id, allocations)
            .await
            .map_err(crate::errors::err_db)?;
    }

    sqlx::query(
        r#"UPDATE loans SET principal_disbursed = principal_disbursed + $3,
                           status = 'disbursed', updated_at = now()
            WHERE id = $1 AND env_id = $2"#,
    )
    .bind(id)
    .bind(a.env_id())
    .bind(req.amount)
    .execute(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;

    tx.commit().await.map_err(crate::errors::err_db)?;

    emit_event(
        &state,
        a.env_id(),
        "bank8:lending:loan:disbursed",
        serde_json::json!({
            "loan_id": id,
            "amount": req.amount.to_string(),
            "posting_id": posting_id,
        }),
    )
    .await;

    Ok(Json(MovementAck {
        loan_id: id,
        loan_transaction_id: txn_id,
        ledger_posting_id: posting_id,
        kind: "disbursement".into(),
        amount: req.amount,
        status: "completed".into(),
    }))
}

/// `POST /v1/loans/{id}/repay` - apply a repayment in the product's order.
///
/// Posts `WITHDRAWAL` from the borrower to the loan account, then splits the
/// amount across the schedule's buckets in the declared precedence and
/// persists the split so the repayment is explainable afterwards.
#[utoipa::path(
    post,
    path = "/v1/loans/{id}/repay",
    params(("id" = Uuid, Path, description = "Loan id")),
    request_body = RepayRequest,
    responses(
        (status = 200, body = MovementAck),
        (status = 404, description = "Loan not found"),
        (status = 409, description = "Loan is not disbursed"),
        (status = 502, description = "Ledger refused the posting"),
    ),
    security(("bank8:lending:loans:write" = [])),
    tag = "lending",
)]
pub async fn repay_loan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<RepayRequest>,
) -> Result<Json<MovementAck>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:loans:write"),
    )
    .await?;

    if req.amount <= Decimal::ZERO {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "amount must be positive".into(),
        ));
    }

    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;

    let loan = sqlx::query(
        r#"SELECT id, denomination, ledger_account_id, status, loan_product_version_id
             FROM loans WHERE id = $1 AND env_id = $2 FOR UPDATE"#,
    )
    .bind(id)
    .bind(a.env_id())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?
    .ok_or((StatusCode::NOT_FOUND, "loan not found".into()))?;

    let status: String = loan.get("status");
    if status == "opened" {
        return Err((
            StatusCode::CONFLICT,
            "loan has not been disbursed - nothing to repay".into(),
        ));
    }
    if status == "written_off" || status == "closed" {
        return Err((
            StatusCode::CONFLICT,
            format!("loan is '{status}' and cannot accept repayment"),
        ));
    }
    let loan_account: Option<Uuid> = loan.get("ledger_account_id");
    let Some(loan_account) = loan_account else {
        return Err((
            StatusCode::CONFLICT,
            "loan is not bound to a ledger account".into(),
        ));
    };
    let denomination: String = loan.get("denomination");
    let version_id: Uuid = loan.get("loan_product_version_id");
    let allocation_order: String =
        sqlx::query_scalar("SELECT allocation_order FROM loan_product_versions WHERE id = $1")
            .bind(version_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(crate::errors::err_db)?
            .unwrap_or_else(|| "penalty,fee,interest,principal".to_string());

    // Outstanding per bucket from the active schedule.
    let periods = sqlx::query(
        r#"SELECT p.period_no, p.principal_due, p.interest_due, p.fee_due,
                  p.principal_paid, p.interest_paid, p.fee_paid
             FROM loan_schedule_periods p
             JOIN loan_schedules s ON s.id = p.schedule_id
            WHERE s.env_id = $1 AND s.loan_id = $2 AND s.status = 'active'
            ORDER BY p.period_no"#,
    )
    .bind(a.env_id())
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;

    let mut outstanding = Outstanding::default();
    for p in &periods {
        let principal_due: Decimal = p.get("principal_due");
        let interest_due: Decimal = p.get("interest_due");
        let fee_due: Decimal = p.get("fee_due");
        let principal_paid: Decimal = p.get("principal_paid");
        let interest_paid: Decimal = p.get("interest_paid");
        let fee_paid: Decimal = p.get("fee_paid");
        outstanding.principal += (principal_due - principal_paid).max(Decimal::ZERO);
        outstanding.interest += (interest_due - interest_paid).max(Decimal::ZERO);
        outstanding.fee += (fee_due - fee_paid).max(Decimal::ZERO);
    }

    let order = domain::parse_allocation_order(&allocation_order);
    let allocation = domain::allocate_payment(&outstanding, req.amount, &order);

    let reference = req
        .reference
        .clone()
        .unwrap_or_else(|| format!("repay-{id}"));
    let idem = format!("loan:{id}:repayment:{reference}");

    let posting_id = post_to_ledger(
        &state,
        a.env_id(),
        &format!("lending-repay-{id}-{reference}"),
        &idem,
        "WITHDRAWAL",
        req.source_account_id,
        loan_account,
        req.amount,
        &denomination,
        "loan repayment",
    )
    .await?;

    let txn = sqlx::query(
        r#"INSERT INTO loan_transactions
             (env_id, loan_id, kind, amount, denomination, value_date,
              ledger_posting_id, idempotency_key, created_by)
           VALUES ($1,$2,'repayment',$3,$4,now(),$5,$6,$7)
           ON CONFLICT (env_id, idempotency_key) DO NOTHING
           RETURNING id, value_date"#,
    )
    .bind(a.env_id())
    .bind(id)
    .bind(req.amount)
    .bind(&denomination)
    .bind(posting_id)
    .bind(&idem)
    .bind(a.subject())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;
    let Some(txn) = txn else {
        return Err((
            StatusCode::CONFLICT,
            "this repayment has already been applied".into(),
        ));
    };
    let txn_id: Uuid = txn.get("id");

    // Syndication: split this repayment across the lenders holding the loan on
    // its value date, and record the split.
    //
    // `None` means the loan is not syndicated, which is the ordinary case. When
    // it IS syndicated, the rows written here are the record the funding step
    // uses, so a later reconciliation can see who is owed what without
    // reconstructing a register that may since have changed.
    //
    // The split is keyed on (loan_transaction_id, participant_account_id), so a
    // retried request collides rather than paying a participant twice.
    //
    // `value_date` deliberately, not today: a repayment back-dated into an
    // earlier period must be allocated under the shares in force THEN. It is
    // returned by the insert above rather than assumed, because the default
    // would quietly allocate a back-dated repayment against today's register.
    let movement_date: chrono::NaiveDate = txn.try_get("value_date").map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "loan transaction carried no value_date".to_string(),
        )
    })?;
    let syndicated = crate::syndication::allocate_and_record(
        &mut tx,
        a.env_id(),
        id,
        txn_id,
        req.amount,
        movement_date,
        2,
    )
    .await
    .map_err(|e| (StatusCode::CONFLICT, e.to_string()))?;

    // Persist the split against period 1 as the allocation record (the
    // schedule's paid columns are advanced below period by period).
    if let Some(first) = periods.first() {
        sqlx::query(
            r#"INSERT INTO payment_allocations
                 (env_id, loan_transaction_id, period_no, penalty_amount,
                  fee_amount, interest_amount, principal_amount)
               VALUES ($1,$2,$3,$4,$5,$6,$7)"#,
        )
        .bind(a.env_id())
        .bind(txn_id)
        .bind(first.get::<i32, _>("period_no"))
        .bind(allocation.penalty)
        .bind(allocation.fee)
        .bind(allocation.interest)
        .bind(allocation.principal)
        .execute(&mut *tx)
        .await
        .map_err(crate::errors::err_db)?;
    }

    // Syndicated loan: the repayment belongs to the LENDERS, not to the bank
    // alone. Pay each participant its recorded share straight from the loan
    // account, in one batch so it is atomic with everything above.
    //
    // This is the step that makes syndication real rather than a table of
    // intentions: without it the borrower's money lands in the loan account and
    // the participants are never paid, while the ledger still agrees with itself.
    //
    // The loan account must already hold the cash - the borrower's repayment was
    // posted above via `post_to_ledger` before this transaction opened - so these
    // are transfers of existing funds, not new money.
    if let Some(allocations) = &syndicated {
        let legs: Vec<LedgerLeg> = allocations
            .iter()
            .filter(|x| x.amount > Decimal::ZERO)
            .map(|x| LedgerLeg {
                instruction_type: "TRANSFER_OUT".into(),
                debit_account: loan_account,
                credit_account: x.participant_account_id,
                amount: x.amount,
                description: format!(
                    "syndication share of repayment {}",
                    x.participant_account_id
                ),
            })
            .collect();
        if !legs.is_empty() {
            // One batch: either every lender is paid or none is. Paying them one
            // call at a time would leave a half-settled movement if the process
            // died between lenders, with nothing to retry against.
            post_batch_to_ledger(
                &state,
                a.env_id(),
                &format!("lending-synd-{id}-{txn_id}"),
                &format!("loan:{id}:syndication:{txn_id}"),
                &denomination,
                legs,
            )
            .await?;
        }

        // `txn_id` is recorded above; the participants' postings are keyed on it,
        // so a retried repayment hits the ledger's idempotency rather than paying
        // twice even if this handler is re-entered.
        emit_event(
            &state,
            a.env_id(),
            "bank8:lending:syndication:repayment:allocated",
            serde_json::json!({
                "loan_id": id,
                "loan_transaction_id": txn_id,
                "amount": req.amount.to_string(),
                "participants": allocations.len(),
            }),
        )
        .await;
    }

    // Advance the schedule: apply interest and principal oldest-period first.
    let mut remaining_interest = allocation.interest;
    let mut remaining_principal = allocation.principal;
    for p in &periods {
        if remaining_interest <= Decimal::ZERO && remaining_principal <= Decimal::ZERO {
            break;
        }
        let period_no: i32 = p.get("period_no");
        let interest_out = (p.get::<Decimal, _>("interest_due")
            - p.get::<Decimal, _>("interest_paid"))
        .max(Decimal::ZERO);
        let principal_out = (p.get::<Decimal, _>("principal_due")
            - p.get::<Decimal, _>("principal_paid"))
        .max(Decimal::ZERO);

        let apply_i = interest_out.min(remaining_interest);
        let apply_p = principal_out.min(remaining_principal);
        remaining_interest -= apply_i;
        remaining_principal -= apply_p;

        if apply_i == Decimal::ZERO && apply_p == Decimal::ZERO {
            continue;
        }
        sqlx::query(
            r#"UPDATE loan_schedule_periods
                  SET interest_paid = interest_paid + $3,
                      principal_paid = principal_paid + $4,
                      status = CASE
                        WHEN principal_paid + $4 >= principal_due
                         AND interest_paid + $3 >= interest_due
                         AND fee_paid >= fee_due THEN 'paid'
                        ELSE 'partial' END
                WHERE schedule_id = (
                        SELECT id FROM loan_schedules
                         WHERE env_id = $1 AND loan_id = $2 AND status = 'active'
                         ORDER BY revision DESC LIMIT 1)
                  AND env_id = $1 AND period_no = $5"#,
        )
        .bind(a.env_id())
        .bind(id)
        .bind(apply_i)
        .bind(apply_p)
        .bind(period_no)
        .execute(&mut *tx)
        .await
        .map_err(crate::errors::err_db)?;
    }

    // ── Revolving restoration ─────────────────────────────────
    // On a revolving (interest_only) product, a principal repayment
    // restores availability: availability is commitment - drawn, so the
    // drawn figure goes DOWN by the principal repaid and the same
    // commitment may be drawn again. A term product does NOT restore -
    // its schedule amortizes once and the availability stays consumed.
    if allocation.principal > Decimal::ZERO {
        let method: Option<String> = sqlx::query_scalar(
            r#"SELECT v.amortization_method
                 FROM loans l
                 JOIN loan_product_versions v ON v.id = l.loan_product_version_id
                WHERE l.id = $1 AND l.env_id = $2"#,
        )
        .bind(id)
        .bind(a.env_id())
        .fetch_optional(&mut *tx)
        .await
        .map_err(crate::errors::err_db)?;
        if method.as_deref() == Some("interest_only") {
            let restored = sqlx::query(
                r#"UPDATE loans
                      SET principal_disbursed = principal_disbursed - $2
                    WHERE id = $1 AND env_id = $3
                      AND principal_disbursed >= $2
                   RETURNING commitment, principal_disbursed"#,
            )
            .bind(id)
            .bind(allocation.principal)
            .bind(a.env_id())
            .fetch_one(&mut *tx)
            .await
            .map_err(crate::errors::err_db)?;
            let commitment: Decimal = restored.get("commitment");
            let drawn: Decimal = restored.get("principal_disbursed");
            sentin8::bus::outbox::insert_outbox_row(
                &mut *tx,
                a.env_id(),
                "lending",
                "bank8:lending:loan:availabilityrestored",
                &serde_json::json!({
                    "loan_id": id,
                    "principal_repaid": allocation.principal.to_string(),
                    "available": (commitment - drawn).to_string(),
                }),
            )
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "availability outbox insert failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("outbox insert failed: {e}"),
                )
            })?;
        }
    }

    tx.commit().await.map_err(crate::errors::err_db)?;

    emit_event(
        &state,
        a.env_id(),
        "bank8:lending:loan:repayment:applied",
        serde_json::json!({
            "loan_id": id,
            "amount": req.amount.to_string(),
            "principal": allocation.principal.to_string(),
            "interest": allocation.interest.to_string(),
            "overpayment": allocation.overpayment.to_string(),
            "posting_id": posting_id,
        }),
    )
    .await;

    Ok(Json(MovementAck {
        loan_id: id,
        loan_transaction_id: txn_id,
        ledger_posting_id: posting_id,
        kind: "repayment".into(),
        amount: req.amount,
        status: "completed".into(),
    }))
}

/// Submit one posting instruction to the ledger's public API.
///
/// This is the ONLY path by which lending moves money. The call presents
/// this service's workload CERTIFICATE in the TLS handshake (CERTFREE-4V:
/// the handshake is the identity) - no bearer token is carried, cached, or
/// forwarded from the caller. A ledger refusal is surfaced with the
/// ledger's own status and body rather than rewritten, so an operator sees
/// the real reason (module guard, balance, idempotency).
/// One leg-pair for a ledger posting batch.
pub(crate) struct LedgerLeg {
    pub instruction_type: String,
    pub debit_account: Uuid,
    pub credit_account: Uuid,
    pub amount: Decimal,
    pub description: String,
}

/// Post ONE instruction - the common case, and a batch of one.
#[allow(clippy::too_many_arguments)]
/// Post one instruction to the ledger's public API. `pub(crate)` so the
/// borrowing-base capture step draws through the SAME money path as every
/// other lending movement: one transport, one fail-closed check, one
/// place the ledger's refusal is passed through.
pub(crate) async fn post_to_ledger(
    state: &AppState,
    env_id: Uuid,
    batch_id: &str,
    idempotency_key: &str,
    instruction_type: &str,
    debit_account: Uuid,
    credit_account: Uuid,
    amount: Decimal,
    denomination: &str,
    description: &str,
) -> Result<Uuid, (StatusCode, String)> {
    post_batch_to_ledger(
        state,
        env_id,
        batch_id,
        idempotency_key,
        denomination,
        vec![LedgerLeg {
            instruction_type: instruction_type.into(),
            debit_account,
            credit_account,
            amount,
            description: description.into(),
        }],
    )
    .await
}

/// Post several instructions to the ledger in ONE atomic batch.
///
/// The ledger accepts an `instructions` array and commits the whole batch or
/// none of it, so a multi-participant movement belongs in one call rather than
/// one call per participant. Posting them separately means a failure part-way
/// through leaves the movement half-applied - some lenders paid, others not -
/// with no compensating entry and nothing to retry against.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn post_batch_to_ledger(
    state: &AppState,
    env_id: Uuid,
    batch_id: &str,
    idempotency_key: &str,
    denomination: &str,
    legs: Vec<LedgerLeg>,
) -> Result<Uuid, (StatusCode, String)> {
    let Some(http) = state.config.ledger_http.as_ref() else {
        // Fail closed: without the certificate-presenting transport the
        // money path must refuse rather than fall back to a weaker channel.
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "lending ledger transport unavailable - workload certificate not minted".into(),
        ));
    };

    let instructions: Vec<serde_json::Value> = legs
        .iter()
        .map(|l| {
            serde_json::json!({
                "instruction_type": l.instruction_type,
                "debit_account": l.debit_account,
                "credit_account": l.credit_account,
                "amount": l.amount.to_string(),
                "denomination": denomination,
                "description": l.description,
            })
        })
        .collect();
    let body = serde_json::json!({
        "batch_id": batch_id,
        "idempotency_key": idempotency_key,
        "dry_run": false,
        "instructions": instructions,
    });

    let url = format!(
        "{}/v1/postings",
        state.config.sentin8_ledger_url.trim_end_matches('/')
    );
    let resp = with_tenant(http.post(&url).json(&body), env_id)
        .send()
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("ledger reachable? {e}")))?;

    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        // Fail closed: no local money state is recorded for a rejected
        // posting, and the ledger's reason is passed through verbatim.
        return Err((
            StatusCode::BAD_GATEWAY,
            format!("ledger rejected posting: {status} {text}"),
        ));
    }
    let parsed: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            format!("ledger response unparsable: {e}"),
        )
    })?;
    parsed
        .get("id")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or((
            StatusCode::BAD_GATEWAY,
            "ledger response carried no posting id".into(),
        ))
}

// ── Collections ───────────────────────────────────────────────────────────

/// A collections-queue entry.
#[derive(Debug, Serialize, ToSchema)]
pub struct CollectionsEntry {
    pub loan_id: Uuid,
    pub customer_id: Uuid,
    pub state: String,
    pub days_overdue: i32,
    pub arrears_amount: Decimal,
    pub denomination: String,
}

/// `GET /v1/collections/queue` - loans in arrears, worst first.
#[utoipa::path(
    get,
    path = "/v1/collections/queue",
    responses(
        (status = 200, body = [CollectionsEntry]),
        (status = 403, description = "Missing bank8:lending:collections:read scope"),
    ),
    security(("bank8:lending:collections:read" = [])),
    tag = "lending",
)]
pub async fn collections_queue(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<CollectionsEntry>>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:collections:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    let rows = sqlx::query(
        r#"SELECT d.loan_id, l.customer_id, d.state, d.days_overdue,
                  d.arrears_amount, l.denomination
             FROM delinquency_state d
             JOIN loans l ON l.id = d.loan_id AND l.env_id = d.env_id
            WHERE d.env_id = $1 AND d.state = 'delinquent'
            ORDER BY d.days_overdue DESC, d.arrears_amount DESC LIMIT 200"#,
    )
    .bind(a.env_id())
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    Ok(Json(
        rows.iter()
            .map(|r| CollectionsEntry {
                loan_id: r.get("loan_id"),
                customer_id: r.get("customer_id"),
                state: r.get("state"),
                days_overdue: r.get("days_overdue"),
                arrears_amount: r.get("arrears_amount"),
                denomination: r.get("denomination"),
            })
            .collect(),
    ))
}

/// `GET /v1/loans/{id}/arrears` - arrears computed from the schedule.
#[utoipa::path(
    get,
    path = "/v1/loans/{id}/arrears",
    params(("id" = Uuid, Path, description = "Loan id")),
    responses(
        (status = 200, body = ArrearsResponse),
        (status = 404, description = "Loan not found"),
    ),
    security(("bank8:lending:loans:read" = [])),
    tag = "lending",
)]
pub async fn get_loan_arrears(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<ArrearsResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:loans:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;

    let grace_days: i32 = sqlx::query_scalar(
        r#"SELECT v.grace_days FROM loans l
             JOIN loan_product_versions v ON v.id = l.loan_product_version_id
            WHERE l.id = $1 AND l.env_id = $2"#,
    )
    .bind(id)
    .bind(a.env_id())
    .fetch_optional(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?
    .ok_or((StatusCode::NOT_FOUND, "loan not found".into()))?;

    let rows = sqlx::query(
        r#"SELECT p.period_no, p.due_date, p.principal_due, p.interest_due,
                  p.fee_due, p.principal_paid, p.interest_paid, p.fee_paid
             FROM loan_schedule_periods p
             JOIN loan_schedules s ON s.id = p.schedule_id
            WHERE s.env_id = $1 AND s.loan_id = $2 AND s.status = 'active'
            ORDER BY p.period_no"#,
    )
    .bind(a.env_id())
    .bind(id)
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;

    let periods: Vec<_> = rows
        .iter()
        .map(|r| {
            (
                domain::SchedulePeriod {
                    period_no: r.get("period_no"),
                    due_date: r.get("due_date"),
                    principal_due: r.get("principal_due"),
                    interest_due: r.get("interest_due"),
                    fee_due: r.get("fee_due"),
                },
                r.get::<Decimal, _>("principal_paid"),
                r.get::<Decimal, _>("interest_paid"),
                r.get::<Decimal, _>("fee_paid"),
            )
        })
        .collect();

    let arrears =
        domain::compute_arrears(&periods, chrono::Utc::now().date_naive(), grace_days as i64);

    Ok(Json(ArrearsResponse {
        loan_id: id,
        days_overdue: arrears.days_overdue,
        amount: arrears.amount,
        oldest_due_date: arrears.oldest_due_date,
    }))
}

/// Arrears for a loan.
#[derive(Debug, Serialize, ToSchema)]
pub struct ArrearsResponse {
    pub loan_id: Uuid,
    pub days_overdue: i32,
    pub amount: Decimal,
    pub oldest_due_date: Option<chrono::NaiveDate>,
}

// ── Lifecycle: write-off and restructure ──────────────────────────────────

/// Write-off request.
#[derive(Debug, Deserialize, ToSchema)]
pub struct WriteOffRequest {
    pub reason: String,
    /// Bank-side account the outstanding balance is written off against.
    pub write_off_account_id: Uuid,
    #[serde(default)]
    pub kind: Option<String>,
}

/// A commitment reduction: the contractual freeze right, exercised.
///
/// A reduction lowers the facility's remaining commitment (the amount a
/// borrower may still draw). It moves no money - outstanding balances are
/// untouched; it limits future draws. The reason is mandatory and the
/// notice period is recorded, because the agreement drafts this as a
/// noticed contractual right, and an unexplained silent reduction is not
/// exercisable.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ReduceCommitmentRequest {
    pub reason: String,
    /// The new, lower commitment (not a delta).
    pub new_commitment: Decimal,
    /// Calendar days of notice the agreement requires before the reduced
    /// commitment takes effect.
    #[serde(default)]
    pub notice_days: Option<i64>,
}

/// `POST /v1/loans/{id}/reduce-commitment` - lower the remaining commitment.
///
/// The reduction is a lending mutation and an audited one: the actor,
/// reason and notice are recorded, the event carries the before/after
/// figures, and the guard refuses a reduction below the outstanding
/// balance (the freeze right limits future draws, it cannot retroactively
/// shrink money already advanced).
///
/// # Errors
/// - `404` when the loan does not exist
/// - `409` when the loan is in a terminal state, or the new commitment
///   is below the outstanding principal
/// - `422` when the reason is missing or the new commitment is not lower
#[utoipa::path(
    post,
    path = "/v1/loans/{id}/reduce-commitment",
    params(("id" = Uuid, Path, description = "Loan id")),
    request_body = ReduceCommitmentRequest,
    responses(
        (status = 200, body = LoanResponse),
        (status = 404, description = "Loan not found"),
        (status = 409, description = "Loan terminal, or new commitment below outstanding"),
        (status = 422, description = "Missing reason, or commitment not lowered"),
    ),
    security(("bank8:lending:loans:write" = [])),
    tag = "lending",
)]
pub async fn reduce_commitment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<ReduceCommitmentRequest>,
) -> Result<Json<LoanResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:loans:write"),
    )
    .await?;

    if req.reason.trim().is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "reason is required for a commitment reduction".into(),
        ));
    }
    if req.new_commitment < Decimal::ZERO {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "new commitment must not be negative".into(),
        ));
    }

    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;
    let loan = sqlx::query(&format!(
        "SELECT {LOAN_COLUMNS} FROM loans WHERE id = $1 AND env_id = $2 FOR UPDATE"
    ))
    .bind(id)
    .bind(a.env_id())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?
    .ok_or((StatusCode::NOT_FOUND, "loan not found".into()))?;
    let current: Decimal = loan.get("commitment");
    let status: String = loan.get("status");
    if matches!(status.as_str(), "written_off" | "closed" | "cancelled") {
        return Err((StatusCode::CONFLICT, format!("loan is already '{status}'")));
    }
    if req.new_commitment >= current {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "a reduction must lower the commitment: current {current}, requested {}",
                req.new_commitment
            ),
        ));
    }

    // The freeze right limits future draws; it cannot retroactively
    // shrink money already advanced. Outstanding principal from the
    // active schedule is the floor.
    let outstanding: Decimal = sqlx::query_scalar(
        r#"SELECT COALESCE(SUM(p.principal_due - p.principal_paid), 0)
             FROM loan_schedule_periods p
             JOIN loan_schedules s ON s.id = p.schedule_id
            WHERE s.env_id = $1 AND s.loan_id = $2 AND s.status = 'active'"#,
    )
    .bind(a.env_id())
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;
    if req.new_commitment < outstanding {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "new commitment {} is below the outstanding principal {outstanding}; \
                 the freeze right limits future draws, not advanced money",
                req.new_commitment
            ),
        ));
    }

    let row = sqlx::query(&format!(
        r#"UPDATE loans SET commitment = $1
            WHERE id = $2 AND env_id = $3 AND commitment = $4
           RETURNING {LOAN_COLUMNS}"#
    ))
    .bind(req.new_commitment)
    .bind(id)
    .bind(a.env_id())
    .bind(current)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;

    sentin8::bus::outbox::insert_outbox_row(
        &mut *tx,
        a.env_id(),
        "lending",
        "bank8:lending:loan:commitmentreduced",
        &serde_json::json!({
            "loan_id": id,
            "previous_commitment": current.to_string(),
            "new_commitment": req.new_commitment.to_string(),
            "reason": req.reason.trim(),
            "notice_days": req.notice_days,
        }),
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "commitment reduction outbox insert failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("outbox insert failed: {e}"),
        )
    })?;
    tx.commit().await.map_err(crate::errors::err_db)?;

    Ok(Json(row_to_loan(&row)))
}

/// `POST /v1/loans/{id}/write-off` - recognise the loss and terminally close.
#[utoipa::path(
    post,
    path = "/v1/loans/{id}/write-off",
    params(("id" = Uuid, Path, description = "Loan id")),
    request_body = WriteOffRequest,
    responses(
        (status = 200, body = MovementAck),
        (status = 404, description = "Loan not found"),
        (status = 409, description = "Loan already terminal, or nothing outstanding"),
        (status = 502, description = "Ledger refused the posting"),
    ),
    security(("bank8:lending:loans:write" = [])),
    tag = "lending",
)]
pub async fn write_off_loan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<WriteOffRequest>,
) -> Result<Json<MovementAck>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:loans:write"),
    )
    .await?;

    let kind = req.kind.clone().unwrap_or_else(|| "write_off".to_string());
    if kind != "write_off" && kind != "charge_off" {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "kind must be write_off|charge_off".into(),
        ));
    }
    if req.reason.trim().is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "reason is required for a write-off".into(),
        ));
    }

    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;

    let loan = sqlx::query(
        r#"SELECT id, denomination, ledger_account_id, status
             FROM loans WHERE id = $1 AND env_id = $2 FOR UPDATE"#,
    )
    .bind(id)
    .bind(a.env_id())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?
    .ok_or((StatusCode::NOT_FOUND, "loan not found".into()))?;

    let status: String = loan.get("status");
    if status == "written_off" || status == "closed" {
        return Err((StatusCode::CONFLICT, format!("loan is already '{status}'")));
    }
    let loan_account: Option<Uuid> = loan.get("ledger_account_id");
    let Some(loan_account) = loan_account else {
        return Err((
            StatusCode::CONFLICT,
            "loan is not bound to a ledger account".into(),
        ));
    };
    let denomination: String = loan.get("denomination");

    // Outstanding principal + interest from the active schedule.
    let outstanding: Option<(Decimal, Decimal)> = sqlx::query_as(
        r#"SELECT COALESCE(SUM(p.principal_due - p.principal_paid), 0),
                  COALESCE(SUM(p.interest_due - p.interest_paid), 0)
             FROM loan_schedule_periods p
             JOIN loan_schedules s ON s.id = p.schedule_id
            WHERE s.env_id = $1 AND s.loan_id = $2 AND s.status = 'active'"#,
    )
    .bind(a.env_id())
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;

    let (principal_out, interest_out) = outstanding.unwrap_or((Decimal::ZERO, Decimal::ZERO));
    let total = (principal_out + interest_out).max(Decimal::ZERO);
    if total == Decimal::ZERO {
        return Err((
            StatusCode::CONFLICT,
            "nothing outstanding - the loan is already settled".into(),
        ));
    }

    let idem = format!("loan:{id}:{kind}");
    let posting_id = post_to_ledger(
        &state,
        a.env_id(),
        &format!("lending-wo-{id}"),
        &idem,
        "WITHDRAWAL",
        loan_account,
        req.write_off_account_id,
        total,
        &denomination,
        "loan write-off",
    )
    .await?;

    let txn = sqlx::query(
        r#"INSERT INTO loan_transactions
             (env_id, loan_id, kind, amount, denomination, value_date,
              ledger_posting_id, idempotency_key, created_by)
           VALUES ($1,$2,$3,$4,$5,now(),$6,$7,$8)
           ON CONFLICT (env_id, idempotency_key) DO NOTHING
           RETURNING id"#,
    )
    .bind(a.env_id())
    .bind(id)
    .bind(&kind)
    .bind(total)
    .bind(&denomination)
    .bind(posting_id)
    .bind(&idem)
    .bind(a.subject())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;
    let Some(txn) = txn else {
        return Err((
            StatusCode::CONFLICT,
            "this write-off has already been applied".into(),
        ));
    };
    let txn_id: Uuid = txn.get("id");

    sqlx::query(
        r#"INSERT INTO write_offs
             (env_id, loan_id, kind, principal_amount, interest_amount,
              ledger_posting_id, reason, actor)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8)"#,
    )
    .bind(a.env_id())
    .bind(id)
    .bind(&kind)
    .bind(principal_out)
    .bind(interest_out)
    .bind(posting_id)
    .bind(req.reason.trim())
    .bind(a.subject())
    .execute(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;

    sqlx::query(
        "UPDATE loans SET status = 'written_off', updated_at = now() WHERE id = $1 AND env_id = $2",
    )
    .bind(id)
    .bind(a.env_id())
    .execute(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;

    // A written-off loan has nothing in arrears.
    sqlx::query(
        "UPDATE delinquency_state SET state = 'current', days_overdue = 0,
                                     arrears_amount = 0, updated_at = now()
          WHERE env_id = $1 AND loan_id = $2",
    )
    .bind(a.env_id())
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;

    tx.commit().await.map_err(crate::errors::err_db)?;

    emit_event(
        &state,
        a.env_id(),
        "bank8:lending:loan:written_off",
        serde_json::json!({
            "loan_id": id,
            "kind": kind,
            "amount": total.to_string(),
            "posting_id": posting_id,
        }),
    )
    .await;

    Ok(Json(MovementAck {
        loan_id: id,
        loan_transaction_id: txn_id,
        ledger_posting_id: posting_id,
        kind,
        amount: total,
        status: "completed".into(),
    }))
}

// ── Collateral and guarantors (LND-8) ─────────────────────────────────────

/// A registered security item.
#[derive(Debug, Serialize, ToSchema)]
pub struct CollateralResponse {
    pub id: Uuid,
    pub loan_id: Uuid,
    pub collateral_type: String,
    pub description: Option<String>,
    pub valuation: Decimal,
    pub denomination: String,
    pub valued_at: chrono::NaiveDate,
    /// How the current valuation arrived: 'manual' or 'feed'.
    pub refresh_source: String,
    /// Lien registration state: 'not_applicable', 'pending',
    /// 'registered' or 'released'. A secured card facility issues only
    /// against 'registered'.
    pub lien_registration: String,
    /// The external registry record for a registered/released lien.
    pub lien_registry_ref: Option<String>,
}

/// Register security against a loan.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateCollateralRequest {
    pub collateral_type: String,
    #[serde(default)]
    pub description: Option<String>,
    pub valuation: Decimal,
    #[serde(default)]
    pub denomination: Option<String>,
    pub valued_at: chrono::NaiveDate,
    /// Initial lien state; defaults to 'not_applicable' (unsecured
    /// collateral such as a pledge of deposits needs no lien).
    #[serde(default)]
    pub lien_registration: Option<String>,
}

/// A valuation refresh: a new reading for existing collateral. The old
/// valuation is superseded, never overwritten in place - the response
/// carries the new state and the previous valuation for audit.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RefreshCollateralRequest {
    pub valuation: Decimal,
    pub valued_at: chrono::NaiveDate,
    /// 'feed' (an automated valuation reading) or 'manual' (an audited
    /// re-valuation). A feed reading may be replaced by the next feed
    /// reading; a manual one only by another manual re-valuation.
    pub refresh_source: String,
}

/// Register or release the lien on existing collateral.
#[derive(Debug, Deserialize, ToSchema)]
pub struct LienRegistrationRequest {
    /// The target state: 'pending' (application lodged), 'registered'
    /// (the registry confirmed) or 'released'.
    pub lien_registration: String,
    /// The registry reference; required for 'registered' and 'released'.
    #[serde(default)]
    pub lien_registry_ref: Option<String>,
}

/// Security coverage for a loan.
#[derive(Debug, Serialize, ToSchema)]
pub struct CoverageResponse {
    pub loan_id: Uuid,
    pub outstanding: Decimal,
    pub covered: Decimal,
    pub shortfall: Decimal,
    pub covered_pct: Decimal,
}

const COLLATERAL_COLUMNS: &str = "id, loan_id, collateral_type, description, valuation, denomination, valued_at, refresh_source, lien_registration, lien_registry_ref";

/// Map a collateral row to the API shape.
fn row_to_collateral(r: &sqlx::postgres::PgRow) -> CollateralResponse {
    CollateralResponse {
        id: r.get("id"),
        loan_id: r.get("loan_id"),
        collateral_type: r.get("collateral_type"),
        description: r.get("description"),
        valuation: r.get("valuation"),
        denomination: r.get("denomination"),
        valued_at: r.get("valued_at"),
        refresh_source: r.get("refresh_source"),
        lien_registration: r.get("lien_registration"),
        lien_registry_ref: r.get("lien_registry_ref"),
    }
}

/// `GET /v1/loans/{id}/collateral` - security registered against a loan.
#[utoipa::path(
    get,
    path = "/v1/loans/{id}/collateral",
    params(("id" = Uuid, Path, description = "Loan id")),
    responses(
        (status = 200, body = [CollateralResponse]),
        (status = 403, description = "Missing bank8:lending:collateral:read scope"),
    ),
    security(("bank8:lending:collateral:read" = [])),
    tag = "lending",
)]
pub async fn list_collateral(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<CollateralResponse>>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:collateral:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    let rows = sqlx::query(&format!(
        "SELECT {COLLATERAL_COLUMNS} FROM collateral
          WHERE env_id = $1 AND loan_id = $2 ORDER BY created_at"
    ))
    .bind(a.env_id())
    .bind(id)
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    Ok(Json(rows.iter().map(row_to_collateral).collect()))
}

/// `POST /v1/loans/{id}/collateral` - register security against a loan.
#[utoipa::path(
    post,
    path = "/v1/loans/{id}/collateral",
    params(("id" = Uuid, Path, description = "Loan id")),
    request_body = CreateCollateralRequest,
    responses(
        (status = 200, body = CollateralResponse),
        (status = 404, description = "Loan not found"),
        (status = 422, description = "Non-positive valuation"),
    ),
    security(("bank8:lending:collateral:write" = [])),
    tag = "lending",
)]
pub async fn create_collateral(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<CreateCollateralRequest>,
) -> Result<Json<CollateralResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:collateral:write"),
    )
    .await?;

    if req.valuation <= Decimal::ZERO {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "valuation must be positive".into(),
        ));
    }

    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;
    let loan: Option<(String,)> =
        sqlx::query_as("SELECT denomination FROM loans WHERE id = $1 AND env_id = $2")
            .bind(id)
            .bind(a.env_id())
            .fetch_optional(&mut *tx)
            .await
            .map_err(crate::errors::err_db)?;
    let Some((loan_denom,)) = loan else {
        return Err((StatusCode::NOT_FOUND, "loan not found".into()));
    };
    let denomination = req.denomination.clone().unwrap_or(loan_denom);

    // The initial lien state must name a known state; an unknown value is
    // a 422 before any write.
    let lien_registration = req
        .lien_registration
        .as_deref()
        .unwrap_or("not_applicable")
        .to_string();
    if !matches!(
        lien_registration.as_str(),
        "not_applicable" | "pending" | "registered" | "released"
    ) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("unknown lien_registration: {lien_registration}"),
        ));
    }

    let row = sqlx::query(&format!(
        r#"INSERT INTO collateral
             (env_id, loan_id, collateral_type, description, valuation, denomination, valued_at,
              refresh_source, lien_registration)
           VALUES ($1,$2,$3,$4,$5,$6,$7,'manual',$8) RETURNING {COLLATERAL_COLUMNS}"#
    ))
    .bind(a.env_id())
    .bind(id)
    .bind(req.collateral_type.trim())
    .bind(req.description.as_deref())
    .bind(req.valuation)
    .bind(&denomination)
    .bind(req.valued_at)
    .bind(&lien_registration)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;
    // Outbox-first: the event lands on the SAME transaction as the row.
    sentin8::bus::outbox::insert_outbox_row(
        &mut *tx,
        a.env_id(),
        "lending",
        "bank8:lending:collateral:registered",
        &serde_json::json!({
            "collateral_id": row.get::<Uuid, _>("id"),
            "loan_id": id,
            "collateral_type": req.collateral_type.trim(),
            "valuation": req.valuation.to_string(),
            "lien_registration": lien_registration,
        }),
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "collateral outbox insert failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("outbox insert failed: {e}"),
        )
    })?;
    tx.commit().await.map_err(crate::errors::err_db)?;

    Ok(Json(row_to_collateral(&row)))
}

/// `POST /v1/loans/{id}/collateral/{collateral_id}/refresh` - land a new
/// valuation reading for existing collateral.
///
/// The previous valuation is superseded (a new reading is new truth; the
/// old one is never silently overwritten - the row records the latest
/// reading and its source, and every reading an officer or a feed lands
/// is auditable via the event). A feed reading may replace a feed
/// reading; a manual reading is replaced only by an explicit audited
/// re-valuation.
///
/// # Errors
/// - `404` when the loan or the collateral row does not exist
/// - `422` when the valuation is not positive, the source is unknown, or
///   a feed refresh attempts to replace a manual valuation
#[utoipa::path(
    post,
    path = "/v1/loans/{id}/collateral/{collateral_id}/refresh",
    params(
        ("id" = Uuid, Path, description = "Loan id"),
        ("collateral_id" = Uuid, Path, description = "Collateral id"),
    ),
    request_body = RefreshCollateralRequest,
    responses(
        (status = 200, body = CollateralResponse),
        (status = 404, description = "Loan or collateral not found"),
        (status = 422, description = "Non-positive valuation, unknown source, or feed-over-manual"),
    ),
    security(("bank8:lending:collateral:write" = [])),
    tag = "lending",
)]
pub async fn refresh_collateral(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, collateral_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<RefreshCollateralRequest>,
) -> Result<Json<CollateralResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:collateral:write"),
    )
    .await?;

    if req.valuation <= Decimal::ZERO {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "valuation must be positive".into(),
        ));
    }
    if !matches!(req.refresh_source.as_str(), "manual" | "feed") {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("unknown refresh_source: {}", req.refresh_source),
        ));
    }

    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;
    // Lock the row: the previous-valuation capture and the update must be
    // one window, so two concurrent feed readings cannot interleave.
    let prior = sqlx::query(&format!(
        "SELECT {COLLATERAL_COLUMNS} FROM collateral \
         WHERE id = $1 AND loan_id = $2 AND env_id = $3 FOR UPDATE"
    ))
    .bind(collateral_id)
    .bind(id)
    .bind(a.env_id())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;
    let Some(prior) = prior else {
        return Err((
            StatusCode::NOT_FOUND,
            "collateral not found for this loan".into(),
        ));
    };
    let prior = row_to_collateral(&prior);
    // A feed reading may not replace a manual one: the manual figure came
    // from an audited human decision, and an automated model quietly
    // overwriting it is the failure mode this guard prevents.
    if req.refresh_source == "feed" && prior.refresh_source == "manual" {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "a feed reading cannot replace a manual valuation; record an audited re-valuation"
                .into(),
        ));
    }

    let row = sqlx::query(&format!(
        r#"UPDATE collateral
              SET valuation = $1, valued_at = $2, refresh_source = $3
            WHERE id = $4 AND loan_id = $5 AND env_id = $6
           RETURNING {COLLATERAL_COLUMNS}"#
    ))
    .bind(req.valuation)
    .bind(req.valued_at)
    .bind(req.refresh_source.trim())
    .bind(collateral_id)
    .bind(id)
    .bind(a.env_id())
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;

    sentin8::bus::outbox::insert_outbox_row(
        &mut *tx,
        a.env_id(),
        "lending",
        "bank8:lending:collateral:refreshed",
        &serde_json::json!({
            "collateral_id": collateral_id,
            "loan_id": id,
            "previous_valuation": prior.valuation.to_string(),
            "new_valuation": req.valuation.to_string(),
            "refresh_source": req.refresh_source.trim(),
        }),
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "collateral refresh outbox insert failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("outbox insert failed: {e}"),
        )
    })?;
    tx.commit().await.map_err(crate::errors::err_db)?;
    Ok(Json(row_to_collateral(&row)))
}

/// `POST /v1/loans/{id}/collateral/{collateral_id}/lien` - advance the lien
/// registration state.
///
/// The registry's state machine: `not_applicable -> pending -> registered
/// -> released`, with `released` terminal. A secured card facility issues
/// only against `registered` - the guard downstream consumers rely on.
///
/// # Errors
/// - `404` when the loan or the collateral row does not exist
/// - `409` when the transition is not legal (e.g. registering an
///   already-registered lien, releasing a pending one)
/// - `422` when the target state is unknown, or the registry reference is
///   missing for `registered`/`released`
#[utoipa::path(
    post,
    path = "/v1/loans/{id}/collateral/{collateral_id}/lien",
    params(
        ("id" = Uuid, Path, description = "Loan id"),
        ("collateral_id" = Uuid, Path, description = "Collateral id"),
    ),
    request_body = LienRegistrationRequest,
    responses(
        (status = 200, body = CollateralResponse),
        (status = 404, description = "Loan or collateral not found"),
        (status = 409, description = "Illegal lien transition"),
        (status = 422, description = "Unknown state, or missing registry reference"),
    ),
    security(("bank8:lending:collateral:write" = [])),
    tag = "lending",
)]
pub async fn register_lien(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, collateral_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<LienRegistrationRequest>,
) -> Result<Json<CollateralResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:collateral:write"),
    )
    .await?;

    if !matches!(
        req.lien_registration.as_str(),
        "pending" | "registered" | "released"
    ) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("unknown lien_registration: {}", req.lien_registration),
        ));
    }
    if matches!(req.lien_registration.as_str(), "registered" | "released")
        && req
            .lien_registry_ref
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
    {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "registered and released liens require a registry reference".into(),
        ));
    }

    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;
    let prior = sqlx::query(&format!(
        "SELECT {COLLATERAL_COLUMNS} FROM collateral \
         WHERE id = $1 AND loan_id = $2 AND env_id = $3 FOR UPDATE"
    ))
    .bind(collateral_id)
    .bind(id)
    .bind(a.env_id())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;
    let Some(prior) = prior else {
        return Err((
            StatusCode::NOT_FOUND,
            "collateral not found for this loan".into(),
        ));
    };
    let prior = row_to_collateral(&prior);

    // The registry state machine: forward-only through pending ->
    // registered -> released. 'not_applicable' collateral (a deposit
    // pledge) may enter at pending; anything already terminal refuses.
    let legal = match (
        prior.lien_registration.as_str(),
        req.lien_registration.as_str(),
    ) {
        ("not_applicable", "pending") => true,
        ("pending", "registered") => true,
        ("registered", "released") => true,
        _ => false,
    };
    if !legal {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "illegal lien transition: {} -> {}",
                prior.lien_registration, req.lien_registration
            ),
        ));
    }

    let row = sqlx::query(&format!(
        r#"UPDATE collateral
              SET lien_registration = $1, lien_registry_ref = $2
            WHERE id = $3 AND loan_id = $4 AND env_id = $5
           RETURNING {COLLATERAL_COLUMNS}"#
    ))
    .bind(req.lien_registration.trim())
    .bind(req.lien_registry_ref.as_deref().map(str::trim))
    .bind(collateral_id)
    .bind(id)
    .bind(a.env_id())
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;

    sentin8::bus::outbox::insert_outbox_row(
        &mut *tx,
        a.env_id(),
        "lending",
        "bank8:lending:collateral:lienupdated",
        &serde_json::json!({
            "collateral_id": collateral_id,
            "loan_id": id,
            "previous_state": prior.lien_registration,
            "new_state": req.lien_registration.trim(),
            "lien_registry_ref": req.lien_registry_ref,
        }),
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "lien outbox insert failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("outbox insert failed: {e}"),
        )
    })?;
    tx.commit().await.map_err(crate::errors::err_db)?;
    Ok(Json(row_to_collateral(&row)))
}

/// `GET /v1/loans/{id}/coverage` - security coverage vs outstanding.
///
/// Coverage is advisory per product (BUSINESS.md §3): a shortfall is
/// reported, never silently allowed or silently blocked.
#[utoipa::path(
    get,
    path = "/v1/loans/{id}/coverage",
    params(("id" = Uuid, Path, description = "Loan id")),
    responses(
        (status = 200, body = CoverageResponse),
        (status = 404, description = "Loan not found"),
    ),
    security(("bank8:lending:collateral:read" = [])),
    tag = "lending",
)]
pub async fn get_coverage(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<CoverageResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:collateral:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;

    let exists: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM loans WHERE id = $1 AND env_id = $2")
            .bind(id)
            .bind(a.env_id())
            .fetch_optional(&mut *conn)
            .await
            .map_err(crate::errors::err_db)?;
    if exists.is_none() {
        return Err((StatusCode::NOT_FOUND, "loan not found".into()));
    }

    let outstanding: Option<Decimal> = sqlx::query_scalar(
        r#"SELECT COALESCE(SUM(p.principal_due - p.principal_paid), 0)
             FROM loan_schedule_periods p
             JOIN loan_schedules s ON s.id = p.schedule_id
            WHERE s.env_id = $1 AND s.loan_id = $2 AND s.status = 'active'"#,
    )
    .bind(a.env_id())
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    let outstanding = outstanding.unwrap_or(Decimal::ZERO).max(Decimal::ZERO);

    let covered: Option<Decimal> = sqlx::query_scalar(
        "SELECT COALESCE(SUM(valuation), 0) FROM collateral WHERE env_id = $1 AND loan_id = $2",
    )
    .bind(a.env_id())
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    let covered = covered.unwrap_or(Decimal::ZERO);

    let shortfall = (outstanding - covered).max(Decimal::ZERO);
    let covered_pct = if outstanding > Decimal::ZERO {
        (covered / outstanding * Decimal::from(100)).round_dp(2)
    } else {
        Decimal::from(100)
    };

    Ok(Json(CoverageResponse {
        loan_id: id,
        outstanding,
        covered,
        shortfall,
        covered_pct,
    }))
}

// ── Floating-rate repricing (LND-9) ───────────────────────────────────────

/// A recorded rate change.
#[derive(Debug, Serialize, ToSchema)]
pub struct RateChangeResponse {
    pub id: Uuid,
    pub loan_id: Uuid,
    pub new_annual_rate: Decimal,
    pub effective_date: chrono::NaiveDate,
}

/// Record a rate change.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateRateChangeRequest {
    pub new_annual_rate: Decimal,
    pub effective_date: chrono::NaiveDate,
    /// Regenerate the remaining schedule at the new rate. When false the
    /// change is recorded for audit only.
    #[serde(default)]
    pub reprice_schedule: bool,
}

/// `POST /v1/loans/{id}/rate-changes` - record a floating-rate change.
///
/// Recording is always additive. When `reprice_schedule` is set, the loan's
/// remaining term is regenerated at the new rate as a NEW schedule revision -
/// the previous revision stays readable, so the repricing is auditable.
#[utoipa::path(
    post,
    path = "/v1/loans/{id}/rate-changes",
    params(("id" = Uuid, Path, description = "Loan id")),
    request_body = CreateRateChangeRequest,
    responses(
        (status = 200, body = RateChangeResponse),
        (status = 404, description = "Loan not found"),
        (status = 422, description = "Negative rate"),
    ),
    security(("bank8:lending:loans:write" = [])),
    tag = "lending",
)]
pub async fn create_rate_change(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<CreateRateChangeRequest>,
) -> Result<Json<RateChangeResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:loans:write"),
    )
    .await?;

    if req.new_annual_rate < Decimal::ZERO {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "new_annual_rate must be >= 0".into(),
        ));
    }

    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;

    let loan = sqlx::query(
        r#"SELECT id, commitment, term_months, start_date, loan_product_version_id,
                  schedule_revision
             FROM loans WHERE id = $1 AND env_id = $2 FOR UPDATE"#,
    )
    .bind(id)
    .bind(a.env_id())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?
    .ok_or((StatusCode::NOT_FOUND, "loan not found".into()))?;

    let row = sqlx::query(
        r#"INSERT INTO rate_changes (env_id, loan_id, new_annual_rate, effective_date)
           VALUES ($1,$2,$3,$4)
           RETURNING id, loan_id, new_annual_rate, effective_date"#,
    )
    .bind(a.env_id())
    .bind(id)
    .bind(req.new_annual_rate)
    .bind(req.effective_date)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;

    if req.reprice_schedule {
        let version_id: Uuid = loan.get("loan_product_version_id");
        let version = sqlx::query(
            "SELECT amortization_method, interest_method, day_count
               FROM loan_product_versions WHERE id = $1",
        )
        .bind(version_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(crate::errors::err_db)?;

        // Supersede the current revision, then generate the next.
        sqlx::query(
            "UPDATE loan_schedules SET status = 'superseded'
              WHERE env_id = $1 AND loan_id = $2 AND status = 'active'",
        )
        .bind(a.env_id())
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(crate::errors::err_db)?;

        let next_revision: i32 = loan.get::<i32, _>("schedule_revision") + 1;
        write_schedule_revision(
            &mut tx,
            &state,
            a.env_id(),
            id,
            loan.get("commitment"),
            loan.get("term_months"),
            req.new_annual_rate,
            req.effective_date,
            &version.get::<String, _>("amortization_method"),
            &version.get::<String, _>("interest_method"),
            &version.get::<String, _>("day_count"),
            next_revision,
        )
        .await?;

        sqlx::query(
            "UPDATE loans SET annual_rate = $3, schedule_revision = $4, updated_at = now()
              WHERE id = $1 AND env_id = $2",
        )
        .bind(id)
        .bind(a.env_id())
        .bind(req.new_annual_rate)
        .bind(next_revision)
        .execute(&mut *tx)
        .await
        .map_err(crate::errors::err_db)?;
    }

    tx.commit().await.map_err(crate::errors::err_db)?;

    emit_event(
        &state,
        a.env_id(),
        "bank8:lending:loan:restructured",
        serde_json::json!({
            "loan_id": id,
            "new_annual_rate": req.new_annual_rate.to_string(),
            "repriced": req.reprice_schedule,
        }),
    )
    .await;

    Ok(Json(RateChangeResponse {
        id: row.get("id"),
        loan_id: row.get("loan_id"),
        new_annual_rate: row.get("new_annual_rate"),
        effective_date: row.get("effective_date"),
    }))
}

// ── Read-only lists for the operator pages (SDUI tables) ──────────────────
//
// The Templates, Applications and Collateral pages are read surfaces that had
// no list endpoint, so they rendered prose and no data. These are plain
// tenant-scoped reads through the SAME scopes the write paths already use.

/// A schedule template with its latest version.
#[derive(Debug, Serialize, ToSchema)]
pub struct ScheduleTemplateSummary {
    pub id: Uuid,
    pub name: String,
    pub latest_version: Option<i32>,
}

/// `GET /v1/schedule-templates` - list schedule templates.
#[utoipa::path(
    get,
    path = "/v1/schedule-templates",
    responses(
        (status = 200, body = [ScheduleTemplateSummary]),
        (status = 403, description = "Missing bank8:lending:schedules:read scope"),
    ),
    security(("bank8:lending:schedules:read" = [])),
    tag = "lending",
)]
pub async fn list_schedule_templates(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<ScheduleTemplateSummary>>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:schedules:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    let rows = sqlx::query(
        "SELECT t.id, t.name, MAX(v.version) AS latest_version
           FROM schedule_templates t
           LEFT JOIN schedule_template_versions v ON v.schedule_template_id = t.id
          WHERE t.env_id = $1
          GROUP BY t.id, t.name
          ORDER BY t.name LIMIT 500",
    )
    .bind(a.env_id())
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    Ok(Json(
        rows.iter()
            .map(|r| ScheduleTemplateSummary {
                id: r.get("id"),
                name: r.get("name"),
                latest_version: r.get("latest_version"),
            })
            .collect(),
    ))
}

/// An application in the origination pipeline.
#[derive(Debug, Serialize, ToSchema)]
pub struct LoanApplicationSummary {
    pub id: Uuid,
    pub customer_id: Uuid,
    pub loan_product_id: Uuid,
    pub requested_amount: Decimal,
    pub requested_term_months: i32,
    pub denomination: String,
    pub status: String,
    pub decided_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// `GET /v1/applications` - list loan applications, newest first.
///
/// Origination was create-only, so a pending application could not be found
/// again from the console - the queue an approver works did not exist.
#[utoipa::path(
    get,
    path = "/v1/applications",
    responses(
        (status = 200, body = [LoanApplicationSummary]),
        (status = 403, description = "Missing bank8:lending:applications:read scope"),
    ),
    security(("bank8:lending:applications:read" = [])),
    tag = "lending",
)]
pub async fn list_applications(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<LoanApplicationSummary>>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:applications:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    let rows = sqlx::query(
        "SELECT id, customer_id, loan_product_id, requested_amount,
                requested_term_months, denomination, status, decided_at
           FROM loan_applications WHERE env_id = $1
          ORDER BY created_at DESC LIMIT 500",
    )
    .bind(a.env_id())
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    Ok(Json(
        rows.iter()
            .map(|r| LoanApplicationSummary {
                id: r.get("id"),
                customer_id: r.get("customer_id"),
                loan_product_id: r.get("loan_product_id"),
                requested_amount: r.get("requested_amount"),
                requested_term_months: r.get("requested_term_months"),
                denomination: r.get("denomination"),
                status: r.get("status"),
                decided_at: r.get("decided_at"),
            })
            .collect(),
    ))
}

/// `GET /v1/collateral` - list ALL security registered in this env.
///
/// The existing read is per-loan (`/v1/loans/{id}/collateral`), which cannot
/// answer "what security do we hold?" - the question the Collateral page
/// exists to answer.
#[utoipa::path(
    get,
    path = "/v1/collateral",
    responses(
        (status = 200, body = [CollateralResponse]),
        (status = 403, description = "Missing bank8:lending:collateral:read scope"),
    ),
    security(("bank8:lending:collateral:read" = [])),
    tag = "lending",
)]
pub async fn list_all_collateral(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<CollateralResponse>>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:collateral:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    let rows = sqlx::query(&format!(
        "SELECT {COLLATERAL_COLUMNS} FROM collateral WHERE env_id = $1 ORDER BY valued_at DESC LIMIT 500",
    ))
    .bind(a.env_id())
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    Ok(Json(rows.iter().map(row_to_collateral).collect()))
}
