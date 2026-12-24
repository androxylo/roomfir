// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Per-band worst-case peak expansion measurement (`peak_expansion.csv`, ULTIMATE §8.2 / §8.4).
//!
//! Measures how much a synthesized FIR can expand time-domain transient peaks in each ISO
//! 1/3-octave band using a deterministic synthetic stress suite (band-limited impulse, windowed
//! tone burst, and band-limited clipped-master square-like burst). Because `H_L` and `H_R` are
//! FFT'd once and convolved exactly in pure `f64`, all 31 bands finish quickly and agree bit-for-bit
//! with `audiophile-player-dsp` UPOLS and `audiophile-player-verify::reference::fft_convolve_oneshot`.

use std::f64::consts::PI;

use realfft::RealFftPlanner;
use serde::{Deserialize, Serialize};

use crate::analysis::mag_to_db;
use crate::report::criteria::ISO_THIRD_OCTAVE_HZ;

/// Worst-case time-domain peak expansion measured in one ISO 1/3-octave band.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PeakExpansionRow {
    pub band_hz: f64,
    pub left_ratio: f64,
    pub left_db: f64,
    pub right_ratio: f64,
    pub right_db: f64,
    pub worst_ratio: f64,
    pub worst_db: f64,
}

/// Complete per-band empirical peak expansion table plus strict mathematical `L1` (`||h||_1`)
/// upper bound published alongside the room profile (RPT3 / ULTIMATE §8.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeakExpansionTable {
    pub sample_rate_hz: u32,
    pub overall_worst_ratio: f64,
    pub overall_worst_db: f64,
    /// Strict mathematical BIBO peak-gain upper bound `max(||h_L||_1, ||h_R||_1)` (linear ratio).
    #[serde(default)]
    pub l1_upper_bound_ratio: f64,
    /// Strict mathematical `L1` upper bound in dB (`20 * log10(l1_upper_bound_ratio)`).
    #[serde(default)]
    pub l1_upper_bound_db: f64,
    pub rows: Vec<PeakExpansionRow>,
}

/// Generate the deterministic unit-peak (`max |x| == 1.0`) stress signals for a 1/3-octave band
/// centered at `band_hz` at sample rate `fs_hz`:
/// 1. Band-limited windowed sinc impulse (1/3-oct bandpass)
/// 2. 5-cycle Hann-windowed tone burst (full length up to 131,072 samples so 20 Hz fits 5+ cycles, RC4)
/// 3. Hard-clipped (square-like) band-limited burst (worst-case transient crest expansion)
/// 4. Band-limited 5-tone multitone spanning `[fc * 2^(-1/6), fc * 2^(+1/6)]`
pub fn band_stress_signals(band_hz: f64, fs_hz: f64) -> Vec<Vec<f64>> {
    // Full >= 5-cycle burst length even down to 20 Hz at 384 kHz (5 * 384000 / 20 = 96,000 samples, RC4).
    let burst_len = ((5.0 * fs_hz / band_hz).ceil() as usize).clamp(512, 131_072);
    let mid = (burst_len / 2) as f64;
    let w0 = 2.0 * PI * band_hz / fs_hz;
    // 1/3-octave half-bandwidth: f_hi - f_lo ~= 0.2315 * f0.
    let bw_hz = 0.2315 * band_hz;
    let wb = PI * bw_hz / fs_hz;

    // 1. Band-limited sinc impulse modulated to band_hz.
    let mut s1 = vec![0.0_f64; burst_len];
    for (n, dst) in s1.iter_mut().enumerate() {
        let k = (n as f64) - mid;
        let hann = 0.5 * (1.0 - (2.0 * PI * (n as f64) / ((burst_len - 1) as f64)).cos());
        let env = if k.abs() < 1e-9 {
            1.0
        } else {
            (wb * k).sin() / (wb * k)
        };
        *dst = hann * env * (w0 * k).cos();
    }
    normalize_unit_peak(&mut s1);

    // 2. 5-cycle Hann-windowed tone burst.
    let mut s2 = vec![0.0_f64; burst_len];
    for (n, dst) in s2.iter_mut().enumerate() {
        let hann = 0.5 * (1.0 - (2.0 * PI * (n as f64) / ((burst_len - 1) as f64)).cos());
        *dst = hann * (w0 * (n as f64)).sin();
    }
    normalize_unit_peak(&mut s2);

    // 3. Clipped-master / quasi-square burst (tanh-saturated + tapered edges).
    let mut s3 = vec![0.0_f64; burst_len];
    for (n, dst) in s3.iter_mut().enumerate() {
        let hann = 0.5 * (1.0 - (2.0 * PI * (n as f64) / ((burst_len - 1) as f64)).cos());
        let sq = (4.0 * (w0 * (n as f64)).sin()).tanh();
        *dst = hann * sq;
    }
    normalize_unit_peak(&mut s3);

    // 4. Band-limited 5-tone Schroeder-phased multitone spanning the 1/3-octave band (RC3).
    let mut s4 = vec![0.0_f64; burst_len];
    let offsets = [-1.0 / 6.0, -1.0 / 12.0, 0.0, 1.0 / 12.0, 1.0 / 6.0];
    for (n, dst) in s4.iter_mut().enumerate() {
        let hann = 0.5 * (1.0 - (2.0 * PI * (n as f64) / ((burst_len - 1) as f64)).cos());
        let mut acc = 0.0_f64;
        for (m, &oct) in offsets.iter().enumerate() {
            let fm = band_hz * 2.0_f64.powf(oct);
            let phi_m = -PI * ((m * (m + 1)) as f64) / (offsets.len() as f64);
            acc += (2.0 * PI * fm * (n as f64) / fs_hz + phi_m).cos();
        }
        *dst = hann * acc;
    }
    normalize_unit_peak(&mut s4);

    vec![s1, s2, s3, s4]
}

fn normalize_unit_peak(x: &mut [f64]) {
    let peak = x.iter().copied().map(f64::abs).fold(0.0_f64, f64::max);
    if peak > 1e-15 {
        let inv = 1.0 / peak;
        for v in x {
            *v *= inv;
        }
    }
}

/// Compute exact worst-case per-band peak expansion across ISO 1/3-octave bands (`20 Hz – 20 kHz`)
/// using pure-`f64` linear FFT convolution against the realized stereo FIR.
///
/// To stay fast even at `524,288` taps, trims trailing taps below `-180 dB` (`1e-9`) solely for
/// FFT padding length while keeping 100% of active filter energy.
pub fn compute_peak_expansion(
    left: &[f64],
    right: &[f64],
    sample_rate_hz: u32,
) -> Result<PeakExpansionTable, String> {
    if left.len() != right.len() || left.is_empty() {
        return Err("compute_peak_expansion requires matching non-empty L/R IRs".to_string());
    }
    if sample_rate_hz == 0 {
        return Err("sample_rate_hz must be > 0".to_string());
    }

    // Active length where |h| > 1e-9 (-180 dB), at least 1024 samples.
    let active_len = left
        .iter()
        .zip(right.iter())
        .rposition(|(&l, &r)| l.abs() > 1e-9 || r.abs() > 1e-9)
        .map(|i| i + 1)
        .unwrap_or(1)
        .max(1_024)
        .min(left.len());

    let max_burst = 131_072usize;
    let fft_len = (active_len + max_burst).next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let c2r = planner.plan_fft_inverse(fft_len);
    let mut r2c_scratch = r2c.make_scratch_vec();
    let mut c2r_scratch = c2r.make_scratch_vec();

    // Precompute H_L and H_R once (already scaled by 1 / fft_len) and retain unscaled |H(f)|
    // so every 1/3-octave row is strictly floored at >= max_{f in band} |H(f)| (RC3 / ULTIMATE §8.4).
    let inv_n = 1.0 / (fft_len as f64);
    let mut time_buf = vec![0.0_f64; fft_len];
    let mut spec_l = r2c.make_output_vec();
    time_buf[..active_len].copy_from_slice(&left[..active_len]);
    r2c.process_with_scratch(&mut time_buf, &mut spec_l, &mut r2c_scratch)
        .map_err(|e| format!("peak_expansion H_L FFT failed: {e}"))?;
    let mag_l_bins: Vec<f64> = spec_l.iter().map(|c| c.norm()).collect();
    let global_gc_l = mag_l_bins.iter().copied().fold(0.0_f64, f64::max);
    for c in &mut spec_l {
        c.re *= inv_n;
        c.im *= inv_n;
    }

    time_buf.fill(0.0);
    let mut spec_r = r2c.make_output_vec();
    time_buf[..active_len].copy_from_slice(&right[..active_len]);
    r2c.process_with_scratch(&mut time_buf, &mut spec_r, &mut r2c_scratch)
        .map_err(|e| format!("peak_expansion H_R FFT failed: {e}"))?;
    let mag_r_bins: Vec<f64> = spec_r.iter().map(|c| c.norm()).collect();
    let global_gc_r = mag_r_bins.iter().copied().fold(0.0_f64, f64::max);
    for c in &mut spec_r {
        c.re *= inv_n;
        c.im *= inv_n;
    }
    let global_gc_lin = global_gc_l.max(global_gc_r).max(1.0);

    let mut x_spec = r2c.make_output_vec();
    let mut prod_spec = r2c.make_output_vec();
    let fs = f64::from(sample_rate_hz);
    let bin_hz = fs / (fft_len as f64);
    let max_bin = fft_len / 2;

    let mut rows = Vec::with_capacity(ISO_THIRD_OCTAVE_HZ.len());
    let mut overall_worst_ratio = global_gc_lin;

    for &band_hz in &ISO_THIRD_OCTAVE_HZ {
        if band_hz >= 0.45 * fs {
            continue;
        }
        // Exact steady-state upper-bound floor over the 1/3-octave band [fc * 2^(-1/6), fc * 2^(+1/6)] (RC3).
        let f_lo = band_hz * 2.0_f64.powf(-1.0 / 6.0);
        let f_hi = band_hz * 2.0_f64.powf(1.0 / 6.0);
        let b0 = ((f_lo / bin_hz).floor() as usize).clamp(0, max_bin);
        let b1 = ((f_hi / bin_hz).ceil() as usize).clamp(b0, max_bin);
        let band_mag_l = mag_l_bins[b0..=b1].iter().copied().fold(0.0_f64, f64::max);
        let band_mag_r = mag_r_bins[b0..=b1].iter().copied().fold(0.0_f64, f64::max);

        let signals = band_stress_signals(band_hz, fs);
        let mut worst_l = band_mag_l;
        let mut worst_r = band_mag_r;

        for sig in &signals {
            time_buf.fill(0.0);
            time_buf[..sig.len()].copy_from_slice(sig);
            r2c.process_with_scratch(&mut time_buf, &mut x_spec, &mut r2c_scratch)
                .map_err(|e| format!("peak_expansion signal FFT failed: {e}"))?;

            // Convolve with L
            for ((dst, &x), &h) in prod_spec.iter_mut().zip(x_spec.iter()).zip(spec_l.iter()) {
                *dst = x * h;
            }
            prod_spec[0].im = 0.0;
            prod_spec[fft_len / 2].im = 0.0;
            c2r.process_with_scratch(&mut prod_spec, &mut time_buf, &mut c2r_scratch)
                .map_err(|e| format!("peak_expansion L IFFT failed: {e}"))?;
            let pk_l = time_buf[..active_len + sig.len() - 1]
                .iter()
                .copied()
                .map(f64::abs)
                .fold(0.0_f64, f64::max);
            worst_l = worst_l.max(pk_l);

            // Convolve with R
            for ((dst, &x), &h) in prod_spec.iter_mut().zip(x_spec.iter()).zip(spec_r.iter()) {
                *dst = x * h;
            }
            prod_spec[0].im = 0.0;
            prod_spec[fft_len / 2].im = 0.0;
            c2r.process_with_scratch(&mut prod_spec, &mut time_buf, &mut c2r_scratch)
                .map_err(|e| format!("peak_expansion R IFFT failed: {e}"))?;
            let pk_r = time_buf[..active_len + sig.len() - 1]
                .iter()
                .copied()
                .map(f64::abs)
                .fold(0.0_f64, f64::max);
            worst_r = worst_r.max(pk_r);
        }

        let worst = worst_l.max(worst_r);
        overall_worst_ratio = overall_worst_ratio.max(worst);
        rows.push(PeakExpansionRow {
            band_hz,
            left_ratio: worst_l,
            left_db: mag_to_db(worst_l),
            right_ratio: worst_r,
            right_db: mag_to_db(worst_r),
            worst_ratio: worst,
            worst_db: mag_to_db(worst),
        });
    }

    let l1_l: f64 = left.iter().map(|v| v.abs()).sum();
    let l1_r: f64 = right.iter().map(|v| v.abs()).sum();
    let l1_upper_bound_ratio = l1_l.max(l1_r).max(overall_worst_ratio);
    Ok(PeakExpansionTable {
        sample_rate_hz,
        overall_worst_ratio,
        overall_worst_db: mag_to_db(overall_worst_ratio),
        l1_upper_bound_ratio,
        l1_upper_bound_db: mag_to_db(l1_upper_bound_ratio),
        rows,
    })
}

/// Format [`PeakExpansionTable`] as CSV (`peak_expansion.csv`, ULTIMATE §2 / §8.2).
pub fn format_peak_expansion_csv(table: &PeakExpansionTable) -> String {
    let mut out =
        String::from("band_hz,left_ratio,left_db,right_ratio,right_db,worst_ratio,worst_db\n");
    for r in &table.rows {
        out.push_str(&format!(
            "{:.1},{:.6},{:.3},{:.6},{:.3},{:.6},{:.3}\n",
            r.band_hz,
            r.left_ratio,
            r.left_db,
            r.right_ratio,
            r.right_db,
            r.worst_ratio,
            r.worst_db
        ));
    }
    out
}
