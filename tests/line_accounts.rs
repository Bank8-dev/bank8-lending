// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! DESIGN.md invariants 17 and 18: which accounts a line may be opened
//! against.
//!
//! A line settles through the bank's own account and repays from the
//! customer's own. This suite proves each rule on its own, with the answer
//! the ledger would give, so every test fails if its rule is removed. No
//! database and no ledger are needed: the rules are decisions about what the
//! ledger reported, and the ledger read is tested by the suites beside it.

use axum::http::StatusCode;
use bank8_lending_server::handlers::borrowing_base::{
    accept_repayment_account, accept_settlement_account, AccountKind, LedgerAccount,
};
use uuid::Uuid;

/// The bank's own account, as the ledger reports it.
fn internal() -> Option<LedgerAccount> {
    Some(LedgerAccount {
        kind: AccountKind::Internal,
        customer_id: None,
    })
}

/// A customer's account, as the ledger reports it.
fn customer(owner: Uuid) -> Option<LedgerAccount> {
    Some(LedgerAccount {
        kind: AccountKind::Customer,
        customer_id: Some(owner),
    })
}

/// An account the ledger does not know, or does not answer for this
/// environment.
fn unknown() -> Option<LedgerAccount> {
    None
}

/// The bank's own account may settle a line. Without this, a rule that
/// refused every account would pass the two tests below.
#[test]
fn the_banks_own_account_settles_a_line() {
    let r = accept_settlement_account(&internal());
    assert!(
        r.is_ok(),
        "the bank's own account must settle a line: {r:?}"
    );
}

/// A customer's account may not settle a line. This is the defect the rule
/// exists for: a line opened against a customer's account makes the
/// customer's statement carry what they drew, and names as the settlement
/// account the one account the sweep is forbidden to repay from.
#[test]
fn a_customers_account_never_settles_a_line() {
    let (status, message) = accept_settlement_account(&customer(Uuid::new_v4()))
        .expect_err("a customer's account must be refused as the settlement account");
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{message}");
}

/// An account the ledger does not know may not settle a line. A line
/// written against an account that does not exist would draw from nothing.
#[test]
fn an_unknown_account_never_settles_a_line() {
    let (status, message) = accept_settlement_account(&unknown())
        .expect_err("an unknown account must be refused as the settlement account");
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{message}");
}

/// Three accounts a repayment rule is asked about: the customer's own, the
/// settlement account, and a stranger's.
struct RepaymentCase {
    customer: Uuid,
    settlement: Uuid,
    own: Uuid,
    stranger: Uuid,
}

fn repayment_case() -> RepaymentCase {
    RepaymentCase {
        customer: Uuid::new_v4(),
        settlement: Uuid::new_v4(),
        own: Uuid::new_v4(),
        stranger: Uuid::new_v4(),
    }
}

/// The customer's own account may repay their line. Without this, a rule
/// that refused every account would pass every test below.
#[test]
fn the_customers_own_account_repays_their_line() {
    let c = repayment_case();
    let r = accept_repayment_account(c.own, c.settlement, c.customer, &customer(c.customer));
    assert!(
        r.is_ok(),
        "the customer's own account must repay their line: {r:?}"
    );
}

/// Another customer's account may not repay this customer's line. This is
/// the rule that protects a stranger's money: without it the nightly sweep
/// would take one person's money to pay another person's card.
#[test]
fn another_customers_account_never_repays_this_line() {
    let c = repayment_case();
    let (status, message) = accept_repayment_account(
        c.stranger,
        c.settlement,
        c.customer,
        &customer(Uuid::new_v4()),
    )
    .expect_err("another customer's account must be refused");
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{message}");
}

/// The bank's own account may not repay a line. Repayment is the
/// customer's money; the bank never takes its own funds to clear a debt.
#[test]
fn the_banks_own_account_never_repays_a_line() {
    let c = repayment_case();
    let (status, message) =
        accept_repayment_account(c.settlement, c.settlement, c.customer, &internal())
            .expect_err("the bank's own account must be refused as repayment");
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{message}");
}

/// The settlement account may not be the repayment account, whatever the
/// ledger says about it. Money is drawn from it and repaid into it, so
/// taking repayment from it would move nothing.
#[test]
fn the_settlement_account_is_never_the_repayment_account() {
    let c = repayment_case();
    let (status, message) = accept_repayment_account(
        c.settlement,
        c.settlement,
        c.customer,
        &customer(c.customer),
    )
    .expect_err("the settlement account must be refused as repayment");
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{message}");
}

/// An account the ledger does not know may not repay a line. A sweep
/// that reads a rate from an account that does not exist has nothing to
/// take and no way to say why.
#[test]
fn an_unknown_account_never_repays_a_line() {
    let c = repayment_case();
    let (status, message) = accept_repayment_account(c.own, c.settlement, c.customer, &unknown())
        .expect_err("an unknown account must be refused as repayment");
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{message}");
}
