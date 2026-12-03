// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Pure lending logic - amortization, allocation, accrual, and arrears.
//!
//! This is the part of the service that must be exactly right, so it is
//! written as pure functions over its inputs and tested exhaustively:
//! schedule generation, repayment allocation, interest accrual, and
//! delinquency computation. Handlers and the cycle worker are thin
//! callers.
//!
//! # Rounding discipline
//!
//! Amortization cannot be exact in a fixed-scale currency, so the rule is
//! explicit rather than incidental: every period is rounded to the
//! currency scale **except the last**, which absorbs the residual. The
//! consequence is that `SUM(principal_due) == principal` by construction
//! and a schedule can never fail to close. A `closes_to_zero` check
//! reports the result rather than hiding it.

use chrono::{Datelike, Months, NaiveDate};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// The result of generating a schedule: periods plus their totals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedSchedule {
    pub periods: Vec<SchedulePeriod>,
    pub principal_total: Decimal,
    pub interest_total: Decimal,
    pub fee_total: Decimal,
    /// Whether the principal installments sum to the amount disbursed.
    pub closes_to_zero: bool,
}

/// One generated installment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedulePeriod {
    pub period_no: i32,
    pub due_date: NaiveDate,
    pub principal_due: Decimal,
    pub interest_due: Decimal,
    pub fee_due: Decimal,
}

impl SchedulePeriod {
    /// Total cash due for this period.
    pub fn total_due(&self) -> Decimal {
        self.principal_due + self.interest_due + self.fee_due
    }

    /// Outstanding (unpaid) amounts given the paid fields.
    pub fn outstanding(
        &self,
        principal_paid: Decimal,
        interest_paid: Decimal,
        fee_paid: Decimal,
    ) -> (Decimal, Decimal, Decimal) {
        (
            (self.principal_due - principal_paid).max(Decimal::ZERO),
            (self.interest_due - interest_paid).max(Decimal::ZERO),
            (self.fee_due - fee_paid).max(Decimal::ZERO),
        )
    }
}

/// Amortization method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AmortizationMethod {
    /// Equal total payment each period (annuity).
    EqualInstallment,
    /// Equal principal each period; payment declines.
    EqualPrincipal,
    /// Revolving: interest-only periods, principal due as a balloon at
    /// the final period (or on conversion to an amortizing schedule).
    ///
    /// A revolving line's availability is `commitment - drawn`, so a
    /// principal repayment restores what may be drawn again - the
    /// repayment path handles that; this method only states what is DUE
    /// each period: interest on the drawn balance, no scheduled principal
    /// until the balloon.
    InterestOnly,
}

impl AmortizationMethod {
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "equal_installment" => Some(Self::EqualInstallment),
            "equal_principal" => Some(Self::EqualPrincipal),
            "interest_only" => Some(Self::InterestOnly),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::EqualInstallment => "equal_installment",
            Self::EqualPrincipal => "equal_principal",
            Self::InterestOnly => "interest_only",
        }
    }
}

/// Interest method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterestMethod {
    /// Interest on the outstanding balance.
    DecliningBalance,
    /// Interest on the original principal for the whole term.
    Flat,
}

impl InterestMethod {
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "declining_balance" => Some(Self::DecliningBalance),
            "flat" => Some(Self::Flat),
            _ => None,
        }
    }
}

/// Day-count convention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DayCount {
    /// 30-day months, 360-day year.
    ThirtyThreeSixty,
    /// Actual days over 365.
    ActualThreeSixtyFive,
}

impl DayCount {
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "30_360" => Some(Self::ThirtyThreeSixty),
            "actual_365" => Some(Self::ActualThreeSixtyFive),
            _ => None,
        }
    }

    /// Year fraction between two dates under this convention.
    pub fn year_fraction(&self, from: NaiveDate, to: NaiveDate) -> Decimal {
        match self {
            Self::ThirtyThreeSixty => {
                // 30/360: every month counts as 30 days.
                let years = Decimal::from(to.year() - from.year());
                let months = Decimal::from(to.month() as i32 - from.month() as i32);
                let days = Decimal::from(to.day() as i32 - from.day() as i32);
                (years * Decimal::from(360) + months * Decimal::from(30) + days)
                    / Decimal::from(360)
            }
            Self::ActualThreeSixtyFive => {
                let days = Decimal::from((to - from).num_days());
                days / Decimal::from(365)
            }
        }
    }
}

/// Why a schedule could not be generated. Every variant is a refusal to
/// produce a plausible-but-wrong plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleError {
    /// Principal, term, or rate is out of range.
    InvalidInput { detail: String },
    /// The generated schedule does not amortize to zero.
    DoesNotClose { residual: Decimal },
}

impl std::fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInput { detail } => write!(f, "invalid schedule input: {detail}"),
            Self::DoesNotClose { residual } => {
                write!(f, "generated schedule leaves a residual of {residual}")
            }
        }
    }
}

impl std::error::Error for ScheduleError {}

/// Inputs to schedule generation.
#[derive(Debug, Clone)]
pub struct ScheduleInput {
    pub principal: Decimal,
    pub term_months: i32,
    /// Annual nominal rate as a fraction (e.g. 0.075 for 7.5%).
    pub annual_rate: Decimal,
    pub method: AmortizationMethod,
    pub interest_method: InterestMethod,
    pub day_count: DayCount,
    pub start_date: NaiveDate,
    /// Currency scale for rounding (2 for most currencies).
    pub scale: u32,
    /// Fixed per-period fee; zero when the product has none.
    pub fee_per_period: Decimal,
}

/// Generate an amortization schedule.
///
/// Guarantees, in order of importance:
/// 1. `SUM(principal_due) == principal` exactly (final period absorbs the
///    rounding residual).
/// 2. Periods are ordered, one per month from `start_date`, with due dates
///    clamped to a valid day of month.
/// 3. Interest is never negative and a zero-rate schedule is pure principal.
pub fn generate_schedule(input: &ScheduleInput) -> Result<GeneratedSchedule, ScheduleError> {
    if input.principal <= Decimal::ZERO {
        return Err(ScheduleError::InvalidInput {
            detail: format!("principal must be positive, got {}", input.principal),
        });
    }
    if input.term_months <= 0 {
        return Err(ScheduleError::InvalidInput {
            detail: format!("term_months must be positive, got {}", input.term_months),
        });
    }
    if input.annual_rate < Decimal::ZERO {
        return Err(ScheduleError::InvalidInput {
            detail: format!("annual_rate must be >= 0, got {}", input.annual_rate),
        });
    }

    let rounding = Decimal::new(1, input.scale);
    let n = Decimal::from(input.term_months);
    let monthly_rate = input.annual_rate / Decimal::from(12);
    let periods_count = input.term_months as usize;

    // Flat interest is computed on the original principal for the whole term.
    let flat_interest_per_period = if input.interest_method == InterestMethod::Flat {
        round_to(
            input.principal * input.annual_rate / Decimal::from(12),
            rounding,
        )
    } else {
        Decimal::ZERO
    };

    // Interest-only (revolving): every period but the last is interest on
    // the principal; the last is a balloon that takes the whole principal.
    // The schedule closes exactly by construction - the balloon IS the
    // remaining balance - so no annuity arithmetic is needed and no
    // residual can survive. Interest is computed on the full principal
    // each period: a revolving schedule's dues are stated against the
    // drawn balance at generation time, and the repayment path (which
    // knows the live drawn figure) restores availability on repayment.
    if input.method == AmortizationMethod::InterestOnly {
        let mut periods = Vec::with_capacity(periods_count);
        let mut interest_accum = Decimal::ZERO;
        let mut fee_accum = Decimal::ZERO;
        for i in 0..periods_count {
            let period_no = (i + 1) as i32;
            let is_last = i + 1 == periods_count;
            let due_date = add_months_clamped(input.start_date, period_no);
            let interest_due = match input.interest_method {
                InterestMethod::Flat => flat_interest_per_period,
                InterestMethod::DecliningBalance => {
                    round_to(input.principal * monthly_rate, rounding)
                }
            };
            let principal_due = if is_last {
                input.principal
            } else {
                Decimal::ZERO
            };
            interest_accum += interest_due;
            fee_accum += input.fee_per_period;
            periods.push(SchedulePeriod {
                period_no,
                due_date,
                principal_due,
                interest_due,
                fee_due: input.fee_per_period,
            });
        }
        return Ok(GeneratedSchedule {
            periods,
            principal_total: input.principal,
            interest_total: interest_accum,
            fee_total: fee_accum,
            closes_to_zero: true,
        });
    }

    // Interest-only (revolving): every period but the last is interest on
    // the full principal; the last is a balloon that takes the whole
    // principal. The schedule closes exactly by construction - the
    // balloon IS the remaining balance - so no annuity arithmetic is
    // needed and no residual can survive.
    if input.method == AmortizationMethod::InterestOnly {
        let mut periods = Vec::with_capacity(periods_count);
        let mut interest_accum = Decimal::ZERO;
        let mut fee_accum = Decimal::ZERO;
        for i in 0..periods_count {
            let period_no = (i + 1) as i32;
            let is_last = i + 1 == periods_count;
            let due_date = add_months_clamped(input.start_date, period_no);
            let interest_due = match input.interest_method {
                InterestMethod::Flat => flat_interest_per_period,
                InterestMethod::DecliningBalance => {
                    round_to(input.principal * monthly_rate, rounding)
                }
            };
            let principal_due = if is_last {
                input.principal
            } else {
                Decimal::ZERO
            };
            interest_accum += interest_due;
            fee_accum += input.fee_per_period;
            periods.push(SchedulePeriod {
                period_no,
                due_date,
                principal_due,
                interest_due,
                fee_due: input.fee_per_period,
            });
        }
        return Ok(GeneratedSchedule {
            periods,
            principal_total: input.principal,
            interest_total: interest_accum,
            fee_total: fee_accum,
            closes_to_zero: true,
        });
    }

    // The equal-installment payment, computed once and then held constant so
    // the final period can be solved exactly rather than drifting.
    let annuity_payment = if input.method == AmortizationMethod::EqualInstallment {
        if monthly_rate.is_zero() {
            round_to(input.principal / n, rounding)
        } else {
            // P * r / (1 - (1+r)^-n), using repeated division to stay in
            // Decimal without floating point.
            let mut discount = Decimal::ONE;
            for _ in 0..input.term_months {
                discount = discount / (Decimal::ONE + monthly_rate);
            }
            let denom = Decimal::ONE - discount;
            if denom <= Decimal::ZERO {
                return Err(ScheduleError::InvalidInput {
                    detail: "rate produced a non-positive annuity denominator".into(),
                });
            }
            round_to(input.principal * monthly_rate / denom, rounding)
        }
    } else {
        Decimal::ZERO
    };

    let fixed_principal_per_period = if input.method == AmortizationMethod::EqualPrincipal {
        round_to(input.principal / n, rounding)
    } else {
        Decimal::ZERO
    };

    let mut periods = Vec::with_capacity(periods_count);
    let mut balance = input.principal;
    let mut principal_accum = Decimal::ZERO;
    let mut interest_accum = Decimal::ZERO;
    let mut fee_accum = Decimal::ZERO;

    for i in 0..periods_count {
        let period_no = (i + 1) as i32;
        let is_last = i + 1 == periods_count;
        let due_date = add_months_clamped(input.start_date, period_no);

        // Interest for this period, on the balance BEFORE this installment.
        let interest_due = match input.interest_method {
            InterestMethod::Flat => flat_interest_per_period,
            InterestMethod::DecliningBalance => round_to(balance * monthly_rate, rounding),
        };

        // Principal for this period. The final period always takes the
        // remaining balance - this is what makes the schedule close.
        let principal_due = if is_last {
            balance
        } else {
            match input.method {
                AmortizationMethod::EqualPrincipal => fixed_principal_per_period,
                AmortizationMethod::EqualInstallment => {
                    let p = annuity_payment - interest_due;
                    // Guard: a payment smaller than the interest (which only
                    // happens on a badly configured product) must not produce
                    // negative amortization silently.
                    //
                    // Note this rejects a NEGATIVE principal, not a zero one:
                    // at a coarse currency scale (e.g. a zero-decimal currency
                    // with a very small principal) `annuity_payment` can round
                    // to zero. That is a real, transparent schedule - the
                    // earlier periods are due nothing and the final period
                    // absorbs the whole balance - and it still closes exactly.
                    // Rejecting it would block a legitimate loan instead.
                    if p < Decimal::ZERO {
                        return Err(ScheduleError::InvalidInput {
                            detail: format!(
                                "installment {annuity_payment} does not cover interest {interest_due} at period {period_no}"
                            ),
                        });
                    }
                    round_to(p, rounding)
                }
                // Unreachable: the interest-only schedule returns early
                // above (its balloon IS the balance, no annuity math).
                AmortizationMethod::InterestOnly => Decimal::ZERO,
            }
        };

        // Never over-amortize before the final period.
        let principal_due = principal_due.min(balance).max(Decimal::ZERO);
        balance -= principal_due;
        principal_accum += principal_due;
        interest_accum += interest_due;
        fee_accum += input.fee_per_period;

        periods.push(SchedulePeriod {
            period_no,
            due_date,
            principal_due,
            interest_due,
            fee_due: input.fee_per_period,
        });
    }

    // The design's central assertion: principal installments sum to the
    // amount disbursed. A residual here is a defect, not a rounding quirk,
    // because the last period takes the remaining balance verbatim.
    let residual = input.principal - principal_accum;
    if residual != Decimal::ZERO {
        return Err(ScheduleError::DoesNotClose { residual });
    }

    Ok(GeneratedSchedule {
        periods,
        principal_total: principal_accum,
        interest_total: interest_accum,
        fee_total: fee_accum,
        closes_to_zero: true,
    })
}

fn round_to(value: Decimal, step: Decimal) -> Decimal {
    (value / step).round() * step
}

/// Add months, clamping the day to the target month's length (so a loan
/// starting on the 31st has a 28/29/30 February payment rather than an
/// invalid date).
pub fn add_months_clamped(base: NaiveDate, months: i32) -> NaiveDate {
    let target = match base.checked_add_months(Months::new(months.unsigned_abs())) {
        Some(d) => d,
        None => return base,
    };
    let last_day = last_day_of_month(target.year(), target.month());
    if target.day() > last_day {
        NaiveDate::from_ymd_opt(target.year(), target.month(), last_day).unwrap_or(target)
    } else {
        target
    }
}

fn last_day_of_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    match NaiveDate::from_ymd_opt(ny, nm, 1) {
        Some(next) => next.pred_opt().map(|d| d.day()).unwrap_or(28),
        None => 28,
    }
}

/// A repayment split across the allocation buckets.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Allocation {
    pub penalty: Decimal,
    pub fee: Decimal,
    pub interest: Decimal,
    pub principal: Decimal,
    /// Amount left over after the whole debt was settled.
    pub overpayment: Decimal,
}

impl Allocation {
    pub fn total_applied(&self) -> Decimal {
        self.penalty + self.fee + self.interest + self.principal
    }
}

/// Outstanding amounts at the moment a repayment is applied.
#[derive(Debug, Clone, Default)]
pub struct Outstanding {
    pub penalty: Decimal,
    pub fee: Decimal,
    pub interest: Decimal,
    pub principal: Decimal,
}

/// Apply a repayment in the product's declared precedence.
///
/// The precedence is data (`allocation_order`), so a product that pays fees
/// before interest behaves differently without a code change. Anything left
/// after every bucket is filled becomes an overpayment - never a silent
/// excess and never a negative balance.
pub fn allocate_payment(
    outstanding: &Outstanding,
    amount: Decimal,
    order: &[String],
) -> Allocation {
    let mut remaining = amount.max(Decimal::ZERO);
    let mut out = Allocation::default();

    // Iterate the declared order, then sweep any bucket the product did not
    // name so money is never stranded in a bucket nobody asked about.
    let mut visited: Vec<&str> = Vec::new();
    for bucket in order.iter().map(|s| s.as_str()) {
        if bucket.trim().is_empty() || visited.contains(&bucket) {
            continue;
        }
        visited.push(bucket);
        let take = match bucket {
            "penalty" => fill(&mut out.penalty, &mut remaining, outstanding.penalty),
            "fee" => fill(&mut out.fee, &mut remaining, outstanding.fee),
            "interest" => fill(&mut out.interest, &mut remaining, outstanding.interest),
            "principal" => fill(&mut out.principal, &mut remaining, outstanding.principal),
            _ => Decimal::ZERO,
        };
        let _ = take;
    }
    for bucket in ["penalty", "fee", "interest", "principal"] {
        if visited.contains(&bucket) {
            continue;
        }
        match bucket {
            "penalty" => {
                fill(&mut out.penalty, &mut remaining, outstanding.penalty);
            }
            "fee" => {
                fill(&mut out.fee, &mut remaining, outstanding.fee);
            }
            "interest" => {
                fill(&mut out.interest, &mut remaining, outstanding.interest);
            }
            "principal" => {
                fill(&mut out.principal, &mut remaining, outstanding.principal);
            }
            _ => {}
        }
    }

    out.overpayment = remaining;
    out
}

fn fill(bucket: &mut Decimal, remaining: &mut Decimal, owed: Decimal) -> Decimal {
    let take = owed.min(*remaining).max(Decimal::ZERO);
    *bucket += take;
    *remaining -= take;
    take
}

/// Parse an allocation order string (`"penalty,fee,interest,principal"`).
pub fn parse_allocation_order(s: &str) -> Vec<String> {
    s.split(',')
        .map(|p| p.trim().to_ascii_lowercase())
        .filter(|p| !p.is_empty())
        .collect()
}

/// Daily interest accrual on an outstanding principal.
///
/// Uses the day-count convention for the year fraction over one day, so a
/// 30/360 product accrues exactly 1/360 of the annual rate per day rather
/// than 1/365.
pub fn accrual_for_day(
    outstanding_principal: Decimal,
    annual_rate: Decimal,
    day_count: DayCount,
    scale: u32,
) -> Decimal {
    if outstanding_principal <= Decimal::ZERO || annual_rate <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    let rounding = Decimal::new(1, scale);
    let daily = match day_count {
        DayCount::ThirtyThreeSixty => annual_rate / Decimal::from(360),
        DayCount::ActualThreeSixtyFive => annual_rate / Decimal::from(365),
    };
    round_to(outstanding_principal * daily, rounding)
}

/// Arrears summary for a loan as of a date.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arrears {
    pub days_overdue: i32,
    pub amount: Decimal,
    pub oldest_due_date: Option<NaiveDate>,
}

/// Compute arrears from unpaid periods as of `as_of`.
///
/// An installment becomes overdue the day *after* its due date plus grace,
/// so a payment made on the due date is never late.
pub fn compute_arrears(
    periods: &[(SchedulePeriod, Decimal, Decimal, Decimal)],
    as_of: NaiveDate,
    grace_days: i64,
) -> Arrears {
    let mut days_overdue = 0;
    let mut amount = Decimal::ZERO;
    let mut oldest: Option<NaiveDate> = None;

    for (period, principal_paid, interest_paid, fee_paid) in periods {
        let (p, i, f) = period.outstanding(*principal_paid, *interest_paid, *fee_paid);
        let unpaid = p + i + f;
        if unpaid <= Decimal::ZERO {
            continue;
        }
        let overdue_on = period.due_date + chrono::Duration::days(grace_days + 1);
        if as_of >= overdue_on {
            let d = (as_of - period.due_date).num_days() as i32;
            days_overdue = days_overdue.max(d);
            amount += unpaid;
            oldest = match oldest {
                Some(existing) if existing <= period.due_date => Some(existing),
                _ => Some(period.due_date),
            };
        }
    }

    Arrears {
        days_overdue,
        amount,
        oldest_due_date: oldest,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(s: &str) -> Decimal {
        s.parse().expect("valid decimal")
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).expect("valid date")
    }

    fn base_input() -> ScheduleInput {
        ScheduleInput {
            principal: dec("12000.00"),
            term_months: 12,
            annual_rate: Decimal::ZERO,
            method: AmortizationMethod::EqualInstallment,
            interest_method: InterestMethod::DecliningBalance,
            day_count: DayCount::ActualThreeSixtyFive,
            start_date: d(2026, 1, 15),
            scale: 2,
            fee_per_period: Decimal::ZERO,
        }
    }

    // ── Schedule generation ────────────────────────────────────────────

    #[test]
    fn zero_rate_equal_installment_divides_principal_exactly() {
        let s = generate_schedule(&base_input()).expect("schedule");
        assert_eq!(s.periods.len(), 12);
        assert_eq!(s.principal_total, dec("12000.00"), "principal must close");
        assert_eq!(s.interest_total, Decimal::ZERO);
        assert!(s.closes_to_zero);
        for p in &s.periods {
            assert_eq!(p.principal_due, dec("1000.00"));
            assert_eq!(p.interest_due, Decimal::ZERO);
        }
    }

    // ── Interest-only (revolving) schedules ───────────────────────────

    #[test]
    fn interest_only_charges_interest_each_period_and_balloons_the_principal() {
        let mut input = base_input();
        input.method = AmortizationMethod::InterestOnly;
        input.annual_rate = dec("0.12"); // 1% monthly on 12000 = 120.00
        let s = generate_schedule(&input).expect("schedule");

        assert_eq!(s.periods.len(), 12);
        assert!(s.closes_to_zero);
        // Every period but the last is interest-only: no principal due.
        for p in &s.periods[..11] {
            assert_eq!(p.principal_due, Decimal::ZERO);
            assert_eq!(p.interest_due, dec("120.00"));
        }
        // The final period is the balloon: the whole principal, plus its
        // own interest.
        let last = s.periods.last().expect("last period");
        assert_eq!(last.principal_due, dec("12000.00"));
        assert_eq!(last.interest_due, dec("120.00"));
        // Principal sums to the drawn amount exactly.
        assert_eq!(s.principal_total, dec("12000.00"));
        assert_eq!(s.interest_total, dec("1440.00"));
    }

    #[test]
    fn interest_only_with_flat_interest_uses_the_flat_figure() {
        let mut input = base_input();
        input.method = AmortizationMethod::InterestOnly;
        input.interest_method = InterestMethod::Flat;
        input.annual_rate = dec("0.12");
        let s = generate_schedule(&input).expect("schedule");
        // Flat interest: the same figure every period, on the original
        // principal.
        for p in &s.periods {
            assert_eq!(p.interest_due, dec("120.00"));
        }
        assert_eq!(
            s.periods.last().expect("last").principal_due,
            dec("12000.00")
        );
    }

    #[test]
    fn interest_only_zero_rate_is_a_pure_balloon() {
        let mut input = base_input();
        input.method = AmortizationMethod::InterestOnly;
        let s = generate_schedule(&input).expect("schedule");
        assert_eq!(s.interest_total, Decimal::ZERO);
        for p in &s.periods[..11] {
            assert_eq!(p.principal_due, Decimal::ZERO);
            assert_eq!(p.interest_due, Decimal::ZERO);
        }
        assert_eq!(
            s.periods.last().expect("last").principal_due,
            dec("12000.00")
        );
    }

    #[test]
    fn equal_principal_is_flat_principal_declining_interest() {
        let mut input = base_input();
        input.method = AmortizationMethod::EqualPrincipal;
        input.annual_rate = dec("0.12");
        let s = generate_schedule(&input).expect("schedule");

        assert_eq!(s.principal_total, dec("12000.00"));
        // Principal is constant at 1000 for the first 11 periods.
        for p in &s.periods[..11] {
            assert_eq!(p.principal_due, dec("1000.00"));
        }
        // Interest declines as the balance falls.
        assert!(s.periods[0].interest_due > s.periods[11].interest_due);
        // 12 periods at 1000 principal + interest = total paid.
        assert_eq!(s.interest_total > Decimal::ZERO, true);
    }

    #[test]
    fn equal_installment_payment_is_constant_apart_from_the_last() {
        let mut input = base_input();
        input.annual_rate = dec("0.06");
        let s = generate_schedule(&input).expect("schedule");

        let first_total = s.periods[0].total_due();
        for p in &s.periods[1..11] {
            let diff = (p.total_due() - first_total).abs();
            assert!(
                diff <= dec("0.02"),
                "installment {} drifted by {diff} from {first_total}",
                p.period_no
            );
        }
        assert_eq!(s.principal_total, dec("12000.00"), "principal must close");
    }

    #[test]
    fn final_period_absorbs_the_rounding_residual() {
        // 1000 over 3 periods does not divide evenly - the last must take the
        // remainder or the loan never closes.
        let mut input = base_input();
        input.principal = dec("1000.00");
        input.term_months = 3;
        let s = generate_schedule(&input).expect("schedule");
        assert_eq!(s.principal_total, dec("1000.00"), "must close exactly");
        let sum: Decimal = s.periods.iter().map(|p| p.principal_due).sum();
        assert_eq!(sum, dec("1000.00"));
    }

    #[test]
    fn flat_interest_is_charged_on_original_principal() {
        let mut input = base_input();
        input.interest_method = InterestMethod::Flat;
        input.annual_rate = dec("0.12");
        input.method = AmortizationMethod::EqualPrincipal;
        let s = generate_schedule(&input).expect("schedule");
        // 12000 * 12% / 12 = 120 every period, regardless of balance.
        for p in &s.periods {
            assert_eq!(p.interest_due, dec("120.00"));
        }
        assert_eq!(s.interest_total, dec("1440.00"));
    }

    #[test]
    fn fees_are_per_period_and_totalled() {
        let mut input = base_input();
        input.fee_per_period = dec("2.50");
        let s = generate_schedule(&input).expect("schedule");
        assert_eq!(s.fee_total, dec("30.00"));
        assert_eq!(s.periods[0].fee_due, dec("2.50"));
    }

    #[test]
    fn due_dates_clamp_to_short_months() {
        let mut input = base_input();
        input.start_date = d(2026, 1, 31);
        input.term_months = 3;
        let s = generate_schedule(&input).expect("schedule");
        // Feb 2026 has 28 days.
        assert_eq!(s.periods[0].due_date, d(2026, 2, 28));
        assert_eq!(s.periods[1].due_date, d(2026, 3, 31));
    }

    #[test]
    fn leap_year_february_clamps_to_29() {
        let mut input = base_input();
        input.start_date = d(2028, 1, 31);
        input.term_months = 1;
        let s = generate_schedule(&input).expect("schedule");
        assert_eq!(s.periods[0].due_date, d(2028, 2, 29));
    }

    #[test]
    fn rejects_invalid_inputs() {
        let mut input = base_input();
        input.principal = Decimal::ZERO;
        assert!(matches!(
            generate_schedule(&input),
            Err(ScheduleError::InvalidInput { .. })
        ));

        let mut input = base_input();
        input.term_months = 0;
        assert!(matches!(
            generate_schedule(&input),
            Err(ScheduleError::InvalidInput { .. })
        ));

        let mut input = base_input();
        input.annual_rate = dec("-0.01");
        assert!(matches!(
            generate_schedule(&input),
            Err(ScheduleError::InvalidInput { .. })
        ));
    }

    // ── Allocation ─────────────────────────────────────────────────────

    fn default_order() -> Vec<String> {
        parse_allocation_order("penalty,fee,interest,principal")
    }

    #[test]
    fn allocation_follows_the_declared_precedence() {
        let out = Outstanding {
            penalty: dec("5.00"),
            fee: dec("10.00"),
            interest: dec("20.00"),
            principal: dec("100.00"),
        };
        // 40 covers penalty + fee + part of interest.
        let a = allocate_payment(&out, dec("40.00"), &default_order());
        assert_eq!(a.penalty, dec("5.00"));
        assert_eq!(a.fee, dec("10.00"));
        assert_eq!(
            a.interest,
            dec("25.00").min(dec("20.00") + dec("5.00")) - dec("5.00")
        );
        assert_eq!(a.total_applied(), dec("40.00"));
    }

    #[test]
    fn allocation_principal_first_order_changes_the_split() {
        let out = Outstanding {
            penalty: Decimal::ZERO,
            fee: Decimal::ZERO,
            interest: dec("20.00"),
            principal: dec("100.00"),
        };
        let a = allocate_payment(
            &out,
            dec("50.00"),
            &parse_allocation_order("principal,interest"),
        );
        assert_eq!(a.principal, dec("50.00"));
        assert_eq!(a.interest, Decimal::ZERO);
    }

    #[test]
    fn overpayment_is_reported_not_absorbed() {
        let out = Outstanding {
            penalty: Decimal::ZERO,
            fee: Decimal::ZERO,
            interest: dec("10.00"),
            principal: dec("10.00"),
        };
        let a = allocate_payment(&out, dec("50.00"), &default_order());
        assert_eq!(a.total_applied(), dec("20.00"));
        assert_eq!(a.overpayment, dec("30.00"), "excess must be explicit");
    }

    #[test]
    fn unnamed_buckets_are_still_swept() {
        // A product that only names principal must not strand interest.
        let out = Outstanding {
            penalty: Decimal::ZERO,
            fee: Decimal::ZERO,
            interest: dec("15.00"),
            principal: dec("15.00"),
        };
        let a = allocate_payment(&out, dec("100.00"), &parse_allocation_order("principal"));
        assert_eq!(a.principal, dec("15.00"));
        assert_eq!(a.interest, dec("15.00"), "interest must still be settled");
    }

    #[test]
    fn zero_payment_allocates_nothing() {
        let out = Outstanding {
            penalty: dec("1.00"),
            fee: dec("1.00"),
            interest: dec("1.00"),
            principal: dec("1.00"),
        };
        let a = allocate_payment(&out, Decimal::ZERO, &default_order());
        assert_eq!(a.total_applied(), Decimal::ZERO);
        assert_eq!(a.overpayment, Decimal::ZERO);
    }

    // ── Accrual & arrears ──────────────────────────────────────────────

    #[test]
    fn daily_accrual_honours_the_day_count() {
        let principal = dec("10000.00");
        let rate = dec("0.36"); // 36% so the arithmetic is obvious
                                // 30/360: 36%/360 = 0.1% per day = 10.00
        assert_eq!(
            accrual_for_day(principal, rate, DayCount::ThirtyThreeSixty, 2),
            dec("10.00")
        );
        // actual/365 accrues slightly less.
        assert!(accrual_for_day(principal, rate, DayCount::ActualThreeSixtyFive, 2) < dec("10.00"));
    }

    #[test]
    fn accrual_is_zero_without_principal_or_rate() {
        assert_eq!(
            accrual_for_day(
                Decimal::ZERO,
                dec("0.05"),
                DayCount::ActualThreeSixtyFive,
                2
            ),
            Decimal::ZERO
        );
        assert_eq!(
            accrual_for_day(
                dec("100.00"),
                Decimal::ZERO,
                DayCount::ActualThreeSixtyFive,
                2
            ),
            Decimal::ZERO
        );
    }

    fn one_period_due(due: NaiveDate) -> (SchedulePeriod, Decimal, Decimal, Decimal) {
        (
            SchedulePeriod {
                period_no: 1,
                due_date: due,
                principal_due: dec("100.00"),
                interest_due: dec("10.00"),
                fee_due: Decimal::ZERO,
            },
            Decimal::ZERO,
            Decimal::ZERO,
            Decimal::ZERO,
        )
    }

    #[test]
    fn payment_on_the_due_date_is_never_late() {
        let due = d(2026, 3, 1);
        let arrears = compute_arrears(&[one_period_due(due)], due, 0);
        assert_eq!(arrears.days_overdue, 0);
        assert_eq!(arrears.amount, Decimal::ZERO);
    }

    #[test]
    fn grace_days_delay_delinquency() {
        let due = d(2026, 3, 1);
        let periods = [one_period_due(due)];
        // 3 days after due, with 5 days grace → not yet delinquent.
        let a = compute_arrears(&periods, d(2026, 3, 4), 5);
        assert_eq!(a.days_overdue, 0);
        // 7 days after due, grace exhausted → delinquent.
        let a = compute_arrears(&periods, d(2026, 3, 8), 5);
        assert!(a.days_overdue > 0);
        assert_eq!(a.amount, dec("110.00"));
    }

    #[test]
    fn fully_paid_period_contributes_no_arrears() {
        let due = d(2026, 3, 1);
        let (period, _, _, _) = one_period_due(due);
        let periods = [(period.clone(), dec("100.00"), dec("10.00"), Decimal::ZERO)];
        let a = compute_arrears(&periods, d(2026, 6, 1), 0);
        assert_eq!(a.amount, Decimal::ZERO);
        assert_eq!(a.days_overdue, 0);
    }

    #[test]
    fn arrears_sums_every_unpaid_period_and_reports_the_oldest() {
        let p1 = one_period_due(d(2026, 1, 1));
        let p2 = one_period_due(d(2026, 2, 1));
        let a = compute_arrears(&[p1, p2], d(2026, 3, 15), 0);
        assert_eq!(a.amount, dec("220.00"), "both periods are outstanding");
        assert_eq!(a.oldest_due_date, Some(d(2026, 1, 1)));
    }

    #[test]
    fn year_fraction_conventions_differ() {
        let from = d(2026, 1, 1);
        let to = d(2026, 7, 1);
        let a360 = DayCount::ThirtyThreeSixty.year_fraction(from, to);
        let a365 = DayCount::ActualThreeSixtyFive.year_fraction(from, to);
        // 30/360 sees exactly 6 months = 0.5 years.
        assert_eq!(a360, dec("0.5"));
        // actual/365 sees 181 days.
        assert_eq!(a365, dec("181") / dec("365"));
    }
}
