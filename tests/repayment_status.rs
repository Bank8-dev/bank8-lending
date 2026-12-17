// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! DESIGN.md invariant 19: customer-visible repayment outcomes never expose
//! the sweep's internal detail or claim that a possibly posted repayment did
//! not move.

use bank8_lending_server::handlers::borrowing_base::{
    repayment_status_outcome, RepaymentStatusOutcome,
};
use rust_decimal::Decimal;

#[test]
fn no_run_is_reported_as_not_run() {
    assert_eq!(
        repayment_status_outcome(None, Decimal::ZERO),
        RepaymentStatusOutcome::NotRun
    );
}

#[test]
fn a_positive_completed_run_is_reported_as_repaid() {
    assert_eq!(
        repayment_status_outcome(Some("completed"), Decimal::new(1240, 2)),
        RepaymentStatusOutcome::Repaid
    );
}

#[test]
fn a_zero_completed_run_is_reported_as_nothing_taken() {
    assert_eq!(
        repayment_status_outcome(Some("completed"), Decimal::ZERO),
        RepaymentStatusOutcome::NothingTaken
    );
}

#[test]
fn a_failed_run_needs_review_even_if_its_recorded_amount_is_zero() {
    assert_eq!(
        repayment_status_outcome(Some("failed"), Decimal::ZERO),
        RepaymentStatusOutcome::NeedsReview
    );
}

#[test]
fn an_unrecognized_run_status_needs_review() {
    assert_eq!(
        repayment_status_outcome(Some("unknown"), Decimal::ZERO),
        RepaymentStatusOutcome::NeedsReview
    );
}

/// A run that was claimed and never closed (the process died, the outcome
/// could not be recorded) must read as needing review, never as a night that
/// took nothing: the customer is entitled to trust "nothing taken".
#[test]
fn a_run_still_running_needs_review() {
    assert_eq!(
        repayment_status_outcome(Some("running"), Decimal::ZERO),
        RepaymentStatusOutcome::NeedsReview
    );
}
