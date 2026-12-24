// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Structured multi-position measurement-plan protocol for AI-in-the-loop room acoustics
//! (Issue #8, Workstream B3).
//!
//! Generates machine-readable [`MeasurementPlan`] steps choosing physical mic coordinates
//! strictly inside the shoebox room bounds for spatial averaging, null localization, modal
//! mapping, or early-reflection verification.

use serde::{Deserialize, Serialize};

use crate::analysis::modes::{DEFAULT_MODAL_FMAX_HZ, ModalPrediction, predict_modes};
use crate::config::RoomGeometryConfig;

/// Purpose of a single planned microphone measurement step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeasurementPurpose {
    /// Listening-area cluster around the seat (MMM-style) to build a spatially robust FIR filter.
    SpatialAverage,
    /// Disambiguate a position-dependent null from a room-wide modal dip by sampling along the mode axis.
    NullLocalization,
    /// Sample predicted pressure antinodes and nodes to confirm a standing-wave room mode.
    ModalMapping,
    /// Probe the direct-vs-early-reflection arrival geometry near a suspect wall boundary.
    ReflectionCheck,
}

/// High-level goal passed to [`build_measurement_plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MeasurementPlanGoal {
    #[default]
    SpatialAverage,
    NullLocalization,
    ModalMapping,
    ReflectionCheck,
    /// Combined plan: listening seat + spatial cluster + modal/null probe points.
    Comprehensive,
}

/// One physical microphone placement step for the AI agent to ask the user to measure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeasurementStep {
    pub step_index: usize,
    /// Target microphone coordinates `[x, y, z]` in meters (same corner-origin frame as
    /// `RoomGeometryConfig`, or relative offsets from the listening seat when geometry is absent).
    pub target_position_m: [f64; 3],
    /// Whether `target_position_m` is absolute room coordinates (`true`) or relative to listening seat (`false`).
    pub coordinates_absolute: bool,
    pub label: String,
    pub rationale: String,
    pub purpose: MeasurementPurpose,
    /// Recommended microphone orientation angle in degrees (`90.0` for room/listening-position sweeps).
    pub recommended_mic_angle_deg: f64,
}

/// Machine-readable multi-position measurement plan returned by `roomfir plan-measurements` and MCP.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeasurementPlan {
    pub goal: MeasurementPlanGoal,
    pub room_dims_m: Option<[f64; 3]>,
    pub listener_m: Option<[f64; 3]>,
    /// Total sweep passes budgeted (`2` per capture-only position, or `6` per full verify position).
    pub estimated_passes_capture: usize,
    pub estimated_passes_verify: usize,
    pub steps: Vec<MeasurementStep>,
    pub safety_note: String,
}

fn clamp_inside_room(pt: [f64; 3], dims: [f64; 3], wall_margin_m: f64) -> [f64; 3] {
    let mut out = pt;
    for i in 0..3 {
        let m = wall_margin_m.min(dims[i] * 0.25);
        out[i] = pt[i].clamp(m, (dims[i] - m).max(m));
    }
    out
}

/// Build a structured [`MeasurementPlan`] grounded in room physics when [`RoomGeometryConfig`] is
/// provided, degrading gracefully to relative listening-seat offsets when geometry is absent.
pub fn build_measurement_plan(
    geom: Option<&RoomGeometryConfig>,
    goal: MeasurementPlanGoal,
    flagged_null_hz: &[f64],
    flagged_modes: &[ModalPrediction],
) -> Result<MeasurementPlan, String> {
    if let Some(g) = geom {
        g.validate()?;
    }

    let (abs_coords, center, dims_opt) = match geom {
        Some(g) => (true, g.listener_m, Some(g.dims_m)),
        None => (false, [0.0, 0.0, 0.0], None),
    };
    let place = |dx: f64, dy: f64, dz: f64| -> [f64; 3] {
        let p = [center[0] + dx, center[1] + dy, center[2] + dz];
        match dims_opt {
            Some(dims) => clamp_inside_room(p, dims, 0.20),
            None => p,
        }
    };

    let mut steps: Vec<MeasurementStep> = Vec::new();
    let mut push_step =
        |target: [f64; 3], label: &str, rationale: String, purpose: MeasurementPurpose| {
            // Avoid duplicate positions within 6 cm.
            if steps.iter().any(|s| {
                let dx = s.target_position_m[0] - target[0];
                let dy = s.target_position_m[1] - target[1];
                let dz = s.target_position_m[2] - target[2];
                (dx * dx + dy * dy + dz * dz).sqrt() < 0.06
            }) {
                return;
            }
            let idx = steps.len() + 1;
            steps.push(MeasurementStep {
                step_index: idx,
                target_position_m: target,
                coordinates_absolute: abs_coords,
                label: label.to_string(),
                rationale,
                purpose,
                recommended_mic_angle_deg: 90.0,
            });
        };

    // Always anchor on the primary listening seat first.
    push_step(
        place(0.0, 0.0, 0.0),
        "main_seat",
        "Primary listening position (ear height, 90° vertical mic) anchoring L/R timing and reference SPL.".to_string(),
        MeasurementPurpose::SpatialAverage,
    );

    let add_spatial_cluster = |push: &mut dyn FnMut([f64; 3], &str, String, MeasurementPurpose)| {
        push(
            place(-0.28, 0.0, 0.0),
            "left_28cm",
            "28 cm left of listening seat to expose lateral width-axis cancellations for C4 null guarding and C2 spatial robustness.".to_string(),
            MeasurementPurpose::SpatialAverage,
        );
        push(
            place(0.28, 0.0, 0.0),
            "right_28cm",
            "28 cm right of listening seat to balance lateral spatial averaging across the listening zone.".to_string(),
            MeasurementPurpose::SpatialAverage,
        );
        push(
            place(0.0, -0.25, 0.05),
            "forward_25cm",
            "25 cm forward (+5 cm ear-height variation) to sample depth-axis standing-wave shifts."
                .to_string(),
            MeasurementPurpose::SpatialAverage,
        );
        push(
            place(0.0, 0.25, -0.05),
            "back_25cm",
            "25 cm backward (-5 cm ear-height variation) to complete a 5-point listening-area average.".to_string(),
            MeasurementPurpose::SpatialAverage,
        );
    };

    let add_null_localization = |push: &mut dyn FnMut(
        [f64; 3],
        &str,
        String,
        MeasurementPurpose,
    )| {
        // Choose axis based on strongest flagged mode or lowest flagged null frequency.
        let axis = flagged_modes
            .iter()
            .find_map(|m| m.dominant_axis)
            .unwrap_or(1);
        let null_hint = flagged_null_hz
            .first()
            .map(|f| format!("{f:.0} Hz"))
            .unwrap_or_else(|| "suspected low-frequency null".to_string());
        let step_m = flagged_null_hz
            .first()
            .map(|&f| (343.0 / (4.0 * f.max(30.0))).clamp(0.25, 0.55))
            .unwrap_or(0.35);
        let (dx1, dy1, dz1, axis_name) = match axis {
            0 => (step_m, 0.0, 0.0, "width (X)"),
            2 => (0.0, 0.0, step_m.min(0.35), "height (Z)"),
            _ => (0.0, step_m, 0.0, "depth (Y)"),
        };
        push(
            place(dx1, dy1, dz1),
            "null_probe_pos",
            format!(
                "Offset +{:.0} cm along {axis_name} axis: if {null_hint} fills in here, it is a position-dependent cancellation (guard, do not boost).",
                step_m * 100.0
            ),
            MeasurementPurpose::NullLocalization,
        );
        push(
            place(-dx1, -dy1, -dz1),
            "null_probe_neg",
            format!(
                "Offset -{:.0} cm along {axis_name} axis to verify symmetric node shift across {null_hint}.",
                step_m * 100.0
            ),
            MeasurementPurpose::NullLocalization,
        );
    };

    let add_modal_mapping = |push: &mut dyn FnMut([f64; 3], &str, String, MeasurementPurpose)| {
        if let Some(g) = geom {
            let modes = if flagged_modes.is_empty() {
                predict_modes(g, DEFAULT_MODAL_FMAX_HZ).unwrap_or_default()
            } else {
                flagged_modes.to_vec()
            };
            // Sample a corner pressure antinode (excites ALL modes) + room center / quarter-depth node.
            let corner = clamp_inside_room([0.25, g.dims_m[1] - 0.25, 0.25], g.dims_m, 0.20);
            let mode_desc = modes
                .first()
                .map(|m| {
                    format!(
                        "{:.1} Hz ({},{},{})",
                        m.freq_hz, m.order.0, m.order.1, m.order.2
                    )
                })
                .unwrap_or_else(|| "lowest axial room modes".to_string());
            push(
                corner,
                "rear_corner_antinode",
                format!(
                    "Rear-left floor corner pressure antinode: confirms true standing-wave eigenmodes (e.g. {mode_desc}) with maximum modal energy."
                ),
                MeasurementPurpose::ModalMapping,
            );
            let mid_depth = clamp_inside_room(
                [g.listener_m[0], g.dims_m[1] * 0.5, g.listener_m[2]],
                g.dims_m,
                0.20,
            );
            push(
                mid_depth,
                "mid_depth_node",
                "Room depth midpoint (50% Y): fundamental (0,1,0) depth mode has a pressure null here while (0,2,0) peaks, separating mode orders.".to_string(),
                MeasurementPurpose::ModalMapping,
            );
        } else {
            push(
                place(-0.60, 0.60, -0.35),
                "corner_probe_rel",
                "Relative move toward rear corner (geometry omitted): confirms room-wide modal peaks vs seat-only nulls.".to_string(),
                MeasurementPurpose::ModalMapping,
            );
        }
    };

    let add_reflection_check = |push: &mut dyn FnMut(
        [f64; 3],
        &str,
        String,
        MeasurementPurpose,
    )| {
        if let Some(g) = geom {
            // Probe closer to nearer side wall so side-wall ETC peak shifts cleanly earlier in time.
            let nearer_left = g.listener_m[0] <= g.dims_m[0] * 0.5;
            let dx = if nearer_left { -0.35 } else { 0.35 };
            let side = if nearer_left { "left" } else { "right" };
            push(
                place(dx, 0.0, 0.0),
                "side_reflection_probe",
                format!(
                    "35 cm toward {side} wall: shortens the {side}-wall early reflection TOA by ~2.0 ms to confirm image-source wall attribution."
                ),
                MeasurementPurpose::ReflectionCheck,
            );
        } else {
            push(
                place(-0.35, 0.0, 0.0),
                "side_reflection_probe",
                "35 cm lateral shift to confirm early side-wall ETC reflection arrival shift."
                    .to_string(),
                MeasurementPurpose::ReflectionCheck,
            );
        }
    };

    match goal {
        MeasurementPlanGoal::SpatialAverage => add_spatial_cluster(&mut push_step),
        MeasurementPlanGoal::NullLocalization => add_null_localization(&mut push_step),
        MeasurementPlanGoal::ModalMapping => add_modal_mapping(&mut push_step),
        MeasurementPlanGoal::ReflectionCheck => add_reflection_check(&mut push_step),
        MeasurementPlanGoal::Comprehensive => {
            add_spatial_cluster(&mut push_step);
            add_null_localization(&mut push_step);
            add_modal_mapping(&mut push_step);
            add_reflection_check(&mut push_step);
        }
    }

    let n = steps.len();
    Ok(MeasurementPlan {
        goal,
        room_dims_m: dims_opt,
        listener_m: geom.map(|g| g.listener_m),
        estimated_passes_capture: n * 2,
        estimated_passes_verify: n * 6,
        steps,
        safety_note: format!(
            "Budget: {n} positions ({} capture sweeps or {} full verify passes). Confirm playback and actual mic coordinates at every step.",
            n * 2,
            n * 6
        ),
    })
}
