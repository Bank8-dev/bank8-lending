// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! BRD-18: money moves by yield - a repayment is taken from where it earns
//! the LEAST, so the best-yielding money stays invested.
//!
//! The rate rules and the order live in the ledger (`funding_places`,
//! `rank_repayment`). This suite pins what the runner does with that answer:
//! it asks the ledger's funding-places read with the lowest-yield order, a
//! line's repayment account is included as a place, the settlement account
//! is never one, and the legs post in ONE ledger batch.

use std::path::Path;

fn src(name: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(name))
        .unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn sweep_one_line_src(text: &str) -> String {
    let start = text
        .find("async fn sweep_one_line(")
        .expect("the sweep runner");
    let rest = &text[start..];
    let end = rest
        .find("\n/// The internal run's reply")
        .expect("the end of the sweep runner");
    rest[..end].to_string()
}

#[test]
fn the_sweep_asks_the_ledger_for_the_places_lowest_yield_first() {
    let text = src("src/handlers/borrowing_base.rs");
    let body = sweep_one_line_src(&text);
    assert!(
        body.contains("live_sweep_places("),
        "the runner reads the places through the ledger's funding-places read"
    );
    assert!(
        body.contains("\"least_yield_first\""),
        "the order is lowest-yielding first"
    );
    let helper_start = text
        .find("pub(crate) async fn live_sweep_places(")
        .expect("helper");
    let helper = &text[helper_start..];
    let helper_end = helper.find("\n}\n").unwrap_or(helper.len());
    let helper = &helper[..helper_end];
    assert!(
        helper.contains(
            "/funding-places?order={}&include_target=true&max_rate_age_hours={}&shortfall={}"
        ),
        "the request names the order, includes the target account and passes the rate window"
    );
}

#[test]
fn the_line_repayment_account_is_a_place_and_the_settlement_account_is_not() {
    let text = src("src/handlers/borrowing_base.rs");
    let body = sweep_one_line_src(&text);
    assert!(
        text.contains("include_target=true"),
        "the repayment account is a place: the request includes the target account"
    );
    assert!(
        body.contains("filter(|p| p.account_id != funding_account)"),
        "the settlement account is never a repayment place"
    );
}

#[test]
fn the_repayment_legs_post_in_one_batch() {
    let text = src("src/handlers/borrowing_base.rs");
    let body = sweep_one_line_src(&text);
    assert!(
        body.contains("post_batch_to_ledger("),
        "the legs go through the atomic batch posting"
    );
    assert!(
        body.contains("\"WITHDRAWAL\""),
        "each leg is a withdrawal from a place into the line's funding account"
    );
    assert!(
        body.contains("credit line repayment"),
        "the leg description says what it is"
    );
}

#[test]
fn each_place_is_recorded_as_its_own_repayment_row() {
    let text = src("src/handlers/borrowing_base.rs");
    let body = sweep_one_line_src(&text);
    assert!(
        body.contains("for (source_account, amount) in &legs"),
        "one repayment row per source place"
    );
    assert!(
        body.contains("allocate_repayment(&outstanding_left, *amount)"),
        "each leg allocates against what the earlier legs did not settle"
    );
    assert!(
        body.contains("repaid from the lowest-yielding place first"),
        "the run detail names the rule it followed"
    );
}

#[test]
fn the_sweep_is_still_guarded_by_consent_and_the_ceiling() {
    let text = src("src/handlers/borrowing_base.rs");
    let body = sweep_one_line_src(&text);
    assert!(
        body.contains("sweep_take(owed, available, &consent)"),
        "the take is still the lowest of debt, available, and the customer's cap"
    );
    assert!(
        body.contains("if !consent.enabled"),
        "a line with no enabled source still takes nothing"
    );
}
