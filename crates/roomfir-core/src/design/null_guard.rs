// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Cepstral minimum-phase / excess-phase split and Criterion C4 null guard.
//!
//! Reuses [`ap_dsp::phase::min_phase_spectrum_from_mag`] to split a measured room IR into its
//! minimum-phase and excess-phase components. Dips that are **non-minimum-phase** (high excess
//! group delay around a magnitude dip) or **position-dependent** (`> 6 dB` spread across mic
//! positions) are guarded so the inverter never wastes headroom trying to fill acoustic nulls.

use std::f64::consts::PI;

use ap_dsp::phase::min_phase_spectrum_from_mag;
use realfft::RealFftPlanner;
use realfft::num_complex::Complex;

use crate::analysis::decay::local_log_median;
use crate::analysis::{LogFreqGrid, half_tukey_weight};

/// Parameters controlling non-minimum-phase and spatial null detection (C4).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NullGuardConfig {
    /// Minimum local magnitude dip depth below neighborhood median (dB) to be considered a null (default `3.5`).
    pub min_dip_db: f64,
    /// Excess group-delay magnitude (in acoustic cycles) above which a dip is flagged as non-minimum-phase (default `0.35`).
    pub excess_gd_threshold_cycles: f64,
    /// Excess group-delay magnitude (in cycles) saturating non-min-phase null severity at `1.0` (default `1.2`).
    pub excess_gd_full_cycles: f64,
    /// Fractional-octave smoothing applied to the null severity mask for smooth filter transitions (default `1/12`).
    pub guard_smoothing_oct: f64,
    /// When `excess_gd_cycles` is unavailable (FR-only `.txt` inputs without IR phase), conservatively
    /// guard dips >= `min_dip_db` instead of silently disabling the non-min-phase guard (DS4, default `true`).
    pub guard_dips_without_phase: bool,
}

impl Default for NullGuardConfig {
    fn default() -> Self {
        Self {
            min_dip_db: 3.5,
            excess_gd_threshold_cycles: 0.35,
            excess_gd_full_cycles: 1.2,
            guard_smoothing_oct: 1.0 / 12.0,
            guard_dips_without_phase: true,
        }
    }
}

/// Per-frequency null guard map consumed by [`crate::design::kirkeby`].
#[derive(Debug, Clone)]
pub struct NullGuardMap {
    pub freqs_hz: Vec<f64>,
    /// Unsmoothed dip depth below local 1-octave median (`>= 0.0` dB).
    pub dip_depth_db: Vec<f64>,
    /// Magnitude of excess group delay in acoustic cycles (`|tau_ex(f) * f|`).
    pub excess_gd_cycles: Vec<f64>,
    /// True where a dip is flagged as non-minimum-phase.
    pub is_non_min_phase_null: Vec<bool>,
    /// True where a dip is flagged as position-dependent (`> 6 dB` spread across positions).
    pub is_position_null: Vec<bool>,
    /// Smooth continuous guard severity in `0.0..=1.0` (`1.0` = strictly zero boost allowed).
    pub null_severity_01: Vec<f64>,
}

/// Compute robust frequency-gated excess group delay magnitude `|tau_ex(f) * f|` (in acoustic cycles)
/// across `grid` by comparing cycle-matched gated IR spectra `H(f)` against their exact cepstral
/// minimum-phase counterparts `H_min(f)` from [`ap_dsp::phase::min_phase_spectrum_from_mag`].
///
/// Uses FDW-aligned band windows (gating out late diffuse reverberation at mid/high frequencies)
/// and takes the local **median** over `±1/12` octave so isolated reverberant unit-circle zeros
/// never false-flag minimum-phase speaker dips (DS2), while maintaining `>= 4x` cepstral padding
/// so deep minimum-phase notches never alias (D7/DS6).
pub fn compute_excess_group_delay_cycles(
    ir: &[f64],
    sample_rate_hz: u32,
    peak_index: usize,
    grid: &LogFreqGrid,
) -> Result<Vec<f64>, String> {
    if ir.is_empty() {
        return Err("excess group delay requires a non-empty impulse response".to_string());
    }
    if sample_rate_hz == 0 {
        return Err("excess group delay sample_rate_hz must be > 0".to_string());
    }
    if peak_index >= ir.len() {
        return Err(format!(
            "excess group delay peak_index {peak_index} out of bounds for IR length {}",
            ir.len()
        ));
    }

    let fs = f64::from(sample_rate_hz);
    let max_avail_post = ir.len() - 1 - peak_index;
    let max_avail_pre = peak_index;

    // 4 cycle-matched post-peak windows (matching FDW physics across bass -> treble) so late
    // diffuse room RT60 tails do not flood 100% of mid/high bins with unit-circle zeros (DS2).
    // (band_max_hz, post_s, pre_s)
    const BANDS: [(f64, f64, f64); 4] = [
        (250.0, 0.200, 0.015),
        (1_000.0, 0.035, 0.008),
        (4_000.0, 0.010, 0.003),
        (f64::INFINITY, 0.0035, 0.0015),
    ];

    let mut planner = RealFftPlanner::<f64>::new();
    let mut band_egd: Vec<(f64, Vec<f64>)> = Vec::with_capacity(BANDS.len());

    for &(_f_hi, post_s, pre_s) in &BANDS {
        let post_n = ((post_s * fs).round() as usize).min(max_avail_post).min(16_000);
        let pre_n = ((pre_s * fs).round() as usize).min(max_avail_pre).min(2_048);
        // Zero-pad >= 4x (up to 131,072) so deep narrow min-phase notches (Q=30, -40 dB) never alias (D7/DS6).
        let fft_len = (post_n + pre_n + 2)
            .saturating_mul(4)
            .next_power_of_two()
            .clamp(16_384, 131_072);
        let half_k = fft_len / 2;

        let mut time_buf = vec![0.0_f64; fft_len];
        time_buf[0] = ir[peak_index];
        for k in 1..=post_n {
            let w = half_tukey_weight(k, post_n, 0.25);
            time_buf[k] = ir[peak_index + k] * w;
        }
        for k in 1..=pre_n {
            let w = half_tukey_weight(k, pre_n, 0.5);
            time_buf[fft_len - k] = ir[peak_index - k] * w;
        }

        let r2c = planner.plan_fft_forward(fft_len);
        let mut scratch = r2c.make_scratch_vec();
        let mut spec = r2c.make_output_vec();
        r2c.process_with_scratch(&mut time_buf, &mut spec, &mut scratch)
            .map_err(|e| format!("excess-phase forward FFT failed: {e}"))?;

        let mag: Vec<f64> = spec.iter().map(|c| c.norm()).collect();
        let h_min = min_phase_spectrum_from_mag(&mag)?;

        // Unit-magnitude excess-phase spectrum: H_ex[k] = normalize(H[k] * conj(H_min[k])).
        let mut h_ex = Vec::with_capacity(spec.len());
        for (&h, &hm) in spec.iter().zip(h_min.iter()) {
            let prod = h * hm.conj();
            let norm = prod.norm();
            if norm > 1e-30 {
                h_ex.push(Complex::new(prod.re / norm, prod.im / norm));
            } else {
                h_ex.push(Complex::new(1.0, 0.0));
            }
        }

        // Wrap-free excess group delay in acoustic cycles per FFT bin.
        let mut bin_gd_cycles = vec![0.0_f64; spec.len()];
        for k in 1..half_k {
            let d_hi = h_ex[k + 1] * h_ex[k].conj();
            let d_lo = h_ex[k] * h_ex[k - 1].conj();
            let dphi = 0.5 * (d_hi.arg() + d_lo.arg());
            bin_gd_cycles[k] = (dphi.abs() * (k as f64)) / (2.0 * PI);
        }

        band_egd.push((fs / (fft_len as f64), bin_gd_cycles));
    }

    // Map onto LogFreqGrid taking the robust **median** over ±1/12 octave within the matching
    // cycle-gated band (rejects isolated unit-circle zero spikes while catching true NMP nulls, DS2).
    let mut out = Vec::with_capacity(grid.len());
    let mut window_vals: Vec<f64> = Vec::new();
    for &f in &grid.freqs_hz {
        let band_idx = BANDS
            .iter()
            .position(|&(f_hi, _, _)| f <= f_hi)
            .unwrap_or(BANDS.len() - 1);
        let (bin_hz, ref bin_gd_cycles) = band_egd[band_idx];
        let half_k = bin_gd_cycles.len() - 1;

        let f_lo = f * 2.0_f64.powf(-1.0 / 12.0);
        let f_hi = f * 2.0_f64.powf(1.0 / 12.0);
        let b0 = ((f_lo / bin_hz).floor() as usize).clamp(1, half_k - 1);
        let b1 = ((f_hi / bin_hz).ceil() as usize).clamp(b0, half_k - 1);

        window_vals.clear();
        window_vals.extend_from_slice(&bin_gd_cycles[b0..=b1]);
        window_vals.sort_by(f64::total_cmp);
        let med = window_vals[window_vals.len() / 2];
        out.push(med);
    }

    Ok(out)
}

/// Build the C4 [`NullGuardMap`] combining unsmoothed dip depth, cepstral excess group delay,
/// and optional multi-position spatial spread flags.
pub fn build_null_guard(
    freqs_hz: &[f64],
    unsmoothed_mag_db: &[f64],
    excess_gd_cycles: Option<&[f64]>,
    position_dependent_mask: Option<&[bool]>,
    cfg: &NullGuardConfig,
) -> Result<NullGuardMap, String> {
    let n = freqs_hz.len();
    if n < 2 || unsmoothed_mag_db.len() != n {
        return Err("build_null_guard requires matching non-empty freqs_hz and magnitude".to_string());
    }
    if let Some(egd) = excess_gd_cycles
        && egd.len() != n
    {
        return Err("excess_gd_cycles length does not match freqs_hz".to_string());
    }
    if let Some(pm) = position_dependent_mask
        && pm.len() != n
    {
        return Err("position_dependent_mask length does not match freqs_hz".to_string());
    }

    let baseline = local_log_median(freqs_hz, unsmoothed_mag_db, 0.5);
    let has_phase_egd = excess_gd_cycles.is_some();
    let egd_vec = excess_gd_cycles
        .map(|s| s.to_vec())
        .unwrap_or_else(|| vec![0.0; n]);

    let mut dip_depth_db = Vec::with_capacity(n);
    let mut is_non_min_phase_null = Vec::with_capacity(n);
    let mut is_position_null = Vec::with_capacity(n);
    let mut raw_severity = Vec::with_capacity(n);

    let egd_span = (cfg.excess_gd_full_cycles - cfg.excess_gd_threshold_cycles).max(0.1);

    for i in 0..n {
        let dip = (baseline[i] - unsmoothed_mag_db[i]).max(0.0);
        dip_depth_db.push(dip);

        let is_dip = dip >= cfg.min_dip_db;
        let egd = egd_vec[i];
        // DS4: when IR phase/EGD is absent (FR-only input), conservatively guard dips >= min_dip_db.
        let nmp = if has_phase_egd {
            is_dip && egd >= cfg.excess_gd_threshold_cycles
        } else {
            is_dip && cfg.guard_dips_without_phase
        };
        let pos = is_dip && position_dependent_mask.and_then(|m| m.get(i).copied()).unwrap_or(false);

        is_non_min_phase_null.push(nmp);
        is_position_null.push(pos);

        let sev = if pos || (!has_phase_egd && nmp) {
            1.0
        } else if nmp {
            let egd_frac = ((egd - cfg.excess_gd_threshold_cycles) / egd_span).clamp(0.0, 1.0);
            // At threshold already guard strongly (0.75 -> 1.0) so non-min-phase nulls are not filled.
            (0.75 + 0.25 * egd_frac).clamp(0.0, 1.0)
        } else {
            0.0
        };
        raw_severity.push(sev);
    }

    // Dilate / smooth severity slightly across ±half_oct using a max-preserving cosine envelope
    // so flagged null centers stay strictly at 1.0 (or their peak severity) with smooth shoulders.
    let null_severity_01 = smooth_envelope_preserve_peaks(freqs_hz, &raw_severity, cfg.guard_smoothing_oct);

    Ok(NullGuardMap {
        freqs_hz: freqs_hz.to_vec(),
        dip_depth_db,
        excess_gd_cycles: egd_vec,
        is_non_min_phase_null,
        is_position_null,
        null_severity_01,
    })
}

/// Smooth shoulder envelope that never lowers a flagged peak (`out[i] >= raw[i]`).
fn smooth_envelope_preserve_peaks(freqs_hz: &[f64], raw: &[f64], oct_width: f64) -> Vec<f64> {
    if oct_width <= 1e-6 || freqs_hz.len() < 3 {
        return raw.to_vec();
    }
    let log2_f: Vec<f64> = freqs_hz.iter().map(|&f| f.max(1e-6).log2()).collect();
    let half_w = 0.5 * oct_width;
    let mut out = raw.to_vec();
    for (i, &val) in raw.iter().enumerate() {
        if val <= 0.0 {
            continue;
        }
        let c = log2_f[i];
        let lo = log2_f.partition_point(|&lf| lf < c - half_w);
        let hi = log2_f.partition_point(|&lf| lf <= c + half_w);
        for j in lo..hi {
            let d = ((log2_f[j] - c) / half_w).clamp(-1.0, 1.0);
            let w = 0.5 * (1.0 + (PI * d).cos());
            let contrib = val * w;
            if contrib > out[j] {
                out[j] = contrib;
            }
        }
    }
    out
}
