// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Direct-sound acoustic phase analysis, crossover frequency detection, and smooth
//! bandwidth-limited crossover phase linearization (all-pass excess-phase smoothing).

use std::f64::consts::PI;

use ap_dsp::phase::min_phase_spectrum_from_mag;
use serde::{Deserialize, Serialize};

use crate::analysis::fdw::{FdwConfig, compute_fdw_spectrum};
use crate::analysis::smoothing::smooth_fractional_octave;
use crate::analysis::{ArrivalInfo, LogFreqGrid, db_to_mag};

/// Direct-sound phase and crossover diagnostic analysis for one channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PhaseAnalysis {
    pub freqs_hz: Vec<f64>,
    /// Unwrapped direct-sound measured phase relative to sub-sample direct arrival peak (rad).
    pub measured_phase_rad: Vec<f64>,
    /// Minimum-phase reconstructed from FDW direct-sound magnitude (rad).
    pub min_phase_rad: Vec<f64>,
    /// Unwrapped excess phase `measured_phase_rad - min_phase_rad` anchored near 0 in treble (rad).
    pub excess_phase_rad: Vec<f64>,
    /// 1/3-octave smoothed excess group delay `-d(phi_ex)/d(omega)` (ms).
    pub excess_gd_ms: Vec<f64>,
    /// Auto-detected acoustic crossover frequency (Hz) from excess group delay peak in 400-6000 Hz.
    pub detected_crossover_hz: Option<f64>,
    /// Peak smoothed excess group delay at `detected_crossover_hz` (ms).
    pub crossover_excess_gd_ms: Option<f64>,
    /// Total excess phase rotation across `[f_xo / 2 .. f_xo * 2]` (degrees).
    pub crossover_phase_span_deg: Option<f64>,
}

/// Parameters controlling smooth bandwidth-limited crossover phase linearization.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CrossoverPhaseConfig {
    /// Center crossover frequency (Hz).
    pub crossover_hz: f64,
    /// Total frequency window width around `crossover_hz` in octaves (default `2.5` oct).
    pub window_oct: f64,
    /// Correction strength in `0.0..=1.0` (default `0.85` for smooth, artifact-free alignment).
    pub strength: f64,
    /// Shared causal bulk delay (seconds) budgeted for the all-pass phase filter (default `0.004` s).
    pub bulk_delay_s: f64,
    /// Upper frequency cap (Hz, strictly below measurement Nyquist so ultrasonic phase stays 0).
    pub max_corr_hz: f64,
}

/// Analyze direct-sound measured phase, minimum phase, excess phase, excess group delay,
/// and speaker crossover signature from a time-domain room impulse response.
pub fn analyze_direct_phase(
    ir: &[f64],
    sample_rate_hz: u32,
    arrival: ArrivalInfo,
    grid: &LogFreqGrid,
) -> Result<PhaseAnalysis, String> {
    if ir.is_empty() || sample_rate_hz == 0 {
        return Err("analyze_direct_phase requires non-empty IR and sample_rate_hz > 0".to_string());
    }
    let fs = f64::from(sample_rate_hz);
    // Use tight direct-sound FDW (8 cycles, 2 ms .. 40 ms) to gate out late room reflections
    // while preserving the speaker's true acoustic crossover phase across 200 Hz - 18 kHz.
    let direct_fdw_cfg = FdwConfig {
        cycles: 8.0,
        pre_ratio: 0.25,
        max_pre_s: 0.010,
        min_window_s: 0.002,
        max_window_s: 0.040,
        taper_fraction: 0.5,
        bank_windows: 36,
    };
    let fdw = compute_fdw_spectrum(ir, sample_rate_hz, arrival.peak_index, grid, &direct_fdw_cfg)?;

    // Remove sub-sample fractional arrival offset relative to `arrival.peak_index` so t = 0 sits
    // on the exact tweeter impulse peak and treble excess phase is flat near 0 rad.
    let frac_delta_s = (arrival.fractional_peak_index - (arrival.peak_index as f64)) / fs;
    let mut raw_meas_phase = Vec::with_capacity(grid.len());
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        let rot_angle = 2.0 * PI * f * frac_delta_s;
        let rot = realfft::num_complex::Complex::new(rot_angle.cos(), rot_angle.sin());
        let c = fdw.complex[i] * rot;
        raw_meas_phase.push(c.im.atan2(c.re));
    }
    let measured_phase_rad = unwrap_phase(&raw_meas_phase);

    // Reconstruct exact minimum phase from |H_fdw(f)| via ap-dsp's audited Hilbert cepstrum.
    let k_fft = 8_192usize;
    let half_k = k_fft / 2;
    let bin_hz = fs / (k_fft as f64);
    let mut mag_lin = vec![1.0_f64; half_k + 1];
    let f_min_g = grid.freqs_hz[0];
    let f_max_g = grid.freqs_hz[grid.len() - 1];
    let mut g_idx = 0usize;
    let g_last = grid.len() - 1;
    for (k, slot) in mag_lin.iter_mut().enumerate().take(half_k + 1) {
        let f = (k as f64) * bin_hz;
        let db = if f <= f_min_g {
            fdw.mag_db[0]
        } else if f >= f_max_g {
            fdw.mag_db[g_last]
        } else {
            while g_idx + 1 < g_last && grid.freqs_hz[g_idx + 1] < f {
                g_idx += 1;
            }
            let f0 = grid.freqs_hz[g_idx];
            let f1 = grid.freqs_hz[g_idx + 1];
            let t = ((f / f0).ln() / (f1 / f0).ln().max(1e-12)).clamp(0.0, 1.0);
            fdw.mag_db[g_idx] + t * (fdw.mag_db[g_idx + 1] - fdw.mag_db[g_idx])
        };
        *slot = db_to_mag(db);
    }
    let min_spec = min_phase_spectrum_from_mag(&mag_lin)?;
    let raw_min_uniform: Vec<f64> = min_spec.iter().map(|c| c.im.atan2(c.re)).collect();
    let unwrapped_min_uniform = unwrap_phase(&raw_min_uniform);

    let mut min_phase_rad = Vec::with_capacity(grid.len());
    for &f in &grid.freqs_hz {
        let bin_f = (f / bin_hz).clamp(0.0, half_k as f64);
        let i0 = (bin_f.floor() as usize).min(half_k);
        let i1 = (i0 + 1).min(half_k);
        let frac = bin_f - (i0 as f64);
        min_phase_rad.push(
            unwrapped_min_uniform[i0]
                + frac * (unwrapped_min_uniform[i1] - unwrapped_min_uniform[i0]),
        );
    }

    // Raw excess phase = measured - min_phase, anchored to 0 rad in the treble tweeter band (8-12 kHz).
    let mut excess_phase_rad: Vec<f64> = measured_phase_rad
        .iter()
        .zip(min_phase_rad.iter())
        .map(|(&m, &mp)| m - mp)
        .collect();
    let treble_vals: Vec<f64> = grid
        .freqs_hz
        .iter()
        .enumerate()
        .filter(|&(_, &f)| (8_000.0..=12_000.0).contains(&f))
        .map(|(i, _)| excess_phase_rad[i])
        .collect();
    if !treble_vals.is_empty() {
        let mean_treble = treble_vals.iter().sum::<f64>() / (treble_vals.len() as f64);
        // Remove integer 2*pi wraps plus small residual constant phase offset (polarity).
        for p in &mut excess_phase_rad {
            *p -= mean_treble;
        }
    }

    // Compute central-difference excess group delay `-d(phi_ex)/d(omega)` in ms, smoothed 1/3-oct.
    let raw_gd_ms = phase_to_group_delay_ms(&grid.freqs_hz, &excess_phase_rad);
    let excess_gd_ms = smooth_fractional_octave(&grid.freqs_hz, &raw_gd_ms, 1.0 / 3.0)?;

    let (detected_crossover_hz, crossover_excess_gd_ms, crossover_phase_span_deg) =
        detect_crossover_from_curves(&grid.freqs_hz, &excess_gd_ms, &excess_phase_rad);

    Ok(PhaseAnalysis {
        freqs_hz: grid.freqs_hz.clone(),
        measured_phase_rad,
        min_phase_rad,
        excess_phase_rad,
        excess_gd_ms,
        detected_crossover_hz,
        crossover_excess_gd_ms,
        crossover_phase_span_deg,
    })
}

/// Detect the shared speaker crossover frequency across Left & Right channels (`400 Hz – 6,000 Hz`).
/// Averaging L & R excess group delay suppresses uncorrelated room reflections while reinforcing
/// the speaker's true spatially invariant crossover group-delay peak.
pub fn detect_shared_crossover_hz(
    left: Option<&PhaseAnalysis>,
    right: Option<&PhaseAnalysis>,
) -> Option<(f64, f64)> {
    match (left, right) {
        (Some(l), Some(r)) if l.freqs_hz.len() == r.freqs_hz.len() => {
            let avg_gd: Vec<f64> = l
                .excess_gd_ms
                .iter()
                .zip(r.excess_gd_ms.iter())
                .map(|(&a, &b)| 0.5 * (a + b))
                .collect();
            let avg_ph: Vec<f64> = l
                .excess_phase_rad
                .iter()
                .zip(r.excess_phase_rad.iter())
                .map(|(&a, &b)| 0.5 * (a + b))
                .collect();
            let (f_xo, gd, _) = detect_crossover_from_curves(&l.freqs_hz, &avg_gd, &avg_ph);
            f_xo.zip(gd)
        }
        (Some(p), None) | (None, Some(p)) => p.detected_crossover_hz.zip(p.crossover_excess_gd_ms),
        _ => None,
    }
}

fn detect_crossover_from_curves(
    freqs_hz: &[f64],
    excess_gd_ms: &[f64],
    excess_phase_rad: &[f64],
) -> (Option<f64>, Option<f64>, Option<f64>) {
    // Search standard 2-way/3-way speaker crossover region [400 Hz .. 6000 Hz].
    let mut best: Option<(usize, f64)> = None;
    for (i, &f) in freqs_hz.iter().enumerate() {
        if !(400.0..=6_000.0).contains(&f) {
            continue;
        }
        let gd = excess_gd_ms[i];
        // Weight slightly by frequency-normalized cycles (`gd_ms * f_khz`) so a true 2.5 kHz LR4
        // crossover (~0.25 ms = 0.63 cycles) stands out cleanly over slow low-mid room drift!
        let score = gd * (f / 1_000.0).powf(0.65);
        if gd >= 0.06 {
            if best.is_none_or(|(_, bs)| score > bs) {
                best = Some((i, score));
            }
        }
    }
    let Some((idx, _)) = best else {
        return (None, None, None);
    };
    let f_xo = freqs_hz[idx];
    let gd_ms = excess_gd_ms[idx];

    // Measure unwrapped excess phase span across [f_xo / 2 .. f_xo * 2].
    let i_lo = freqs_hz
        .iter()
        .position(|&f| f >= (f_xo * 0.5).max(freqs_hz[0]))
        .unwrap_or(0);
    let i_hi = freqs_hz
        .iter()
        .rposition(|&f| f <= (f_xo * 2.0).min(freqs_hz[freqs_hz.len() - 1]))
        .unwrap_or(freqs_hz.len() - 1);
    let span_deg = (excess_phase_rad[i_hi] - excess_phase_rad[i_lo]).abs() * (180.0 / PI);
    (Some(f_xo), Some(gd_ms), Some(span_deg))
}

/// Build a smooth, bandwidth-limited, zero-wrap excess-phase linearization curve `phase_corr_rad`
/// centered on `cfg.crossover_hz` so applying `exp(j * phase_corr_rad)` flattens crossover excess
/// group delay without disturbing ultrasonic phase (C7) or introducing sharp room-reflection artifacts.
pub fn build_crossover_phase_correction(
    phase: &PhaseAnalysis,
    cfg: &CrossoverPhaseConfig,
) -> Result<Vec<f64>, String> {
    if !cfg.crossover_hz.is_finite() || cfg.crossover_hz <= 20.0 {
        return Err(format!("invalid crossover_hz={}", cfg.crossover_hz));
    }
    if !cfg.window_oct.is_finite() || cfg.window_oct <= 0.25 || cfg.window_oct > 6.0 {
        return Err(format!("invalid window_oct={}", cfg.window_oct));
    }
    if !cfg.strength.is_finite() || !(0.0..=1.0).contains(&cfg.strength) {
        return Err(format!("invalid phase strength={}", cfg.strength));
    }
    let freqs = &phase.freqs_hz;
    let n = freqs.len();
    if n < 4 || phase.excess_phase_rad.len() != n {
        return Err("phase analysis grid length mismatch".to_string());
    }

    // 1. Compute 1/3-octave smoothed excess group delay (ms) — strictly smooth speaker/crossover trend!
    let smooth_gd_ms = smooth_fractional_octave(freqs, &phase.excess_gd_ms, 1.0 / 3.0)?;

    // 2. Window the excess group delay smoothly around `crossover_hz` with a raised-cosine window
    //    spanning `window_oct` octaves, clamped so causal negative delay never exceeds 65% of `bulk_delay_s`!
    let half_w = 0.5 * cfg.window_oct;
    let flat_half = 0.25 * cfg.window_oct;
    let log2_xo = cfg.crossover_hz.log2();
    let max_gd_ms = (cfg.bulk_delay_s * 1_000.0 * 0.65).max(0.1);

    let mut corr_gd_ms = vec![0.0_f64; n];
    for (i, &f) in freqs.iter().enumerate() {
        if f > cfg.max_corr_hz {
            continue;
        }
        let d_oct = (f.log2() - log2_xo).abs();
        let w = if d_oct <= flat_half {
            1.0
        } else if d_oct >= half_w {
            0.0
        } else {
            let t = ((d_oct - flat_half) / (half_w - flat_half)).clamp(0.0, 1.0);
            0.5 * (1.0 + (PI * t).cos())
        };
        // Smooth upper taper approaching `max_corr_hz` so ultrasonic phase is strictly 0.0 rad (C7).
        let hi_taper = if f > cfg.max_corr_hz * 0.85 {
            let t = ((f - cfg.max_corr_hz * 0.85) / (cfg.max_corr_hz * 0.15)).clamp(0.0, 1.0);
            0.5 * (1.0 + (PI * t).cos())
        } else {
            1.0
        };
        // Only cancel positive (lagging) speaker crossover group delay (never add negative lag!).
        let target_cancel_ms = smooth_gd_ms[i].clamp(-max_gd_ms * 0.5, max_gd_ms);
        corr_gd_ms[i] = -cfg.strength * w * hi_taper * target_cancel_ms;
    }

    // 3. Integrate `d(phi_corr)/d(omega) = -corr_gd` BACKWARD from `max_corr_hz` down to `20 Hz`
    //    so `phase_corr_rad == 0.0` identically across the entire ultrasonic band (C7) and transitions
    //    with C1-smooth derivative right through the crossover!
    let mut phase_corr_rad = vec![0.0_f64; n];
    for i in (0..(n - 1)).rev() {
        let d_omega = 2.0 * PI * (freqs[i + 1] - freqs[i]);
        let avg_gd_s = 0.5 * (corr_gd_ms[i] + corr_gd_ms[i + 1]) * 1e-3;
        // phi(w + dw) - phi(w) = -gd * dw  =>  phi(w) = phi(w + dw) + gd * dw
        phase_corr_rad[i] = phase_corr_rad[i + 1] + avg_gd_s * d_omega;
    }

    // 4. Gently taper residual DC constant phase offset below the crossover window back to 0 rad
    //    over a wide 1.5-octave sub-band only if needed? Wait: leaving the constant phase offset
    //    below the crossover intact IS the exact inverse of an all-pass crossover (an LR2/LR4 all-pass
    //    rotates phase by 180°/360° from DC to ∞, so its inverse MUST hold that constant phase offset
    //    below the crossover and 0 rad above — zero group delay everywhere outside the crossover!).
    //    Only wrap/anchor so DC phase doesn't exceed a clean constant!
    //    Wait: check DC (k=0) real-signal constraint: at f=0, an FFT bin MUST be real (phase = 0 or pi).
    //    So gently ramp any non-multiple-of-pi offset to the nearest multiple of `pi` below `f_xo / 4`
    //    (takes < 0.2 ms group delay at 100 Hz, completely inaudible, keeps DC strictly real)!
    let low_phase = phase_corr_rad[0];
    let nearest_pi = (low_phase / PI).round() * PI;
    let dc_residual = low_phase - nearest_pi;
    if dc_residual.abs() > 1e-6 {
        let ramp_hi = (cfg.crossover_hz / 2.0_f64.powf(half_w)).max(120.0);
        let ramp_lo = (ramp_hi * 0.25).max(60.0);
        let log_span = (ramp_hi / ramp_lo).ln().max(1e-6);
        for (i, &f) in freqs.iter().enumerate() {
            if f <= ramp_lo {
                phase_corr_rad[i] -= dc_residual;
            } else if f < ramp_hi {
                let t = ((ramp_hi / f).ln() / log_span).clamp(0.0, 1.0);
                let w = 0.5 * (1.0 - (PI * t).cos());
                phase_corr_rad[i] -= dc_residual * w;
            }
        }
    }

    Ok(phase_corr_rad)
}

/// Unwrap a phase sequence in radians so consecutive jumps lie within `[-pi, +pi]`.
pub fn unwrap_phase(raw_rad: &[f64]) -> Vec<f64> {
    if raw_rad.is_empty() {
        return Vec::new();
    }
    let mut out = vec![0.0_f64; raw_rad.len()];
    out[0] = raw_rad[0];
    let two_pi = 2.0 * PI;
    for i in 1..raw_rad.len() {
        let mut d = raw_rad[i] - raw_rad[i - 1];
        while d > PI {
            d -= two_pi;
        }
        while d < -PI {
            d += two_pi;
        }
        out[i] = out[i - 1] + d;
    }
    out
}

/// Central-difference group delay `-d(phi)/d(omega)` in milliseconds on a strictly increasing frequency grid.
pub fn phase_to_group_delay_ms(freqs_hz: &[f64], unwrapped_phase_rad: &[f64]) -> Vec<f64> {
    let n = freqs_hz.len().min(unwrapped_phase_rad.len());
    if n < 2 {
        return vec![0.0; n];
    }
    let mut gd_ms = vec![0.0_f64; n];
    for i in 0..n {
        let (i0, i1) = if i == 0 {
            (0, 1)
        } else if i == n - 1 {
            (n - 2, n - 1)
        } else {
            (i - 1, i + 1)
        };
        let d_omega = 2.0 * PI * (freqs_hz[i1] - freqs_hz[i0]);
        if d_omega.abs() > 1e-12 {
            let d_phi = unwrapped_phase_rad[i1] - unwrapped_phase_rad[i0];
            let gd_s = -d_phi / d_omega;
            gd_ms[i] = if gd_s.is_finite() { gd_s * 1_000.0 } else { 0.0 };
        }
    }
    gd_ms
}
