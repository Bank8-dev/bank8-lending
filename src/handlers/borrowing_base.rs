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
    self, CollateralReading, ComputedCertificate, Decision, LtvEntry, LtvPolicy, SweepCeiling,
    Tranche,
};
use crate::position_feed::{self, PositionSnapshot, PriceSnapshot};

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
    /// The day the next certificate is due. Derived from `as_of`, never
    /// stored: the nightly schedule issues one per line per day, so the
    /// next is the following day.
    pub next_as_of: chrono::NaiveDate,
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

/// A band change on a credit line: the body of
/// `POST /v1/credit-lines/{id}/adjustments`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct BandChangeRequest {
    /// `warning`, `restriction`, `margin_call`, `freeze` or `lifted`.
    pub band: String,
    /// The reason in the customer's words - it is quoted in the notice.
    pub reason: String,
    /// Calendar days the customer has to cure before the next step.
    #[serde(default)]
    pub notice_days: Option<i32>,
}

/// One recorded band change as the API returns it.
#[derive(Debug, Serialize, ToSchema)]
pub struct BandChangeResponse {
    pub id: Uuid,
    pub line_id: Uuid,
    pub band: String,
    pub reason: String,
    pub notice_days: Option<i32>,
    /// Whether this call recorded the transition (false for a repeat).
    pub recorded: bool,
}

/// A safe, customer-visible summary of the latest scheduled repayment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RepaymentStatusOutcome {
    NotRun,
    Repaid,
    NothingTaken,
    NeedsReview,
}

/// The latest repayment outcome. Internal run detail and ledger errors are
/// deliberately excluded because a failed local record can follow a posted
/// ledger movement.
#[derive(Debug, Serialize, ToSchema)]
pub struct RepaymentStatusResponse {
    pub run_date: Option<chrono::NaiveDate>,
    pub amount: Decimal,
    pub denomination: String,
    pub outcome: RepaymentStatusOutcome,
}

/// Map the stored run result to a customer-safe outcome. A failed local
/// record can follow an accepted ledger posting, so failure means review,
/// never a claim that no money moved.
pub fn repayment_status_outcome(status: Option<&str>, amount: Decimal) -> RepaymentStatusOutcome {
    match status {
        None => RepaymentStatusOutcome::NotRun,
        Some(RUN_FAILED | RUN_RUNNING) => RepaymentStatusOutcome::NeedsReview,
        Some(RUN_COMPLETED) if amount > Decimal::ZERO => RepaymentStatusOutcome::Repaid,
        Some(RUN_COMPLETED | RUN_SKIPPED) => RepaymentStatusOutcome::NothingTaken,
        Some(_) => RepaymentStatusOutcome::NeedsReview,
    }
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
#[serde(deny_unknown_fields)]
pub struct OpenLineRequest {
    /// Ledger customer-row id for M2M origination. User sessions derive
    /// their line owner from the verified token and need not send this.
    pub customer_id: Option<Uuid>,
    /// The customer's active account in the line's denomination, verified
    /// as theirs by the ledger and bound once at line opening (DESIGN.md
    /// invariant 18). No route changes it and the line API never returns it.
    pub repayment_account_id: Uuid,
    pub denomination: String,
    #[serde(default)]
    pub card_id: Option<String>,
}

/// Register, release or mark pending the charge (lien) on a property
/// collateral link. A property reading backs a line only while its
/// charge is `registered`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CollateralChargeRequest {
    /// `pending`, `registered` or `released`.
    pub lien_registration: String,
    /// The external registration record; required for `registered` and
    /// `released`.
    #[serde(default)]
    pub lien_registry_ref: Option<String>,
}

/// Land a collateral reading (a feed or an audited manual re-valuation).
#[derive(Debug, Deserialize, ToSchema)]
pub struct ValuationRequest {
    pub source_kind: String,
    pub source_ref: String,
    pub value: Decimal,
    #[serde(default)]
    pub confidence_low: Option<Decimal>,
    /// What is already secured against the asset at the time of the reading:
    /// a property's first mortgage and any other charge already registered.
    /// Zero for a securities position. A second charge sits behind the first,
    /// so the class lends its LTV share of value LESS this figure (DESIGN.md
    /// "A property counts as EQUITY, not as its price").
    #[serde(default)]
    pub encumbrance: Option<Decimal>,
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

const LINE_COLUMNS: &str = "id, customer_id, card_id, account_id, status, denomination";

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
/// Each source's declared default is carried through: a deployment that
/// offers a source already participating says so in the catalog, and the
/// customer's own toggle is the way out. The built-in fallback declares each
/// source disabled, so a deployment that wrote nothing still starts inert.
///
/// Runs on the caller's connection (the tenant context is already set), so
/// the read is env-scoped by row-level security like every other query.
pub async fn load_sweep_catalog(
    conn: &mut sqlx::PgConnection,
    env_id: Uuid,
) -> Result<Vec<(String, String, bool)>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT source, label, enabled_by_default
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
            .map(|(s, l)| (s.to_string(), l.to_string(), false))
            .collect());
    }
    Ok(rows
        .iter()
        .map(|r| {
            (
                r.get::<String, _>("source"),
                r.get::<String, _>("label"),
                r.get::<bool, _>("enabled_by_default"),
            )
        })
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

/// The lines a caller may list: a customer's own (bound by the token's
/// subject), or every line in the environment for a service token.
///
/// The rule (DESIGN.md invariant 16) applies to a LIST as much as a single
/// row: an environment filter alone would return every customer's line in
/// the environment. The caller owns the transaction and tenant context.
pub async fn lines_for_caller(
    conn: &mut sqlx::PgConnection,
    a: &crate::auth::AuthContext,
    env_id: Uuid,
) -> Result<Vec<sqlx::postgres::PgRow>, (StatusCode, String)> {
    match caller_customer(a)? {
        Some(customer) => sqlx::query(&format!(
            "SELECT {LINE_COLUMNS} FROM credit_lines WHERE env_id = $1 AND customer_id = $2 ORDER BY created_at"
        ))
        .bind(env_id)
        .bind(customer)
        .fetch_all(conn)
        .await
        .map_err(err_db),
        None => sqlx::query(&format!(
            "SELECT {LINE_COLUMNS} FROM credit_lines WHERE env_id = $1 ORDER BY created_at"
        ))
        .bind(env_id)
        .fetch_all(conn)
        .await
        .map_err(err_db),
    }
}

/// The draws a caller may list: a customer's own (bound through the line's
/// customer), or every draw in the environment for a service token.
///
/// A draw is a POSTED draw, at the amount that settled: the customer's list
/// must reconcile with the certificate, which counts the same rows. An
/// approval not yet drawn is a reservation, not a draw, and a draw that
/// settled for less than it approved shows the settled figure. The merchant
/// name rides the decision's event payload.
///
/// The rule (DESIGN.md invariant 16) applies to a LIST as much as to a
/// single row: an environment filter alone would return every customer's
/// purchases. The caller owns the transaction and tenant context.
pub async fn draws_for_caller(
    conn: &mut sqlx::PgConnection,
    a: &crate::auth::AuthContext,
    env_id: Uuid,
) -> Result<Vec<sqlx::postgres::PgRow>, (StatusCode, String)> {
    match caller_customer(a)? {
        Some(customer) => sqlx::query(
            r#"SELECT d.id, d.line_id, d.drawn_amount AS amount, d.decided_at, d.tranche,
                      e.payload->>'merchant' AS merchant
                 FROM credit_decisions d
                 JOIN credit_lines l ON l.id = d.line_id AND l.env_id = d.env_id
                 JOIN LATERAL (
                   SELECT payload FROM lending.outbox
                    WHERE event_type LIKE 'bank8:lending:credit:authorisation:%'
                      AND payload->>'decision_id' = d.id::text
                    ORDER BY created_at DESC LIMIT 1
                 ) e ON true
                WHERE d.env_id = $1 AND d.draw_posting_id IS NOT NULL
                  AND l.customer_id = $2
                ORDER BY d.decided_at DESC LIMIT 200"#,
        )
        .bind(env_id)
        .bind(customer)
        .fetch_all(conn)
        .await
        .map_err(err_db),
        None => sqlx::query(
            r#"SELECT d.id, d.line_id, d.drawn_amount AS amount, d.decided_at, d.tranche,
                      e.payload->>'merchant' AS merchant
                 FROM credit_decisions d
                 JOIN LATERAL (
                   SELECT payload FROM lending.outbox
                    WHERE event_type LIKE 'bank8:lending:credit:authorisation:%'
                      AND payload->>'decision_id' = d.id::text
                    ORDER BY created_at DESC LIMIT 1
                 ) e ON true
                WHERE d.env_id = $1 AND d.draw_posting_id IS NOT NULL
                ORDER BY d.decided_at DESC LIMIT 200"#,
        )
        .bind(env_id)
        .fetch_all(conn)
        .await
        .map_err(err_db),
    }
}

/// The customer whose rows a caller may see, or `None` for a SERVICE token
/// that is not bound to one customer.
///
/// The rule (DESIGN.md invariant 16): a customer sees only their own rows,
/// bound by the token's subject; a service token (the authorization switch,
/// the collateral feeds, the nightly sweep) sees any line. Row-level
/// security cannot supply this: it scopes rows to an environment and does
/// not know a customer, so every list query carries this filter.
pub fn caller_customer(a: &crate::auth::AuthContext) -> Result<Option<Uuid>, (StatusCode, String)> {
    // A caller NOT bound to one customer: a service token (the authorization
    // switch, the collateral feeds, the nightly sweep - DESIGN invariant 16),
    // a token carrying `holder:view-all` (staff tooling), or an env admin (the
    // operator who manages the env). `is_holder()` is purely
    // `!holder:view-all`, so without the admin arm the Bank8:Admin operator -
    // a staff USER token that never requests `holder:view-all` - would be
    // classified as a customer and refused on every line it manages. The
    // payments service applies the same rule (`cardholders_env_wide`).
    if a.claims.token_tp == "m2m" || !a.is_holder() || a.claims.is_env_admin() {
        return Ok(None);
    }
    a.claims.acting_user_uuid().map(Some).ok_or_else(|| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "the session has no user id".into(),
        )
    })
}

/// Confirm the caller may act on a line, and return the line's own row.
///
/// The rule (DESIGN.md invariant 16): a CUSTOMER reaches only their own
/// line, bound by the token's subject and never by anything in the request;
/// a SERVICE token is not bound, because the switch, the feeds and the
/// nightly sweep act for the bank and legitimately name any line.
///
/// A customer naming a line that is not theirs is answered not-found - the
/// same answer an unknown line gets - so the route does not reveal that
/// the line exists. Row-level security cannot supply this rule: it scopes
/// rows to an environment and does not know a customer.
pub async fn owned_line(
    conn: &mut sqlx::PgConnection,
    a: &crate::auth::AuthContext,
    line_id: Uuid,
    env_id: Uuid,
) -> Result<sqlx::postgres::PgRow, (StatusCode, String)> {
    let Some(customer) = caller_customer(a)? else {
        return sqlx::query("SELECT id FROM credit_lines WHERE id = $1 AND env_id = $2")
            .bind(line_id)
            .bind(env_id)
            .fetch_optional(conn)
            .await
            .map_err(err_db)?
            .ok_or_else(|| not_found(line_id));
    };
    sqlx::query("SELECT id FROM credit_lines WHERE id = $1 AND env_id = $2 AND customer_id = $3")
        .bind(line_id)
        .bind(env_id)
        .bind(customer)
        .fetch_optional(conn)
        .await
        .map_err(err_db)?
        .ok_or_else(|| not_found(line_id))
}

/// The one answer a caller gets for a line they may not reach: the same
/// for an unknown line and for another customer's, so neither can be told
/// apart.
fn not_found(line_id: Uuid) -> (StatusCode, String) {
    (
        StatusCode::NOT_FOUND,
        format!("credit line {line_id} not found"),
    )
}

/// Resolve and AUTHORIZE the tenant env for an operator request (see
/// [`TargetEnvQuery`]). The CLI passthrough rides this param because the
/// ops token resolves to the SYSTEM env: without it the ladder, the
/// readings and the recompute all wrote into the platform env, where
/// the customer's book is invisible.
pub async fn resolve_target_env(
    a: &crate::auth::AuthContext,
    headers: &HeaderMap,
    q: &TargetEnvQuery,
) -> Result<Uuid, (StatusCode, String)> {
    let own = a.env_id();
    // The tenant a caller acts for: the platform's per-request carrier
    // (`x-sentin8-target-env-id`, sent by a peer service on its own behalf)
    // or the CLI lane's `?target_env_id=` query. Tenancy travels per request
    // while ownership stays per identity (bus DESIGN §4.3); the TLS-injected
    // `x-sentin8-env-id` cannot carry it (the context middleware replaces it
    // from the Host mapping, and the platform-plane Host resolves to the
    // SYSTEM env). AGENTS.md: "Services read these headers - never do their
    // own hostname-based tenant resolution".
    let header_target = headers
        .get(crate::handlers::TARGET_ENV_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let requested = header_target.or(q.target_env_id.as_deref());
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
            // A certificate-authenticated workload (the authorization record
            // is its enroll-published scope set; the caller is not a person
            // and may serve any tenant) or an admin scope.
            let workload = a.workload.is_some();
            let authorized = a.claims.is_platform_admin()
                || a.claims.is_org_admin()
                || a.claims.is_env_admin()
                || m2m_granted
                || workload;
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

/// `GET /v1/credit-lines` - the caller's lines. A customer sees only their
/// own; a service token sees the environment's (DESIGN.md invariant 16).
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
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:lines:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    let rows = lines_for_caller(&mut conn, &a, a.env_id()).await?;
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
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:lines:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    // A customer reads only their own line; another customer's is not found.
    owned_line(&mut conn, &a, id, a.env_id()).await?;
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
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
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
        req.customer_id.ok_or((
            StatusCode::UNPROCESSABLE_ENTITY,
            "an M2M line opening must name the ledger customer".into(),
        ))?
    } else {
        a.claims.acting_user_uuid().ok_or((
            StatusCode::UNPROCESSABLE_ENTITY,
            "the session has no user id".into(),
        ))?
    };
    // The line settles through the bank's line-of-credit account, never a
    // customer's (DESIGN.md invariant 17). The ledger is asked, never
    // trusted: a line opened against a customer's account would name as its
    // settlement account the one account the sweep is forbidden to repay
    // from, and the customer's statement would carry what they had drawn.
    let (ledger_customer_id, auth_user_id) = if a.claims.token_tp == "m2m" {
        (Some(customer_id), None)
    } else {
        (None, Some(customer_id))
    };
    let (settlement_id, settlement) =
        live_settlement_account(&state, a.env_id(), req.denomination.trim()).await?;
    accept_settlement_account(&Some(settlement), req.denomination.trim())?;
    // The repayment account is the customer's own, and this customer's
    // (DESIGN.md invariant 18). A repayment taken from an account that is
    // not theirs would be a debit they never authorised, so the account is
    // refused unless the ledger names this line's customer as its owner.
    let repayment_id = req.repayment_account_id;
    let acct = live_account(
        &state,
        a.env_id(),
        repayment_id,
        ledger_customer_id,
        auth_user_id,
    )
    .await?;
    accept_repayment_account(repayment_id, settlement_id, req.denomination.trim(), &acct)?;
    let row = sqlx::query(&format!(
        r#"INSERT INTO credit_lines (env_id, customer_id, card_id, account_id, repayment_account_id, denomination)
           VALUES ($1, $2, $3, $4, $5, $6) RETURNING {LINE_COLUMNS}"#
    ))
    .bind(a.env_id())
    .bind(customer_id)
    .bind(req.card_id.as_deref().filter(|s| !s.trim().is_empty()))
    .bind(settlement_id)
    .bind(repayment_id)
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

    // The new line's sweep settings copy from the CATALOG: the customer's
    // list renders every source with its label, and toggling is a single
    // UPDATE rather than a 404-then-create hop. Each source starts enabled or
    // disabled exactly as the catalog declares - a deployment that offers a
    // source already participating says so there, and the customer's toggle
    // is the opt-out. The catalog is the deployment's own vocabulary when it
    // declared one, and the built-in pair otherwise, which declares every
    // source disabled. A catalog row here never duplicates: the line was just
    // created, so the UNIQUE (line_id, source) key is fresh.
    let catalog = load_sweep_catalog(&mut tx, a.env_id())
        .await
        .map_err(err_db)?;
    for (source, label, enabled_by_default) in &catalog {
        sqlx::query(
            r#"INSERT INTO credit_sweep_settings
                 (env_id, line_id, source, label, enabled)
               VALUES ($1, $2, $3, $4, $5)"#,
        )
        .bind(a.env_id())
        .bind(row.get::<Uuid, _>("id"))
        .bind(source)
        .bind(label)
        .bind(*enabled_by_default)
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
            "customer_id": customer_id,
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

// ── The live held amount ─────────────────────────────────────────────────

/// The line's denomination and the account the certificate's `held` is read
/// from: the REPAYMENT account, the customer's own, which is the account the
/// authorization switch names when it places a hold.
///
/// It is deliberately not the line's settlement account. After the line's
/// accounts were split, `credit_lines.account_id` became the bank's internal
/// line-of-credit account, one per environment and currency, shared by every
/// line - so its hold figure would be the same for every customer, and a
/// customer's pending authorizations would stop consuming their own limit.
/// One customer's hold reduces that customer's limit and nobody else's.
///
/// The caller owns the transaction and tenant context.
///
/// The repayment account is `Option`: a line written before the binding
/// existed is unbound, and a reading with no repayment account makes the
/// run smaller, never wrong - the certificate's `held` is zero when there is
/// no account to hold against.
pub async fn held_account_for_line(
    conn: &mut sqlx::PgConnection,
    env_id: Uuid,
    line_id: Uuid,
) -> Result<Option<(String, Option<Uuid>)>, (StatusCode, String)> {
    sqlx::query_as(
        "SELECT denomination, repayment_account_id FROM credit_lines WHERE id = $1 AND env_id = $2",
    )
    .bind(line_id)
    .bind(env_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(err_db)
}

/// The bank's day, read from the ledger's business-date cursor.
///
/// The ledger owns the bank's calendar: `GET /v1/business-date` answers the
/// day everything in the bank is booked to. The certificate is issued for
/// that day (one per line per bank day, immutable) and the nightly sweep
/// claims that day - so advancing the bank's day moves the certificate and
/// the sweep with it, with no second clock in this service.
///
/// A ledger that has never closed answers today's date (`established: false`).
/// The read is bounded and fails closed: an unreachable ledger refuses
/// instead of booking a day the bank did not name.
pub(crate) struct BankClock {
    pub today: chrono::NaiveDate,
}

pub(crate) async fn live_bank_clock(
    state: &AppState,
    env_id: Uuid,
) -> Result<BankClock, (StatusCode, String)> {
    let Some(http) = state.config.ledger_http.as_ref() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "lending ledger transport unavailable - workload certificate not minted".into(),
        ));
    };
    let url = format!(
        "{}/v1/business-date",
        state.config.sentin8_ledger_url.trim_end_matches('/')
    );
    let request = crate::handlers::with_tenant(http.get(&url), env_id);
    let body = match tokio::time::timeout(std::time::Duration::from_secs(3), request.send()).await {
        Ok(Ok(resp)) if resp.status().is_success() => resp,
        Ok(Ok(resp)) => {
            return Err((
                StatusCode::BAD_GATEWAY,
                format!("ledger refused the business-date read: {}", resp.status()),
            ))
        }
        Ok(Err(e)) => {
            return Err((
                StatusCode::BAD_GATEWAY,
                format!("ledger unreachable for the business date: {e}"),
            ))
        }
        Err(_) => {
            return Err((
                StatusCode::GATEWAY_TIMEOUT,
                "ledger did not answer the business date in time".into(),
            ))
        }
    };
    let parsed: serde_json::Value = body.json().await.map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            format!("ledger business-date answer unreadable: {e}"),
        )
    })?;
    let today: chrono::NaiveDate = parsed
        .get("business_date")
        .and_then(|v| v.as_str())
        .and_then(|s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        .ok_or_else(|| {
            (
                StatusCode::BAD_GATEWAY,
                "ledger answer carried no business date".to_string(),
            )
        })?;
    Ok(BankClock { today })
}

/// Publish the arranged facility a line's headroom gives its repayment
/// account: the account may hold against the facility beyond its own balance.
///
/// `facility = limit - drawn` for the day's certificate - the credit the
/// line grants the customer, independent of the holds already placed (the
/// ledger subtracts its own active holds from `balance + facility`). A line
/// with no certificate or no repayment account publishes nothing; a line
/// whose ledger refuses is an error the caller surfaces, never a silent skip.
///
/// Bounded and idempotent on the ledger side: the latest publication wins.
pub(crate) async fn publish_facility(
    state: &AppState,
    env_id: Uuid,
    repayment_account: Uuid,
    denomination: &str,
    facility: Decimal,
) -> Result<(), (StatusCode, String)> {
    let Some(http) = state.config.ledger_http.as_ref() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "lending ledger transport unavailable - workload certificate not minted".into(),
        ));
    };
    let url = format!(
        "{}/v1/accounts/{}/facility",
        state.config.sentin8_ledger_url.trim_end_matches('/'),
        repayment_account
    );
    let body = serde_json::json!({
        "denomination": denomination,
        "amount": facility.max(Decimal::ZERO).to_string(),
    });
    let request = crate::handlers::with_tenant(http.put(&url).json(&body), env_id);
    match tokio::time::timeout(std::time::Duration::from_secs(3), request.send()).await {
        Ok(Ok(resp)) if resp.status().is_success() => Ok(()),
        Ok(Ok(resp)) => Err((
            StatusCode::BAD_GATEWAY,
            format!("ledger refused the facility publication: {}", resp.status()),
        )),
        Ok(Err(e)) => Err((
            StatusCode::BAD_GATEWAY,
            format!("ledger unreachable for the facility publication: {e}"),
        )),
        Err(_) => Err((
            StatusCode::GATEWAY_TIMEOUT,
            "ledger did not answer the facility publication in time".into(),
        )),
    }
}

/// The line's live drawn figure: its posted draws less what has been repaid
/// against them. A decision counts what has settled, never what was approved.
/// The caller owns the transaction and tenant context.
async fn live_drawn(
    conn: &mut sqlx::PgConnection,
    env_id: Uuid,
    line_id: Uuid,
) -> Result<Decimal, (StatusCode, String)> {
    let drawn: Decimal = sqlx::query_scalar(
        r#"SELECT COALESCE(SUM(d.drawn_amount), 0)
             FROM credit_decisions d
            WHERE d.line_id = $1 AND d.env_id = $2 AND d.draw_posting_id IS NOT NULL"#,
    )
    .bind(line_id)
    .bind(env_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(err_db)?;
    let repaid: Decimal = sqlx::query_scalar(
        r#"SELECT COALESCE(SUM(a.amount), 0)
             FROM credit_repayment_allocations a
             JOIN credit_repayments r ON r.id = a.repayment_id
            WHERE r.line_id = $1 AND r.env_id = $2"#,
    )
    .bind(line_id)
    .bind(env_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(err_db)?;
    // A draw can never be repaid past what was drawn, so the figure is never
    // negative; the allocation rules guarantee it and the floor is the guard.
    Ok((drawn - repaid).max(Decimal::ZERO))
}

/// Refresh the arranged facility a line publishes on its repayment account:
/// the day's limit less what is live drawn (`limit - drawn`).
///
/// The facility is the credit the ledger lets a hold reserve beyond the
/// account's own balance. It follows every event that moves `drawn` - a
/// certificate issued, a draw posted, a repayment recorded - so the ledger's
/// figure tracks the certificate's headroom without a caller doing the
/// arithmetic. A line with no certificate, no repayment account or an
/// unreachable ledger is logged and skipped: the ledger's check would refuse
/// a hold beyond the last published facility, never approve beyond it.
pub(crate) async fn refresh_facility(state: &AppState, env_id: Uuid, line_id: Uuid) {
    let mut conn = match state.pool.begin().await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(line_id = %line_id, error = %e, "facility refresh: no connection");
            return;
        }
    };
    set_tenant_context(&mut conn, env_id).await;
    let account: Option<Uuid> = sqlx::query_scalar(
        "SELECT repayment_account_id FROM credit_lines WHERE id = $1 AND env_id = $2",
    )
    .bind(line_id)
    .bind(env_id)
    .fetch_optional(&mut *conn)
    .await
    .ok()
    .flatten();
    let Some(account) = account else {
        return;
    };
    let row = sqlx::query(
        r#"SELECT credit_limit, as_of
             FROM borrowing_base_certificates
            WHERE line_id = $1 AND env_id = $2
            ORDER BY as_of DESC LIMIT 1"#,
    )
    .bind(line_id)
    .bind(env_id)
    .fetch_optional(&mut *conn)
    .await
    .ok()
    .flatten();
    let Some(row) = row else {
        return;
    };
    let credit_limit: Decimal = row.get("credit_limit");
    let (denomination, drawn) = {
        let denom: String = sqlx::query_scalar(
            "SELECT denomination FROM credit_lines WHERE id = $1 AND env_id = $2",
        )
        .bind(line_id)
        .bind(env_id)
        .fetch_one(&mut *conn)
        .await
        .unwrap_or_default();
        let drawn = live_drawn(&mut conn, env_id, line_id)
            .await
            .unwrap_or(credit_limit);
        (denom, drawn)
    };
    let _ = conn.commit().await;
    let facility = (credit_limit - drawn).max(Decimal::ZERO);
    if let Err((_, reason)) =
        publish_facility(state, env_id, account, &denomination, facility).await
    {
        tracing::warn!(line_id = %line_id, error = %reason, "facility refresh failed");
    }
}

/// Read the live held amount on an account from the ledger.
///
/// The certificate's `held` is the ledger's figure, not yesterday's: a
/// hold that expired or was released must free the limit on the next
/// recompute without anyone correcting a number. The read is bounded and
/// fails closed - an unreachable ledger refuses the recompute rather than
/// letting a stale figure stand in for a live one.
async fn live_held(
    state: &AppState,
    env_id: Uuid,
    account_id: Uuid,
    denomination: &str,
) -> Result<Decimal, (StatusCode, String)> {
    let Some(http) = state.config.ledger_http.as_ref() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "lending ledger transport unavailable - workload certificate not minted".into(),
        ));
    };
    // A denomination is an ISO 4217 code (ASCII letters), so it needs no
    // encoding in a query string.
    let url = format!(
        "{}/v1/accounts/{}/availability?denomination={}",
        state.config.sentin8_ledger_url.trim_end_matches('/'),
        account_id,
        denomination
    );
    let request = http.get(&url);
    // Pin the tenant explicitly: a workload transport carries none.
    let request = crate::handlers::with_tenant(request, env_id);
    let body = match tokio::time::timeout(std::time::Duration::from_secs(3), request.send()).await {
        Ok(Ok(resp)) if resp.status().is_success() => resp,
        Ok(Ok(resp)) => {
            return Err((
                StatusCode::BAD_GATEWAY,
                format!("ledger refused the availability read: {}", resp.status()),
            ))
        }
        Ok(Err(e)) => {
            return Err((
                StatusCode::BAD_GATEWAY,
                format!("ledger unreachable for the held amount: {e}"),
            ))
        }
        Err(_) => {
            return Err((
                StatusCode::GATEWAY_TIMEOUT,
                "ledger did not answer the held amount in time".into(),
            ))
        }
    };
    let parsed: serde_json::Value = body.json().await.map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            format!("ledger answer unreadable: {e}"),
        )
    })?;
    parsed
        .get("held")
        .and_then(|v| {
            v.as_str()
                .map(|s| s.to_string())
                .or_else(|| Some(v.to_string()))
        })
        .and_then(|s| rust_decimal::prelude::FromStr::from_str(&s).ok())
        .ok_or_else(|| {
            (
                StatusCode::BAD_GATEWAY,
                "ledger answer carried no held amount".to_string(),
            )
        })
}

/// One repayment place, as the ledger's funding-places read ranks it: an
/// account the customer owns, what it can give now, and the rate it earns.
#[derive(Debug, Clone)]
pub(crate) struct SweepPlace {
    pub account_id: Uuid,
    pub available: Decimal,
}

/// Read the customer's repayment places from the ledger, ranked lowest yield
/// first.
///
/// The ledger owns the rate rules: a place whose rate is unknown or stale, a
/// locked deposit and an empty account are left out there, and the order is
/// applied there too. Lending never re-orders and never infers a rate.
/// `include_target` is true because the line's repayment account is one of
/// the customer's places.
pub(crate) async fn live_sweep_places(
    state: &AppState,
    env_id: Uuid,
    target_account: Uuid,
    order: &str,
    max_rate_age_hours: i64,
    shortfall: Decimal,
) -> Result<Vec<SweepPlace>, (StatusCode, String)> {
    let Some(http) = state.config.ledger_http.as_ref() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "lending ledger transport unavailable - workload certificate not minted".into(),
        ));
    };
    let url = format!(
        "{}/v1/accounts/{}/funding-places?order={}&include_target=true&max_rate_age_hours={}&shortfall={}",
        state.config.sentin8_ledger_url.trim_end_matches('/'),
        target_account,
        order,
        max_rate_age_hours,
        shortfall
    );
    let request = http.get(&url);
    let request = crate::handlers::with_tenant(request, env_id);
    let body = match tokio::time::timeout(std::time::Duration::from_secs(3), request.send()).await {
        Ok(Ok(resp)) if resp.status().is_success() => resp,
        Ok(Ok(resp)) => {
            return Err((
                StatusCode::BAD_GATEWAY,
                format!("ledger refused the funding places read: {}", resp.status()),
            ))
        }
        Ok(Err(e)) => {
            return Err((
                StatusCode::BAD_GATEWAY,
                format!("ledger unreachable for the funding places: {e}"),
            ))
        }
        Err(_) => {
            return Err((
                StatusCode::GATEWAY_TIMEOUT,
                "ledger did not answer the funding places in time".into(),
            ))
        }
    };
    let parsed: serde_json::Value = body.json().await.map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            format!("ledger funding-places answer unreadable: {e}"),
        )
    })?;
    let places: Vec<SweepPlace> = parsed
        .get("places")
        .and_then(|p| p.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|p| {
                    let account_id = p
                        .get("account_id")
                        .and_then(|v| v.as_str())
                        .and_then(|s| Uuid::parse_str(s).ok())?;
                    let available = p.get("available").and_then(|v| {
                        v.as_str()
                            .and_then(|s| s.parse::<Decimal>().ok())
                            .or_else(|| v.as_f64().and_then(|f| Decimal::try_from(f).ok()))
                    })?;
                    Some(SweepPlace {
                        account_id,
                        available,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(places)
}

/// What the ledger says an account is and the facts needed to validate a
/// line's two accounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountKind {
    /// An account owned by a bank customer.
    Customer,
    /// An internal account owned by the bank.
    Internal,
}

/// An account as the ledger reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerAccount {
    /// Whether this is a customer account or an internal bank account.
    pub kind: AccountKind,
    /// Whether the ledger matched the requested customer identity.
    pub owner_matches: bool,
    /// Ledger product type, when the account belongs to a product.
    pub product_type: Option<String>,
    /// The ledger's current account status.
    pub status: String,
    /// The account's denomination.
    pub denomination: String,
}

/// Decide whether an account the ledger reported may settle a line
/// (DESIGN.md invariant 17). Only the bank's own internal account may. An
/// account the ledger did not find is refused with the same answer as a
/// wrong one, so the reply says nothing about which accounts exist.
pub fn accept_settlement_account(
    reported: &Option<LedgerAccount>,
    denomination: &str,
) -> Result<(), (StatusCode, String)> {
    match reported {
        Some(account)
            if account.kind == AccountKind::Internal
                && account.product_type.as_deref() == Some("line_of_credit_account")
                && account.status == "active"
                && account.denomination == denomination =>
        {
            Ok(())
        }
        Some(LedgerAccount {
            kind: AccountKind::Internal,
            ..
        }) => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "the settlement account must be an active line-of-credit account in the line's denomination".into(),
        )),
        Some(LedgerAccount {
            kind: AccountKind::Customer,
            ..
        }) => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "the settlement account must be the bank's own, not a customer's".into(),
        )),
        None => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "the settlement account is not known to the ledger".into(),
        )),
    }
}

/// Decide whether an account the ledger reported may repay a line for a
/// customer (DESIGN.md invariant 18). It must be a customer account this
/// customer owns, and it must never be the line's settlement account: a
/// repayment taken from an account that is not theirs is a debit they
/// never authorised.
pub fn accept_repayment_account(
    repayment_account_id: Uuid,
    settlement_account_id: Uuid,
    denomination: &str,
    reported: &Option<LedgerAccount>,
) -> Result<(), (StatusCode, String)> {
    if repayment_account_id == settlement_account_id {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "the repayment account must not be the settlement account".into(),
        ));
    }
    match reported {
        Some(account)
            if account.kind == AccountKind::Customer
                && account.status == "active"
                && account.denomination == denomination
                && account.owner_matches =>
        {
            Ok(())
        }
        Some(account) if account.kind == AccountKind::Customer && !account.owner_matches => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "the repayment account must be this customer's own account".into(),
        )),
        Some(LedgerAccount {
            kind: AccountKind::Customer,
            ..
        }) => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "the repayment account must be active and use the line's denomination".into(),
        )),
        Some(LedgerAccount {
            kind: AccountKind::Internal,
            ..
        }) => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "the repayment account must be a customer's account, not the bank's".into(),
        )),
        None => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "the repayment account is not known to the ledger".into(),
        )),
    }
}

/// Resolve the bank-owned settlement account for a line from the ledger's
/// internal-account API. The request never supplies an account id. Exactly
/// one active account of the product type and denomination must exist.
pub fn select_settlement_account(
    accounts: &[serde_json::Value],
    denomination: &str,
) -> Result<(Uuid, LedgerAccount), (StatusCode, String)> {
    let matching: Vec<_> = accounts
        .iter()
        .filter(|account| {
            account.get("product_type").and_then(|v| v.as_str()) == Some("line_of_credit_account")
                && account.get("denomination").and_then(|v| v.as_str()) == Some(denomination)
                && account.get("status").and_then(|v| v.as_str()) == Some("active")
        })
        .collect();
    if matching.len() != 1 {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "the ledger must have exactly one active line-of-credit account for this denomination"
                .into(),
        ));
    }
    let account = matching[0];
    let id = account
        .get("id")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| {
            (
                StatusCode::BAD_GATEWAY,
                "ledger settlement account carried an invalid id".to_string(),
            )
        })?;
    Ok((
        id,
        LedgerAccount {
            kind: AccountKind::Internal,
            owner_matches: false,
            product_type: Some("line_of_credit_account".into()),
            status: "active".into(),
            denomination: denomination.to_string(),
        },
    ))
}

async fn live_settlement_account(
    state: &AppState,
    env_id: Uuid,
    denomination: &str,
) -> Result<(Uuid, LedgerAccount), (StatusCode, String)> {
    let Some(http) = state.config.ledger_http.as_ref() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "lending ledger transport unavailable - workload certificate not minted".into(),
        ));
    };
    let url = format!(
        "{}/v1/internal-accounts?product_type=line_of_credit_account",
        state.config.sentin8_ledger_url.trim_end_matches('/')
    );
    let request = http.get(&url);
    let request = crate::handlers::with_tenant(request, env_id);
    let response =
        match tokio::time::timeout(std::time::Duration::from_secs(3), request.send()).await {
            Ok(Ok(response)) if response.status().is_success() => response,
            Ok(Ok(response)) => {
                return Err((
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "ledger refused the settlement-account read: {}",
                        response.status()
                    ),
                ))
            }
            Ok(Err(e)) => {
                return Err((
                    StatusCode::BAD_GATEWAY,
                    format!("ledger unreachable for the settlement-account read: {e}"),
                ))
            }
            Err(_) => {
                return Err((
                    StatusCode::GATEWAY_TIMEOUT,
                    "ledger did not answer the settlement-account read in time".into(),
                ))
            }
        };
    let parsed: serde_json::Value = response.json().await.map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            format!("ledger settlement-account answer unreadable: {e}"),
        )
    })?;
    let accounts = parsed.as_array().ok_or_else(|| {
        (
            StatusCode::BAD_GATEWAY,
            "ledger settlement-account answer was not a list".to_string(),
        )
    })?;
    select_settlement_account(accounts, denomination)
}

/// Ask the ledger what an account is. The ledger owns its tables, so this
/// is a read of its public API and never of its schema (DESIGN.md invariant
/// 17). An account the ledger does not know, or does not answer for this
/// environment, is `None`: a caller naming such an account is refused as
/// naming no account at all, which tells them nothing about accounts that
/// may exist elsewhere.
pub(crate) async fn live_account(
    state: &AppState,
    env_id: Uuid,
    account_id: Uuid,
    customer_id: Option<Uuid>,
    auth_user_id: Option<Uuid>,
) -> Result<Option<LedgerAccount>, (StatusCode, String)> {
    let Some(http) = state.config.ledger_http.as_ref() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "lending ledger transport unavailable - workload certificate not minted".into(),
        ));
    };
    let url = format!(
        "{}/v1/accounts/{}/owner-match",
        state.config.sentin8_ledger_url.trim_end_matches('/'),
        account_id
    );
    let request = http.post(&url).json(&serde_json::json!({
        "customer_id": customer_id,
        "auth_user_id": auth_user_id,
    }));
    // Pin the tenant explicitly: a workload transport carries none.
    let request = crate::handlers::with_tenant(request, env_id);
    let resp = match tokio::time::timeout(std::time::Duration::from_secs(3), request.send()).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(e)) => {
            return Err((
                StatusCode::BAD_GATEWAY,
                format!("ledger unreachable for the account owner check: {e}"),
            ))
        }
        Err(_) => {
            return Err((
                StatusCode::GATEWAY_TIMEOUT,
                "ledger did not answer the account owner check in time".into(),
            ))
        }
    };
    if resp.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !resp.status().is_success() {
        return Err((
            StatusCode::BAD_GATEWAY,
            format!("ledger refused the account owner check: {}", resp.status()),
        ));
    }
    let parsed: serde_json::Value = resp.json().await.map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            format!("ledger owner-check answer unreadable: {e}"),
        )
    })?;
    let Some(account_type) = parsed.get("account_type").and_then(|v| v.as_str()) else {
        return Ok(None);
    };
    let owner_matches = parsed
        .get("matches")
        .and_then(|v| v.as_bool())
        .ok_or_else(|| {
            (
                StatusCode::BAD_GATEWAY,
                "ledger owner-check answer carried no match result".to_string(),
            )
        })?;
    let kind = match account_type {
        "customer" => AccountKind::Customer,
        "internal" => AccountKind::Internal,
        other => {
            return Err((
                StatusCode::BAD_GATEWAY,
                format!("ledger named an account type lending does not know: {other}"),
            ))
        }
    };
    let product_type = parsed
        .get("product_type")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let status = parsed
        .get("status")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            (
                StatusCode::BAD_GATEWAY,
                "ledger answer carried no account status".to_string(),
            )
        })?
        .to_string();
    let denomination = parsed
        .get("denomination")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            (
                StatusCode::BAD_GATEWAY,
                "ledger answer carried no account denomination".to_string(),
            )
        })?
        .to_string();
    Ok(Some(LedgerAccount {
        kind,
        owner_matches,
        product_type,
        status,
        denomination,
    }))
}

// ── Certificates ─────────────────────────────────────────────────────────

fn row_to_certificate(r: &sqlx::postgres::PgRow) -> CertificateResponse {
    let as_of: chrono::NaiveDate = r.get("as_of");
    CertificateResponse {
        id: r.get("id"),
        line_id: r.get("line_id"),
        as_of,
        // The nightly schedule issues one certificate per line per day, so
        // the next is due the following day. Derived, never stored: a second
        // date column would be a second truth.
        next_as_of: as_of + chrono::Duration::days(1),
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
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:certificates:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    // A customer reads only their own certificate. The guard runs BEFORE
    // the certificate is read: the "no certificate yet" answer below would
    // otherwise tell a caller that someone else's line exists.
    owned_line(&mut conn, &a, id, a.env_id()).await?;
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
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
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
    let env_id = resolve_target_env(&a, &headers, &teq).await?;
    let mut tx = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, env_id).await;
    // A customer may recompute only their own line; the nightly sweep, which
    // presents a service token, names any line. Another customer's is not
    // found.
    owned_line(&mut tx, &a, id, env_id).await?;
    let certificate = issue_certificate(&state, &mut tx, env_id, id).await?;
    tx.commit().await.map_err(err_db)?;
    Ok(Json(certificate))
}

/// Issue today's certificate for one line.
///
/// Shared by the on-demand recompute and the nightly certificate schedule,
/// so the certificate a customer sees is computed by exactly one function.
/// The caller owns the transaction and the tenant context; this never
/// commits.
///
/// Idempotent per (line, day): a certificate already issued that day is
/// returned unchanged and no second `certificate:issued` event is emitted.
pub(crate) async fn issue_certificate(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    env_id: Uuid,
    id: Uuid,
) -> Result<CertificateResponse, (StatusCode, String)> {
    // The line must exist and be open. The repayment account is the
    // customer's own: it is where the authorization switch places the hold
    // that the certificate's `held` reads.
    let Some((denomination, repayment_account)) = held_account_for_line(conn, env_id, id).await?
    else {
        return Err((StatusCode::NOT_FOUND, format!("line {id} not found")));
    };

    // The bank's day and instant: the ledger owns the calendar. The
    // certificate is issued for the bank's day (immutable per line per bank
    // day) and the staleness window is measured on the bank's instant, so
    // advancing the bank's day moves the certificate with it.
    let clock = live_bank_clock(state, env_id).await?;

    // The active policy. An env with no active policy cannot recompute -
    // an invented ladder is the plausible-but-wrong failure mode.
    let policy_row = sqlx::query(
        "SELECT id, parameters FROM credit_ltv_policies WHERE env_id = $1 AND status = 'active' LIMIT 1",
    )
    .bind(env_id)
    .fetch_optional(&mut *conn)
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
    // against the policy's stale window. The encumbrance rides the reading,
    // so a prior charge ages exactly like the value it is deducted from.
    // A property link counts only while its charge is REGISTERED: a second
    // charge that is pending, released, or never registered secures nothing,
    // so a property reading contributes zero (DESIGN.md "The registered
    // charge").
    let reading_rows = sqlx::query(
        r#"SELECT DISTINCT ON (l.id) l.source_kind, v.value,
                  COALESCE(v.confidence_low, v.value) AS effective_value,
                  v.encumbrance,
                  v.observed_at
             FROM credit_collateral_links l
             JOIN credit_collateral_valuations v ON v.link_id = l.id
            WHERE l.env_id = $1 AND l.line_id = $2
              AND (l.source_kind <> 'property' OR l.lien_registration = 'registered')
            ORDER BY l.id, v.observed_at DESC"#,
    )
    .bind(env_id)
    .bind(id)
    .fetch_all(&mut *conn)
    .await
    .map_err(err_db)?;
    // Freshness is the reading's real age against the policy's window: an
    // observation is evidence for a day of wall time. The BANK's day governs
    // which certificate day is issued (one per line per business day), not
    // how old a price is - advancing the bank's day re-prices the limit with
    // the readings the bank holds, it does not make them stale.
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
                encumbrance: r.get("encumbrance"),
                fresh: observed >= stale_cutoff,
            }
        })
        .collect();

    // Held and drawn are LIVE figures, never yesterday's carried forward
    // (DESIGN.md "Held and drawn are live"). `held` is what the ledger
    // reports on the account the authorization switch holds against - the
    // line's repayment account, the customer's own - so an expired or
    // released hold frees the limit on the next recompute with no one
    // editing a number. It is never read from the line's settlement
    // account: that account is the bank's and is shared by every line, so
    // its hold figure says nothing about one customer. The read fails
    // closed: an unreachable ledger refuses the recompute rather than
    // letting a stale figure stand in.
    //
    // `drawn` is the sum of the line's POSTED draws LESS what has been repaid
    // against them, not its approved decisions. A decision is drawn for what
    // settled, which can be less than it approved, so summing approvals would
    // overstate the figure. A draw is counted only once its posting is
    // recorded: a draw claimed but not yet posted has moved no money and must
    // not consume the limit. A repayment is subtracted only once ITS posting
    // is recorded too, so a repayment the ledger refused restores nothing
    // (DESIGN.md invariant 13): the money has to have come back.
    // A line with no repayment account (written before the binding existed)
    // holds against nothing: the ledger is not asked, and the figure is zero.
    let held = match repayment_account {
        Some(account) => live_held(state, env_id, account, &denomination).await?,
        None => Decimal::ZERO,
    };
    let drawn = live_drawn(conn, env_id, id).await?;

    let computed: ComputedCertificate =
        borrowing_base::compute_certificate(&policy, &readings, drawn, held)
            .map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))?;

    let today = clock.today;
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
    .fetch_one(&mut *conn)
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
            .fetch_one(&mut *conn)
            .await
            .map_err(err_db)?;
            // The day's certificate already exists; the facility still
            // follows the line's headroom (a draw or repayment may have
            // moved `drawn` since it was issued).
            let certificate = row_to_certificate(&existing);
            let facility = (certificate.credit_limit - certificate.drawn).max(Decimal::ZERO);
            if let Some(account) = repayment_account {
                if let Err((_, reason)) =
                    publish_facility(state, env_id, account, &denomination, facility).await
                {
                    tracing::warn!(line_id = %id, error = %reason, "facility publication failed; the certificate stands");
                }
            }
            return Ok(certificate);
        }
        Err(e) => return Err(err_db(e)),
    };

    sentin8::bus::outbox::insert_outbox_row(
        &mut *conn,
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
    // Publish the line's headroom as the arranged facility on its repayment
    // account: the account may hold against the facility beyond its own
    // balance. The figure is the day's credit limit less what is drawn -
    // credit, independent of holds (the ledger subtracts its own active
    // holds from `balance + facility`). A line with no repayment account
    // publishes nothing. The publication is bounded; a refusal is logged
    // and the certificate still stands, because the certificate is the
    // day's truth and the facility is a projection of it.
    if let Some(account) = repayment_account {
        let facility = (computed.credit_limit - computed.drawn).max(Decimal::ZERO);
        if let Err((_, reason)) =
            publish_facility(state, env_id, account, &denomination, facility).await
        {
            tracing::warn!(line_id = %id, error = %reason, "facility publication failed; the certificate stands");
        }
    }

    Ok(row_to_certificate(&row))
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
///
/// The second tranche is keyed `collateral`, not by a security class: the
/// engine serves a line backed by securities, a line backed by home equity,
/// and a combined line from the same certificate, so a purchase's attribution
/// names what it draws on rather than a class this line may not hold.
pub fn tranches_for(certificate: &ComputedCertificate) -> Vec<Tranche> {
    vec![
        Tranche {
            key: "grace".into(),
            remaining: Decimal::from(GRACE_TRANCHE),
        },
        Tranche {
            key: "collateral".into(),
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
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    let env_id = resolve_target_env(&a, &headers, &teq).await?;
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

    // The line (frozen state) and today's certificate. The decision is priced
    // on the day's letter; the reservation that consumes the limit is the
    // ledger hold the switch places against the line's facility, so a second
    // authorization sees the first's reservation there.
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

// ── Capture and the draw ─────────────────────────────────────────────────

/// A request to record the hold an approved decision reserved. The switch
/// places the hold after this service answers, so the reference lands on
/// the decision in a second, narrow step rather than being guessed at the
/// moment of the decision.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RecordHoldRequest {
    /// The ledger hold that reserves the approved amount.
    pub hold_id: String,
}

/// `POST /v1/authorisations/{id}/hold` - record the hold an approved
/// decision reserved.
///
/// A declined decision reserved nothing, so it cannot carry a hold. A
/// decision that already carries one keeps the hold it has: the first
/// confirmed hold is the reservation, and a later one would be a second
/// reservation nobody asked for.
#[utoipa::path(
    post,
    path = "/v1/authorisations/{id}/hold",
    params(("id" = Uuid, Path, description = "Decision id")),
    request_body = RecordHoldRequest,
    responses(
        (status = 200, description = "The decision with its hold", body = AuthorisationResponse),
        (status = 403, description = "Missing bank8:lending:credit:decisions:write"),
        (status = 404, description = "Decision not found"),
        (status = 409, description = "The decision is declined or already carries a hold"),
    ),
    security(("bank8:lending:credit:decisions:write" = [])),
    tag = "decisions",
)]
pub async fn record_decision_hold(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(teq): Query<TargetEnvQuery>,
    Json(req): Json<RecordHoldRequest>,
) -> Result<Json<AuthorisationResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:decisions:write"),
    )
    .await?;
    let env_id = resolve_target_env(&a, &headers, &teq).await?;
    let hold_id = req.hold_id.trim();
    if hold_id.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "hold_id is required".into(),
        ));
    }

    let mut tx = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, env_id).await;

    let row = sqlx::query(
        r#"UPDATE credit_decisions
              SET hold_id = $3
            WHERE id = $1 AND env_id = $2 AND outcome <> 'decline' AND hold_id IS NULL
            RETURNING id, line_id, external_ref, outcome, approved_amount, tranche,
                      decline_reason, certificate_id, latency_ms"#,
    )
    .bind(id)
    .bind(env_id)
    .bind(hold_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(err_db)?;
    let Some(row) = row else {
        // Distinguish "no such decision" from "it cannot carry a hold".
        let outcome: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT outcome, hold_id FROM credit_decisions WHERE id = $1 AND env_id = $2",
        )
        .bind(id)
        .bind(env_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(err_db)?;
        tx.commit().await.map_err(err_db)?;
        return match outcome {
            None => Err((StatusCode::NOT_FOUND, format!("decision {id} not found"))),
            Some((outcome, Some(_))) => Err((
                StatusCode::CONFLICT,
                format!("the decision already carries a hold ({outcome})"),
            )),
            Some((outcome, None)) => Err((
                StatusCode::CONFLICT,
                format!("the decision is '{outcome}' and reserved nothing"),
            )),
        };
    };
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

// ── Capture and the draw ─────────────────────────────────────────────────

/// A presentment of an approved decision: the purchase settled, for this
/// amount, into the acquirer's settlement account.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CaptureDecisionRequest {
    /// The amount that actually settled, which must sit inside the decision.
    pub settled_amount: Decimal,
    /// The acquirer's settlement account the draw lands in. A card draw funds
    /// the customer's purchase, so the money is owed to the party that
    /// presented it, not to the customer.
    pub destination_account_id: Uuid,
    /// The acquirer's reference for this presentment, and the ledger's
    /// idempotency key: a re-send finds the posting rather than posting twice.
    #[serde(default)]
    pub capture_ref: Option<String>,
}

/// The draw a capture produced.
#[derive(Debug, Serialize, ToSchema)]
pub struct CaptureDecisionResponse {
    pub decision_id: Uuid,
    pub line_id: Uuid,
    pub certificate_id: Uuid,
    pub drawn_amount: Decimal,
    pub draw_posting_id: Uuid,
}

/// `POST /v1/authorisations/{id}/capture` - turn an approved decision into
/// a draw.
///
/// The draw is claimed on the decision BEFORE the money moves, with a
/// guarded update that admits one draw per decision, and the posting is
/// recorded afterwards. A capture retried after a crash therefore finds
/// the claim and answers with the recorded draw instead of posting twice;
/// the ledger's own idempotency backs the same guarantee on its side.
#[utoipa::path(
    post,
    path = "/v1/authorisations/{id}/capture",
    params(("id" = Uuid, Path, description = "Decision id")),
    request_body = CaptureDecisionRequest,
    responses(
        (status = 200, description = "The draw", body = CaptureDecisionResponse),
        (status = 403, description = "Missing bank8:lending:credit:decisions:write"),
        (status = 404, description = "Decision not found"),
        (status = 409, description = "The decision cannot be drawn, or the amount is outside it"),
        (status = 503, description = "The ledger transport is unavailable; nothing was drawn"),
    ),
    security(("bank8:lending:credit:decisions:write" = [])),
    tag = "decisions",
)]
pub async fn capture_decision(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(teq): Query<TargetEnvQuery>,
    Json(req): Json<CaptureDecisionRequest>,
) -> Result<Json<CaptureDecisionResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:decisions:write"),
    )
    .await?;
    let env_id = resolve_target_env(&a, &headers, &teq).await?;

    // Read the decision and its line. The database is released before the
    // ledger is called.
    let found = {
        let mut tx = state.pool.begin().await.map_err(err_db)?;
        set_tenant_context(&mut tx, env_id).await;
        let row = sqlx::query(
            r#"SELECT d.id, d.line_id, d.certificate_id, d.outcome, d.approved_amount,
                      d.drawn_amount, d.draw_posting_id, l.account_id, l.denomination
                 FROM credit_decisions d
                 JOIN credit_lines l ON l.id = d.line_id AND l.env_id = d.env_id
                WHERE d.id = $1 AND d.env_id = $2"#,
        )
        .bind(id)
        .bind(env_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(err_db)?;
        tx.commit().await.map_err(err_db)?;
        row
    };
    let Some(row) = found else {
        return Err((StatusCode::NOT_FOUND, format!("decision {id} not found")));
    };

    // A decision already drawn answers with its draw: the capture is
    // idempotent per decision.
    if let (Some(drawn), Some(posting)) = (
        row.get::<Option<Decimal>, _>("drawn_amount"),
        row.get::<Option<Uuid>, _>("draw_posting_id"),
    ) {
        return Ok(Json(CaptureDecisionResponse {
            decision_id: id,
            line_id: row.get("line_id"),
            certificate_id: row.get("certificate_id"),
            drawn_amount: drawn,
            draw_posting_id: posting,
        }));
    }

    // The rules: only an approved decision, for an amount inside it.
    let verdict = crate::borrowing_base::verify_capture(
        row.get::<String, _>("outcome").as_str(),
        row.get("approved_amount"),
        req.settled_amount,
    );
    let amount = match verdict {
        crate::borrowing_base::DrawVerdict::Draw { amount } => amount,
        crate::borrowing_base::DrawVerdict::NotApproved => {
            return Err((
                StatusCode::CONFLICT,
                "the decision has nothing to draw".into(),
            ))
        }
        crate::borrowing_base::DrawVerdict::SettledOutsideDecision => {
            return Err((
                StatusCode::CONFLICT,
                "the settled amount is outside what the decision approved".into(),
            ))
        }
    };

    // The source of funds is never taken from the request: it is the
    // line's own funding account, bound when the line opened. Only the
    // destination (the acquirer's settlement account) is the caller's to name.
    //
    // A line written before the binding existed has no funding account, so
    // there is nowhere for the draw to post from: refuse it as a conflict
    // rather than decoding NULL into a Uuid (which panics) or quietly
    // picking an account.
    let Some(account_id) = row.get::<Option<Uuid>, _>("account_id") else {
        return Err((
            StatusCode::CONFLICT,
            "the line has no funding account to draw from".into(),
        ));
    };
    let denomination: String = row.get("denomination");

    // Claim the draw BEFORE the money moves. The guard admits one draw per
    // decision; a concurrent capture loses the race and reads the winner.
    let claimed = {
        let mut tx = state.pool.begin().await.map_err(err_db)?;
        set_tenant_context(&mut tx, env_id).await;
        let claimed = sqlx::query(
            r#"UPDATE credit_decisions
                  SET drawn_amount = $3, drawn_at = now()
                WHERE id = $1 AND env_id = $2 AND drawn_at IS NULL
                RETURNING id"#,
        )
        .bind(id)
        .bind(env_id)
        .bind(amount)
        .fetch_optional(&mut *tx)
        .await
        .map_err(err_db)?;
        tx.commit().await.map_err(err_db)?;
        claimed
    };
    if claimed.is_none() {
        return Err((
            StatusCode::CONFLICT,
            "the decision is already being drawn".into(),
        ));
    }

    // Post the draw: the line's funding account to the acquirer's settlement
    // account, which is owed the purchase.
    let idempotency_key = format!(
        "credit-draw:{id}:{}",
        req.capture_ref.as_deref().unwrap_or("capture")
    );
    let posting_id = match crate::handlers::post_to_ledger(
        &state,
        env_id,
        &format!("lending-credit-draw-{id}"),
        &idempotency_key,
        "WITHDRAWAL",
        account_id,
        req.destination_account_id,
        amount,
        &denomination,
        "credit line draw",
    )
    .await
    {
        Ok(posting_id) => posting_id,
        Err((status, reason)) => {
            // The money did not move. Release the claim so the capture can
            // be retried, and surface the ledger's own reason.
            let mut tx = state.pool.begin().await.map_err(err_db)?;
            set_tenant_context(&mut tx, env_id).await;
            sqlx::query(
                "UPDATE credit_decisions SET drawn_amount = NULL, drawn_at = NULL \
                 WHERE id = $1 AND env_id = $2 AND draw_posting_id IS NULL",
            )
            .bind(id)
            .bind(env_id)
            .execute(&mut *tx)
            .await
            .map_err(err_db)?;
            tx.commit().await.map_err(err_db)?;
            return Err((status, reason));
        }
    };

    // Record the posting: the draw is now a settled fact with its evidence.
    {
        let mut tx = state.pool.begin().await.map_err(err_db)?;
        set_tenant_context(&mut tx, env_id).await;
        sqlx::query(
            "UPDATE credit_decisions SET draw_posting_id = $3 WHERE id = $1 AND env_id = $2",
        )
        .bind(id)
        .bind(env_id)
        .bind(posting_id)
        .execute(&mut *tx)
        .await
        .map_err(err_db)?;
        sentin8::bus::outbox::insert_outbox_row(
            &mut *tx,
            env_id,
            "credit",
            "bank8:lending:credit:draw:posted",
            &serde_json::json!({
                "decision_id": id,
                "line_id": row.get::<Uuid, _>("line_id"),
                "amount": amount.to_string(),
                "posting_id": posting_id,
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
    }

    // The draw moved `drawn`: refresh the line's facility so the ledger's
    // hold availability tracks the certificate's remaining headroom.
    refresh_facility(&state, env_id, row.get::<Uuid, _>("line_id")).await;

    Ok(Json(CaptureDecisionResponse {
        decision_id: id,
        line_id: row.get("line_id"),
        certificate_id: row.get("certificate_id"),
        drawn_amount: amount,
        draw_posting_id: posting_id,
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
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:sweeps:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    // A customer reads only their own line; another customer's is not found.
    owned_line(&mut conn, &a, id, a.env_id()).await?;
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

/// `GET /v1/credit-lines/{id}/repayment-status` - the latest customer-safe
/// repayment outcome for this line.
#[utoipa::path(
    get,
    path = "/v1/credit-lines/{id}/repayment-status",
    params(("id" = Uuid, Path, description = "Line id")),
    responses(
        (status = 200, description = "Latest repayment outcome; internal detail is never returned", body = RepaymentStatusResponse),
        (status = 404, description = "Line not found"),
    ),
    security(("bank8:lending:credit:sweeps:read" = [])),
    tag = "sweeps",
)]
pub async fn get_repayment_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<RepaymentStatusResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:sweeps:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    owned_line(&mut conn, &a, id, a.env_id()).await?;
    let row = sqlx::query(
        r#"SELECT l.denomination, r.run_date, r.amount, r.status
             FROM credit_lines l
             LEFT JOIN LATERAL (
                 SELECT run_date, amount, status
                   FROM credit_sweep_runs
                  WHERE line_id = l.id AND env_id = l.env_id
                  ORDER BY run_date DESC
                  LIMIT 1
             ) r ON TRUE
            WHERE l.id = $1 AND l.env_id = $2"#,
    )
    .bind(id)
    .bind(a.env_id())
    .fetch_one(&mut *conn)
    .await
    .map_err(err_db)?;
    conn.commit().await.map_err(err_db)?;
    let amount = row
        .get::<Option<Decimal>, _>("amount")
        .unwrap_or(Decimal::ZERO);
    let outcome =
        repayment_status_outcome(row.get::<Option<String>, _>("status").as_deref(), amount);
    Ok(Json(RepaymentStatusResponse {
        run_date: row.get("run_date"),
        amount,
        denomination: row.get("denomination"),
        outcome,
    }))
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
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:sweeps:write"),
    )
    .await?;
    let mut tx = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, a.env_id()).await;
    // A customer changes only their own line's sources; another customer's
    // line is not found, and the source is left exactly as it was.
    owned_line(&mut tx, &a, id, a.env_id()).await?;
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
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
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
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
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
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:draws:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;
    // A draw is a POSTED draw, at the amount that settled: the customer's
    // list must reconcile with the certificate, which counts the same
    // rows. An approval not yet drawn is a reservation, not a draw, and a
    // draw that settled for less than it approved shows the settled figure.
    // The merchant name rides the decision's event payload (the
    // transparency view's WHERE-did-the-money-go).
    let rows = draws_for_caller(&mut conn, &a, a.env_id()).await?;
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

// ── The sweep run ─────────────────────────────────────────────────────────

/// `POST /v1/internal/schedules/run` - the platform Cron's proxy-back fire.
///
/// Cron posts `{schedule_type, env_id, ...}` here; the handler dispatches on
/// the type to its own sweep and refuses a type it does not know, never
/// running one sweep as another. This is the contract the ticker actually
/// sends (DESIGN.md "The sweep chooses by yield").
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct ScheduleRunRequest {
    #[serde(default)]
    pub schedule_type: Option<String>,
    /// The environment to sweep. Omitted means the caller's own.
    #[serde(default)]
    pub env_id: Option<Uuid>,
}

/// One sweep run for one line, as the run recorded it.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SweepRunResult {
    pub line_id: Uuid,
    /// What the run repaid.
    pub amount: Decimal,
    /// `completed`, `skipped` or `failed`, in the run table's own words.
    pub status: String,
    /// Why the run took what it took, in a sentence a customer can read.
    pub detail: String,
}

/// `running` while the day's run is in flight - the row is claimed at zero
/// with this status and closed with the outcome before the run returns;
/// `completed` when the run repaid or deliberately took nothing; `skipped`
/// when the day's run already existed and nothing was done; `failed` when
/// the money did not move and the ledger's reason is recorded verbatim.
const RUN_RUNNING: &str = "running";
const RUN_COMPLETED: &str = "completed";
const RUN_SKIPPED: &str = "skipped";
const RUN_FAILED: &str = "failed";

/// The schedule type this service answers: the nightly payback sweep.
pub const SWEEP_NIGHTLY_PAYBACK: &str = "nightly_payback_sweep";

/// The schedule type that issues today's certificate for every active line.
pub const SWEEP_NIGHTLY_CERTIFICATE: &str = "nightly_certificate";

/// One line's certificate as the nightly run reported it.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CertificateRunResult {
    pub line_id: Uuid,
    /// `issued`, `skipped` (already issued that day) or `failed`.
    pub status: String,
    /// Why the run issued, skipped or failed, in a sentence a customer can
    /// read. A failure carries no certificate.
    pub detail: String,
}

/// Has today's certificate already been issued for this line?
///
/// The nightly certificate schedule asks this before computing anything: a
/// re-fire of the schedule finds today's certificate and issues nothing, so
/// the day's limit is never recomputed and no second `certificate:issued`
/// event is emitted. The caller owns the transaction and tenant context.
pub async fn certificate_already_issued(
    conn: &mut sqlx::PgConnection,
    env_id: Uuid,
    line_id: Uuid,
    today: chrono::NaiveDate,
) -> Result<bool, (StatusCode, String)> {
    sqlx::query_scalar::<_, bool>(
        r#"SELECT EXISTS (
               SELECT 1 FROM borrowing_base_certificates
                WHERE line_id = $1 AND env_id = $2 AND as_of = $3
           )"#,
    )
    .bind(line_id)
    .bind(env_id)
    .bind(today)
    .fetch_one(&mut *conn)
    .await
    .map_err(err_db)
}

/// Issue today's certificate for every active line in an environment.
///
/// The nightly complement to the payback sweep: the sweep moves money, this
/// issues the limit a decision enforces. Idempotent per (line, day) through
/// the certificate table's own unique key, so a re-fired schedule issues
/// nothing twice and a certificate already issued today is left as it is.
/// One line's failure never stops the others: a line whose ledger read
/// fails is reported failed and gets no certificate rather than one built
/// on a guess.
pub async fn run_nightly_certificate_sweep(
    state: &AppState,
    env_id: Uuid,
) -> Result<Vec<CertificateRunResult>, (StatusCode, String)> {
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut conn, env_id).await;
    let lines: Vec<Uuid> = sqlx::query_scalar(
        r#"SELECT id FROM credit_lines
            WHERE env_id = $1 AND status = 'active'
            ORDER BY created_at"#,
    )
    .bind(env_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(err_db)?;
    conn.commit().await.map_err(err_db)?;

    let today = live_bank_clock(state, env_id).await?.today;
    let mut results = Vec::with_capacity(lines.len());
    for line_id in lines {
        // Is today's certificate already there? A re-fired schedule finds it
        // and issues nothing, so the day's limit is never recomputed twice
        // and a second `certificate:issued` event is never emitted.
        let already: bool = {
            let mut tx = state.pool.begin().await.map_err(err_db)?;
            set_tenant_context(&mut tx, env_id).await;
            let found = certificate_already_issued(&mut tx, env_id, line_id, today).await?;
            tx.commit().await.map_err(err_db)?;
            found
        };
        if already {
            results.push(CertificateRunResult {
                line_id,
                status: RUN_SKIPPED.to_string(),
                detail: "today's certificate is already issued".to_string(),
            });
            continue;
        }

        let issued: Result<CertificateResponse, (StatusCode, String)> = async {
            let mut tx = state.pool.begin().await.map_err(err_db)?;
            set_tenant_context(&mut tx, env_id).await;
            // The service token names any line: no customer ownership guard
            // applies to a scheduled run.
            let certificate = issue_certificate(state, &mut tx, env_id, line_id).await?;
            tx.commit().await.map_err(err_db)?;
            Ok(certificate)
        }
        .await;
        match issued {
            Ok(_) => results.push(CertificateRunResult {
                line_id,
                status: RUN_COMPLETED.to_string(),
                detail: "today's certificate issued".to_string(),
            }),
            // The line vanished between the scan and the issue, or a ledger
            // read failed: reported per line, never thrown, so the rest of
            // the book still gets its certificate.
            Err((_, reason)) => results.push(CertificateRunResult {
                line_id,
                status: RUN_FAILED.to_string(),
                detail: reason,
            }),
        }
    }
    Ok(results)
}

/// How old a rate may be and still choose a repayment. A rate is confirmed
/// when the product's rate changes, so a product whose rate is left alone
/// for a long time is still a true rate; this window is deliberately wide,
/// and a rate older than it is treated as unknown rather than cheap.
const SWEEP_RATE_STALE_AFTER_HOURS: i64 = 24 * 30;

/// Run the nightly payback sweep for every active line in an environment.
///
/// Per line, in the design's order: claim the day's run before any money
/// moves; read the customer's consent and the line's outstanding draws, and
/// take nothing when NO source is enabled; read the repayment account's rate
/// and available balance; take the lowest of what is owed, what has arrived
/// and the customer's cap; post it as a `WITHDRAWAL` into the line's funding
/// account; record it as a repayment and allocate it to the draws it settles.
/// A repayment account whose rate is stale takes nothing and says why.
pub async fn run_nightly_payback_sweep(
    state: &AppState,
    env_id: Uuid,
) -> Result<Vec<SweepRunResult>, (StatusCode, String)> {
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut conn, env_id).await;
    let lines: Vec<(Uuid, Option<Uuid>, Option<Uuid>, String)> = sqlx::query_as(
        r#"SELECT id, account_id, repayment_account_id, denomination
             FROM credit_lines
            WHERE env_id = $1 AND status = 'active'
            ORDER BY created_at"#,
    )
    .bind(env_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(err_db)?;
    conn.commit().await.map_err(err_db)?;

    let mut results = Vec::with_capacity(lines.len());
    for (line_id, funding_account, repayment_account, denomination) in lines {
        // A line with no repayment account (written before the binding
        // existed) takes nothing: a repayment needs a place to come from, and
        // guessing one would spend money the customer never nominated.
        let (Some(funding_account), Some(repayment_account)) = (funding_account, repayment_account)
        else {
            results.push(SweepRunResult {
                line_id,
                amount: Decimal::ZERO,
                status: RUN_SKIPPED.to_string(),
                detail: "the line has no repayment account".to_string(),
            });
            continue;
        };
        let result = sweep_one_line(
            state,
            env_id,
            line_id,
            funding_account,
            repayment_account,
            &denomination,
        )
        .await;
        results.push(result);
    }
    Ok(results)
}

/// Claim the day's run for a line before any money moves.
///
/// Inserts the `(line, day)` row at zero in the `running` status. The unique
/// key admits one run a day: a second fire gets `Ok(None)` - the day was
/// already claimed - and takes nothing. The caller owns nothing here: the
/// transaction and the tenant context are set inside, so a caller cannot read
/// or write these rows without them.
///
/// A database error is returned as `Err`, never mistaken for "already
/// claimed".
pub async fn claim_sweep_day(
    pool: &sqlx::PgPool,
    env_id: Uuid,
    line_id: Uuid,
    today: chrono::NaiveDate,
) -> Result<Option<Uuid>, (StatusCode, String)> {
    let mut tx = pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, env_id).await;
    let claimed: Option<Uuid> = sqlx::query_scalar(
        r#"INSERT INTO credit_sweep_runs (env_id, line_id, run_date, amount, status, detail)
           VALUES ($1, $2, $3, 0, $4, $5)
           ON CONFLICT (line_id, run_date) DO NOTHING
           RETURNING id"#,
    )
    .bind(env_id)
    .bind(line_id)
    .bind(today)
    .bind(RUN_RUNNING)
    .bind("claimed before any money moved")
    .fetch_optional(&mut *tx)
    .await
    .map_err(err_db)?;
    tx.commit().await.map_err(err_db)?;
    Ok(claimed)
}

/// Close the day's run with what actually happened.
///
/// A claimed row starts `running`; every way the run can end - took nothing,
/// took an amount, failed - closes it through here before the function
/// returns. The customer's repayment status reads this row, so a run that
/// failed must not be left looking like a night that took nothing.
///
/// The transaction and the tenant context are owned inside, so the write
/// cannot land without them.
pub async fn record_sweep_outcome(
    pool: &sqlx::PgPool,
    env_id: Uuid,
    line_id: Uuid,
    today: chrono::NaiveDate,
    status: &str,
    amount: Decimal,
    detail: &str,
) -> Result<(), (StatusCode, String)> {
    let mut tx = pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, env_id).await;
    sqlx::query(
        r#"UPDATE credit_sweep_runs
              SET amount = $4, status = $5, detail = $6
            WHERE line_id = $1 AND run_date = $2 AND env_id = $3"#,
    )
    .bind(line_id)
    .bind(today)
    .bind(env_id)
    .bind(amount)
    .bind(status)
    .bind(detail)
    .execute(&mut *tx)
    .await
    .map_err(err_db)?;
    tx.commit().await.map_err(err_db)?;
    Ok(())
}

/// What the sweep needs from the database for one line: the draws still
/// outstanding and what the customer allowed.
///
/// The seam owns its own transaction AND sets the tenant context, so a caller
/// cannot read these rows without it. That is not a detail: the row-level
/// security on these tables knows only the environment, so a query run without
/// the context sees NO rows - a caller that forgot it would read a customer's
/// draws as zero and every source as disabled, and the sweep would quietly
/// repay nothing instead of failing loudly.
pub async fn sweep_line_state(
    pool: &sqlx::PgPool,
    env_id: Uuid,
    line_id: Uuid,
) -> Result<(Vec<(Uuid, Decimal)>, crate::borrowing_base::SweepConsent), (StatusCode, String)> {
    let mut tx = pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, env_id).await;
    let state = sweep_line_state_on(&mut tx, env_id, line_id)
        .await
        .map_err(err_db)?;
    tx.commit().await.map_err(err_db)?;
    Ok(state)
}

/// The reads behind [`sweep_line_state`], on the caller's connection with the
/// tenant context already set.
async fn sweep_line_state_on(
    conn: &mut sqlx::PgConnection,
    env_id: Uuid,
    line_id: Uuid,
) -> Result<(Vec<(Uuid, Decimal)>, crate::borrowing_base::SweepConsent), sqlx::Error> {
    // The outstanding draws, oldest first: what is owed on each posted draw
    // is its drawn amount less the allocations already recorded against it.
    let owed_rows: Vec<(Uuid, Decimal)> = sqlx::query_as(
        r#"SELECT d.id,
                  d.drawn_amount - COALESCE((SELECT SUM(a.amount)
                       FROM credit_repayment_allocations a
                      WHERE a.decision_id = d.id), 0) AS outstanding
             FROM credit_decisions d
            WHERE d.line_id = $1 AND d.env_id = $2 AND d.draw_posting_id IS NOT NULL
            ORDER BY d.drawn_at"#,
    )
    .bind(line_id)
    .bind(env_id)
    .fetch_all(&mut *conn)
    .await?;
    let outstanding: Vec<(Uuid, Decimal)> = owed_rows
        .into_iter()
        .filter(|(_, owed)| *owed > Decimal::ZERO)
        .collect();

    // What the customer allowed: whether ANY source participates, and the
    // lowest cap across the enabled ones. One query, so the two answers can
    // never disagree about which sources were read.
    let (any_enabled, cap): (bool, Option<Decimal>) = sqlx::query_as(
        r#"SELECT EXISTS (
                   SELECT 1 FROM credit_sweep_settings
                    WHERE line_id = $1 AND env_id = $2 AND enabled = true
               ),
               (SELECT MIN(cap) FROM credit_sweep_settings
                 WHERE line_id = $1 AND env_id = $2
                   AND enabled = true AND cap IS NOT NULL)"#,
    )
    .bind(line_id)
    .bind(env_id)
    .fetch_one(&mut *conn)
    .await?;
    let consent = crate::borrowing_base::SweepConsent {
        enabled: any_enabled,
        cap,
    };
    Ok((outstanding, consent))
}

/// Close the claimed day's run with its outcome and build the per-line reply.
///
/// Every exit that does not close the run itself comes through here, so a
/// `running` row is never left behind and a failed run is never shown to the
/// customer as a night that took nothing.
pub async fn close_run(
    pool: &sqlx::PgPool,
    env_id: Uuid,
    line_id: Uuid,
    today: chrono::NaiveDate,
    status: &'static str,
    amount: Decimal,
    detail: String,
) -> SweepRunResult {
    let recorded =
        record_sweep_outcome(pool, env_id, line_id, today, status, amount, &detail).await;
    if recorded.is_err() && status != RUN_FAILED {
        // The outcome could not be written. The run stays `running`, which the
        // customer sees as needing review rather than as nothing taken.
        return SweepRunResult {
            line_id,
            amount,
            status: RUN_FAILED.to_string(),
            detail: format!("the run's outcome could not be recorded: {detail}"),
        };
    }
    SweepRunResult {
        line_id,
        amount,
        status: status.to_string(),
        detail,
    }
}

/// The sweep for one line. Never fails the whole run: a line that cannot be
/// swept is recorded as `failed` with its reason, and the next line runs.
#[allow(clippy::too_many_arguments)]
async fn sweep_one_line(
    state: &AppState,
    env_id: Uuid,
    line_id: Uuid,
    funding_account: Uuid,
    repayment_account: Uuid,
    denomination: &str,
) -> SweepRunResult {
    let today: chrono::NaiveDate = match live_bank_clock(state, env_id).await {
        Ok(clock) => clock.today,
        Err((_, reason)) => {
            return SweepRunResult {
                line_id,
                amount: Decimal::ZERO,
                status: RUN_FAILED.to_string(),
                detail: format!("the bank's day could not be read: {reason}"),
            };
        }
    };
    // 1. Claim the day BEFORE any money moves. The (line, day) key admits one
    //    run; a re-fired cron reads the existing row and takes nothing.
    let claimed = match claim_sweep_day(&state.pool, env_id, line_id, today).await {
        Ok(claimed) => claimed,
        Err((_, reason)) => {
            return SweepRunResult {
                line_id,
                amount: Decimal::ZERO,
                status: RUN_FAILED.to_string(),
                detail: format!("the day's run could not be claimed: {reason}"),
            };
        }
    };
    if claimed.is_none() {
        // A second fire the same day: the day's run already exists. Nothing
        // is done, and the existing run's figures are not touched.
        return SweepRunResult {
            line_id,
            amount: Decimal::ZERO,
            status: RUN_SKIPPED.to_string(),
            detail: "the day's run already exists".to_string(),
        };
    }

    // 2. Read the customer's consent and what is owed, BEFORE asking the
    //    ledger anything. A line whose sources are all disabled has
    //    authorised no debit, so the run ends here at zero: it must not fail
    //    "needs review" because a ledger read was unreachable for an account
    //    the bank was never allowed to touch.
    //
    //    The seam opens its own transaction and sets the tenant context: the
    //    row-level security on these tables knows only the environment, so a
    //    read without it sees NO rows - owed would look like zero and every
    //    source like disabled.
    let (outstanding, consent) = match sweep_line_state(&state.pool, env_id, line_id).await {
        Ok(state_of_line) => state_of_line,
        Err((_, reason)) => {
            return close_run(
                &state.pool,
                env_id,
                line_id,
                today,
                RUN_FAILED,
                Decimal::ZERO,
                format!("draws unreadable: {reason}"),
            )
            .await;
        }
    };
    if !consent.enabled {
        return close_run(
            &state.pool,
            env_id,
            line_id,
            today,
            RUN_COMPLETED,
            Decimal::ZERO,
            "the customer has not enabled a repayment source".to_string(),
        )
        .await;
    }
    let owed: Decimal = outstanding.iter().map(|(_, o)| *o).sum();

    // 3. The repayment places, ranked by the ledger a repayment is
    //    taken from where the money earns the LEAST, so the best-yielding
    //    money stays invested. The ledger owns the rate rules and the order;
    //    the line's repayment account is one of the places (include_target)
    //    and the settlement account never is: taking from the account a draw
    //    leaves for the account it enters moves nothing.
    let stale_after = chrono::Duration::hours(SWEEP_RATE_STALE_AFTER_HOURS);
    let ceiling = match consent.cap {
        Some(cap) => owed.min(cap.max(Decimal::ZERO)),
        None => owed,
    };
    let places = match live_sweep_places(
        state,
        env_id,
        repayment_account,
        "least_yield_first",
        stale_after.num_hours(),
        ceiling,
    )
    .await
    {
        Ok(p) => p,
        Err((_, reason)) => {
            return close_run(
                &state.pool,
                env_id,
                line_id,
                today,
                RUN_FAILED,
                Decimal::ZERO,
                reason,
            )
            .await;
        }
    };
    // The places the ledger ranked, never the settlement account.
    let places: Vec<SweepPlace> = places
        .into_iter()
        .filter(|p| p.account_id != funding_account)
        .collect();
    if places.is_empty() {
        return close_run(
            &state.pool,
            env_id,
            line_id,
            today,
            RUN_COMPLETED,
            Decimal::ZERO,
            "no repayment place has a confirmed rate and money available".to_string(),
        )
        .await;
    }
    let available: Decimal = places.iter().map(|p| p.available).sum();

    // 4. Take the lowest of the ceilings, and say which one bound it.
    let take = crate::borrowing_base::sweep_take(owed, available, &consent);
    if take.amount <= Decimal::ZERO {
        let reason = match take.bounded_by {
            SweepCeiling::NotOptedIn => "the customer has not enabled a repayment source",
            SweepCeiling::NothingOwed => "nothing owed",
            SweepCeiling::Balance => "nothing has arrived in a repayment place",
            SweepCeiling::Cap => "the customer's cap is zero",
            SweepCeiling::Debt => "nothing to take",
        };
        return close_run(
            &state.pool,
            env_id,
            line_id,
            today,
            RUN_COMPLETED,
            Decimal::ZERO,
            reason.to_string(),
        )
        .await;
    }

    // 5. Plan the legs: the lowest-yielding place pays first, each giving at
    //    most what it holds, until the take is covered.
    let mut remaining = take.amount;
    let mut legs: Vec<(Uuid, Decimal)> = Vec::new();
    for place in &places {
        if remaining <= Decimal::ZERO {
            break;
        }
        let give = place.available.min(remaining);
        if give > Decimal::ZERO {
            legs.push((place.account_id, give));
            remaining -= give;
        }
    }
    let moved: Decimal = legs.iter().map(|(_, a)| *a).sum();
    if moved < take.amount {
        // The places could not cover the take after all: repay what they can
        // rather than posting a batch the ledger would refuse.
        let take_moved = moved;
        if take_moved <= Decimal::ZERO {
            return close_run(
                &state.pool,
                env_id,
                line_id,
                today,
                RUN_COMPLETED,
                Decimal::ZERO,
                "nothing has arrived in a repayment place".to_string(),
            )
            .await;
        }
    }

    // 6. Move the money in ONE batch, then record it. If the ledger refuses,
    //    nothing is recorded: a repayment the ledger refused restored nothing.
    let idempotency_key = format!("credit-sweep:{line_id}:{today}");
    let ledger_legs: Vec<crate::handlers::LedgerLeg> = legs
        .iter()
        .map(|(account, amount)| crate::handlers::LedgerLeg {
            instruction_type: "WITHDRAWAL".into(),
            debit_account: *account,
            credit_account: funding_account,
            amount: *amount,
            description: "credit line repayment".into(),
        })
        .collect();
    let posting = crate::handlers::post_batch_to_ledger(
        state,
        env_id,
        &format!("lending-credit-sweep-{line_id}"),
        &idempotency_key,
        denomination,
        ledger_legs,
    )
    .await;
    let posting_id = match posting {
        Ok(id) => id,
        Err((_, reason)) => {
            return close_run(
                &state.pool,
                env_id,
                line_id,
                today,
                RUN_FAILED,
                Decimal::ZERO,
                format!("the ledger refused the repayment: {reason}"),
            )
            .await;
        }
    };

    // Record one repayment row per source place and its allocations, then
    // close the run, in one transaction: a repayment is counted only once
    // its evidence is written. The allocations walk the outstanding draws in
    // order, so the sum of a repayment's allocations equals its amount.
    let moved_total: Decimal = legs.iter().map(|(_, a)| *a).sum();
    let recorded = async {
        let mut tx = state.pool.begin().await.map_err(err_db)?;
        set_tenant_context(&mut tx, env_id).await;
        let mut outstanding_left: Vec<(Uuid, Decimal)> = outstanding.clone();
        for (source_account, amount) in &legs {
            let repayment_id: Uuid = sqlx::query_scalar(
                r#"INSERT INTO credit_repayments
                     (env_id, line_id, sweep_run_id, amount, denomination, source_account,
                      destination_account, posting_id)
                   VALUES ($1, $2,
                           (SELECT id FROM credit_sweep_runs WHERE line_id = $2 AND run_date = $3),
                           $4, $5, $6, $7, $8)
                   RETURNING id"#,
            )
            .bind(env_id)
            .bind(line_id)
            .bind(today)
            .bind(amount)
            .bind(denomination)
            .bind(source_account)
            .bind(funding_account)
            .bind(posting_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(err_db)?;
            let allocations = crate::borrowing_base::allocate_repayment(&outstanding_left, *amount);
            for allocation in &allocations {
                sqlx::query(
                    r#"INSERT INTO credit_repayment_allocations
                         (env_id, repayment_id, decision_id, amount)
                       VALUES ($1, $2, $3, $4)"#,
                )
                .bind(env_id)
                .bind(repayment_id)
                .bind(allocation.decision_id)
                .bind(allocation.amount)
                .execute(&mut *tx)
                .await
                .map_err(err_db)?;
            }
            // The next leg allocates against what this one did not settle.
            outstanding_left = outstanding_left
                .into_iter()
                .map(|(decision_id, owed)| {
                    let settled: Decimal = allocations
                        .iter()
                        .filter(|a| a.decision_id == decision_id)
                        .map(|a| a.amount)
                        .sum();
                    (decision_id, (owed - settled).max(Decimal::ZERO))
                })
                .filter(|(_, owed)| *owed > Decimal::ZERO)
                .collect();
        }
        sqlx::query(
            r#"UPDATE credit_sweep_runs
                  SET amount = $3, status = $4, detail = $5
                WHERE line_id = $1 AND run_date = $2 AND env_id = $6"#,
        )
        .bind(line_id)
        .bind(today)
        .bind(moved_total)
        .bind(RUN_COMPLETED)
        .bind("repaid from the lowest-yielding place first")
        .bind(env_id)
        .execute(&mut *tx)
        .await
        .map_err(err_db)?;
        tx.commit().await.map_err(err_db)?;
        Ok::<(), (StatusCode, String)>(())
    }
    .await;
    match recorded {
        Ok(()) => {
            // The repayment reduced `drawn`: refresh the facility so the
            // ledger's hold availability tracks the restored headroom.
            refresh_facility(state, env_id, line_id).await;
            SweepRunResult {
                line_id,
                amount: moved_total,
                status: RUN_COMPLETED.to_string(),
                detail: format!(
                    "repaid from {} place(s), lowest yield first, bounded by {:?}",
                    legs.len(),
                    take.bounded_by
                ),
            }
        }
        Err((status, reason)) => {
            // The money moved and the record did not. That is the one state
            // the run must never hide, so the run is closed FAILED at zero -
            // nothing was recorded, so nothing is counted as repaid - and the
            // detail carries the posting id, so the movement is reconciled by
            // its evidence rather than re-run and posted twice.
            let _ = status;
            close_run(
                &state.pool,
                env_id,
                line_id,
                today,
                RUN_FAILED,
                Decimal::ZERO,
                format!(
                    "the repayment posted ({posting_id}) but could not be recorded: {reason}; reconcile by posting id"
                ),
            )
            .await
        }
    }
}

/// The internal run's reply, in the shape the platform's other consumers use.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ScheduleRunReply {
    pub schedule_type: String,
    pub result: serde_json::Value,
}

/// `POST /v1/internal/schedules/run` - the platform Cron's proxy-back fire.
///
/// Cron posts here with the schedule type in the body; the handler runs the
/// sweep that answers that type and refuses a type it does not know, never
/// running one sweep as another. The reply carries every line's result, so
/// a run that took nothing is distinguishable from a run that failed.
#[utoipa::path(
    post,
    path = "/v1/internal/schedules/run",
    request_body = ScheduleRunRequest,
    responses(
        (status = 200, description = "The sweep's result, per line", body = ScheduleRunReply),
        (status = 400, description = "The schedule type is not one this service runs"),
        (status = 401, description = "Not authenticated"),
    ),
    security(("bank8:lending:schedules:write" = [])),
    tag = "lending-internal",
)]
pub async fn internal_schedule_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ScheduleRunRequest>,
) -> Result<Json<ScheduleRunReply>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:schedules:write"),
    )
    .await?;
    let env_id = req.env_id.unwrap_or_else(|| a.env_id());
    let schedule_type = req.schedule_type.as_deref().unwrap_or_default();
    let result = match schedule_type {
        SWEEP_NIGHTLY_PAYBACK => {
            serde_json::to_value(run_nightly_payback_sweep(&state, env_id).await?)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        }
        SWEEP_NIGHTLY_CERTIFICATE => {
            serde_json::to_value(run_nightly_certificate_sweep(&state, env_id).await?)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        }
        other => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("no sweep answers the schedule type '{other}'"),
            ))
        }
    };
    Ok(Json(ScheduleRunReply {
        schedule_type: schedule_type.to_string(),
        result,
    }))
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
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:collateral:write"),
    )
    .await?;
    validate_reading(req.value)?;
    validate_encumbrance(req.encumbrance)?;
    let env_id = resolve_target_env(&a, &headers, &teq).await?;
    let mut tx = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, env_id).await;
    // A customer may land a reading only on their own line; the collateral
    // feeds, which present a service token, name any line. Another
    // customer's is not found.
    owned_line(&mut tx, &a, id, env_id).await?;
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
             (env_id, link_id, value, confidence_low, encumbrance, observed_at)
           VALUES ($1, $2, $3, $4, $5, $6) RETURNING id, value, observed_at"#,
    )
    .bind(env_id)
    .bind(link)
    .bind(req.value)
    .bind(req.confidence_low)
    .bind(req.encumbrance.unwrap_or(Decimal::ZERO))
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
            "encumbrance": req.encumbrance.unwrap_or(Decimal::ZERO).to_string(),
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
        "encumbrance": req.encumbrance.unwrap_or(Decimal::ZERO).to_string(),
        "observed_at": reading.get::<chrono::DateTime<chrono::Utc>, _>("observed_at").to_rfc3339(),
    })))
}

// ── The registered charge ──────────────────────────────────────────────────

/// `POST /v1/credit-lines/{id}/charge` - register or release the charge on
/// a property collateral link.
///
/// The second charge is what secures a property-backed line. A property reading
/// contributes to the certificate only while the charge is `registered`; a
/// `pending`, `released` or `not_applicable` charge contributes zero. The
/// state machine is forward-only: `not_applicable -> pending -> registered
/// -> released`.
#[utoipa::path(
    post,
    path = "/v1/credit-lines/{id}/charge",
    params(("id" = Uuid, Path, description = "The credit line")),
    request_body = CollateralChargeRequest,
    responses(
        (status = 200, description = "The charge state"),
        (status = 404, description = "No property link on this line"),
        (status = 409, description = "Illegal charge transition"),
        (status = 422, description = "Unknown state, or missing registry reference"),
    ),
    security(("bank8:lending:credit:collateral:write" = [])),
    tag = "collateral",
)]
pub async fn register_property_charge(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(teq): Query<TargetEnvQuery>,
    Json(req): Json<CollateralChargeRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:collateral:write"),
    )
    .await?;
    validate_charge(&req.lien_registration, req.lien_registry_ref.as_deref())?;
    let env_id = resolve_target_env(&a, &headers, &teq).await?;
    let mut tx = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, env_id).await;
    owned_line(&mut tx, &a, id, env_id).await?;
    // The charge lives on a property link: find it, or answer not-found so a
    // line that pledges only securities has nothing to charge.
    let prior = sqlx::query(
        r#"SELECT id, lien_registration FROM credit_collateral_links
            WHERE env_id = $1 AND line_id = $2 AND source_kind = 'property'
            ORDER BY created_at LIMIT 1 FOR UPDATE"#,
    )
    .bind(env_id)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(err_db)?;
    let Some(prior) = prior else {
        return Err((
            StatusCode::NOT_FOUND,
            "this line pledges no property to charge".into(),
        ));
    };
    let prior_state: String = prior.get("lien_registration");
    if !charge_transition_legal(&prior_state, req.lien_registration.trim()) {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "illegal charge transition: {} -> {}",
                prior_state,
                req.lien_registration.trim()
            ),
        ));
    }
    let link_id: Uuid = prior.get("id");
    sqlx::query(
        r#"UPDATE credit_collateral_links
              SET lien_registration = $1, lien_registry_ref = $2
            WHERE id = $3"#,
    )
    .bind(req.lien_registration.trim())
    .bind(req.lien_registry_ref.as_deref().map(str::trim))
    .bind(link_id)
    .execute(&mut *tx)
    .await
    .map_err(err_db)?;
    sentin8::bus::outbox::insert_outbox_row(
        &mut *tx,
        env_id,
        "credit",
        "bank8:lending:credit:collateral:chargeregistered",
        &serde_json::json!({
            "line_id": id,
            "link_id": link_id,
            "previous_state": prior_state,
            "new_state": req.lien_registration.trim(),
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
        "line_id": id,
        "link_id": link_id,
        "previous_state": prior_state,
        "lien_registration": req.lien_registration.trim(),
        "lien_registry_ref": req.lien_registry_ref.as_deref().map(str::trim),
    })))
}

/// Validate a charge body: a known state, and a registry reference when the
/// state is `registered` or `released`.
pub fn validate_charge(
    state: &str,
    registry_ref: Option<&str>,
) -> Result<(), (StatusCode, String)> {
    if !matches!(state.trim(), "pending" | "registered" | "released") {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("unknown lien_registration: {state}"),
        ));
    }
    if matches!(state.trim(), "registered" | "released")
        && registry_ref.map(str::trim).unwrap_or("").is_empty()
    {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "registered and released charges require a registry reference".into(),
        ));
    }
    Ok(())
}

/// The property charge's forward-only state machine: `not_applicable ->
/// pending -> registered -> released`.
pub fn charge_transition_legal(prior: &str, next: &str) -> bool {
    matches!(
        (prior.trim(), next.trim()),
        ("not_applicable", "pending") | ("pending", "registered") | ("registered", "released")
    )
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

/// The prior charge a property reading carries must not be negative: a
/// negative encumbrance is a feed defect, and it would silently RAISE a
/// limit above what the security can secure.
pub fn validate_encumbrance(encumbrance: Option<Decimal>) -> Result<(), (StatusCode, String)> {
    if encumbrance.is_some_and(|e| e < Decimal::ZERO) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "encumbrance must not be negative".into(),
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
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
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
    let env_id = resolve_target_env(&a, &headers, &teq).await?;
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
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:policies:write"),
    )
    .await?;
    let env_id = resolve_target_env(&a, &headers, &teq).await?;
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

// ── Band changes ────────────────────────────────────────────────────────────

/// The bands a line may move through, each a transition recorded as history
/// (never a mutable current state).
fn band_is_known(band: &str) -> bool {
    matches!(
        band,
        "warning" | "restriction" | "margin_call" | "freeze" | "lifted"
    )
}

/// `POST /v1/credit-lines/{id}/adjustments` - record a band change on a credit
/// line and tell the customer.
///
/// A band change is history, never a mutable current state: each transition is
/// its own row with the reason the customer reads and the cure period they
/// have. A repeat of the SAME (line, band, reason) is the recorded transition,
/// not a second one - and sends no second notice. A change the operator
/// records announces itself to the customer in plain words through the
/// messages page they already read; the notice is bounded and never fatal, the
/// transition stands whether or not Post is reachable.
#[utoipa::path(
    post,
    path = "/v1/credit-lines/{id}/adjustments",
    params(("id" = Uuid, Path, description = "The credit line")),
    request_body = BandChangeRequest,
    responses(
        (status = 200, body = BandChangeResponse),
        (status = 404, description = "Credit line not found"),
        (status = 422, description = "Unknown band or missing reason"),
    ),
    security(("bank8:lending:credit:adjustments:write" = [])),
    tag = "lines",
)]
pub async fn record_band_change(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(teq): Query<TargetEnvQuery>,
    Json(req): Json<BandChangeRequest>,
) -> Result<Json<BandChangeResponse>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:adjustments:write"),
    )
    .await?;
    let band = req.band.trim();
    if !band_is_known(band) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("unknown band '{band}'"),
        ));
    }
    let reason = req.reason.trim();
    if reason.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "reason is required for a band change".into(),
        ));
    }
    if req.notice_days.is_some_and(|d| d < 0) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "notice_days must not be negative".into(),
        ));
    }
    let env_id = resolve_target_env(&a, &headers, &teq).await?;
    let mut tx = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, env_id).await;
    owned_line(&mut tx, &a, id, env_id).await?;

    // The transition is recorded once per (line, band, reason). A repeat finds
    // the recorded row and is answered as such: no second event, no second
    // notice.
    let inserted = sqlx::query(
        r#"INSERT INTO credit_line_adjustments (env_id, line_id, band, reason, notice_days)
           VALUES ($1, $2, $3, $4, $5)
           ON CONFLICT (line_id, band, reason) DO NOTHING
           RETURNING id, band, reason, notice_days"#,
    )
    .bind(env_id)
    .bind(id)
    .bind(band)
    .bind(reason)
    .bind(req.notice_days)
    .fetch_optional(&mut *tx)
    .await
    .map_err(err_db)?;

    let (adjustment_id, recorded) = match inserted {
        Some(row) => (row.get::<Uuid, _>("id"), true),
        None => {
            let existing: Uuid = sqlx::query_scalar(
                r#"SELECT id FROM credit_line_adjustments
                    WHERE line_id = $1 AND band = $2 AND reason = $3"#,
            )
            .bind(id)
            .bind(band)
            .bind(reason)
            .fetch_one(&mut *tx)
            .await
            .map_err(err_db)?;
            (existing, false)
        }
    };

    if recorded {
        sentin8::bus::outbox::insert_outbox_row(
            &mut *tx,
            env_id,
            "lending",
            "bank8:lending:credit:line:bandchanged",
            &serde_json::json!({
                "line_id": id,
                "adjustment_id": adjustment_id,
                "band": band,
                "reason": reason,
                "notice_days": req.notice_days,
            }),
        )
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("outbox insert failed: {e}"),
            )
        })?;
    }
    tx.commit().await.map_err(err_db)?;

    // tell the customer, in plain words, what the band means, why it
    // changed and how long they have. Bounded and never fatal - the transition
    // is recorded and stands.
    if recorded {
        let (subject, body) = crate::notices::band_change_notice(band, reason, req.notice_days);
        send_band_notice(&state, env_id, id, &subject, &body).await;
    }

    Ok(Json(BandChangeResponse {
        id: adjustment_id,
        line_id: id,
        band: band.to_string(),
        reason: reason.to_string(),
        notice_days: req.notice_days,
        recorded,
    }))
}

/// Send the customer the notice of a band change.
///
/// The recipient is the line's customer: the line carries the ledger customer
/// id, and the ledger's public customer read resolves that to the auth user
/// and email the notice addresses. The read and the send are bounded; a
/// missing transport, an unreachable ledger or a refused notice is logged and
/// skipped - the recorded band change stands.
async fn send_band_notice(
    state: &AppState,
    env_id: Uuid,
    line_id: Uuid,
    subject: &str,
    body: &str,
) {
    let Some(http) = state.config.ledger_http.as_ref() else {
        return;
    };
    if state.config.sentin8_post_url.trim().is_empty() {
        return;
    }
    // The line's customer id - the ledger's customer identity by value.
    let customer_id: Option<Uuid> = {
        let mut tx = match state.pool.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                tracing::debug!(error = %e, "band notice: pool begin failed - skipped");
                return;
            }
        };
        let _ = sqlx::query(
            "SELECT sentin8_set_tenant_context($1, NULL, NULL, NULL, false, false, false, NULL, 'lending')",
        )
        .bind(env_id)
        .execute(&mut *tx)
        .await;
        let row: Option<Uuid> = sqlx::query_scalar(
            "SELECT customer_id FROM credit_lines WHERE id = $1 AND env_id = $2",
        )
        .bind(line_id)
        .bind(env_id)
        .fetch_optional(&mut *tx)
        .await
        .unwrap_or(None);
        let _ = tx.commit().await;
        row
    };
    let Some(customer_id) = customer_id else {
        return;
    };

    // The ledger's public customer read: the recipient by auth user, the
    // email as the fallback address.
    let url = format!(
        "{}/v1/customers/{}",
        state.config.sentin8_ledger_url.trim_end_matches('/'),
        customer_id
    );
    let request = http.get(&url);
    let request = crate::handlers::with_tenant(request, env_id);
    let recipient: Option<(Option<Uuid>, Option<String>)> =
        match tokio::time::timeout(std::time::Duration::from_millis(500), request.send()).await {
            Ok(Ok(resp)) if resp.status().is_success() => {
                match resp.json::<serde_json::Value>().await {
                    Ok(v) => Some((
                        v.get("sentin8_auth_user_id")
                            .and_then(|s| s.as_str())
                            .and_then(|s| Uuid::parse_str(s).ok()),
                        v.get("resolved_email")
                            .or_else(|| v.get("email"))
                            .and_then(|s| s.as_str())
                            .map(str::to_string),
                    )),
                    Err(e) => {
                        tracing::debug!(error = %e, "band notice: customer read did not decode");
                        None
                    }
                }
            }
            _ => None,
        };
    let (recipient_user_id, recipient_email) = recipient.unwrap_or((None, None));
    if recipient_user_id.is_none() && recipient_email.as_deref().unwrap_or("").is_empty() {
        tracing::debug!(line_id = %line_id, "band notice: customer has no reachable recipient - skipped");
        return;
    }

    let Some(notice_http) = state.config.ledger_http.as_ref() else {
        return;
    };
    let ok = crate::notices::send_notice(
        notice_http,
        &state.config.sentin8_post_url,
        env_id,
        recipient_user_id,
        recipient_email.as_deref(),
        subject,
        body,
    )
    .await;
    if !ok {
        tracing::warn!(line_id = %line_id, "band notice: Post did not accept the customer notice - band change stands");
    }
}

// ── Collateral readings from positions and prices ──────────────────

/// A position snapshot and a price snapshot for the same instrument.
///
/// A securities-backed line reads its collateral from these two facts, never
/// from a number typed by a person: the feed reports what the customer holds
/// and what one unit is worth, and the service composes the reading's value.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct PositionReadingRequest {
    /// The position: the instrument, the units held and when it was observed.
    pub position: PositionSnapshotBody,
    /// The price: the instrument, the value of one unit and when it was
    /// observed.
    pub price: PriceSnapshotBody,
    /// The collateral link to land the reading on, when the caller knows it.
    /// Omitted, the service matches the symbol against the environment's
    /// securities links.
    #[serde(default)]
    pub link_id: Option<Uuid>,
    /// The line to land the reading on. Required when `link_id` is omitted.
    #[serde(default)]
    pub line_id: Option<Uuid>,
    /// The environment to land in. Omitted means the caller's own.
    #[serde(default)]
    pub env_id: Option<Uuid>,
}

/// The wire shape of a position snapshot.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct PositionSnapshotBody {
    /// The instrument (the symbol).
    pub symbol: String,
    /// The units held, as a decimal string. Negative is a feed defect.
    pub units: String,
    /// When the position was observed (RFC 3339).
    pub observed_at: String,
}

/// The wire shape of a price snapshot.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct PriceSnapshotBody {
    /// The instrument (the symbol).
    pub symbol: String,
    /// The value of one unit, as a decimal string. Negative is a feed defect.
    pub price: String,
    /// When the price was observed (RFC 3339).
    pub observed_at: String,
}

/// One reading landed by a position/price feed.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PositionReadingLanded {
    /// The collateral link the reading landed on.
    pub link_id: Uuid,
    /// The reading's value (units * price, rounded to cents).
    pub value: String,
    /// The observation time carried by the reading: the OLDER of the two
    /// inputs, so a stale half makes the valuation stale.
    pub observed_at: String,
    /// The source reference the link names.
    pub source_ref: String,
}

/// The reply of a position/price feed call.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PositionReadingReply {
    /// What the feed reported for the pair.
    pub symbol: String,
    /// The units * price the pair is worth, as a decimal string.
    pub computed_value: String,
    /// The observation time the pair carries (the older input).
    pub observed_at: String,
    /// Every reading the feed landed.
    pub landed: Vec<PositionReadingLanded>,
    /// How many securities links the symbol matched but that were skipped for
    /// a reason the caller should know (no line given for a bare match).
    pub skipped: Vec<String>,
}

fn parse_decimal(value: &str, field: &str) -> Result<Decimal, (StatusCode, String)> {
    value.trim().parse::<Decimal>().map_err(|_| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{field} is not a decimal"),
        )
    })
}

fn parse_instant(
    value: &str,
    field: &str,
) -> Result<chrono::DateTime<chrono::Utc>, (StatusCode, String)> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|t| t.with_timezone(&chrono::Utc))
        .map_err(|_| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("{field} is not an RFC 3339 instant"),
            )
        })
}

/// Compose one reading from a position and a price (the pure step).
///
/// Exposed so the composition is asserted in `credit_contract.rs` without
/// going through the handler's SQL.
pub fn compose_position_reading(
    position: &PositionSnapshotBody,
    price: &PriceSnapshotBody,
) -> Result<(Decimal, chrono::DateTime<chrono::Utc>), (StatusCode, String)> {
    let units = parse_decimal(&position.units, "position.units")?;
    let unit_price = parse_decimal(&price.price, "price.price")?;
    let position_at = parse_instant(&position.observed_at, "position.observed_at")?;
    let price_at = parse_instant(&price.observed_at, "price.observed_at")?;
    let valuation = position_feed::value_position(
        &PositionSnapshot {
            symbol: position.symbol.clone(),
            units,
            observed_at: position_at,
        },
        &PriceSnapshot {
            symbol: price.symbol.clone(),
            price: unit_price,
            observed_at: price_at,
        },
    )
    .map_err(|refusal| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            refusal.message().to_string(),
        )
    })?;
    validate_reading(valuation.value)?;
    Ok((valuation.value, valuation.observed_at))
}

/// `POST /v1/internal/collateral/position-readings` - land readings from a
/// position and a price.
///
/// The collateral feed's own surface: it presents a service token naming the
/// environment and reports one position/price pair. The service composes the
/// reading's value (units * price), keeps the OLDER observation time so a
/// stale half makes the valuation stale, and lands one immutable reading per
/// matching securities link on the environment's lines. The certificate's
/// staleness rule then refuses a stale reading exactly as it refuses any
/// other - the reading contributes zero, never the last value.
///
/// The symbol matches a link whose `source_ref` is the symbol itself or a
/// scope that ends with it (`portfolio:alice:AAPL`); a bare scope
/// (`portfolio:alice`) is skipped and reported, because one price cannot
/// value a whole portfolio.
#[utoipa::path(
    post,
    path = "/v1/internal/collateral/position-readings",
    request_body = PositionReadingRequest,
    responses(
        (status = 200, description = "Readings landed", body = PositionReadingReply),
        (status = 422, description = "A feed defect: negative units or price, or mismatched instruments"),
    ),
    security(("bank8:lending:credit:collateral:write" = [])),
    tag = "collateral",
)]
pub async fn land_position_reading(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<PositionReadingRequest>,
) -> Result<Json<PositionReadingReply>, (StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:credit:collateral:write"),
    )
    .await?;
    let env_id = req.env_id.unwrap_or_else(|| a.env_id());
    let (computed_value, observed_at) = compose_position_reading(&req.position, &req.price)?;
    let symbol = req.position.symbol.trim().to_string();

    let mut tx = state.pool.begin().await.map_err(err_db)?;
    set_tenant_context(&mut tx, env_id).await;

    // The links to land on: the named link (validated to be a securities link
    // on this environment) or every securities link whose reference names the
    // symbol.
    let links: Vec<(Uuid, Uuid, String)> = if let Some(link_id) = req.link_id {
        sqlx::query_as(
            r#"SELECT id, line_id, source_ref
                 FROM credit_collateral_links
                WHERE id = $1 AND env_id = $2 AND source_kind = 'securities'"#,
        )
        .bind(link_id)
        .bind(env_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(err_db)?
    } else {
        let candidates: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
            r#"SELECT id, line_id, source_ref
                 FROM credit_collateral_links
                WHERE env_id = $1 AND source_kind = 'securities'
                  AND ($2::uuid IS NULL OR line_id = $2)"#,
        )
        .bind(env_id)
        .bind(req.line_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(err_db)?;
        candidates
            .into_iter()
            .filter(|(_, _, source_ref)| position_feed::link_matches_symbol(source_ref, &symbol))
            .collect()
    };
    if links.is_empty() {
        return Err((
            StatusCode::NOT_FOUND,
            format!("no securities collateral link matches {symbol}"),
        ));
    }

    let mut landed = Vec::with_capacity(links.len());
    let mut skipped = Vec::new();
    for (link_id, line_id, source_ref) in links {
        let reading = sqlx::query(
            r#"INSERT INTO credit_collateral_valuations
                 (env_id, link_id, value, confidence_low, encumbrance, observed_at)
               VALUES ($1, $2, $3, NULL, 0, $4)
               RETURNING id"#,
        )
        .bind(env_id)
        .bind(link_id)
        .bind(computed_value)
        .bind(observed_at)
        .fetch_one(&mut *tx)
        .await
        .map_err(err_db)?;
        let reading_id: Uuid = reading.get("id");
        sentin8::bus::outbox::insert_outbox_row(
            &mut *tx,
            env_id,
            "credit",
            "bank8:lending:credit:collateral:readinglanded",
            &serde_json::json!({
                "line_id": line_id,
                "link_id": link_id,
                "reading_id": reading_id,
                "source": "position-feed",
                "symbol": symbol,
                "value": computed_value.to_string(),
                "observed_at": observed_at.to_rfc3339(),
            }),
        )
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("outbox insert failed: {e}"),
            )
        })?;
        landed.push(PositionReadingLanded {
            link_id,
            value: computed_value.to_string(),
            observed_at: observed_at.to_rfc3339(),
            source_ref,
        });
    }
    // A scope link that does not name the symbol is reported rather than
    // silently ignored: the caller learns a price alone cannot value a scope.
    if let Some(line_id) = req.line_id {
        let scopes: Vec<String> = sqlx::query_scalar(
            r#"SELECT source_ref FROM credit_collateral_links
                WHERE env_id = $1 AND line_id = $2 AND source_kind = 'securities'"#,
        )
        .bind(env_id)
        .bind(line_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(err_db)?;
        for scope in scopes {
            if !position_feed::link_matches_symbol(&scope, &symbol) {
                skipped.push(scope);
            }
        }
    }
    tx.commit().await.map_err(err_db)?;
    Ok(Json(PositionReadingReply {
        symbol,
        computed_value: computed_value.to_string(),
        observed_at: observed_at.to_rfc3339(),
        landed,
        skipped,
    }))
}
