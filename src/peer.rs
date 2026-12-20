// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Tenant-scoped ledger addressing.
//!
//! Every call lending makes to the ledger on a tenant's behalf addresses the
//! ledger on THAT tenant's host: `https://bank8-ledger.{env_slug}.{org_domain}`.
//! The configured base (`SENTIN8_LEDGER_URL`, else the ledger's platform-plane
//! host) is a SYSTEM-environment address: the TLS context middleware resolves
//! `{label}.ops.sys.{domain}` statically to the system env and re-injects
//! `x-sentin8-env-id` from the Host, so the caller's tenant marker is stripped
//! and the ledger answers from the system env - which is how a credit line
//! refused with `503 the ledger must have exactly one active line-of-credit
//! account`: the internal-accounts read found none there.
//!
//! The env FQDN comes from the environment identity, read through Sys's
//! tenant-snapshot API with this service's own `bank8:lending-sys` workload
//! (the same sanctioned read `tenant_snapshot::env_org_id` already uses) and
//! composed by `bank8::peer`. The system environment composes to the same
//! platform host, so a system-env caller is unaffected. An unreadable identity
//! fails closed: lending refuses rather than addressing the wrong env.
//!
//! An explicit `SENTIN8_LEDGER_URL` override (a test double, a staging host)
//! wins over the derivation - an operator set it deliberately.

use uuid::Uuid;

use crate::config::LendingConfig;

/// The workload that reads the tenant snapshot on lending's behalf.
const SYS_WORKLOAD: &str = "bank8:lending-sys";

/// The override lane: an explicit `SENTIN8_LEDGER_URL` (a test double, a
/// staging host) wins over the tenant derivation. Pure so the rule is
/// testable without a live Sys.
pub fn override_or_none(configured: &str, overridden: bool) -> Option<String> {
    if overridden {
        Some(configured.trim_end_matches('/').to_string())
    } else {
        None
    }
}

/// The ledger's base URL for `env_id`, trailing slash stripped.
///
/// `Ok(base)` is the tenant-scoped ledger host (`https://bank8-ledger.{env}.{org}`
/// or a system-env caller's platform host, both from `bank8::peer`). An
/// explicit `SENTIN8_LEDGER_URL` override wins. `Err` is a refusal: the env
/// identity could not be read, and falling back to the platform host would
/// silently address the system environment.
pub async fn ledger_base_url(
    config: &LendingConfig,
    env_id: Uuid,
) -> Result<String, (axum::http::StatusCode, String)> {
    if let Some(base) = override_or_none(
        &config.sentin8_ledger_url,
        config.sentin8_ledger_url_overridden,
    ) {
        return Ok(base);
    }
    match bank8::peer::env_peer_base("bank8:ledger", env_id, SYS_WORKLOAD).await {
        Some(base) => Ok(base.trim_end_matches('/').to_string()),
        None => Err((
            axum::http::StatusCode::BAD_GATEWAY,
            format!("the ledger's tenant address for env {env_id} could not be resolved"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_explicit_ledger_url_override_wins() {
        assert_eq!(
            override_or_none("https://ledger.test.invalid/", true).as_deref(),
            Some("https://ledger.test.invalid")
        );
        assert_eq!(override_or_none("https://ledger.test.invalid", false), None);
    }
}
