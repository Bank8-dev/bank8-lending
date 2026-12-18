// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Collateral readings from positions and prices (BRD-9).
//!
//! A securities-backed line reads its collateral from a POSITION and a
//! MARKET PRICE, never from a number a person typed. Two facts arrive from
//! the outside world - the units held (a position snapshot) and what one
//! unit is worth (a price) - and this module composes them into the one
//! figure the certificate consumes: the reading's value.
//!
//! The pure part is here, asserted without a database:
//!
//! - **value = units * price**, and never a negative figure: a negative
//!   position or a negative price is a feed defect, not a customer state,
//!   and is refused rather than landed as a reading that would silently
//!   understate a limit;
//! - **a reading is only as fresh as the OLDER of its two inputs**: a
//!   position counted at a stale price is stale, and a price applied to a
//!   stale position is stale. The staleness window is the policy's
//!   `stale_after_hours` and the freshness check stays where it is (the
//!   certificate), so this module only carries the timestamp the reading
//!   was observed at - the older of the two;
//! - **a price change alone re-values every position holding that price**:
//!   a feed that lands the new price can produce a reading for every
//!   affected link in one act, each with the same observed_at.
//!
//! The service layer (`handlers::borrowing_base::land_position_reading`)
//! owns the transaction; this file owns the arithmetic and the decision of
//! what a given (position, price) pair means.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// One unit of a security a customer holds, as a feed reports it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PositionSnapshot {
    /// The instrument the position is in (the symbol or security id).
    pub symbol: String,
    /// The units held. Negative is a defect and is refused.
    pub units: Decimal,
    /// When this position snapshot was observed.
    pub observed_at: chrono::DateTime<chrono::Utc>,
}

/// What one unit of an instrument is worth, as a feed reports it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PriceSnapshot {
    /// The instrument the price is for (the same key as the position's symbol).
    pub symbol: String,
    /// The value of one unit in the line's denomination.
    pub price: Decimal,
    /// When this price was observed.
    pub observed_at: chrono::DateTime<chrono::Utc>,
}

/// Why a position reading could not be composed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PositionFeedRefusal {
    /// The position's units are negative: a feed defect.
    NegativeUnits,
    /// The price is negative: a feed defect.
    NegativePrice,
    /// The position and the price name different instruments.
    SymbolMismatch,
}

impl PositionFeedRefusal {
    /// The plain-language reason, for the caller's 422 body.
    pub fn message(&self) -> &'static str {
        match self {
            PositionFeedRefusal::NegativeUnits => "position units must not be negative",
            PositionFeedRefusal::NegativePrice => "price must not be negative",
            PositionFeedRefusal::SymbolMismatch => {
                "the position and the price name different instruments"
            }
        }
    }
}

/// The valuation a position at a price is worth, plus the timestamp it was
/// observed at.
///
/// The observed_at is the OLDER of the two inputs because the pair is only
/// as fresh as its weakest half: a position counted at a stale price is a
/// stale valuation, and the certificate's staleness rule then refuses it
/// exactly as it refuses any other stale reading. Rounding is to the
/// currency's cents so the landed figure is a money amount, not a fraction
/// of a cent.
#[derive(Debug, Clone, PartialEq)]
pub struct PositionValuation {
    /// units * price, floored at zero by the callers' validation.
    pub value: Decimal,
    /// The older of the position's and the price's observation times.
    pub observed_at: chrono::DateTime<chrono::Utc>,
}

/// Compose a position and a price into the reading's value.
///
/// A negative unit count or a negative price is a feed defect and is
/// refused; the two sides must name the same instrument. The value is
/// rounded to 2 decimal places (banker's rounding is not wanted for money
/// here: `round_dp` is half-away-from-zero, and a valuation is never
/// negative by this point).
pub fn value_position(
    position: &PositionSnapshot,
    price: &PriceSnapshot,
) -> Result<PositionValuation, PositionFeedRefusal> {
    if position.units < Decimal::ZERO {
        return Err(PositionFeedRefusal::NegativeUnits);
    }
    if price.price < Decimal::ZERO {
        return Err(PositionFeedRefusal::NegativePrice);
    }
    if position.symbol != price.symbol {
        return Err(PositionFeedRefusal::SymbolMismatch);
    }
    let value = (position.units * price.price).round_dp(2);
    let observed_at = position.observed_at.min(price.observed_at);
    Ok(PositionValuation { value, observed_at })
}

/// One collateral link a price change touches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AffectedLink {
    /// The link id (the collateral row the reading lands on).
    pub link_id: uuid::Uuid,
    /// The source reference (the position scope) the link names.
    pub source_ref: String,
}

/// Whether a link names a symbol directly or holds a portfolio scope.
///
/// The design composes positions through a trade8 position scope: a link's
/// `source_ref` is either the symbol itself (`AAPL`) or a scope that
/// contains it (`portfolio:alice`). A price for `AAPL` affects the first
/// directly; a position snapshot from a scope produces the value for the
/// second. The match is case-insensitive on the symbol because a feed's
/// casing is not a contract.
pub fn link_matches_symbol(source_ref: &str, symbol: &str) -> bool {
    let reference = source_ref.trim();
    if reference.eq_ignore_ascii_case(symbol.trim()) {
        return true;
    }
    // A scoped reference may carry the symbol as its last segment
    // (`portfolio:alice:AAPL`); a bare scope (`portfolio:alice`) does not
    // name a symbol and is not matched by a single price.
    reference
        .rsplit([':', '/'])
        .next()
        .is_some_and(|tail| tail.eq_ignore_ascii_case(symbol.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    fn dec(s: &str) -> Decimal {
        s.parse().expect("decimal literal")
    }

    fn position(symbol: &str, units: Decimal, at: i64) -> PositionSnapshot {
        PositionSnapshot {
            symbol: symbol.to_string(),
            units,
            observed_at: Utc.timestamp_opt(at, 0).unwrap(),
        }
    }

    fn price(symbol: &str, price: Decimal, at: i64) -> PriceSnapshot {
        PriceSnapshot {
            symbol: symbol.to_string(),
            price,
            observed_at: Utc.timestamp_opt(at, 0).unwrap(),
        }
    }

    #[test]
    fn a_position_at_a_price_is_units_times_price() {
        let v = value_position(
            &position("AAPL", dec("100"), 1_700_000_000),
            &price("AAPL", dec("172.35"), 1_700_000_000),
        )
        .expect("a valid position composes");
        assert_eq!(v.value, dec("17235.00"));
    }

    #[test]
    fn the_value_is_rounded_to_money_cents() {
        // 3 units at a fractional price: the product is rounded to cents so
        // the reading is a money amount, never a fraction of a cent.
        let v = value_position(
            &position("X", dec("3"), 1_700_000_000),
            &price("X", dec("12.345"), 1_700_000_000),
        )
        .expect("a valid position composes");
        assert_eq!(v.value, dec("37.04"));
    }

    #[test]
    fn a_negative_position_or_price_is_refused() {
        assert_eq!(
            value_position(
                &position("AAPL", dec("-1"), 1_700_000_000),
                &price("AAPL", dec("172.35"), 1_700_000_000),
            ),
            Err(PositionFeedRefusal::NegativeUnits),
        );
        assert_eq!(
            value_position(
                &position("AAPL", dec("1"), 1_700_000_000),
                &price("AAPL", dec("-5"), 1_700_000_000),
            ),
            Err(PositionFeedRefusal::NegativePrice),
        );
    }

    #[test]
    fn a_position_and_a_price_for_different_instruments_are_refused() {
        assert_eq!(
            value_position(
                &position("AAPL", dec("100"), 1_700_000_000),
                &price("MSFT", dec("410.00"), 1_700_000_000),
            ),
            Err(PositionFeedRefusal::SymbolMismatch),
        );
    }

    #[test]
    fn the_reading_is_as_fresh_as_the_older_input() {
        // The position is new and the price is old: the valuation is stale,
        // because it rests on a stale price.
        let v = value_position(
            &position("AAPL", dec("100"), 1_700_009_999),
            &price("AAPL", dec("172.35"), 1_700_000_000),
        )
        .expect("a valid position composes");
        assert_eq!(v.observed_at, Utc.timestamp_opt(1_700_000_000, 0).unwrap());
        // The price is new and the position is old: also stale.
        let v = value_position(
            &position("AAPL", dec("100"), 1_700_000_000),
            &price("AAPL", dec("172.35"), 1_700_009_999),
        )
        .expect("a valid position composes");
        assert_eq!(v.observed_at, Utc.timestamp_opt(1_700_000_000, 0).unwrap());
    }

    #[test]
    fn a_zero_price_is_a_valid_but_worthless_reading() {
        // A price of zero is a real market state (a halted or worthless
        // security); it contributes zero and is not refused.
        let v = value_position(
            &position("OLD", dec("100"), 1_700_000_000),
            &price("OLD", dec("0"), 1_700_000_000),
        )
        .expect("a zero price is valid");
        assert_eq!(v.value, dec("0.00"));
    }

    #[test]
    fn a_price_matches_the_symbol_a_link_names() {
        assert!(link_matches_symbol("AAPL", "AAPL"));
        assert!(link_matches_symbol("aapl", "AAPL"));
        assert!(link_matches_symbol("portfolio:alice:AAPL", "AAPL"));
        assert!(link_matches_symbol("portfolio/alice/AAPL", "AAPL"));
        // A bare scope does not name a symbol, so one price cannot match it.
        assert!(!link_matches_symbol("portfolio:alice", "AAPL"));
        // A symbol that merely contains the name is not the same symbol.
        assert!(!link_matches_symbol("AAPLX", "AAPL"));
        assert!(!link_matches_symbol("AAPL", "AAP"));
    }
}
