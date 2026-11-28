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
    /// Power-averaged magnitude response in dB: `10 * log10(mean_m |H_m(f)|^2)`.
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

    let mut power_avg_db = Vec::with_capacity(n);
    let mut spread_db = Vec::with_capacity(n);
    let mut std_db = Vec::with_capacity(n);
    let mut position_dependent_mask = Vec::with_capacity(n);

    for bin in 0..n {
        let mut sum_power = 0.0_f64;
        let mut sum_db = 0.0_f64;
        let mut min_db = f64::INFINITY;
        let mut max_db = f64::NEG_INFINITY;

        for curve in position_mags_db {
            let db = curve[bin];
            if !db.is_finite() {
                return Err(format!("non-finite magnitude at bin {bin}"));
            }
            sum_power += db_to_power(db);
            sum_db += db;
            min_db = min_db.min(db);
            max_db = max_db.max(db);
        }

        let avg_db = power_to_db(sum_power * inv_m);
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
