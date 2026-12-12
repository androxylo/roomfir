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
/// (and any sweep driving an unprotected tweeter). Not configurable and never overridable (D11).
pub const TWEETER_MIN_SWEEP_HZ: f64 = 800.0;

/// Current YAML schema identifier for `project.yaml`.
pub const XO_PROJECT_SCHEMA: &str = "roomfir.xo_project/1";

/// Current YAML schema identifier for `states/Sxxxx.yaml`.
pub const XO_STATE_SCHEMA: &str = "roomfir.xo_state/1";

/// Single authoritative tweeter-way classifier shared by capture, ingest, digest, validation,
/// planning, and impedance estimation (D11, E-3, B-2).
///
/// Priority order (fail-safe for multi-way projects with ambiguous way names):
/// 1. Explicit `drivers.<way>.role` (`tweeter` -> true; `woofer`/`midrange`/`fullrange` -> false).
/// 2. Explicit way-name keywords (`tweet`/`ribbon`/`amt`/`dome`/`horn`/`super`/`tw`/`hf`/`ht` ->
///    true; `woof`/`bass`/`sub`/`mid`/`fullrange`/`wf`/`lf`/`mf`/`fr` -> false).
/// 3. Single-way speakers without tweeter role/keyword -> false.
/// 4. Crossover topology (`between: [low, high]`): if `way` is a low-side way -> false; if `way`
///    is solely a high-side way -> true.
/// 5. Ambiguous multi-way way with no explicit role, keyword, or low-side crossover -> fail-safe
///    `true` so D11 protection is never silently bypassed.
pub fn is_tweeter_way(project: &schema::XoProject, way: &str) -> bool {
    if let Some(role) = project.drivers.get(way).and_then(|d| d.role) {
        return role == schema::WayRole::Tweeter;
    }

    let lower = way.to_ascii_lowercase();
    if is_tweeter_name(&lower) {
        return true;
    }
    if is_non_tweeter_name(&lower) {
        return false;
    }

    if project.speaker.ways.len() <= 1 {
        return false;
    }

    if !project.crossovers.is_empty() {
        let is_low_side = project.crossovers.iter().any(|c| c.between[0] == way);
        if is_low_side {
            return false;
        }
        let is_high_side = project.crossovers.iter().any(|c| c.between[1] == way);
        if is_high_side {
            return true;
        }
    }

    // Fail safe for multi-way speakers when the way's role cannot be ruled out as non-tweeter.
    true
}

/// Name-only fallback when no `XoProject` is available (e.g., standalone state validation).
pub fn is_tweeter_name(lower: &str) -> bool {
    lower.contains("tweet")
        || lower.contains("ribbon")
        || lower.contains("amt")
        || lower.contains("dome")
        || lower.contains("horn")
        || lower.contains("super")
        || matches!(lower, "tw" | "hf" | "ht")
}

fn is_non_tweeter_name(lower: &str) -> bool {
    lower.contains("woof")
        || lower.contains("bass")
        || lower.contains("sub")
        || lower.contains("mid")
        || lower.contains("fullrange")
        || matches!(lower, "wf" | "lf" | "mf" | "fr")
}
