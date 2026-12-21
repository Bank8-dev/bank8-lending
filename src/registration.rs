// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Service self-registration data for Bank8:Lending.
//! Output via `--print-registration` flag. See
//! `sentin8/design/sentin8-service-self-registration-design.md`.

use sentin8::registration::{
    AdminScope, AdminUi, AdminUiPage, AuditFinding, ErrorCode, M2mGrant, PgRole, PolicySetDecl,
    Registration, RelationDecl, ScheduleDecl, ServiceActionEntry, SqlMigration,
};

const PG_ROLES: &[PgRole] = &[PgRole {
    scope: "bank8:lending:read,bank8:lending:write",
    role: "bank8_lending_service",
    bypass_rls: false,
    // Grants live in the bank8 vertical database only (DBX §6.6
    // database-per-vertical, schema-per-service).
    database: "bank8",
    // Lending owns all its reads. The ledger is reached through its PUBLIC
    // posting and account APIs - never a cross-schema grant (lending
    // DESIGN.md §8 rule 9).
    cross_schema_grants: &[],
}];

/// Workload scope grants (self-registration design §3.11).
///
/// Lending calls the ledger's posting API on the money path, so this
/// workload carries `bank8:ledger:postings:write` explicitly rather than
/// inheriting it from a grant.
const M2M_GRANTS: &[M2mGrant] = &[
    M2mGrant {
        workload: "bank8:lending",
        scopes: &[
            "sentin8:bus:produce",
            "sentin8:bus:consume",
            "sentin8:stat:measure",
            "bank8:ledger:postings:write",
            "bank8:ledger:accounts:read",
            "bank8:ledger:balances:read",
            // The daily certificate reads the line's held amount from the
            // ledger's live holds (DESIGN.md "Held and drawn are live"). A
            // carried-forward figure is refused in favour of this read.
            "bank8:ledger:holds:read",
            // The bank's day and instant come from the ledger's business-date
            // cursor (`GET /v1/business-date`), and the line's headroom is
            // published as the arranged facility on its repayment account
            // (`PUT /v1/accounts/{id}/facility`): credit the ledger lets a
            // hold reserve beyond the account's own balance (DESIGN.md
            // "The arranged facility").
            "bank8:ledger:facility:write",
            // BRD-13: the customer notice of each band change lands in the
            // customer's existing messages page (Sentin8:Post). The notice is
            // not a money path: a refused notice never fails a recorded band
            // change - it is skipped.
            "sentin8:post:write",
        ],
    },
    // The Sys tenant-snapshot read (the cross-env operator lane's
    // existence check - see tenant_snapshot.rs, mirroring the ledger's
    // VDC §VDC.5 client): cert-presenting, no M2M token, the scope rides
    // the enroll-published registry map.
    M2mGrant {
        workload: "bank8:lending-sys",
        scopes: &["sentin8:sys:tenants:read"],
    },
    M2mGrant {
        workload: "bank8:lending-policy",
        scopes: &["sentin8:bus:consume", "sentin8:stat:measure"],
    },
    M2mGrant {
        workload: "lending",
        scopes: &[
            "sentin8:bus:produce",
            "sentin8:bus:consume",
            "sentin8:stat:measure",
            "bank8:ledger:postings:write",
        ],
    },
    M2mGrant {
        workload: "lending-audit",
        scopes: &["sentin8:sys:audit:write"],
    },
    // The cycle worker: SSE consume for accrual/due/delinquency, plus the
    // ledger posting it makes when interest is applied.
    M2mGrant {
        workload: "lending-worker",
        scopes: &["sentin8:bus:consume", "bank8:ledger:postings:write"],
    },
    // (design/sentin8-vertical-data-plane-contract.md §VDC.7): the embedded
    // `sentin8-tls` DomainResolver resolves a hostname on a cache miss via Sys
    // `GET /v1/resolve/hostname`, which is Shield-gated on
    // `sentin8:sys:instances:read`. Without this grant the workload presents a
    // valid certificate, sys answers 401, and EVERY non-health route on the
    // service returns 421 Misdirected Request - so the service looks
    // "unreachable" while `/v1/health` still answers 200.
    M2mGrant {
        workload: "bank8-lending-tls",
        scopes: &["sentin8:sys:instances:read"],
    },
    // The platform Cron workload fires the internal schedule routes (the
    // nightly payback sweep and the nightly certificate) with its certificate
    // and no bearer. Its grant carries the scope that route checks, the same
    // pattern bank8-reporting uses for its filing-calendar due-check.
    M2mGrant {
        workload: "sentin8:cron",
        scopes: &["bank8:lending:schedules:write"],
    },
];

const ADMIN_SCOPES: &[AdminScope] = &[
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:products:read",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:products:write",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:schedules:read",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:schedules:write",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:applications:read",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:applications:write",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:loans:read",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:loans:write",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:collections:read",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:collections:write",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:collateral:read",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:collateral:write",
    },
    // Policy-admin surface (policy design §3.6).
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:policy:read",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:policy:write",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:credit:lines:read",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:credit:lines:write",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:credit:certificates:read",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:credit:certificates:write",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:credit:decisions:write",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:credit:sweeps:read",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:credit:sweeps:write",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:credit:draws:read",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:credit:collateral:read",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:credit:collateral:write",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:credit:policies:read",
    },
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:credit:policies:write",
    },
    // BRD-13: band changes on a credit line, announced to the customer.
    AdminScope::Typed {
        role: "bank8:lending:admin",
        scope: "bank8:lending:credit:adjustments:write",
    },
];

const ERROR_CODES: &[ErrorCode] = &[
    ErrorCode {
        enum_name: "LendingValidationFailed",
        error_code: "lending_validation_failed",
        status_code: 422,
    },
    ErrorCode {
        enum_name: "LendingScheduleDoesNotClose",
        error_code: "lending_schedule_does_not_close",
        status_code: 422,
    },
    ErrorCode {
        enum_name: "LendingStateConflict",
        error_code: "lending_state_conflict",
        status_code: 409,
    },
    ErrorCode {
        enum_name: "LendingNotFound",
        error_code: "lending_not_found",
        status_code: 404,
    },
];

const ADMIN_UI_PAGES: &[AdminUiPage] = &[
    AdminUiPage {
        route: "overview",
        label: "Overview",
        ui_endpoint: "/v1/admin/ui/overview",
        data_endpoint: "/v1/admin/overview",
        icon: "0xe1b1",
    },
    AdminUiPage {
        route: "products",
        label: "Loan Products",
        ui_endpoint: "/v1/admin/ui/products",
        data_endpoint: "/v1/loan-products",
        icon: "0xe8c8",
    },
    AdminUiPage {
        route: "templates",
        label: "Schedule Templates",
        ui_endpoint: "/v1/admin/ui/templates",
        data_endpoint: "/v1/loan-products",
        icon: "0xe8df",
    },
    AdminUiPage {
        route: "applications",
        label: "Applications",
        ui_endpoint: "/v1/admin/ui/applications",
        data_endpoint: "/v1/applications",
        icon: "0xe85d",
    },
    AdminUiPage {
        route: "loans",
        label: "Loans",
        ui_endpoint: "/v1/admin/ui/loans",
        data_endpoint: "/v1/loans",
        icon: "0xe8a5",
    },
    AdminUiPage {
        route: "collections",
        label: "Collections",
        ui_endpoint: "/v1/admin/ui/collections",
        data_endpoint: "/v1/collections/queue",
        icon: "0xe0e5",
    },
    AdminUiPage {
        route: "collateral",
        label: "Collateral",
        ui_endpoint: "/v1/admin/ui/collateral",
        data_endpoint: "/v1/loans",
        icon: "0xe1a3",
    },
    AdminUiPage {
        route: "config",
        label: "Configuration",
        ui_endpoint: "/v1/admin/ui/config",
        data_endpoint: "/v1/admin/overview",
        icon: "0xe8b8",
    },
    AdminUiPage {
        route: "policy-sets",
        label: "Policy Sets",
        ui_endpoint: "/v1/admin/ui/policy-sets",
        data_endpoint: "/v1/admin/policy-sets",
        icon: "0xe8b8",
    },
    AdminUiPage {
        route: "policy-decisions",
        label: "Policy Decisions",
        ui_endpoint: "/v1/admin/ui/policy-decisions",
        data_endpoint: "/v1/admin/policy-decisions",
        icon: "0xf070",
    },
    AdminUiPage {
        route: "relations",
        label: "Relations",
        ui_endpoint: "/v1/admin/ui/relations",
        data_endpoint: "/v1/admin/relations",
        icon: "0xe572",
    },
    AdminUiPage {
        route: "attributes",
        label: "Attributes",
        ui_endpoint: "/v1/admin/ui/attributes",
        data_endpoint: "/v1/admin/attributes",
        icon: "0xe8d3",
    },
];

/// Default declarative policy set: action-granular scope permits over the
/// LIVE effective scope set - the exact mirror of the gates this service's
/// handlers evaluate in step 5. Step 5 is the only gate.
pub const SCOPE_MIRROR_POLICIES: &str = "permit(principal, action == Action::\"bank8:lending:products:read\", resource) when { principal.scopes.contains(\"bank8:lending:products:read\") };\n\
permit(principal, action == Action::\"bank8:lending:products:read\", resource) when { principal.scopes.contains(\"bank8:lending:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:products:read\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:products:read\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:products:read\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:products:write\", resource) when { principal.scopes.contains(\"bank8:lending:products:write\") };\n\
permit(principal, action == Action::\"bank8:lending:products:write\", resource) when { principal.scopes.contains(\"bank8:lending:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:products:write\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:products:write\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:products:write\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:schedules:read\", resource) when { principal.scopes.contains(\"bank8:lending:schedules:read\") };\n\
permit(principal, action == Action::\"bank8:lending:schedules:read\", resource) when { principal.scopes.contains(\"bank8:lending:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:schedules:read\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:schedules:read\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:schedules:read\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:schedules:write\", resource) when { principal.scopes.contains(\"bank8:lending:schedules:write\") };\n\
permit(principal, action == Action::\"bank8:lending:schedules:write\", resource) when { principal.scopes.contains(\"bank8:lending:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:schedules:write\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:schedules:write\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:schedules:write\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:applications:read\", resource) when { principal.scopes.contains(\"bank8:lending:applications:read\") };\n\
permit(principal, action == Action::\"bank8:lending:applications:read\", resource) when { principal.scopes.contains(\"bank8:lending:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:applications:read\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:applications:read\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:applications:read\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:applications:write\", resource) when { principal.scopes.contains(\"bank8:lending:applications:write\") };\n\
permit(principal, action == Action::\"bank8:lending:applications:write\", resource) when { principal.scopes.contains(\"bank8:lending:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:applications:write\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:applications:write\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:applications:write\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:loans:read\", resource) when { principal.scopes.contains(\"bank8:lending:loans:read\") };\n\
permit(principal, action == Action::\"bank8:lending:loans:read\", resource) when { principal.scopes.contains(\"bank8:lending:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:loans:read\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:loans:read\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:loans:read\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:loans:write\", resource) when { principal.scopes.contains(\"bank8:lending:loans:write\") };\n\
permit(principal, action == Action::\"bank8:lending:loans:write\", resource) when { principal.scopes.contains(\"bank8:lending:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:loans:write\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:loans:write\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:loans:write\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:collections:read\", resource) when { principal.scopes.contains(\"bank8:lending:collections:read\") };\n\
permit(principal, action == Action::\"bank8:lending:collections:read\", resource) when { principal.scopes.contains(\"bank8:lending:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:collections:read\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:collections:read\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:collections:read\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:collections:write\", resource) when { principal.scopes.contains(\"bank8:lending:collections:write\") };\n\
permit(principal, action == Action::\"bank8:lending:collections:write\", resource) when { principal.scopes.contains(\"bank8:lending:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:collections:write\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:collections:write\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:collections:write\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:collateral:read\", resource) when { principal.scopes.contains(\"bank8:lending:collateral:read\") };\n\
permit(principal, action == Action::\"bank8:lending:collateral:read\", resource) when { principal.scopes.contains(\"bank8:lending:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:collateral:read\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:collateral:read\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:collateral:read\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:collateral:write\", resource) when { principal.scopes.contains(\"bank8:lending:collateral:write\") };\n\
permit(principal, action == Action::\"bank8:lending:collateral:write\", resource) when { principal.scopes.contains(\"bank8:lending:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:collateral:write\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:collateral:write\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:collateral:write\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:admin\", resource) when { principal.scopes.contains(\"bank8:lending:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:admin\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:admin\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:admin\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:lines:read\", resource) when { principal.scopes.contains(\"bank8:lending:credit:lines:read\") };\npermit(principal, action == Action::\"bank8:lending:credit:lines:read\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:lines:read\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:lines:read\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:lines:write\", resource) when { principal.scopes.contains(\"bank8:lending:credit:lines:write\") };\npermit(principal, action == Action::\"bank8:lending:credit:lines:write\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:lines:write\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:lines:write\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:certificates:read\", resource) when { principal.scopes.contains(\"bank8:lending:credit:certificates:read\") };\npermit(principal, action == Action::\"bank8:lending:credit:certificates:read\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:certificates:read\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:certificates:read\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:certificates:write\", resource) when { principal.scopes.contains(\"bank8:lending:credit:certificates:write\") };\npermit(principal, action == Action::\"bank8:lending:credit:certificates:write\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:certificates:write\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:certificates:write\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:decisions:write\", resource) when { principal.scopes.contains(\"bank8:lending:credit:decisions:write\") };\npermit(principal, action == Action::\"bank8:lending:credit:decisions:write\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:decisions:write\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:decisions:write\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:sweeps:read\", resource) when { principal.scopes.contains(\"bank8:lending:credit:sweeps:read\") };\npermit(principal, action == Action::\"bank8:lending:credit:sweeps:read\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:sweeps:read\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:sweeps:read\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:sweeps:write\", resource) when { principal.scopes.contains(\"bank8:lending:credit:sweeps:write\") };\npermit(principal, action == Action::\"bank8:lending:credit:sweeps:write\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:sweeps:write\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:sweeps:write\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:draws:read\", resource) when { principal.scopes.contains(\"bank8:lending:credit:draws:read\") };\npermit(principal, action == Action::\"bank8:lending:credit:draws:read\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:draws:read\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:draws:read\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:collateral:read\", resource) when { principal.scopes.contains(\"bank8:lending:credit:collateral:read\") };\npermit(principal, action == Action::\"bank8:lending:credit:collateral:read\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:collateral:read\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:collateral:read\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:collateral:write\", resource) when { principal.scopes.contains(\"bank8:lending:credit:collateral:write\") };\npermit(principal, action == Action::\"bank8:lending:credit:collateral:write\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:collateral:write\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:collateral:write\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:policies:read\", resource) when { principal.scopes.contains(\"bank8:lending:credit:policies:read\") };\npermit(principal, action == Action::\"bank8:lending:credit:policies:read\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:policies:read\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:policies:read\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:policies:write\", resource) when { principal.scopes.contains(\"bank8:lending:credit:policies:write\") };\npermit(principal, action == Action::\"bank8:lending:credit:policies:write\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:policies:write\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\npermit(principal, action == Action::\"bank8:lending:credit:policies:write\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:credit:adjustments:write\", resource) when { principal.scopes.contains(\"bank8:lending:credit:adjustments:write\") };\n\
permit(principal, action == Action::\"bank8:lending:credit:adjustments:write\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:credit:adjustments:write\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\n\
permit(principal, action == Action::\"bank8:lending:credit:adjustments:write\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\n";

const POLICIES: &[PolicySetDecl] = &[PolicySetDecl {
    policy_set_name: "scope-mirror",
    description: "Action-granular scope permits for bank8:lending over the LIVE effective scope set (design §3.1d). Step 5 is the only gate.",
    policies: SCOPE_MIRROR_POLICIES,
    schema: None,
    mode: "enforced",
    default_enabled: true,
}];

/// Default ReBAC relation tuples - none declared by this service today.
const RELATIONS: &[RelationDecl] = &[];

/// The schedules this service answers, in the order the day runs them.
///
/// The payback sweep first: it moves money and restores availability. The
/// certificate second: it issues the limit a decision enforces, and it must
/// carry what the sweep recorded. A certificate issued before the sweep
/// would show the pre-repayment drawn figure for the rest of the day. Both
/// runs are idempotent per (line, day), so a re-fire does nothing twice.
/// `internalPath` is the PREFIX cron appends its run route to, and the
/// handler dispatches on the schedule type.
pub const SCHEDULES: &[ScheduleDecl] = &[
    ScheduleDecl {
        schedule_type: "nightly_payback_sweep",
        cron_expression: "15 3 * * *",
        timezone: "UTC",
        target_config: r#"{"internalPath": "/v1/internal"}"#,
        max_retries: 3,
    },
    ScheduleDecl {
        schedule_type: "nightly_certificate",
        cron_expression: "30 3 * * *",
        timezone: "UTC",
        target_config: r#"{"internalPath": "/v1/internal"}"#,
        max_retries: 3,
    },
];

const SQL_1_INIT: &str = include_str!("../sql/init.sql");

const AUDIT_FINDINGS: &[AuditFinding] = &[AuditFinding {
    finding: "A repayment or write-off recorded locally without a ledger posting id",
    recommendation: "Every money movement must carry `ledger_posting_id`; the schema constraint allows the exception only for accruals, which are bookkeeping positions rather than cash (lending DESIGN.md §8 rule 2). A parallel loan balance is a second source of truth.",
}];

const SERVICE_ACTIONS: &[ServiceActionEntry] = &[ServiceActionEntry {
    action: "lending_schedule_preview",
    service_type: "bank8:lending",
    platform_domain_key: "bank8:lending",
    method: "POST",
    endpoint: "/v1/loans/schedule/preview",
    scope: "bank8:lending:schedules:write",
}];

/// Print the registration JSON to stdout.
pub fn print(section: Option<String>) -> anyhow::Result<()> {
    // The utoipa dump lives OUTSIDE this file (OPENAPI_DUMP static in
    // main.rs/lib.rs).
    #[cfg(not(test))]
    let dump: fn() -> serde_json::Value = crate::OPENAPI_DUMP;
    #[cfg(test)]
    let dump: fn() -> serde_json::Value = || serde_json::Value::Null;

    let reg = Registration {
        service_type: "bank8:lending",
        subdomain: "bank8-lending",
        health_path: "/v1/health",
        exposure: "internal",
        admin_scopes: ADMIN_SCOPES,
        error_codes: ERROR_CODES,
        consent_providers: &[],
        consent_flows: &[],
        policies: POLICIES,
        relations: RELATIONS,
        event_triggers: &[],
        schedules: SCHEDULES,
        admin_ui: Some(AdminUi {
            label: "Lending",
            icon: "0xe8a5",
            service_flag: "lending",
            pages: ADMIN_UI_PAGES,
        }),
        sql_migrations: vec![SqlMigration {
            // v2: borrowing base - credit_lines, collateral links/
            // valuations, LTV policies, certificates, decisions, adjustments,
            // sweep settings/runs (greenfield re-apply: CREATE IF NOT EXISTS).
            version: 2,
            name: "init",
            sql: SQL_1_INIT,
        }],
        audit_findings: Some(AUDIT_FINDINGS),
        service_actions: Some(SERVICE_ACTIONS),
        m2m_grants: Some(M2M_GRANTS),
        pg_roles: PG_ROLES,
        openapi_url: "/openapi.json",
        openapi: dump,
    };
    sentin8::registration::print_registration(section, &reg, dump)
}
