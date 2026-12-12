// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Minimum-phase + relative delay (`τ`) fitting for no-timing-reference USB mic measurements
//! (§6.3, Decision D1).

use std::collections::BTreeMap;
use std::f64::consts::PI;

use realfft::num_complex::Complex64;
use serde::{Deserialize, Serialize};

use crate::analysis::interp_log_freq;
use crate::analysis::phase::unwrap_phase;
use crate::min_phase_spectrum_from_mag;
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
    // spurious group delay into HP drivers (C-3, C-26).
    let mp_a = reconstruct_band_min_phase_rad_with_fs(curves_a, driver_fs_a_hz);
    let mp_b = reconstruct_band_min_phase_rad_with_fs(curves_b, driver_fs_b_hz);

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
/// 2nd-order mechanical high-pass knee below 800 Hz (C-3).
pub fn reconstruct_band_min_phase_rad_with_fs(
    curves: &CurvesTable,
    driver_fs_hz: Option<f64>,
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
    reconstruct_band_min_phase_rad_from_arrays(&freqs, &spl, &valid, driver_fs_hz)
}

/// Core 384 kHz Hilbert minimum-phase reconstruction directly from frequency/SPL/valid slices,
/// shared by `timing_fit.rs`, `crossover.rs`, and `digest.rs` (C-3, C-15).
pub fn reconstruct_band_min_phase_rad_from_arrays(
    freqs: &[f64],
    spl: &[f64],
    valid: &[bool],
    driver_fs_hz: Option<f64>,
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

    // Canonical 2nd-order Butterworth HP magnitude in dB for optional driver fs modeling (C-3)
    let hp2_db = |f: f64, fs: f64| -> f64 {
        let u2 = (f / fs.max(1.0)).powi(2);
        // |s^2 / (s^2 + sqrt(2)*ws*s + ws^2)| = u^2 / sqrt((1 - u^2)^2 + 2*u^2) = u^2 / sqrt(1 + u^4)
        let mag = u2 / (1.0 + u2 * u2).sqrt();
        20.0 * mag.max(1e-9).log10()
    };

    // Determine lower-edge extrapolation strategy (C-3):
    // 1. If a driver datasheet fs_hz is known and lies near/below f_lo_anchor, factor out the
    //    driver's 2nd-order HP knee before fitting the remaining network slope, then multiply
    //    it back below f_lo_anchor.
    // 2. Otherwise, when truncated at a high floor (e.g. D11 800 Hz tweeter floor) and the
    //    slope is visibly steepening as f approaches f_lo_anchor from above (indicating an
    //    unresolved driver fs knee just below f_lo_anchor), transition smoothly toward the
    //    steeper sub-fs asymptote below 0.85 * f_lo_anchor.
    let use_known_fs = driver_fs_hz.filter(|&fs| fs > 20.0 && fs < f_lo_anchor * 1.5 && f_lo_anchor >= 200.0);
    let (lo_base_slope, lo_extra_hp_fs, lo_extra_slope_db_oct) = if let Some(fs) = use_known_fs {
        let de_drv: Vec<f64> = freqs
            .iter()
            .zip(spl.iter())
            .map(|(&f, &s)| s - hp2_db(f, fs))
            .collect();
        let elec_slope = fit_slope_in_range(freqs, &de_drv, f_lo_anchor, (f_lo_anchor * 1.35).min(4000.0))
            .clamp(-6.0, 48.0);
        (elec_slope, Some(fs), 0.0)
    } else {
        let s1 = fit_slope_in_range(freqs, spl, f_lo_anchor, (f_lo_anchor * 1.25).min(4000.0))
            .clamp(-6.0, 48.0);
        let s2 = fit_slope_in_range(
            freqs,
            spl,
            (f_lo_anchor * 1.25).min(4000.0),
            (f_lo_anchor * 1.60).min(5000.0),
        )
        .clamp(-6.0, 48.0);
        let extra = if f_lo_anchor >= 500.0 && s1 > 12.0 && (s1 - s2) > 1.8 {
            // Unresolved driver fs HP knee just below f_lo_anchor: add up to +12 dB/oct
            // (2nd-order driver mechanical HP) transitioning below 0.85 * f_lo_anchor.
            ((s1 - s2) * 3.0).clamp(0.0, 12.0)
        } else {
            0.0
        };
        (s1, None, extra)
    };
    let spl_at_lo = interp_log_freq(freqs, spl, &[f_lo_anchor])[0];

    // Upper anchor: highest valid frequency <= 18 kHz still above snr_floor (avoids FDW sidelobe floor on LPs)
    let f_hi_anchor = (0..n)
        .rev()
        .find(|&i| valid[i] && freqs[i] <= 18_000.0 && spl[i] >= snr_floor)
        .map(|i| freqs[i])
        .unwrap_or(18_000.0)
        .max(f_lo_anchor * 1.5);
    let hi_slope = fit_slope_in_range(freqs, spl, (f_hi_anchor / 1.30).max(f_lo_anchor), f_hi_anchor)
        .clamp(-48.0, 6.0);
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
    let abs_floor = peak_spl - 140.0;
    let extra_knee_f = 0.85 * f_lo_anchor;
    for k in 0..bins {
        let f = lin_freqs[k];
        if f < f_lo_anchor {
            let val = if let Some(fs) = lo_extra_hp_fs {
                // Continuous at f_lo_anchor: elec_slope * log2(f/f_lo) + (hp2(f,fs) - hp2(f_lo,fs))
                spl_at_lo
                    + lo_base_slope * (f / f_lo_anchor).log2()
                    + (hp2_db(f, fs) - hp2_db(f_lo_anchor, fs))
            } else if lo_extra_slope_db_oct > 0.0 {
                // Smoothly add extra HP slope below extra_knee_f while keeping C0 continuity at f_lo_anchor
                let scale = lo_extra_slope_db_oct / 12.0;
                spl_at_lo
                    + lo_base_slope * (f / f_lo_anchor).log2()
                    + scale * (hp2_db(f, extra_knee_f) - hp2_db(f_lo_anchor, extra_knee_f))
            } else {
                spl_at_lo + lo_base_slope * (f / f_lo_anchor).log2()
            };
            lin_db[k] = val.max(abs_floor);
        } else if f > f_hi_anchor {
            lin_db[k] = (spl_at_hi + hi_slope * (f / f_hi_anchor).log2()).max(abs_floor);
        }
    }

    let lin_mag: Vec<f64> = lin_db
        .iter()
        .map(|&db| 10.0_f64.powf(db.clamp(-140.0, 140.0) / 20.0))
        .collect();
    let Ok(mp_spec) = min_phase_spectrum_from_mag(&lin_mag) else {
        return vec![0.0; n];
    };
    let raw_rad: Vec<f64> = mp_spec
        .iter()
        .map(|c| Complex64::new(c.re, c.im).arg())
        .collect();
    let unw = unwrap_phase(&raw_rad);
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
    let text = std::fs::read_to_string(&p)
        .map_err(|e| format!("read drivers/timing_fits.yaml: {e}"))?;
    serde_yaml::from_str(&text)
        .map_err(|e| format!("parse drivers/timing_fits.yaml: {e}"))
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
    let _lock = ProjectLock::acquire(store.root())?;
    let mut table = load_stored_timing_fits(store)?;
    let key = StoredTimingFits::key(side, crossover, position);
    if !fit.ambiguous {
        if let Some(prev) = table.entries.get(&key) {
            fit.previous_tau_ms = Some(prev.tau_ms);
            if (fit.tau_ms - prev.tau_ms).abs() > POSITION_DRIFT_THRESHOLD_MS {
                fit.position_drift_detected = true;
            }
        }
        table.entries.insert(
            key,
            StoredTimingFitEntry {
                side,
                crossover: crossover.to_string(),
                position: position.to_string(),
                tau_ms: fit.tau_ms,
                acoustic_offset_mm: fit.acoustic_offset_mm,
                residual_rms_db: fit.residual_rms_db,
                state_id: state_id.to_string(),
            },
        );
        let yaml = serde_yaml::to_string(&table)
            .map_err(|e| format!("serialize timing_fits.yaml: {e}"))?;
        atomic_write_str(&store.root().join("drivers/timing_fits.yaml"), &yaml)?;
    }
    Ok(())
}
