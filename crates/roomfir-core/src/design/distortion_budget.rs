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

/// Enclosure low-frequency alignment model for excursion boost capping and F3↔F6 conversion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LfAlignment {
    /// Closed-box (sealed) 2nd-order system parameterized by pole resonance `f0_hz` and `Q`.
    Sealed { f0_hz: f64, q: f64 },
    /// Vented (ported) 4th-order system parameterized by port tuning `fb_hz` and `-3 dB` corner `f3_hz`.
    Vented { fb_hz: f64, f3_hz: f64 },
}

/// Unique positive normalized frequency `x = f / f0` where `|HP2(x, Q)|^2 = mag2` (`0 < mag2 < 1`).
fn hp2_x_at_mag2(mag2: f64, q: f64) -> f64 {
    let q_safe = if q.is_finite() && q > 0.0 {
        q
    } else {
        std::f64::consts::FRAC_1_SQRT_2
    };
    let a = 1.0 - mag2;
    let b = mag2 * (2.0 - 1.0 / (q_safe * q_safe));
    let disc = (b * b + 4.0 * a * mag2).max(0.0);
    let u = ((-b + disc.sqrt()) / (2.0 * a)).max(1e-12);
    u.sqrt()
}

/// Ratio `F3 / F6` for a 2nd-order high-pass system with quality factor `q`
/// (`Q=0.7071` → `1.3161`, `Q=0.5` → `1.5538`, `Q=1.0` → `1.1930`).
pub fn hp2_f3_over_f6(q: f64) -> f64 {
    let x_f3 = hp2_x_at_mag2(0.5, q);
    let x_f6 = hp2_x_at_mag2(0.25, q);
    x_f3 / x_f6
}

/// Convert a datasheet `-3 dB` (`F3`) corner to the `-6 dB` (`F6`) point according to alignment.
pub fn f6_from_f3(f3_hz: f64, alignment: &LfAlignment) -> f64 {
    match *alignment {
        LfAlignment::Sealed { q, .. } => f3_hz / hp2_f3_over_f6(q),
        LfAlignment::Vented { .. } => f3_hz / 1.146,
    }
}

/// Recover the sealed 2nd-order resonance `f0` from its `-6 dB` (`F6`) point and quality factor `q`
/// (exact `F6 * 3^(1/4)` for Butterworth `Q = 1/sqrt(2)`).
pub fn f0_from_f6_sealed(f6_hz: f64, q: f64) -> f64 {
    f6_hz / hp2_x_at_mag2(0.25, q)
}

/// Maximum LF boost (dB) such that boosted cone excursion stays at or below unboosted excursion
/// at the reference point (sealed: at `f0`; vented: at the above-`fb` excursion peak `~1.5 * fb`).
///
/// Pure relative proxy; absolute Xmax and playback level live in the headroom budget.
pub fn excursion_boost_cap_db_for_alignment(f_hz: f64, alignment: &LfAlignment) -> f64 {
    if !f_hz.is_finite() || f_hz <= 0.0 {
        return 0.0;
    }
    match *alignment {
        LfAlignment::Sealed { f0_hz, q } => {
            if !f0_hz.is_finite() || f0_hz <= 0.0 || !q.is_finite() || q <= 0.0 {
                return 0.0;
            }
            let x2 = (f_hz / f0_hz).powi(2);
            // |X(f0)| / |X(f)| for X ∝ 1 / (1 - x² + j·x/Q), where |X(f0)| = Q.
            let mag2 = q * q * ((1.0 - x2).powi(2) + x2 / (q * q));
            (10.0 * mag2.log10()).max(0.0)
        }
        LfAlignment::Vented { fb_hz, f3_hz } => {
            if !fb_hz.is_finite() || fb_hz <= 0.0 {
                return 0.0;
            }
            let f3_safe = if f3_hz.is_finite() && f3_hz > 0.0 {
                f3_hz
            } else {
                0.0
            };
            let fref = (1.5 * fb_hz).max(f3_safe);
            if f_hz <= fref {
                0.0
            } else {
                (40.0 * (f_hz / fref).log10() - 3.0).max(0.0)
            }
        }
    }
}

/// Low-frequency excursion proxy boost cap `B_exc(f)` (dB) parameterized by resonance `f0` / `F3`
/// (NOT `F6`) and optional vented port tuning `port_tuning_hz`.
///
/// Delegates to [`excursion_boost_cap_db_for_alignment`] using Butterworth `Q = 1/sqrt(2)` when
/// sealed, or the 4th-order vented cap (`0 dB` below `max(1.5 * fb, f3)`) when `port_tuning_hz` is set.
pub fn excursion_boost_cap_db(f_hz: f64, f_corner_hz: f64, port_tuning_hz: Option<f64>) -> f64 {
    let alignment = match port_tuning_hz {
        Some(fb) => LfAlignment::Vented {
            fb_hz: fb,
            f3_hz: f_corner_hz,
        },
        None => LfAlignment::Sealed {
            f0_hz: f_corner_hz,
            q: std::f64::consts::FRAC_1_SQRT_2,
        },
    };
    excursion_boost_cap_db_for_alignment(f_hz, &alignment)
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
    let alignment = match port_tuning_hz {
        Some(fb) => LfAlignment::Vented {
            fb_hz: fb,
            f3_hz: target.lf_f0_hz.unwrap_or(target.lf_rolloff_hz * 1.146),
        },
        None => {
            let q = if target.lf_q.is_finite() && target.lf_q > 0.0 {
                target.lf_q
            } else {
                std::f64::consts::FRAC_1_SQRT_2
            };
            let f0 = target
                .lf_f0_hz
                .unwrap_or_else(|| f0_from_f6_sealed(target.lf_rolloff_hz, q));
            LfAlignment::Sealed { f0_hz: f0, q }
        }
    };
    let mut capped = 0usize;
    for i in 0..n {
        let b_exc = excursion_boost_cap_db_for_alignment(freqs_hz[i], &alignment);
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
