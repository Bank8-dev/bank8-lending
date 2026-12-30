// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Bank8:Lending Admin UI handlers - SDUI (Server-Driven UI)
//! definitions for the lending admin pages. Icons are Material Icons code
//! points (hex strings), per principles §4.15.

use axum::{
    extract::{Path, State},
    http::HeaderMap,
    Json,
};
use sentin8::sdui::page::*;
use sentin8::sdui::response::AdminUiResponse;
use sentin8::sdui::widget::*;
use sqlx::Row;

use crate::auth;
use crate::handlers::{set_tenant_context, AppState};

/// GET /v1/admin/ui/{page} - return the SDUI definition for the requested
/// admin page.
#[utoipa::path(
    get,
    path = "/v1/admin/ui/{page}",
    params(
        ("page" = String, Path, description = "SDUI page name"),
        ("target_env_id" = String, Query, description = "Target env (RLS context)")
    ),
    responses(
        (status = 200, description = "SDUI page definition", body = sentin8::sdui::AdminUiResponse),
        (status = 403, description = "Caller lacks the admin scope"),
    ),
    security(("bank8:lending:admin" = [])),
    tag = "admin-ui",
)]
pub async fn get_admin_ui(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(page): Path<String>,
) -> Result<Json<AdminUiResponse>, (axum::http::StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:admin"),
    )
    .await?;

    let page_def = match page.as_str() {
        "overview" => overview_page(),
        "products" => products_page(),
        "templates" => templates_page(),
        "applications" => applications_page(),
        "loans" => loans_page(),
        "collections" => collections_page(),
        "collateral" => collateral_page(),
        "config" => config_page(),
        p if sentin8::sdui::policy_page("bank8:lending", p).is_some() => {
            sentin8::sdui::policy_page("bank8:lending", p)
                .expect("policy_page checked in guard")
                .build()
        }
        // ── Relations (ReBAC) + attributes (ABAC) - shared vertical pages ──
        "relations" => bank8::sdui::relations_page(),
        "attributes" => bank8::sdui::attributes_page(),
        _ => {
            return Err((
                axum::http::StatusCode::NOT_FOUND,
                format!("Unknown admin UI page: {page}"),
            ))
        }
    };

    Ok(Json(AdminUiResponse::page(page_def)))
}

fn text_card(title: &str, body: &str) -> SduiWidget {
    SduiWidget::Card(WidgetCard {
        title: Some(title.into()),
        subtitle: None,
        children: vec![SduiWidget::Text(WidgetText {
            text: body.into(),
            text_type: WidgetTextType::Body,
            align: TextAlign::Left,
            max_lines: None,
        })],
        actions: vec![],
    })
}

fn column(key: &str, label: &str, sortable: bool) -> WidgetDataTableColumn {
    WidgetDataTableColumn {
        key: key.into(),
        label: label.into(),
        sortable,
        width: None,
        format: None,
    }
}

fn overview_page() -> AdminUiPage {
    AdminPage::new("Lending Overview")
        .widget(text_card(
            "Loan book",
            "Lending is a product line on the same ledger: a loan is an asset account, and every disbursement, repayment, accrual and write-off posts through the ledger's public API. No loan balance is ever held here.",
        ))
        .build()
}

fn products_page() -> AdminUiPage {
    AdminPage::new("Loan Products")
        .widget(text_card(
            "Products and versions",
            "A lending product pins a versioned schedule template, interest method, day-count convention, allocation order and term bounds. A change creates a new version; live loans keep their opening terms.",
        ))
        .widget(SduiWidget::DataTable(WidgetDataTable {
            columns: vec![
                column("name", "Product", true),
                column("status", "Status", true),
                column("ledger_product_id", "Ledger product", false),
                column("description", "Description", false),
            ],
            data_endpoint: "/loan-products".into(),
            sortable: true,
            filterable: true,
            page_size: 50,
            empty_message: Some("No lending products yet.".into()),
            row_link: None,
            row_actions: vec![],
        }))
        .build()
}

fn templates_page() -> AdminUiPage {
    AdminPage::new("Schedule Templates")
        .widget(text_card(
            "Simulatable templates",
            "Templates are versioned and simulatable. A preview writes nothing, so a product decision has evidence before a customer sees a payment plan - and a schedule that does not amortize to zero is refused, never plugged.",
        ))
        .widget(SduiWidget::DataTable(WidgetDataTable {
            columns: vec![
                column("name", "Template", true),
                column("latest_version", "Latest version", true),
            ],
            data_endpoint: "/schedule-templates".into(),
            sortable: true,
            filterable: true,
            page_size: 50,
            empty_message: Some("No schedule templates yet.".into()),
            row_link: None,
            row_actions: vec![],
        }))
        .build()
}

fn applications_page() -> AdminUiPage {
    AdminPage::new("Applications")
        .widget(text_card(
            "Origination",
            "Draft to submitted to approved or rejected. Approval requires an audited actor, and a loan opens only from an approved application, binding its ledger account in the same flow.",
        ))
        .widget(SduiWidget::DataTable(WidgetDataTable {
            columns: vec![
                column("customer_id", "Customer", false),
                column("requested_amount", "Requested", true),
                column("denomination", "Currency", true),
                column("requested_term_months", "Term (mo)", true),
                column("status", "Status", true),
                column("decided_at", "Decided", true),
            ],
            data_endpoint: "/applications".into(),
            sortable: true,
            filterable: true,
            page_size: 50,
            empty_message: Some("No applications yet.".into()),
            row_link: None,
            row_actions: vec![],
        }))
        .build()
}

fn loans_page() -> AdminUiPage {
    AdminPage::new("Loans")
        .widget(text_card(
            "Loan book",
            "Each loan carries its schedule revision, disbursed principal, and arrears. Repayments apply in the product's declared precedence and the split is persisted, so every repayment is explainable after the fact.",
        ))
        .widget(SduiWidget::DataTable(WidgetDataTable {
            columns: vec![
                column("id", "Loan", false),
                column("customer_id", "Customer", false),
                column("denomination", "Currency", true),
                column("commitment", "Commitment", true),
                column("principal_disbursed", "Disbursed", true),
                column("annual_rate", "Rate", true),
                column("term_months", "Term (mo)", true),
                column("status", "Status", true),
            ],
            data_endpoint: "/loans".into(),
            sortable: true,
            filterable: true,
            page_size: 50,
            empty_message: Some("No loans yet - a loan opens only from an approved application.".into()),
            row_link: None,
            row_actions: vec![],
        }))
        .build()
}

fn collections_page() -> AdminUiPage {
    AdminPage::new("Collections")
        .widget(text_card(
            "Arrears worklist",
            "Loans in arrears, worst first, with days overdue and outstanding amount. Delinquency state changes emit once per transition, never once per day.",
        ))
        .widget(SduiWidget::DataTable(WidgetDataTable {
            columns: vec![
                column("loan_id", "Loan", false),
                column("customer_id", "Customer", false),
                column("state", "Delinquency", true),
                column("days_overdue", "Days overdue", true),
                column("arrears_amount", "Arrears", true),
                column("denomination", "Currency", true),
            ],
            data_endpoint: "/collections".into(),
            sortable: true,
            filterable: true,
            page_size: 50,
            empty_message: Some("No loans in arrears.".into()),
            row_link: None,
            row_actions: vec![],
        }))
        .build()
}

fn collateral_page() -> AdminUiPage {
    AdminPage::new("Collateral")
        .widget(text_card(
            "Security and guarantors",
            "Collateral carries a valuation and coverage is advisory per product: a shortfall is recorded rather than silently allowed or silently blocked.",
        ))
        .widget(SduiWidget::DataTable(WidgetDataTable {
            columns: vec![
                column("loan_id", "Loan", false),
                column("collateral_type", "Type", true),
                column("description", "Description", false),
                column("valuation", "Valuation", true),
                column("denomination", "Currency", true),
                column("valued_at", "Valued", true),
            ],
            data_endpoint: "/collateral".into(),
            sortable: true,
            filterable: true,
            page_size: 50,
            empty_message: Some("No collateral registered yet.".into()),
            row_link: None,
            row_actions: vec![],
        }))
        .build()
}

fn config_page() -> AdminUiPage {
    AdminPage::new("Configuration")
        .widget(text_card(
            "Lending defaults",
            "Default denomination, currency scale, grace period and the cycle worker's consumed families. Currency scale drives schedule rounding, so it must match the currencies the bank actually books.",
        ))
        .build()
}

/// Overview counters for the lending admin landing page.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct AdminOverviewStats {
    /// Lending products defined.
    pub loan_products: i64,
    /// Applications awaiting a decision.
    pub pending_applications: i64,
    /// Open or disbursed loans.
    pub active_loans: i64,
    /// Loans currently delinquent.
    pub delinquent_loans: i64,
    /// The service identifier.
    pub service: String,
}

#[utoipa::path(
    get,
    path = "/v1/admin/overview",
    params(("target_env_id" = String, Query, description = "Target env (RLS context)")),
    responses(
        (status = 200, description = "product/application/loan/arrears counts", body = AdminOverviewStats),
        (status = 403, description = "Caller lacks the admin scope"),
    ),
    security(("bank8:lending:admin" = [])),
    tag = "admin-ui",
)]
pub async fn admin_overview(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<AdminOverviewStats>, (axum::http::StatusCode, String)> {
    let a = auth::verify(&state.workload_registry, &state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:lending:admin"),
    )
    .await?;

    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;

    let loan_products: i64 =
        sqlx::query("SELECT count(*) AS n FROM loan_products WHERE env_id = $1")
            .bind(a.env_id())
            .fetch_one(&mut *conn)
            .await
            .map_err(crate::errors::err_db)?
            .get("n");
    let pending_applications: i64 = sqlx::query(
        "SELECT count(*) AS n FROM loan_applications WHERE env_id = $1 AND status = 'submitted'",
    )
    .bind(a.env_id())
    .fetch_one(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?
    .get("n");
    let active_loans: i64 = sqlx::query(
        "SELECT count(*) AS n FROM loans
          WHERE env_id = $1 AND status IN ('opened','disbursed','restructured')",
    )
    .bind(a.env_id())
    .fetch_one(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?
    .get("n");
    let delinquent_loans: i64 = sqlx::query(
        "SELECT count(*) AS n FROM delinquency_state WHERE env_id = $1 AND state = 'delinquent'",
    )
    .bind(a.env_id())
    .fetch_one(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?
    .get("n");

    Ok(Json(AdminOverviewStats {
        loan_products,
        pending_applications,
        active_loans,
        delinquent_loans,
        service: "bank8:lending".into(),
    }))
}
