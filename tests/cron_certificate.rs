// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! The cron proxy-back credential (TST-8, DESIGN.md "The certificate is
//! issued on a schedule").
//!
//! Sentin8:Cron fires the internal schedule route - the nightly payback
//! sweep and the nightly certificate - with its workload certificate and NO
//! bearer token. A bearer-only check answered 401 on every fire, so neither
//! the sweep nor the certificate ran on a live fleet.

use std::path::Path;

fn src(name: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(name))
        .unwrap_or_else(|e| panic!("{name}: {e}"))
}

#[test]
fn the_internal_schedule_route_accepts_the_workload_certificate() {
    let text = src("src/handlers/borrowing_base.rs");
    let start = text
        .find("pub async fn internal_schedule_run(")
        .expect("the internal schedule handler");
    let rest = &text[start..];
    let end = rest.find("\n/// ").unwrap_or(rest.len());
    let body = &rest[..end];
    assert!(
        body.contains("auth::verify(&state.workload_registry, &state.config, &headers)"),
        "the internal schedule route must authenticate with the certificate fallback"
    );
    assert!(
        !body.contains("auth::verify_token(&state.config, &headers)"),
        "the internal schedule route must not demand a bearer alone: cron has none"
    );
}

#[test]
fn the_cron_workload_is_granted_the_schedule_scope() {
    let text = src("src/registration.rs");
    assert!(
        text.contains("workload: \"sentin8:cron\""),
        "the cron workload is declared in the M2M grants"
    );
    assert!(
        text.contains("\"bank8:lending:schedules:write\""),
        "the cron workload carries the scope the internal schedule route checks"
    );
}

#[test]
fn the_fallback_prefers_a_bearer_and_falls_back_only_when_absent() {
    let auth = src("src/auth.rs");
    assert!(
        auth.contains("pub async fn verify("),
        "the verify helper exists"
    );
    assert!(
        auth.contains("if !has_bearer"),
        "the certificate is resolved only without a bearer"
    );
    assert!(
        auth.contains("verify_token(config, headers).await"),
        "a bearer still takes the bearer path"
    );
    assert!(
        auth.contains("resolve_workload_identity(registry, headers)"),
        "the cert resolves via the registry map"
    );
}

#[test]
fn the_workload_registry_is_boot_loaded_on_the_service_state() {
    let server = src("src/server.rs");
    let flat: String = server.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains("WorkloadMap::boot_load( \"bank8:lending\", )")
            || flat.contains("WorkloadMap::boot_load(\"bank8:lending\")"),
        "the workload registry is boot-loaded from the platform map"
    );
    let state = src("src/handlers.rs");
    assert!(
        state.contains("pub workload_registry: sentin8::auth::workload_registry::WorkloadMap"),
        "AppState carries the workload registry"
    );
}

#[test]
fn every_lending_handler_route_accepts_the_workload_certificate() {
    // TST-8: every route a service caller reaches uses the dual `verify`,
    // never a bearer-only check. The authorization switch presents a workload
    // certificate and no bearer token on every decision and hold call.
    let mut offenders = Vec::new();
    for entry in
        std::fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/handlers")).unwrap()
    {
        let path = entry.unwrap().path();
        if path.extension().map(|e| e != "rs").unwrap_or(true) {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        for (i, line) in text.lines().enumerate() {
            if line.contains("verify_token(") && !line.contains("fn verify_token") {
                offenders.push(format!("{}:{}: {}", path.display(), i + 1, line.trim()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "bearer-only call sites remain: {}",
        offenders.join("; ")
    );
}

#[test]
fn a_band_change_is_recorded_once_and_announced_to_the_customer() {
    // BRD-13: a band change is history on the line and is announced, once, in
    // plain words, through the messages page the customer already reads.
    let text = src("src/handlers/borrowing_base.rs");
    let start = text
        .find("pub async fn record_band_change(")
        .expect("the band-change handler");
    let rest = &text[start..];
    let end = rest
        .find("\n/// Send the customer the notice")
        .unwrap_or(rest.len());
    let body = &rest[..end];
    assert!(
        body.contains("INSERT INTO credit_line_adjustments"),
        "the transition is recorded as history"
    );
    assert!(
        body.contains("ON CONFLICT (line_id, band, reason) DO NOTHING"),
        "a repeat of the same transition is not a second one"
    );
    assert!(
        body.contains("if recorded {") && body.contains("crate::notices::band_change_notice"),
        "the notice is sent only for a transition this call recorded"
    );
    assert!(
        body.contains("bank8:lending:credit:line:bandchanged"),
        "the transition emits its event on the same transaction"
    );

    let notices = src("src/notices.rs");
    assert!(
        notices.contains("pub fn band_change_notice(")
            && notices.contains("pub async fn send_notice("),
        "the band-change wording and the send exist"
    );
    assert!(
        notices.contains("NOTICE_BUDGET") && notices.contains("tokio::time::timeout"),
        "the notice is bounded"
    );
    assert!(
        notices.contains("if post_url.trim().is_empty()") && notices.contains("_ => false"),
        "a refused or unconfigured notice is never fatal"
    );

    let server = src("src/server.rs");
    assert!(
        server.contains("/v1/credit-lines/{id}/adjustments"),
        "the band-change route is served"
    );
}

#[test]
fn the_band_change_notice_reads_the_customer_and_presents_the_lending_workload() {
    let reg = src("src/registration.rs");
    let start = reg
        .find("workload: \"bank8:lending\"")
        .expect("the lending workload");
    let rest = &reg[start..];
    let end = rest.find("M2mGrant {").unwrap_or(rest.len());
    assert!(
        rest[..end].contains("\"sentin8:post:write\""),
        "the lending certificate may send the notice to Post"
    );
    assert!(
        reg.contains("scope: \"bank8:lending:credit:adjustments:write\""),
        "the operator scope for a band change is declared"
    );

    let text = src("src/handlers/borrowing_base.rs");
    let start = text
        .find("async fn send_band_notice(")
        .expect("the band notice sender");
    let rest = &text[start..];
    let body = &rest[..rest.len()];
    assert!(
        body.contains("/v1/customers/"),
        "the recipient is resolved through the ledger's public customer read"
    );
    assert!(
        body.contains("sentin8_auth_user_id"),
        "the notice addresses the customer's auth user"
    );
    assert!(
        body.contains("crate::notices::send_notice("),
        "the resolved recipient is handed to the Post send"
    );
}
