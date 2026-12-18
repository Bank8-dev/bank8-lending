// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Customer notices (BRD-13, DESIGN.md "Band changes and the notice").
//!
//! The customer is told, in plain words, about each band change on a credit
//! line, through the messages page they already have: a Sentin8:Post message
//! addressed to the customer's auth user. Nothing here is a second inbox - the
//! notice lands in the same `post.inbox` the app reads
//! (`GET /proxy/post/v1/messages?mine=true`).
//!
//! The notice is bounded like every other outbound call and is NEVER fatal to
//! the change: the band transition is recorded and committed before the notice
//! runs, so a Post outage leaves the record standing and the notice is skipped
//! (the recorded transition remains the audit truth). It runs through the
//! `bank8:lending` workload certificate against Sentin8:Post
//! (`sentin8:post:write`), the same token-free identity every other outbound
//! call in this service uses.
//!
//! The wording is plain: what the band means for the customer, why the change
//! happened, and how long they have to cure it. No internal band tokens, no
//! account numbers.

use std::time::Duration;

use uuid::Uuid;

/// How long a notice may take before it is left for a later pass.
const NOTICE_BUDGET: Duration = Duration::from_millis(500);

/// The plain-words notice for a band change on a credit line (BRD-13: each
/// band change is announced with its reason and its cure period).
///
/// `band` is the lending band name (`warning`, `restriction`, `margin_call`,
/// `freeze`, `lifted`); `reason` is the operator's plain-words reason;
/// `cure_days` is the cure period in days when the band carries one.
pub fn band_change_notice(band: &str, reason: &str, cure_days: Option<i32>) -> (String, String) {
    let (subject, meaning) = match band {
        "warning" => (
            "Your line needs attention",
            "The cushion behind your credit line is thinner than we would like. \
             Nothing changes yet.",
        ),
        "restriction" => (
            "Your limit has been reduced",
            "We have reduced your available limit to restore the cushion behind \
             your line. New spending above the reduced limit will be declined.",
        ),
        "margin_call" => (
            "Please repay to restore your limit",
            "We need enough repayment to restore the cushion behind your line \
             within the stated period.",
        ),
        "freeze" => (
            "New spending on your card is paused",
            "New purchases are declined for now. The amount you owe is still owed \
             and the agreement continues.",
        ),
        "lifted" => (
            "Your credit line is back to normal",
            "The change that restricted your line has been cured and your line is \
             back to normal.",
        ),
        _ => (
            "Your credit line has changed",
            "There has been a change to your credit line.",
        ),
    };
    let cure = match cure_days {
        Some(d) if d > 0 => format!("\n\nYou have {d} days to act before the next step."),
        _ => String::new(),
    };
    let body = format!("{meaning}\n\nWhy: {reason}.{cure}");
    (subject.to_string(), body)
}

/// Send one customer notice to Sentin8:Post's `POST /v1/send`, addressed to the
/// customer's auth user.
///
/// Bounded by [`NOTICE_BUDGET`]; returns whether the notice was accepted. Never
/// fails the caller: the band change is already recorded and committed.
pub async fn send_notice(
    http: &reqwest::Client,
    post_url: &str,
    env_id: Uuid,
    recipient_user_id: Option<Uuid>,
    recipient_email: Option<&str>,
    subject: &str,
    body: &str,
) -> bool {
    if post_url.trim().is_empty() {
        return false;
    }
    let payload = serde_json::json!({
        "message_type": "line_notice",
        "category": "account",
        "priority": "normal",
        "recipient_user_id": recipient_user_id,
        "recipient_email": recipient_email,
        "subject": subject,
        "body": body,
        "body_format": "text",
        "env_id": env_id,
        "metadata": { "source": "bank8:lending", "kind": "line_notice" },
    });
    let request = http
        .post(format!("{}/v1/send", post_url.trim_end_matches('/')))
        .json(&payload);
    match tokio::time::timeout(NOTICE_BUDGET, request.send()).await {
        Ok(Ok(resp)) => resp.status().is_success(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restriction_announces_its_reason_and_cure_period() {
        let (subject, body) = band_change_notice("restriction", "the market moved", Some(5));
        assert!(subject.contains("reduced"), "{subject}");
        assert!(body.contains("Why: the market moved"), "{body}");
        assert!(body.contains("5 days"), "{body}");
    }

    #[test]
    fn a_freeze_says_spending_is_paused_and_the_debt_still_stands() {
        let (subject, body) = band_change_notice("freeze", "the cushion was exhausted", None);
        assert!(subject.contains("paused"), "{subject}");
        assert!(body.contains("still owed"), "{body}");
        assert!(!body.contains("freeze"), "{body}");
    }

    #[test]
    fn a_lifted_band_says_the_line_is_back_to_normal() {
        let (_, body) = band_change_notice("lifted", "the shortfall was repaid", None);
        assert!(body.contains("back to normal"), "{body}");
    }

    #[test]
    fn a_cure_period_is_omitted_when_the_band_has_none() {
        let (_, body) = band_change_notice("warning", "a thin cushion", None);
        assert!(!body.contains("days to act"), "{body}");
    }
}
