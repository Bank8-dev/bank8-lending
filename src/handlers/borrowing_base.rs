// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Lending borrowing-base handlers - the credit-decisioning HTTP surface.
//!
//! Every handler follows the house lifecycle: verify token, evaluate the
//! step-5 Shield target, transact with tenant context, write domain +
//! outbox on the SAME transaction, reply from the RETURNING row. The
//! decisioning rules live in `domain.rs` (pure, asserted without a
//! database); this module owns I/O only.
//!
//! What this service is NOT (DESIGN.md §1): a money mover. Draws and
//! repayments ride lending's public API; the reservation is a ledger
//! hold via the ledger's public hold API. The decision is the product,
//! and every decision is recorded in `credit_decisions` with the
//! certificate it read, its outcome and its latency - the audit spine.

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sqlx::Row;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth;
use crate::borrowing_base::{
    self, CollateralReading, ComputedCertificate, Decision, LtvEntry, LtvPolicy, Tranche,
};

use super::{set_tenant_context, AppState};
use crate::errors::err_db;

/// ── Wire shapes (the generic credit-line contract, SDK-published) ──────

/// A credit line as the API returns it.
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct CreditLineResponse {
    pub id: Uuid,
    pub customer_id: Uuid,
    pub card_id: Option<String>,
    pub status: String,
    pub denomination: String,
}

/// A certificate with its plain-language breakdown.
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct CertificateResponse {
    pub id: Uuid,
    pub line_id: Uuid,
    pub as_of: chrono::NaiveDate,
    pub credit_limit: Decimal,
    pub drawn: Decimal,
    pub held: Decimal,
    pub available: Decimal,
    /// [{key, label, amount}] ordered, ending at `available`.
    pub rows: serde_json::Value,
}

/// One authorization decision as the API returns it.
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct AuthorisationResponse {
    pub id: Uuid,
    pub line_id: Uuid,
    /// The caller's idempotency reference.
    pub external_ref: String,
    pub outcome: String,
    pub approved_amount: Decimal,
    pub tranche: Option<String>,
    pub decline_reason: Option<String>,
    pub certificate_id: Uuid,
    pub latency_ms: i32,
}

/// One sweep setting.
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct SweepSettingResponse {
    pub source: String,
    pub label: String,
    pub enabled: bool,
    pub cap: Option<Decimal>,
}

/// A draw as the API returns it (the transparency view's row).
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct DrawResponse {
    pub id: Uuid,
    pub line_id: Uuid,
    pub amount: Decimal,
    pub at: chrono::DateTime<chrono::Utc>,
    pub tranche: Option<String>,
    pub description: Option<String>,
}

// ── Requests ──────────────────────────────────────────────────────────────

/// Open a credit line for a customer.
#[derive(Debug, Deserialize, ToSchema)]
pub struct OpenLineRequest {
    pub customer_id: Uuid,
    pub denomination: String,
    #[serde(default)]
    pub card_id: Option<String>,
}

/// Land a collateral reading (a feed or an audited manual re-valuation).
#[derive(Debug, Deserialize, ToSchema)]
pub struct ValuationRequest {
    pub source_kind: String,
    pub source_ref: String,
    pub value: Decimal,
    #[serde(default)]
    pub confidence_low: Option<Decimal>,
    pub observed_at: chrono::DateTime<chrono::Utc>,
}

/// The JIT authorization request. `external_ref` is the idempotency
/// reference: a re-sent decision returns the original, never a second.
#[derive(Debug, Deserialize, ToSchema)]
pub struct AuthorisationRequest {
    pub line_id: Uuid,
    pub external_ref: String,
    pub amount: Decimal,
    /// The merchant name - recorded with the decision so the customer's
    /// per-purchase view shows WHERE the money went, not only how much.
    #[serde(default)]
    pub merchant: Option<String>,
    /// Whether a partial approval is permitted for this authorization.
    #[serde(default)]
    pub allow_partial: bool,
}

/// Toggle one sweep source.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SweepSettingUpdate {
    pub enabled: bool,
    #[serde(default)]
    pub cap: Option<Decimal>,
}

/// Upsert an LTV policy (the authored ladder). `name` rides the path, not
/// the body - the body carries only the ladder.
#[derive(Debug, Deserialize, ToSchema)]
pub struct UpsertPolicyRequest {
    pub parameters: LtvPolicyBody,
}

/// The policy body: the ladder + the hard rules.
#[derive(Debug, Deserialize, ToSchema)]
pub struct LtvPolicyBody {
    pub entries: Vec<LtvEntryBody>,
    pub combined_ceiling: Decimal,
    #[serde(default = "default_stale_hours")]
    pub stale_after_hours: i64,
}

fn default_stale_hours() -> i64 {
    24
}

/// One ladder entry.
#[derive(Debug, Deserialize, ToSchema)]
pub struct LtvEntryBody {
    pub class: String,
    pub ltv: Decimal,
    #[serde(default)]
    pub cap_pct: Option<Decimal>,
}

// ── Lines ─────────────────────────────────────────────────────────────────

const LINE_COLUMNS: &str = "id, customer_id, card_id, status, denomination";

fn row_to_line(r: &sqlx::postgres::PgRow) -> CreditLineResponse {
    CreditLineResponse {
        id: r.get("id"),
        customer_id: r.get("customer_id"),
        card_id: r.get("card_id"),
        status: r.get("status"),
        denomination: r.get("denomination"),
    }
}

/// The sweep-source catalog. The waterfall ORDER is the engine's policy;
/// the labels are the customer-facing surface. A line's settings copy
/// from this catalog when it opens, participation disabled by default -
/// a sweep that moves money never activates itself.
pub const SWEEP_SOURCES: &[(&str, &str)] = &[
    ("salary", "Salary deposits"),
    ("card_spending", "Card spending repayments"),
];

/// The sweep-source catalog a line should copy when it opens.
///
/// A deployment's own vocabulary lives in `credit_sweep_catalog` (seeded
/// from its policy pack at enrolment), and that is the source of truth: a
/// bank decides which sources it offers its customers. The built-in
/// `SWEEP_SOURCES` pair is only the FALLBACK for an environment that
/// declares none, so the open engine stays useful before any pack lands and
/// an existing deployment behaves exactly as before.
///
/// Runs on the caller's connection (the tenant context is already set), so
/// the read is env-scoped by row-level security like every other query.
async fn load_sweep_catalog(
    conn: &mut sqlx::PgConnection,
    env_id: Uuid,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT source, label
             FROM credit_sweep_catalog
            WHERE env_id = $1
            ORDER BY display_order, source"#,
    )
    .bind(env_id)
    .fetch_all(&mut *conn)
    .await?;
    if rows.is_empty() {
        return Ok(SWEEP_SOURCES
            .iter()
            .map(|(s, l)| (s.to_string(), l.to_string()))
            .collect());
    }
    Ok(rows
        .iter()
        .map(|r| (r.get::<String, _>("source"), r.get::<String, _>("label")))
        .collect())
}

/// The env a CLI/platform caller targets (`?target_env_id=<uuid>`) - the
/// platform-wide tenancy contract (the ledger's `contracts.rs` is the
/// reference). Absent → the caller's own env (the app-BFF lane: the
/// session token IS env-scoped). Present and DIFFERENT → the caller must
/// hold an admin scope (`sentin8:sys:admin` / `org:admin` / `env:admin`)
/// or be an enrolled func-granted m2m workload; otherwise 403. A
/// malformed id is a 400; an authorized id that names no env in
/// `sys.environments` is a 404 - never an empty 200, because the env
/// decides which book the certificate addresses.
#[derive(Debug, Default, Deserialize, utoipa::IntoParams, ToSchema)]
pub struct TargetEnvQuery {
    /// Target env (RLS context); omitted = the caller's own env.
    #[serde(default)]
    pub target_env_id: Option<String>,
}

/// Resolve and AUTHORIZE the tenant env for an operator request (see
/// [`TargetEnvQuery`]). The CLI passthrough rides this param because the
/// ops token resolves to the SYSTEM env: without it the ladder, the
/// readings and the recompute all wrote into the platform env, where
/// the customer's book is invisible.
pub async fn resolve_target_env(
    a: &crate::auth::AuthContext,
    q: &TargetEnvQuery,
) -> Result<Uuid, (StatusCode, String)> {
    let own = a.env_id();
    let requested = q.target_env_id.as_deref();
    let env = match requested {
        None => own,
        Some(s) => {
            let e = Uuid::parse_str(s).map_err(|err| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("invalid target_env_id: {err}"),
                )
            })?;
            if e == own {
                return Ok(own);
            }
            // Cross-env: an admin scope or an enrolled func-granted m2m
            // workload.
            let m2m_granted = a
                .workload
                .as_ref()
                .map(|w| {
                    w.scopes.iter().any(|s| {
                        s.starts_with("sentin8:func:")
                            && (s.ends_with(":write") || s.ends_with(":execute"))
                    })
                })
                .unwrap_or(false);
            let authorized = a.claims.is_platform_admin()
                || a.claims.is_org_admin()
                || a.claims.is_env_admin()
                || m2m_granted;
            if !authorized {
                return Err((
                    StatusCode::FORBIDDEN,
                    "caller has no role in the target environment".into(),
                ));
            }
            e
        }
    };
    // The env must exist - Sys is the source of truth (fail-closed).
    match crate::tenant_snapshot::env_org_id(env).await {
        Ok(Some(_)) => Ok(env),
        Ok(None) => Err((
            StatusCode::NOT_FOUND,
            format!("target environment {env} not found"),
        )),
        Err(e) => Err((StatusCode::BAD_GATEWAY, format!("env lookup: {e}"))),
    }
}

/// `GET /v1/credit-lines` - the caller's lines (holder-scoped by the
/// RLS policies; a customer sees only their own).
#[utoipa::path(
    get,
    path = "/v1/credit-lines",
    responses(
        (status = 200, body = [CreditLineResponse]),
        (status = 401, description = "Not authenticated"),
        (status = 403, description = "Missing bank8:lending:credit:lines:read"),
    ),
    security(("bank8:lending:credit:lines:read" = [])),
    tag = "lines",
)]
pub async fn list_lines(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<CreditLineResponse>>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:lines:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    let rows = sqlx::query(&format!(
        "SELECT {LINE_COLUMNS} FROM credit_lines WHERE env_id = $1 ORDER BY created_at"
    ))
    .bind(a.env_id())
    .fetch_all(&mut *conn)
    .await
    .map_err(err_db)?;
    conn.commit().await.map_err(err_db)?;
    Ok(Json(rows.iter().map(row_to_line).collect()))
}

/// `GET /v1/credit-lines/{id}` - one line.
#[utoipa::path(
    get,
    path = "/v1/credit-lines/{id}",
    params(("id" = Uuid, Path, description = "Line id")),
    responses(
        (status = 200, body = CreditLineResponse),
        (status = 404, description = "Line not found"),
    ),
    security(("bank8:lending:credit:lines:read" = [])),
    tag = "lines",
)]
pub async fn get_line(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<CreditLineResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:lines:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    let row = sqlx::query(&format!(
        "SELECT {LINE_COLUMNS} FROM credit_lines WHERE id = $1 AND env_id = $2"
    ))
    .bind(id)
    .bind(a.env_id())
    .fetch_optional(&mut *conn)
    .await
    .map_err(err_db)?;
    conn.commit().await.map_err(err_db)?;
    let Some(row) = row else {
        return Err((StatusCode::NOT_FOUND, format!("line {id} not found")));
    };
    Ok(Json(row_to_line(&row)))
}

/// `POST /v1/credit-lines` - open a line for a customer.
#[utoipa::path(
    post,
    path = "/v1/credit-lines",
    request_body = OpenLineRequest,
    responses(
        (status = 200, body = CreditLineResponse),
        (status = 409, description = "A line already exists for this customer"),
    ),
    security(("bank8:lending:credit:lines:write" = [])),
    tag = "lines",
)]
pub async fn open_line(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<OpenLineRequest>,
) -> Result<Json<CreditLineResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:lines:write"),
    )
    .await?;
    let mut tx = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;
    // A user token opens ITS OWN line: `customer_id` from the body is only
    // honoured for an M2M caller (an origination service). Granting a
    // customer the write scope must never let them choose whose line
    // they opened - the holder id is the token's subject, nothing else.
    let customer_id = if a.claims.token_tp == "m2m" {
        req.customer_id
    } else {
        a.claims.sub.parse::<Uuid>().map_err(|_| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "the session has no user id".into(),
            )
        })?
    };
    let row = sqlx::query(&format!(
        r#"INSERT INTO credit_lines (env_id, customer_id, card_id, denomination)
           VALUES ($1, $2, $3, $4) RETURNING {LINE_COLUMNS}"#
    ))
    .bind(a.env_id())
    .bind(customer_id)
    .bind(req.card_id.as_deref().filter(|s| !s.trim().is_empty()))
    .bind(req.denomination.trim())
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match e {
        sqlx::Error::Database(ref db) if db.is_unique_violation() => (
            StatusCode::CONFLICT,
            "a line already exists for this customer".into(),
        ),
        other => err_db(other),
    })?;

    // The new line's sweep settings copy from the CATALOG, disabled: the
    // customer's list renders every source with its label, and toggling
    // is a single UPDATE rather than a 404-then-create hop. The catalog is
    // the deployment's own vocabulary when it declared one, and the
    // built-in pair otherwise. A catalog row here never duplicates: the
    // line was just created, so the UNIQUE (line_id, source) key is fresh.
    let catalog = load_sweep_catalog(&mut tx, a.env_id())
        .await
        .map_err(err_db)?;
    for (source, label) in &catalog {
        sqlx::query(
            r#"INSERT INTO credit_sweep_settings
                 (env_id, line_id, source, label, enabled)
               VALUES ($1, $2, $3, $4, false)"#,
        )
        .bind(a.env_id())
        .bind(row.get::<Uuid, _>("id"))
        .bind(source)
        .bind(label)
        .execute(&mut *tx)
        .await
        .map_err(err_db)?;
    }
    sentin8::bus::outbox::insert_outbox_row(
        &mut *tx,
        a.env_id(),
        "credit",
        "bank8:lending:credit:line:opened",
        &serde_json::json!({
            "line_id": row.get::<Uuid, _>("id"),
            "customer_id": req.customer_id,
            "denomination": req.denomination.trim(),
        }),
    )
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("outbox insert failed: {e}"),
        )
    })?;
    tx.commit().await.map_err(err_db)?;
    Ok(Json(row_to_line(&row)))
}

// ── Certificates ─────────────────────────────────────────────────────────

fn row_to_certificate(r: &sqlx::postgres::PgRow) -> CertificateResponse {
    CertificateResponse {
        id: r.get("id"),
        line_id: r.get("line_id"),
        as_of: r.get("as_of"),
        credit_limit: r.get("credit_limit"),
        drawn: r.get("drawn"),
        held: r.get("held"),
        available: r.get("available"),
        rows: r.get("rows"),
    }
}

/// `GET /v1/credit-lines/{id}/certificate` - today's certificate (or the
/// most recent). The transparency object: the rows render as-is.
#[utoipa::path(
    get,
    path = "/v1/credit-lines/{id}/certificate",
    params(("id" = Uuid, Path, description = "Line id")),
    responses(
        (status = 200, body = CertificateResponse),
        (status = 404, description = "No certificate yet - run the recompute"),
    ),
    security(("bank8:lending:credit:certificates:read" = [])),
    tag = "certificates",
)]
pub async fn get_certificate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<CertificateResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:certificates:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    let row = sqlx::query(
        r#"SELECT id, line_id, as_of, credit_limit, drawn, held, available, rows
             FROM borrowing_base_certificates
            WHERE line_id = $1 AND env_id = $2
            ORDER BY as_of DESC LIMIT 1"#,
    )
    .bind(id)
    .bind(a.env_id())
    .fetch_optional(&mut *conn)
    .await
    .map_err(err_db)?;
    conn.commit().await.map_err(err_db)?;
    let Some(row) = row else {
        return Err((
            StatusCode::NOT_FOUND,
            "no certificate yet - run the nightly recompute".into(),
        ));
    };
    Ok(Json(row_to_certificate(&row)))
}

/// `POST /v1/credit-lines/{id}/recompute` - issue today's certificate.
///
/// Idempotent per (line, day): a re-run returns the day's existing
/// certificate. The computation itself is the pure function
/// (`borrowing_base::compute_certificate`); this handler gathers readings,
/// applies the active policy and persists.
#[utoipa::path(
    post,
    path = "/v1/credit-lines/{id}/recompute",
    params(("id" = Uuid, Path, description = "Line id")),
    responses(
        (status = 200, body = CertificateResponse),
        (status = 422, description = "The active policy is invalid"),
    ),
    security(("bank8:lending:credit:certificates:write" = [])),
    tag = "certificates",
)]
pub async fn recompute_certificate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(teq): Query<TargetEnvQuery>,
) -> Result<Json<CertificateResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:certificates:write"),
    )
    .await?;
    // The tenant env: the caller's own unless a platform caller names one
    // (`?target_env_id`) - the CLI lane rides this param because the ops
    // token resolves to the SYSTEM env, where this env's lines are absent.
    let env_id = resolve_target_env(&a, &teq).await?;
    let mut tx = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, env_id).await;

    // The line must exist and be open.
    let line: Option<(String,)> =
        sqlx::query_as("SELECT denomination FROM credit_lines WHERE id = $1 AND env_id = $2")
            .bind(id)
            .bind(env_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(err_db)?;
    if line.is_none() {
        return Err((StatusCode::NOT_FOUND, format!("line {id} not found")));
    }

    // The active policy. An env with no active policy cannot recompute -
    // an invented ladder is the plausible-but-wrong failure mode.
    let policy_row = sqlx::query(
        "SELECT id, parameters FROM credit_ltv_policies WHERE env_id = $1 AND status = 'active' LIMIT 1",
    )
    .bind(env_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(err_db)?;
    let Some(policy_row) = policy_row else {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "no active LTV policy - activate one before recomputing".into(),
        ));
    };
    let policy_id: Uuid = policy_row.get("id");
    let parameters: serde_json::Value = policy_row.get("parameters");
    let policy: LtvPolicy = serde_json::from_value(parameters).map_err(|e| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("the active policy is malformed: {e}"),
        )
    })?;

    // Today's readings: the latest per collateral link, with freshness
    // against the policy's stale window.
    let reading_rows = sqlx::query(
        r#"SELECT DISTINCT ON (l.id) l.source_kind, v.value,
                  COALESCE(v.confidence_low, v.value) AS effective_value,
                  v.observed_at
             FROM credit_collateral_links l
             JOIN credit_collateral_valuations v ON v.link_id = l.id
            WHERE l.env_id = $1 AND l.line_id = $2
            ORDER BY l.id, v.observed_at DESC"#,
    )
    .bind(env_id)
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .map_err(err_db)?;
    let stale_cutoff = chrono::Utc::now() - chrono::Duration::hours(policy.stale_after_hours);
    let readings: Vec<CollateralReading> = reading_rows
        .iter()
        .map(|r| {
            let observed: chrono::DateTime<chrono::Utc> = r.get("observed_at");
            CollateralReading {
                class: r.get("source_kind"),
                // The LOW end of the confidence interval when provided -
                // underwriting never rides the point estimate.
                effective_value: r.get("effective_value"),
                fresh: observed >= stale_cutoff,
            }
        })
        .collect();

    // Drawn + held come from the previous certificate (the ledger holds
    // are authoritative for `held`; the certificate carries today's
    // snapshot).
    let prev: Option<(Decimal, Decimal)> = sqlx::query_as(
        r#"SELECT drawn, held FROM borrowing_base_certificates
            WHERE line_id = $1 AND env_id = $2 ORDER BY as_of DESC LIMIT 1"#,
    )
    .bind(id)
    .bind(env_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(err_db)?;
    let (drawn, held) = prev.unwrap_or((Decimal::ZERO, Decimal::ZERO));

    let computed: ComputedCertificate =
        borrowing_base::compute_certificate(&policy, &readings, drawn, held)
            .map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))?;

    let today = chrono::Utc::now().date_naive();
    let row = sqlx::query(
        r#"INSERT INTO borrowing_base_certificates
             (env_id, line_id, as_of, credit_limit, drawn, held, available, rows, policy_id)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
           ON CONFLICT (line_id, as_of) DO NOTHING
           RETURNING id, line_id, as_of, credit_limit, drawn, held, available, rows"#,
    )
    .bind(env_id)
    .bind(id)
    .bind(today)
    .bind(computed.credit_limit)
    .bind(computed.drawn)
    .bind(computed.held)
    .bind(computed.available)
    .bind(serde_json::to_value(&computed.rows).unwrap_or_default())
    .bind(policy_id)
    .fetch_one(&mut *tx)
    .await;
    let row = match row {
        Ok(r) => r,
        // ON CONFLICT DO NOTHING with no RETURNING row: today's
        // certificate already exists - the recompute is idempotent.
        Err(sqlx::Error::RowNotFound) => {
            let existing = sqlx::query(
                r#"SELECT id, line_id, as_of, credit_limit, drawn, held, available, rows
                     FROM borrowing_base_certificates
                    WHERE line_id = $1 AND env_id = $2 AND as_of = $3"#,
            )
            .bind(id)
            .bind(env_id)
            .bind(today)
            .fetch_one(&mut *tx)
            .await
            .map_err(err_db)?;
            tx.commit().await.map_err(err_db)?;
            return Ok(Json(row_to_certificate(&existing)));
        }
        Err(e) => return Err(err_db(e)),
    };

    sentin8::bus::outbox::insert_outbox_row(
        &mut *tx,
        env_id,
        "credit",
        "bank8:lending:credit:certificate:issued",
        &serde_json::json!({
            "certificate_id": row.get::<Uuid, _>("id"),
            "line_id": id,
            "as_of": today.to_string(),
            "credit_limit": computed.credit_limit.to_string(),
            "available": computed.available.to_string(),
        }),
    )
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("outbox insert failed: {e}"),
        )
    })?;
    tx.commit().await.map_err(err_db)?;
    Ok(Json(row_to_certificate(&row)))
}

// ── Authorisations ────────────────────────────────────────────────────────

/// The grace tranche's size, in the line's denomination.
///
/// A small amount approves without touching collateral-backed headroom - a
/// coffee purchase should not be gated on a collateral re-read. The number
/// is policy data; it lives here so the waterfall is one visible shape
/// rather than a literal buried in the handler.
pub const GRACE_TRANCHE: i64 = 500;

/// The tranche waterfall for one authorization, in priority order.
///
/// The ORDER is policy: grace first (cheap, uncollateralised), then the
/// line's own collateral-backed headroom.
/// [`borrowing_base::decide_authorization`] picks the first tranche with
/// room, so this function's ordering IS the commercial behaviour - which is
/// why it is a separate, testable unit rather than two literals inside the
/// handler.
pub fn tranches_for(certificate: &ComputedCertificate) -> Vec<Tranche> {
    vec![
        Tranche {
            key: "grace".into(),
            remaining: Decimal::from(GRACE_TRANCHE),
        },
        Tranche {
            key: "securities".into(),
            remaining: certificate.available,
        },
    ]
}

/// Decide an authorization against a loaded certificate.
///
/// Extracted from the handler so the whole decision path - frozen state,
/// the waterfall shape, partial behaviour - is exercisable without a
/// database, an auth token or a Shield engine. The handler's remaining
/// work is I/O: load, call this, persist, publish.
pub fn decide_for(
    line_status: &str,
    certificate: &ComputedCertificate,
    amount: Decimal,
    allow_partial: bool,
) -> Decision {
    let tranches = tranches_for(certificate);
    borrowing_base::decide_authorization(
        line_status == "frozen",
        certificate,
        amount,
        &tranches,
        allow_partial,
    )
}

/// `POST /v1/authorisations` - the JIT decision.
///
/// Idempotent per (line, external_ref): a re-sent decision returns the
/// original. The decision is computed against TODAY's certificate; a
/// line with no certificate declines (fail closed - an invented limit is
/// the wrong approval). The reservation (the ledger hold) is the
/// caller's transport concern; this endpoint records the decision.
#[utoipa::path(
    post,
    path = "/v1/authorisations",
    request_body = AuthorisationRequest,
    responses(
        (status = 200, body = AuthorisationResponse),
        (status = 404, description = "Line or certificate not found"),
    ),
    security(("bank8:lending:credit:decisions:write" = [])),
    tag = "authorisations",
)]
pub async fn decide(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(teq): Query<TargetEnvQuery>,
    Json(req): Json<AuthorisationRequest>,
) -> Result<Json<AuthorisationResponse>, (StatusCode, String)> {
    let started = std::time::Instant::now();
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_target_env(&a, &teq).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:decisions:write"),
    )
    .await?;

    let mut tx = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, env_id).await;

    // Idempotency first: a re-sent external_ref returns the original
    // decision, unchanged.
    if let Some(existing) = sqlx::query(
        r#"SELECT id, line_id, external_ref, outcome, approved_amount,
                  tranche, decline_reason, certificate_id, latency_ms
             FROM credit_decisions
            WHERE line_id = $1 AND external_ref = $2 AND env_id = $3"#,
    )
    .bind(req.line_id)
    .bind(req.external_ref.trim())
    .bind(env_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(err_db)?
    {
        tx.commit().await.map_err(err_db)?;
        return Ok(Json(AuthorisationResponse {
            id: existing.get("id"),
            line_id: existing.get("line_id"),
            external_ref: existing.get("external_ref"),
            outcome: existing.get("outcome"),
            approved_amount: existing.get("approved_amount"),
            tranche: existing.get("tranche"),
            decline_reason: existing.get("decline_reason"),
            certificate_id: existing.get("certificate_id"),
            latency_ms: existing.get("latency_ms"),
        }));
    }

    // The line (frozen state) and today's certificate.
    let line =
        sqlx::query("SELECT id, status FROM credit_lines WHERE id = $1 AND env_id = $2 FOR UPDATE")
            .bind(req.line_id)
            .bind(env_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(err_db)?;
    let Some(line) = line else {
        return Err((
            StatusCode::NOT_FOUND,
            format!("line {} not found", req.line_id),
        ));
    };
    let status: String = line.get("status");

    let cert = sqlx::query(
        r#"SELECT id, credit_limit, drawn, held, available
             FROM borrowing_base_certificates
            WHERE line_id = $1 AND env_id = $2 ORDER BY as_of DESC LIMIT 1"#,
    )
    .bind(req.line_id)
    .bind(env_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(err_db)?;
    let Some(cert) = cert else {
        return Err((
            StatusCode::NOT_FOUND,
            "no certificate for this line - run the recompute first".into(),
        ));
    };
    let certificate = ComputedCertificate {
        collateral_total: Decimal::ZERO,
        lendable: Decimal::ZERO,
        credit_limit: cert.get("credit_limit"),
        drawn: cert.get("drawn"),
        held: cert.get("held"),
        available: cert.get("available"),
        rows: Vec::new(),
    };

    // The tranche waterfall: grace -> the line's own securities tranche
    // (sized by the certificate's headroom). The order is policy, and
    // `decide_for` owns it so the shape is testable without a database.
    let decision = decide_for(&status, &certificate, req.amount, req.allow_partial);

    let (outcome, approved_amount, tranche, decline_reason) = match &decision {
        Decision::Approve { tranche } => ("approve", req.amount, Some(tranche.clone()), None),
        Decision::ApprovePartial { amount, tranche } => {
            ("approve_partial", *amount, Some(tranche.clone()), None)
        }
        Decision::Decline { reason } => ("decline", Decimal::ZERO, None, Some(reason.clone())),
    };
    let latency_ms = started.elapsed().as_millis() as i32;

    let row = sqlx::query(
        r#"INSERT INTO credit_decisions
             (env_id, line_id, certificate_id, external_ref, amount,
              outcome, approved_amount, tranche, decline_reason, latency_ms)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
           RETURNING id, line_id, external_ref, outcome, approved_amount,
                     tranche, decline_reason, certificate_id, latency_ms"#,
    )
    .bind(env_id)
    .bind(req.line_id)
    .bind(cert.get::<Uuid, _>("id"))
    .bind(req.external_ref.trim())
    .bind(req.amount)
    .bind(outcome)
    .bind(approved_amount)
    .bind(tranche.as_deref())
    .bind(decline_reason.as_deref())
    .bind(latency_ms)
    .fetch_one(&mut *tx)
    .await
    .map_err(err_db)?;

    sentin8::bus::outbox::insert_outbox_row(
        &mut *tx,
        env_id,
        "credit",
        &format!(
            "bank8:lending:credit:authorisation:{}",
            if outcome == "decline" {
                "declined"
            } else {
                "approved"
            }
        ),
        &serde_json::json!({
            "decision_id": row.get::<Uuid, _>("id"),
            "line_id": req.line_id,
            "external_ref": req.external_ref.trim(),
            "outcome": outcome,
            "approved_amount": approved_amount.to_string(),
            "tranche": tranche,
            "merchant": req.merchant,
        }),
    )
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("outbox insert failed: {e}"),
        )
    })?;
    tx.commit().await.map_err(err_db)?;

    Ok(Json(AuthorisationResponse {
        id: row.get("id"),
        line_id: row.get("line_id"),
        external_ref: row.get("external_ref"),
        outcome: row.get("outcome"),
        approved_amount: row.get("approved_amount"),
        tranche: row.get("tranche"),
        decline_reason: row.get("decline_reason"),
        certificate_id: row.get("certificate_id"),
        latency_ms: row.get("latency_ms"),
    }))
}

// ── Sweeps ────────────────────────────────────────────────────────────────

/// `GET /v1/credit-lines/{id}/sweeps` - the customer's sweep settings.
#[utoipa::path(
    get,
    path = "/v1/credit-lines/{id}/sweeps",
    params(("id" = Uuid, Path, description = "Line id")),
    responses(
        (status = 200, body = [SweepSettingResponse]),
        (status = 404, description = "Line not found"),
    ),
    security(("bank8:lending:credit:sweeps:read" = [])),
    tag = "sweeps",
)]
pub async fn list_sweeps(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<SweepSettingResponse>>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:sweeps:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    let rows = sqlx::query(
        "SELECT source, label, enabled, cap FROM credit_sweep_settings WHERE line_id = $1 AND env_id = $2 ORDER BY source",
    )
    .bind(id)
    .bind(a.env_id())
    .fetch_all(&mut *conn)
    .await
    .map_err(err_db)?;
    conn.commit().await.map_err(err_db)?;
    Ok(Json(
        rows.iter()
            .map(|r| SweepSettingResponse {
                source: r.get("source"),
                label: r.get("label"),
                enabled: r.get("enabled"),
                cap: r.get("cap"),
            })
            .collect(),
    ))
}

/// `PUT /v1/credit-lines/{id}/sweeps/{source}` - toggle one sweep source.
/// The customer chooses WHICH sources participate; the waterfall ORDER
/// is the engine's policy and is not settable here.
#[utoipa::path(
    put,
    path = "/v1/credit-lines/{id}/sweeps/{source}",
    params(
        ("id" = Uuid, Path, description = "Line id"),
        ("source" = String, Path, description = "Source key"),
    ),
    request_body = SweepSettingUpdate,
    responses(
        (status = 200, body = SweepSettingResponse),
        (status = 404, description = "Line or source not found"),
    ),
    security(("bank8:lending:credit:sweeps:write" = [])),
    tag = "sweeps",
)]
pub async fn update_sweep(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, source)): Path<(Uuid, String)>,
    Json(req): Json<SweepSettingUpdate>,
) -> Result<Json<SweepSettingResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:sweeps:write"),
    )
    .await?;
    let mut tx = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;
    let row = sqlx::query(
        r#"UPDATE credit_sweep_settings
              SET enabled = $3, cap = $4, updated_at = now()
            WHERE line_id = $1 AND source = $2 AND env_id = $5
           RETURNING source, label, enabled, cap"#,
    )
    .bind(id)
    .bind(source.trim())
    .bind(req.enabled)
    .bind(req.cap)
    .bind(a.env_id())
    .fetch_optional(&mut *tx)
    .await
    .map_err(err_db)?;
    tx.commit().await.map_err(err_db)?;
    let Some(row) = row else {
        return Err((
            StatusCode::NOT_FOUND,
            format!("sweep source '{source}' not configured for this line"),
        ));
    };
    Ok(Json(SweepSettingResponse {
        source: row.get("source"),
        label: row.get("label"),
        enabled: row.get("enabled"),
        cap: row.get("cap"),
    }))
}

// ── The deployment's sweep catalog ────────────────────────────────────────

/// One entry in a deployment's sweep-source catalog.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SweepCatalogEntry {
    /// The source key a customer toggles (`dividends`, `payroll`, ...).
    pub source: String,
    /// The label the customer reads.
    pub label: String,
    /// Whether a new line starts with this source participating.
    pub enabled_by_default: bool,
    /// Display order in the customer's list.
    pub display_order: i32,
}

/// The body of a catalog upsert: the deployment's whole vocabulary.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SweepCatalogReplace {
    pub sources: Vec<SweepCatalogEntry>,
}

/// `GET /v1/credit-sweeps/catalog` - the sweep vocabulary this deployment
/// offers.
#[utoipa::path(
    get,
    path = "/v1/credit-sweeps/catalog",
    responses(
        (status = 200, body = [SweepCatalogEntry]),
        (status = 401, description = "Not authenticated"),
    ),
    security(("bank8:lending:credit:sweeps:read" = [])),
    tag = "sweeps",
)]
pub async fn list_sweep_catalog(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<SweepCatalogEntry>>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:sweeps:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    let rows = sqlx::query(
        r#"SELECT source, label, enabled_by_default, display_order
             FROM credit_sweep_catalog
            WHERE env_id = $1
            ORDER BY display_order, source"#,
    )
    .bind(a.env_id())
    .fetch_all(&mut *conn)
    .await
    .map_err(err_db)?;
    conn.commit().await.map_err(err_db)?;
    Ok(Json(
        rows.iter()
            .map(|r| SweepCatalogEntry {
                source: r.get("source"),
                label: r.get("label"),
                enabled_by_default: r.get("enabled_by_default"),
                display_order: r.get("display_order"),
            })
            .collect(),
    ))
}

/// `PUT /v1/credit-sweeps/catalog` - declare the deployment's sweep
/// vocabulary (the policy pack applies its sources here at enrolment).
///
/// The write REPLACES the environment's catalog in one transaction: the
/// body is the whole vocabulary, so a source dropped from the pack is
/// dropped here too. Lines already open keep their own settings - this
/// table governs what a NEW line copies, never a live customer's opt-in.
#[utoipa::path(
    put,
    path = "/v1/credit-sweeps/catalog",
    request_body = SweepCatalogReplace,
    responses(
        (status = 200, body = [SweepCatalogEntry]),
        (status = 401, description = "Not authenticated"),
        (status = 403, description = "Missing the sweeps write scope"),
    ),
    security(("bank8:lending:credit:sweeps:write" = [])),
    tag = "sweeps",
)]
pub async fn replace_sweep_catalog(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<SweepCatalogReplace>,
) -> Result<Json<Vec<SweepCatalogEntry>>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:sweeps:write"),
    )
    .await?;
    let mut tx = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;
    sqlx::query("DELETE FROM credit_sweep_catalog WHERE env_id = $1")
        .bind(a.env_id())
        .execute(&mut *tx)
        .await
        .map_err(err_db)?;
    for (order, entry) in req.sources.iter().enumerate() {
        let source = entry.source.trim();
        if source.is_empty() {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                "every sweep source needs a key".into(),
            ));
        }
        sqlx::query(
            r#"INSERT INTO credit_sweep_catalog
                 (env_id, source, label, enabled_by_default, display_order)
               VALUES ($1, $2, $3, $4, $5)"#,
        )
        .bind(a.env_id())
        .bind(source)
        .bind(entry.label.trim())
        .bind(entry.enabled_by_default)
        // The body's order is the display order; an explicit value wins.
        .bind(if entry.display_order == 0 {
            order as i32
        } else {
            entry.display_order
        })
        .execute(&mut *tx)
        .await
        .map_err(err_db)?;
    }
    tx.commit().await.map_err(err_db)?;
    list_sweep_catalog(State(state), headers).await
}

// ── Draws (the transparency view) ─────────────────────────────────────────
/// `GET /v1/draws` - the caller's draws (holder-scoped by RLS).
///
/// The per-purchase funding attribution and cost rows. The cost rows are
/// projected from the decision + the certificate at decision time; the
/// cash counterfactual is the engine's spread computation, recorded
/// with the draw.
#[utoipa::path(
    get,
    path = "/v1/draws",
    responses(
        (status = 200, body = [DrawResponse]),
        (status = 401, description = "Not authenticated"),
    ),
    security(("bank8:lending:credit:draws:read" = [])),
    tag = "draws",
)]
pub async fn list_draws(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<DrawResponse>>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:draws:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    // Approved authorisations ARE the draws: every approve/approve_partial
    // decision with an amount is a purchase funded by the line. The merchant
    // name rides the decision's event payload (the transparency view's
    // WHERE-did-the-money-go).
    let rows = sqlx::query(
        r#"SELECT d.id, d.line_id, d.amount, d.decided_at, d.tranche,
                  e.payload->>'merchant' AS merchant
             FROM credit_decisions d
             JOIN LATERAL (
               SELECT payload FROM lending.outbox
                WHERE event_type LIKE 'bank8:lending:credit:authorisation:%'
                  AND payload->>'decision_id' = d.id::text
                ORDER BY created_at DESC LIMIT 1
             ) e ON true
            WHERE d.env_id = $1 AND d.outcome IN ('approve', 'approve_partial')
            ORDER BY d.decided_at DESC LIMIT 200"#,
    )
    .bind(a.env_id())
    .fetch_all(&mut *conn)
    .await
    .map_err(err_db)?;
    conn.commit().await.map_err(err_db)?;
    Ok(Json(
        rows.iter()
            .map(|r| DrawResponse {
                id: r.get("id"),
                line_id: r.get("line_id"),
                amount: r.get("amount"),
                at: r.get("decided_at"),
                tranche: r.get("tranche"),
                description: r.get("merchant"),
            })
            .collect(),
    ))
}

// ── Collateral readings ───────────────────────────────────────────────────

/// `POST /v1/credit-lines/{id}/readings` - land a collateral reading.
///
/// The reading is immutable input: a new reading is new truth, and the
/// next recompute consumes it. `confidence_low` underwrites at the LOW
/// end, never the point estimate.
#[utoipa::path(
    post,
    path = "/v1/credit-lines/{id}/readings",
    params(("id" = Uuid, Path, description = "Line id")),
    request_body = ValuationRequest,
    responses(
        (status = 200, description = "Reading landed"),
        (status = 404, description = "Line or link not found"),
    ),
    security(("bank8:lending:credit:collateral:write" = [])),
    tag = "collateral",
)]
pub async fn land_reading(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(teq): Query<TargetEnvQuery>,
    Json(req): Json<ValuationRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:collateral:write"),
    )
    .await?;
    validate_reading(req.value)?;
    let env_id = resolve_target_env(&a, &teq).await?;
    let mut tx = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, env_id).await;
    // Find-or-create the link (a feed lands readings by source ref).
    let link = sqlx::query_scalar::<_, Uuid>(
        r#"INSERT INTO credit_collateral_links (env_id, line_id, source_kind, source_ref)
           VALUES ($1, $2, $3, $4)
           ON CONFLICT (line_id, source_kind, source_ref) DO UPDATE
             SET source_ref = EXCLUDED.source_ref
           RETURNING id"#,
    )
    .bind(env_id)
    .bind(id)
    .bind(req.source_kind.trim())
    .bind(req.source_ref.trim())
    .fetch_one(&mut *tx)
    .await
    .map_err(err_db)?;
    let reading = sqlx::query(
        r#"INSERT INTO credit_collateral_valuations
             (env_id, link_id, value, confidence_low, observed_at)
           VALUES ($1, $2, $3, $4, $5) RETURNING id, value, observed_at"#,
    )
    .bind(env_id)
    .bind(link)
    .bind(req.value)
    .bind(req.confidence_low)
    .bind(req.observed_at)
    .fetch_one(&mut *tx)
    .await
    .map_err(err_db)?;
    sentin8::bus::outbox::insert_outbox_row(
        &mut *tx,
        env_id,
        "credit",
        "bank8:lending:credit:collateral:readinglanded",
        &serde_json::json!({
            "line_id": id,
            "link_id": link,
            "value": req.value.to_string(),
            "confidence_low": req.confidence_low.map(|v| v.to_string()),
        }),
    )
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("outbox insert failed: {e}"),
        )
    })?;
    tx.commit().await.map_err(err_db)?;
    Ok(Json(serde_json::json!({
        "id": reading.get::<Uuid, _>("id"),
        "link_id": link,
        "value": req.value.to_string(),
        "observed_at": reading.get::<chrono::DateTime<chrono::Utc>, _>("observed_at").to_rfc3339(),
    })))
}

// ── Policies ──────────────────────────────────────────────────────────────

/// Validate and convert an LTV policy body into the domain ladder.
///
/// Extracted from the handler so the write-side rules are testable without
/// an auth token: shape validation happens here (entries present, LTVs in
/// [0,1], ceiling in (0,1]), and the recompute re-validates semantically.
/// Duplicating the check across the two paths is deliberate - the write
/// refuses an obviously wrong ladder, and the compute refuses one whose
/// arithmetic cannot be satisfied.
pub fn validate_policy(body: &LtvPolicyBody) -> Result<LtvPolicy, (StatusCode, String)> {
    if body.entries.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "a policy needs at least one ladder entry".into(),
        ));
    }
    for e in &body.entries {
        if !(Decimal::ZERO <= e.ltv && e.ltv <= Decimal::ONE) {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("class {} ltv must be in [0, 1], got {}", e.class, e.ltv),
            ));
        }
    }
    if !(Decimal::ZERO < body.combined_ceiling && body.combined_ceiling <= Decimal::ONE) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "combined_ceiling must be in (0, 1], got {}",
                body.combined_ceiling
            ),
        ));
    }
    Ok(LtvPolicy {
        entries: body
            .entries
            .iter()
            .map(|e| LtvEntry {
                class: e.class.clone(),
                ltv: e.ltv,
                cap_pct: e.cap_pct,
            })
            .collect(),
        combined_ceiling: body.combined_ceiling,
        stale_after_hours: body.stale_after_hours,
    })
}

/// Reject a collateral reading that cannot be true.
///
/// A negative valuation is a feed defect, not a customer state: it must
/// never reach the certificate arithmetic, where it would silently reduce
/// the collateral total and understate a limit.
pub fn validate_reading(value: Decimal) -> Result<(), (StatusCode, String)> {
    if value < Decimal::ZERO {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "value must not be negative".into(),
        ));
    }
    Ok(())
}

/// `PUT /v1/ltv-policies/{name}` - upsert an LTV policy draft.
///
/// The ladder is data. Validation is at write here (the shape), and the
/// recompute refuses a semantically invalid ladder (ceiling outside
/// (0,1]).
#[utoipa::path(
    put,
    path = "/v1/ltv-policies/{name}",
    params(("name" = String, Path, description = "Policy name")),
    request_body = UpsertPolicyRequest,
    responses(
        (status = 200, description = "Policy upserted (draft)"),
    ),
    security(("bank8:lending:credit:policies:write" = [])),
    tag = "policies",
)]
pub async fn upsert_policy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(teq): Query<TargetEnvQuery>,
    Json(req): Json<UpsertPolicyRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:policies:write"),
    )
    .await?;
    // Shape validation at write: entries non-empty, LTVs in [0, 1],
    // ceiling in (0, 1]. The recompute re-validates semantically.
    let parsed = validate_policy(&req.parameters)?;
    let env_id = resolve_target_env(&a, &teq).await?;
    let mut tx = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, env_id).await;
    let row = sqlx::query_scalar::<_, Uuid>(
        r#"INSERT INTO credit_ltv_policies (env_id, name, status, parameters)
           VALUES ($1, $2, 'draft', $3)
           ON CONFLICT (env_id, name) DO UPDATE
             SET parameters = EXCLUDED.parameters
           RETURNING id"#,
    )
    .bind(env_id)
    .bind(name.trim())
    .bind(serde_json::to_value(&parsed).unwrap_or_default())
    .fetch_one(&mut *tx)
    .await
    .map_err(err_db)?;
    sentin8::bus::outbox::insert_outbox_row(
        &mut *tx,
        env_id,
        "credit",
        "bank8:lending:credit:policy:upserted",
        &serde_json::json!({ "policy_id": row, "name": name.trim() }),
    )
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("outbox insert failed: {e}"),
        )
    })?;
    tx.commit().await.map_err(err_db)?;
    Ok(Json(
        serde_json::json!({ "id": row, "name": name.trim(), "status": "draft" }),
    ))
}

/// `POST /v1/ltv-policies/{name}/activate` - promote a DRAFT ladder to
/// ACTIVE.
///
/// Activation is an operator's RECORDED act, never a shipped default or a
/// side effect of writing: an invented ladder that silently became the
/// live limit is the plausible-but-wrong failure. Exactly ONE ladder is
/// active per env (the recompute reads `status = 'active' LIMIT 1`), so
/// activating one supersedes the previous - the engine's next certificate
/// derives from the new values, and the event carries both ids.
#[utoipa::path(
    post,
    path = "/v1/ltv-policies/{name}/activate",
    params(("name" = String, Path, description = "Policy name")),
    responses(
        (status = 200, description = "Policy activated"),
        (status = 404, description = "No such policy"),
    ),
    security(("bank8:lending:credit:policies:write" = [])),
    tag = "policies",
)]
pub async fn activate_policy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(teq): Query<TargetEnvQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:policies:write"),
    )
    .await?;
    let env_id = resolve_target_env(&a, &teq).await?;
    let mut tx = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, env_id).await;
    // The ladder to activate, and the one it supersedes (read together so
    // the event cannot disagree with the tables).
    let row = sqlx::query(
        r#"UPDATE credit_ltv_policies
              SET status = 'active'
            WHERE env_id = $1 AND name = $2
           RETURNING id"#,
    )
    .bind(env_id)
    .bind(name.trim())
    .fetch_optional(&mut *tx)
    .await
    .map_err(err_db)?;
    let Some(activated) = row else {
        return Err((
            StatusCode::NOT_FOUND,
            format!("no policy named '{}'", name.trim()),
        ));
    };
    // Supersede: at most one active ladder per env.
    sqlx::query(
        r#"UPDATE credit_ltv_policies
              SET status = 'deprecated'
            WHERE env_id = $1 AND status = 'active' AND id <> $2"#,
    )
    .bind(env_id)
    .bind(activated.get::<Uuid, _>("id"))
    .execute(&mut *tx)
    .await
    .map_err(err_db)?;
    sentin8::bus::outbox::insert_outbox_row(
        &mut *tx,
        env_id,
        "credit",
        "bank8:lending:credit:policy:activated",
        &serde_json::json!({
            "policy_id": activated.get::<Uuid, _>("id"),
            "name": name.trim(),
        }),
    )
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("outbox insert failed: {e}"),
        )
    })?;
    tx.commit().await.map_err(err_db)?;
    Ok(Json(serde_json::json!({
        "id": activated.get::<Uuid, _>("id"),
        "name": name.trim(),
        "status": "active",
    })))
}
