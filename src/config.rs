// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Lending configuration.
//!
//! URLs only - no tokens. Every money movement is a call to the ledger's
//! PUBLIC posting API, and events leave through the local outbox → shell
//! relay (lending DESIGN.md §5). The only outbound identities are the
//! service's own and the cycle worker's certificate-presenting clients
//! (CERTFREE-4V - single identity plane, principles §4.1): a failed
//! certificate mint fails the call closed; there is no static-token
//! fallback.

use std::env;

use sentin8::auth::client::{Client as AuthClient, ClientOptions};

/// Lending configuration.
///
/// The shell-owned env fields (`port`, `database_url`, the platform
/// endpoints, the consume families) document the environment contract and
/// are read by the SHELL and its spawn logic (captain injects the port;
/// the pool and consumers take their values there) - the request handlers
/// never touch them, so the bin target's dead-code analysis flags them.
/// They stay: the struct is the env surface, and removing a field would
/// silently drop its documented variable.
#[allow(dead_code)]
#[derive(Clone)]
pub struct LendingConfig {
    pub port: u16,
    pub database_url: String,
    pub sentin8_auth_issuer: String,
    pub sentin8_auth_jwks_url: String,
    /// Ledger service base URL - the only place balances move.
    ///
    /// The PLATFORM-plane host (`bank8-ledger.ops.sys.{domain}`). It is the
    /// ledger's SYSTEM-environment address, so a caller must not send a
    /// tenant's read or write here: the TLS context middleware resolves the
    /// host to the system env and overrides `x-sentin8-env-id` with it. Every
    /// tenant-facing call goes through `ledger_base_url` (the env FQDN from
    /// `bank8::peer`); this field is the fallback when `SENTIN8_LEDGER_URL`
    /// is set explicitly (the test/override lane).
    pub sentin8_ledger_url: String,
    /// True when `SENTIN8_LEDGER_URL` was set explicitly - an operator's
    /// override (a test double, a staging host) wins over the tenant FQDN.
    pub sentin8_ledger_url_overridden: bool,
    /// Sentin8:Bus base URL - used by the env-init consumer that seeds the
    /// standard loan products when the service is enabled for a new env.
    pub sentin8_bus_url: String,
    /// Flow base URL - origination/disbursement/restructure workflows.
    pub sentin8_flow_url: String,
    /// Sentin8:Post base URL - the band-change customer notice (BRD-13) lands
    /// in the same inbox the app reads. Derived from the deployment domain.
    pub sentin8_post_url: String,
    /// Bus stream families the cycle worker consumes.
    pub consume_families: Vec<String>,
    /// Default currency scale for schedule rounding (2 for most currencies).
    pub currency_scale: u32,
    /// Default denomination when a request omits one.
    pub default_denomination: String,
    /// Certificate-presenting transport to the ledger's posting API
    /// (CERTFREE-4V: the TLS handshake IS the identity - no token is ever
    /// carried, cached, or forwarded). `None` means the client could not be
    /// built at boot, so the money path fails closed with a 503 rather than
    /// degrading to a less-authenticated channel.
    pub ledger_http: Option<reqwest::Client>,
    /// Shared Auth client - constructed once so discovery and JWKS caches
    /// are reused across every request.
    pub sentin8_auth_client: AuthClient,
}

impl LendingConfig {
    pub fn from_env() -> Self {
        let cfg = sentin8::config::Sentin8Config::from_env();
        Self {
            port: env::var("BANK8_LENDING_PORT")
                .expect("BANK8_LENDING_PORT must be set by captain")
                .parse()
                .expect("BANK8_LENDING_PORT must be a valid u16"),
            database_url: env::var("BANK8_LENDING_DATABASE_URL").unwrap_or_else(|_| {
                env::var("DATABASE_URL").unwrap_or_else(|_| {
                    sentin8::config::Sentin8Config::default_database_url().to_string()
                })
            }),
            sentin8_auth_issuer: env::var("SENTIN8_AUTH_ISSUER")
                .unwrap_or_else(|_| cfg.sentin8_auth_issuer()),
            sentin8_auth_jwks_url: env::var("SENTIN8_AUTH_JWKS_URL")
                .unwrap_or_else(|_| cfg.sentin8_auth_jwks_url()),
            // The ledger's platform-plane host: the SYSTEM-environment
            // address, and a fallback only. A tenant read or write must not
            // use it (the TLS layer resolves `*.ops.sys.*` to the system env
            // and overrides the caller's env marker), so every tenant-facing
            // call composes the env FQDN through `ledger_base_url`. A bare
            // `https://bank8-ledger` is not resolvable and would read like the
            // ledger being down, so the fallback keeps the fully-qualified
            // host rather than the bare leaf.
            sentin8_ledger_url: env::var("SENTIN8_LEDGER_URL")
                .unwrap_or_else(|_| format!("https://{}", cfg.platform_domain("bank8:ledger"))),
            sentin8_ledger_url_overridden: env::var("SENTIN8_LEDGER_URL").is_ok(),
            // Sentin8:Bus - the env-init consumer's transport. Without it the
            // declared `seed_loan_products` hook has nothing to subscribe on.
            sentin8_bus_url: env::var("SENTIN8_BUS_URL").unwrap_or_else(|_| cfg.sentin8_bus_url()),
            sentin8_flow_url: env::var("SENTIN8_FLOW_URL")
                .unwrap_or_else(|_| "https://sentin8-flow".into()),
            sentin8_post_url: env::var("SENTIN8_POST_URL")
                .unwrap_or_else(|_| cfg.sentin8_post_url()),
            consume_families: env::var("BANK8_LENDING_CONSUME_FAMILIES")
                .map(|s| {
                    s.split(',')
                        .map(|f| f.trim().to_string())
                        .filter(|f| !f.is_empty())
                        .collect()
                })
                .unwrap_or_else(|_| vec!["lending".into()]),
            currency_scale: env::var("BANK8_LENDING_CURRENCY_SCALE")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(2),
            default_denomination: env::var("BANK8_LENDING_DEFAULT_DENOMINATION")
                .unwrap_or_else(|_| "CAD".into()),
            // Populated by server::build_state once the workload
            // certificate is ensured.
            ledger_http: None,
            sentin8_auth_client: AuthClient::new(ClientOptions {
                base_url: env::var("SENTIN8_AUTH_ISSUER")
                    .unwrap_or_else(|_| cfg.sentin8_auth_issuer()),
                ..Default::default()
            }),
        }
    }
}
