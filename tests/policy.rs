// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Sentin8:Policy wiring for Bank8:Lending.
//!
//! The policy contract itself lives in `bank8-policy-harness` so it is written
//! and fixed once rather than eight times. What stays here is the part that is
//! genuinely service-specific: **the list of actions this service's handlers
//! declare**. That list is the claim the coverage check verifies, so sharing it
//! would defeat its purpose.
//!
//! If a handler starts requiring a new action, add it below - the harness fails
//! until the declared scope-mirror permits it.

use bank8_lending_server::registration::SCOPE_MIRROR_POLICIES;

const SERVICE: &str = "bank8:lending";

/// Every action a handler in this service requires. Keep in sync with the
/// `EvalTarget::new(...)` calls in `src/handlers.rs`.
const HANDLER_ACTIONS: &[&str] = &[
    "bank8:lending:applications:read",
    "bank8:lending:applications:write",
    "bank8:lending:collateral:write",
    "bank8:lending:collections:read",
    "bank8:lending:collections:write",
    "bank8:lending:loans:read",
    "bank8:lending:loans:write",
    "bank8:lending:products:read",
    "bank8:lending:products:write",
    "bank8:lending:schedules:read",
    "bank8:lending:schedules:write",
    "bank8:lending:credit:lines:read",
    "bank8:lending:credit:lines:write",
    "bank8:lending:credit:certificates:read",
    "bank8:lending:credit:certificates:write",
    "bank8:lending:credit:decisions:write",
    "bank8:lending:credit:sweeps:read",
    "bank8:lending:credit:sweeps:write",
    "bank8:lending:credit:draws:read",
    "bank8:lending:credit:collateral:read",
    "bank8:lending:credit:collateral:write",
    "bank8:lending:credit:policies:read",
    "bank8:lending:credit:policies:write",
    "bank8:lending:credit:lines:read",
    "bank8:lending:credit:lines:write",
    "bank8:lending:credit:certificates:read",
    "bank8:lending:credit:certificates:write",
    "bank8:lending:credit:decisions:write",
    "bank8:lending:credit:sweeps:read",
    "bank8:lending:credit:sweeps:write",
    "bank8:lending:credit:draws:read",
    "bank8:lending:credit:collateral:read",
    "bank8:lending:credit:collateral:write",
    "bank8:lending:credit:policies:read",
    "bank8:lending:credit:policies:write",
    "bank8:lending:credit:adjustments:write",
];

#[test]
fn the_service_satisfies_the_platform_policy_contract() {
    bank8_policy_harness::assert_policy_contract(SERVICE, SCOPE_MIRROR_POLICIES, HANDLER_ACTIONS);
}

/// The nightly certificate is declared, and it runs AFTER the payback sweep:
/// the limit a decision enforces must carry the repayment the sweep recorded.
#[test]
fn the_nightly_certificate_is_declared_after_the_payback_sweep() {
    let schedules = bank8_lending_server::registration::SCHEDULES;
    let sweep = schedules
        .iter()
        .position(|s| s.schedule_type == "nightly_payback_sweep")
        .expect("the payback sweep is declared");
    let certificate = schedules
        .iter()
        .position(|s| s.schedule_type == "nightly_certificate")
        .expect("the nightly certificate is declared");
    assert!(
        certificate > sweep,
        "the certificate runs after the sweep, not before it"
    );
    // Both name the path prefix the cron appends its run route to, and the
    // type the internal run handler already dispatches on.
    for s in schedules {
        assert_eq!(
            s.target_config, r#"{"internalPath": "/v1/internal"}"#,
            "{} declares the run-route prefix",
            s.schedule_type
        );
        assert!(s.cron_expression.split_whitespace().count() == 5);
    }
}
