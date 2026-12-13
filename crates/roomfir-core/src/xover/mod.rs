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
/// 2. Explicit way-name keywords: unambiguous low/mid keywords (`woof`/`bass`/`sub`/`mid`/
///    `fullrange`/`wf`/`lf`/`mf`/`fr`/`low`/`lo`) win over generic acoustic descriptors
///    (`dome`/`horn`) unless the name also explicitly says `tweet`/`twt`; tweeter keywords
///    (`tweet`/`twt`/`ribbon`/`amt`/`dome`/`horn`/`super`/`treble`/`high`/`hi`/`top`/`upper`/
///    `planar`/`esl`/`cd`/`tw`/`hf`/`ht` or `hf<digits>`) -> true (E2-3, A2-9).
/// 3. Single-way speakers without tweeter role/keyword -> false.
/// 4. Crossover topology (`between: [low, high]`): only infer `false` for an unclassified way if
///    it is strictly on the low side, comes first in `speaker.ways`, AND every other way in the
///    project is explicitly classified (so neutral tweeter-first projects like `[a, b]` fail safe
///    as `true`, E2-3).
/// 5. Ambiguous multi-way way with no explicit role or keyword -> fail-safe `true` so D11
///    protection is never silently bypassed.
pub fn is_tweeter_way(project: &schema::XoProject, way: &str) -> bool {
    if let Some(role) = project.drivers.get(way).and_then(|d| d.role) {
        return role == schema::WayRole::Tweeter;
    }

    let lower = way.to_ascii_lowercase();
    if has_explicit_tweeter_token(&lower) {
        return true;
    }
    if is_non_tweeter_name(&lower) {
        return false;
    }
    if is_tweeter_name(&lower) {
        return true;
    }

    if project.speaker.ways.len() <= 1 {
        return false;
    }

    if !project.crossovers.is_empty() {
        let is_low_side = project.crossovers.iter().any(|c| c.between[0] == way);
        let is_high_side = project.crossovers.iter().any(|c| c.between[1] == way);
        if is_high_side && !is_low_side {
            return true;
        }
        // Only infer non-tweeter from crossover position when `way` is strictly the lowest way
        // AND the partner way(s) have an explicit role or keyword (prevents neutral tweeter-first
        // reverse-order bypasses, E2-3).
        let is_first_way = project.speaker.ways.first().map(String::as_str) == Some(way);
        let others_classified = project
            .speaker
            .ways
            .iter()
            .filter(|w| w.as_str() != way)
            .all(|w| is_way_explicitly_classified(project, w));
        if is_low_side && !is_high_side && is_first_way && others_classified {
            return false;
        }
    }

    // Fail safe for multi-way speakers when the way's role cannot be ruled out as non-tweeter.
    true
}

/// Returns true if `way` has an explicit `drivers.<way>.role` or a recognized tweeter/non-tweeter
/// name keyword (used to detect ambiguous multi-way projects, E2-3).
pub fn is_way_explicitly_classified(project: &schema::XoProject, way: &str) -> bool {
    if project.drivers.get(way).and_then(|d| d.role).is_some() {
        return true;
    }
    let lower = way.to_ascii_lowercase();
    has_explicit_tweeter_token(&lower) || is_non_tweeter_name(&lower) || is_tweeter_name(&lower)
}

fn has_explicit_tweeter_token(lower: &str) -> bool {
    lower.contains("tweet") || lower.contains("twt") || lower.contains("treble")
}

/// Name-only fallback when no `XoProject` is available (e.g., standalone state validation).
pub fn is_tweeter_name(lower: &str) -> bool {
    if has_explicit_tweeter_token(lower) {
        return true;
    }
    if is_non_tweeter_name(lower) {
        return false;
    }
    lower.contains("ribbon")
        || lower.contains("amt")
        || lower.contains("dome")
        || lower.contains("horn")
        || lower.contains("super")
        || lower.contains("planar")
        || matches!(
            lower,
            "tw" | "hf" | "ht" | "hi" | "high" | "top" | "upper" | "cd" | "esl"
        )
        || (lower.starts_with("hf")
            && lower.len() > 2
            && lower[2..].chars().all(|c| c.is_ascii_digit() || c == '_'))
        || (lower.starts_with("tw")
            && lower.len() > 2
            && lower[2..].chars().all(|c| c.is_ascii_digit() || c == '_'))
}

pub fn is_non_tweeter_name(lower: &str) -> bool {
    lower.contains("woof")
        || lower.contains("bass")
        || lower.contains("sub")
        || lower.contains("mid")
        || lower.contains("fullrange")
        || matches!(lower, "wf" | "lf" | "mf" | "fr" | "lo" | "low")
        || (lower.starts_with("lf")
            && lower.len() > 2
            && lower[2..].chars().all(|c| c.is_ascii_digit() || c == '_'))
        || (lower.starts_with("wf")
            && lower.len() > 2
            && lower[2..].chars().all(|c| c.is_ascii_digit() || c == '_'))
}
