// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
// SPDX-License-Identifier: Apache-2.0

//! Sentin8 Lending - library re-exports for integration tests.

pub mod admin_ui;
pub mod auth;
pub mod borrowing_base;
pub mod config;
pub mod domain;
pub mod errors;
pub mod event_consumer;
pub mod handlers;
pub mod notices;
pub mod openapi;
pub mod peer;
pub mod syndication;

// The utoipa dump for registration::print - mirrored from main.rs.
#[cfg_attr(test, allow(dead_code))]
static OPENAPI_DUMP: fn() -> serde_json::Value = || {
    use utoipa::OpenApi as _;
    serde_json::to_value(openapi::LendingOpenApi::openapi()).unwrap_or(serde_json::Value::Null)
};

pub mod policy;
pub mod position_feed;
pub mod registration;
pub mod seed;
pub mod server;
pub mod tenant_snapshot;
