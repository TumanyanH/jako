// SPDX-License-Identifier: GPL-2.0-only
//! Runtime behavior learner: trace ingest, path templating, episode segmentation, counter and Markov predictors.
#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
