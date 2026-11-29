// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Farina ESS linear deconvolution, unknown loop-latency recovery, and pre-impulse harmonic
//! distortion extraction (`H2`–`H5`, broadband THD, and capture clipping/overs diagnostics).

use realfft::RealFftPlanner;
use serde::{Deserialize, Serialize};

use crate::analysis::argmax_abs;
use crate::measure::sweep::ExponentialSweep;

/// Summary of harmonic distortion extracted from Farina pre-impulse windows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SweepDistortionMetrics {
    /// Broadband RMS THD percentage (`100 * sqrt(sum_{k=2..5} E_k / E_1)`).
    pub broadband_thd_percent: f64,
    /// Per-order broadband relative level in dBc (`(order, dbc)` for H2..H5).
    pub harmonic_orders_dbc: Vec<(usize, f64)>,
    /// Estimated impulse-to-noise-floor SNR in dB.
    pub snr_db: f64,
    /// Peak absolute captured sample (`>= 0.0`).
    pub capture_peak_abs: f64,
    /// Number of captured samples hitting full-scale clipping (`|x| >= 0.9999`).
    pub capture_clipped_samples: usize,
}

/// Complete deconvolved impulse response and distortion/timing metadata from a recorded ESS pass.
#[derive(Debug, Clone)]
pub struct DeconvolvedSweep {
    pub sample_rate_hz: u32,
    /// Extracted causal impulse response (`ir_peak_index` marks the direct arrival peak).
    pub ir: Vec<f64>,
    pub ir_peak_index: usize,
    /// Recovered loop latency in samples (`peak_idx - (sweep_len - 1)`), absorbing DAC/mic delay.
    pub lag_samples: isize,
    /// Recovered loop latency in milliseconds.
    pub lag_ms: f64,
    pub distortion: SweepDistortionMetrics,
}

/// Deconvolve a recorded mono microphone capture against the [`ExponentialSweep`] that produced it,
/// recovering the causal room impulse response (up to `max_ir_s` post-peak), loop latency, and
/// Farina pre-impulse harmonic distortion (`H2`–`H5`).
pub fn deconvolve_sweep(
    recorded: &[f64],
    sweep: &ExponentialSweep,
    max_ir_s: f64,
) -> Result<DeconvolvedSweep, String> {
    if recorded.is_empty() {
        return Err("cannot deconvolve an empty recording".to_string());
    }
    if recorded.iter().any(|v| !v.is_finite()) {
        return Err("recorded sweep contains non-finite samples".to_string());
    }
    if !max_ir_s.is_finite() || max_ir_s <= 0.0 {
        return Err(format!("invalid max_ir_s={max_ir_s}"));
    }

    let mut capture_peak_abs = 0.0_f64;
    let mut capture_clipped_samples = 0usize;
    for &s in recorded {
        let a = s.abs();
        if a > capture_peak_abs {
            capture_peak_abs = a;
        }
        if a >= 0.9999 {
            capture_clipped_samples += 1;
        }
    }

    let n_rec = recorded.len();
    let n_inv = sweep.inverse_filter.len();
    let conv_len = n_rec + n_inv - 1;
    let fft_len = conv_len.next_power_of_two();

    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let c2r = planner.plan_fft_inverse(fft_len);
    let mut r2c_scratch = r2c.make_scratch_vec();
    let mut c2r_scratch = c2r.make_scratch_vec();

    let mut buf = vec![0.0_f64; fft_len];
    buf[..n_rec].copy_from_slice(recorded);
    let mut rec_spec = r2c.make_output_vec();
    r2c.process_with_scratch(&mut buf, &mut rec_spec, &mut r2c_scratch)
        .map_err(|e| format!("deconv recording FFT failed: {e}"))?;

    buf.fill(0.0);
    buf[..n_inv].copy_from_slice(&sweep.inverse_filter);
    let mut inv_spec = r2c.make_output_vec();
    r2c.process_with_scratch(&mut buf, &mut inv_spec, &mut r2c_scratch)
        .map_err(|e| format!("deconv inverse FFT failed: {e}"))?;

    let inv_n = 1.0 / (fft_len as f64);
    for (r, &iv) in rec_spec.iter_mut().zip(inv_spec.iter()) {
        let p = *r * iv;
        r.re = p.re * inv_n;
        r.im = p.im * inv_n;
    }
    rec_spec[0].im = 0.0;
    let last_bin = rec_spec.len() - 1;
    rec_spec[last_bin].im = 0.0;

    let mut full_ir = vec![0.0_f64; fft_len];
    c2r.process_with_scratch(&mut rec_spec, &mut full_ir, &mut c2r_scratch)
        .map_err(|e| format!("deconv inverse FFT failed: {e}"))?;
    full_ir.truncate(conv_len);

    // Search for direct arrival peak across the valid linear-IR window (near/after n_inv - 1,
    // allowing up to ±25% of sweep length for unknown loop latency).
    let expected_zero_lag = n_inv - 1;
    let search_lo = expected_zero_lag.saturating_sub(n_inv / 4);
    let search_hi = conv_len;
    let rel_peak = argmax_abs(&full_ir[search_lo..search_hi])
        .ok_or_else(|| "deconvolved IR is empty".to_string())?;
    let peak_idx = search_lo + rel_peak;
    let peak_val = full_ir[peak_idx].abs();
    if peak_val <= 1e-12 {
        return Err("deconvolved sweep contains only silence (no signal detected)".to_string());
    }

    let fs = f64::from(sweep.config.sample_rate_hz);
    let lag_samples = (peak_idx as isize) - (expected_zero_lag as isize);
    let lag_ms = (lag_samples as f64) / fs * 1_000.0;

    // For exact Fresnel-free linear IR extraction across [start_hz, end_hz], refine the linear IR
    // via regularized frequency-domain division `R(f) * conj(X(f)) / (|X(f)|^2 + beta(f))` with
    // zero inverse-filter truncation (keeping Farina time-domain `full_ir` above for harmonic separation!).
    buf.fill(0.0);
    buf[..n_rec].copy_from_slice(recorded);
    let mut r_spec2 = r2c.make_output_vec();
    r2c.process_with_scratch(&mut buf, &mut r_spec2, &mut r2c_scratch)
        .map_err(|e| format!("linear deconv recording FFT failed: {e}"))?;

    buf.fill(0.0);
    buf[..sweep.samples.len()].copy_from_slice(&sweep.samples);
    let mut x_spec = r2c.make_output_vec();
    r2c.process_with_scratch(&mut buf, &mut x_spec, &mut r2c_scratch)
        .map_err(|e| format!("linear deconv sweep FFT failed: {e}"))?;

    let bin_hz = fs / (fft_len as f64);
    let b_mid0 = (((sweep.config.start_hz * 3.0).max(100.0) / bin_hz).ceil() as usize)
        .clamp(1, x_spec.len() - 1);
    let b_mid1 = (((sweep.config.end_hz * 0.4).max(400.0) / bin_hz).floor() as usize)
        .clamp(b_mid0, x_spec.len() - 1);
    let mut mid_pows: Vec<f64> = x_spec[b_mid0..=b_mid1].iter().map(|c| c.norm_sqr()).collect();
    mid_pows.sort_by(f64::total_cmp);
    let ref_pow = mid_pows[mid_pows.len() / 2].max(1e-18);
    let beta_in = ref_pow * 1e-8;
    let beta_out = ref_pow * 1e2;

    // Shift output impulse to `pre_samples` (100 ms pre-peak preserves low-frequency band-limit sinc).
    let pre_samples = ((0.100 * fs).round() as usize).min(fft_len / 8);
    let shift_samples = (pre_samples as f64) - (lag_samples as f64);
    let two_pi_over_k = 2.0 * std::f64::consts::PI / (fft_len as f64);
    let spec_len = x_spec.len();
    for k in 0..spec_len {
        let f = (k as f64) * bin_hz;
        let w_band = if f <= 0.0 || f < sweep.config.start_hz * 0.65 || f > sweep.config.end_hz * 1.35 {
            0.0
        } else if f < sweep.config.start_hz {
            let t = ((f / (sweep.config.start_hz * 0.65)).ln() / (1.0 / 0.65_f64).ln()).clamp(0.0, 1.0);
            0.5 * (1.0 - (std::f64::consts::PI * t).cos())
        } else if f > sweep.config.end_hz {
            let t = ((sweep.config.end_hz * 1.35 / f).ln() / (1.35_f64).ln()).clamp(0.0, 1.0);
            0.5 * (1.0 - (std::f64::consts::PI * t).cos())
        } else {
            1.0
        };
        let beta = beta_in * w_band + beta_out * (1.0 - w_band);
        let x = x_spec[k];
        let denom = x.norm_sqr() + beta;
        let angle = -two_pi_over_k * (k as f64) * shift_samples;
        let rot = realfft::num_complex::Complex::new(angle.cos(), angle.sin());
        let h = (r_spec2[k] * x.conj() / denom) * rot * w_band;
        r_spec2[k].re = h.re * inv_n;
        r_spec2[k].im = h.im * inv_n;
    }
    r_spec2[0].im = 0.0;
    r_spec2[spec_len - 1].im = 0.0;

    let mut lin_ir_buf = vec![0.0_f64; fft_len];
    c2r.process_with_scratch(&mut r_spec2, &mut lin_ir_buf, &mut c2r_scratch)
        .map_err(|e| format!("linear deconv IFFT failed: {e}"))?;

    let post_samples = ((max_ir_s * fs).round() as usize)
        .min(fft_len.saturating_sub(pre_samples + 1))
        .max(1);
    let ir = lin_ir_buf[..=(pre_samples + post_samples)].to_vec();
    let ir_peak_index = argmax_abs(&ir).unwrap_or(pre_samples);

    // Farina pre-impulse harmonic extraction in the interior passband (avoids sweep-edge sinc leakage):
    // order k lands at `dt_k = L * ln(k)` BEFORE `peak_idx`.
    let fund_win_half = ((0.015 * fs).round() as usize)
        .min(peak_idx)
        .min(conv_len - 1 - peak_idx)
        .max(64);
    let harm_fft_len = ((2 * fund_win_half + 1) * 2).next_power_of_two().max(2_048);
    let h_r2c = planner.plan_fft_forward(harm_fft_len);
    let mut h_scratch = h_r2c.make_scratch_vec();
    let mut h_buf = vec![0.0_f64; harm_fft_len];
    let mut h_spec = h_r2c.make_output_vec();
    let h_bin_hz = fs / (harm_fft_len as f64);

    let band_energy = |center: usize,
                       half_w: usize,
                       f_lo: f64,
                       f_hi: f64,
                       buf: &mut [f64],
                       spec: &mut [realfft::num_complex::Complex<f64>],
                       scratch: &mut [realfft::num_complex::Complex<f64>]|
     -> Result<f64, String> {
        buf.fill(0.0);
        let len = 2 * half_w + 1;
        for (i, dst) in buf.iter_mut().enumerate().take(len) {
            // Hann window isolates the harmonic impulse cleanly without rectangular sidelobe leakage.
            let w = 0.5
                * (1.0 - (2.0 * std::f64::consts::PI * (i as f64) / ((len - 1).max(1) as f64)).cos());
            *dst = full_ir[center - half_w + i] * w;
        }
        h_r2c
            .process_with_scratch(buf, spec, scratch)
            .map_err(|e| format!("harmonic FFT failed: {e}"))?;
        let b0 = ((f_lo / h_bin_hz).ceil() as usize).clamp(1, spec.len() - 1);
        let b1 = ((f_hi / h_bin_hz).floor() as usize).clamp(b0, spec.len() - 1);
        let e: f64 = spec[b0..=b1].iter().map(|c| c.norm_sqr()).sum();
        Ok(e)
    };

    // Estimate background noise power per bin in a quiet pre-H5 region.
    let h5_offset = (sweep.rate_l_s * (5.0_f64).ln() * fs).round() as usize;
    let noise_center = peak_idx.saturating_sub(h5_offset + (0.060 * fs) as usize);
    let noise_half = fund_win_half
        .min(noise_center)
        .min(conv_len.saturating_sub(1 + noise_center));
    let f_base_lo = (sweep.config.start_hz * 4.0).max(150.0);
    let f_base_hi = (sweep.config.end_hz * 0.75).min(15_000.0).max(f_base_lo * 1.5);
    let fund_energy = band_energy(
        peak_idx,
        fund_win_half,
        f_base_lo,
        f_base_hi,
        &mut h_buf,
        &mut h_spec,
        &mut h_scratch,
    )?;
    let noise_energy = if noise_half >= 32 {
        band_energy(
            noise_center,
            noise_half,
            f_base_lo,
            f_base_hi,
            &mut h_buf,
            &mut h_spec,
            &mut h_scratch,
        )?
    } else {
        1e-24
    };
    let snr_db = if fund_energy > 0.0 && noise_energy > 1e-24 {
        10.0 * (fund_energy / noise_energy).log10()
    } else {
        120.0
    };

    let mut harmonic_orders_dbc = Vec::new();
    let mut total_harm_ratio = 0.0_f64;
    for k in 2usize..=5 {
        let offset = (sweep.rate_l_s * (k as f64).ln() * fs).round() as usize;
        if offset >= peak_idx {
            continue;
        }
        let center = peak_idx - offset;
        let prev_offset = (sweep.rate_l_s * ((k - 1) as f64).ln() * fs).round() as usize;
        let next_offset = (sweep.rate_l_s * ((k + 1) as f64).ln() * fs).round() as usize;
        let gap_hi = offset.saturating_sub(prev_offset);
        let gap_lo = next_offset.saturating_sub(offset);
        let half_w = ((gap_hi.min(gap_lo) as f64 * 0.30) as usize)
            .min(fund_win_half)
            .min(center)
            .min(conv_len - 1 - center);
        if half_w < 32 {
            continue;
        }
        // Compare H_k and H_1 over the exact same interior harmonic band [max(150, k*f1*4), f_base_hi].
        let fk_lo = (sweep.config.start_hz * (k as f64) * 3.0).max(f_base_lo);
        if fk_lo >= f_base_hi * 0.85 {
            continue;
        }
        let hk_e = band_energy(center, half_w, fk_lo, f_base_hi, &mut h_buf, &mut h_spec, &mut h_scratch)?;
        let h1_e = band_energy(peak_idx, half_w, fk_lo, f_base_hi, &mut h_buf, &mut h_spec, &mut h_scratch)?;
        let nk_e = if noise_half >= half_w {
            band_energy(noise_center, half_w, fk_lo, f_base_hi, &mut h_buf, &mut h_spec, &mut h_scratch)?
        } else {
            0.0
        };
        let net_e = (hk_e - nk_e).max(0.0);
        let ratio = if h1_e > 1e-24 { net_e / h1_e } else { 0.0 };
        total_harm_ratio += ratio;
        let dbc = if ratio > 1e-12 {
            10.0 * ratio.log10()
        } else {
            -120.0
        };
        harmonic_orders_dbc.push((k, dbc));
    }

    let broadband_thd_percent = 100.0 * total_harm_ratio.sqrt();

    Ok(DeconvolvedSweep {
        sample_rate_hz: sweep.config.sample_rate_hz,
        ir,
        ir_peak_index,
        lag_samples,
        lag_ms,
        distortion: SweepDistortionMetrics {
            broadband_thd_percent,
            harmonic_orders_dbc,
            snr_db,
            capture_peak_abs,
            capture_clipped_samples,
        },
    })
}
