// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Outcome B — Problem Ledger, Bounded Small-Move Advisor, and Acoustic Treatment Advisor
//! (Issue #8, Workstream D).
//!
//! All suggestions produced here are explicitly labeled **predicted / unverified** until
//! confirmed by re-measurement (e.g., via `panel_experiment` or a follow-up sweep).

use serde::{Deserialize, Serialize};

use crate::analysis::modes::{DEFAULT_MODAL_FMAX_HZ, ModeKind, modal_pressure_01, predict_modes};
use crate::analysis::reflections::GeometryReflectionMatch;
use crate::analysis::resonance::{FusedRoomResonance, ResonanceCause};
use crate::analysis::sbir::predict_sbir_for_channel;
use crate::config::RoomGeometryConfig;
use crate::io::Channel;

type TrackedMode = ((u32, u32, u32), ModeKind, f64, f64, Option<Channel>);

/// Explicit honesty disclaimer attached to every [`RoomAdvice`] block.
pub const ADVICE_PREDICTED_DISCLAIMER: &str = "All position-move and acoustic-treatment effects below are physics-based predictions \
     (unverified) from approximate room geometry. Confirm improvements with a follow-up sweep.";

/// One ranked acoustic problem distilled from measured resonances, SBIR nulls, and early reflections.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcousticProblem {
    pub channel: String,
    pub freq_hz: f64,
    pub band_hz: (f64, f64),
    pub severity_01: f64,
    pub cause: ResonanceCause,
    pub evidence: String,
    pub affected_positions: Vec<String>,
    /// `true` when corroborated by measured IR/FR/ETC data; `false` for pure geometry predictions (P6).
    #[serde(default)]
    pub measured: bool,
}

/// Which physical object a bounded move suggestion applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MovablePoint {
    SpeakerL,
    SpeakerR,
    Listener,
}

impl MovablePoint {
    pub fn label(self) -> &'static str {
        match self {
            Self::SpeakerL => "Left Speaker",
            Self::SpeakerR => "Right Speaker",
            Self::Listener => "Listening Position",
        }
    }
}

/// Hard displacement bounds enforcing the user's "slight moves only" constraint (Workstream D2).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MoveBoundsConfig {
    /// Maximum Euclidean speaker displacement in meters (default `0.25 m` = 25 cm).
    pub max_speaker_move_m: f64,
    /// Maximum Euclidean listener displacement in meters (default `0.30 m` = 30 cm).
    pub max_listener_move_m: f64,
    /// Minimum physical clearance from any room wall / floor / ceiling (default `0.15 m`).
    pub wall_clearance_m: f64,
}

impl Default for MoveBoundsConfig {
    fn default() -> Self {
        Self {
            max_speaker_move_m: 0.25,
            max_listener_move_m: 0.30,
            wall_clearance_m: 0.15,
        }
    }
}

/// Predicted before/after effect of a bounded move on one specific acoustic problem.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PredictedProblemDelta {
    pub problem_label: String,
    pub freq_hz: f64,
    pub before_score: f64,
    pub after_score: f64,
    /// Estimated acoustic improvement in dB (positive = flatter / less modal excitation).
    pub predicted_delta_db: f64,
}

/// A hard-bounded, simulation-ranked "slight move" recommendation (always `verified = false`
/// until confirmed by live re-measurement).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MoveSuggestion {
    pub which: MovablePoint,
    pub current_m: [f64; 3],
    pub suggested_m: [f64; 3],
    pub delta_m: [f64; 3],
    pub displacement_m: f64,
    pub predicted_effect: Vec<PredictedProblemDelta>,
    pub confidence_01: f64,
    /// Always `false` for predicted advice; set `true` only after live re-measurement.
    pub verified: bool,
    pub rationale: String,
}

/// Physical category of recommended passive acoustic treatment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TreatmentKind {
    BroadbandAbsorber,
    BassTrap,
    Diffusor,
}

impl TreatmentKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::BroadbandAbsorber => "Broadband Absorber",
            Self::BassTrap => "Bass Trap",
            Self::Diffusor => "Diffusor",
        }
    }
}

/// One cause-attributed physical acoustic treatment recommendation with 3D placement coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TreatmentSuggestion {
    pub problem: String,
    pub freq_hz: f64,
    pub kind: TreatmentKind,
    pub surface: String,
    pub location_m: [f64; 3],
    pub location_description: String,
    /// Predicted improvement in dB (positive = reflection attenuation or modal decay reduction).
    pub expected_improvement_db: f64,
    pub confidence_01: f64,
    /// Always `false` until verified by re-measurement (Workstream E panel loop confirms it).
    pub verified: bool,
    pub rationale: String,
}

/// Complete Outcome-B advisory output embedded in reports and `ap.room_profile/2` manifests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomAdvice {
    pub problems: Vec<AcousticProblem>,
    pub move_suggestions: Vec<MoveSuggestion>,
    pub treatment_suggestions: Vec<TreatmentSuggestion>,
    pub disclaimer: String,
}

/// Compute the exact 3D image-source mirror reflection point on a named shoebox boundary surface
/// (`left_wall`, `right_wall`, `front_wall`, `back_wall`, `floor`, `ceiling`).
pub fn compute_mirror_reflection_point(
    dims_m: [f64; 3],
    speaker_m: [f64; 3],
    listener_m: [f64; 3],
    surface: &str,
) -> Option<([f64; 3], String)> {
    let [lx, ly, lz] = dims_m;
    let (axis, wall_coord, mirrored_src) = match surface {
        "left_wall" => (0usize, 0.0, [-speaker_m[0], speaker_m[1], speaker_m[2]]),
        "right_wall" => (0, lx, [2.0 * lx - speaker_m[0], speaker_m[1], speaker_m[2]]),
        "front_wall" => (1, 0.0, [speaker_m[0], -speaker_m[1], speaker_m[2]]),
        "back_wall" => (1, ly, [speaker_m[0], 2.0 * ly - speaker_m[1], speaker_m[2]]),
        "floor" => (2, 0.0, [speaker_m[0], speaker_m[1], -speaker_m[2]]),
        "ceiling" => (2, lz, [speaker_m[0], speaker_m[1], 2.0 * lz - speaker_m[2]]),
        _ => return None,
    };

    let denom = listener_m[axis] - mirrored_src[axis];
    if denom.abs() < 1e-9 {
        return None;
    }
    let t = ((wall_coord - mirrored_src[axis]) / denom).clamp(0.0, 1.0);
    let mut hit = [
        mirrored_src[0] + t * (listener_m[0] - mirrored_src[0]),
        mirrored_src[1] + t * (listener_m[1] - mirrored_src[1]),
        mirrored_src[2] + t * (listener_m[2] - mirrored_src[2]),
    ];
    hit[axis] = wall_coord;
    for i in 0..3 {
        hit[i] = hit[i].clamp(0.0, dims_m[i]);
    }

    let desc = match surface {
        "left_wall" => format!(
            "Left wall first-reflection mirror point: {:.2} m from front wall, {:.2} m height",
            hit[1], hit[2]
        ),
        "right_wall" => format!(
            "Right wall first-reflection mirror point: {:.2} m from front wall, {:.2} m height",
            hit[1], hit[2]
        ),
        "front_wall" => format!(
            "Front wall behind speakers: {:.2} m from left wall, {:.2} m height",
            hit[0], hit[2]
        ),
        "back_wall" => format!(
            "Rear wall behind listener: {:.2} m from left wall, {:.2} m height",
            hit[0], hit[2]
        ),
        "ceiling" => format!(
            "Ceiling cloud first-reflection point: {:.2} m from left wall, {:.2} m from front wall",
            hit[0], hit[1]
        ),
        "floor" => format!(
            "Floor reflection point (thick rug): {:.2} m from left wall, {:.2} m from front wall",
            hit[0], hit[1]
        ),
        _ => format!(
            "{surface} at [{:.2}, {:.2}, {:.2}] m",
            hit[0], hit[1], hit[2]
        ),
    };

    Some((hit, desc))
}

/// Build the ranked [`RoomAdvice`] (problem ledger + bounded slight-move suggestions +
/// cause-attributed acoustic treatment placement) from room geometry and measured resonances/ETC.
pub fn build_room_advice(
    geom: &RoomGeometryConfig,
    left_resonances: &[FusedRoomResonance],
    right_resonances: &[FusedRoomResonance],
    left_etc_matches: &[GeometryReflectionMatch],
    right_etc_matches: &[GeometryReflectionMatch],
    affected_positions: &[String],
    bounds: &MoveBoundsConfig,
) -> Result<RoomAdvice, String> {
    geom.validate()?;

    let positions_list = if affected_positions.is_empty() {
        vec!["listening_position".to_string()]
    } else {
        affected_positions.to_vec()
    };

    // 1. Problem Ledger (D1)
    let mut problems: Vec<AcousticProblem> = Vec::new();
    for (ch_label, res_list) in [("Left", left_resonances), ("Right", right_resonances)] {
        for r in res_list {
            if r.prominence_db < 2.5 && r.decay_excess_db < 3.5 && !r.is_true_room_mode {
                continue;
            }
            let sev = ((r.prominence_db / 12.0) * 0.55 + (r.decay_excess_db / 12.0) * 0.45)
                .max(r.confidence_01 * 0.75)
                .clamp(0.0, 1.0);
            let bw_half = (r.freq_hz / (2.0 * r.q_factor.max(1.5))).max(3.0);
            let evidence = format!(
                "measured +{:.1} dB peak, CSD decay +{:.1} dB, methods=[{}]",
                r.prominence_db,
                r.decay_excess_db,
                r.methods.join(", ")
            );
            problems.push(AcousticProblem {
                channel: ch_label.to_string(),
                freq_hz: r.freq_hz,
                band_hz: ((r.freq_hz - bw_half).max(15.0), r.freq_hz + bw_half),
                severity_01: sev,
                cause: r.cause.clone(),
                evidence,
                affected_positions: positions_list.clone(),
                measured: true,
            });
        }
    }

    // Add prominent SBIR predictions as low-frequency problems when close to a wall (ROOM-1: include
    // near-wall boundaries up to 450 Hz so e.g. a 0.30 m front wall at ~286 Hz is not dropped).
    for (ch, ch_label) in [(Channel::Left, "Left"), (Channel::Right, "Right")] {
        for s in predict_sbir_for_channel(geom, ch, 500.0).unwrap_or_default() {
            if s.severity_01 >= 0.45 && s.first_null_hz <= 450.0 {
                let already = problems
                    .iter()
                    .any(|p| p.channel == ch_label && (p.freq_hz - s.first_null_hz).abs() < 12.0);
                if !already {
                    problems.push(AcousticProblem {
                        channel: ch_label.to_string(),
                        freq_hz: s.first_null_hz,
                        band_hz: (s.first_null_hz * 0.88, s.first_null_hz * 1.12),
                        severity_01: s.severity_01 * 0.80,
                        cause: ResonanceCause::Sbir {
                            surface: s.surface.clone(),
                            distance_m: s.distance_m,
                            predicted_hz: s.first_null_hz,
                        },
                        evidence: format!(
                            "predicted quarter-wave SBIR null from {} (d = {:.2} m -> c/4d = {:.1} Hz)",
                            s.surface, s.distance_m, s.first_null_hz
                        ),
                        affected_positions: positions_list.clone(),
                        measured: false,
                    });
                }
            }
        }
    }

    // Add strong matched early reflections to the ledger.
    for (ch_label, matches) in [("Left", left_etc_matches), ("Right", right_etc_matches)] {
        for gm in matches {
            let lvl = gm.measured_level_db.unwrap_or(gm.predicted_level_db);
            let d_ms = gm.measured_delay_ms.unwrap_or(gm.predicted_delay_ms);
            if lvl >= -18.0 && (1.0..=22.0).contains(&d_ms) {
                let sev = ((lvl + 22.0) / 14.0).clamp(0.25, 0.95);
                let comb_hz = (500.0 / d_ms).clamp(80.0, 2_000.0);
                let is_measured = gm.measured_delay_ms.is_some();
                problems.push(AcousticProblem {
                    channel: ch_label.to_string(),
                    freq_hz: comb_hz,
                    band_hz: (comb_hz, (comb_hz * 8.0).min(10_000.0)),
                    severity_01: sev,
                    cause: ResonanceCause::Reflection {
                        surface: gm.surface.clone(),
                        delay_ms: d_ms,
                    },
                    evidence: format!(
                        "{} early reflection at {:.2} ms ({:.1} dB rel direct; {})",
                        gm.surface,
                        d_ms,
                        lvl,
                        if is_measured {
                            "measured ETC match"
                        } else {
                            "image-source prediction"
                        }
                    ),
                    affected_positions: positions_list.clone(),
                    measured: is_measured,
                });
            }
        }
    }

    problems.sort_by(|a, b| {
        b.severity_01
            .total_cmp(&a.severity_01)
            .then_with(|| a.freq_hz.total_cmp(&b.freq_hz))
    });

    // 2. Bounded Small-Move Advisor (D2)
    let move_suggestions = search_bounded_moves(geom, &problems, bounds)?;

    // 3. Treatment Advisor (D3)
    let treatment_suggestions = build_treatment_suggestions(
        geom,
        left_resonances,
        right_resonances,
        left_etc_matches,
        right_etc_matches,
    );

    Ok(RoomAdvice {
        problems,
        move_suggestions,
        treatment_suggestions,
        disclaimer: ADVICE_PREDICTED_DISCLAIMER.to_string(),
    })
}

fn search_bounded_moves(
    geom: &RoomGeometryConfig,
    problems: &[AcousticProblem],
    bounds: &MoveBoundsConfig,
) -> Result<Vec<MoveSuggestion>, String> {
    let base_modes = predict_modes(geom, DEFAULT_MODAL_FMAX_HZ)?;
    // Collect active modal orders to optimize (from attributed problems, or top axial modes).
    let mut tracked_modes: Vec<TrackedMode> = Vec::new();
    for p in problems {
        if let ResonanceCause::Modal {
            order,
            mode_kind,
            predicted_hz,
        } = p.cause
        {
            let ch = match p.channel.as_str() {
                "Left" => Some(Channel::Left),
                "Right" => Some(Channel::Right),
                _ => None,
            };
            if !tracked_modes.iter().any(|t| t.0 == order && t.4 == ch) {
                tracked_modes.push((order, mode_kind, predicted_hz, p.severity_01, ch));
            }
        }
    }
    if tracked_modes.is_empty() {
        for m in base_modes
            .iter()
            .filter(|m| m.kind == ModeKind::Axial)
            .take(6)
        {
            tracked_modes.push((m.order, m.kind, m.freq_hz, 0.75, None));
        }
    }

    let mut suggestions = Vec::new();
    for which in [
        MovablePoint::Listener,
        MovablePoint::SpeakerL,
        MovablePoint::SpeakerR,
    ] {
        let max_r = match which {
            MovablePoint::Listener => bounds.max_listener_move_m,
            MovablePoint::SpeakerL | MovablePoint::SpeakerR => bounds.max_speaker_move_m,
        }
        .max(0.0);
        if max_r < 0.02 {
            continue;
        }
        let origin = match which {
            MovablePoint::SpeakerL => geom.speaker_l_m,
            MovablePoint::SpeakerR => geom.speaker_r_m,
            MovablePoint::Listener => geom.listener_m,
        };

        // Evaluate physical acoustic cost at candidate geometry (lower = smoother modal + SBIR response).
        let eval_cost = |pt: [f64; 3]| -> Option<(f64, Vec<PredictedProblemDelta>)> {
            let mut g = geom.clone();
            match which {
                MovablePoint::SpeakerL => g.speaker_l_m = pt,
                MovablePoint::SpeakerR => g.speaker_r_m = pt,
                MovablePoint::Listener => g.listener_m = pt,
            }
            if g.validate().is_err() {
                return None;
            }
            for i in 0..3 {
                let clr = bounds.wall_clearance_m.min(g.dims_m[i] * 0.2);
                if pt[i] < clr || pt[i] > g.dims_m[i] - clr {
                    return None;
                }
            }

            let mut cost = 0.0_f64;
            let mut deltas = Vec::new();

            // Modal excitation / listener uniformity cost (penalize extreme peaks >0.75 & deep nodes <0.25).
            for &(order, kind, f_hz, weight, ch_opt) in &tracked_modes {
                let w = weight * kind.energy_weight();
                let before_p = match which {
                    MovablePoint::Listener => modal_pressure_01(g.dims_m, order, origin),
                    MovablePoint::SpeakerL => {
                        if ch_opt == Some(Channel::Right) {
                            continue;
                        }
                        modal_pressure_01(g.dims_m, order, origin)
                    }
                    MovablePoint::SpeakerR => {
                        if ch_opt == Some(Channel::Left) {
                            continue;
                        }
                        modal_pressure_01(g.dims_m, order, origin)
                    }
                };
                let after_p = modal_pressure_01(g.dims_m, order, pt);

                // For speakers: lower modal excitation reduces booming of confirmed modes.
                // For listener: ideal modal pressure sits in the smooth middle (~0.55), avoiding both
                // antinode peaks (~1.0) and deep cancellation nodes (~0.0)!
                let mode_penalty = |p: f64| -> f64 {
                    match which {
                        MovablePoint::Listener => {
                            let peak_pen = (p - 0.65).max(0.0) * 1.4;
                            let null_pen = (0.35 - p).max(0.0) * 2.2;
                            peak_pen + null_pen
                        }
                        MovablePoint::SpeakerL | MovablePoint::SpeakerR => p * p,
                    }
                };
                let b_sc = mode_penalty(before_p);
                let a_sc = mode_penalty(after_p);
                cost += w * a_sc;
                if (b_sc - a_sc).abs() > 0.04 {
                    deltas.push(PredictedProblemDelta {
                        problem_label: format!("Mode ({},{},{})", order.0, order.1, order.2),
                        freq_hz: f_hz,
                        before_score: b_sc,
                        after_score: a_sc,
                        predicted_delta_db: (b_sc - a_sc) * 6.0,
                    });
                }
            }

            // SBIR boundary-interference cost for speaker moves (pushing nearest-wall null away from
            // overlapping with another wall's null or a tracked modal band, and reducing nearest-wall severity).
            if matches!(which, MovablePoint::SpeakerL | MovablePoint::SpeakerR) {
                let ch = if which == MovablePoint::SpeakerL {
                    Channel::Left
                } else {
                    Channel::Right
                };
                let sbir_before = predict_sbir_for_channel(geom, ch, 600.0).unwrap_or_default();
                let sbir_after = predict_sbir_for_channel(&g, ch, 600.0).unwrap_or_default();
                const SBIR_MIN_HZ: f64 = 45.0;
                const SBIR_MAX_HZ: f64 = 600.0;
                let sbir_score = |list: &[crate::analysis::sbir::SbirPrediction]| -> f64 {
                    let active: Vec<&crate::analysis::sbir::SbirPrediction> = list
                        .iter()
                        .filter(|s| {
                            s.first_null_hz >= SBIR_MIN_HZ && s.first_null_hz <= SBIR_MAX_HZ
                        })
                        .collect();
                    let base: f64 = active.iter().map(|s| s.severity_01 * s.severity_01).sum();
                    let mut overlap = 0.0;
                    for a in 0..active.len() {
                        if active[a].severity_01 < 0.30 {
                            continue;
                        }
                        for b in (a + 1)..active.len() {
                            if active[b].severity_01 < 0.30 {
                                continue;
                            }
                            let fa = active[a].first_null_hz;
                            let fb = active[b].first_null_hz;
                            let rel = (fa - fb).abs() / fa.max(fb).max(1.0);
                            if rel < 0.18 {
                                overlap += ((0.18 - rel) / 0.18)
                                    * 0.60
                                    * active[a].severity_01
                                    * active[b].severity_01;
                            }
                        }
                    }
                    base + overlap
                };
                let sb_b = sbir_score(&sbir_before);
                let sb_a = sbir_score(&sbir_after);
                cost += 0.85 * sb_a;
                if (sb_b - sb_a).abs() > 0.05 {
                    let mut best_label: Option<(&str, f64, f64)> = None;
                    let surfaces = [
                        "left_wall",
                        "right_wall",
                        "front_wall",
                        "back_wall",
                        "floor",
                        "ceiling",
                    ];
                    for surf in surfaces {
                        let b_opt = sbir_before
                            .iter()
                            .find(|s| s.surface == surf && s.first_null_hz >= SBIR_MIN_HZ);
                        let a_opt = sbir_after
                            .iter()
                            .find(|s| s.surface == surf && s.first_null_hz >= SBIR_MIN_HZ);
                        if b_opt.is_none() && a_opt.is_none() {
                            continue;
                        }
                        let b_sq = b_opt.map(|s| s.severity_01 * s.severity_01).unwrap_or(0.0);
                        let a_sq = a_opt.map(|s| s.severity_01 * s.severity_01).unwrap_or(0.0);
                        let diff = (b_sq - a_sq).abs();
                        let freq = a_opt
                            .or(b_opt)
                            .map(|s| s.first_null_hz)
                            .unwrap_or(SBIR_MIN_HZ);
                        if best_label.is_none_or(|(_, _, d)| diff > d) {
                            best_label = Some((surf, freq, diff));
                        }
                    }
                    if let Some((best_surface, best_freq_hz, _)) = best_label {
                        deltas.push(PredictedProblemDelta {
                            problem_label: format!("SBIR ({best_surface})"),
                            freq_hz: best_freq_hz,
                            before_score: sb_b,
                            after_score: sb_a,
                            predicted_delta_db: (sb_b - sb_a) * 4.5,
                        });
                    }
                }
            }

            // Gentle displacement regularization so we prefer the smallest effective move.
            let dx = pt[0] - origin[0];
            let dy = pt[1] - origin[1];
            let dz = pt[2] - origin[2];
            let disp = (dx * dx + dy * dy + dz * dz).sqrt();
            cost += 0.12 * (disp / max_r.max(0.05));

            Some((cost, deltas))
        };

        let Some((base_cost, _)) = eval_cost(origin) else {
            continue;
        };

        // Stage 1: coarse 3D grid inside bounded sphere (preserve ear/stand Z unless beneficial, small ±5cm Z).
        let mut best_pt = origin;
        let mut best_cost = base_cost;
        let mut best_deltas = Vec::new();
        let steps_xy = 5i32;
        let max_z = (max_r * 0.25).min(0.06);
        for ix in -steps_xy..=steps_xy {
            for iy in -steps_xy..=steps_xy {
                for iz in -1..=1 {
                    let dx = (f64::from(ix) / f64::from(steps_xy)) * max_r;
                    let dy = (f64::from(iy) / f64::from(steps_xy)) * max_r;
                    let dz = f64::from(iz) * max_z;
                    let r = (dx * dx + dy * dy + dz * dz).sqrt();
                    if r > max_r + 1e-9 || r < 0.03 {
                        continue;
                    }
                    let cand = [origin[0] + dx, origin[1] + dy, origin[2] + dz];
                    if let Some((c, d)) = eval_cost(cand)
                        && c < best_cost
                    {
                        best_cost = c;
                        best_pt = cand;
                        best_deltas = d;
                    }
                }
            }
        }

        // Stage 2: local refinement (±4 cm in 2 cm steps) strictly respecting max_r.
        let center = best_pt;
        for ix in -2..=2 {
            for iy in -2..=2 {
                let cand = [
                    center[0] + f64::from(ix) * 0.02,
                    center[1] + f64::from(iy) * 0.02,
                    center[2],
                ];
                let dx = cand[0] - origin[0];
                let dy = cand[1] - origin[1];
                let dz = cand[2] - origin[2];
                let r = (dx * dx + dy * dy + dz * dz).sqrt();
                if r > max_r + 1e-9 || r < 0.03 {
                    continue;
                }
                if let Some((c, d)) = eval_cost(cand)
                    && c < best_cost
                {
                    best_cost = c;
                    best_pt = cand;
                    best_deltas = d;
                }
            }
        }

        let gain = base_cost - best_cost;
        if gain > 0.06 {
            let delta_m = [
                best_pt[0] - origin[0],
                best_pt[1] - origin[1],
                best_pt[2] - origin[2],
            ];
            let disp =
                (delta_m[0] * delta_m[0] + delta_m[1] * delta_m[1] + delta_m[2] * delta_m[2])
                    .sqrt();
            best_deltas.sort_by(|a, b| b.predicted_delta_db.total_cmp(&a.predicted_delta_db));
            best_deltas.truncate(4);
            let conf = (0.45 + (gain * 0.70)).clamp(0.45, 0.85);
            let rationale = format!(
                "Slight {:.0} cm move (dx={:+.0} cm, dy={:+.0} cm, dz={:+.0} cm, within {:.0} cm bound) \
                 reduces predicted modal/SBIR coupling cost by {:.2}. Predicted only — re-measure to confirm.",
                disp * 100.0,
                delta_m[0] * 100.0,
                delta_m[1] * 100.0,
                delta_m[2] * 100.0,
                max_r * 100.0,
                gain
            );
            suggestions.push(MoveSuggestion {
                which,
                current_m: origin,
                suggested_m: best_pt,
                delta_m,
                displacement_m: disp,
                predicted_effect: best_deltas,
                confidence_01: conf,
                verified: false,
                rationale,
            });
        }
    }

    Ok(suggestions)
}

fn build_treatment_suggestions(
    geom: &RoomGeometryConfig,
    left_resonances: &[FusedRoomResonance],
    right_resonances: &[FusedRoomResonance],
    left_etc_matches: &[GeometryReflectionMatch],
    right_etc_matches: &[GeometryReflectionMatch],
) -> Vec<TreatmentSuggestion> {
    let mut out: Vec<TreatmentSuggestion> = Vec::new();

    // 1. Early Reflections -> Broadband Absorber at exact image-source mirror point.
    for (ch_label, spk, matches) in [
        ("Left", geom.speaker_l_m, left_etc_matches),
        ("Right", geom.speaker_r_m, right_etc_matches),
    ] {
        for gm in matches {
            let lvl = gm.measured_level_db.unwrap_or(gm.predicted_level_db);
            let d_ms = gm.measured_delay_ms.unwrap_or(gm.predicted_delay_ms);
            if lvl < -19.0 || d_ms > 22.0 {
                continue;
            }
            if let Some((loc_m, desc)) =
                compute_mirror_reflection_point(geom.dims_m, spk, geom.listener_m, &gm.surface)
            {
                let improvement_db = ((lvl + 24.0) * 0.55).clamp(2.0, 9.0);
                let conf = if gm.measured_delay_ms.is_some() {
                    0.82
                } else {
                    0.55
                };
                let kind = if gm.surface == "back_wall" && d_ms > 10.0 {
                    TreatmentKind::Diffusor
                } else {
                    TreatmentKind::BroadbandAbsorber
                };
                out.push(TreatmentSuggestion {
                    problem: format!(
                        "{ch_label} {} reflection ({:.1} ms, {:.1} dB rel direct)",
                        gm.surface, d_ms, lvl
                    ),
                    freq_hz: (500.0 / d_ms.max(0.5)).clamp(150.0, 4_000.0),
                    kind,
                    surface: gm.surface.clone(),
                    location_m: loc_m,
                    location_description: desc,
                    expected_improvement_db: improvement_db,
                    confidence_01: conf,
                    verified: false,
                    rationale: format!(
                        "Place a 10 cm porous {} centered on the {} first-reflection mirror point to suppress comb filtering and tighten imaging.",
                        kind.label().to_lowercase(),
                        gm.surface
                    ),
                });
            }
        }
    }

    // 2. Confirmed Modal Peaks with Slow CSD Decay -> Bass Traps at pressure antinodes.
    let [lx, ly, lz] = geom.dims_m;
    let mut all_res: Vec<(&str, &FusedRoomResonance)> = left_resonances
        .iter()
        .map(|r| ("Left", r))
        .chain(right_resonances.iter().map(|r| ("Right", r)))
        .collect();
    all_res.sort_by(|a, b| {
        (b.1.decay_excess_db + b.1.prominence_db * 0.5)
            .total_cmp(&(a.1.decay_excess_db + a.1.prominence_db * 0.5))
    });

    for (ch_label, r) in all_res {
        if r.freq_hz > 220.0 || (r.decay_excess_db < 3.0 && r.prominence_db < 5.0) {
            continue;
        }
        let (surface, loc_m, desc, order_desc) = match &r.cause {
            ResonanceCause::Modal { order, .. } => {
                let tag = format!("mode ({},{},{})", order.0, order.1, order.2);
                if r.freq_hz < 85.0 {
                    // Lowest axial modes couple strongly in tri-corners (max pressure for all axes).
                    let corner_x = if ch_label == "Left" { 0.15 } else { lx - 0.15 };
                    let corner_y = 0.15;
                    let corner_z = (lz * 0.5).min(1.2);
                    (
                        if ch_label == "Left" {
                            "front_left_corner"
                        } else {
                            "front_right_corner"
                        }
                        .to_string(),
                        [corner_x, corner_y, corner_z],
                        format!(
                            "Front-{} tri-corner bass trap (floor-to-ceiling straddling corner at [{:.2}, {:.2}] m)",
                            ch_label.to_lowercase(),
                            corner_x,
                            corner_y
                        ),
                        tag,
                    )
                } else if order.0 > 0 && order.1 == 0 && order.2 == 0 {
                    // Pure width axial mode -> side wall midpoint pressure antinode (P5).
                    let x = if ch_label == "Left" { 0.0 } else { lx };
                    let y = ly * 0.5;
                    (
                        if ch_label == "Left" {
                            "left_wall"
                        } else {
                            "right_wall"
                        }
                        .to_string(),
                        [x, y, geom.listener_m[2]],
                        format!(
                            "{} wall midpoint ({:.2} m from front wall, ear height) pressure antinode",
                            ch_label, y
                        ),
                        tag,
                    )
                } else {
                    // Depth/tangential mode -> rear wall behind listener pressure antinode.
                    let x = lx * 0.5;
                    (
                        "back_wall".to_string(),
                        [x, ly, geom.listener_m[2]],
                        format!(
                            "Rear wall center ({:.2} m from left wall, {:.2} m height) modal antinode",
                            x, geom.listener_m[2]
                        ),
                        tag,
                    )
                }
            }
            _ => {
                // Unattributed slow-decay bass resonance -> corner broadband bass trap.
                let corner_x = if ch_label == "Left" { 0.15 } else { lx - 0.15 };
                (
                    if ch_label == "Left" {
                        "rear_left_corner"
                    } else {
                        "rear_right_corner"
                    }
                    .to_string(),
                    [corner_x, ly - 0.15, (lz * 0.5).min(1.2)],
                    format!(
                        "Rear-{} corner bass trap (straddling corner at [{:.2}, {:.2}] m)",
                        ch_label.to_lowercase(),
                        corner_x,
                        ly - 0.15
                    ),
                    "low-frequency room mode".to_string(),
                )
            }
        };

        let improvement_db = (r.decay_excess_db * 0.35 + r.prominence_db * 0.25).clamp(2.0, 8.0);
        let conf = (r.confidence_01 * 0.85).clamp(0.40, 0.85);
        out.push(TreatmentSuggestion {
            problem: format!(
                "{ch_label} {:.1} Hz {order_desc} (+{:.1} dB peak, CSD +{:.1} dB, Q={:.1})",
                r.freq_hz, r.prominence_db, r.decay_excess_db, r.q_factor
            ),
            freq_hz: r.freq_hz,
            kind: TreatmentKind::BassTrap,
            surface,
            location_m: loc_m,
            location_description: desc,
            expected_improvement_db: improvement_db,
            confidence_01: conf,
            verified: false,
            rationale: format!(
                "Thick velocity/pressure bass trap (porous >= 20 cm with air gap or tuned membrane trap near {:.0} Hz) reduces lingering modal ringing that FIR cuts alone cannot fully eliminate.",
                r.freq_hz
            ),
        });
    }

    // Sort by weighted expected impact and deduplicate nearby locations of the same kind (< 0.40 m).
    out.sort_by(|a, b| {
        (b.expected_improvement_db * b.confidence_01)
            .total_cmp(&(a.expected_improvement_db * a.confidence_01))
    });
    let mut deduped: Vec<TreatmentSuggestion> = Vec::new();
    for item in out {
        let too_close = deduped.iter().any(|existing| {
            existing.kind == item.kind && {
                let dx = existing.location_m[0] - item.location_m[0];
                let dy = existing.location_m[1] - item.location_m[1];
                let dz = existing.location_m[2] - item.location_m[2];
                (dx * dx + dy * dy + dz * dz).sqrt() < 0.40
            }
        });
        if !too_close {
            deduped.push(item);
        }
        if deduped.len() >= 8 {
            break;
        }
    }
    deduped
}
