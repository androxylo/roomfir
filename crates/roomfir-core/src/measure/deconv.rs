// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Farina ESS linear deconvolution, unknown loop-latency recovery, and pre-impulse harmonic
//! distortion extraction (`H2`–`H5`, broadband THD, and capture clipping/overs diagnostics).

use realfft::RealFftPlanner;
use serde::{Deserialize, Serialize};

use crate::analysis::smoothing::smooth_fractional_octave;
use crate::analysis::{LogFreqGrid, argmax_abs, mag_to_db};
use crate::io::HarmonicDistortion;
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
    /// Frequency-resolved fundamental, H2, H3, and noise-floor curves extracted from Farina ESS
    /// pre-impulse harmonic windows (ready for `analyze_harmonics` and H2/H3 distortion plots).
    pub harmonic_spectrum: Option<HarmonicDistortion>,
}

/// Minimum acceptable broadband deconvolution SNR (dB) before rejecting a capture as noise/muted (H2).
pub const MIN_DECONV_SNR_DB: f64 = 8.0;

/// Minimum deconvolved impulse peak amplitude below which a capture is rejected as silence (H2).
pub const MIN_DECONV_PEAK_AMP: f64 = 1e-9;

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

    let fs = f64::from(sweep.config.sample_rate_hz);

    // H2: Search for the direct-arrival peak only across physically plausible arrival latencies:
    // - Lower bound: up to min(n_inv/8, 250 ms) before zero-lag (keeps H2 pre-impulses out).
    // - Upper bound: when a tail buffer is present (`n_rec > n_inv`), bound to the latest start
    //   where a complete sweep still fits (`n_rec - n_inv`), capped at `max(25% of sweep, 2.0 s)`
    //   so late tail noise bursts or neighbouring transients cannot hijack `lag_samples` while
    //   still accommodating WASAPI's lead silence + pre-roll (C2-10).
    let expected_zero_lag = n_inv - 1;
    let max_neg_lag = (n_inv / 8).min((0.25 * fs).round() as usize);
    let search_lo = expected_zero_lag.saturating_sub(max_neg_lag);
    let search_hi = if n_rec > n_inv {
        let max_full_sweep_lag = n_rec - n_inv;
        // Accommodate WasapiHardwareTransceiver's 1.2 s DAC warm-up + 0.35 s capture pre-roll + OS jitter.
        let max_plausible_lag =
            ((0.25 * n_inv as f64).round() as usize).max((2.0 * fs).round() as usize);
        (expected_zero_lag + max_full_sweep_lag.min(max_plausible_lag) + 1).min(conv_len)
    } else {
        conv_len
    };
    let rel_peak = argmax_abs(&full_ir[search_lo..search_hi])
        .ok_or_else(|| "deconvolved IR is empty".to_string())?;
    let peak_idx = search_lo + rel_peak;
    let peak_val = full_ir[peak_idx].abs();
    if !peak_val.is_finite() || peak_val <= MIN_DECONV_PEAK_AMP {
        return Err(format!(
            "deconvolved sweep contains only silence (peak={peak_val:.3e} <= {MIN_DECONV_PEAK_AMP:.1e})"
        ));
    }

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
    let mut mid_pows: Vec<f64> = x_spec[b_mid0..=b_mid1]
        .iter()
        .map(|c| c.norm_sqr())
        .collect();
    mid_pows.sort_by(f64::total_cmp);
    let ref_pow = mid_pows[mid_pows.len() / 2].max(1e-18);
    let beta_in = ref_pow * 1e-8;
    let beta_out = ref_pow * 1e2;

    // SWP2: Guarantee H2 pre-impulse (at L*ln(2) before direct peak) stays outside the extracted
    // linear IR pre-window so short sweeps never contaminate the correction IR with harmonic bleed.
    let h2_sep_s = sweep.rate_l_s * (2.0_f64).ln();
    if !h2_sep_s.is_finite() || h2_sep_s < 0.015 {
        return Err(format!(
            "sweep too short for clean Farina H2 separation (L*ln(2) = {h2_sep_s:.4} s < 0.015 s)"
        ));
    }
    let max_h2_free_pre_s = (0.60 * h2_sep_s).min(0.100);
    // Shift output impulse to `pre_samples` (up to 100 ms pre-peak preserves low-frequency sinc).
    let pre_samples = ((max_h2_free_pre_s * fs).round() as usize)
        .min(fft_len / 8)
        .max(16);
    let shift_samples = (pre_samples as f64) - (lag_samples as f64);
    let two_pi_over_k = 2.0 * std::f64::consts::PI / (fft_len as f64);
    let spec_len = x_spec.len();
    for k in 0..spec_len {
        let f = (k as f64) * bin_hz;
        let w_band =
            if f <= 0.0 || f < sweep.config.start_hz * 0.65 || f > sweep.config.end_hz * 1.35 {
                0.0
            } else if f < sweep.config.start_hz {
                let t = ((f / (sweep.config.start_hz * 0.65)).ln() / (1.0 / 0.65_f64).ln())
                    .clamp(0.0, 1.0);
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
    // SWP1: never override the buffer-edge clamp with `.max(64)`; return Err on truncated captures.
    let fund_win_half = ((0.015 * fs).round() as usize)
        .min(peak_idx)
        .min(conv_len.saturating_sub(1 + peak_idx));
    if fund_win_half < 64 {
        return Err(format!(
            "deconvolved IR peak at sample {peak_idx} is too close to buffer edge (conv_len={conv_len}, usable half-window={fund_win_half} < 64)"
        ));
    }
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
                * (1.0
                    - (2.0 * std::f64::consts::PI * (i as f64) / ((len - 1).max(1) as f64)).cos());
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

    // Estimate background noise power per bin in a quiet harmonic-free region (C2-8, C2-9).
    // Compare pre-H5 (`peak_idx - L*ln(5) - 60ms`) against the harmonic-free gap between H2 and
    // the direct impulse (`peak_idx - min(100ms, 0.5*L*ln(2))`). If pre-H5 is polluted by a
    // USB-mic stream-open transient (>6 dB louder than the H2 gap), switch ALL downstream noise
    // estimates (SNR, harmonic `nk_e`, and harmonic noise-floor curve) to the cleaner gap window;
    // when both are clean/comparable, keep pre-H5 and use the mean of both for SNR to avoid `min`
    // upward bias (C2-8).
    let h5_offset = (sweep.rate_l_s * (5.0_f64).ln() * fs).round() as usize;
    let pre_h5_center = peak_idx.saturating_sub(h5_offset + (0.060 * fs) as usize);
    let pre_h5_half = fund_win_half
        .min(pre_h5_center)
        .min(conv_len.saturating_sub(1 + pre_h5_center));

    // C2-9: keep the SNR band strictly inside the active sweep interior (`1.25*start .. 0.75*end`)
    // without absolute 150/300 Hz floors that would push LF-only sweeps out of band.
    let f_base_hi = (sweep.config.end_hz * 0.75)
        .min(15_000.0)
        .max(sweep.config.start_hz * 1.15);
    let lf_floor = if f_base_hi >= 600.0 { 150.0 } else { 20.0 };
    let f_base_lo = (sweep.config.start_hz * 1.25)
        .max(lf_floor)
        .min(f_base_hi / 1.5)
        .max(sweep.config.start_hz);
    let fund_energy = band_energy(
        peak_idx,
        fund_win_half,
        f_base_lo,
        f_base_hi,
        &mut h_buf,
        &mut h_spec,
        &mut h_scratch,
    )?;
    let pre_h5_energy = if pre_h5_half >= 32 {
        Some(band_energy(
            pre_h5_center,
            pre_h5_half,
            f_base_lo,
            f_base_hi,
            &mut h_buf,
            &mut h_spec,
            &mut h_scratch,
        )?)
    } else {
        None
    };

    let h2_gap_s = sweep.rate_l_s * (2.0_f64).ln();
    let gap_candidate = if h2_gap_s >= 0.12 {
        let gap_offset = ((0.5 * h2_gap_s).min(0.100) * fs).round() as usize;
        let gap_center = peak_idx.saturating_sub(gap_offset);
        let gap_half = fund_win_half
            .min(gap_center)
            .min(conv_len.saturating_sub(1 + gap_center));
        if gap_half >= 32 {
            band_energy(
                gap_center,
                gap_half,
                f_base_lo,
                f_base_hi,
                &mut h_buf,
                &mut h_spec,
                &mut h_scratch,
            )
            .ok()
            .map(|e| (gap_center, gap_half, e))
        } else {
            None
        }
    } else {
        None
    };

    let (noise_center, noise_half, noise_energy) = match (pre_h5_energy, gap_candidate) {
        (Some(e_pre), Some((g_ctr, g_half, e_gap))) => {
            if e_gap < e_pre * 0.25 {
                // Pre-H5 is >6 dB louder (polluted by stream-open transient): use gap everywhere.
                (g_ctr, g_half, e_gap)
            } else if e_pre < e_gap * 0.25 {
                // Gap contains H2 reverberant tail: use pre-H5 everywhere.
                (pre_h5_center, pre_h5_half, e_pre)
            } else {
                // Both clean & comparable: use pre-H5 window and average energies for unbiased SNR.
                (pre_h5_center, pre_h5_half, 0.5 * (e_pre + e_gap))
            }
        }
        (Some(e_pre), None) => (pre_h5_center, pre_h5_half, e_pre),
        (None, Some((g_ctr, g_half, e_gap))) => (g_ctr, g_half, e_gap),
        (None, None) => (pre_h5_center, pre_h5_half, 1e-24),
    };
    let snr_db = if fund_energy > 0.0 && noise_energy > 1e-24 {
        10.0 * (fund_energy / noise_energy).log10()
    } else if fund_energy > 1e-12 {
        120.0
    } else {
        0.0
    };
    // H2: Reject muted, wrong-input, or noise-dominated captures before they can poison filter design.
    if !fund_energy.is_finite() || fund_energy <= 1e-12 {
        return Err(format!(
            "deconvolved sweep fundamental energy is below silence floor ({fund_energy:.3e})"
        ));
    }
    if !snr_db.is_finite() || snr_db < MIN_DECONV_SNR_DB {
        return Err(format!(
            "deconvolved sweep SNR ({snr_db:.1} dB) is below minimum {MIN_DECONV_SNR_DB:.1} dB floor (muted mic, wrong input device, or excessive room noise)"
        ));
    }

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
        // Compare H_k and H_1 over the exact same interior harmonic band [max(f_base_lo, k*f1*3), f_base_hi].
        let fk_lo = (sweep.config.start_hz * (k as f64) * 3.0).max(f_base_lo);
        if fk_lo >= f_base_hi * 0.85 {
            continue;
        }
        let hk_e = band_energy(
            center,
            half_w,
            fk_lo,
            f_base_hi,
            &mut h_buf,
            &mut h_spec,
            &mut h_scratch,
        )?;
        let h1_e = band_energy(
            peak_idx,
            half_w,
            fk_lo,
            f_base_hi,
            &mut h_buf,
            &mut h_spec,
            &mut h_scratch,
        )?;
        let nk_e = if noise_half >= half_w {
            band_energy(
                noise_center,
                half_w,
                fk_lo,
                f_base_hi,
                &mut h_buf,
                &mut h_spec,
                &mut h_scratch,
            )?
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

    // Frequency-resolved H1, H2, H3, and noise-floor curves from Farina pre-impulse windows.
    // Exact Farina ESS frequency mapping: order-k energy at FFT bin `k * f_fund` inside the
    // pre-impulse window centered at `peak_idx - L * ln(k)` corresponds to fundamental `f_fund`!
    let harmonic_spectrum =
        extract_farina_harmonic_spectrum(&full_ir, peak_idx, noise_center, sweep, fs, &mut planner)
            .ok();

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
        harmonic_spectrum,
    })
}

fn extract_farina_harmonic_spectrum(
    full_ir: &[f64],
    peak_idx: usize,
    noise_center: usize,
    sweep: &ExponentialSweep,
    fs: f64,
    planner: &mut RealFftPlanner<f64>,
) -> Result<HarmonicDistortion, String> {
    let conv_len = full_ir.len();
    let f_min = (sweep.config.start_hz * 1.4).clamp(25.0, 100.0);
    let f_max = (sweep.config.end_hz * 0.45).min(10_000.0).max(f_min * 2.0);
    let grid = LogFreqGrid::new(f_min, f_max, 24.0)?;

    // Use a generous window (up to 40 ms half-width, clamped safely inside H2/H3 separation gaps)
    // so bass harmonics down to 30-40 Hz have clean spectral resolution without window overlap!
    let off2 = (sweep.rate_l_s * 2.0_f64.ln() * fs).round() as usize;
    let off3 = (sweep.rate_l_s * 3.0_f64.ln() * fs).round() as usize;
    let off4 = (sweep.rate_l_s * 4.0_f64.ln() * fs).round() as usize;
    if off3 >= peak_idx {
        return Err("sweep too short to separate H2/H3 pre-impulses".to_string());
    }
    let gap_23 = off3.saturating_sub(off2);
    let gap_34 = off4.saturating_sub(off3);
    let max_half = ((0.045 * fs).round() as usize)
        .min((gap_23.min(gap_34) as f64 * 0.35) as usize)
        .min(peak_idx.saturating_sub(off3))
        .min(conv_len.saturating_sub(1 + peak_idx));
    if max_half < 64 {
        return Err(
            "harmonic separation window too narrow for frequency-resolved spectrum".to_string(),
        );
    }

    let fft_len = ((2 * max_half + 1) * 2)
        .next_power_of_two()
        .clamp(4_096, 32_768);
    let r2c = planner.plan_fft_forward(fft_len);
    let mut scratch = r2c.make_scratch_vec();
    let mut buf = vec![0.0_f64; fft_len];
    let bin_hz = fs / (fft_len as f64);
    let max_bin = fft_len / 2;

    let mut fft_window_mag_db = |center: usize| -> Result<Vec<f64>, String> {
        buf.fill(0.0);
        let len = 2 * max_half + 1;
        let denom = (len - 1).max(1) as f64;
        let mut win_sum = 0.0_f64;
        for (i, dst) in buf.iter_mut().enumerate().take(len) {
            let w = 0.5 * (1.0 - (2.0 * std::f64::consts::PI * (i as f64) / denom).cos());
            *dst = full_ir[center - max_half + i] * w;
            win_sum += w;
        }
        let mut spec = r2c.make_output_vec();
        r2c.process_with_scratch(&mut buf, &mut spec, &mut scratch)
            .map_err(|e| format!("harmonic spectrum FFT failed: {e}"))?;
        let norm = 1.0 / win_sum.max(1e-12);
        Ok(spec.iter().map(|c| mag_to_db(c.norm() * norm)).collect())
    };

    let spec_h1 = fft_window_mag_db(peak_idx)?;
    let spec_h2 = fft_window_mag_db(peak_idx - off2)?;
    let spec_h3 = fft_window_mag_db(peak_idx - off3)?;
    let spec_noise = if noise_center >= max_half && noise_center + max_half < conv_len {
        fft_window_mag_db(noise_center)?
    } else {
        spec_h1.iter().map(|&v| v - 80.0).collect()
    };

    let interp_bin = |spec_db: &[f64], freq_hz: f64| -> f64 {
        if freq_hz >= fs * 0.47 || freq_hz <= 0.0 {
            return -140.0;
        }
        let bf = (freq_hz / bin_hz).clamp(0.0, max_bin as f64);
        let i0 = (bf.floor() as usize).min(max_bin);
        let i1 = (i0 + 1).min(max_bin);
        let frac = bf - (i0 as f64);
        spec_db[i0] + frac * (spec_db[i1] - spec_db[i0])
    };

    let n = grid.len();
    let mut raw_h1 = Vec::with_capacity(n);
    let mut raw_h2 = Vec::with_capacity(n);
    let mut raw_h3 = Vec::with_capacity(n);
    let mut raw_nf = Vec::with_capacity(n);

    for &f in &grid.freqs_hz {
        let h1 = interp_bin(&spec_h1, f);
        let nf = interp_bin(&spec_noise, f);
        let h2 = if 2.0 * f <= sweep.config.end_hz * 0.95 {
            interp_bin(&spec_h2, 2.0 * f)
        } else {
            -140.0
        };
        let h3 = if 3.0 * f <= sweep.config.end_hz * 0.95 {
            interp_bin(&spec_h3, 3.0 * f)
        } else {
            -140.0
        };
        raw_h1.push(h1);
        raw_h2.push(h2);
        raw_h3.push(h3);
        raw_nf.push(nf);
    }

    // 1/6-oct power smoothing produces clean, readable distortion curves without hiding real peaks.
    let fundamental_spl_db = smooth_fractional_octave(&grid.freqs_hz, &raw_h1, 1.0 / 6.0)?;
    let h2_sm = smooth_fractional_octave(&grid.freqs_hz, &raw_h2, 1.0 / 6.0)?;
    let h3_sm = smooth_fractional_octave(&grid.freqs_hz, &raw_h3, 1.0 / 6.0)?;
    let noise_floor_spl_db = smooth_fractional_octave(&grid.freqs_hz, &raw_nf, 1.0 / 3.0)?;

    Ok(HarmonicDistortion {
        freqs_hz: grid.freqs_hz,
        fundamental_spl_db,
        harmonics_spl_db: vec![h2_sm, h3_sm],
        noise_floor_spl_db,
    })
}
