// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Contract tests for the borrowing-base surface: the wire shapes, the
//! decision path independent of I/O, and the request bodies the customer
//! app actually sends.
//!
//! Why this suite exists separately from `http_contract.rs`: that one
//! proves the transport (routing, auth gate, 404s) using routes that need
//! no state. These prove the CONTRACT a client codes against - the field
//! names, the money-as-string rule, and the fact that optional fields are
//! genuinely optional on the way in. A rename that silently breaks the
//! eBank app shows up here, not as an empty card on a device.
//!
//! Three concerns, in order:
//!
//! 1. **Requests decode leniently.** The app omits `merchant`, `card_id`,
//!    `cap` and `allow_partial`; every one of those must default rather
//!    than reject the whole purchase.
//! 2. **Responses encode money as a string.** A client that receives
//!    money as a JSON number loses precision at the language boundary -
//!    the one thing a money API must never do.
//! 3. **The decision path is drivable without a database.** The handler
//!    delegates to `decide_for`, so frozen state, the waterfall and
//!    partial behaviour are asserted here rather than only through SQL.

use axum::http::StatusCode;
use bank8_lending_server::borrowing_base::{
    decide_authorization, ComputedCertificate, Decision, Tranche,
};
use bank8_lending_server::handlers::borrowing_base::{
    charge_transition_legal, compose_position_reading, decide_for, tranches_for, validate_charge,
    validate_encumbrance, validate_policy, validate_reading, AuthorisationRequest,
    CertificateResponse, LtvEntryBody, LtvPolicyBody, OpenLineRequest, PositionReadingRequest,
    PositionSnapshotBody, PriceSnapshotBody, SweepSettingUpdate, ValuationRequest, GRACE_TRANCHE,
};
use rust_decimal::Decimal;
use uuid::Uuid;

fn dec(s: &str) -> Decimal {
    s.parse().expect("decimal literal")
}

fn certificate(available: &str) -> ComputedCertificate {
    let available = dec(available);
    ComputedCertificate {
        collateral_total: available * dec("2"),
        lendable: available,
        credit_limit: available,
        drawn: Decimal::ZERO,
        held: Decimal::ZERO,
        available,
        rows: Vec::new(),
    }
}

// ── Requests decode leniently ────────────────────────────────────────────

#[test]
fn an_authorisation_without_optional_fields_decodes() {
    // The eBank app sends exactly these three fields. A `merchant` the app
    // does not know about, and `allow_partial` for a product with no
    // partial mode, must both default rather than reject the purchase.
    let json = serde_json::json!({
        "line_id": Uuid::nil(),
        "external_ref": "auth-1",
        "amount": "42.50"
    });
    let req: AuthorisationRequest =
        serde_json::from_value(json).expect("a minimal authorization must decode");
    assert_eq!(req.external_ref, "auth-1");
    assert_eq!(req.amount, dec("42.50"));
    assert!(req.merchant.is_none(), "merchant defaults to absent");
    assert!(!req.allow_partial, "partial defaults to false, not true");
}

#[test]
fn money_in_a_request_decodes_from_a_string() {
    // Money crosses the wire as a string in BOTH directions. A JSON number
    // would be a float in most clients, and a float is not money.
    let json = serde_json::json!({
        "line_id": Uuid::nil(),
        "external_ref": "auth-2",
        "amount": "0.10"
    });
    let req: AuthorisationRequest = serde_json::from_value(json).expect("decode");
    assert_eq!(
        req.amount,
        dec("0.10"),
        "the tenth of a cent survives - no float rounding"
    );
}

#[test]
fn a_malformed_amount_is_refused_rather_than_defaulted() {
    // A missing amount must NOT silently become zero: a zero-amount
    // authorization would decline and the customer would see a refused
    // purchase with no explanation.
    let json = serde_json::json!({
        "line_id": Uuid::nil(),
        "external_ref": "auth-3"
    });
    assert!(
        serde_json::from_value::<AuthorisationRequest>(json).is_err(),
        "amount is required"
    );
}

#[test]
fn opening_a_line_without_a_card_decodes() {
    let json = serde_json::json!({
        "customer_id": Uuid::nil(),
        "repayment_account_id": Uuid::nil(),
        "denomination": "CAD"
    });
    let req: OpenLineRequest = serde_json::from_value(json).expect("decode");
    assert!(req.card_id.is_none(), "a line may open before its card");
    assert_eq!(req.denomination, "CAD");
}

#[test]
fn a_customer_session_need_not_supply_customer_id() {
    let json = serde_json::json!({
        "repayment_account_id": Uuid::nil(),
        "denomination": "CAD"
    });
    let req: OpenLineRequest = serde_json::from_value(json).expect("decode customer request");
    assert_eq!(
        req.customer_id, None,
        "customer identity comes from the token"
    );
}

/// A caller cannot choose or supply the bank's internal settlement account.
#[test]
fn opening_a_line_rejects_a_client_supplied_settlement_account() {
    let json = serde_json::json!({
        "customer_id": Uuid::nil(),
        "account_id": Uuid::nil(),
        "repayment_account_id": Uuid::nil(),
        "denomination": "CAD"
    });
    assert!(
        serde_json::from_value::<OpenLineRequest>(json).is_err(),
        "the line service derives its internal settlement account"
    );
}

#[test]
fn opening_a_line_without_a_repayment_account_is_refused() {
    let json = serde_json::json!({
        "customer_id": Uuid::nil(),
        "denomination": "CAD"
    });
    assert!(
        serde_json::from_value::<OpenLineRequest>(json).is_err(),
        "a line cannot open without the account its repayments come from"
    );
}

#[test]
fn a_valuation_without_a_confidence_band_decodes() {
    // A feed that reports only a point estimate still lands; the engine
    // decides what to do with a reading that has no confidence band.
    let json = serde_json::json!({
        "source_kind": "securities",
        "source_ref": "acct-1",
        "value": "15000.00",
        "observed_at": "2026-12-04T10:00:00Z"
    });
    let req: ValuationRequest = serde_json::from_value(json).expect("decode");
    assert_eq!(req.value, dec("15000.00"));
    assert!(req.confidence_low.is_none());
    assert!(
        req.encumbrance.is_none(),
        "a reading with no prior charge is unencumbered, not refused"
    );
}

#[test]
fn a_property_reading_carries_the_prior_charge_against_it() {
    // What is already secured against the asset is part of the reading, so
    // it ages with the value it is deducted from (DESIGN.md "A property
    // counts as EQUITY, not as its price").
    let json = serde_json::json!({
        "source_kind": "property",
        "source_ref": "home-1",
        "value": "1000000.00",
        "confidence_low": "900000.00",
        "encumbrance": "550000.00",
        "observed_at": "2026-12-04T10:00:00Z"
    });
    let req: ValuationRequest = serde_json::from_value(json).expect("decode");
    assert_eq!(req.encumbrance, Some(dec("550000.00")));
}

#[test]
fn a_sweep_toggle_without_a_cap_decodes() {
    let json = serde_json::json!({ "enabled": true });
    let req: SweepSettingUpdate = serde_json::from_value(json).expect("decode");
    assert!(req.enabled);
    assert!(
        req.cap.is_none(),
        "no cap means the whole source participates"
    );
}

#[test]
fn a_policy_body_defaults_the_stale_window() {
    // An operator authoring a ladder should not have to remember the
    // staleness field; the default is the documented one.
    let json = serde_json::json!({
        "entries": [{"class": "securities", "ltv": "0.5"}],
        "combined_ceiling": "0.5"
    });
    let body: LtvPolicyBody = serde_json::from_value(json).expect("decode");
    assert_eq!(body.stale_after_hours, 24, "the documented default");
    assert!(body.entries[0].cap_pct.is_none());
}

// ── Responses encode money as a string ───────────────────────────────────

#[test]
fn a_certificate_encodes_every_amount_as_a_string() {
    let cert = CertificateResponse {
        id: Uuid::nil(),
        line_id: Uuid::nil(),
        as_of: chrono::NaiveDate::from_ymd_opt(2026, 12, 4).expect("date"),
        next_as_of: chrono::NaiveDate::from_ymd_opt(2026, 12, 5).expect("date"),
        credit_limit: dec("12345.67"),
        drawn: dec("1000.01"),
        held: dec("500.50"),
        available: dec("10845.16"),
        rows: serde_json::json!([]),
    };
    let json = serde_json::to_value(&cert).expect("encode");

    for field in ["credit_limit", "drawn", "held", "available"] {
        assert!(
            json[field].is_string(),
            "{field} must cross the wire as a string, got {}",
            json[field]
        );
    }
    assert_eq!(json["credit_limit"], "12345.67");
    assert_eq!(json["available"], "10845.16");
    // The date is an ISO date, not a timestamp: a certificate is per-day.
    assert_eq!(json["as_of"], "2026-12-04");
    // The next certificate is due the following day: derived from as_of,
    // never stored, so the first screen can say when the limit is next due.
    assert_eq!(json["next_as_of"], "2026-12-05");
}

#[test]
fn a_certificate_keeps_trailing_precision_as_a_string() {
    // The failure this pins: `1.10` becoming `1.1` on the wire, or
    // `0.10` becoming `0.10000000000000001`. As a string both survive.
    let cert = CertificateResponse {
        id: Uuid::nil(),
        line_id: Uuid::nil(),
        next_as_of: chrono::NaiveDate::from_ymd_opt(2026, 12, 5).expect("date"),
        as_of: chrono::NaiveDate::from_ymd_opt(2026, 12, 4).expect("date"),
        credit_limit: dec("0.10"),
        drawn: Decimal::ZERO,
        held: Decimal::ZERO,
        available: dec("1.10"),
        rows: serde_json::json!([]),
    };
    let json = serde_json::to_value(&cert).expect("encode");
    assert_eq!(json["credit_limit"], "0.10");
    assert_eq!(json["available"], "1.10");
}

// ── The waterfall is a fixed, testable shape ─────────────────────────────

#[test]
fn the_waterfall_is_grace_then_collateral() {
    // The ORDER is the commercial behaviour: grace (uncollateralised)
    // funds small purchases first so a coffee does not depend on a
    // collateral re-read. Pinning the shape means a reordering is a
    // visible test change rather than a silent cost shift to customers.
    let c = certificate("25000");
    let t = tranches_for(&c);
    let keys: Vec<&str> = t.iter().map(|x| x.key.as_str()).collect();
    assert_eq!(keys, vec!["grace", "collateral"]);
    assert_eq!(t[0].remaining, Decimal::from(GRACE_TRANCHE));
    assert_eq!(
        t[1].remaining, c.available,
        "the collateral tranche is exactly the certificate's headroom"
    );
}

#[test]
fn the_collateral_tranche_is_named_for_what_it_draws_not_by_a_class() {
    // A property-backed line and a securities-backed line share one engine.
    // A purchase on the property card must not be attributed to a securities
    // tranche the customer does not hold: the tranche key names collateral.
    let c = certificate("25000");
    let keys: Vec<String> = tranches_for(&c).into_iter().map(|t| t.key).collect();
    assert!(
        !keys.iter().any(|k| k == "securities"),
        "a property line's attribution must not claim a securities tranche"
    );
    assert!(
        keys.iter().any(|k| k == "collateral"),
        "the collateral-backed key is class-neutral"
    );
}

#[test]
fn the_collateral_tranche_shrinks_with_availability() {
    // Availability below the grace line: the partial is capped at what is
    // available, and grace still funds it because the amount fits there.
    let c = certificate("400");
    let t = tranches_for(&c);
    assert_eq!(t[1].remaining, dec("400"));
    assert_eq!(
        decide_for("active", &c, dec("900"), true),
        Decision::ApprovePartial {
            amount: dec("400"),
            tranche: "grace".into()
        },
        "the partial amount is availability, funded from grace"
    );
}

// ── decide_for: the handler's decision path, without I/O ─────────────────

#[test]
fn decide_for_declines_a_frozen_line() {
    let c = certificate("25000");
    assert_eq!(
        decide_for("frozen", &c, dec("10"), true),
        Decision::Decline {
            reason: "the line is frozen".into()
        }
    );
}

#[test]
fn decide_for_approves_a_within_grace_purchase_from_grace() {
    let c = certificate("25000");
    assert_eq!(
        decide_for("active", &c, dec("42.50"), false),
        Decision::Approve {
            tranche: "grace".into()
        }
    );
}

#[test]
fn decide_for_approves_a_large_purchase_from_collateral() {
    let c = certificate("25000");
    assert_eq!(
        decide_for("active", &c, dec("5000"), false),
        Decision::Approve {
            tranche: "collateral".into()
        }
    );
}

#[test]
fn decide_for_declines_an_over_limit_purchase_without_partial() {
    let c = certificate("100");
    match decide_for("active", &c, dec("500"), false) {
        Decision::Decline { reason } => assert!(reason.contains("exceeds available")),
        other => panic!("expected decline, got {other:?}"),
    }
}

#[test]
fn decide_for_partially_approves_when_allowed() {
    let c = certificate("100");
    assert_eq!(
        decide_for("active", &c, dec("500"), true),
        Decision::ApprovePartial {
            amount: dec("100"),
            tranche: "grace".into()
        },
        "partial approval caps at availability, funded from grace (500)"
    );
}

#[test]
fn decide_for_never_returns_a_negative_or_over_limit_amount() {
    // A property over generated availability: whatever the inputs, an
    // approval never exceeds availability, and a partial is always > 0.
    for limit in ["0.01", "1", "999999.99"] {
        for amount in ["0.01", "1.00", "1000000"] {
            let c = certificate(limit);
            match decide_for("active", &c, dec(amount), true) {
                Decision::Approve { .. } => {
                    assert!(
                        dec(amount) <= c.available,
                        "approved {amount} exceeds available {}",
                        c.available
                    );
                }
                Decision::ApprovePartial { amount: a, .. } => {
                    assert!(a > Decimal::ZERO, "a partial must be positive");
                    assert!(a <= c.available, "a partial must fit availability");
                }
                Decision::Decline { .. } => {}
            }
        }
    }
}

#[test]
fn decide_for_declines_rather_than_approving_on_a_zero_availability_line() {
    let c = certificate("0");
    assert!(
        matches!(
            decide_for("active", &c, dec("10"), true),
            Decision::Decline { .. }
        ),
        "a fully drawn line cannot approve even partially"
    );
}

// ── The router's contract when tranches disagree with availability ───────

#[test]
fn the_router_names_the_last_tranche_when_none_has_room() {
    // The decision approves because the amount is within availability; the
    // tranche names where the liability lands. Falling back to the last
    // tranche keeps an affordable purchase from being declined because the
    // caller sized the tranches wrong.
    let c = certificate("1000");
    let tight = vec![
        Tranche {
            key: "a".into(),
            remaining: dec("1"),
        },
        Tranche {
            key: "b".into(),
            remaining: dec("2"),
        },
    ];
    assert_eq!(
        decide_authorization(false, &c, dec("900"), &tight, false),
        Decision::Approve {
            tranche: "b".into()
        }
    );
}

// ── Write-side validation (the LTV ladder and readings) ──────────────────
//
// These rules live in the write path because a ladder that cannot compute
// is worse than a rejected ladder: the compute refuses it later, and the
// customer sees a limit they cannot explain. Asserting the refusal here
// keeps the message and the boundary in one place.

fn body(ceiling: &str, entries: Vec<(&str, &str)>) -> LtvPolicyBody {
    LtvPolicyBody {
        entries: entries
            .into_iter()
            .map(|(class, ltv)| LtvEntryBody {
                class: class.into(),
                ltv: dec(ltv),
                cap_pct: None,
            })
            .collect(),
        combined_ceiling: dec(ceiling),
        stale_after_hours: 24,
    }
}

#[test]
fn a_valid_ladder_converts_to_the_domain_policy() {
    let p = validate_policy(&body("0.5", vec![("securities", "0.5")])).expect("valid");
    assert_eq!(p.combined_ceiling, dec("0.5"));
    assert_eq!(p.entries.len(), 1);
    assert_eq!(p.entries[0].class, "securities");
    assert_eq!(p.stale_after_hours, 24);
}

#[test]
fn a_ladder_with_no_entries_is_refused() {
    let (status, msg) = validate_policy(&body("0.5", vec![])).expect_err("must refuse");
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(msg.contains("at least one ladder entry"), "got: {msg}");
}

#[test]
fn an_ltv_outside_zero_to_one_is_refused() {
    for bad in ["1.01", "-0.01"] {
        let (status, msg) = validate_policy(&body("0.5", vec![("securities", bad)]))
            .expect_err("an LTV outside [0,1] must refuse");
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(msg.contains("must be in [0, 1]"), "got: {msg}");
        assert!(msg.contains(bad), "the message names the offending value");
    }
}

#[test]
fn an_ltv_at_the_boundaries_is_accepted() {
    // 0 is a class that lends nothing (legitimate: an unaccepted asset the
    // customer can still see), 1 is fully lendable.
    for ok in ["0", "1"] {
        validate_policy(&body("1", vec![("securities", ok)]))
            .unwrap_or_else(|e| panic!("ltv {ok} must be accepted: {}", e.1));
    }
}

#[test]
fn a_ceiling_outside_the_open_closed_unit_interval_is_refused() {
    for bad in ["0", "1.01", "-0.5"] {
        let (status, msg) = validate_policy(&body(bad, vec![("securities", "0.5")]))
            .expect_err("a ceiling outside (0,1] must refuse");
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(msg.contains("combined_ceiling"), "got: {msg}");
    }
}

#[test]
fn a_ceiling_of_one_is_accepted() {
    validate_policy(&body("1", vec![("securities", "0.5")])).expect("a ceiling of 1 is valid");
}

#[test]
fn a_negative_reading_is_refused() {
    let (status, msg) = validate_reading(dec("-0.01")).expect_err("must refuse");
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(msg.contains("must not be negative"), "got: {msg}");
}

#[test]
fn a_zero_reading_is_accepted() {
    // A zero valuation is real (a position closed out); it is not a defect.
    validate_reading(Decimal::ZERO).expect("zero is a legitimate reading");
}

#[test]
fn a_negative_encumbrance_is_refused() {
    // A negative prior charge would silently RAISE a limit above what the
    // security can secure: it is a feed defect, not a customer state.
    let (status, msg) = validate_encumbrance(Some(dec("-0.01"))).expect_err("must refuse");
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(msg.contains("must not be negative"), "got: {msg}");
}

#[test]
fn an_unencumbered_or_zero_encumbrance_is_accepted() {
    validate_encumbrance(None).expect("no prior charge is legitimate");
    validate_encumbrance(Some(Decimal::ZERO)).expect("a cleared charge is legitimate");
}

#[test]
fn a_registered_charge_requires_a_registry_reference() {
    // A registered or released charge names the external registration
    // record: without it the lender cannot show the lien exists.
    let (status, msg) = validate_charge("registered", None).expect_err("must refuse");
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(msg.contains("registry reference"), "got: {msg}");
    let (status, _) = validate_charge("released", Some("  ")).expect_err("blank is not a ref");
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // With a reference, and for the states that carry none, it is valid.
    validate_charge("registered", Some("REG-1")).expect("a registered charge is legitimate");
    validate_charge("pending", None).expect("a pending charge needs no reference");
    validate_charge("released", Some("REG-1")).expect("a released charge is legitimate");
}

#[test]
fn an_unknown_charge_state_is_refused() {
    for bad in ["", "active", "lien", "not_applicable"] {
        let (status, _) = validate_charge(bad, Some("REG-1")).expect_err("unknown state");
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad:?}");
    }
}

#[test]
fn the_charge_state_machine_is_forward_only() {
    assert!(charge_transition_legal("not_applicable", "pending"));
    assert!(charge_transition_legal("pending", "registered"));
    assert!(charge_transition_legal("registered", "released"));
    // Backwards, repeating a state, or skipping a step is illegal.
    for (a, b) in [
        ("pending", "not_applicable"),
        ("registered", "pending"),
        ("released", "registered"),
        ("pending", "pending"),
        ("not_applicable", "registered"),
        ("not_applicable", "released"),
        ("registered", "registered"),
    ] {
        assert!(!charge_transition_legal(a, b), "{a} -> {b} must be illegal");
    }
}

// ── Position readings from positions and prices (BRD-9) ────────────────────

#[test]
fn a_position_reading_values_units_times_price_and_carries_the_older_time() {
    // The feed reports what the customer holds and what a unit is worth; the
    // service composes the reading, never a typed figure.
    let position = PositionSnapshotBody {
        symbol: "AAPL".into(),
        units: "100".into(),
        observed_at: "2026-01-10T10:00:00Z".into(),
    };
    let price = PriceSnapshotBody {
        symbol: "AAPL".into(),
        price: "172.35".into(),
        observed_at: "2026-01-09T16:00:00Z".into(),
    };
    let (value, observed) =
        compose_position_reading(&position, &price).expect("a valid pair composes");
    assert_eq!(value, dec("17235.00"));
    // The price is older than the position, so the reading is stamped with
    // the price's time: the pair is only as fresh as its weakest half.
    assert_eq!(observed.to_rfc3339(), "2026-01-09T16:00:00+00:00");
}

#[test]
fn a_position_reading_is_refused_on_a_feed_defect() {
    let position = PositionSnapshotBody {
        symbol: "AAPL".into(),
        units: "-1".into(),
        observed_at: "2026-01-10T10:00:00Z".into(),
    };
    let price = PriceSnapshotBody {
        symbol: "AAPL".into(),
        price: "172.35".into(),
        observed_at: "2026-01-10T10:00:00Z".into(),
    };
    let (status, _) = compose_position_reading(&position, &price).expect_err("negative units");
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let position = PositionSnapshotBody {
        symbol: "AAPL".into(),
        units: "100".into(),
        observed_at: "2026-01-10T10:00:00Z".into(),
    };
    let price = PriceSnapshotBody {
        symbol: "MSFT".into(),
        price: "410.00".into(),
        observed_at: "2026-01-10T10:00:00Z".into(),
    };
    let (status, _) = compose_position_reading(&position, &price).expect_err("mismatched symbols");
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[test]
fn a_position_reading_request_decodes_without_the_optional_line_or_link() {
    // The feed names the symbol and the two snapshots; the line and the link
    // are optional, and the environment defaults to the caller's own.
    let json = serde_json::json!({
        "position": {
            "symbol": "AAPL",
            "units": "100",
            "observed_at": "2026-01-10T10:00:00Z"
        },
        "price": {
            "symbol": "AAPL",
            "price": "172.35",
            "observed_at": "2026-01-10T10:00:00Z"
        }
    });
    let req: PositionReadingRequest = serde_json::from_value(json)
        .expect("a position/price pair without a line or link must decode");
    assert_eq!(req.position.symbol, "AAPL");
    assert!(req.line_id.is_none(), "line defaults to absent");
    assert!(req.link_id.is_none(), "link defaults to absent");
    assert!(req.env_id.is_none(), "env defaults to the caller's own");
}
