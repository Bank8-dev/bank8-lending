// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! The switch's credential on the credit routes (DESIGN.md invariant 16 and
//! "Capture and the draw").
//!
//! The authorization switch presents a workload certificate and no bearer
//! token: its outbound transport is built with `build_workload_http` (the TLS
//! handshake IS the identity, no token is minted anywhere). A handler that
//! called `verify_token` alone answered `401 missing Authorization header` on
//! every decision, hold and capture the switch made - the path was dead
//! before it reached the rule under test.
//!
//! These tests pin the two properties that keep it alive, without a database:
//! the three routes the switch calls authenticate with the bearer-first,
//! certificate-fallback `verify`, and the fallback is really wired to a boot
//! workload registry (so a missing map fails closed rather than silently
//! accepting nothing).

use std::path::Path;

fn src(name: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(name))
        .unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn handler_body<'a>(text: &'a str, marker: &str) -> &'a str {
    let start = text
        .find(marker)
        .unwrap_or_else(|| panic!("handler marker {marker:?} not found"));
    let rest = &text[start..];
    let end = rest.find("\n}").map(|i| i + 2).unwrap_or(rest.len());
    &rest[..end]
}

#[test]
fn the_switch_called_routes_accept_the_workload_certificate() {
    let text = src("src/handlers/borrowing_base.rs");
    for (marker, name) in [
        ("pub async fn decide(", "the credit decision"),
        ("pub async fn record_decision_hold(", "the hold record"),
        ("pub async fn capture_decision(", "the capture"),
    ] {
        let body = handler_body(&text, marker);
        assert!(
            body.contains("auth::verify(&state.workload_registry, &state.config, &headers)"),
            "{name} must authenticate with the bearer-first certificate fallback"
        );
        assert!(
            !body.contains("auth::verify_token(&state.config, &headers)"),
            "{name} must not demand a bearer alone: the switch has none"
        );
    }
}

#[test]
fn the_fallback_is_wired_to_a_boot_workload_registry() {
    let server = src("src/server.rs");
    let flat: String = server.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains("WorkloadMap::boot_load( \"bank8:lending\", )")
            || flat.contains("WorkloadMap::boot_load(\"bank8:lending\")"),
        "the workload registry is boot-loaded from the platform map"
    );
    assert!(
        server.contains("workload_registry:"),
        "the registry is carried on the service state the handlers read"
    );
    let state = src("src/handlers.rs");
    assert!(
        state.contains("pub workload_registry: sentin8::auth::workload_registry::WorkloadMap"),
        "AppState carries the workload registry"
    );
}

#[test]
fn the_fallback_prefers_a_bearer_and_falls_back_only_when_absent() {
    let auth = src("src/auth.rs");
    assert!(
        auth.contains("pub async fn verify("),
        "the shared verify helper exists"
    );
    assert!(
        auth.contains("if !has_bearer"),
        "the certificate identity is resolved only when no bearer is present"
    );
    assert!(
        auth.contains("verify_token(config, headers).await"),
        "a bearer request still takes the bearer path"
    );
    assert!(
        auth.contains("resolve_workload_identity(registry, headers)"),
        "the certificate identity is resolved through the registry map"
    );
    assert!(
        auth.contains("AuthContext::from_workload(workload, tls.env_id)"),
        "the certificate identity becomes the caller's auth context"
    );
}

#[test]
fn a_service_caller_is_not_bound_to_one_customer() {
    // The other half of the gap: a service token is not a customer. The
    // switch has no acting user id, so a customer-bound check answered it
    // not-found even once it authenticated.
    let text = src("src/handlers/borrowing_base.rs");
    assert!(
        text.contains("if a.claims.token_tp == \"m2m\""),
        "caller_customer must answer None for a service token"
    );
}
