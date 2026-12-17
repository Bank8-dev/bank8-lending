// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Auth token verification for lending.
//! Step 5 is the ONLY gate (policy design §4.3): handlers verify the
//! token (steps 1-4) with [`verify_token`], then evaluate a
//! `bank8:lending:<resource>:<action>` Shield action via
//! `crate::policy::require`. No per-service scope check remains.

use axum::http::{self, HeaderMap, StatusCode};

use crate::config::LendingConfig;

pub use sentin8::auth::client::AuthContext;

/// Verify the Bearer token and return the auth context (steps 1-4:
/// identity + signature + expiry + tenant). NO scope check - step 5
/// (`crate::policy::require`) is the authorization decision.
pub async fn verify_token(
    config: &LendingConfig,
    headers: &HeaderMap,
) -> Result<AuthContext, (StatusCode, String)> {
    sentin8::auth::client::verify_bearer_token(&config.sentin8_auth_client, headers).await
}

/// Bearer-first, certificate fallback (DESIGN §5) - the canonical order.
///
/// A Bearer JWT always wins (user/delegated/acting-actor flows). The
/// client-certificate workload identity is resolved ONLY when no Authorization
/// header is present: the authorization switch presents its workload
/// certificate to the decision and hold routes with no token at all (the TLS
/// handshake IS the identity, `build_workload_http` mints no bearer), so a
/// bearer-only check answered 401 on every call the switch made.
pub async fn verify(
    registry: &sentin8::auth::workload_registry::WorkloadMap,
    config: &LendingConfig,
    headers: &HeaderMap,
) -> Result<AuthContext, (StatusCode, String)> {
    let has_bearer =
        headers.contains_key(http::header::AUTHORIZATION) || headers.contains_key("authorization");
    if !has_bearer {
        if let Some(workload) =
            sentin8::auth::client::resolve_workload_identity(registry, headers).await?
        {
            let tls = sentin8::middleware::context::TLSContext::from_headers(headers);
            return Ok(AuthContext::from_workload(workload, tls.env_id));
        }
    }
    verify_token(config, headers).await
}
