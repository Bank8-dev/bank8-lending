// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Syndication - several lenders funding one loan.
//!
//! A syndicated loan is one facility owned in shares. The bank is usually one of
//! the lenders (the *lead* share) and the rest is held by participants. Every
//! money movement on that loan - drawdown, repayment, interest, fee, write-off -
//! belongs to the participants in proportion, and the bank must be able to say,
//! for any movement, exactly what each participant got.
//!
//! # The three facts
//!
//! * **Shares are effective-dated.** A participant can sell down mid-loan. The
//!   register is therefore a history, not a current value: each row covers
//!   `[effective_from, effective_to)`.
//! * **A movement allocates by the shares in force ON ITS OWN DATE.** Not today's
//!   shares. Allocating a 2023 repayment under a 2026 register is the defect the
//!   effective dating exists to prevent, and it is silent.
//! * **The bank's own share is a participant row.** Treating it as "the
//!   remainder" works right up until a participant is added mid-loan, at which
//!   point it silently changes the lead's take.
//!
//! # What is out of scope
//!
//! Participant onboarding, a trading surface, and buying/selling a participation
//! as a tradeable instrument. This module decides *how a movement is split*; it
//! does not run a marketplace.
//!
//! # No reference implementation exists
//!
//! Apache Fineract's `fineract-investor` module is whole-loan *sale* to an
//! external asset owner - ownership is 0% or 100%, there is no per-loan share,
//! and therefore no allocation across owners. The design here is reasoned, not
//! copied, which is why the invariants below are asserted rather than assumed.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use uuid::Uuid;

/// One participant's holding of a loan over a period.
///
/// `effective_to` is exclusive and `None` means "still in force". A share covers
/// `[effective_from, effective_to)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Share {
    /// The account that funds this participant's portion and receives its
    /// repayments. The bank's own lead share is an ordinary row here.
    pub participant_account_id: Uuid,
    /// The fraction of the loan this participant holds, as a proportion of one
    /// (0.4 = 40%). Fractions within a loan must sum to exactly one while it is
    /// fully syndicated; see [`check_shares_complete`].
    pub share_fraction: Decimal,
    pub effective_from: NaiveDate,
    /// Exclusive end date. `None` while the share is still in force.
    pub effective_to: Option<NaiveDate>,
}

impl Share {
    /// Whether this share was in force on `on`.
    ///
    /// The end is exclusive: a share ending 2026-06-01 is not in force on that
    /// day, so a sell-down dated 2026-06-01 and its replacement starting the same
    /// day do not overlap. Overlap would double-count a movement.
    pub fn covers(&self, on: NaiveDate) -> bool {
        if on < self.effective_from {
            return false;
        }
        match self.effective_to {
            Some(end) => on < end,
            None => true,
        }
    }
}

/// Why a movement could not be allocated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyndicationError {
    /// Nobody held the loan on the movement's date. A movement with no owner is a
    /// data defect, not a zero-value event - the money moved somewhere.
    NoSharesInForce { on: NaiveDate },
    /// Two shares for the same participant were in force on the same day, which
    /// would double-count them.
    OverlappingShares {
        participant_account_id: Uuid,
        on: NaiveDate,
    },
    /// The movement's date is before the loan existed, or otherwise impossible.
    InvalidDate { on: NaiveDate },
    /// Shares do not sum to one while the loan should be fully syndicated.
    IncompleteShares { total: Decimal },
    /// The movement amount is not positive.
    NonPositiveAmount { amount: Decimal },
    /// The split itself refused - carried through from `bank8::money`.
    Allocation(String),
}

impl std::fmt::Display for SyndicationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSharesInForce { on } => {
                write!(f, "no syndication shares were in force on {on}")
            }
            Self::OverlappingShares {
                participant_account_id,
                on,
            } => write!(
                f,
                "participant {participant_account_id} has more than one share in force on {on}"
            ),
            Self::InvalidDate { on } => write!(f, "{on} is not a valid movement date"),
            Self::IncompleteShares { total } => write!(
                f,
                "syndication shares total {total}, not 1; a fully syndicated loan must be fully owned"
            ),
            Self::NonPositiveAmount { amount } => {
                write!(f, "movement amount must be positive, got {amount}")
            }
            Self::Allocation(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SyndicationError {}

/// One participant's portion of a movement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantAllocation {
    pub participant_account_id: Uuid,
    /// The share in force on the movement's date, recorded so the allocation can
    /// be re-explained later without reconstructing a register that may since have
    /// changed.
    pub share_fraction: Decimal,
    /// This participant's portion. The allocations sum to the movement exactly.
    pub amount: Decimal,
}

/// The shares in force on `on`, in a deterministic order.
///
/// Sorted by participant id so the allocation order - and therefore the
/// remainder tie-break - does not depend on how the rows happened to come out of
/// the database.
pub fn shares_in_force(shares: &[Share], on: NaiveDate) -> Result<Vec<Share>, SyndicationError> {
    let mut live: Vec<Share> = shares.iter().filter(|s| s.covers(on)).cloned().collect();
    if live.is_empty() {
        return Err(SyndicationError::NoSharesInForce { on });
    }
    live.sort_by_key(|s| s.participant_account_id);

    // A participant appearing twice on the same date would be credited twice.
    for pair in live.windows(2) {
        if pair[0].participant_account_id == pair[1].participant_account_id {
            return Err(SyndicationError::OverlappingShares {
                participant_account_id: pair[0].participant_account_id,
                on,
            });
        }
    }
    Ok(live)
}

/// Split a money movement across the participants in force on its date.
///
/// The split is exact: the portions sum to `amount` to the last unit of currency,
/// because the division is delegated to the shared largest-remainder
/// implementation (`bank8::money`) rather than reimplemented. A movement split
/// with a per-participant rounding would lose a cent every time, and a bank with
/// a busy syndicated book would accumulate those quietly.
///
/// # Errors
///
/// [`SyndicationError`] when no share was in force, when a participant has
/// overlapping shares, or when the amount is not positive.
pub fn allocate_movement(
    amount: Decimal,
    shares: &[Share],
    movement_date: NaiveDate,
    scale: u32,
) -> Result<Vec<ParticipantAllocation>, SyndicationError> {
    if amount <= Decimal::ZERO {
        return Err(SyndicationError::NonPositiveAmount { amount });
    }
    let live = shares_in_force(shares, movement_date)?;
    let weights: Vec<Decimal> = live.iter().map(|s| s.share_fraction).collect();

    let amounts = bank8::money::allocate_amounts(amount, &weights, scale)
        .map_err(|e| SyndicationError::Allocation(e.to_string()))?;

    Ok(live
        .into_iter()
        .zip(amounts)
        .map(|(s, amount)| ParticipantAllocation {
            participant_account_id: s.participant_account_id,
            share_fraction: s.share_fraction,
            amount,
        })
        .collect())
}

/// Whether the shares in force on `on` account for the whole loan.
///
/// A loan under syndication must be fully owned: the fractions in force on any
/// date are either exactly one, or the bank is knowingly carrying an unsyndicated
/// remainder. This is checked rather than assumed because a fraction missing by
/// 0.001 means a slice of every movement goes unallocated - and unallocated money
/// is money the ledger cannot explain.
///
/// The comparison is exact. Fractions are stored as decimals, so 0.3 + 0.7 is
/// 1.0 and 1/3 + 1/3 + 1/3 stated as decimals is whatever the register says -
/// callers should record fractions that sum exactly, which is why this returns the
/// offending total rather than rounding it away.
pub fn check_shares_complete(shares: &[Share], on: NaiveDate) -> Result<Decimal, SyndicationError> {
    let live = shares_in_force(shares, on)?;
    let total: Decimal = live.iter().map(|s| s.share_fraction).sum();
    if total != Decimal::ONE {
        return Err(SyndicationError::IncompleteShares { total });
    }
    Ok(total)
}

/// Why an allocation could not be recorded.
#[derive(Debug)]
pub enum RecordError {
    /// The split itself refused.
    Syndication(SyndicationError),
    /// The database refused.
    Database(sqlx::Error),
}

impl std::fmt::Display for RecordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Syndication(e) => write!(f, "{e}"),
            Self::Database(e) => write!(f, "recording the allocation: {e}"),
        }
    }
}

impl std::error::Error for RecordError {}

impl From<SyndicationError> for RecordError {
    fn from(e: SyndicationError) -> Self {
        Self::Syndication(e)
    }
}

impl From<sqlx::Error> for RecordError {
    fn from(e: sqlx::Error) -> Self {
        Self::Database(e)
    }
}

/// Load a loan's share register.
///
/// Returns every share row, including superseded ones: the register is a
/// history, and a movement is allocated by the shares in force on ITS date, so
/// the caller must not be handed only today's.
pub async fn load_register(
    conn: &mut sqlx::PgConnection,
    env_id: Uuid,
    loan_id: Uuid,
) -> Result<Vec<Share>, sqlx::Error> {
    use sqlx::Row as _;
    let rows = sqlx::query(
        r#"SELECT participant_account_id, share_fraction, effective_from, effective_to
             FROM syndication_shares
            WHERE env_id = $1 AND loan_id = $2
            ORDER BY effective_from, participant_account_id"#,
    )
    .bind(env_id)
    .bind(loan_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .iter()
        .map(|r| Share {
            participant_account_id: r.get("participant_account_id"),
            share_fraction: r.get("share_fraction"),
            effective_from: r.get("effective_from"),
            effective_to: r.get("effective_to"),
        })
        .collect())
}

/// Record an already-computed split against a loan transaction.
///
/// Separate from [`allocate_and_record`] for the disbursement path: a syndicated
/// drawdown must post each participant's funding BEFORE the loan transaction row
/// exists (the row needs a posting id, and there is one posting per participant),
/// so the split is computed and posted first and recorded here once the
/// transaction id is known.
pub async fn record_allocations(
    conn: &mut sqlx::PgConnection,
    env_id: Uuid,
    loan_id: Uuid,
    loan_transaction_id: Uuid,
    allocations: &[ParticipantAllocation],
) -> Result<(), sqlx::Error> {
    for a in allocations {
        sqlx::query(
            r#"INSERT INTO syndication_allocations
                 (env_id, loan_id, loan_transaction_id, participant_account_id,
                  share_fraction, amount)
               VALUES ($1, $2, $3, $4, $5, $6)
               ON CONFLICT (loan_transaction_id, participant_account_id) DO NOTHING"#,
        )
        .bind(env_id)
        .bind(loan_id)
        .bind(loan_transaction_id)
        .bind(a.participant_account_id)
        .bind(a.share_fraction)
        .bind(a.amount)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Allocate one loan movement across the syndicate and record the split.
///
/// # Returns
///
/// `None` when the loan is **not syndicated** - no share rows exist. That is the
/// ordinary case and must not be an error, or every un-syndicated loan would
/// take a failure path.
///
/// `Some(allocations)` when shares exist. The rows are written to
/// `syndication_allocations` under
/// `UNIQUE (loan_transaction_id, participant_account_id)`, so a retried request
/// collides rather than paying a participant twice. **The caller acts on those
/// rows** to fund the movement - this function records the split; it does not
/// move money.
///
/// # Why the caller must act on the result
///
/// A syndicated loan is funded by its participants. If the caller posts the
/// borrower's movement from one account and ignores the allocation, the other
/// participants' shares are never funded and the bank silently carries the whole
/// position. Returning the rows rather than posting them keeps the money path in
/// one place, but it only works if the caller uses them.
pub async fn allocate_and_record(
    conn: &mut sqlx::PgConnection,
    env_id: Uuid,
    loan_id: Uuid,
    loan_transaction_id: Uuid,
    amount: Decimal,
    movement_date: NaiveDate,
    scale: u32,
) -> Result<Option<Vec<ParticipantAllocation>>, RecordError> {
    let register = load_register(&mut *conn, env_id, loan_id).await?;
    if register.is_empty() {
        return Ok(None);
    }

    let allocations = allocate_movement(amount, &register, movement_date, scale)?;

    record_allocations(
        &mut *conn,
        env_id,
        loan_id,
        loan_transaction_id,
        &allocations,
    )
    .await?;
    Ok(Some(allocations))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Decimal {
        s.parse().expect("decimal literal")
    }

    fn day(y: i32, m: u32, dd: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, dd).unwrap()
    }

    fn p(id: u128) -> Uuid {
        Uuid::from_u128(id)
    }

    /// A share in force from `from` with no end.
    fn share(id: u128, fraction: &str, from: NaiveDate) -> Share {
        Share {
            participant_account_id: p(id),
            share_fraction: d(fraction),
            effective_from: from,
            effective_to: None,
        }
    }

    #[test]
    fn a_two_way_split_is_proportional_and_exact() {
        let shares = vec![
            share(1, "0.6", day(2026, 1, 1)),
            share(2, "0.4", day(2026, 1, 1)),
        ];
        let out = allocate_movement(d("1000"), &shares, day(2026, 3, 1), 2).expect("ok");
        assert_eq!(out[0].amount, d("600.00"));
        assert_eq!(out[1].amount, d("400.00"));
        let total: Decimal = out.iter().map(|a| a.amount).sum();
        assert_eq!(total, d("1000"));
    }

    #[test]
    fn an_indivisible_movement_still_sums_to_the_whole() {
        // Three equal participants and 100.00 cannot divide evenly. The parts must
        // still sum to the movement - this is the case that loses a cent when each
        // participant is rounded independently.
        let from = day(2026, 1, 1);
        let shares = vec![
            share(1, "0.3333333333", from),
            share(2, "0.3333333333", from),
            share(3, "0.3333333334", from),
        ];
        let out = allocate_movement(d("100"), &shares, day(2026, 2, 1), 2).expect("ok");
        let total: Decimal = out.iter().map(|a| a.amount).sum();
        assert_eq!(total, d("100"), "the portions must sum to the movement");
    }

    #[test]
    fn no_cent_is_lost_across_many_movements_and_shapes() {
        // A stranded cent per movement is invisible in one case and material over
        // a book. Sweep amounts and share shapes.
        let from = day(2026, 1, 1);
        let registers: Vec<Vec<Share>> = vec![
            vec![share(1, "1", from)],
            vec![share(1, "0.5", from), share(2, "0.5", from)],
            vec![
                share(1, "0.7", from),
                share(2, "0.2", from),
                share(3, "0.1", from),
            ],
            vec![
                share(1, "0.25", from),
                share(2, "0.25", from),
                share(3, "0.25", from),
                share(4, "0.25", from),
            ],
        ];
        for reg in &registers {
            for amount in ["0.01", "1", "99.99", "1234.56", "1000000.00"] {
                let out = allocate_movement(d(amount), reg, day(2026, 5, 1), 2).expect("ok");
                let total: Decimal = out.iter().map(|a| a.amount).sum();
                assert_eq!(
                    total,
                    d(amount),
                    "register of {} shares, amount {amount}, must allocate exactly",
                    reg.len()
                );
            }
        }
    }

    #[test]
    fn a_movement_allocates_by_the_shares_in_force_on_its_own_date() {
        // The defect effective-dating exists to prevent: a participant who joined
        // later must not be credited for an earlier movement, and one who left
        // must still be credited for movements before they left.
        let old_only = Share {
            participant_account_id: p(1),
            share_fraction: d("1"),
            effective_from: day(2026, 1, 1),
            effective_to: Some(day(2026, 4, 1)),
        };
        let new_only = Share {
            participant_account_id: p(2),
            share_fraction: d("1"),
            effective_from: day(2026, 4, 1),
            effective_to: None,
        };
        let shares = vec![old_only, new_only];

        // Before the sell-down: participant 1 owns it all.
        let before = allocate_movement(d("500"), &shares, day(2026, 2, 1), 2).expect("ok");
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].participant_account_id, p(1));
        assert_eq!(before[0].amount, d("500.00"));

        // On and after the sell-down: participant 2 owns it all.
        let after = allocate_movement(d("500"), &shares, day(2026, 4, 1), 2).expect("ok");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].participant_account_id, p(2));
    }

    #[test]
    fn the_sell_down_boundary_does_not_double_count() {
        // `effective_to` is exclusive, so a share ending 2026-04-01 and one
        // starting 2026-04-01 do not overlap on that day.
        let a = Share {
            participant_account_id: p(1),
            share_fraction: d("1"),
            effective_from: day(2026, 1, 1),
            effective_to: Some(day(2026, 4, 1)),
        };
        assert!(!a.covers(day(2026, 4, 1)), "the end date is exclusive");
        assert!(a.covers(day(2026, 3, 31)));
    }

    #[test]
    fn the_banks_own_share_is_an_ordinary_participant() {
        // Modelled as a row, never as "the remainder": otherwise adding a
        // participant mid-loan silently changes what the bank keeps.
        let shares = vec![
            share(1, "0.4", day(2026, 1, 1)),
            share(99, "0.6", day(2026, 1, 1)),
        ];
        let out = allocate_movement(d("1000"), &shares, day(2026, 2, 1), 2).expect("ok");
        let bank = out
            .iter()
            .find(|a| a.participant_account_id == p(99))
            .expect("the lead share is present");
        assert_eq!(bank.amount, d("600.00"));
        assert_eq!(out.len(), 2, "the bank is one of two participants");
    }

    #[test]
    fn a_movement_with_no_shares_in_force_is_refused() {
        let shares = vec![share(1, "1", day(2026, 6, 1))];
        let err =
            allocate_movement(d("100"), &shares, day(2026, 1, 1), 2).expect_err("must refuse");
        assert!(matches!(err, SyndicationError::NoSharesInForce { .. }));
    }

    #[test]
    fn overlapping_shares_for_one_participant_are_refused() {
        // Two rows in force for the same participant would credit them twice.
        let from = day(2026, 1, 1);
        let shares = vec![
            Share {
                participant_account_id: p(1),
                share_fraction: d("0.5"),
                effective_from: from,
                effective_to: Some(day(2026, 6, 1)),
            },
            Share {
                participant_account_id: p(1),
                share_fraction: d("0.5"),
                effective_from: day(2026, 3, 1),
                effective_to: None,
            },
        ];
        let err =
            allocate_movement(d("100"), &shares, day(2026, 4, 1), 2).expect_err("must refuse");
        assert!(matches!(err, SyndicationError::OverlappingShares { .. }));
    }

    #[test]
    fn a_non_positive_movement_is_refused() {
        let shares = vec![share(1, "1", day(2026, 1, 1))];
        assert!(matches!(
            allocate_movement(Decimal::ZERO, &shares, day(2026, 2, 1), 2).expect_err("refuse"),
            SyndicationError::NonPositiveAmount { .. }
        ));
    }

    #[test]
    fn shares_that_do_not_total_one_are_reported() {
        // 0.9 total means a tenth of every movement goes unallocated.
        let from = day(2026, 1, 1);
        let shares = vec![share(1, "0.6", from), share(2, "0.3", from)];
        let err = check_shares_complete(&shares, day(2026, 2, 1)).expect_err("must refuse");
        match err {
            SyndicationError::IncompleteShares { total } => assert_eq!(total, d("0.9")),
            other => panic!("expected IncompleteShares, got {other:?}"),
        }
    }

    #[test]
    fn a_fully_owned_loan_passes_the_completeness_check() {
        let from = day(2026, 1, 1);
        let shares = vec![share(1, "0.6", from), share(2, "0.4", from)];
        assert_eq!(
            check_shares_complete(&shares, day(2026, 2, 1)).expect("ok"),
            Decimal::ONE
        );
    }

    #[test]
    fn completeness_is_evaluated_on_the_date_asked_not_today() {
        // At the start one participant owns everything; later it is split. Each
        // date must be judged on its own register.
        let shares = vec![
            Share {
                participant_account_id: p(1),
                share_fraction: d("1"),
                effective_from: day(2026, 1, 1),
                effective_to: Some(day(2026, 3, 1)),
            },
            Share {
                participant_account_id: p(2),
                share_fraction: d("0.5"),
                effective_from: day(2026, 3, 1),
                effective_to: None,
            },
            Share {
                participant_account_id: p(3),
                share_fraction: d("0.5"),
                effective_from: day(2026, 3, 1),
                effective_to: None,
            },
        ];
        assert!(check_shares_complete(&shares, day(2026, 2, 1)).is_ok());
        assert!(check_shares_complete(&shares, day(2026, 4, 1)).is_ok());
    }

    #[test]
    fn allocation_is_deterministic_whatever_the_row_order() {
        let from = day(2026, 1, 1);
        let a = vec![share(1, "0.5", from), share(2, "0.5", from)];
        let b = vec![share(2, "0.5", from), share(1, "0.5", from)];
        let out_a = allocate_movement(d("100"), &a, day(2026, 2, 1), 2).expect("ok");
        let out_b = allocate_movement(d("100"), &b, day(2026, 2, 1), 2).expect("ok");
        assert_eq!(out_a, out_b, "row order must not change the allocation");
    }

    #[test]
    fn a_drawdown_funding_split_sums_to_the_drawdown() {
        // The disbursement path: each participant funds its share, so the
        // contribution amounts must sum to exactly what the borrower receives.
        // If they do not, the borrower is funded by money that was never
        // contributed - or the participants contribute more than was lent.
        let from = day(2026, 1, 1);
        let shares = vec![
            share(1, "0.35", from),
            share(2, "0.35", from),
            share(99, "0.3", from),
        ];
        for amount in ["10000", "1234.56", "0.03", "99999.99"] {
            let out = allocate_movement(d(amount), &shares, day(2026, 2, 1), 2).expect("ok");
            let funded: Decimal = out.iter().map(|a| a.amount).sum();
            assert_eq!(
                funded,
                d(amount),
                "participant funding must sum to the drawdown {amount}"
            );
        }
    }

    #[test]
    fn the_lead_bank_funds_its_own_share_not_the_remainder() {
        // A drawdown must not silently fall entirely on the lead because the
        // participants' rows were ignored.
        let from = day(2026, 1, 1);
        let shares = vec![share(1, "0.6", from), share(99, "0.4", from)];
        let out = allocate_movement(d("1000"), &shares, day(2026, 2, 1), 2).expect("ok");
        assert_eq!(out.len(), 2, "both participants fund the drawdown");
        let lead = out
            .iter()
            .find(|a| a.participant_account_id == p(99))
            .expect("lead present");
        assert_eq!(lead.amount, d("400.00"), "the lead funds only its share");
    }

    #[test]
    fn a_write_off_allocates_across_participants_like_any_other_movement() {
        // A write-off is a loss shared in proportion; it must not fall entirely on
        // the lead bank.
        let from = day(2026, 1, 1);
        let shares = vec![share(1, "0.3", from), share(99, "0.7", from)];
        let out = allocate_movement(d("1000"), &shares, day(2026, 5, 1), 2).expect("ok");
        assert_eq!(out[0].amount, d("300.00"));
        assert_eq!(out[1].amount, d("700.00"));
    }
}
