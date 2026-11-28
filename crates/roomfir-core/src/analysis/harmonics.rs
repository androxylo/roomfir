// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Perceptually weighted harmonic distortion analyzer (H2..H9 / THD from REW `DistortionData`).
//!
//! Higher-order and odd harmonics (H3, H5, H4+) carry higher annoyance weights than benign H2,
//! weighted gently by human presence-band sensitivity (1–5 kHz) and guarded against room noise.

use crate::analysis::decay::local_log_median;
use crate::analysis::{LogFreqGrid, db_to_power, interp_log_freq, power_to_db};
use crate::io::HarmonicDistortion;

/// Parameters controlling perceptually weighted harmonic distortion analysis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HarmonicConfig {
    /// Minimum margin above `noise_floor_spl_db` (dB) required to trust a harmonic bin (default `6.0`).
    pub min_snr_above_noise_db: f64,
    /// Weighted harmonic level (dBc) where annoyance penalty starts (default `-45.0` dBc ≈ 0.56%).
    pub threshold_weighted_dbc: f64,
    /// Weighted harmonic level (dBc) mapping to full severity `1.0` (default `-25.0` dBc ≈ 5.6%).
    pub full_severity_weighted_dbc: f64,
    /// Local spike above 1-octave median (dB) that also triggers annoyance even below absolute threshold (default `8.0`).
    pub local_spike_db: f64,
    /// Lower frequency bound (Hz) for annoyance scoring (sub-bass harmonics are normal/handled by LF guard, default `40.0`).
    pub min_freq_hz: f64,
    /// Upper frequency bound (Hz) where harmonics stay audible (above 10 kHz, H2 >= 20 kHz, default `10_000.0`).
    pub max_freq_hz: f64,
}

impl Default for HarmonicConfig {
    fn default() -> Self {
        Self {
            min_snr_above_noise_db: 6.0,
            threshold_weighted_dbc: -45.0,
            full_severity_weighted_dbc: -25.0,
            local_spike_db: 8.0,
            min_freq_hz: 40.0,
            max_freq_hz: 10_000.0,
        }
    }
}

/// A detected frequency band with elevated or perceptually annoying harmonic distortion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HarmonicPeak {
    pub freq_hz: f64,
    pub thd_percent: f64,
    pub h2_dbc: f64,
    pub h3_dbc: f64,
    pub weighted_dbc: f64,
    pub excess_db: f64,
    pub score_01: f64,
}

/// Frequency-resolved harmonic distortion analysis mapped onto a [`LogFreqGrid`].
#[derive(Debug, Clone)]
pub struct HarmonicAnalysis {
    pub freqs_hz: Vec<f64>,
    pub thd_dbc: Vec<f64>,
    pub h2_dbc: Vec<f64>,
    pub h3_dbc: Vec<f64>,
    pub weighted_dbc: Vec<f64>,
    pub local_excess_db: Vec<f64>,
    pub annoyance_score_01: Vec<f64>,
    pub peaks: Vec<HarmonicPeak>,
}

/// Perceptual amplitude weight for harmonic order `k` (`k >= 2`):
/// benign H2 = `0.7`, odd H3 = `2.0`, H4 = `2.2`, H5+ = `3.0` (inspired by Geddes `Gm` order weighting).
#[inline]
fn harmonic_order_weight(order: usize) -> f64 {
    match order {
        2 => 0.7,
        3 => 2.0,
        4 => 2.2,
        _ => 3.0,
    }
}

/// Mild ear-canal / presence-band sensitivity boost (in dB) peaking around `2.5 kHz`.
#[inline]
fn presence_weight_db(freq_hz: f64) -> f64 {
    let oct_from_2k5 = (freq_hz.max(20.0) / 2_500.0).log2();
    3.0 * (-0.5 * (oct_from_2k5 / 1.1).powi(2)).exp()
}

/// Analyze REW `HarmonicDistortion` data and compute perceptually weighted annoyance scores.
pub fn analyze_harmonics(
    dist: &HarmonicDistortion,
    grid: &LogFreqGrid,
    cfg: &HarmonicConfig,
) -> Result<HarmonicAnalysis, String> {
    if dist.freqs_hz.len() < 2 {
        return Err("harmonic analysis requires at least 2 frequency bins".to_string());
    }
    let m = dist.freqs_hz.len();
    let mut raw_thd = vec![-120.0_f64; m];
    let mut raw_h2 = vec![-120.0_f64; m];
    let mut raw_h3 = vec![-120.0_f64; m];
    let mut raw_weighted = vec![-120.0_f64; m];

    for i in 0..m {
        let f_hz = dist.freqs_hz[i];
        let fund = *dist.fundamental_spl_db.get(i).unwrap_or(&f64::NAN);
        let nf = *dist.noise_floor_spl_db.get(i).unwrap_or(&-200.0);
        if !fund.is_finite() {
            continue;
        }

        let mut thd_pow = 0.0_f64;
        let mut weighted_pow = 0.0_f64;

        for (slot_idx, h_curve) in dist.harmonics_spl_db.iter().enumerate() {
            let order = slot_idx + 2;
            let Some(&h_spl) = h_curve.get(i) else {
                continue;
            };
            if !h_spl.is_finite() || h_spl <= -200.0 {
                continue;
            }
            // Ignore harmonics buried in ambient room noise floor.
            if h_spl < nf + cfg.min_snr_above_noise_db {
                continue;
            }
            // Ignore harmonics whose frequency falls above 20 kHz (inaudible ultrasonic).
            if f_hz * (order as f64) > 20_500.0 {
                continue;
            }

            let dbc = h_spl - fund;
            if order == 2 {
                raw_h2[i] = dbc;
            } else if order == 3 {
                raw_h3[i] = dbc;
            }

            let p = db_to_power(dbc);
            thd_pow += p;
            let w = harmonic_order_weight(order);
            weighted_pow += p * (w * w);
        }

        if thd_pow > 0.0 {
            raw_thd[i] = power_to_db(thd_pow);
        }
        if weighted_pow > 0.0 {
            raw_weighted[i] = power_to_db(weighted_pow) + presence_weight_db(f_hz);
        }
    }

    let thd_dbc = interp_log_freq(&dist.freqs_hz, &raw_thd, &grid.freqs_hz);
    let h2_dbc = interp_log_freq(&dist.freqs_hz, &raw_h2, &grid.freqs_hz);
    let h3_dbc = interp_log_freq(&dist.freqs_hz, &raw_h3, &grid.freqs_hz);
    let weighted_dbc = interp_log_freq(&dist.freqs_hz, &raw_weighted, &grid.freqs_hz);

    // Floor empty/sub-noise bins at (threshold - 15 dB) when computing local baseline so silent
    // neighborhoods never inflate a modest distortion bump into an artificial +70 dB spike.
    let baseline_floor = cfg.threshold_weighted_dbc - 15.0;
    let floored_weighted: Vec<f64> = weighted_dbc
        .iter()
        .map(|&v| v.max(baseline_floor))
        .collect();
    let baseline = local_log_median(&grid.freqs_hz, &floored_weighted, 0.75);
    let n = grid.len();
    let mut local_excess_db = Vec::with_capacity(n);
    let mut annoyance_score_01 = Vec::with_capacity(n);

    let abs_span = (cfg.full_severity_weighted_dbc - cfg.threshold_weighted_dbc).max(1.0);
    for i in 0..n {
        let f = grid.freqs_hz[i];
        let loc_ex = (weighted_dbc[i] - baseline[i]).max(0.0);
        local_excess_db.push(loc_ex);

        if f < cfg.min_freq_hz || f > cfg.max_freq_hz || weighted_dbc[i] <= -110.0 {
            annoyance_score_01.push(0.0);
            continue;
        }

        let abs_score = ((weighted_dbc[i] - cfg.threshold_weighted_dbc) / abs_span).clamp(0.0, 1.0);
        let spike_score = if weighted_dbc[i] > cfg.threshold_weighted_dbc - 6.0
            && loc_ex > cfg.local_spike_db
        {
            ((loc_ex - cfg.local_spike_db) / 20.0).clamp(0.0, 0.35)
        } else {
            0.0
        };
        annoyance_score_01.push(abs_score.max(spike_score));
    }

    let peaks = extract_harmonic_peaks(
        &grid.freqs_hz,
        &thd_dbc,
        &h2_dbc,
        &h3_dbc,
        &weighted_dbc,
        &local_excess_db,
        &annoyance_score_01,
    );

    Ok(HarmonicAnalysis {
        freqs_hz: grid.freqs_hz.clone(),
        thd_dbc,
        h2_dbc,
        h3_dbc,
        weighted_dbc,
        local_excess_db,
        annoyance_score_01,
        peaks,
    })
}

fn extract_harmonic_peaks(
    freqs_hz: &[f64],
    thd_dbc: &[f64],
    h2_dbc: &[f64],
    h3_dbc: &[f64],
    weighted_dbc: &[f64],
    local_excess_db: &[f64],
    score_01: &[f64],
) -> Vec<HarmonicPeak> {
    let n = freqs_hz.len();
    let mut candidates = Vec::new();
    for i in 1..n.saturating_sub(1) {
        if score_01[i] > 0.05 && score_01[i] >= score_01[i - 1] && score_01[i] >= score_01[i + 1] {
            candidates.push(HarmonicPeak {
                freq_hz: freqs_hz[i],
                thd_percent: 100.0 * 10.0_f64.powf(thd_dbc[i] / 20.0),
                h2_dbc: h2_dbc[i],
                h3_dbc: h3_dbc[i],
                weighted_dbc: weighted_dbc[i],
                excess_db: local_excess_db[i],
                score_01: score_01[i],
            });
        }
    }
    candidates.sort_by(|a, b| {
        b.score_01
            .total_cmp(&a.score_01)
            .then_with(|| b.weighted_dbc.total_cmp(&a.weighted_dbc))
    });

    let mut merged: Vec<HarmonicPeak> = Vec::new();
    for p in candidates {
        let too_close = merged
            .iter()
            .any(|m| (p.freq_hz / m.freq_hz).log2().abs() < 1.0 / 4.0);
        if !too_close {
            merged.push(p);
        }
    }
    merged
}
