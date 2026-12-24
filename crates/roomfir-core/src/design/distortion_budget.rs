// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Worst-seat, level-aware distortion boost budgeting and LF excursion proxy (`FIR-8`, §8).
//!
//! Models harmonic growth under boost as `Hn_dBc'(f) = Hn_dBc(f) + (n - 1) * G(f)` and scales
//! calibrated sweep measurements to `listening_level_db_spl` assuming `Hn ∝ L^n` (`+(n - 1)` dB
//! per dB of level increase). Combines `B_dist(f)` and the excursion proxy `B_exc(f)` smoothly
//! with `target.max_boost_cap_db` via `soft_min_nonneg`.

use crate::analysis::LogFreqGrid;
use crate::analysis::harmonics::{
    HARMONIC_SENTINEL_DBC, HarmonicConfig, per_order_dbc_on_grid, sweep_reference_spl_db,
};
use crate::analysis::smoothing::smooth_db_hann;
use crate::design::kirkeby::{SOFT_LIMIT_POWER, soft_min_nonneg};
use crate::io::HarmonicDistortion;
use crate::target::AdaptiveTarget;

/// Finite ceiling (dB) substituted for unconstrained (`INFINITY`) distortion/excursion boost caps
/// so callers never pass `INFINITY` to `soft_min_nonneg`.
pub const DIST_CAP_CEIL_DB: f64 = 30.0;

/// Safety clamp (dB) on the magnitude of sweep-to-listening SPL scaling.
pub const MAX_LEVEL_DELTA_DB: f64 = 30.0;

/// Maximum permitted post-correction harmonic level `L_n` in dBc for harmonic order `order` (§8.3).
#[inline]
pub fn distortion_order_limit_dbc(order: usize) -> f64 {
    match order {
        2 => -30.0,
        3 => -40.0,
        n if n >= 4 => -50.0,
        _ => f64::INFINITY,
    }
}

/// Predicted post-correction harmonic distortion level in dBc given gain `gain_db` at the
/// fundamental (`Hn_dBc'(f) = Hn_dBc(f) + (n - 1) * G(f)`, §8.2).
#[inline]
pub fn predicted_harmonic_dbc(hn_dbc: f64, order: usize, gain_db: f64) -> f64 {
    if order < 2 {
        return hn_dbc;
    }
    hn_dbc + ((order - 1) as f64) * gain_db
}

/// Maximum positive boost (dB) keeping every valid harmonic order within its limit `L_n`:
/// `B_dist = min_n (L_n - Hn_dBc) / (n - 1)`, clamped `>= 0.0` (cuts always reduce distortion).
/// Returns `f64::INFINITY` when no valid order (`order >= 2`, finite `dbc > -119.5`) is present.
pub fn distortion_boost_cap_db(orders_dbc: &[(usize, f64)]) -> f64 {
    let mut cap = f64::INFINITY;
    let mut any = false;
    for &(order, dbc) in orders_dbc {
        if order < 2 || !dbc.is_finite() || dbc <= -119.5 {
            continue;
        }
        let lim = distortion_order_limit_dbc(order);
        let allowed = ((lim - dbc) / ((order - 1) as f64)).max(0.0);
        cap = cap.min(allowed);
        any = true;
    }
    if any { cap } else { f64::INFINITY }
}

/// Worst-seat, optionally level-scaled per-order harmonic distortion curves on a [`LogFreqGrid`].
#[derive(Debug, Clone)]
pub struct WorstSeatDistortion {
    pub freqs_hz: Vec<f64>,
    /// Level-scaled worst-seat harmonic curves in dBc (`index 0` = H2, `1` = H3, ...).
    /// [`HARMONIC_SENTINEL_DBC`] marks bins without valid data.
    pub orders_dbc: Vec<Vec<f64>>,
    /// Number of active seats contributing distortion data.
    pub seats: usize,
    /// Mean calibrated sweep reference SPL (dB SPL) across seats that carried SPL calibration.
    pub sweep_ref_spl_db: Option<f64>,
    pub listening_level_db_spl: Option<f64>,
    pub level_scaling_applied: bool,
}

/// Aggregate harmonic distortion across all active seats by taking the worst seat (max dBc) per
/// order and frequency bin, optionally scaling calibrated seats to `listening_level_db_spl`.
pub fn worst_seat_distortion(
    dists: &[&HarmonicDistortion],
    grid: &LogFreqGrid,
    cfg: &HarmonicConfig,
    listening_level_db_spl: Option<f64>,
) -> Result<Option<WorstSeatDistortion>, String> {
    if dists.is_empty() {
        return Ok(None);
    }

    let n = grid.len();
    let mut orders_dbc: Vec<Vec<f64>> = Vec::new();
    let mut ref_sum = 0.0_f64;
    let mut ref_count = 0usize;
    let mut level_scaling_applied = false;

    for dist in dists {
        let per_order = per_order_dbc_on_grid(dist, grid, cfg)?;
        let seat_ref = sweep_reference_spl_db(dist);
        if let Some(sr) = seat_ref {
            ref_sum += sr;
            ref_count += 1;
        }
        let delta = match (listening_level_db_spl, seat_ref) {
            (Some(target_spl), Some(sr)) => {
                (target_spl - sr).clamp(-MAX_LEVEL_DELTA_DB, MAX_LEVEL_DELTA_DB)
            }
            _ => 0.0,
        };
        if delta != 0.0 {
            level_scaling_applied = true;
        }

        if per_order.len() > orders_dbc.len() {
            orders_dbc.resize_with(per_order.len(), || vec![HARMONIC_SENTINEL_DBC; n]);
        }
        for (slot, seat_curve) in per_order.into_iter().enumerate() {
            let order = slot + 2;
            let dst = &mut orders_dbc[slot];
            for i in 0..n {
                let raw = seat_curve[i];
                if !raw.is_finite() || raw <= -119.5 {
                    continue;
                }
                let scaled = if delta != 0.0 {
                    (raw + ((order - 1) as f64) * delta).max(HARMONIC_SENTINEL_DBC)
                } else {
                    raw
                };
                if scaled > dst[i] {
                    dst[i] = scaled;
                }
            }
        }
    }

    let sweep_ref_spl_db = (ref_count > 0).then_some(ref_sum / (ref_count as f64));
    Ok(Some(WorstSeatDistortion {
        freqs_hz: grid.freqs_hz.clone(),
        orders_dbc,
        seats: dists.len(),
        sweep_ref_spl_db,
        listening_level_db_spl,
        level_scaling_applied,
    }))
}

/// Evaluate the raw per-bin distortion boost cap `B_dist(f)` in dB, mapping unconstrained bins
/// to [`DIST_CAP_CEIL_DB`] and clamping to `[0.0, DIST_CAP_CEIL_DB]`.
pub fn distortion_boost_cap_curve(w: &WorstSeatDistortion) -> Vec<f64> {
    let n = w.freqs_hz.len();
    let mut out = Vec::with_capacity(n);
    let mut scratch = Vec::with_capacity(w.orders_dbc.len());
    for i in 0..n {
        scratch.clear();
        for (slot, curve) in w.orders_dbc.iter().enumerate() {
            if let Some(&dbc) = curve.get(i) {
                scratch.push((slot + 2, dbc));
            }
        }
        let cap = distortion_boost_cap_db(&scratch);
        let mapped = if cap.is_finite() {
            cap.clamp(0.0, DIST_CAP_CEIL_DB)
        } else {
            DIST_CAP_CEIL_DB
        };
        out.push(mapped);
    }
    out
}

/// Smooth a distortion boost cap curve conservatively via `±1/6` oct sliding-min erosion followed
/// by a `1/3`-oct total-support Hann window so narrow distortion spikes are never lifted above
/// their raw cap.
pub fn smooth_distortion_cap(freqs_hz: &[f64], raw: &[f64]) -> Vec<f64> {
    let n = freqs_hz.len().min(raw.len());
    if n == 0 {
        return Vec::new();
    }
    let log2_f: Vec<f64> = freqs_hz[..n].iter().map(|&f| f.max(1e-6).log2()).collect();
    let half_w = 1.0 / 6.0;
    let mut eroded = Vec::with_capacity(n);
    for i in 0..n {
        let c = log2_f[i];
        let lo = log2_f.partition_point(|&lf| lf < c - half_w);
        let hi = log2_f.partition_point(|&lf| lf <= c + half_w);
        let mut min_v = raw[i].clamp(0.0, DIST_CAP_CEIL_DB);
        for &v in &raw[lo..hi] {
            let clamped = if v.is_finite() {
                v.clamp(0.0, DIST_CAP_CEIL_DB)
            } else {
                DIST_CAP_CEIL_DB
            };
            if clamped < min_v {
                min_v = clamped;
            }
        }
        eroded.push(min_v);
    }
    let mut sm = smooth_db_hann(&freqs_hz[..n], &eroded, 1.0 / 3.0);
    for v in &mut sm {
        *v = if v.is_finite() {
            v.clamp(0.0, DIST_CAP_CEIL_DB)
        } else {
            DIST_CAP_CEIL_DB
        };
    }
    sm
}

/// Combine smoothed `B_dist(f)` into `target.max_boost_cap_db` via `soft_min_nonneg`.
/// Leaves unconstrained bins bit-exact and returns the count of bins reduced by `> 0.05` dB.
pub fn apply_distortion_boost_cap(
    freqs_hz: &[f64],
    w: &WorstSeatDistortion,
    target: &mut AdaptiveTarget,
) -> usize {
    let n = freqs_hz.len();
    if target.max_boost_cap_db.len() != n || w.freqs_hz.len() != n {
        return 0;
    }
    let raw = distortion_boost_cap_curve(w);
    let sm = smooth_distortion_cap(freqs_hz, &raw);
    let mut capped = 0usize;
    for i in 0..n {
        if sm[i] < DIST_CAP_CEIL_DB - 1e-9 {
            let old = target.max_boost_cap_db[i];
            let new = soft_min_nonneg(old, sm[i], SOFT_LIMIT_POWER);
            target.max_boost_cap_db[i] = new;
            if old - new > 0.05 {
                capped += 1;
            }
        }
    }
    capped
}

/// Low-frequency excursion proxy boost cap `B_exc(f)` (dB, §8.4):
/// `max(0, 40 * log10(f / f_corner))` for sealed 2nd-order systems, with effective corner
/// `max(f_corner_hz, 1.2 * f_port)` when `port_tuning_hz` is set (zero boost below `1.2 * f_port`).
pub fn excursion_boost_cap_db(f_hz: f64, f_corner_hz: f64, port_tuning_hz: Option<f64>) -> f64 {
    let fc = f_corner_hz.max(port_tuning_hz.map_or(0.0, |fp| 1.2 * fp));
    if !f_hz.is_finite() || f_hz <= 0.0 || !fc.is_finite() || fc <= 0.0 || f_hz <= fc {
        return 0.0;
    }
    (40.0 * (f_hz / fc).log10()).max(0.0)
}

/// Combine the LF excursion proxy `B_exc(f)` into `target.max_boost_cap_db` via `soft_min_nonneg`
/// wherever `B_exc(f) < DIST_CAP_CEIL_DB`. Returns the count of bins reduced by `> 0.05` dB.
pub fn apply_excursion_boost_cap(
    freqs_hz: &[f64],
    target: &mut AdaptiveTarget,
    port_tuning_hz: Option<f64>,
) -> usize {
    let n = freqs_hz.len();
    if target.max_boost_cap_db.len() != n {
        return 0;
    }
    let fc = target.lf_rolloff_hz;
    let mut capped = 0usize;
    for i in 0..n {
        let b_exc = excursion_boost_cap_db(freqs_hz[i], fc, port_tuning_hz);
        if b_exc < DIST_CAP_CEIL_DB {
            let old = target.max_boost_cap_db[i];
            let new = soft_min_nonneg(old, b_exc, SOFT_LIMIT_POWER);
            target.max_boost_cap_db[i] = new;
            if old - new > 0.05 {
                capped += 1;
            }
        }
    }
    capped
}
