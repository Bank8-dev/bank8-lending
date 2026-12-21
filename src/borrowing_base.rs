// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Maple8:Credit
// SPDX-License-Identifier: Apache-2.0

//! Maple8:Credit - pure decisioning logic.
//!
//! The certificate computation and the authorization decision are pure
//! functions of their inputs, asserted without a database, so every
//! money-adjacent rule in this service is provable here first. The
//! design rules that make the engine trustworthy (DESIGN.md §3.2):
//!
//! - **The certificate is immutable per day.** Intraday swings cause
//!   authorization thrash; the recompute is the only thing that changes
//!   the limit, and it is idempotent per (line, day).
//! - **Pending authorizations consume the limit.** Availability is the
//!   limit less drawn less held - the hold is the reservation, and a
//!   second authorization must see the first one's reservation.
//! - **Timeout always declines.** A decline costs an annoyed customer;
//!   a wrong approval costs money and a charge-off.
//! - **Never additive without a ceiling.** Sub-limits are individually
//!   correct and jointly dangerous; the combined ceiling is a hard
//!   percentage of total collateral, not a sum.
//!
//! Money is `rust_decimal` end to end; every split allocates by
//! remainder so the parts sum to the whole.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// One collateral class entry in an LTV ladder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LtvEntry {
    /// The collateral class key (`securities`, `property`, `cash`).
    pub class: String,
    /// The fraction of the class's value that may be lent (0.5 = 50%).
    pub ltv: Decimal,
    /// An optional concentration cap: this class may not contribute
    /// more than this fraction of the total limit.
    pub cap_pct: Option<Decimal>,
}

/// A versioned LTV policy: the ladder plus the hard rules.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LtvPolicy {
    /// The ladder, ordered by class.
    pub entries: Vec<LtvEntry>,
    /// The hard combined ceiling: total credit may not exceed this
    /// fraction of TOTAL collateral value, regardless of headroom in
    /// any sub-limit.
    pub combined_ceiling: Decimal,
    /// A reading older than this many hours is stale and contributes
    /// zero (never the last value).
    pub stale_after_hours: i64,
}

/// One collateral reading as the computation sees it.
#[derive(Debug, Clone)]
pub struct CollateralReading {
    pub class: String,
    /// The reading's value; underwriting consumes the LOW end of the
    /// confidence interval when one exists, never the point estimate.
    pub effective_value: Decimal,
    /// What is already secured against the asset - the first mortgage and
    /// any other charge already registered on a property. Zero for a
    /// securities position. A second charge sits behind the first, so the
    /// class lends its LTV share of value LESS this figure (DESIGN.md "A
    /// property counts as EQUITY, not as its price").
    pub encumbrance: Decimal,
    /// Whether the reading is fresh (within the policy's stale window).
    pub fresh: bool,
}

/// A computed certificate breakdown row (the transparency contract).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CertificateRow {
    pub key: String,
    pub label: String,
    pub amount: Decimal,
}

/// The computed certificate - the day's immutable truth.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComputedCertificate {
    /// The total value of fresh collateral counted.
    pub collateral_total: Decimal,
    /// What the ladder lends against it (pre-ceiling).
    pub lendable: Decimal,
    /// The hard combined ceiling applied.
    pub credit_limit: Decimal,
    pub drawn: Decimal,
    pub held: Decimal,
    /// `limit - drawn - held`, floored at zero.
    pub available: Decimal,
    /// The plain-language breakdown, ordered, ending at `available`.
    pub rows: Vec<CertificateRow>,
}

/// Why a certificate could not be computed. Every variant is a refusal
/// to produce a plausible-but-wrong limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CertificateError {
    /// A negative input; money never goes negative on the way in.
    NegativeInput { detail: String },
    /// The policy's ceiling is outside (0, 1].
    InvalidCeiling { ceiling: Decimal },
}

impl std::fmt::Display for CertificateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NegativeInput { detail } => {
                write!(f, "invalid certificate input: {detail}")
            }
            Self::InvalidCeiling { ceiling } => {
                write!(f, "combined ceiling must be in (0, 1], got {ceiling}")
            }
        }
    }
}

impl std::error::Error for CertificateError {}

/// Compute a certificate: fresh readings -> ladder -> ceiling ->
/// availability.
///
/// Rules, in order:
/// 1. A stale reading contributes ZERO - never the last value, because a
///    stale price is a guess wearing yesterday's date.
/// 2. Each class lends `value * ltv`, capped at its optional
///    concentration share of the total collateral.
/// 3. The combined ceiling is the hard stop: `min(lendable, ceiling *
///    total collateral)`. A sub-limit's headroom never beats the
///    ceiling.
/// 4. Availability is `limit - drawn - held`, floored at zero: held is
///    the pending authorizations, and they consume the limit until
///    captured or released.
pub fn compute_certificate(
    policy: &LtvPolicy,
    readings: &[CollateralReading],
    drawn: Decimal,
    held: Decimal,
) -> Result<ComputedCertificate, CertificateError> {
    if !(Decimal::ZERO < policy.combined_ceiling && policy.combined_ceiling <= Decimal::ONE) {
        return Err(CertificateError::InvalidCeiling {
            ceiling: policy.combined_ceiling,
        });
    }
    if drawn < Decimal::ZERO || held < Decimal::ZERO {
        return Err(CertificateError::NegativeInput {
            detail: "drawn and held must not be negative".into(),
        });
    }

    let mut rows: Vec<CertificateRow> = Vec::new();

    // 1. Fresh collateral only.
    let collateral_total: Decimal = readings
        .iter()
        .filter(|r| r.fresh)
        .map(|r| r.effective_value)
        .sum();
    rows.push(CertificateRow {
        key: "collateral_total".into(),
        label: "Collateral counted (fresh readings)".into(),
        amount: collateral_total,
    });

    // 2. The ladder, per class, with the concentration cap. A class that
    //    carries an existing charge (a property behind a first mortgage)
    //    lends its LTV share of value LESS that charge: a second charge
    //    sits behind the first, so the prior lender is paid before this
    //    line is. Floored at zero - an underwater property contributes
    //    nothing, never a negative lendable.
    let mut lendable = Decimal::ZERO;
    let mut encumbrance_total = Decimal::ZERO;
    for entry in &policy.entries {
        let fresh_in_class = readings
            .iter()
            .filter(|r| r.fresh && r.class == entry.class);
        let class_value: Decimal = fresh_in_class.clone().map(|r| r.effective_value).sum();
        let class_encumbrance: Decimal = fresh_in_class.map(|r| r.encumbrance).sum();
        encumbrance_total += class_encumbrance;
        if class_value <= Decimal::ZERO {
            continue;
        }
        let mut class_lendable = (class_value * entry.ltv - class_encumbrance).max(Decimal::ZERO);
        if let Some(cap) = entry.cap_pct {
            let cap_amount = collateral_total * cap;
            if class_lendable > cap_amount {
                class_lendable = cap_amount;
            }
        }
        lendable += class_lendable;
    }
    if encumbrance_total > Decimal::ZERO {
        rows.push(CertificateRow {
            key: "encumbrance".into(),
            label: "Existing charge secured against collateral".into(),
            amount: encumbrance_total,
        });
    }
    rows.push(CertificateRow {
        key: "lendable".into(),
        label: "Lendable against collateral".into(),
        amount: lendable,
    });

    // 3. The hard combined ceiling.
    let ceiling_amount = collateral_total * policy.combined_ceiling;
    let credit_limit = lendable.min(ceiling_amount);
    rows.push(CertificateRow {
        key: "credit_limit".into(),
        label: "Your credit limit today".into(),
        amount: credit_limit,
    });

    // 4. Availability: limit less drawn less held, floored at zero.
    rows.push(CertificateRow {
        key: "drawn".into(),
        label: "Already drawn".into(),
        amount: drawn,
    });
    rows.push(CertificateRow {
        key: "held".into(),
        label: "Held for pending purchases".into(),
        amount: held,
    });
    let available = (credit_limit - drawn - held).max(Decimal::ZERO);
    rows.push(CertificateRow {
        key: "available".into(),
        label: "Available to spend".into(),
        amount: available,
    });

    Ok(ComputedCertificate {
        collateral_total,
        lendable,
        credit_limit,
        drawn,
        held,
        available,
        rows,
    })
}

/// The authorization decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Approve { tranche: String },
    ApprovePartial { amount: Decimal, tranche: String },
    Decline { reason: String },
}

/// The tranche router's input: a candidate tranche and what is left in it.
#[derive(Debug, Clone)]
pub struct Tranche {
    pub key: String,
    pub remaining: Decimal,
}

/// Decide an authorization against a computed certificate.
///
/// Rules, in order:
/// 1. A frozen line declines outright - the freeze is a contractual
///    state, not a suggestion.
/// 2. An amount over availability declines; a PARTIAL approval is the
///    caller's configured behaviour, decided here so the policy is
///    testable, not in the handler.
/// 3. The router picks the FIRST tranche with headroom (the
///    cheapest-first waterfall is policy data; the order the caller
///    passes IS the waterfall).
/// 4. A timeout is the CALLER's business (the handler declines) - this
///    function is pure and never blocks.
pub fn decide_authorization(
    line_frozen: bool,
    certificate: &ComputedCertificate,
    amount: Decimal,
    tranches: &[Tranche],
    allow_partial: bool,
) -> Decision {
    if line_frozen {
        return Decision::Decline {
            reason: "the line is frozen".into(),
        };
    }
    if amount <= Decimal::ZERO {
        return Decision::Decline {
            reason: "amount must be positive".into(),
        };
    }
    if amount > certificate.available {
        if allow_partial && certificate.available > Decimal::ZERO {
            let tranche = pick_tranche(tranches, certificate.available);
            return Decision::ApprovePartial {
                amount: certificate.available,
                tranche,
            };
        }
        return Decision::Decline {
            // A stable token first, then the sentence a customer can read:
            // the switch maps the token to the network's insufficient-funds
            // code (51), a dispute reads the sentence.
            reason: format!(
                "insufficient_availability: amount {amount} exceeds available {}",
                certificate.available
            ),
        };
    }
    let tranche = pick_tranche(tranches, amount);
    Decision::Approve { tranche }
}

fn pick_tranche(tranches: &[Tranche], amount: Decimal) -> String {
    tranches
        .iter()
        .find(|t| t.remaining >= amount)
        .map(|t| t.key.clone())
        // No tranche with headroom names the LAST tranche: the waterfall
        // falls through to the most expensive source rather than
        // declining a covered amount (the caller sizes the tranches).
        .or_else(|| tranches.last().map(|t| t.key.clone()))
        .unwrap_or_else(|| "unassigned".into())
}

/// The sweep waterfall's outcome for one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepOutcome {
    /// The total repaid (sum of the participating sources' contributions).
    pub amount: Decimal,
    /// What each source contributed, in order.
    pub contributions: Vec<(String, Decimal)>,
}

/// Run the repayment sweep: sources contribute up to their cap and their
/// remaining balance, cheapest-first, until the debt is covered.
///
/// The ORDER is the engine's policy; this function only distributes the
/// amount the caller says is available. It allocates by walking, never
/// by dividing, so the contributions sum to the swept amount exactly.
pub fn run_sweep(debt: Decimal, sources: &[(String, Decimal)]) -> SweepOutcome {
    let mut remaining_debt = debt.max(Decimal::ZERO);
    let mut contributions = Vec::new();
    for (key, available) in sources {
        if remaining_debt <= Decimal::ZERO {
            break;
        }
        let contribute = (*available).min(remaining_debt);
        if contribute > Decimal::ZERO {
            contributions.push((key.clone(), contribute));
            remaining_debt -= contribute;
        }
    }
    SweepOutcome {
        amount: contributions.iter().map(|(_, a)| *a).sum(),
        contributions,
    }
}

/// Whether an approved decision may be drawn, and for how much.
///
/// Rules (DESIGN.md "Capture and the draw"):
/// 1. Only an approved decision with an amount can be drawn: a decline, or
///    an approval of nothing, has nothing to draw.
/// 2. The settled amount must sit inside the decision - a purchase cannot
///    settle for more than was approved.
/// 3. The draw is for the settled amount, never the approved amount: the
///    reservation after capture is exactly what settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrawVerdict {
    /// Draw `amount` from the line's account.
    Draw { amount: Decimal },
    /// The decision has nothing to draw.
    NotApproved,
    /// The settled amount is outside what the decision approved.
    SettledOutsideDecision,
}

/// Decide whether a capture of an approved decision may become a draw.
/// Pure: the posting, the idempotency and the ledger are the handler's.
pub fn verify_capture(
    outcome: &str,
    approved_amount: Decimal,
    settled_amount: Decimal,
) -> DrawVerdict {
    if outcome != "approve" && outcome != "approve_partial" {
        return DrawVerdict::NotApproved;
    }
    if approved_amount <= Decimal::ZERO {
        return DrawVerdict::NotApproved;
    }
    if settled_amount <= Decimal::ZERO || settled_amount > approved_amount {
        return DrawVerdict::SettledOutsideDecision;
    }
    DrawVerdict::Draw {
        amount: settled_amount,
    }
}

/// A repayment spread across the draws it settles, oldest first.
///
/// Rules (DESIGN.md invariants 13 and the explainable-allocation rule):
/// 1. The allocations sum to the repayment EXACTLY. They are produced by
///    walking, never by dividing, so there is no rounding residual to absorb.
/// 2. Oldest drawn first: a repayment settles what has been owed the
///    longest before anything newer, which is the order a customer expects
///    and the order a statement shows.
/// 3. A draw is settled at most to what is still outstanding on it, so a
///    repayment can never over-pay one draw and under-pay the rest.
/// 4. A repayment larger than everything outstanding returns only what the
///    draws can take; the caller decides what happens to the surplus, and
///    this function never invents a draw to absorb it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepaymentAllocation {
    /// The decision (the draw) this part of the repayment settles.
    pub decision_id: Uuid,
    /// How much of the repayment went to that draw.
    pub amount: Decimal,
}

pub fn allocate_repayment(
    outstanding: &[(Uuid, Decimal)],
    repayment: Decimal,
) -> Vec<RepaymentAllocation> {
    let mut remaining = repayment.max(Decimal::ZERO);
    let mut out = Vec::new();
    // `outstanding` arrives oldest-first from the caller's query, which is
    // the order the draws were made in.
    for (decision_id, owed) in outstanding {
        if remaining <= Decimal::ZERO {
            break;
        }
        let settle = (*owed).min(remaining);
        if settle > Decimal::ZERO {
            out.push(RepaymentAllocation {
                decision_id: *decision_id,
                amount: settle,
            });
            remaining -= settle;
        }
    }
    out
}

/// What the customer allowed a sweep to take, read from the line's sweep
/// settings.
///
/// `enabled` is whether ANY source is participating. A line opens with its
/// settings copied from the deployment's catalog and the customer opts in
/// source by source (DESIGN.md invariant 14), so a line with no enabled
/// source has authorised no debit and the run takes nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepConsent {
    /// Whether the customer enabled at least one source.
    pub enabled: bool,
    /// The lowest cap across the enabled sources, or `None` when none set one.
    pub cap: Option<Decimal>,
}

impl SweepConsent {
    /// The consent a line with every source disabled has: no debit, no cap.
    pub fn not_opted_in() -> Self {
        SweepConsent {
            enabled: false,
            cap: None,
        }
    }
}

/// What one sweep run may take from the line's repayment account.
///
/// The amount is the LOWEST of four ceilings, and never more:
///
/// 1. what the customer allowed - a line with NO enabled source takes
///    nothing, because a sweep moves money out of a customer's account only
///    from a source that customer opted into;
/// 2. what is owed - the draws still outstanding, so a repayment never
///    exceeds the debt and never leaves a credit balance on the line;
/// 3. what has arrived - the account's available balance, so the run never
///    overdraws the place the customer receives their money in;
/// 4. the customer's cap - the lowest cap across the enabled sources, because
///    a cap is a limit the customer set and a run must honour it even when
///    more has arrived and more is owed.
///
/// A run with nothing owed, nothing arrived, no enabled source or no fresh
/// rate takes nothing. That is a smaller repayment and never a wrong one. A
/// negative input is a caller bug and is clamped to zero rather than allowed
/// to produce a negative repayment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepTake {
    /// The amount the run takes.
    pub amount: Decimal,
    /// Which ceiling bound the run, in the order above, so a customer who
    /// asks "why only this much" gets the true reason.
    pub bounded_by: SweepCeiling,
}

/// The ceiling that decided a sweep run's amount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SweepCeiling {
    /// The customer enabled no sweep source, so nothing may be taken.
    NotOptedIn,
    /// Nothing was owed, so nothing needed repaying.
    NothingOwed,
    /// The account held less than was owed.
    Balance,
    /// The customer's cap was lower than both.
    Cap,
    /// The debt was the smallest of them all: the run repaid everything.
    Debt,
}

/// How much one run takes from the repayment account.
///
/// `owed` is the line's outstanding draws, `balance` what the repayment
/// account holds, and `consent` what the line's sweep settings allow: whether
/// any source is enabled and the lowest cap across the enabled sources.
pub fn sweep_take(owed: Decimal, balance: Decimal, consent: &SweepConsent) -> SweepTake {
    let owed = owed.max(Decimal::ZERO);
    let balance = balance.max(Decimal::ZERO);
    // Consent is checked before the debt: a line whose sources are all
    // disabled may not be debited whatever it owes, and the reason must say
    // so rather than reporting a debt ceiling the customer never reached.
    if !consent.enabled {
        return SweepTake {
            amount: Decimal::ZERO,
            bounded_by: SweepCeiling::NotOptedIn,
        };
    }
    if owed <= Decimal::ZERO {
        return SweepTake {
            amount: Decimal::ZERO,
            bounded_by: SweepCeiling::NothingOwed,
        };
    }
    // Start at the debt and let each lower ceiling bring the amount down,
    // remembering which one bound it. A later ceiling only replaces the
    // reason when it is strictly lower, so with equal ceilings the earlier
    // one is named and the reason is stable run to run.
    let mut amount = owed;
    let mut bounded_by = SweepCeiling::Debt;
    if balance < amount {
        amount = balance;
        bounded_by = SweepCeiling::Balance;
    }
    if let Some(cap) = consent.cap {
        let cap = cap.max(Decimal::ZERO);
        if cap < amount {
            amount = cap;
            bounded_by = SweepCeiling::Cap;
        }
    }
    SweepTake { amount, bounded_by }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(s: &str) -> Decimal {
        s.parse().expect("decimal literal")
    }

    fn policy() -> LtvPolicy {
        LtvPolicy {
            entries: vec![
                LtvEntry {
                    class: "securities".into(),
                    ltv: dec("0.5"),
                    cap_pct: None,
                },
                LtvEntry {
                    class: "property".into(),
                    ltv: dec("0.75"),
                    cap_pct: None,
                },
            ],
            combined_ceiling: dec("0.5"),
            stale_after_hours: 24,
        }
    }

    fn reading(class: &str, value: &str, fresh: bool) -> CollateralReading {
        CollateralReading {
            class: class.into(),
            effective_value: dec(value),
            encumbrance: Decimal::ZERO,
            fresh,
        }
    }

    /// A property reading that carries what is already secured against it (a
    /// first mortgage and any registered charge).
    fn encumbered_reading(
        class: &str,
        value: &str,
        encumbrance: &str,
        fresh: bool,
    ) -> CollateralReading {
        CollateralReading {
            class: class.into(),
            effective_value: dec(value),
            encumbrance: dec(encumbrance),
            fresh,
        }
    }

    /// A certificate with a chosen limit, draw and hold - the decision
    /// tests care about availability, not about how it was derived.
    fn certificate(limit: &str, drawn: &str, held: &str) -> ComputedCertificate {
        let credit_limit = dec(limit);
        let drawn = dec(drawn);
        let held = dec(held);
        ComputedCertificate {
            collateral_total: credit_limit * dec("2"),
            lendable: credit_limit,
            credit_limit,
            drawn,
            held,
            available: (credit_limit - drawn - held).max(Decimal::ZERO),
            rows: Vec::new(),
        }
    }

    // ── Certificates ─────────────────────────────────────────────────

    #[test]
    fn a_certificate_ends_at_available_and_rows_sum_legibly() {
        let cert = compute_certificate(
            &policy(),
            &[reading("securities", "100000", true)],
            dec("20000"),
            dec("5000"),
        )
        .expect("certificate");
        assert_eq!(cert.credit_limit, dec("50000"), "100000 * 0.5");
        assert_eq!(cert.available, dec("25000"), "50000 - 20000 - 5000");
        // The final row IS the available figure: a client that walks the
        // rows can verify but never recompute.
        assert_eq!(cert.rows.last().expect("rows").amount, cert.available);
        assert_eq!(cert.rows.last().expect("rows").key, "available");
    }

    #[test]
    fn a_stale_reading_contributes_zero_not_the_last_value() {
        let cert = compute_certificate(
            &policy(),
            &[reading("securities", "100000", false)],
            dec("0"),
            dec("0"),
        )
        .expect("certificate");
        assert_eq!(cert.collateral_total, dec("0"));
        assert_eq!(cert.credit_limit, dec("0"));
        assert_eq!(cert.available, dec("0"));
    }

    #[test]
    fn the_combined_ceiling_beats_sublimit_headroom() {
        // Two classes, each lendable at their LTV, but the ceiling caps
        // the total: min(125000, 200000 * 0.5).
        let cert = compute_certificate(
            &policy(),
            &[
                reading("securities", "100000", true),
                reading("property", "100000", true),
            ],
            dec("0"),
            dec("0"),
        )
        .expect("certificate");
        assert_eq!(cert.lendable, dec("125000"));
        assert_eq!(cert.credit_limit, dec("100000"), "the hard ceiling wins");
        // And with only the securities class: min(50000, 100000 * 0.5).
        let cert = compute_certificate(
            &policy(),
            &[reading("securities", "100000", true)],
            dec("0"),
            dec("0"),
        )
        .expect("certificate");
        assert_eq!(cert.credit_limit, dec("50000"));
    }

    #[test]
    fn a_concentration_cap_limits_one_class() {
        let mut p = policy();
        p.entries[0].cap_pct = Some(dec("0.1"));
        let cert = compute_certificate(
            &p,
            &[reading("securities", "100000", true)],
            dec("0"),
            dec("0"),
        )
        .expect("certificate");
        // 100000 * 0.5 = 50000 would stand; the 10% concentration cap of
        // the TOTAL collateral (100000) is 10000.
        assert_eq!(cert.lendable, dec("10000"));
    }

    // ── Property counts as equity, not as its price ──────────────────

    #[test]
    fn a_property_lends_its_ltv_share_less_the_first_mortgage() {
        // The documented worked example: a $1,000,000 home at a 0.75 class
        // LTV carrying a $550,000 first mortgage lends $200,000 - never the
        // $750,000 a price-only calculation would allow. A second charge
        // sits behind the first, so the prior lender is paid before this
        // line is.
        let cert = compute_certificate(
            &policy(),
            &[encumbered_reading("property", "1000000", "550000", true)],
            dec("0"),
            dec("0"),
        )
        .expect("certificate");
        assert_eq!(
            cert.lendable,
            dec("200000"),
            "1,000,000 * 0.75 - 550,000 = 200,000"
        );
        // The combined ceiling also bites here: 1,000,000 * 0.5 = 500,000 is
        // above the 200,000 lendable, so the equity figure is the limit.
        assert_eq!(cert.credit_limit, dec("200000"));
    }

    #[test]
    fn a_property_underwater_contributes_nothing_not_a_negative() {
        // A first mortgage larger than the LTV share leaves no room for a
        // second charge. The class contributes zero and never drags the
        // combined lendable negative.
        let cert = compute_certificate(
            &policy(),
            &[
                reading("securities", "100000", true),
                encumbered_reading("property", "500000", "500000", true),
            ],
            dec("0"),
            dec("0"),
        )
        .expect("certificate");
        assert_eq!(
            cert.lendable,
            dec("50000"),
            "only the securities half lends"
        );
    }

    #[test]
    fn a_stale_property_reading_contributes_nothing_even_with_a_fresh_mortgage() {
        // The prior charge rides the reading, so a stale valuation must not
        // still deduct its old mortgage from a live limit.
        let cert = compute_certificate(
            &policy(),
            &[encumbered_reading("property", "1000000", "550000", false)],
            dec("0"),
            dec("0"),
        )
        .expect("certificate");
        assert_eq!(cert.collateral_total, dec("0"));
        assert_eq!(cert.lendable, dec("0"));
    }

    #[test]
    fn an_unencumbered_property_is_unchanged_and_adds_no_encumbrance_row() {
        // A securities position carries a zero encumbrance, so the row set
        // and the arithmetic are exactly as they were before the rule.
        let cert = compute_certificate(
            &policy(),
            &[reading("securities", "100000", true)],
            dec("0"),
            dec("0"),
        )
        .expect("certificate");
        assert_eq!(cert.lendable, dec("50000"));
        assert!(
            !cert.rows.iter().any(|r| r.key == "encumbrance"),
            "no encumbrance row when nothing is secured against the asset"
        );
    }

    #[test]
    fn an_encumbered_property_shows_the_prior_charge_row() {
        // The customer reads why the figure is what it is: the prior charge
        // is its own row, placed before the lendable line it reduces.
        let cert = compute_certificate(
            &policy(),
            &[encumbered_reading("property", "1000000", "550000", true)],
            dec("0"),
            dec("0"),
        )
        .expect("certificate");
        let keys: Vec<&str> = cert.rows.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "collateral_total",
                "encumbrance",
                "lendable",
                "credit_limit",
                "drawn",
                "held",
                "available"
            ],
            "the prior charge is a row above the figure it reduces"
        );
        let row = cert
            .rows
            .iter()
            .find(|r| r.key == "encumbrance")
            .expect("encumbrance row");
        assert_eq!(row.amount, dec("550000"));
    }

    #[test]
    fn availability_never_goes_negative() {
        // Drawn over the limit: availability is zero, not negative.
        let cert = compute_certificate(
            &policy(),
            &[reading("securities", "100000", true)],
            dec("60000"),
            dec("0"),
        )
        .expect("certificate");
        assert_eq!(cert.available, dec("0"));
    }

    #[test]
    fn an_invalid_ceiling_refuses_rather_than_guessing() {
        let mut p = policy();
        p.combined_ceiling = dec("1.5");
        assert!(compute_certificate(&p, &[], dec("0"), dec("0")).is_err());
        p.combined_ceiling = Decimal::ZERO;
        assert!(compute_certificate(&p, &[], dec("0"), dec("0")).is_err());
    }

    // ── Authorization decisions ──────────────────────────────────────

    fn tranches() -> Vec<Tranche> {
        vec![
            Tranche {
                key: "grace".into(),
                remaining: dec("500"),
            },
            Tranche {
                key: "collateral".into(),
                remaining: dec("25000"),
            },
        ]
    }

    #[test]
    fn a_frozen_line_declines_before_any_arithmetic() {
        let cert = compute_certificate(
            &policy(),
            &[reading("securities", "100000", true)],
            dec("0"),
            dec("0"),
        )
        .expect("certificate");
        let d = decide_authorization(true, &cert, dec("10"), &tranches(), true);
        assert_eq!(
            d,
            Decision::Decline {
                reason: "the line is frozen".into()
            }
        );
    }

    #[test]
    fn the_router_picks_the_first_tranche_with_headroom() {
        let cert = compute_certificate(
            &policy(),
            &[reading("securities", "100000", true)],
            dec("0"),
            dec("0"),
        )
        .expect("certificate");
        // A 300 tap fits the grace tranche.
        let d = decide_authorization(false, &cert, dec("300"), &tranches(), true);
        assert_eq!(
            d,
            Decision::Approve {
                tranche: "grace".into()
            }
        );
        // A 5000 purchase falls through to the securities tranche.
        let d = decide_authorization(false, &cert, dec("5000"), &tranches(), true);
        assert_eq!(
            d,
            Decision::Approve {
                tranche: "collateral".into()
            }
        );
    }

    #[test]
    fn a_partial_approval_never_exceeds_availability() {
        let cert = compute_certificate(
            &policy(),
            &[reading("securities", "100000", true)],
            dec("49000"),
            dec("0"),
        )
        .expect("certificate");
        assert_eq!(cert.available, dec("1000"));
        let d = decide_authorization(false, &cert, dec("4000"), &tranches(), true);
        assert_eq!(
            d,
            Decision::ApprovePartial {
                amount: dec("1000"),
                tranche: "collateral".into()
            }
        );
        // And without the partial policy: a decline.
        let d = decide_authorization(false, &cert, dec("4000"), &tranches(), false);
        assert!(matches!(d, Decision::Decline { .. }));
    }

    // ── Sweeps ────────────────────────────────────────────────────────

    #[test]
    fn a_sweep_walks_the_waterfall_and_sums_exactly() {
        let out = run_sweep(
            dec("700"),
            &[
                ("dividends".into(), dec("300")),
                ("linked_account".into(), dec("5000")),
            ],
        );
        assert_eq!(out.amount, dec("700"));
        assert_eq!(
            out.contributions,
            vec![
                ("dividends".into(), dec("300")),
                ("linked_account".into(), dec("400")),
            ]
        );
    }

    #[test]
    fn a_sweep_covers_nothing_when_no_source_has_headroom() {
        let out = run_sweep(dec("100"), &[]);
        assert_eq!(out.amount, Decimal::ZERO);
        assert!(out.contributions.is_empty());
    }

    // ── The tranche router and partial behaviour ─────────────────────
    //
    // `pick_tranche` decides WHICH source funds a purchase, and that is
    // commercial behaviour: it is what a customer sees on their statement
    // and what the cost-to-date figure is computed from. These cases pin
    // the fall-through, since a wrong answer here silently funds a
    // purchase from the wrong source rather than failing.

    #[test]
    fn the_router_prefers_the_cheapest_tranche_with_room() {
        // Grace is first in the waterfall and holds 500, so a purchase
        // within it never touches collateral-backed headroom - the whole
        // point of a grace tranche.
        let c = certificate("25000", "0", "0");
        let d = decide_authorization(false, &c, dec("400"), &tranches(), false);
        assert_eq!(
            d,
            Decision::Approve {
                tranche: "grace".into()
            },
            "400 fits the grace tranche (500)"
        );
    }

    #[test]
    fn a_purchase_beyond_grace_funds_from_the_collateral_tranche() {
        // Over the grace line, the next tranche with room takes it. The
        // customer's statement names `securities`, which is what the
        // cost-to-date figure is computed from.
        let c = certificate("25000", "0", "0");
        let d = decide_authorization(false, &c, dec("900"), &tranches(), false);
        assert_eq!(
            d,
            Decision::Approve {
                tranche: "collateral".into()
            },
            "900 exceeds grace (500), so the collateral tranche funds it"
        );
    }

    #[test]
    fn the_router_falls_through_to_the_last_tranche_without_room() {
        // No tranche can cover it, but the amount is within availability
        // (the caller sizes the tranches). The decision still approves and
        // names the most expensive source rather than declining a covered
        // amount - a decline here would be a false negative on a purchase
        // the customer can afford.
        let c = certificate("1000", "0", "0");
        let tight = vec![
            Tranche {
                key: "grace".into(),
                remaining: dec("1"),
            },
            Tranche {
                key: "collateral".into(),
                remaining: dec("2"),
            },
        ];
        let d = decide_authorization(false, &c, dec("900"), &tight, false);
        assert_eq!(
            d,
            Decision::Approve {
                tranche: "collateral".into()
            },
            "no tranche has room, so the last one names the liability"
        );
    }

    #[test]
    fn an_empty_waterfall_still_approves_a_covered_amount() {
        // A misconfigured caller must not turn a covered purchase into a
        // decline: the amount is within availability, so the answer is
        // approve with an unnamed tranche.
        let c = certificate("1000", "0", "0");
        let d = decide_authorization(false, &c, dec("100"), &[], false);
        assert_eq!(
            d,
            Decision::Approve {
                tranche: "unassigned".into()
            }
        );
    }

    #[test]
    fn a_partial_approval_is_refused_when_the_caller_forbids_it() {
        let c = certificate("1000", "400", "0"); // available 600
        let d = decide_authorization(false, &c, dec("900"), &tranches(), false);
        match d {
            Decision::Decline { reason } => {
                assert!(reason.contains("exceeds available"), "got: {reason}");
                assert!(
                    reason.starts_with("insufficient_availability"),
                    "the over-limit decline carries the stable token the switch maps to 51: {reason}"
                );
            }
            other => panic!("expected a decline, got {other:?}"),
        }
    }

    #[test]
    fn a_partial_approval_of_a_fully_drawn_line_declines() {
        // Availability is zero, so there is nothing to partially approve:
        // approving "some of nothing" would report a zero-amount approval.
        let c = certificate("1000", "1000", "0");
        let d = decide_authorization(false, &c, dec("100"), &tranches(), true);
        assert!(
            matches!(d, Decision::Decline { .. }),
            "a drawn line must decline, not approve zero: {d:?}"
        );
    }

    #[test]
    fn a_zero_or_negative_amount_declines() {
        let c = certificate("1000", "0", "0");
        for amount in [Decimal::ZERO, dec("-1")] {
            let d = decide_authorization(false, &c, amount, &tranches(), true);
            assert!(
                matches!(d, Decision::Decline { .. }),
                "amount {amount} must decline: {d:?}"
            );
        }
    }

    #[test]
    fn a_frozen_line_declines_even_a_covered_amount() {
        // Order matters: the freeze check precedes the availability check,
        // so a frozen line with plenty of headroom still declines.
        let c = certificate("10000", "0", "0");
        let d = decide_authorization(true, &c, dec("1"), &tranches(), true);
        assert_eq!(
            d,
            Decision::Decline {
                reason: "the line is frozen".into()
            }
        );
    }

    // ── Certificate edge cases ───────────────────────────────────────

    #[test]
    fn a_certificate_with_no_readings_issues_zero_not_an_error() {
        // No collateral is a legitimate state (a line whose feed has not
        // reported), and it must produce a zero limit with legible rows -
        // not an error a customer sees as a broken page.
        let p = policy();
        let c = compute_certificate(&p, &[], Decimal::ZERO, Decimal::ZERO).expect("certificate");
        assert_eq!(c.collateral_total, Decimal::ZERO);
        assert_eq!(c.lendable, Decimal::ZERO);
        assert_eq!(c.credit_limit, Decimal::ZERO);
        assert_eq!(c.available, Decimal::ZERO);
        assert_eq!(c.rows.len(), 6, "every row still renders");
    }

    #[test]
    fn a_reading_outside_every_ladder_class_is_counted_but_not_lendable() {
        // The class is not in the ladder, so it contributes to the
        // collateral total (the customer sees it) but lends nothing. That
        // asymmetry is what tells a customer their asset is not accepted.
        let p = policy();
        let readings = vec![reading("art", "1000", true)];
        let c = compute_certificate(&p, &readings, Decimal::ZERO, Decimal::ZERO).expect("cert");
        assert_eq!(c.collateral_total, dec("1000"));
        assert_eq!(c.lendable, Decimal::ZERO, "art is not in the ladder");
        assert_eq!(c.credit_limit, Decimal::ZERO);
    }

    #[test]
    fn a_mixed_fresh_and_stale_portfolio_counts_only_the_fresh_half() {
        let p = policy();
        let readings = vec![
            reading("securities", "1000", true),
            reading("securities", "9000", false),
        ];
        let c = compute_certificate(&p, &readings, Decimal::ZERO, Decimal::ZERO).expect("cert");
        assert_eq!(
            c.collateral_total,
            dec("1000"),
            "the stale 9000 must not inflate the total"
        );
    }

    #[test]
    fn a_zero_lendable_class_is_skipped_without_dividing() {
        // A class present in the ladder with a zero LTV lends nothing and
        // must not disturb the sum.
        let mut p = policy();
        p.entries.push(LtvEntry {
            class: "cash".into(),
            ltv: Decimal::ZERO,
            cap_pct: None,
        });
        let readings = vec![
            reading("securities", "1000", true),
            reading("cash", "500", true),
        ];
        let c = compute_certificate(&p, &readings, Decimal::ZERO, Decimal::ZERO).expect("cert");
        assert_eq!(c.lendable, dec("500"), "only the securities half lends");
    }

    #[test]
    fn drawn_and_held_both_consume_the_limit() {
        // The two consume independently: a limit of 1000 with 300 drawn and
        // 200 held leaves 500, and neither figure is double-counted.
        let p = policy();
        let readings = vec![reading("securities", "2000", true)]; // lendable 1000
        let c = compute_certificate(&p, &readings, dec("300"), dec("200")).expect("cert");
        assert_eq!(c.credit_limit, dec("1000"));
        assert_eq!(c.available, dec("500"));
    }

    #[test]
    fn an_over_drawn_line_floors_availability_at_zero_not_negative() {
        let p = policy();
        let readings = vec![reading("securities", "2000", true)]; // limit 1000
        let c = compute_certificate(&p, &readings, dec("9000"), Decimal::ZERO).expect("cert");
        assert_eq!(
            c.available,
            Decimal::ZERO,
            "an over-drawn line reports zero, never a negative spendable"
        );
    }

    #[test]
    fn a_ceiling_at_the_boundaries_is_accepted_and_beyond_refused() {
        let mut p = policy();
        // Exactly 1.0 is a valid ceiling (all collateral lends).
        p.combined_ceiling = Decimal::ONE;
        assert!(compute_certificate(&p, &[], Decimal::ZERO, Decimal::ZERO).is_ok());
        // Zero and above-1 are both invalid.
        for bad in [Decimal::ZERO, dec("1.01"), dec("-0.5")] {
            p.combined_ceiling = bad;
            assert!(
                matches!(
                    compute_certificate(&p, &[], Decimal::ZERO, Decimal::ZERO),
                    Err(CertificateError::InvalidCeiling { .. })
                ),
                "ceiling {bad} must be refused"
            );
        }
    }

    #[test]
    fn negative_drawn_or_held_is_refused() {
        let p = policy();
        for (drawn, held) in [(dec("-1"), Decimal::ZERO), (Decimal::ZERO, dec("-1"))] {
            assert!(
                matches!(
                    compute_certificate(&p, &[], drawn, held),
                    Err(CertificateError::NegativeInput { .. })
                ),
                "drawn {drawn} held {held} must be refused"
            );
        }
    }

    #[test]
    fn the_rows_end_at_available_and_sum_to_the_breakdown() {
        // The transparency contract: every row is ordered, and the last row
        // is `available` carrying the same figure as the struct. A customer
        // reading top to bottom lands on the number they can spend.
        let p = policy();
        let readings = vec![reading("securities", "2000", true)];
        let c = compute_certificate(&p, &readings, dec("100"), dec("50")).expect("cert");
        let keys: Vec<&str> = c.rows.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "collateral_total",
                "lendable",
                "credit_limit",
                "drawn",
                "held",
                "available"
            ],
            "the row order is a contract, not an implementation detail"
        );
        let last = c.rows.last().expect("rows");
        assert_eq!(last.key, "available");
        assert_eq!(last.amount, c.available);
    }

    // ── Sweep edge cases ─────────────────────────────────────────────

    #[test]
    fn a_sweep_never_contributes_more_than_the_debt() {
        let out = run_sweep(dec("100"), &[("salary".into(), dec("5000"))]);
        assert_eq!(out.amount, dec("100"), "the sweep stops at the debt");
        assert_eq!(out.contributions, vec![("salary".into(), dec("100"))]);
    }

    #[test]
    fn a_sweep_walks_past_a_zero_balance_source() {
        // A source with nothing in it must not appear in the breakdown; a
        // zero row reads as a source that ran, which it did not.
        let out = run_sweep(
            dec("300"),
            &[
                ("salary".into(), Decimal::ZERO),
                ("dividends".into(), dec("100")),
                ("payroll".into(), dec("400")),
            ],
        );
        assert_eq!(out.amount, dec("300"));
        assert_eq!(
            out.contributions,
            vec![
                ("dividends".into(), dec("100")),
                ("payroll".into(), dec("200"))
            ],
            "the empty source is absent, and payroll covers the remainder"
        );
    }

    #[test]
    fn a_sweep_of_zero_debt_contributes_nothing() {
        let out = run_sweep(Decimal::ZERO, &[("salary".into(), dec("500"))]);
        assert_eq!(out.amount, Decimal::ZERO);
        assert!(out.contributions.is_empty());
    }

    #[test]
    fn a_sweep_contributions_always_sum_to_the_outcome() {
        // The invariant the whole function exists for: no cent is invented
        // or lost across the waterfall, at awkward decimal amounts.
        let out = run_sweep(
            dec("1000.05"),
            &[
                ("a".into(), dec("333.33")),
                ("b".into(), dec("333.33")),
                ("c".into(), dec("333.39")),
            ],
        );
        let sum: Decimal = out.contributions.iter().map(|(_, a)| *a).sum();
        assert_eq!(sum, out.amount);
        assert_eq!(out.amount, dec("1000.05"), "the full debt is covered");
    }

    // ── Capture and the draw ─────────────────────────────────────────────

    #[test]
    fn an_approved_decision_is_drawn_for_the_settled_amount() {
        assert_eq!(
            verify_capture("approve", dec("25"), dec("18")),
            DrawVerdict::Draw { amount: dec("18") }
        );
    }

    #[test]
    fn a_partial_approval_is_drawn_up_to_what_it_approved() {
        assert_eq!(
            verify_capture("approve_partial", dec("10"), dec("10")),
            DrawVerdict::Draw { amount: dec("10") }
        );
    }

    #[test]
    fn a_decline_has_nothing_to_draw() {
        assert_eq!(
            verify_capture("decline", dec("0"), dec("5")),
            DrawVerdict::NotApproved
        );
    }

    #[test]
    fn an_approval_of_nothing_has_nothing_to_draw() {
        assert_eq!(
            verify_capture("approve", dec("0"), dec("5")),
            DrawVerdict::NotApproved
        );
    }

    #[test]
    fn a_purchase_cannot_settle_for_more_than_was_approved() {
        assert_eq!(
            verify_capture("approve", dec("25"), dec("26")),
            DrawVerdict::SettledOutsideDecision
        );
    }

    #[test]
    fn a_capture_of_nothing_is_not_a_draw() {
        assert_eq!(
            verify_capture("approve", dec("25"), dec("0")),
            DrawVerdict::SettledOutsideDecision
        );
        assert_eq!(
            verify_capture("approve", dec("25"), dec("-1")),
            DrawVerdict::SettledOutsideDecision
        );
    }

    // Repayment allocation --------------------------------------

    fn ids() -> (Uuid, Uuid, Uuid) {
        (
            Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap(),
            Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap(),
            Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap(),
        )
    }

    /// The sum of the allocations is the repayment, to the cent, always.
    fn total(out: &[RepaymentAllocation]) -> Decimal {
        out.iter().map(|a| a.amount).sum()
    }

    #[test]
    fn a_repayment_settles_the_oldest_draw_first() {
        let (a, b, _c) = ids();
        let out = allocate_repayment(&[(a, dec("100")), (b, dec("50"))], dec("120"));
        // The whole of the oldest draw, then the remainder against the next.
        assert_eq!(
            out,
            vec![
                RepaymentAllocation {
                    decision_id: a,
                    amount: dec("100")
                },
                RepaymentAllocation {
                    decision_id: b,
                    amount: dec("20")
                },
            ]
        );
        assert_eq!(total(&out), dec("120"));
    }

    #[test]
    fn a_repayment_never_overpays_a_draw() {
        let (a, b, _c) = ids();
        // 30 against a 10 draw: the draw takes 10 and the other 20 moves on.
        let out = allocate_repayment(&[(a, dec("10")), (b, dec("50"))], dec("30"));
        assert_eq!(total(&out), dec("30"));
        assert_eq!(out[0].amount, dec("10"));
        assert_eq!(out[1].amount, dec("20"));
    }

    #[test]
    fn a_repayment_larger_than_the_debt_takes_only_what_is_owed() {
        let (a, b, _c) = ids();
        let out = allocate_repayment(&[(a, dec("10")), (b, dec("5"))], dec("500"));
        // It returns 15 and invents nothing to absorb the other 485.
        assert_eq!(total(&out), dec("15"));
    }

    #[test]
    fn a_repayment_of_nothing_allocates_nothing() {
        let (a, _b, _c) = ids();
        assert!(allocate_repayment(&[(a, dec("10"))], dec("0")).is_empty());
        // A negative repayment is not a repayment; it allocates nothing
        // rather than walking backwards and producing negative draws.
        assert!(allocate_repayment(&[(a, dec("10"))], dec("-5")).is_empty());
    }

    #[test]
    fn a_repayment_against_no_draws_allocates_nothing() {
        assert!(allocate_repayment(&[], dec("100")).is_empty());
    }

    #[test]
    fn allocations_sum_exactly_across_many_draws() {
        let (a, b, c) = ids();
        // An amount chosen so a naive division would leave a residual.
        let out = allocate_repayment(
            &[(a, dec("33.33")), (b, dec("33.33")), (c, dec("33.34"))],
            dec("100"),
        );
        assert_eq!(total(&out), dec("100"));
        assert_eq!(out[0].amount, dec("33.33"));
        assert_eq!(out[1].amount, dec("33.33"));
        assert_eq!(out[2].amount, dec("33.34"));
    }

    // Sweep take: one run's amount from the repayment account -----------

    /// A customer who enabled a source and set no cap.
    fn opted_in(cap: Option<Decimal>) -> SweepConsent {
        SweepConsent { enabled: true, cap }
    }

    #[test]
    fn a_sweep_takes_the_whole_debt_when_nothing_else_limits_it() {
        // More has arrived than is owed, and the customer set no cap: the
        // run repays everything, and the reason says so.
        let take = sweep_take(dec("120"), dec("500"), &opted_in(None));
        assert_eq!(take.amount, dec("120"));
        assert_eq!(take.bounded_by, SweepCeiling::Debt);
    }

    #[test]
    fn a_sweep_never_takes_more_than_the_account_holds() {
        // The customer received less than they owe: the run takes what
        // arrived and leaves the rest of the debt standing.
        let take = sweep_take(dec("120"), dec("80"), &opted_in(None));
        assert_eq!(take.amount, dec("80"));
        assert_eq!(take.bounded_by, SweepCeiling::Balance);
    }

    #[test]
    fn a_sweep_honours_the_customers_cap() {
        // The customer allowed 50, though 80 arrived and 120 is owed: the
        // cap wins, because it is the customer's own limit.
        let take = sweep_take(dec("120"), dec("80"), &opted_in(Some(dec("50"))));
        assert_eq!(take.amount, dec("50"));
        assert_eq!(take.bounded_by, SweepCeiling::Cap);
    }

    #[test]
    fn a_sweep_takes_the_lowest_of_the_ceilings() {
        // Balance lower than cap: the balance bounds it.
        let take = sweep_take(dec("200"), dec("30"), &opted_in(Some(dec("50"))));
        assert_eq!(take.amount, dec("30"));
        assert_eq!(take.bounded_by, SweepCeiling::Balance);
        // Cap lower than balance: the cap bounds it.
        let take = sweep_take(dec("200"), dec("80"), &opted_in(Some(dec("50"))));
        assert_eq!(take.amount, dec("50"));
        assert_eq!(take.bounded_by, SweepCeiling::Cap);
        // Debt lower than both: the debt bounds it.
        let take = sweep_take(dec("20"), dec("80"), &opted_in(Some(dec("50"))));
        assert_eq!(take.amount, dec("20"));
        assert_eq!(take.bounded_by, SweepCeiling::Debt);
    }

    #[test]
    fn a_sweep_takes_nothing_when_nothing_is_owed() {
        // A line with nothing outstanding is fully repaid already; the run
        // takes nothing even if the account is full.
        let take = sweep_take(dec("0"), dec("500"), &opted_in(None));
        assert_eq!(take.amount, dec("0"));
        assert_eq!(take.bounded_by, SweepCeiling::NothingOwed);
    }

    #[test]
    fn a_sweep_takes_nothing_from_an_empty_account() {
        // Nothing has arrived: nothing can be taken, and the debt stands.
        let take = sweep_take(dec("120"), dec("0"), &opted_in(None));
        assert_eq!(take.amount, dec("0"));
        assert_eq!(take.bounded_by, SweepCeiling::Balance);
    }

    #[test]
    fn a_sweep_takes_nothing_when_the_customer_enabled_no_source() {
        // A line opens with every source disabled, and the customer opts in
        // source by source. A run may not debit an account the customer never
        // authorised, however much has arrived and however much is owed.
        let take = sweep_take(dec("120"), dec("500"), &SweepConsent::not_opted_in());
        assert_eq!(take.amount, dec("0"), "no opt-in, no debit");
        assert_eq!(take.bounded_by, SweepCeiling::NotOptedIn);
        // Consent is decided before the debt: an opted-out line says it was
        // not opted in, not that it had nothing owing.
        let take = sweep_take(dec("0"), dec("500"), &SweepConsent::not_opted_in());
        assert_eq!(take.amount, dec("0"));
        assert_eq!(take.bounded_by, SweepCeiling::NotOptedIn);
    }

    #[test]
    fn a_sweep_clamps_negative_inputs_to_nothing() {
        // A negative balance or cap is a caller bug, never a negative
        // repayment: it is clamped, so the run takes nothing rather than
        // posting a reversal it was never asked for.
        let take = sweep_take(dec("120"), dec("-5"), &opted_in(None));
        assert_eq!(take.amount, dec("0"));
        let take = sweep_take(dec("120"), dec("500"), &opted_in(Some(dec("-5"))));
        assert_eq!(take.amount, dec("0"));
        // A negative debt is not a debt.
        let take = sweep_take(dec("-10"), dec("500"), &opted_in(None));
        assert_eq!(take.amount, dec("0"));
        assert_eq!(take.bounded_by, SweepCeiling::NothingOwed);
    }

    #[test]
    fn equal_ceilings_name_the_earlier_one_stably() {
        // With the balance and the cap equal, the reason must be the same
        // every run, so a customer is not told a different reason each night.
        let take = sweep_take(dec("200"), dec("50"), &opted_in(Some(dec("50"))));
        assert_eq!(take.amount, dec("50"));
        assert_eq!(take.bounded_by, SweepCeiling::Balance);
    }
}
