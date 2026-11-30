// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Multi-position spatial power averaging and position-variance spread mapping (C2 & C4).

use crate::analysis::{db_to_power, power_to_db};

/// Default position-spread threshold (dB) above which a dip is flagged as position-dependent (C4).
pub const DEFAULT_SPATIAL_NULL_SPREAD_DB: f64 = 6.0;

/// Result of combining one or more mic-position magnitude curves on a shared frequency grid.
#[derive(Debug, Clone)]
pub struct SpatialAverage {
    pub freqs_hz: Vec<f64>,
    /// Power-averaged magnitude response in dB: uniform `10 * log10(mean_m |H_m(f)|^2)` when
    /// coordinates are absent, or Gaussian distance-weighted around `listener_m` when 3D position
    /// coordinates are provided (while `spread_db` and `std_db` remain unweighted across all positions).
    pub power_avg_db: Vec<f64>,
    /// Peak-to-trough spread across positions in dB (`max_m - min_m`, `0.0` for single position).
    pub spread_db: Vec<f64>,
    /// Standard deviation across positions in dB (`0.0` for single position).
    pub std_db: Vec<f64>,
    /// True where `spread_db[i] > spread_threshold_db` (position-dependent null guard, C4).
    pub position_dependent_mask: Vec<bool>,
    /// Number of positions combined.
    pub position_count: usize,
}

/// Power-average `1..M` magnitude curves (in dB) sampled on a shared `freqs_hz` grid, and
/// compute per-bin spread and the C4 position-dependent null mask.
pub fn spatial_power_average(
    freqs_hz: &[f64],
    position_mags_db: &[&[f64]],
    spread_threshold_db: f64,
) -> Result<SpatialAverage, String> {
    spatial_power_average_weighted(freqs_hz, position_mags_db, &[], None, spread_threshold_db)
}

/// Distance-weighted multi-position spatial power average (Issue #8, Workstream C).
///
/// When `listener_m` and per-position 3D coordinates `positions_m` are provided, measurements
/// closer to the listening seat receive higher Gaussian weight `exp(-d^2 / (2 * 0.40^2))`
/// (floored at `0.15` so off-seat probes still anchor spatial robustness), while `spread_db` and
/// `position_dependent_mask` continue to capture full peak-to-trough spread across all positions.
/// Falls back cleanly to uniform power averaging when coordinates are absent.
pub fn spatial_power_average_weighted(
    freqs_hz: &[f64],
    position_mags_db: &[&[f64]],
    positions_m: &[Option<[f64; 3]>],
    listener_m: Option<[f64; 3]>,
    spread_threshold_db: f64,
) -> Result<SpatialAverage, String> {
    if freqs_hz.is_empty() {
        return Err("spatial_power_average requires non-empty freqs_hz".to_string());
    }
    if position_mags_db.is_empty() {
        return Err("spatial_power_average requires at least 1 measurement position".to_string());
    }
    let n = freqs_hz.len();
    for (i, curve) in position_mags_db.iter().enumerate() {
        if curve.len() != n {
            return Err(format!(
                "spatial_power_average position {i} length {} does not match freqs_hz length {n}",
                curve.len()
            ));
        }
    }

    let m = position_mags_db.len();
    let inv_m = 1.0 / (m as f64);

    // Compute normalized spatial weights when listener + coordinates are available.
    let mut weights = vec![inv_m; m];
    if let Some(lpos) = listener_m
        && positions_m.len() == m
        && positions_m.iter().filter(|p| p.is_some()).count() >= 2
    {
        const SIGMA_M: f64 = 0.40;
        let two_sig2 = 2.0 * SIGMA_M * SIGMA_M;
        let mut raw_w = Vec::with_capacity(m);
        for p_opt in positions_m {
            let w = match p_opt {
                Some(p) => {
                    let dx = p[0] - lpos[0];
                    let dy = p[1] - lpos[1];
                    let dz = p[2] - lpos[2];
                    let d2 = dx * dx + dy * dy + dz * dz;
                    (-d2 / two_sig2).exp().max(0.15)
                }
                None => 0.15,
            };
            raw_w.push(w);
        }
        let sum_w: f64 = raw_w.iter().sum();
        if sum_w > 1e-12 {
            for (dst, w) in weights.iter_mut().zip(raw_w) {
                *dst = w / sum_w;
            }
        }
    }

    let mut power_avg_db = Vec::with_capacity(n);
    let mut spread_db = Vec::with_capacity(n);
    let mut std_db = Vec::with_capacity(n);
    let mut position_dependent_mask = Vec::with_capacity(n);

    for bin in 0..n {
        let mut sum_power = 0.0_f64;
        let mut sum_db = 0.0_f64;
        let mut min_db = f64::INFINITY;
        let mut max_db = f64::NEG_INFINITY;

        for (k, curve) in position_mags_db.iter().enumerate() {
            let db = curve[bin];
            if !db.is_finite() {
                return Err(format!("non-finite magnitude at bin {bin}"));
            }
            sum_power += weights[k] * db_to_power(db);
            sum_db += db;
            min_db = min_db.min(db);
            max_db = max_db.max(db);
        }

        let avg_db = power_to_db(sum_power);
        let spread = if m > 1 { max_db - min_db } else { 0.0 };
        let mean_db = sum_db * inv_m;
        // Unbiased sample standard deviation (divide by M - 1, AN12).
        let variance = if m > 1 {
            position_mags_db
                .iter()
                .map(|c| {
                    let d = c[bin] - mean_db;
                    d * d
                })
                .sum::<f64>()
                / ((m - 1) as f64)
        } else {
            0.0
        };

        power_avg_db.push(avg_db);
        spread_db.push(spread);
        std_db.push(variance.sqrt());
        position_dependent_mask.push(m > 1 && spread > spread_threshold_db);
    }

    Ok(SpatialAverage {
        freqs_hz: freqs_hz.to_vec(),
        power_avg_db,
        spread_db,
        std_db,
        position_dependent_mask,
        position_count: m,
    })
}
