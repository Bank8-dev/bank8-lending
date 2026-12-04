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

    // 2. The ladder, per class, with the concentration cap.
    let mut lendable = Decimal::ZERO;
    for entry in &policy.entries {
        let class_value: Decimal = readings
            .iter()
            .filter(|r| r.fresh && r.class == entry.class)
            .map(|r| r.effective_value)
            .sum();
        if class_value <= Decimal::ZERO {
            continue;
        }
        let mut class_lendable = class_value * entry.ltv;
        if let Some(cap) = entry.cap_pct {
            let cap_amount = collateral_total * cap;
            if class_lendable > cap_amount {
                class_lendable = cap_amount;
            }
        }
        lendable += class_lendable;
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
            reason: format!(
                "amount {} exceeds available {}",
                amount, certificate.available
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
            fresh,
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
                key: "securities".into(),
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
                tranche: "securities".into()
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
                tranche: "securities".into()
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
}
