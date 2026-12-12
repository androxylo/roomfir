// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Crossover development project engine (`roomfir.xo_project/1` and `roomfir.xo_state/1`).

pub mod bands;
pub mod blocks;
pub mod capture;
pub mod compare;
pub mod crossover;
pub mod describe;
pub mod digest;
pub mod impedance_fit;
pub mod ingest;
pub mod null_test;
pub mod ops;
pub mod pair;
pub mod pair_fir;
pub mod plan;
pub mod problems;
pub mod provenance;
pub mod repo;
pub mod report;
pub mod schema;
pub mod session;
pub mod simulate;
pub mod store;
pub mod timing_fit;
pub mod units;
pub mod validate;

/// Hardcoded minimum sweep start frequency in Hz for any tweeter-only measurement
/// (`driver_naked`, `naked_probe`, `driver_solo`). Not configurable and never overridable (D11).
pub const TWEETER_MIN_SWEEP_HZ: f64 = 800.0;

/// Current YAML schema identifier for `project.yaml`.
pub const XO_PROJECT_SCHEMA: &str = "roomfir.xo_project/1";

/// Current YAML schema identifier for `states/Sxxxx.yaml`.
pub const XO_STATE_SCHEMA: &str = "roomfir.xo_state/1";
