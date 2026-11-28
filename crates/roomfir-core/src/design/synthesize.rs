// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Direct independent minimum-phase FIR synthesis at `352,800 Hz` and `384,000 Hz` (`8fS`).
//!
//! Synthesizes each target rate independently by dense frequency sampling + [`ap_dsp::phase::min_phase_spectrum_from_mag`],
//! avoiding sample-rate conversion artifacts, enforcing exact flat unity above the measurement
//! band up to `8fS / 2` (C7), folding sub-sample + integer inter-channel delay at `8fS` (C6),
//! tapering the tail with reported truncation error, and measuring exact `G_c` / `L1` directly on
//! the realized FIR via [`ap_dsp::convolution::measure_stereo_ir_gains`].

use std::f64::consts::PI;

use ap_dsp::convolution::{StereoIrGainMetrics, measure_stereo_ir_gains};
use ap_dsp::phase::{MAX_CEPSTRUM_K, min_phase_spectrum_from_mag};
use realfft::RealFftPlanner;
use realfft::num_complex::Complex;

use crate::analysis::{db_to_mag, mag_to_db};
use crate::design::kirkeby::CorrectionCurve;

/// Synthesized stereo FIR filter at one target `8fS` rate (`352,800` or `384,000` Hz).
#[derive(Debug, Clone)]
pub struct SynthesizedStereoFilter {
    pub sample_rate_hz: u32,
    pub taps: usize,
    pub left: Vec<f64>,
    pub right: Vec<f64>,
    /// Exact realized `G_c` and `L1` measured on `(left, right)` by `ap-dsp` (Review #1 Gap 1).
    pub realized_gains: StereoIrGainMetrics,
    /// Worst-case tail truncation energy ratio `max(L, R)` in dB (target `<= -120 dB`).
    pub truncation_error_db: f64,
    /// Maximum deviation from flat passband/ultrasonic reference above measurement edge (dB, C7).
    pub ultrasonic_max_dev_db: f64,
    /// Folded delay applied in samples at `sample_rate_hz`: `(left_samples, right_samples)`.
    pub folded_delay_samples: (f64, f64),
    /// Constant gain (in dB, `<= 0.0`) held above the measurement band (0.0 dB = exact 1.0 unity).
    pub ultrasonic_ref_db: f64,
}

/// Synthesize one channel's minimum-phase FIR directly at `target_rate_hz` with optional
/// integer + exact frequency-domain fractional delay `delay_s >= 0.0` and global passband gain
/// offset `global_gain_db <= 0.0`.
pub fn synthesize_channel_min_phase(
    corr: &CorrectionCurve,
    meas_sample_rate_hz: u32,
    target_rate_hz: u32,
    taps: usize,
    delay_s: f64,
    global_gain_db: f64,
) -> Result<(Vec<f64>, f64, f64), String> {
    if taps < 4_096 || !taps.is_power_of_two() || taps > MAX_CEPSTRUM_K {
        return Err(format!(
            "synthesize taps must be a power of two in [4096, {MAX_CEPSTRUM_K}], got {taps}"
        ));
    }
    if target_rate_hz == 0 || meas_sample_rate_hz == 0 {
        return Err("sample rates must be > 0".to_string());
    }
    if !delay_s.is_finite() || delay_s < 0.0 {
        return Err(format!("invalid channel delay_s={delay_s}"));
    }

    // Use 2x FFT oversampling when it fits within ap-dsp's MAX_CEPSTRUM_K (2^20) to keep
    // cepstral circular wrap-around negligible.
    let k_fft = taps.saturating_mul(2).min(MAX_CEPSTRUM_K);
    let half_k = k_fft / 2;
    let spec_len = half_k + 1;

    let fs_out = f64::from(target_rate_hz);
    let bin_hz = fs_out / (k_fft as f64);
    let meas_edge_hz = 0.45 * f64::from(meas_sample_rate_hz);
    let corr_f_min = corr.freqs_hz[0];
    let corr_f_max = corr.freqs_hz[corr.freqs_hz.len() - 1].min(meas_edge_hz);
    let base_gain_lin = db_to_mag(global_gain_db);

    // 1. Sample magnitude spectrum |C(f)| across [0, fs_out/2].
    //    Above corr_f_max (up to 8fS/2 = 176.4/192 kHz), magnitude is EXACTLY `base_gain_lin` (C7).
    let mut mag = vec![base_gain_lin; spec_len];
    let mut src_idx = 0usize;
    let src_last = corr.freqs_hz.len() - 1;

    for (k, slot) in mag.iter_mut().enumerate().take(spec_len) {
        let f = (k as f64) * bin_hz;
        if f <= corr_f_min || f >= corr_f_max {
            *slot = base_gain_lin;
            continue;
        }
        while src_idx + 1 < src_last && corr.freqs_hz[src_idx + 1] < f {
            src_idx += 1;
        }
        let f0 = corr.freqs_hz[src_idx];
        let f1 = corr.freqs_hz[src_idx + 1];
        let denom = (f1 / f0).ln();
        let t = if denom.abs() < 1e-12 {
            0.0
        } else {
            ((f / f0).ln() / denom).clamp(0.0, 1.0)
        };
        let db = corr.correction_db[src_idx]
            + t * (corr.correction_db[src_idx + 1] - corr.correction_db[src_idx]);
        *slot = db_to_mag(db + global_gain_db);
    }

    // 2. Causal minimum-phase spectrum via ap-dsp's audited cepstrum!
    let mut spec = min_phase_spectrum_from_mag(&mag)?;

    // 3. Apply exact fractional sub-sample delay [0, 1) in frequency domain before IFFT (C6).
    let delay_samples_total = delay_s * fs_out;
    let d_int = delay_samples_total.floor() as usize;
    let d_frac = delay_samples_total - (d_int as f64);
    if d_int >= taps / 4 {
        return Err(format!(
            "folded integer delay {d_int} samples exceeds 25% of tap budget ({taps})"
        ));
    }
    if d_frac > 1e-9 {
        for (k, bin) in spec.iter_mut().enumerate().take(half_k).skip(1) {
            // Taper fractional phase smoothly to 0 in top 2% near 8fS Nyquist so Nyquist stays real.
            let nyq_taper = if k > (half_k * 49) / 50 {
                let u = ((k - (half_k * 49) / 50) as f64) / ((half_k / 50).max(1) as f64);
                0.5 * (1.0 + (PI * u.clamp(0.0, 1.0)).cos())
            } else {
                1.0
            };
            let angle = -2.0 * PI * (k as f64) * (d_frac * nyq_taper) / (k_fft as f64);
            let (s, c) = angle.sin_cos();
            *bin = *bin * Complex::new(c, s);
        }
        spec[0].im = 0.0;
        spec[half_k].im = 0.0;
    }

    // 4. Inverse real FFT -> causal minimum-phase impulse response.
    let mut planner = RealFftPlanner::<f64>::new();
    let c2r = planner.plan_fft_inverse(k_fft);
    let mut scratch = c2r.make_scratch_vec();
    let mut time_full = vec![0.0_f64; k_fft];
    c2r.process_with_scratch(&mut spec, &mut time_full, &mut scratch)
        .map_err(|e| format!("synthesis inverse FFT failed: {e}"))?;
    let inv_k = 1.0 / (k_fft as f64);
    for v in &mut time_full {
        *v *= inv_k;
    }

    // Measure truncation error (energy past kept `taps - d_int` samples relative to total energy).
    let keep = taps - d_int;
    let total_energy: f64 = time_full.iter().map(|v| v * v).sum();
    let dropped_energy: f64 = time_full[keep..].iter().map(|v| v * v).sum();
    let truncation_error_db = if total_energy > 0.0 && dropped_energy > 0.0 {
        10.0 * (dropped_energy / total_energy).log10()
    } else {
        -300.0
    };

    // 5. Assemble final `taps`-length FIR with `d_int` leading zeros and gentle 2% tail cosine taper.
    let mut ir = vec![0.0_f64; taps];
    ir[d_int..].copy_from_slice(&time_full[..keep]);
    let taper_len = (keep / 50).clamp(64, 4_096).min(keep);
    let taper_start = taps - taper_len;
    for i in 0..taper_len {
        let t = (i as f64) / ((taper_len - 1).max(1) as f64);
        ir[taper_start + i] *= 0.5 * (1.0 + (PI * t).cos());
    }

    // 6. Measure actual ultrasonic flatness on the realized truncated FIR (C7 verification!).
    let ultrasonic_max_dev_db =
        measure_ultrasonic_deviation_db(&ir, target_rate_hz, meas_sample_rate_hz, global_gain_db)?;

    Ok((ir, truncation_error_db, ultrasonic_max_dev_db))
}

/// Synthesize a paired stereo FIR at `target_rate_hz` and measure exact realized `G_c` / `L1`
/// using [`ap_dsp::convolution::measure_stereo_ir_gains`].
pub fn synthesize_stereo_filter(
    left_corr: &CorrectionCurve,
    right_corr: &CorrectionCurve,
    meas_sample_rate_hz: u32,
    target_rate_hz: u32,
    taps: usize,
    left_delay_s: f64,
    right_delay_s: f64,
    global_gain_db: f64,
) -> Result<SynthesizedStereoFilter, String> {
    let (left, trunc_l, ultra_l) = synthesize_channel_min_phase(
        left_corr,
        meas_sample_rate_hz,
        target_rate_hz,
        taps,
        left_delay_s,
        global_gain_db,
    )?;
    let (right, trunc_r, ultra_r) = synthesize_channel_min_phase(
        right_corr,
        meas_sample_rate_hz,
        target_rate_hz,
        taps,
        right_delay_s,
        global_gain_db,
    )?;

    let realized_gains = measure_stereo_ir_gains(&left, &right)?;
    let fs = f64::from(target_rate_hz);

    Ok(SynthesizedStereoFilter {
        sample_rate_hz: target_rate_hz,
        taps,
        left,
        right,
        realized_gains,
        truncation_error_db: trunc_l.max(trunc_r),
        ultrasonic_max_dev_db: ultra_l.max(ultra_r),
        folded_delay_samples: (left_delay_s * fs, right_delay_s * fs),
        ultrasonic_ref_db: global_gain_db,
    })
}

/// Verify ultrasonic response flatness of the realized FIR between `0.5 * meas_fs` and `0.45 * target_fs` (C7).
fn measure_ultrasonic_deviation_db(
    ir: &[f64],
    target_rate_hz: u32,
    meas_sample_rate_hz: u32,
    expected_ref_db: f64,
) -> Result<f64, String> {
    let fft_len = ir.len().next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let mut buf = vec![0.0_f64; fft_len];
    buf[..ir.len()].copy_from_slice(ir);
    let mut spec = r2c.make_output_vec();
    let mut scratch = r2c.make_scratch_vec();
    r2c.process_with_scratch(&mut buf, &mut spec, &mut scratch)
        .map_err(|e| format!("ultrasonic verification FFT failed: {e}"))?;

    let fs_out = f64::from(target_rate_hz);
    let bin_hz = fs_out / (fft_len as f64);
    let f_start = (0.55 * f64::from(meas_sample_rate_hz)).max(24_000.0);
    let f_end = 0.45 * fs_out;
    let b0 = ((f_start / bin_hz).ceil() as usize).clamp(1, spec.len() - 1);
    let b1 = ((f_end / bin_hz).floor() as usize).clamp(b0, spec.len() - 1);

    let mut max_dev = 0.0_f64;
    for bin in &spec[b0..=b1] {
        let dev = (mag_to_db(bin.norm()) - expected_ref_db).abs();
        if dev > max_dev {
            max_dev = dev;
        }
    }
    Ok(max_dev)
}
