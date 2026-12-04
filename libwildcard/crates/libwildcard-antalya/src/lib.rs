// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
use libwildcard_core::core;
pub mod antalya;
pub use antalya::*;
