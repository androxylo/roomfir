// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Decay-driven, Q-matched, seat-P25 parametric modal equalization below the Schroeder frequency
//! (`FIR-1, FIR-7`, Issue #18).
//!
//! Each candidate resonance below `max_freq_hz` is evaluated using:
//! - Refined `f0` and median Schroeder `T20` (`T60` s) across seat IRs,
//! - 25th-percentile excess across fine psychoacoustically smoothed seat responses (preventing a
//!   single hot seat from over-cutting seats where the mode is weaker), and
//! - A Q-matched RBJ peaking notch (`Q_biquad = Q_mode * 10^(-depth / 40)`) whose zeros cancel the
//!   modal pole and move the closed-loop poles to `T60_new = T60 * 10^(-depth / 20)`.
//!
//! Parametric modal notches spend budget from the free-form residual cut limit `C(f)` and are
//! never clamped or slope-limited afterwards.

use std::f64::consts::PI;

use serde::{Deserialize, Serialize};

use crate::analysis::decay::{DEFAULT_NARROWBAND_REL_BW, LN_1000, refine_mode_f0_and_q};
use crate::analysis::resonance::BassAnalysis;
use crate::analysis::smoothing::smooth_psychoacoustic;
use crate::config::FilterDesignConfig;

/// Parameters controlling the parametric modal equalization stage below Schroeder.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModalEqConfig {
    pub enabled: bool,
    pub max_freq_hz: f64,
    pub t60_target_s: f64,
    pub min_prominence_db: f64,
    pub min_seat_excess_db: f64,
    pub max_cut_db: f64,
    pub max_q: f64,
    pub narrowband_rel_bw: f64,
}

impl Default for ModalEqConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_freq_hz: 250.0,
            t60_target_s: 0.35,
            min_prominence_db: 3.0,
            min_seat_excess_db: 2.0,
            max_cut_db: 18.0,
            max_q: 40.0,
            narrowband_rel_bw: DEFAULT_NARROWBAND_REL_BW,
        }
    }
}

impl From<&FilterDesignConfig> for ModalEqConfig {
    fn from(d: &FilterDesignConfig) -> Self {
        Self {
            enabled: d.modal_eq_enabled,
            max_freq_hz: d.modal_max_freq_hz,
            t60_target_s: d.modal_t60_target_s,
            max_cut_db: d.modal_max_cut_db,
            max_q: d.modal_max_q,
            ..Self::default()
        }
    }
}

/// Pre-refined modal candidate extracted during channel analysis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModalCandidate {
    pub freq_hz: f64,
    pub prominence_db: f64,
    pub t60_s: Option<f64>,
    pub q_mode: Option<f64>,
    pub fallback_q: f64,
}

/// A single designed Q-matched parametric modal notch.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModalNotch {
    pub freq_hz: f64,
    pub t60_s: Option<f64>,
    pub q_mode: f64,
    pub q_biquad: f64,
    pub seat_excess_p25_db: f64,
    pub depth_db: f64,
    pub predicted_t60_new_s: Option<f64>,
}

/// Output of [`design_modal_eq`] on a channel's `LogFreqGrid`.
#[derive(Debug, Clone, Default)]
pub struct ModalEqResult {
    pub notches: Vec<ModalNotch>,
    /// Cumulative parametric modal notch response in dB (`<= 0.0`).
    pub notches_db: Vec<f64>,
}

/// Analog-prototype RBJ peaking-EQ magnitude response in dB (`f_hz`, `f0_hz`, `q`, `gain_db`).
#[inline]
pub fn peaking_eq_mag_db(f_hz: f64, f0_hz: f64, q: f64, gain_db: f64) -> f64 {
    if !f_hz.is_finite()
        || !f0_hz.is_finite()
        || !q.is_finite()
        || !gain_db.is_finite()
        || f_hz <= 0.0
        || f0_hz <= 0.0
        || q <= 0.0
        || gain_db.abs() < 1e-12
    {
        return 0.0;
    }
    let a = 10.0_f64.powf(gain_db / 40.0);
    let u = f_hz / f0_hz;
    let d = 1.0 - u * u;
    let num = d * d + (u * a / q).powi(2);
    let den = d * d + (u / (a * q)).powi(2);
    10.0 * (num / den.max(1e-30)).max(1e-30).log10()
}

/// Estimated tail truncation energy ratio (dB) of a modal notch for an FIR of duration `fir_duration_s`.
///
/// Uses the exact energy decay formula `10 * log10(exp(-2 * ln(1000) * T_fir / T60_new)) = -60 * T_fir / T60_new`.
#[inline]
pub fn modal_notch_truncation_error_db(notch: &ModalNotch, fir_duration_s: f64) -> f64 {
    let t60_new = notch.predicted_t60_new_s.unwrap_or_else(|| {
        let q_new = notch.q_biquad * 10.0_f64.powf(-notch.depth_db / 40.0);
        LN_1000 * q_new / (PI * notch.freq_hz.max(1.0))
    });
    -60.0 * (fir_duration_s.max(0.0) / t60_new.max(1e-6))
}

/// Merge detected bass resonances (`resonances` and `sub_100_resonances`), deduplicate within
/// `0.15` octave, and refine `f0`, median `T60`, and `Q_mode` from seat IRs.
pub fn build_modal_candidates(
    bass: &BassAnalysis,
    irs: &[(&[f64], u32)],
    cfg: &ModalEqConfig,
) -> Vec<ModalCandidate> {
    let mut merged: Vec<_> = bass
        .resonances
        .iter()
        .chain(bass.sub_100_resonances.iter())
        .copied()
        .collect();
    merged.sort_by(|a, b| b.prominence_db.total_cmp(&a.prominence_db));

    let max_cand_hz = cfg.max_freq_hz * 1.08;
    let mut kept = Vec::new();
    for r in merged {
        if !r.freq_hz.is_finite()
            || r.freq_hz <= 0.0
            || r.freq_hz > max_cand_hz
            || r.prominence_db < cfg.min_prominence_db
        {
            continue;
        }
        let too_close = kept
            .iter()
            .any(|prev: &crate::analysis::resonance::BassResonance| {
                (r.freq_hz / prev.freq_hz).log2().abs() < 0.15
            });
        if too_close {
            continue;
        }
        kept.push(r);
    }

    let mut deduped = Vec::with_capacity(kept.len());
    for (i, r) in kept.iter().enumerate() {
        let mut min_rel_sep = f64::INFINITY;
        for (j, other) in kept.iter().enumerate() {
            if i == j {
                continue;
            }
            let sep = (other.freq_hz - r.freq_hz).abs() / r.freq_hz.max(1e-6);
            if sep < min_rel_sep {
                min_rel_sep = sep;
            }
        }
        // Keep >= 6 sigma isolation from neighboring modes while widening up to 0.08 on isolated
        // peaks so broad low-Q resonances are not biased by the Gaussian filter decay floor.
        let rel_bw = (min_rel_sep / 6.0).clamp(cfg.narrowband_rel_bw, 0.08);
        let est = refine_mode_f0_and_q(irs, r.freq_hz, cfg.max_q, rel_bw);
        deduped.push(ModalCandidate {
            freq_hz: est.freq_hz,
            prominence_db: r.prominence_db,
            t60_s: est.t60_s,
            q_mode: est.q_mode,
            fallback_q: r.q_factor.clamp(2.0, cfg.max_q.max(2.0)),
        });
    }
    deduped
}

/// Linear-interpolated percentile `q in [0.0, 1.0]` (matches `numpy.percentile`).
fn percentile_linear(values: &[f64], q: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    if sorted.len() == 1 {
        return sorted[0];
    }
    let pos = q.clamp(0.0, 1.0) * ((sorted.len() - 1) as f64);
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    let frac = pos - (lo as f64);
    sorted[lo] + frac * (sorted[hi] - sorted[lo])
}

/// Design Q-matched parametric modal notches below `cfg.max_freq_hz` from seat-P25 excess and
/// measured modal decay (`T60 -> cfg.t60_target_s`).
pub fn design_modal_eq(
    freqs_hz: &[f64],
    per_position_raw_db: &[Vec<f64>],
    target_db: &[f64],
    candidates: &[ModalCandidate],
    cfg: &ModalEqConfig,
) -> Result<ModalEqResult, String> {
    let n = freqs_hz.len();
    if n < 2 || target_db.len() != n {
        return Err("design_modal_eq input array length mismatch".to_string());
    }
    for (idx, seat) in per_position_raw_db.iter().enumerate() {
        if seat.len() != n {
            return Err(format!(
                "design_modal_eq seat {idx} length {} != freqs_hz length {n}",
                seat.len()
            ));
        }
    }

    let mut notches_db = vec![0.0_f64; n];
    if !cfg.enabled
        || per_position_raw_db.is_empty()
        || cfg.max_cut_db <= 0.0
        || candidates.is_empty()
    {
        return Ok(ModalEqResult {
            notches: Vec::new(),
            notches_db,
        });
    }

    let mut pos_fine = Vec::with_capacity(per_position_raw_db.len());
    for seat in per_position_raw_db {
        pos_fine.push(smooth_psychoacoustic(freqs_hz, seat)?);
    }

    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by(|&a, &b| {
        candidates[b]
            .prominence_db
            .total_cmp(&candidates[a].prominence_db)
    });

    let mut notches = Vec::new();
    let mut excess_seats = vec![0.0_f64; pos_fine.len()];

    for idx in order {
        let cand = candidates[idx];
        if !cand.freq_hz.is_finite()
            || cand.freq_hz <= 0.0
            || cand.freq_hz >= cfg.max_freq_hz
            || cand.prominence_db < cfg.min_prominence_db
        {
            continue;
        }
        let i0 = freqs_hz
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                (**a - cand.freq_hz)
                    .abs()
                    .total_cmp(&(**b - cand.freq_hz).abs())
            })
            .map(|(i, _)| i)
            .unwrap_or(0);

        for (s, seat_fine) in pos_fine.iter().enumerate() {
            excess_seats[s] = seat_fine[i0] + notches_db[i0] - target_db[i0];
        }
        let seat_excess = percentile_linear(&excess_seats, 0.25);
        if !seat_excess.is_finite() || seat_excess < cfg.min_seat_excess_db {
            continue;
        }

        let decay_need = cand
            .t60_s
            .filter(|t| t.is_finite() && *t > 1e-3)
            .map(|t| 20.0 * (t / cfg.t60_target_s.max(1e-3)).log10())
            .unwrap_or(0.0);
        let depth_cap = cfg.max_cut_db.min(seat_excess + 2.0).max(0.0);
        let depth = (0.85 * seat_excess).max(decay_need).clamp(0.0, depth_cap);
        if depth < 0.5 {
            continue;
        }

        let q_mode = cand
            .q_mode
            .unwrap_or(cand.fallback_q)
            .clamp(2.0, cfg.max_q.max(2.0));
        let q_biquad = (q_mode * 10.0_f64.powf(-depth / 40.0)).max(0.5);
        let predicted_t60_new_s = cand
            .t60_s
            .filter(|t| t.is_finite() && *t > 1e-3)
            .map(|t| t * 10.0_f64.powf(-depth / 20.0));

        for (i, &f) in freqs_hz.iter().enumerate() {
            notches_db[i] += peaking_eq_mag_db(f, cand.freq_hz, q_biquad, -depth);
        }

        notches.push(ModalNotch {
            freq_hz: cand.freq_hz,
            t60_s: cand.t60_s,
            q_mode,
            q_biquad,
            seat_excess_p25_db: seat_excess,
            depth_db: depth,
            predicted_t60_new_s,
        });
    }

    Ok(ModalEqResult {
        notches,
        notches_db,
    })
}
