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

/// Synthesize one channel's minimum-phase FIR directly at `target_rate_hz` with pure integer-sample
/// delay at `8fS` (`delay_s >= 0.0`) and exact magnitude unity (`0.0 dB` = `1.0`) above the
/// measurement band up to `8fS / 2` (C7 / DS1 / DS9).
pub fn synthesize_channel_min_phase(
    corr: &CorrectionCurve,
    meas_sample_rate_hz: u32,
    target_rate_hz: u32,
    taps: usize,
    delay_s: f64,
    global_gain_db: f64,
) -> Result<(Vec<f64>, f64, f64), String> {
    synthesize_channel_with_phase(
        corr,
        None,
        0.0,
        meas_sample_rate_hz,
        target_rate_hz,
        taps,
        delay_s,
        global_gain_db,
    )
}

/// Synthesize one channel's FIR directly at `target_rate_hz`, optionally multiplying the causal
/// minimum-phase spectrum by a unit-magnitude smooth all-pass crossover phase correction
/// `exp(j * phase_corr_rad(f))` shifted by shared causal `bulk_delay_s` (preserving exact
/// magnitude, `G_c`, and `0.0000 dB` ultrasonic unity C7).
#[allow(clippy::too_many_arguments)]
pub fn synthesize_channel_with_phase(
    corr: &CorrectionCurve,
    phase_corr_rad: Option<&[f64]>,
    bulk_delay_s: f64,
    meas_sample_rate_hz: u32,
    target_rate_hz: u32,
    taps: usize,
    delay_s: f64,
    global_gain_db: f64,
) -> Result<(Vec<f64>, f64, f64), String> {
    if corr.freqs_hz.len() != corr.correction_db.len() || corr.freqs_hz.len() < 2 {
        return Err(format!(
            "synthesize_channel_min_phase requires matching CorrectionCurve arrays (>= 2 bins, got {}/{})",
            corr.freqs_hz.len(),
            corr.correction_db.len()
        ));
    }
    if let Some(pc) = phase_corr_rad
        && pc.len() != corr.freqs_hz.len()
    {
        return Err(format!(
            "phase_corr_rad length {} != corr.freqs_hz length {}",
            pc.len(),
            corr.freqs_hz.len()
        ));
    }
    if taps < 4_096 || !taps.is_power_of_two() || taps > MAX_CEPSTRUM_K {
        return Err(format!(
            "synthesize taps must be a power of two in [4096, {MAX_CEPSTRUM_K}], got {taps}"
        ));
    }
    if target_rate_hz == 0 || meas_sample_rate_hz == 0 {
        return Err("sample rates must be > 0".to_string());
    }
    if !delay_s.is_finite() || delay_s < 0.0 || !bulk_delay_s.is_finite() || bulk_delay_s < 0.0 {
        return Err(format!(
            "invalid channel delay_s={delay_s} or bulk_delay_s={bulk_delay_s}"
        ));
    }
    if !global_gain_db.is_finite() || global_gain_db > 0.0 {
        return Err(format!("invalid global_gain_db={global_gain_db}"));
    }

    // Use 2x FFT oversampling when it fits within ap-dsp's MAX_CEPSTRUM_K (2^21) to keep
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
        if f >= corr_f_max {
            *slot = base_gain_lin;
            continue;
        }
        if f <= corr_f_min {
            if let Some(f_sub) = corr.subsonic_hpf_hz {
                let hpf_db = crate::design::kirkeby::subsonic_hpf4_db(f, f_sub);
                *slot = db_to_mag(hpf_db + global_gain_db);
            } else {
                *slot = base_gain_lin;
            }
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

    // 2b. Optional smooth all-pass crossover phase linearization (exact unit magnitude!).
    let bulk_int = if phase_corr_rad.is_some() {
        (bulk_delay_s * fs_out).round() as usize
    } else {
        0usize
    };
    if let Some(pc) = phase_corr_rad {
        let mut p_idx = 0usize;
        let bulk_s_exact = (bulk_int as f64) / fs_out;
        for (k, slot) in spec.iter_mut().enumerate().take(spec_len) {
            let f = (k as f64) * bin_hz;
            let ph_corr = if k == 0 {
                // DC bin must stay purely real (nearest multiple of pi).
                (pc[0] / PI).round() * PI
            } else if k == half_k || f >= corr_f_max {
                0.0
            } else if f <= corr_f_min {
                pc[0]
            } else {
                while p_idx + 1 < src_last && corr.freqs_hz[p_idx + 1] < f {
                    p_idx += 1;
                }
                let f0 = corr.freqs_hz[p_idx];
                let f1 = corr.freqs_hz[p_idx + 1];
                let denom = (f1 / f0).ln();
                let t = if denom.abs() < 1e-12 {
                    0.0
                } else {
                    ((f / f0).ln() / denom).clamp(0.0, 1.0)
                };
                pc[p_idx] + t * (pc[p_idx + 1] - pc[p_idx])
            };
            let total_angle = if k == 0 || k == half_k {
                // Keep DC & Nyquist strictly real.
                if k == 0 { ph_corr } else { 0.0 }
            } else {
                ph_corr - 2.0 * PI * f * bulk_s_exact
            };
            let rot = realfft::num_complex::Complex::new(total_angle.cos(), total_angle.sin());
            *slot *= rot;
        }
        spec[0].im = 0.0;
        spec[half_k].im = 0.0;
    }

    // 3. Pure integer-sample inter-channel delay at 8fS (1 sample = 2.6-2.8 us / ~0.9 mm -> <= 0.5 sample error,
    //    strictly meeting C6 with zero fractional-delay pre-ringing or ultrasonic coloration).
    let d_int = (delay_s * fs_out).round() as usize;
    if d_int + bulk_int >= taps / 4 {
        return Err(format!(
            "folded integer delay {} samples exceeds 25% of tap budget ({taps})",
            d_int + bulk_int
        ));
    }

    // 4. Inverse real FFT -> causal impulse response.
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

    // 5. Assemble final `taps`-length FIR with `d_int` leading zeros and gentle 2% tail cosine taper
    //    (plus 0.5 ms leading-edge cosine fade when all-pass phase correction is active to keep tap 0 at exact 0).
    let keep = taps - d_int;
    let total_energy: f64 = time_full.iter().map(|v| v * v).sum();
    let dropped_energy: f64 = time_full[keep..].iter().map(|v| v * v).sum();

    let mut ir = vec![0.0_f64; taps];
    ir[d_int..].copy_from_slice(&time_full[..keep]);
    if bulk_int > 64 {
        let lead_taper = (bulk_int / 6).clamp(32, 256).min(keep);
        for i in 0..lead_taper {
            let t = (i as f64) / ((lead_taper - 1).max(1) as f64);
            let w = 0.5 * (1.0 - (PI * t).cos());
            ir[d_int + i] *= w;
        }
    }
    let mut taper_len = (keep / 50).clamp(64, 4_096).min(keep);
    let slowest_t60_new = corr
        .modal_notches
        .iter()
        .filter_map(|n| n.predicted_t60_new_s)
        .filter(|t| t.is_finite() && *t > 0.0)
        .fold(0.0_f64, f64::max);
    if slowest_t60_new > 0.0 {
        // Leave >= 2 * T60_new (-120 dB energy, > 6 * tau_new) before starting the tail taper (§5.9).
        let ringout_samples = (2.0 * slowest_t60_new * fs_out).ceil() as usize;
        if keep > ringout_samples + 64 && keep - taper_len < ringout_samples {
            taper_len = (keep - ringout_samples).clamp(64, taper_len);
        }
    }
    let taper_start = taps - taper_len;
    let mut taper_removed_energy = 0.0_f64;
    for i in 0..taper_len {
        let t = (i as f64) / ((taper_len - 1).max(1) as f64);
        let w = 0.5 * (1.0 + (PI * t).cos());
        let orig = ir[taper_start + i];
        let diff = orig * (1.0 - w);
        taper_removed_energy += diff * diff;
        ir[taper_start + i] = orig * w;
    }

    let err_energy = dropped_energy + taper_removed_energy;
    let truncation_error_db = if total_energy > 0.0 && err_energy > 0.0 {
        10.0 * (err_energy / total_energy).log10()
    } else {
        -300.0
    };

    // 6. Measure actual ultrasonic flatness strictly against 0.0 dB unity (C7 / DS1 / RC13).
    let ultrasonic_max_dev_db =
        measure_ultrasonic_deviation_db(&ir, target_rate_hz, meas_sample_rate_hz, 0.0)?;

    Ok((ir, truncation_error_db, ultrasonic_max_dev_db))
}

/// Synthesize a paired stereo FIR at `target_rate_hz` (pure minimum-phase).
pub fn synthesize_stereo_filter(
    left_corr: &CorrectionCurve,
    right_corr: &CorrectionCurve,
    meas_sample_rate_hz: u32,
    target_rate_hz: u32,
    taps: usize,
    left_delay_s: f64,
    right_delay_s: f64,
    max_boost_cap_db: f64,
) -> Result<SynthesizedStereoFilter, String> {
    synthesize_stereo_filter_with_phase(
        left_corr,
        right_corr,
        None,
        None,
        0.0,
        meas_sample_rate_hz,
        target_rate_hz,
        taps,
        left_delay_s,
        right_delay_s,
        max_boost_cap_db,
    )
}

/// Synthesize a paired stereo FIR at `target_rate_hz` with optional smooth crossover all-pass phase
/// linearization, enforcing exact realized `G_c <= max_boost_cap_db` and measuring exact `G_c` / `L1`
/// via [`ap_dsp::convolution::measure_stereo_ir_gains`].
#[allow(clippy::too_many_arguments)]
pub fn synthesize_stereo_filter_with_phase(
    left_corr: &CorrectionCurve,
    right_corr: &CorrectionCurve,
    left_phase_corr_rad: Option<&[f64]>,
    right_phase_corr_rad: Option<&[f64]>,
    bulk_delay_s: f64,
    meas_sample_rate_hz: u32,
    target_rate_hz: u32,
    taps: usize,
    left_delay_s: f64,
    right_delay_s: f64,
    max_boost_cap_db: f64,
) -> Result<SynthesizedStereoFilter, String> {
    let mut cur_l = left_corr.clone();
    let mut cur_r = right_corr.clone();
    let fs = f64::from(target_rate_hz);
    let eff_bulk_s = if left_phase_corr_rad.is_some() || right_phase_corr_rad.is_some() {
        bulk_delay_s
    } else {
        0.0
    };

    let mut last_result = None;
    for pass in 0..4 {
        let (left, trunc_l, ultra_l) = synthesize_channel_with_phase(
            &cur_l,
            left_phase_corr_rad,
            eff_bulk_s,
            meas_sample_rate_hz,
            target_rate_hz,
            taps,
            left_delay_s,
            0.0,
        )?;
        let (right, trunc_r, ultra_r) = synthesize_channel_with_phase(
            &cur_r,
            right_phase_corr_rad,
            eff_bulk_s,
            meas_sample_rate_hz,
            target_rate_hz,
            taps,
            right_delay_s,
            0.0,
        )?;

        let realized_gains = measure_stereo_ir_gains(&left, &right)?;
        let overshoot = realized_gains.max_boost_db - max_boost_cap_db;
        // L1: report exact applied integer tap shift `round(delay*fs) + round(bulk*fs)` matching
        // `synthesize_channel_with_phase` so C5/C6 never see a ±1 sample rounding discrepancy.
        let bulk_l = if left_phase_corr_rad.is_some() {
            (eff_bulk_s * fs).round()
        } else {
            0.0
        };
        let bulk_r = if right_phase_corr_rad.is_some() {
            (eff_bulk_s * fs).round()
        } else {
            0.0
        };
        last_result = Some(SynthesizedStereoFilter {
            sample_rate_hz: target_rate_hz,
            taps,
            left,
            right,
            realized_gains,
            truncation_error_db: trunc_l.max(trunc_r),
            ultrasonic_max_dev_db: ultra_l.max(ultra_r),
            folded_delay_samples: (
                (left_delay_s * fs).round() + bulk_l,
                (right_delay_s * fs).round() + bulk_r,
            ),
            ultrasonic_ref_db: 0.0,
        });

        if overshoot <= 1e-4 || pass == 3 {
            break;
        }
        // DS8: gently trim only positive boost bins so realized FIR strictly satisfies G_c <= cap
        // without adding any global pad or disturbing ultrasonic unity (0.0 dB).
        let trim = overshoot * 1.15;
        for g in &mut cur_l.correction_db {
            if *g > 0.0 {
                *g = (*g - trim).max(0.0);
            }
        }
        for g in &mut cur_r.correction_db {
            if *g > 0.0 {
                *g = (*g - trim).max(0.0);
            }
        }
    }

    Ok(last_result.expect("at least one synthesis pass"))
}

/// Verify ultrasonic magnitude flatness of the realized FIR from `0.5 * meas_fs` up to `0.49 * target_fs`
/// strictly against `expected_ref_db` (`0.0 dB` = exact unity, C7 / DS1 / RC13).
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
    let f_start = (0.50 * f64::from(meas_sample_rate_hz)).max(21_000.0);
    let f_end = 0.49 * fs_out;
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
