// SPDX-License-Identifier: GPL-2.0-only
//! Probabilistic intent graphs: DAG nodes, operation templates, edge probabilities and compact serialization.
#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
