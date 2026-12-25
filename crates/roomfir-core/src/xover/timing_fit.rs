// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Minimum-phase + relative delay (`τ`) fitting for no-timing-reference USB mic measurements
//! (§6.3, Decision D1).

use std::collections::BTreeMap;
use std::f64::consts::PI;

use realfft::num_complex::Complex64;
use serde::{Deserialize, Serialize};

use crate::analysis::interp_log_freq;
use crate::min_phase_log_spectrum_from_log_mag;
use crate::xover::schema::{CurvesTable, Polarity, Side, XoProject};
use crate::xover::store::{ProjectLock, XoProjectStore, atomic_write_str};

/// Speed of sound in air at room temperature (m/s).
pub const SPEED_OF_SOUND_M_S: f64 = 343.0;

/// Threshold beyond which a fitted `τ` jump signals mic/speaker movement (`position_drift`, §6.3).
pub const POSITION_DRIFT_THRESHOLD_MS: f64 = 0.02;

/// Result of fitting relative delay `τ` (and level drift `g`) between two solo curves against
/// measured `S` and optional `N` (§6.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimingFitResult {
    /// Relative delay of way `b` relative to way `a` in milliseconds (`Hb = p·g·|Mb|·e^{jφmin,b}·e^{-jωτ}`).
    pub tau_ms: f64,
    /// Equivalent acoustic offset `τ * c` in mm.
    pub acoustic_offset_mm: f64,
    /// Fitted level drift term `g` in dB (clamped to ±0.5 dB).
    pub level_drift_db: f64,
    /// Weighted RMS fit residual in dB across the crossover band.
    pub residual_rms_db: f64,
    /// Second derivative / curvature proxy (higher = sharper, more confident minimum).
    pub confidence_curvature: f64,
    /// Geometric prior delay in ms if baffle positions & acoustic depths were available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometric_prior_ms: Option<f64>,
    /// True if multiple cycle-aliased minima tied without a geometric prior to resolve them.
    pub ambiguous: bool,
    /// True if `|tau_ms - prev_tau_ms| > 0.02 ms` against a previously stored fit (§6.3).
    pub position_drift_detected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_tau_ms: Option<f64>,
}

/// Persisted table of fitted delays per `(side, crossover, position)` in `drivers/timing_fits.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StoredTimingFits {
    #[serde(default)]
    pub entries: BTreeMap<String, StoredTimingFitEntry>,
    /// Append-only history of accepted and drifted timing fits for traceability (C3-7).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<StoredTimingFitEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredTimingFitEntry {
    pub side: Side,
    pub crossover: String,
    pub position: String,
    pub tau_ms: f64,
    pub acoustic_offset_mm: f64,
    pub residual_rms_db: f64,
    pub state_id: String,
}

impl StoredTimingFits {
    pub fn key(side: Side, crossover: &str, position: &str) -> String {
        format!("{}:{crossover}:{position}", side.as_str())
    }
}

/// Compute the geometric prior delay `τ_prior` (seconds) of way `b` relative to way `a` from
/// `project.yaml` driver coordinates (`baffle_position_mm`, `acoustic_depth_mm`) and mic
/// `distance_m` / `axis` (§6.3).
pub fn geometric_prior_delay_s(
    project: &XoProject,
    way_a: &str,
    way_b: &str,
    position_id: &str,
) -> Option<f64> {
    let da = project.drivers.get(way_a)?;
    let db = project.drivers.get(way_b)?;
    let depth_a_m = da.acoustic_depth_mm? * 1e-3;
    let depth_b_m = db.acoustic_depth_mm? * 1e-3;

    // Include geometric parallax if baffle positions and mic distance are known
    let dist_diff_m = if let (Some(pa), Some(pb), Some(pos)) = (
        da.baffle_position_mm,
        db.baffle_position_mm,
        project.measurement.positions.get(position_id),
    ) && let Some(mic_z_m) = pos.distance_m
    {
        let (mic_x, mic_y) = match pos.axis.as_deref() {
            Some(ax) if ax == way_a => (pa.x * 1e-3, pa.y * 1e-3),
            Some(ax) if ax == way_b => (pb.x * 1e-3, pb.y * 1e-3),
            _ => (0.5 * (pa.x + pb.x) * 1e-3, 0.5 * (pa.y + pb.y) * 1e-3),
        };
        let ra = ((pa.x * 1e-3 - mic_x).powi(2)
            + (pa.y * 1e-3 - mic_y).powi(2)
            + (mic_z_m + depth_a_m).powi(2))
        .sqrt();
        let rb = ((pb.x * 1e-3 - mic_x).powi(2)
            + (pb.y * 1e-3 - mic_y).powi(2)
            + (mic_z_m + depth_b_m).powi(2))
        .sqrt();
        rb - ra
    } else {
        depth_b_m - depth_a_m
    };

    Some(dist_diff_m / SPEED_OF_SOUND_M_S)
}

/// Fit relative delay `τ` (way `b` relative to way `a`) and level drift `g` (±0.5 dB) from
/// solo curves `curves_a`, `curves_b` and measured `sum_curves` (+ optional `null_curves`) (§6.3).
///
/// - `relative_polarity`: effective polarity sign of `b` relative to `a` in `sum_curves` (`Normal` = `+1`, `Inverted` = `-1`).
/// - `target_xo_hz`: nominal crossover center frequency (search band = `[fx/2 .. 2*fx]`).
/// - `search_half_span_s`: half-width of the 1-D delay search window (e.g. `spacing/c + 0.5 ms`).
/// - `prior_tau_s`: optional geometric prior used to break `1/fx` cycle ambiguity.
#[allow(clippy::too_many_arguments)]
pub fn fit_relative_delay(
    curves_a: &CurvesTable,
    curves_b: &CurvesTable,
    sum_curves: &CurvesTable,
    null_curves: Option<&CurvesTable>,
    relative_polarity: Polarity,
    target_xo_hz: f64,
    search_half_span_s: f64,
    prior_tau_s: Option<f64>,
) -> Result<TimingFitResult, String> {
    fit_relative_delay_with_fs(
        curves_a,
        curves_b,
        sum_curves,
        null_curves,
        relative_polarity,
        target_xo_hz,
        search_half_span_s,
        prior_tau_s,
        None,
        None,
    )
}

/// Variant of [`fit_relative_delay`] that also accepts optional driver datasheet `fs_hz` priors
/// (`driver_fs_a_hz`, `driver_fs_b_hz`) for accurate below-800 Hz tweeter minimum-phase
/// extrapolation (C-3).
#[allow(clippy::too_many_arguments)]
pub fn fit_relative_delay_with_fs(
    curves_a: &CurvesTable,
    curves_b: &CurvesTable,
    sum_curves: &CurvesTable,
    null_curves: Option<&CurvesTable>,
    relative_polarity: Polarity,
    target_xo_hz: f64,
    search_half_span_s: f64,
    prior_tau_s: Option<f64>,
    driver_fs_a_hz: Option<f64>,
    driver_fs_b_hz: Option<f64>,
) -> Result<TimingFitResult, String> {
    fit_relative_delay_with_fs_qts(
        curves_a,
        curves_b,
        sum_curves,
        null_curves,
        relative_polarity,
        target_xo_hz,
        search_half_span_s,
        prior_tau_s,
        driver_fs_a_hz,
        None,
        driver_fs_b_hz,
        None,
    )
}

/// Variant of [`fit_relative_delay`] accepting both `fs_hz` and `qts` driver datasheet priors (C3-8).
#[allow(clippy::too_many_arguments)]
pub fn fit_relative_delay_with_fs_qts(
    curves_a: &CurvesTable,
    curves_b: &CurvesTable,
    sum_curves: &CurvesTable,
    null_curves: Option<&CurvesTable>,
    relative_polarity: Polarity,
    target_xo_hz: f64,
    search_half_span_s: f64,
    prior_tau_s: Option<f64>,
    driver_fs_a_hz: Option<f64>,
    driver_qts_a: Option<f64>,
    driver_fs_b_hz: Option<f64>,
    driver_qts_b: Option<f64>,
) -> Result<TimingFitResult, String> {
    let n = curves_a.rows.len();
    if curves_b.rows.len() != n || sum_curves.rows.len() != n {
        return Err("timing_fit requires matching curve grid lengths".to_string());
    }
    if let Some(nc) = null_curves
        && nc.rows.len() != n
    {
        return Err("timing_fit null_curves length mismatch".to_string());
    }

    let xo_lo = target_xo_hz * 0.5;
    let xo_hi = target_xo_hz * 2.0;

    // Precompute weighted bins where both drivers are valid and within 15 dB of each other (§6.3)
    struct FitBin {
        omega: f64,
        ha: Complex64,
        hb_base: Complex64, // without e^{-jωτ} and without g
        s_db: f64,
        n_db: Option<f64>,
        weight: f64,
    }

    // Reconstruct clean minimum-phase on a 384 kHz Hilbert grid extrapolating beyond the usable
    // SNR / D11 window so 48 kHz ADC/Nyquist cliffs and below-800 Hz driver knees do not inject
    // spurious group delay into HP drivers (C-3, C-26, C3-2, C3-3, C3-8).
    let mp_a =
        reconstruct_band_min_phase_rad_with_driver_params(curves_a, driver_fs_a_hz, driver_qts_a);
    let mp_b =
        reconstruct_band_min_phase_rad_with_driver_params(curves_b, driver_fs_b_hz, driver_qts_b);

    let p_sign = relative_polarity.sign();
    let mut bins = Vec::new();
    for i in 0..n {
        let ra = &curves_a.rows[i];
        let rb = &curves_b.rows[i];
        let rs = &sum_curves.rows[i];
        if !ra.valid || !rb.valid || !rs.valid {
            continue;
        }
        let f = ra.freq_hz;
        if f < xo_lo || f > xo_hi {
            continue;
        }
        let level_diff = (ra.spl_db - rb.spl_db).abs();
        if level_diff > 15.0 {
            continue;
        }
        let w = 1.0 - (level_diff / 16.0);
        let ma = 10.0_f64.powf(ra.spl_db / 20.0);
        let mb = 10.0_f64.powf(rb.spl_db / 20.0);
        let ha = Complex64::from_polar(ma, mp_a[i]);
        let hb_base = Complex64::from_polar(mb, mp_b[i]) * p_sign;
        let n_db = null_curves.and_then(|nc| {
            let rn = &nc.rows[i];
            if rn.valid { Some(rn.spl_db) } else { None }
        });
        bins.push(FitBin {
            omega: 2.0 * PI * f,
            ha,
            hb_base,
            s_db: rs.spl_db,
            n_db,
            weight: w,
        });
    }

    if bins.len() < 8 {
        return Err(format!(
            "timing_fit: insufficient overlapping valid bins ({}) in xo band {:.0}-{:.0} Hz",
            bins.len(),
            xo_lo,
            xo_hi
        ));
    }

    let w_sum: f64 = bins.iter().map(|b| b.weight).sum();

    let eval_cost = |tau_s: f64, g_db: f64| -> f64 {
        let g = 10.0_f64.powf(g_db / 20.0);
        let mut total = 0.0;
        let mut count_scale = 0.0;
        for b in &bins {
            let rot = Complex64::from_polar(g, -b.omega * tau_s);
            let hb = b.hb_base * rot;
            let pred_s_db = 20.0 * (b.ha + hb).norm().max(1e-12).log10();
            let err_s = pred_s_db - b.s_db;
            total += b.weight * err_s * err_s;
            count_scale += b.weight;
            if let Some(ndb) = b.n_db {
                let pred_n_db = 20.0 * (b.ha - hb).norm().max(1e-12).log10();
                // Cap deep-null sensitivity below -40 dB so tiny numerical noise doesn't dominate
                let c_pred = pred_n_db.max(b.s_db - 40.0);
                let c_meas = ndb.max(b.s_db - 40.0);
                let err_n = c_pred - c_meas;
                total += b.weight * err_n * err_n;
                count_scale += b.weight;
            }
        }
        (total / count_scale.max(w_sum)).sqrt() // RMS residual in dB
    };

    // 1-D fine grid search over [-half_span, +half_span] at 2 us resolution
    let half_span = search_half_span_s.clamp(0.0005, 0.005);
    let step_s = 2e-6_f64;
    let steps = ((2.0 * half_span) / step_s).round() as usize;
    let mut grid_taus = Vec::with_capacity(steps + 1);
    let mut grid_costs = Vec::with_capacity(steps + 1);
    for k in 0..=steps {
        let tau = -half_span + (k as f64) * step_s;
        grid_taus.push(tau);
        grid_costs.push(eval_cost(tau, 0.0));
    }

    // Collect all local minima
    let mut minima: Vec<(usize, f64, f64)> = Vec::new();
    for k in 1..steps {
        if grid_costs[k] <= grid_costs[k - 1] && grid_costs[k] <= grid_costs[k + 1] {
            minima.push((k, grid_taus[k], grid_costs[k]));
        }
    }
    if minima.is_empty() {
        let best_k = grid_costs
            .iter()
            .enumerate()
            .min_by(|a, b| a.1.total_cmp(b.1))
            .unwrap()
            .0;
        minima.push((best_k, grid_taus[best_k], grid_costs[best_k]));
    }
    minima.sort_by(|a, b| a.2.total_cmp(&b.2));

    let global_min_cost = minima[0].2;
    // Near-tied candidates within 0.35 dB RMS (allow +/- tau sign ambiguity >= 0.015 ms apart
    // as well as 1/fx cycle aliases so the geometric prior can cleanly resolve them, §6.3)
    let min_sep_s = 0.015e-3_f64;
    let mut candidates: Vec<(usize, f64, f64)> = Vec::new();
    for m in &minima {
        if m.2 <= global_min_cost + 0.35
            && !candidates.iter().any(|c| (c.1 - m.1).abs() < min_sep_s)
        {
            candidates.push(*m);
        }
    }

    let (chosen_idx, ambiguous) = if candidates.len() == 1 {
        (candidates[0].0, false)
    } else if let Some(prior) = prior_tau_s {
        // Resolve cycle ambiguity using geometric prior (§6.3)
        let best = candidates
            .iter()
            .min_by(|a, b| {
                let score_a = a.2 + 2.0 * ((a.1 - prior).abs() * target_xo_hz);
                let score_b = b.2 + 2.0 * ((b.1 - prior).abs() * target_xo_hz);
                score_a.total_cmp(&score_b)
            })
            .unwrap();
        (best.0, false)
    } else {
        (candidates[0].0, true)
    };

    // Parabolic refinement on tau around chosen_idx
    let mut best_tau = grid_taus[chosen_idx];
    if chosen_idx > 0 && chosen_idx < steps {
        let y0 = grid_costs[chosen_idx - 1];
        let y1 = grid_costs[chosen_idx];
        let y2 = grid_costs[chosen_idx + 1];
        let denom = y0 - 2.0 * y1 + y2;
        if denom > 1e-12 {
            let delta = (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5);
            best_tau += delta * step_s;
        }
    }

    // Refine level drift g in [-0.5, +0.5] dB in 0.05 dB steps + final tau polish
    let mut best_g = 0.0_f64;
    let mut best_cost = eval_cost(best_tau, 0.0);
    for gi in -10..=10 {
        let g_try = gi as f64 * 0.05;
        let c = eval_cost(best_tau, g_try);
        if c < best_cost {
            best_cost = c;
            best_g = g_try;
        }
    }
    // Fine tau polish (±2 us in 0.25 us steps)
    let base_tau = best_tau;
    for ti in -8..=8 {
        let t_try = base_tau + (ti as f64) * 0.25e-6;
        let c = eval_cost(t_try, best_g);
        if c < best_cost {
            best_cost = c;
            best_tau = t_try;
        }
    }

    // Estimate curvature at minimum (d^2 cost / d(tau_ms)^2 over ±0.02 ms)
    let h_s = 20e-6_f64;
    let c_minus = eval_cost(best_tau - h_s, best_g);
    let c_plus = eval_cost(best_tau + h_s, best_g);
    let curvature = ((c_minus - 2.0 * best_cost + c_plus) / (0.02_f64 * 0.02_f64)).max(0.0);

    let tau_ms = best_tau * 1000.0;
    Ok(TimingFitResult {
        tau_ms: (tau_ms * 10000.0).round() / 10000.0,
        acoustic_offset_mm: ((best_tau * SPEED_OF_SOUND_M_S * 1000.0) * 10.0).round() / 10.0,
        level_drift_db: (best_g * 100.0).round() / 100.0,
        residual_rms_db: (best_cost * 100.0).round() / 100.0,
        confidence_curvature: (curvature * 10.0).round() / 10.0,
        geometric_prior_ms: prior_tau_s.map(|p| (p * 1000.0 * 10000.0).round() / 10000.0),
        ambiguous,
        position_drift_detected: false,
        previous_tau_ms: None,
    })
}

/// Reconstruct accurate audio-band minimum phase (rad) on `curves`'s frequency grid using an
/// oversampled 384 kHz Hilbert cepstrum with clean stopband dB/oct extrapolation beyond the
/// usable SNR window, preventing 48 kHz ADC/Nyquist cliffs and FDW sidelobe floors from
/// injecting spurious group delay (C-3, C-15, C-26).
pub fn reconstruct_band_min_phase_rad(curves: &CurvesTable) -> Vec<f64> {
    reconstruct_band_min_phase_rad_with_fs(curves, None)
}

/// Variant of [`reconstruct_band_min_phase_rad`] accepting an optional driver `fs_hz` prior so
/// tweeter measurements truncated at the 800 Hz D11 floor accurately account for the driver's
/// 2nd-order mechanical high-pass knee below 800 Hz (C-3, C2-2).
pub fn reconstruct_band_min_phase_rad_with_fs(
    curves: &CurvesTable,
    driver_fs_hz: Option<f64>,
) -> Vec<f64> {
    reconstruct_band_min_phase_rad_with_driver_params(curves, driver_fs_hz, None)
}

/// Variant accepting both driver `fs_hz` and `qts` priors (C2-2).
pub fn reconstruct_band_min_phase_rad_with_driver_params(
    curves: &CurvesTable,
    driver_fs_hz: Option<f64>,
    driver_qts: Option<f64>,
) -> Vec<f64> {
    let freqs: Vec<f64> = curves.rows.iter().map(|r| r.freq_hz).collect();
    let spl: Vec<f64> = curves.rows.iter().map(|r| r.spl_db).collect();
    let valid: Vec<bool> = curves.rows.iter().map(|r| r.valid).collect();
    if freqs.len() < 8 {
        return curves
            .rows
            .iter()
            .map(|r| r.minphase_deg.to_radians())
            .collect();
    }
    reconstruct_band_min_phase_rad_from_arrays_with_qts(
        &freqs,
        &spl,
        &valid,
        driver_fs_hz,
        driver_qts,
    )
}

/// Core 384 kHz Hilbert minimum-phase reconstruction directly from frequency/SPL/valid slices,
/// shared by `timing_fit.rs`, `crossover.rs`, and `digest.rs` (C-3, C-15, C2-2).
pub fn reconstruct_band_min_phase_rad_from_arrays(
    freqs: &[f64],
    spl: &[f64],
    valid: &[bool],
    driver_fs_hz: Option<f64>,
) -> Vec<f64> {
    reconstruct_band_min_phase_rad_from_arrays_with_qts(freqs, spl, valid, driver_fs_hz, None)
}

/// Core 384 kHz log-cepstrum Hilbert minimum-phase reconstruction with optional driver `(fs_hz, qts)`
/// priors, rational HP asymptotic continuation, and no artificial `-140 dB` magnitude clamp (C2-2).
pub fn reconstruct_band_min_phase_rad_from_arrays_with_qts(
    freqs: &[f64],
    spl: &[f64],
    valid: &[bool],
    driver_fs_hz: Option<f64>,
    driver_qts: Option<f64>,
) -> Vec<f64> {
    let n = freqs.len();
    if n < 8 || spl.len() != n || valid.len() != n {
        return vec![0.0; n];
    }

    let peak_spl = (0..n)
        .filter(|&i| valid[i] && spl[i].is_finite())
        .map(|i| spl[i])
        .fold(f64::NEG_INFINITY, f64::max);
    if !peak_spl.is_finite() {
        return vec![0.0; n];
    }
    let snr_floor = peak_spl - 48.0;

    // Lower anchor: lowest valid frequency still above snr_floor (at least 30 Hz)
    let f_lo_anchor = (0..n)
        .find(|&i| valid[i] && freqs[i] >= 30.0 && spl[i] >= snr_floor)
        .map(|i| freqs[i])
        .unwrap_or(40.0)
        .min(2000.0);

    // 2nd-order mechanical HP magnitude in dB with optional Qts (default Butterworth 1/sqrt(2), C2-2)
    let q_drv = driver_qts
        .filter(|q| q.is_finite() && *q > 0.1)
        .unwrap_or(std::f64::consts::FRAC_1_SQRT_2)
        .clamp(0.25, 3.0);
    let hp2_db = |f: f64, fs: f64, q: f64| -> f64 {
        let u2 = (f / fs.max(1.0)).powi(2);
        let mag = u2 / ((1.0 - u2).powi(2) + u2 / (q * q)).sqrt();
        20.0 * mag.max(1e-20).log10()
    };

    // Fit rational HP skirt `s(f) = S_asym / (1 + (f/fc)^p)` across three contiguous windows
    // above `f_lo_anchor` (C2-2, C3-3).
    // - When `driver_fs_hz` is known (driver HP2 already divided out), the remaining electrical HP
    //   is well-described by `p = 4` (LR4/BW2) or `p = 2` (LR2/1st-order).
    // - When `driver_fs_hz` is unknown, a real tweeter's cascaded `(filter HP) x (driver HP2)`
    //   bends more gradually (`p in [2.0..4.0]`) toward a higher asymptote (up to 36 dB/oct);
    //   selecting `p` via the 3rd slope window matches BOTH ideal LR4 (`p=4, S=24`) AND real
    //   cascaded tweeters (`p=2..3, S up to 36`) without under-extrapolating!
    let fit_rational_hp = |curve: &[f64], known_fs: bool| -> (f64, Option<(f64, f64, f64)>) {
        let f1_hi = (f_lo_anchor * 1.25).min(4000.0);
        let f2_hi = (f_lo_anchor * 1.60).min(5000.0);
        let f3_hi = (f_lo_anchor * 2.05).min(6500.0);
        let s1 = fit_slope_in_range(freqs, curve, f_lo_anchor, f1_hi).clamp(-6.0, 42.0);
        let s2 = fit_slope_in_range(freqs, curve, f1_hi, f2_hi).clamp(-6.0, 42.0);
        let s3 = fit_slope_in_range(freqs, curve, f2_hi, f3_hi).clamp(-6.0, 42.0);
        if f_lo_anchor >= 200.0 && s1 > 4.0 && s2 > 0.5 && (s1 - s2) > 0.25 {
            let f1 = (f_lo_anchor * f1_hi).sqrt();
            let f2 = (f1_hi * f2_hi).sqrt();
            let f3 = (f2_hi * f3_hi).sqrt();

            let candidates: &[f64] = if known_fs {
                if s1 > 12.0 { &[4.0] } else { &[2.0] }
            } else {
                &[2.0, 2.5, 3.0, 3.5, 4.0]
            };

            let mut best: Option<(f64, f64, f64, f64)> = None; // (err, s_asym, fc, p)
            for &p in candidates {
                let f1_p = f1.powf(p);
                let f2_p = f2.powf(p);
                let denom = f2_p / s1 - f1_p / s2;
                if denom <= 1e-6 {
                    continue;
                }
                let raw_asym = (f2_p - f1_p) / denom;
                let max_asym = if known_fs {
                    if p >= 4.0 { 36.0 } else { 18.0 }
                } else {
                    36.0
                };
                if raw_asym <= s1 + 0.1 {
                    continue;
                }
                let s_asym = if !known_fs && raw_asym > max_asym {
                    max_asym
                } else if raw_asym > max_asym {
                    continue;
                } else {
                    raw_asym
                };
                let fc_p = f1_p / (s_asym / s1 - 1.0);
                let fc = fc_p.powf(1.0 / p);
                if !fc.is_finite() || fc < f_lo_anchor * 0.4 || fc > f_lo_anchor * 10.0 {
                    continue;
                }
                let s2_pred = s_asym / (1.0 + (f2 / fc).powf(p));
                let s3_pred = s_asym / (1.0 + (f3 / fc).powf(p));
                let err = (s2_pred - s2).abs() + (s3_pred - s3).abs();
                if best.is_none_or(|b| err < b.0) {
                    best = Some((err, s_asym, fc, p));
                }
            }
            if let Some((_, s_asym, fc, p)) = best {
                return (s1, Some((s_asym, fc, p)));
            }
        }
        (s1, None)
    };

    let use_known_fs =
        driver_fs_hz.filter(|&fs| fs > 20.0 && fs < f_lo_anchor * 1.5 && f_lo_anchor >= 200.0);
    let (lo_base_slope, lo_rational_hp, lo_extra_hp_fs) = if let Some(fs) = use_known_fs {
        let de_drv: Vec<f64> = freqs
            .iter()
            .zip(spl.iter())
            .map(|(&f, &s)| s - hp2_db(f, fs, q_drv))
            .collect();
        let (s1, rat) = fit_rational_hp(&de_drv, true);
        (s1, rat, Some(fs))
    } else {
        let (s1, rat) = fit_rational_hp(spl, false);
        (s1, rat, None)
    };
    let spl_at_lo = interp_log_freq(freqs, spl, &[f_lo_anchor])[0];

    // C3-2: Compute a breakup-free IRLS Whittaker baseline so narrow woofer cone-breakup peaks
    // (e.g. 4.7 kHz +8 dB) never land on the anchor flank and saturate `hi_slope` at -48 dB/oct.
    // Pick `f_hi_anchor` as the highest valid bin >= peak - 52 dB that sits near the baseline
    // (|spl - spl_base| <= 2.5 dB), preserving the measured breakup peak itself while fitting
    // `hi_slope` on the clean stopband baseline over >= 1.0 octave!
    let spl_base = crate::xover::digest::compute_whittaker_smooth_baseline(spl, valid);
    let hf_snr_floor = peak_spl - 52.0;
    let f_hi_anchor = (0..n)
        .rev()
        .find(|&i| {
            valid[i]
                && freqs[i] <= 18_000.0
                && spl[i] >= hf_snr_floor
                && (spl[i] - spl_base[i]).abs() <= 2.5
        })
        .or_else(|| {
            (0..n)
                .rev()
                .find(|&i| valid[i] && freqs[i] <= 18_000.0 && spl[i] >= snr_floor)
        })
        .map(|i| freqs[i])
        .unwrap_or(18_000.0)
        .max(f_lo_anchor * 1.5);
    let hi_slope = fit_slope_in_range(
        freqs,
        &spl_base,
        (f_hi_anchor / 1.60).max(f_lo_anchor),
        f_hi_anchor,
    )
    .clamp(-36.0, 6.0);
    let spl_at_hi = interp_log_freq(freqs, spl, &[f_hi_anchor])[0];

    let fs_hilb = 384_000.0_f64;
    let n_fft = 65_536usize;
    let bins = n_fft / 2 + 1;
    let df = fs_hilb / n_fft as f64;

    let mut lin_freqs = Vec::with_capacity(bins);
    let mut query_freqs = Vec::new();
    let mut query_pos = Vec::new();
    for k in 0..bins {
        let f = (k as f64 * df).max(1.0);
        lin_freqs.push(f);
        if f >= f_lo_anchor && f <= f_hi_anchor {
            query_freqs.push(f);
            query_pos.push(k);
        }
    }
    let mid_db = interp_log_freq(freqs, spl, &query_freqs);
    let mut lin_db = vec![0.0_f64; bins];
    for (idx, &k) in query_pos.iter().enumerate() {
        lin_db[k] = mid_db[idx];
    }
    // C2-2: operate directly in log-magnitude cepstrum with NO `-140 dB` clamp so steep HP
    // skirts (24-36 dB/oct down to bin 1) preserve accurate Hilbert phase at crossover.
    for k in 0..bins {
        let f = lin_freqs[k];
        if f < f_lo_anchor {
            let base_delta = if let Some((s_asym, fc, p)) = lo_rational_hp {
                let u_f_p = (f / fc).powf(p);
                let u_lo_p = (f_lo_anchor / fc).powf(p);
                s_asym * (f / f_lo_anchor).log2()
                    - (s_asym / p) * ((1.0 + u_f_p) / (1.0 + u_lo_p)).log2()
            } else {
                lo_base_slope * (f / f_lo_anchor).log2()
            };
            let drv_delta = if let Some(fs) = lo_extra_hp_fs {
                hp2_db(f, fs, q_drv) - hp2_db(f_lo_anchor, fs, q_drv)
            } else {
                0.0
            };
            lin_db[k] = (spl_at_lo + base_delta + drv_delta).max(peak_spl - 600.0);
        } else if f > f_hi_anchor {
            // C3-2: Soft HF floor (-160 dB below peak) bounds extreme HF extrapolation while
            // keeping the LF HP skirt floor at -600 dB for accurate tweeter phase.
            lin_db[k] = (spl_at_hi + hi_slope * (f / f_hi_anchor).log2()).max(peak_spl - 160.0);
        }
    }

    let ln10_over_20 = std::f64::consts::LN_10 / 20.0;
    let lin_log_mag: Vec<f64> = lin_db.iter().map(|&db| db * ln10_over_20).collect();
    let Ok(g_min) = min_phase_log_spectrum_from_log_mag(&lin_log_mag) else {
        return vec![0.0; n];
    };
    let unw: Vec<f64> = g_min.iter().map(|c| c.im).collect();
    interp_log_freq(&lin_freqs[1..], &unw[1..], freqs)
}

fn fit_slope_in_range(freqs: &[f64], vals: &[f64], f_lo: f64, f_hi: f64) -> f64 {
    let pts: Vec<(f64, f64)> = freqs
        .iter()
        .zip(vals.iter())
        .filter(|&(&f, &v)| f >= f_lo && f <= f_hi && v.is_finite())
        .map(|(&f, &v)| (f.log2(), v))
        .collect();
    if pts.len() < 3 {
        return 0.0;
    }
    let mx = pts.iter().map(|p| p.0).sum::<f64>() / pts.len() as f64;
    let my = pts.iter().map(|p| p.1).sum::<f64>() / pts.len() as f64;
    let mut num = 0.0;
    let mut den = 0.0;
    for &(x, y) in &pts {
        num += (x - mx) * (y - my);
        den += (x - mx) * (x - mx);
    }
    if den > 1e-12 { num / den } else { 0.0 }
}

/// Load persisted timing fits from `drivers/timing_fits.yaml`.
pub fn load_stored_timing_fits(store: &XoProjectStore) -> Result<StoredTimingFits, String> {
    let p = store.root().join("drivers/timing_fits.yaml");
    if !p.is_file() {
        return Ok(StoredTimingFits::default());
    }
    let text =
        std::fs::read_to_string(&p).map_err(|e| format!("read drivers/timing_fits.yaml: {e}"))?;
    serde_yaml::from_str(&text).map_err(|e| format!("parse drivers/timing_fits.yaml: {e}"))
}

/// Store a timing fit and check stability against any previously stored τ (> 0.02 ms = drift, §6.3).
pub fn record_timing_fit(
    store: &XoProjectStore,
    side: Side,
    crossover: &str,
    position: &str,
    state_id: &str,
    fit: &mut TimingFitResult,
) -> Result<(), String> {
    record_timing_fit_with_opts(store, side, crossover, position, state_id, fit, false)
}

/// Variant of [`record_timing_fit`] supporting explicit `accept_drift` (C3-7) so a legitimate
/// rig/mic reposition can intentionally replace the pinned timing baseline, while re-evaluating
/// an older state never silently overwrites a newer baseline.
pub fn record_timing_fit_with_opts(
    store: &XoProjectStore,
    side: Side,
    crossover: &str,
    position: &str,
    state_id: &str,
    fit: &mut TimingFitResult,
    accept_drift: bool,
) -> Result<(), String> {
    let _lock = ProjectLock::acquire(store.root())?;
    let mut table = load_stored_timing_fits(store)?;
    let key = StoredTimingFits::key(side, crossover, position);
    if !fit.ambiguous {
        let parse_state_num = |sid: &str| -> Option<u32> {
            sid.strip_prefix('S').and_then(|s| s.parse::<u32>().ok())
        };
        let mut older_than_baseline = false;
        if let Some(prev) = table.entries.get(&key) {
            fit.previous_tau_ms = Some(prev.tau_ms);
            if (fit.tau_ms - prev.tau_ms).abs() > POSITION_DRIFT_THRESHOLD_MS {
                fit.position_drift_detected = true;
            }
            if let (Some(cur_n), Some(prev_n)) =
                (parse_state_num(state_id), parse_state_num(&prev.state_id))
                && cur_n < prev_n
            {
                older_than_baseline = true;
            }
        }
        let entry = StoredTimingFitEntry {
            side,
            crossover: crossover.to_string(),
            position: position.to_string(),
            tau_ms: fit.tau_ms,
            acoustic_offset_mm: fit.acoustic_offset_mm,
            residual_rms_db: fit.residual_rms_db,
            state_id: state_id.to_string(),
        };
        // C2-7 / C3-7: Never overwrite the pinned baseline on unaccepted drift OR when
        // re-evaluating an older state; explicit `accept_drift = true` intentionally re-pins.
        let should_update_baseline =
            accept_drift || (!fit.position_drift_detected && !older_than_baseline);
        let mut dirty = false;
        if should_update_baseline {
            table.entries.insert(key, entry.clone());
            dirty = true;
        }
        const MAX_TIMING_HISTORY_ENTRIES: usize = 100;
        if table.history.last() != Some(&entry) {
            table.history.push(entry);
            if table.history.len() > MAX_TIMING_HISTORY_ENTRIES {
                let excess = table.history.len() - MAX_TIMING_HISTORY_ENTRIES;
                table.history.drain(0..excess);
            }
            dirty = true;
        }
        if dirty {
            let yaml = serde_yaml::to_string(&table)
                .map_err(|e| format!("serialize timing_fits.yaml: {e}"))?;
            atomic_write_str(&store.root().join("drivers/timing_fits.yaml"), &yaml)?;
            store.append_journal_unlocked(&crate::xover::provenance::JournalEvent::new(
                "timing_fit_recorded",
                crate::xover::schema::AuthorKind::Cli,
                Some(side),
                Some(state_id.to_string()),
                format!(
                    "timing fit {} {}@{}: tau={:.4} ms (offset={:.1} mm, rms={:.2} dB{})",
                    side.as_str(),
                    crossover,
                    position,
                    fit.tau_ms,
                    fit.acoustic_offset_mm,
                    fit.residual_rms_db,
                    if fit.position_drift_detected {
                        ", drift"
                    } else {
                        ""
                    }
                ),
            ))?;
            let _ = crate::xover::repo::auto_commit_project_paths(
                store.root(),
                store.slug(),
                &format!(
                    "timing fit {} {}@{} ({:.4} ms)",
                    side.as_str(),
                    crossover,
                    position,
                    fit.tau_ms
                ),
                crate::xover::schema::AuthorKind::Cli,
                &["drivers/timing_fits.yaml", "journal.yaml"],
            );
        }
    }
    Ok(())
}
