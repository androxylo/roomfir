// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Speaker-Boundary Interference Response (SBIR) quarter-wave cancellation and half-wave
//! reinforcement model (Issue #8, Workstream A2).
//!
//! For a speaker acoustic center at distance `d` meters from a rigid boundary:
//! - First quarter-wave destructive cancellation (null): `f_null = c / (4 * d)`
//! - First half-wave constructive reinforcement (peak): `f_peak = c / (2 * d)`

use serde::{Deserialize, Serialize};

use crate::analysis::reflections::SPEED_OF_SOUND_M_S;
use crate::config::RoomGeometryConfig;
use crate::io::Channel;

/// Default upper frequency bound for SBIR low-frequency interference predictions (Hz).
pub const DEFAULT_SBIR_FMAX_HZ: f64 = 350.0;

/// Predicted speaker-boundary interference from one room boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SbirPrediction {
    pub speaker: Channel,
    /// Boundary name (`front_wall`, `back_wall`, `left_wall`, `right_wall`, `floor`, `ceiling`).
    pub surface: String,
    /// Perpendicular distance `d` from the speaker acoustic center to this boundary (m).
    pub distance_m: f64,
    /// First quarter-wave cancellation frequency `c / (4 * d)` (Hz).
    pub first_null_hz: f64,
    /// First half-wave reinforcement frequency `c / (2 * d)` (Hz).
    pub first_peak_hz: f64,
    /// Estimated acoustic prominence/severity in `0.0..=1.0` (higher for closer reflective walls).
    pub severity_01: f64,
}

/// Predict first-order SBIR quarter-wave cancellations and half-wave reinforcements for a single
/// speaker position inside a shoebox room.
pub fn predict_sbir_for_channel(
    geom: &RoomGeometryConfig,
    speaker: Channel,
    f_max_hz: f64,
) -> Result<Vec<SbirPrediction>, String> {
    geom.validate()?;
    if !f_max_hz.is_finite() || f_max_hz <= 0.0 || f_max_hz > 2_000.0 {
        return Err(format!(
            "invalid SBIR f_max_hz={f_max_hz} (expected in (0, 2000])"
        ));
    }

    let pt = match speaker {
        Channel::Left => geom.speaker_l_m,
        Channel::Right => geom.speaker_r_m,
    };
    let [lx, ly, lz] = geom.dims_m;
    let refl_gain = (1.0 - geom.surface_absorption).clamp(0.0, 1.0).sqrt();

    let boundaries = [
        ("left_wall", pt[0]),
        ("right_wall", lx - pt[0]),
        ("front_wall", pt[1]),
        ("back_wall", ly - pt[1]),
        ("floor", pt[2]),
        ("ceiling", lz - pt[2]),
    ];

    let mut preds = Vec::new();
    for (surface, dist) in boundaries {
        if dist < 0.05 {
            continue;
        }
        let first_null_hz = SPEED_OF_SOUND_M_S / (4.0 * dist);
        let first_peak_hz = SPEED_OF_SOUND_M_S / (2.0 * dist);
        if first_null_hz > f_max_hz {
            continue;
        }
        // Closer boundaries produce stronger coherent cancellation (1/r path-length attenuation);
        // keep strictly monotonic in `dist` without saturating to 1.0 across near walls (F6).
        let proximity_factor = (1.0 / (1.0 + dist / 0.85)).clamp(0.0, 1.0);
        let severity_01 = (refl_gain * proximity_factor).clamp(0.0, 1.0);
        preds.push(SbirPrediction {
            speaker,
            surface: surface.to_string(),
            distance_m: dist,
            first_null_hz,
            first_peak_hz,
            severity_01,
        });
    }

    preds.sort_by(|a, b| {
        b.severity_01
            .total_cmp(&a.severity_01)
            .then_with(|| a.first_null_hz.total_cmp(&b.first_null_hz))
    });
    Ok(preds)
}

/// Predict SBIR boundaries for both Left and Right speakers.
pub fn predict_sbir(
    geom: &RoomGeometryConfig,
    f_max_hz: f64,
) -> Result<Vec<SbirPrediction>, String> {
    let mut all = predict_sbir_for_channel(geom, Channel::Left, f_max_hz)?;
    all.extend(predict_sbir_for_channel(geom, Channel::Right, f_max_hz)?);
    Ok(all)
}

/// Find the strongest SBIR boundary matching either a quarter-wave null (`match_null = true`) or
/// half-wave reinforcement peak (`match_null = false`) within relative tolerance `rel_tol`.
pub fn match_sbir<'a>(
    preds: &'a [SbirPrediction],
    freq_hz: f64,
    match_null: bool,
    rel_tol: f64,
) -> Option<&'a SbirPrediction> {
    if !freq_hz.is_finite() || freq_hz <= 0.0 || rel_tol <= 0.0 {
        return None;
    }
    preds
        .iter()
        .filter(|p| {
            let target = if match_null {
                p.first_null_hz
            } else {
                p.first_peak_hz
            };
            ((target - freq_hz).abs() / freq_hz) <= rel_tol
        })
        .max_by(|a, b| a.severity_01.total_cmp(&b.severity_01))
}

/// Build a per-bin `[0.0, 1.0]` SBIR first-null severity mask on `freqs_hz` so the filter designer
/// can gently cap boost at attributed SBIR cancellations ("fix by moving speaker, not boosting").
pub fn sbir_null_severity_on_grid(freqs_hz: &[f64], preds: &[SbirPrediction]) -> Vec<f64> {
    let mut mask = vec![0.0_f64; freqs_hz.len()];
    for p in preds {
        if p.severity_01 < 0.25 {
            continue;
        }
        let log_null = p.first_null_hz.log2();
        for (i, &f) in freqs_hz.iter().enumerate() {
            let d_oct = (f.log2() - log_null).abs();
            if d_oct < 0.14 {
                let w = 0.5 * (1.0 + (std::f64::consts::PI * d_oct / 0.14).cos());
                mask[i] = mask[i].max(p.severity_01 * w);
            }
        }
    }
    mask
}
