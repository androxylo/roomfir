// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Direct independent minimum-phase FIR synthesis at `352,800 Hz` and `384,000 Hz` (`8fS`).
//!
//! Synthesizes each target rate independently by dense frequency sampling + [`audiophile_player_dsp::phase::min_phase_spectrum_from_mag`],
//! avoiding sample-rate conversion artifacts, enforcing exact flat unity above the measurement
//! band up to `8fS / 2` (C7), folding sub-sample + integer inter-channel delay at `8fS` (C6),
//! tapering the tail with reported truncation error, and measuring exact `G_c` / `L1` directly on
//! the realized FIR via [`audiophile_player_dsp::convolution::measure_stereo_ir_gains`].

use std::f64::consts::PI;

use audiophile_player_dsp::convolution::{StereoIrGainMetrics, measure_stereo_ir_gains};
use audiophile_player_dsp::phase::{MAX_CEPSTRUM_K, min_phase_spectrum_from_mag};
use realfft::RealFftPlanner;
use realfft::num_complex::Complex;

use crate::analysis::phase::{DEFAULT_EXCESS_PHASE_WINDOW_CYCLES, excess_phase_pre_window_s};
use crate::analysis::smoothing::smooth_db_hann;
use crate::analysis::{db_to_mag, mag_to_db};
use crate::design::kirkeby::CorrectionCurve;

const FDW_EP_FFT_LEN: usize = 16_384;
const FDW_EP_BANK_WINDOWS: usize = 16;

type ExcessPhaseSpec = (Vec<Complex<f64>>, f64);

fn build_fdw_excess_phase_spectrum(
    freqs_hz: &[f64],
    phase_corr_rad: &[f64],
    bulk_delay_s: f64,
    meas_sample_rate_hz: u32,
    corr_f_min: f64,
    corr_f_max: f64,
    window_cycles: f64,
) -> Result<Option<ExcessPhaseSpec>, String> {
    if phase_corr_rad.iter().all(|p| p.abs() < 1e-9) {
        return Ok(None);
    }
    let fs_ep = f64::from(meas_sample_rate_hz.max(48_000));
    let n_ep = FDW_EP_FFT_LEN;
    let half_ep = n_ep / 2;
    let bin_hz_ep = fs_ep / (n_ep as f64);
    let src_last = freqs_hz.len() - 1;

    // Construct unwindowed unit-magnitude excess-phase spectrum E_raw[0..=half_ep].
    let mut e_raw_spec = vec![Complex::new(1.0_f64, 0.0_f64); half_ep + 1];
    let mut p_idx = 0usize;
    for (k, slot) in e_raw_spec.iter_mut().enumerate().take(half_ep + 1) {
        let f = (k as f64) * bin_hz_ep;
        if k == 0 {
            let dc_ph = (phase_corr_rad[0] / PI).round() * PI;
            *slot = Complex::new(dc_ph.cos(), 0.0);
        } else if k == half_ep || f >= corr_f_max {
            *slot = Complex::new(1.0, 0.0);
        } else {
            let ph = if f <= corr_f_min {
                phase_corr_rad[0]
            } else {
                while p_idx + 1 < src_last && freqs_hz[p_idx + 1] < f {
                    p_idx += 1;
                }
                let f0 = freqs_hz[p_idx];
                let f1 = freqs_hz[p_idx + 1];
                let denom = (f1 / f0).ln();
                let t = if denom.abs() < 1e-12 {
                    0.0
                } else {
                    ((f / f0).ln() / denom).clamp(0.0, 1.0)
                };
                phase_corr_rad[p_idx] + t * (phase_corr_rad[p_idx + 1] - phase_corr_rad[p_idx])
            };
            *slot = Complex::new(ph.cos(), ph.sin());
        }
    }

    let mut planner = RealFftPlanner::<f64>::new();
    let c2r = planner.plan_fft_inverse(n_ep);
    let r2c = planner.plan_fft_forward(n_ep);
    let mut inv_scratch = c2r.make_scratch_vec();
    let mut fwd_scratch = r2c.make_scratch_vec();
    let mut e_raw = vec![0.0_f64; n_ep];
    c2r.process_with_scratch(&mut e_raw_spec, &mut e_raw, &mut inv_scratch)
        .map_err(|e| format!("excess-phase window inverse FFT failed: {e}"))?;
    let inv_n = 1.0 / (n_ep as f64);
    for v in &mut e_raw {
        *v *= inv_n;
    }

    let w_cap = (bulk_delay_s * 0.95).max(1.0 / fs_ep);
    let w_lo = excess_phase_pre_window_s(corr_f_max, window_cycles).min(w_cap);
    let w_hi = excess_phase_pre_window_s(corr_f_min, window_cycles)
        .min(w_cap)
        .max(w_lo);
    let ln_w_lo = w_lo.ln();
    let ln_span = (w_hi / w_lo).ln();

    let mut bank_specs = Vec::with_capacity(FDW_EP_BANK_WINDOWS);
    let mut e_b = vec![0.0_f64; n_ep];
    for b in 0..FDW_EP_BANK_WINDOWS {
        let frac = (b as f64) / ((FDW_EP_BANK_WINDOWS - 1) as f64);
        let w_b = (ln_w_lo + frac * ln_span).exp();

        e_b.fill(0.0);
        e_b[0] = e_raw[0];
        // Causal post-response: flat 0..40 ms, half-Hann taper 40..65 ms, zero beyond.
        for n in 1..half_ep {
            let t = (n as f64) / fs_ep;
            let w = if t <= 0.040 {
                1.0
            } else if t < 0.065 {
                0.5 * (1.0 + (PI * (t - 0.040) / 0.025).cos())
            } else {
                0.0
            };
            e_b[n] = e_raw[n] * w;
        }
        // Acausal pre-response: Tukey flat-top over [0, 0.65 * W_b], half-Hann taper to W_b,
        // exact zero beyond W_b so valid inverse wavepackets sit unattenuated inside the flat top.
        let flat_pre = 0.65 * w_b;
        let taper_pre = (w_b - flat_pre).max(1.0 / fs_ep);
        for m in 1..half_ep {
            let dt = (m as f64) / fs_ep;
            if dt <= flat_pre {
                e_b[n_ep - m] = e_raw[n_ep - m];
            } else if dt < w_b {
                let w = 0.5 * (1.0 + (PI * (dt - flat_pre) / taper_pre).cos());
                e_b[n_ep - m] = e_raw[n_ep - m] * w;
            }
        }
        let mut spec_b = r2c.make_output_vec();
        r2c.process_with_scratch(&mut e_b, &mut spec_b, &mut fwd_scratch)
            .map_err(|e| format!("excess-phase window forward FFT failed: {e}"))?;
        bank_specs.push(spec_b);
    }

    let mut e_win = vec![Complex::new(1.0_f64, 0.0_f64); half_ep + 1];
    e_win[0] = Complex::new(
        bank_specs[FDW_EP_BANK_WINDOWS - 1][0].re.clamp(-1.0, 1.0),
        0.0,
    );
    e_win[half_ep] = Complex::new(1.0, 0.0);
    for (k, slot) in e_win.iter_mut().enumerate().take(half_ep).skip(1) {
        let f = (k as f64) * bin_hz_ep;
        if f >= corr_f_max {
            *slot = Complex::new(1.0, 0.0);
            continue;
        }
        let w_target = excess_phase_pre_window_s(f, window_cycles)
            .min(w_cap)
            .clamp(w_lo, w_hi);
        let pos = if ln_span.abs() < 1e-12 {
            0.0
        } else {
            ((w_target.ln() - ln_w_lo) / ln_span * ((FDW_EP_BANK_WINDOWS - 1) as f64))
                .clamp(0.0, (FDW_EP_BANK_WINDOWS - 1) as f64)
        };
        let b0 = pos.floor() as usize;
        let b1 = (b0 + 1).min(FDW_EP_BANK_WINDOWS - 1);
        let frac = pos - (b0 as f64);
        let mut c = bank_specs[b0][k] * (1.0 - frac) + bank_specs[b1][k] * frac;
        if f > corr_f_max * 0.90 {
            let t = ((f - corr_f_max * 0.90) / (corr_f_max * 0.10)).clamp(0.0, 1.0);
            let blend = 0.5 * (1.0 - (PI * t).cos());
            c = c * (1.0 - blend) + Complex::new(blend, 0.0);
        }
        *slot = c;
    }

    Ok(Some((e_win, bin_hz_ep)))
}

/// Synthesized stereo FIR filter at one target `8fS` rate (`352,800` or `384,000` Hz).
#[derive(Debug, Clone)]
pub struct SynthesizedStereoFilter {
    pub sample_rate_hz: u32,
    pub taps: usize,
    pub left: Vec<f64>,
    pub right: Vec<f64>,
    /// Exact realized `G_c` and `L1` measured on `(left, right)` by `audiophile-player-dsp` (Review #1 Gap 1).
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
    synthesize_channel_with_phase_cycles(
        corr,
        phase_corr_rad,
        bulk_delay_s,
        meas_sample_rate_hz,
        target_rate_hz,
        taps,
        delay_s,
        global_gain_db,
        DEFAULT_EXCESS_PHASE_WINDOW_CYCLES,
    )
}

/// Synthesize one channel's FIR directly at `target_rate_hz` with DRC-style frequency-dependent
/// excess-phase pre-response windowing (`phase_window_cycles`, `FIR-10`, §7.2).
#[allow(clippy::too_many_arguments)]
pub fn synthesize_channel_with_phase_cycles(
    corr: &CorrectionCurve,
    phase_corr_rad: Option<&[f64]>,
    bulk_delay_s: f64,
    meas_sample_rate_hz: u32,
    target_rate_hz: u32,
    taps: usize,
    delay_s: f64,
    global_gain_db: f64,
    phase_window_cycles: f64,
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

    // Use 2x FFT oversampling when it fits within audiophile-player-dsp's MAX_CEPSTRUM_K (2^21) to keep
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

    // 2. Causal minimum-phase spectrum via audiophile-player-dsp's audited cepstrum!
    let mut spec = min_phase_spectrum_from_mag(&mag)?;

    // 2b. Optional smooth all-pass crossover phase linearization with DRC-style frequency-dependent
    //     pre-response windowing (exact 0.0000 dB ultrasonic unity C7).
    //     Apply `bulk_int` whenever `bulk_delay_s > 0.0` (even if `phase_corr_rad` is `None` on
    //     one channel of a mixed IR/FR stereo pair) so L and R never ship with an asymmetric bulk
    //     delay offset!
    let bulk_int = if bulk_delay_s > 0.0 {
        (bulk_delay_s * fs_out).round() as usize
    } else {
        0usize
    };
    if let Some(pc) = phase_corr_rad {
        let fdw_ep = build_fdw_excess_phase_spectrum(
            &corr.freqs_hz,
            pc,
            bulk_delay_s,
            meas_sample_rate_hz,
            corr_f_min,
            corr_f_max,
            phase_window_cycles,
        )?;
        let bulk_s_exact = (bulk_int as f64) / fs_out;
        for (k, slot) in spec.iter_mut().enumerate().take(spec_len) {
            let f = (k as f64) * bin_hz;
            if k == 0 {
                let ep0 = fdw_ep
                    .as_ref()
                    .map(|(e, _)| e[0].re)
                    .unwrap_or_else(|| ((pc[0] / PI).round() * PI).cos());
                *slot *= Complex::new(ep0, 0.0);
                slot.im = 0.0;
            } else if k == half_k {
                slot.im = 0.0;
            } else {
                let ep = match fdw_ep.as_ref() {
                    Some((e_win, bin_hz_ep)) if f < corr_f_max => {
                        let max_idx = e_win.len() - 1;
                        let bf = (f / *bin_hz_ep).clamp(0.0, max_idx as f64);
                        let i0 = (bf.floor() as usize).min(max_idx);
                        let i1 = (i0 + 1).min(max_idx);
                        let frac = bf - (i0 as f64);
                        e_win[i0] * (1.0 - frac) + e_win[i1] * frac
                    }
                    _ => Complex::new(1.0, 0.0),
                };
                let delay_angle = -2.0 * PI * f * bulk_s_exact;
                let rot = Complex::new(delay_angle.cos(), delay_angle.sin());
                *slot *= ep * rot;
            }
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

    // 5. Assemble final `taps`-length FIR with leading zeros (`d_int` when `phase_corr_rad` already
    //    folded `bulk_int` in frequency domain, or `d_int + bulk_int` for a pure integer bulk shift
    //    on a channel without phase data in a mixed IR/FR stereo pair) and gentle 2% tail cosine taper.
    let lead_zeros = if phase_corr_rad.is_some() {
        d_int
    } else {
        d_int + bulk_int
    };
    let keep = taps - lead_zeros;
    let total_energy: f64 = time_full.iter().map(|v| v * v).sum();
    let dropped_energy: f64 = time_full[keep..].iter().map(|v| v * v).sum();

    let mut ir = vec![0.0_f64; taps];
    ir[lead_zeros..].copy_from_slice(&time_full[..keep]);
    if phase_corr_rad.is_some() && bulk_int > 64 {
        let lead_taper = (bulk_int / 6).clamp(32, 256).min(keep);
        for i in 0..lead_taper {
            let t = (i as f64) / ((lead_taper - 1).max(1) as f64);
            let w = 0.5 * (1.0 - (PI * t).cos());
            ir[lead_zeros + i] *= w;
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
#[allow(clippy::too_many_arguments)]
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
/// via [`audiophile_player_dsp::convolution::measure_stereo_ir_gains`].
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
    synthesize_stereo_filter_with_phase_cycles(
        left_corr,
        right_corr,
        left_phase_corr_rad,
        right_phase_corr_rad,
        bulk_delay_s,
        meas_sample_rate_hz,
        target_rate_hz,
        taps,
        left_delay_s,
        right_delay_s,
        max_boost_cap_db,
        DEFAULT_EXCESS_PHASE_WINDOW_CYCLES,
    )
}

/// Synthesize a paired stereo FIR at `target_rate_hz` with DRC-style frequency-dependent
/// excess-phase pre-response windowing (`phase_window_cycles`, `FIR-10`, §7.2).
#[allow(clippy::too_many_arguments)]
pub fn synthesize_stereo_filter_with_phase_cycles(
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
    phase_window_cycles: f64,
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
        let (left, trunc_l, ultra_l) = synthesize_channel_with_phase_cycles(
            &cur_l,
            left_phase_corr_rad,
            eff_bulk_s,
            meas_sample_rate_hz,
            target_rate_hz,
            taps,
            left_delay_s,
            0.0,
            phase_window_cycles,
        )?;
        let (right, trunc_r, ultra_r) = synthesize_channel_with_phase_cycles(
            &cur_r,
            right_phase_corr_rad,
            eff_bulk_s,
            meas_sample_rate_hz,
            target_rate_hz,
            taps,
            right_delay_s,
            0.0,
            phase_window_cycles,
        )?;

        let realized_gains = measure_stereo_ir_gains(&left, &right)?;
        let overshoot = realized_gains.max_boost_db - max_boost_cap_db;
        // L1: report exact applied integer tap shift `round(delay*fs) + round(bulk*fs)` matching
        // `synthesize_channel_with_phase_cycles` so C5/C6 never see a ±1 sample rounding discrepancy.
        // Both channels receive `bulk_samples` whenever `eff_bulk_s > 0.0` (mixed IR/FR symmetry).
        let bulk_samples = if eff_bulk_s > 0.0 {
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
                (left_delay_s * fs).round() + bulk_samples,
                (right_delay_s * fs).round() + bulk_samples,
            ),
            ultrasonic_ref_db: 0.0,
        });

        if overshoot <= 1e-4 || pass == 3 {
            break;
        }
        // DS8 / FIR-11: locally trim only overshooting bins in the linear domain (cap / realized)
        // so distant small boosts and non-overshooting channels stay untouched without adding any
        // global pad or disturbing ultrasonic unity (0.0 dB).
        let res = last_result.as_ref().expect("at least one synthesis pass");
        let trimmed_l =
            trim_curve_for_gc_overshoot(&mut cur_l, &res.left, target_rate_hz, max_boost_cap_db)?;
        let trimmed_r =
            trim_curve_for_gc_overshoot(&mut cur_r, &res.right, target_rate_hz, max_boost_cap_db)?;
        if !trimmed_l && !trimmed_r {
            break;
        }
    }

    Ok(last_result.expect("at least one synthesis pass"))
}

/// Locally trim a channel's [`CorrectionCurve`] in the linear domain (`cap / realized`) around
/// frequency bins where the realized FIR exceeds `max_boost_cap_db` (`FIR-11`, §5.9).
///
/// Leaves non-overshooting channels and distant small boosts untouched, preserving tonal
/// balance while converging `G_c <= max_boost_cap_db`. Returns `Ok(true)` if the channel
/// overshot and was trimmed, or `Ok(false)` if it was already within `max_boost_cap_db`.
pub fn trim_curve_for_gc_overshoot(
    corr: &mut CorrectionCurve,
    ir: &[f64],
    target_rate_hz: u32,
    max_boost_cap_db: f64,
) -> Result<bool, String> {
    let n = corr.freqs_hz.len();
    if n == 0 || corr.correction_db.len() != n {
        return Err(format!(
            "trim_curve_for_gc_overshoot curve length mismatch ({}/{})",
            corr.freqs_hz.len(),
            corr.correction_db.len()
        ));
    }
    if ir.is_empty() || target_rate_hz == 0 {
        return Err("trim_curve_for_gc_overshoot requires non-empty IR and rate > 0".to_string());
    }

    let fft_len = ir.len().next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let mut buf = vec![0.0_f64; fft_len];
    buf[..ir.len()].copy_from_slice(ir);
    let mut spec = r2c.make_output_vec();
    let mut scratch = r2c.make_scratch_vec();
    r2c.process_with_scratch(&mut buf, &mut spec, &mut scratch)
        .map_err(|e| format!("G_c overshoot trim FFT failed: {e}"))?;

    let ch_peak_db = spec
        .iter()
        .map(|c| mag_to_db(c.norm()))
        .fold(f64::NEG_INFINITY, f64::max);
    if !ch_peak_db.is_finite() || ch_peak_db <= max_boost_cap_db + 1e-4 {
        return Ok(false);
    }

    let fs = f64::from(target_rate_hz);
    let bin_hz = fs / (fft_len as f64);
    let spec_last = spec.len() - 1;
    let mut raw_excess = vec![0.0_f64; n];
    for i in 0..n {
        let f_lo = if i == 0 {
            0.0
        } else {
            (corr.freqs_hz[i - 1] * corr.freqs_hz[i]).sqrt()
        };
        let f_hi = if i + 1 == n {
            corr.freqs_hz[i] * 1.05
        } else {
            (corr.freqs_hz[i] * corr.freqs_hz[i + 1]).sqrt()
        };
        let k1 = ((f_hi / bin_hz).ceil() as usize).min(spec_last);
        let k0 = ((f_lo / bin_hz).floor().max(0.0) as usize).min(k1);
        let local_real_db = spec[k0..=k1]
            .iter()
            .map(|c| mag_to_db(c.norm()))
            .fold(f64::NEG_INFINITY, f64::max);
        raw_excess[i] = (local_real_db - max_boost_cap_db).max(0.0);
    }

    let smooth_ex = smooth_db_hann(&corr.freqs_hz, &raw_excess, 1.0 / 12.0);
    let eff_excess: Vec<f64> = raw_excess
        .iter()
        .zip(smooth_ex.iter())
        .map(|(&r, &s)| r.max(s))
        .collect();

    let cap_lin = db_to_mag(max_boost_cap_db);
    let mut trimmed_any = false;
    for i in 0..n {
        if eff_excess[i] > 1e-6 && corr.correction_db[i] > 0.0 {
            let real_lin = db_to_mag(max_boost_cap_db + eff_excess[i] * 1.15);
            let scale = (cap_lin / real_lin).clamp(0.0, 1.0);
            let new_lin = (db_to_mag(corr.correction_db[i]) * scale).max(1.0);
            let new_db = mag_to_db(new_lin);
            if corr.correction_db[i] - new_db > 1e-7 {
                trimmed_any = true;
            }
            corr.correction_db[i] = new_db;
        }
    }

    if !trimmed_any {
        let max_pos_g = corr.correction_db.iter().copied().fold(0.0_f64, f64::max);
        if max_pos_g > 1e-6 {
            let overshoot = ch_peak_db - max_boost_cap_db;
            let target_peak_lin = db_to_mag((ch_peak_db - overshoot * 1.15).max(0.0));
            let peak_lin = db_to_mag(ch_peak_db);
            let excess_scale = if peak_lin > 1.0 + 1e-9 {
                ((target_peak_lin - 1.0).max(0.0) / (peak_lin - 1.0)).clamp(0.0, 1.0)
            } else {
                0.0
            };
            for g in &mut corr.correction_db {
                if *g > 0.0 {
                    *g = mag_to_db(1.0 + (db_to_mag(*g) - 1.0) * excess_scale);
                }
            }
        } else {
            for i in 1..n.saturating_sub(1) {
                if eff_excess[i] > 1e-6 {
                    let scale = (cap_lin / db_to_mag(max_boost_cap_db + eff_excess[i] * 1.15))
                        .clamp(0.0, 1.0);
                    corr.correction_db[i] = mag_to_db(db_to_mag(corr.correction_db[i]) * scale);
                }
            }
        }
    }

    if corr.correction_linear.len() != n {
        corr.correction_linear.resize(n, 1.0);
    }
    let mut max_boost = 0.0_f64;
    let mut max_cut = 0.0_f64;
    for i in 0..n {
        let g = corr.correction_db[i];
        corr.correction_linear[i] = db_to_mag(g);
        if g > max_boost {
            max_boost = g;
        }
        if g < max_cut {
            max_cut = g;
        }
    }
    corr.max_boost_db = max_boost;
    corr.max_cut_db = max_cut;
    Ok(true)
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
