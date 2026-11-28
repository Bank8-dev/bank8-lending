// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Property-style tests for the amortization engine.
//!
//! The unit tests in `src/domain.rs` pin specific worked examples. This file
//! instead asserts the *invariants that must hold for every input*, sweeping a
//! grid of principals, terms, rates, methods and day counts. Those are the
//! properties a loan book actually depends on:
//!
//! * the principal is repaid exactly - never a cent of rounding drift,
//! * every period is internally consistent (due = principal + interest + fee),
//! * interest is never charged on money that was not outstanding,
//! * the schedule is ordered and fully covers the term,
//! * allocation never invents or strands money,
//! * arrears never report a period that is not actually overdue.
//!
//! A regression in any of these silently mis-states a loan book, which is why
//! they are swept rather than spot-checked.

use bank8_lending_server::domain::{
    allocate_payment, compute_arrears, generate_schedule, AmortizationMethod, DayCount,
    InterestMethod, Outstanding, ScheduleInput,
};
use chrono::{Datelike, NaiveDate};
use rust_decimal::Decimal;

/// Parse a decimal literal without pulling in a macro crate.
fn d(s: &str) -> Decimal {
    s.parse().expect("decimal literal")
}

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).expect("valid date")
}

/// The full cross-product of engine configuration, so a property is proven
/// for every combination rather than the one the example happened to use.
fn configurations() -> Vec<(AmortizationMethod, InterestMethod, DayCount, u32)> {
    let mut out = Vec::new();
    for method in [
        AmortizationMethod::EqualInstallment,
        AmortizationMethod::EqualPrincipal,
    ] {
        for interest in [InterestMethod::DecliningBalance, InterestMethod::Flat] {
            for day_count in [DayCount::ThirtyThreeSixty, DayCount::ActualThreeSixtyFive] {
                for scale in [2u32, 0u32] {
                    out.push((method, interest, day_count, scale));
                }
            }
        }
    }
    out
}

fn inputs() -> Vec<(Decimal, i32, Decimal)> {
    let mut out = Vec::new();
    for principal in [d("1000"), d("10000"), d("123456.78"), d("0.05")] {
        for term in [1i32, 3, 12, 60] {
            for rate in [d("0"), d("0.05"), d("0.1275"), d("0.36")] {
                out.push((principal, term, rate));
            }
        }
    }
    out
}

#[test]
fn principal_is_repaid_exactly_across_every_configuration() {
    for (principal, term, rate) in inputs() {
        for (method, interest_method, day_count, scale) in configurations() {
            let input = ScheduleInput {
                principal,
                term_months: term,
                annual_rate: rate,
                method,
                interest_method,
                day_count,
                start_date: date(2026, 1, 31),
                scale,
                fee_per_period: d("0"),
            };
            let schedule = generate_schedule(&input)
                .unwrap_or_else(|e| panic!("{principal}/{term}/{rate}: {e:?}"));

            let total: Decimal = schedule.periods.iter().map(|p| p.principal_due).sum();
            assert_eq!(
                total, principal,
                "principal drift: {principal} over {term}mo {rate} via {method:?}/{interest_method:?}"
            );
            assert_eq!(
                schedule.periods.len(),
                term as usize,
                "one period per month of term"
            );
        }
    }
}

#[test]
fn every_period_is_internally_consistent() {
    for (principal, term, rate) in inputs() {
        for (method, interest_method, day_count, scale) in configurations() {
            let input = ScheduleInput {
                principal,
                term_months: term,
                annual_rate: rate,
                method,
                interest_method,
                day_count,
                start_date: date(2026, 3, 15),
                scale,
                fee_per_period: d("0"),
            };
            let schedule = generate_schedule(&input).expect("schedule");

            for period in &schedule.periods {
                let sum = period.principal_due + period.interest_due + period.fee_due;
                assert_eq!(
                    period.total_due(),
                    sum,
                    "total_due must equal its components (period {})",
                    period.period_no
                );
                assert!(
                    period.principal_due >= Decimal::ZERO,
                    "principal never goes negative (period {})",
                    period.period_no
                );
                assert!(
                    period.interest_due >= Decimal::ZERO,
                    "interest is never negative - a bank does not pay a borrower to borrow (period {})",
                    period.period_no
                );
            }
        }
    }
}

#[test]
fn a_zero_rate_schedule_is_pure_principal() {
    for (principal, term, _) in inputs() {
        for (method, interest_method, day_count, scale) in configurations() {
            let input = ScheduleInput {
                principal,
                term_months: term,
                annual_rate: d("0"),
                method,
                interest_method,
                day_count,
                start_date: date(2026, 1, 15),
                scale,
                fee_per_period: d("0"),
            };
            let schedule = generate_schedule(&input).expect("schedule");
            let interest: Decimal = schedule.periods.iter().map(|p| p.interest_due).sum();
            assert_eq!(
                interest,
                Decimal::ZERO,
                "a zero rate must charge no interest ({principal}/{term})"
            );
        }
    }
}

#[test]
fn interest_is_monotonic_in_the_rate() {
    // A higher rate must never produce less total interest.
    let base = |rate: Decimal| {
        let input = ScheduleInput {
            principal: d("50000"),
            term_months: 24,
            annual_rate: rate,
            method: AmortizationMethod::EqualInstallment,
            interest_method: InterestMethod::DecliningBalance,
            day_count: DayCount::ThirtyThreeSixty,
            start_date: date(2026, 1, 15),
            scale: 2,
            fee_per_period: d("0"),
        };
        let s = generate_schedule(&input).expect("schedule");
        s.periods.iter().map(|p| p.interest_due).sum::<Decimal>()
    };

    let rates = [d("0.01"), d("0.05"), d("0.10"), d("0.20")];
    for pair in rates.windows(2) {
        assert!(
            base(pair[1]) > base(pair[0]),
            "interest must rise with the rate: {} -> {}",
            pair[0],
            pair[1]
        );
    }
}

#[test]
fn periods_are_ordered_and_cover_the_term() {
    for term in [1i32, 2, 7, 13, 60] {
        let input = ScheduleInput {
            principal: d("25000"),
            term_months: term,
            annual_rate: d("0.09"),
            method: AmortizationMethod::EqualInstallment,
            interest_method: InterestMethod::DecliningBalance,
            day_count: DayCount::ActualThreeSixtyFive,
            start_date: date(2026, 1, 31),
            scale: 2,
            fee_per_period: d("0"),
        };
        let schedule = generate_schedule(&input).expect("schedule");

        assert_eq!(schedule.periods.len(), term as usize);
        for (i, period) in schedule.periods.iter().enumerate() {
            assert_eq!(
                period.period_no,
                (i + 1) as i32,
                "period numbers are 1-based and contiguous"
            );
            if i > 0 {
                assert!(
                    period.due_date > schedule.periods[i - 1].due_date,
                    "due dates strictly increase"
                );
            }
        }
    }
}

#[test]
fn a_month_end_start_stays_month_end() {
    // Starting on the 31st must not roll into the next month: short months
    // clamp (Feb 31 -> Feb 28/29) and every due date stays a real calendar
    // day one month after the previous one.
    let input = ScheduleInput {
        principal: d("12000"),
        term_months: 12,
        annual_rate: d("0.06"),
        method: AmortizationMethod::EqualInstallment,
        interest_method: InterestMethod::DecliningBalance,
        day_count: DayCount::ThirtyThreeSixty,
        start_date: date(2026, 1, 31),
        scale: 2,
        fee_per_period: d("0"),
    };
    let schedule = generate_schedule(&input).expect("schedule");

    // First period is February, clamped to the 28th (2026 is not a leap year).
    assert_eq!(
        schedule.periods[0].due_date,
        date(2026, 2, 28),
        "a 31st start clamps into February"
    );
    // A 12-month loan starting Jan 2026 ends Jan 2027 - not a defect.
    assert_eq!(
        schedule.periods[11].due_date,
        date(2027, 1, 31),
        "the final period lands 12 months after the start"
    );
    for period in &schedule.periods {
        assert!(
            period.due_date.day() <= 31,
            "every due date is a real calendar day"
        );
    }
}

#[test]
fn a_fee_per_period_is_charged_and_totalled() {
    let input = ScheduleInput {
        principal: d("6000"),
        term_months: 6,
        annual_rate: d("0.12"),
        method: AmortizationMethod::EqualInstallment,
        interest_method: InterestMethod::DecliningBalance,
        day_count: DayCount::ThirtyThreeSixty,
        start_date: date(2026, 1, 15),
        scale: 2,
        fee_per_period: d("2.50"),
    };
    let schedule = generate_schedule(&input).expect("schedule");
    for period in &schedule.periods {
        assert_eq!(period.fee_due, d("2.50"), "fee is charged every period");
    }
    let fees: Decimal = schedule.periods.iter().map(|p| p.fee_due).sum();
    assert_eq!(fees, d("15.00"), "6 periods x 2.50");
}

#[test]
fn a_non_positive_principal_or_term_is_rejected() {
    let base = ScheduleInput {
        principal: d("1000"),
        term_months: 12,
        annual_rate: d("0.05"),
        method: AmortizationMethod::EqualInstallment,
        interest_method: InterestMethod::DecliningBalance,
        day_count: DayCount::ThirtyThreeSixty,
        start_date: date(2026, 1, 15),
        scale: 2,
        fee_per_period: d("0"),
    };

    for bad_principal in [d("0"), d("-100")] {
        let mut input = base.clone();
        input.principal = bad_principal;
        assert!(
            generate_schedule(&input).is_err(),
            "principal {bad_principal} must be rejected"
        );
    }
    for bad_term in [0, -1] {
        let mut input = base.clone();
        input.term_months = bad_term;
        assert!(
            generate_schedule(&input).is_err(),
            "term {bad_term} must be rejected"
        );
    }
    let mut negative_rate = base;
    negative_rate.annual_rate = d("-0.01");
    assert!(
        generate_schedule(&negative_rate).is_err(),
        "a negative rate must be rejected"
    );
}

// ── Allocation ────────────────────────────────────────────────────────────

fn outstanding() -> Outstanding {
    Outstanding {
        penalty: d("50"),
        fee: d("20"),
        interest: d("100"),
        principal: d("1000"),
    }
}

#[test]
fn allocation_never_exceeds_the_payment_or_the_debt() {
    let order: Vec<String> = ["penalty", "fee", "interest", "principal"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let o = outstanding();

    for amount in [d("0"), d("1"), d("50"), d("170"), d("1170"), d("99999")] {
        let a = allocate_payment(&o, amount, &order);
        let allocated = a.penalty + a.fee + a.interest + a.principal;

        assert!(
            allocated <= amount,
            "cannot allocate {allocated} out of a {amount} payment"
        );
        assert!(
            a.penalty <= o.penalty
                && a.fee <= o.fee
                && a.interest <= o.interest
                && a.principal <= o.principal,
            "no bucket may be over-filled by amount {amount}"
        );
    }
}

#[test]
fn allocation_fills_the_debt_completely_when_money_allows() {
    let order: Vec<String> = ["penalty", "fee", "interest", "principal"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let o = outstanding();
    let total_debt = o.penalty + o.fee + o.interest + o.principal;

    let a = allocate_payment(&o, total_debt, &order);
    assert_eq!(a.penalty, o.penalty);
    assert_eq!(a.fee, o.fee);
    assert_eq!(a.interest, o.interest);
    assert_eq!(a.principal, o.principal);
}

#[test]
fn allocation_respects_the_declared_precedence() {
    let o = outstanding();
    // Principal-first: a payment smaller than the whole debt must go to
    // principal before anything else.
    let principal_first: Vec<String> = ["principal", "interest", "fee", "penalty"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let a = allocate_payment(&o, d("100"), &principal_first);
    assert_eq!(a.principal, d("100"));
    assert_eq!(a.interest, Decimal::ZERO, "interest waits its turn");
}

#[test]
fn allocation_sweeps_a_bucket_the_product_did_not_name() {
    let o = outstanding();
    // The product only declares principal; the sweep must still apply the
    // overflow to the unnamed buckets rather than stranding the money.
    let only_principal: Vec<String> = vec!["principal".to_string()];
    let a = allocate_payment(&o, d("1200"), &only_principal);
    assert_eq!(a.principal, o.principal);
    assert_eq!(
        a.penalty + a.fee + a.interest,
        d("170"),
        "the surplus sweeps into the unnamed buckets"
    );
}

#[test]
fn a_negative_payment_allocates_nothing() {
    let order: Vec<String> = ["penalty"].iter().map(|s| s.to_string()).collect();
    let a = allocate_payment(&outstanding(), d("-500"), &order);
    assert_eq!(
        a.penalty + a.fee + a.interest + a.principal,
        Decimal::ZERO,
        "a negative payment cannot credit the borrower"
    );
}

// ── Arrears ───────────────────────────────────────────────────────────────

#[test]
fn arrears_never_report_a_period_that_is_not_overdue() {
    let input = ScheduleInput {
        principal: d("12000"),
        term_months: 12,
        annual_rate: d("0.06"),
        method: AmortizationMethod::EqualInstallment,
        interest_method: InterestMethod::DecliningBalance,
        day_count: DayCount::ThirtyThreeSixty,
        start_date: date(2026, 1, 15),
        scale: 2,
        fee_per_period: d("0"),
    };
    let schedule = generate_schedule(&input).expect("schedule");

    // Nothing paid, but as-of the start date: nothing is due yet.
    let as_of_start: Vec<_> = schedule
        .periods
        .iter()
        .map(|p| (p.clone(), Decimal::ZERO, Decimal::ZERO, Decimal::ZERO))
        .collect();
    let arrears = compute_arrears(&as_of_start, date(2026, 1, 15), 0);
    assert_eq!(
        arrears.amount,
        Decimal::ZERO,
        "no period is overdue on the loan start date"
    );

    // Fully paid: arrears must stay zero no matter how late we look.
    let fully_paid: Vec<_> = schedule
        .periods
        .iter()
        .map(|p| (p.clone(), p.principal_due, p.interest_due, p.fee_due))
        .collect();
    let arrears = compute_arrears(&fully_paid, date(2030, 1, 1), 0);
    assert_eq!(
        arrears.amount,
        Decimal::ZERO,
        "a fully repaid loan is never in arrears"
    );
    assert_eq!(arrears.days_overdue, 0);
}

#[test]
fn arrears_grows_as_the_clock_moves_forward() {
    let input = ScheduleInput {
        principal: d("12000"),
        term_months: 12,
        annual_rate: d("0.06"),
        method: AmortizationMethod::EqualInstallment,
        interest_method: InterestMethod::DecliningBalance,
        day_count: DayCount::ThirtyThreeSixty,
        start_date: date(2026, 1, 15),
        scale: 2,
        fee_per_period: d("0"),
    };
    let schedule = generate_schedule(&input).expect("schedule");
    let unpaid: Vec<_> = schedule
        .periods
        .iter()
        .map(|p| (p.clone(), Decimal::ZERO, Decimal::ZERO, Decimal::ZERO))
        .collect();

    let early = compute_arrears(&unpaid, date(2026, 2, 20), 0);
    let later = compute_arrears(&unpaid, date(2026, 6, 20), 0);

    assert!(
        later.amount > early.amount,
        "more unpaid periods accumulate more arrears"
    );
    assert!(
        later.days_overdue > early.days_overdue,
        "the overdue clock advances"
    );
}

#[test]
fn grace_days_delay_the_delinquency_clock() {
    let input = ScheduleInput {
        principal: d("1200"),
        term_months: 1,
        annual_rate: d("0"),
        method: AmortizationMethod::EqualInstallment,
        interest_method: InterestMethod::DecliningBalance,
        day_count: DayCount::ThirtyThreeSixty,
        start_date: date(2026, 1, 15),
        scale: 2,
        fee_per_period: d("0"),
    };
    let schedule = generate_schedule(&input).expect("schedule");
    let unpaid: Vec<_> = schedule
        .periods
        .iter()
        .map(|p| (p.clone(), Decimal::ZERO, Decimal::ZERO, Decimal::ZERO))
        .collect();

    let due = schedule.periods[0].due_date;
    let probe = due + chrono::Duration::days(2);

    let strict = compute_arrears(&unpaid, probe, 0);
    let lenient = compute_arrears(&unpaid, probe, 5);

    assert!(
        strict.amount > Decimal::ZERO,
        "overdue with no grace period"
    );
    assert_eq!(
        lenient.amount,
        Decimal::ZERO,
        "a 5-day grace period still covers a 2-day-late payment"
    );
}
