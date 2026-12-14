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
/// planning, and impedance estimation (D11, E-3, B-2, E3-1, E3-2, E3-3).
///
/// Safety-first priority order (D11 must never silently fail open):
/// 1. Explicit tweeter signals ALWAYS win (safety OR, E3-2): `role == Tweeter`, explicit tweeter
///    tokens (`tweet`/`twt`/`treble`) even if `role` was mis-typed, or datasheet `fs_hz > 400 Hz`
///    (when not explicitly marked `Midrange`).
/// 2. Explicit non-tweeter `role` (`woofer`/`midrange`/`fullrange`) returns `false` ONLY when not
///    contradicted by (1) AND not leaving a multi-way project with zero tweeter-protected ways on
///    its high-frequency side (E3-2).
/// 3. Name keywords (`is_non_tweeter_name` -> false, `is_tweeter_name` -> true).
/// 4. Single-way speakers without tweeter role/keyword -> false.
/// 5. Crossover topology (`between: [low, high]`): only infer `false` for an unclassified way if
///    it is strictly on the low side, comes first in `speaker.ways`, all other ways are explicitly
///    classified, AND at least one partner way above it is positively classified as a tweeter
///    (prevents `[compression, woofer]` fail-open bypass, E3-1).
/// 6. Ambiguous multi-way way with no explicit role or keyword -> fail-safe `true`.
pub fn is_tweeter_way(project: &schema::XoProject, way: &str) -> bool {
    let drv = project.drivers.get(way);
    let role = drv.and_then(|d| d.role);
    let lower = way.to_ascii_lowercase();

    // 1. Positive safety OR signals (E3-2): an explicit tweeter token or tweeter fs never gets
    //    silently turned off by a mis-typed `role: fullrange`/`woofer`.
    if role == Some(schema::WayRole::Tweeter) || has_explicit_tweeter_token(&lower) {
        return true;
    }
    let has_tweeter_fs = drv
        .and_then(|d| d.datasheet.as_ref())
        .and_then(|ds| ds.fs_hz)
        .is_some_and(|fs| fs > 400.0);
    if has_tweeter_fs && role != Some(schema::WayRole::Midrange) {
        return true;
    }

    // 2. Explicit non-tweeter role: still fail safe on the high-side way if a multi-way project
    //    has zero positively-classified tweeter ways (e.g. both ways marked `role: woofer`, E3-2).
    if role.is_some() {
        if project.speaker.ways.len() >= 2 && !project_has_positive_tweeter(project) {
            let is_low_side = project.crossovers.iter().any(|c| c.between[0] == way);
            let is_high_side = project.crossovers.iter().any(|c| c.between[1] == way);
            let is_last_way = project.speaker.ways.last().map(String::as_str) == Some(way);
            if (is_high_side && !is_low_side) || (project.crossovers.is_empty() && is_last_way) {
                return true;
            }
        }
        return false;
    }

    // 3. Name-based classification when role is absent.
    if is_non_tweeter_name(&lower) {
        return false;
    }
    if is_tweeter_name(&lower) {
        return true;
    }

    // 4. Single-way without tweeter signals.
    if project.speaker.ways.len() <= 1 {
        return false;
    }

    // 5. Crossover topology (E3-1): only infer non-tweeter when a positively classified tweeter
    //    sits on the high side above this way.
    if !project.crossovers.is_empty() {
        let is_low_side = project.crossovers.iter().any(|c| c.between[0] == way);
        let is_high_side = project.crossovers.iter().any(|c| c.between[1] == way);
        if is_high_side && !is_low_side {
            return true;
        }
        let is_first_way = project.speaker.ways.first().map(String::as_str) == Some(way);
        let others_classified = project
            .speaker
            .ways
            .iter()
            .filter(|w| w.as_str() != way)
            .all(|w| is_way_explicitly_classified(project, w));
        let has_positive_tweeter_above = project
            .crossovers
            .iter()
            .filter(|c| c.between[0] == way)
            .any(|c| is_positive_tweeter_way(project, &c.between[1]))
            || project
                .speaker
                .ways
                .iter()
                .filter(|w| w.as_str() != way)
                .any(|w| is_positive_tweeter_way(project, w));
        if is_low_side
            && !is_high_side
            && is_first_way
            && others_classified
            && has_positive_tweeter_above
        {
            return false;
        }
    }

    // 6. Fail safe for multi-way speakers when the way's role cannot be ruled out as non-tweeter.
    true
}

/// Returns true if `way` (or the driver wired into `way` inside `state`) is a tweeter (E3-3).
/// Prevents bypassing D11 by mapping a tweeter driver into a way named `"woofer"`.
pub fn is_tweeter_way_in_state(
    project: &schema::XoProject,
    state: Option<&schema::XoState>,
    way: &str,
) -> bool {
    if is_tweeter_way(project, way) {
        return true;
    }
    if let Some(st) = state
        && let Some(ws) = st.ways.get(way)
        && ws.driver != way
        && is_tweeter_way(project, &ws.driver)
    {
        return true;
    }
    false
}

/// Returns true ONLY if `way` is positively classified as a tweeter by explicit role, name
/// keyword, or tweeter-range datasheet `fs_hz > 400 Hz` (not via ambiguous fail-safe fallback).
pub fn is_positive_tweeter_way(project: &schema::XoProject, way: &str) -> bool {
    let drv = project.drivers.get(way);
    let role = drv.and_then(|d| d.role);
    let lower = way.to_ascii_lowercase();
    if role == Some(schema::WayRole::Tweeter) || has_explicit_tweeter_token(&lower) {
        return true;
    }
    let has_tweeter_fs = drv
        .and_then(|d| d.datasheet.as_ref())
        .and_then(|ds| ds.fs_hz)
        .is_some_and(|fs| fs > 400.0);
    if has_tweeter_fs && role != Some(schema::WayRole::Midrange) {
        return true;
    }
    role.is_none() && is_tweeter_name(&lower)
}

/// Returns true if at least one way in `project.speaker.ways` is positively classified as a tweeter.
pub fn project_has_positive_tweeter(project: &schema::XoProject) -> bool {
    project
        .speaker
        .ways
        .iter()
        .any(|w| is_positive_tweeter_way(project, w))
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

pub fn has_explicit_tweeter_token(lower: &str) -> bool {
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
