// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Energy-Time Curve (ETC) early-reflection extraction, Schroeder decay slope estimation,
//! and first-order shoebox image-source reflection prediction (SV §7, T5 / Phase 4 & Phase 7).

use realfft::RealFftPlanner;
use serde::{Deserialize, Serialize};

use crate::analysis::{find_direct_arrival, mag_to_db};
use crate::config::RoomGeometryConfig;

/// Standard speed of sound in dry room air at ~20 °C (m/s).
pub const SPEED_OF_SOUND_M_S: f64 = 343.0;

/// Single detected early reflection peak on an impulse response's analytic ETC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReflectionPeak {
    pub sample_index: usize,
    /// Arrival delay after the direct sound peak (ms).
    pub delay_ms: f64,
    /// Level relative to the direct-sound analytic envelope peak (dB, `<= 0`).
    pub level_db: f64,
    /// Equivalent acoustic path-length difference relative to direct sound (m).
    pub path_diff_m: f64,
}

/// Broadband Energy-Time Curve (ETC) and Schroeder decay summary for one channel IR.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EtcAnalysis {
    pub sample_rate_hz: u32,
    pub direct_peak_index: usize,
    pub direct_arrival_ms: f64,
    pub direct_peak_db: f64,
    /// Detected early reflections in `[1.0 ms .. 50.0 ms]` above `-25 dB` relative to direct.
    pub reflections: Vec<ReflectionPeak>,
    /// Earliest detected strong reflection delay (ms), if any.
    pub first_reflection_ms: Option<f64>,
    /// Earliest detected strong reflection level relative to direct (dB), if any.
    pub first_reflection_level_db: Option<f64>,
    /// Early Decay Time extrapolated from `0 .. -10 dB` Schroeder curve to `-60 dB` (ms).
    pub edt_ms: f64,
    /// T20 reverberation proxy extrapolated from `-5 .. -25 dB` Schroeder curve to `-60 dB` (ms).
    pub t20_ms: f64,
    /// Broadband decay slope in dB/second (negative, e.g. `-120.0` dB/s for a 0.5 s decay).
    pub decay_slope_db_per_s: f64,
}

/// First-order shoebox image-source predicted reflection for one wall boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PredictedReflection {
    pub surface: String,
    pub path_diff_m: f64,
    pub delay_ms: f64,
    pub predicted_level_db: f64,
}

/// Matched predicted-vs-measured reflection pair when `[geometry]` is configured.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeometryReflectionMatch {
    pub surface: String,
    pub predicted_delay_ms: f64,
    pub measured_delay_ms: Option<f64>,
    pub delay_err_ms: Option<f64>,
    pub predicted_level_db: f64,
    pub measured_level_db: Option<f64>,
}

/// First-order shoebox image-source predictions for both stereo speakers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PredictedRoomReflections {
    pub direct_distance_l_m: f64,
    pub direct_distance_r_m: f64,
    pub expected_lr_delay_us: f64,
    pub left: Vec<PredictedReflection>,
    pub right: Vec<PredictedReflection>,
}

/// Compute the exact analytic Hilbert envelope `|h[n] + j * H{h}[n]|` via real FFT.
pub fn analytic_envelope(ir: &[f64]) -> Result<Vec<f64>, String> {
    if ir.is_empty() {
        return Err("cannot compute analytic envelope of empty IR".to_string());
    }
    // ANL5: zero-pad to >= 2*len so power-of-two IRs never suffer circular Hilbert wrap-around.
    let fft_len = (ir.len().saturating_mul(2)).next_power_of_two().max(256);
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let c2r = planner.plan_fft_inverse(fft_len);
    let mut r2c_scratch = r2c.make_scratch_vec();
    let mut c2r_scratch = c2r.make_scratch_vec();

    let mut buf = vec![0.0_f64; fft_len];
    buf[..ir.len()].copy_from_slice(ir);
    let mut spec = r2c.make_output_vec();
    r2c.process_with_scratch(&mut buf, &mut spec, &mut r2c_scratch)
        .map_err(|e| format!("ETC forward FFT failed: {e}"))?;

    // Discrete Hilbert transform: Y[k] = -j * H[k] = (Im, -Re) for 0 < k < N/2; 0 at DC & Nyquist.
    let inv_n = 1.0 / (fft_len as f64);
    let last = spec.len() - 1;
    let mut hilb_spec = vec![realfft::num_complex::Complex::new(0.0, 0.0); spec.len()];
    for k in 1..last {
        hilb_spec[k].re = spec[k].im * inv_n;
        hilb_spec[k].im = -spec[k].re * inv_n;
    }

    let mut hilb = vec![0.0_f64; fft_len];
    c2r.process_with_scratch(&mut hilb_spec, &mut hilb, &mut c2r_scratch)
        .map_err(|e| format!("ETC inverse Hilbert FFT failed: {e}"))?;

    let mut env = Vec::with_capacity(ir.len());
    for i in 0..ir.len() {
        env.push(ir[i].hypot(hilb[i]));
    }
    Ok(env)
}

/// Compute Energy-Time Curve (ETC), early reflection peaks (`1.0 .. 50.0 ms`, `>= -25 dB` rel direct),
/// and Schroeder EDT / T20 / broadband decay slope for a time-domain impulse response (T5).
pub fn analyze_reflections(ir: &[f64], sample_rate_hz: u32) -> Result<EtcAnalysis, String> {
    if ir.is_empty() {
        return Err("cannot analyze reflections on empty IR".to_string());
    }
    if sample_rate_hz == 0 {
        return Err("sample_rate_hz must be > 0".to_string());
    }
    let sr = f64::from(sample_rate_hz);
    let arrival = find_direct_arrival(ir, None)?;
    let env = analytic_envelope(ir)?;
    let direct_env_peak = env[arrival.peak_index].max(1e-15);
    let direct_peak_db = mag_to_db(direct_env_peak);
    let direct_arrival_ms = (arrival.fractional_peak_index / sr) * 1_000.0;

    // Detect early reflections in [1.0 ms .. 50.0 ms] after direct peak, threshold >= -25 dB.
    let start_off = ((0.001 * sr).round() as usize).max(2);
    let end_off = ((0.050 * sr).round() as usize).max(start_off + 1);
    let search_start = (arrival.peak_index + start_off).min(env.len());
    let search_end = (arrival.peak_index + end_off).min(env.len());
    let min_sep = ((0.0005 * sr).round() as usize).max(2);
    let rel_floor_db = -25.0;

    let mut candidates: Vec<ReflectionPeak> = Vec::new();
    if search_start + 2 < search_end {
        for i in (search_start + 1)..(search_end - 1) {
            let v = env[i];
            if v >= env[i - 1] && v > env[i + 1] {
                let rel_db = 20.0 * (v / direct_env_peak).max(1e-15).log10();
                if rel_db >= rel_floor_db {
                    let delay_s = ((i as f64) - arrival.fractional_peak_index) / sr;
                    if delay_s > 0.0 {
                        candidates.push(ReflectionPeak {
                            sample_index: i,
                            delay_ms: delay_s * 1_000.0,
                            level_db: rel_db,
                            path_diff_m: delay_s * SPEED_OF_SOUND_M_S,
                        });
                    }
                }
            }
        }
    }

    // Greedy non-maximum suppression by strongest level within `min_sep` samples, then sort by delay.
    candidates.sort_by(|a, b| b.level_db.total_cmp(&a.level_db));
    let mut reflections: Vec<ReflectionPeak> = Vec::new();
    for cand in candidates {
        let too_close = reflections
            .iter()
            .any(|kept| kept.sample_index.abs_diff(cand.sample_index) < min_sep);
        if !too_close {
            reflections.push(cand);
            if reflections.len() >= 16 {
                break;
            }
        }
    }
    reflections.sort_by(|a, b| a.delay_ms.total_cmp(&b.delay_ms));

    let first_reflection_ms = reflections.first().map(|r| r.delay_ms);
    let first_reflection_level_db = reflections.first().map(|r| r.level_db);

    // ANL4: size Schroeder integration tail up to 2.0 s (capped by actual IR length) so rooms
    // with RT >= 0.4 s still reach ambient noise floor before the final 15% noise estimator.
    let decay_end = (arrival.peak_index + ((2.0 * sr).round() as usize)).min(ir.len());
    let tail_slice = &ir[arrival.peak_index..decay_end];
    let (edt_ms, t20_ms, decay_slope_db_per_s) = compute_schroeder_decay(tail_slice, sr);

    Ok(EtcAnalysis {
        sample_rate_hz,
        direct_peak_index: arrival.peak_index,
        direct_arrival_ms,
        direct_peak_db,
        reflections,
        first_reflection_ms,
        first_reflection_level_db,
        edt_ms,
        t20_ms,
        decay_slope_db_per_s,
    })
}

fn compute_schroeder_decay(tail: &[f64], sr: f64) -> (f64, f64, f64) {
    if tail.len() < 4 {
        return (0.0, 0.0, -60_000.0);
    }
    // Estimate ambient noise-floor power per sample from the final 15% of the tail and truncate
    // backward Schroeder integration at the noise-floor knee (Lundeby-style) so ambient room noise
    // does not artificially flatten the -5..-25 dB decay curve and inflate T20.
    let floor_start = (tail.len() * 85) / 100;
    let floor_slice = &tail[floor_start..];
    let noise_p = if !floor_slice.is_empty() {
        floor_slice.iter().map(|v| v * v).sum::<f64>() / (floor_slice.len() as f64)
    } else {
        0.0
    };
    let win = ((0.020 * sr).round() as usize).clamp(8, (tail.len() / 4).max(8));
    let mut trunc_len = tail.len();
    if noise_p > 1e-18 && tail.len() > win * 2 {
        let knee_thresh = noise_p * 2.0; // +3 dB above ambient noise floor
        let mut cur_sum: f64 = tail[..win].iter().map(|v| v * v).sum();
        for start in 0..(tail.len() - win) {
            if start > 0 {
                cur_sum += tail[start + win - 1] * tail[start + win - 1]
                    - tail[start - 1] * tail[start - 1];
            }
            let local_p = (cur_sum / (win as f64)).max(0.0);
            if start >= win && local_p <= knee_thresh {
                trunc_len = (start + win / 2).min(tail.len());
                break;
            }
        }
    }
    let active = &tail[..trunc_len.max(4)];
    let mut cum = vec![0.0_f64; active.len()];
    let mut running = 0.0_f64;
    for i in (0..active.len()).rev() {
        running += (active[i] * active[i] - noise_p).max(0.0);
        cum[i] = running;
    }
    let e0 = cum[0].max(1e-30);
    let edc_db: Vec<f64> = cum
        .iter()
        .map(|&e| 10.0 * (e / e0).max(1e-12).log10())
        .collect();

    let fit_rt60_ms = |hi_db: f64, lo_db: f64| -> Option<f64> {
        let mut pts = Vec::new();
        for (i, &d) in edc_db.iter().enumerate() {
            if d <= hi_db && d >= lo_db {
                pts.push(((i as f64) / sr, d));
            }
        }
        if pts.len() < 2 {
            // Fall back to direct crossing time if decay is impulse-fast.
            let t_lo = edc_db
                .iter()
                .position(|&d| d <= lo_db)
                .map(|i| (i as f64) / sr)?;
            let t_hi = edc_db
                .iter()
                .position(|&d| d <= hi_db)
                .map(|i| (i as f64) / sr)
                .unwrap_or(0.0);
            let dt = (t_lo - t_hi).max(1.0 / sr);
            let span = (hi_db - lo_db).abs().max(1.0);
            return Some((60.0 / span) * dt * 1_000.0);
        }
        let n = pts.len() as f64;
        let mean_t = pts.iter().map(|(t, _)| *t).sum::<f64>() / n;
        let mean_d = pts.iter().map(|(_, d)| *d).sum::<f64>() / n;
        let mut num = 0.0_f64;
        let mut den = 0.0_f64;
        for &(t, d) in &pts {
            let dt = t - mean_t;
            num += dt * (d - mean_d);
            den += dt * dt;
        }
        if den <= 1e-18 || num >= -1e-9 {
            return None;
        }
        let slope_db_per_s = num / den; // negative
        Some((-60.0 / slope_db_per_s) * 1_000.0)
    };

    let edt_ms = fit_rt60_ms(0.0, -10.0).unwrap_or((1.0 / sr) * 1_000.0);
    let t20_ms = fit_rt60_ms(-5.0, -25.0).unwrap_or(edt_ms);
    let ref_rt_s = (t20_ms * 1e-3).max(1e-4);
    let decay_slope_db_per_s = -60.0 / ref_rt_s;
    (edt_ms, t20_ms, decay_slope_db_per_s)
}

/// Predict first-order shoebox image-source reflections (6 room boundaries × L/R) from `[geometry]`.
pub fn predict_shoebox_reflections(
    geom: &RoomGeometryConfig,
) -> Result<PredictedRoomReflections, String> {
    geom.validate()?;
    let d_l = dist3(geom.speaker_l_m, geom.listener_m);
    let d_r = dist3(geom.speaker_r_m, geom.listener_m);
    if d_l < 1e-4 || d_r < 1e-4 {
        return Err("speaker and listener positions must not coincide".to_string());
    }
    let expected_lr_delay_us = ((d_l - d_r) / SPEED_OF_SOUND_M_S) * 1_000_000.0;
    let left = first_order_for_speaker(
        geom.dims_m,
        geom.speaker_l_m,
        geom.listener_m,
        geom.surface_absorption,
    );
    let right = first_order_for_speaker(
        geom.dims_m,
        geom.speaker_r_m,
        geom.listener_m,
        geom.surface_absorption,
    );
    Ok(PredictedRoomReflections {
        direct_distance_l_m: d_l,
        direct_distance_r_m: d_r,
        expected_lr_delay_us,
        left,
        right,
    })
}

fn first_order_for_speaker(
    dims: [f64; 3],
    src: [f64; 3],
    dst: [f64; 3],
    absorption: f64,
) -> Vec<PredictedReflection> {
    let d0 = dist3(src, dst).max(1e-6);
    let refl_gain = (1.0 - absorption).clamp(1e-6, 1.0).sqrt();
    let images: [(&str, [f64; 3]); 6] = [
        ("left_wall", [-src[0], src[1], src[2]]),
        ("right_wall", [2.0 * dims[0] - src[0], src[1], src[2]]),
        ("front_wall", [src[0], -src[1], src[2]]),
        ("back_wall", [src[0], 2.0 * dims[1] - src[1], src[2]]),
        ("floor", [src[0], src[1], -src[2]]),
        ("ceiling", [src[0], src[1], 2.0 * dims[2] - src[2]]),
    ];
    let mut out: Vec<PredictedReflection> = images
        .into_iter()
        .map(|(surface, img)| {
            let d_img = dist3(img, dst).max(d0);
            let path_diff_m = d_img - d0;
            let delay_ms = (path_diff_m / SPEED_OF_SOUND_M_S) * 1_000.0;
            let predicted_level_db = 20.0 * ((d0 / d_img) * refl_gain).max(1e-12).log10();
            PredictedReflection {
                surface: surface.to_string(),
                path_diff_m,
                delay_ms,
                predicted_level_db,
            }
        })
        .collect();
    out.sort_by(|a, b| a.delay_ms.total_cmp(&b.delay_ms));
    out
}

/// Match predicted first-order shoebox reflections against detected ETC peaks within `tol_ms`
/// using greedy one-to-one exclusive assignment sorted by absolute delay error (M5), so a single
/// measured reflection peak cannot be double-counted across multiple surfaces.
pub fn compare_etc_to_geometry(
    measured: &EtcAnalysis,
    predicted: &[PredictedReflection],
    tol_ms: f64,
) -> Vec<GeometryReflectionMatch> {
    let mut pairs: Vec<(usize, usize, f64)> = Vec::new();
    for (p_idx, pred) in predicted.iter().enumerate() {
        for (m_idx, meas) in measured.reflections.iter().enumerate() {
            let err = (meas.delay_ms - pred.delay_ms).abs();
            if err <= tol_ms {
                pairs.push((p_idx, m_idx, err));
            }
        }
    }
    pairs.sort_by(|a, b| {
        a.2.total_cmp(&b.2)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });

    let mut assigned_meas: Vec<Option<usize>> = vec![None; predicted.len()];
    let mut used_meas = vec![false; measured.reflections.len()];
    for (p_idx, m_idx, _) in pairs {
        if assigned_meas[p_idx].is_none() && !used_meas[m_idx] {
            assigned_meas[p_idx] = Some(m_idx);
            used_meas[m_idx] = true;
        }
    }

    predicted
        .iter()
        .enumerate()
        .map(|(p_idx, pred)| {
            let best = assigned_meas[p_idx].map(|m_idx| &measured.reflections[m_idx]);
            GeometryReflectionMatch {
                surface: pred.surface.clone(),
                predicted_delay_ms: pred.delay_ms,
                measured_delay_ms: best.map(|r| r.delay_ms),
                delay_err_ms: best.map(|r| r.delay_ms - pred.delay_ms),
                predicted_level_db: pred.predicted_level_db,
                measured_level_db: best.map(|r| r.level_db),
            }
        })
        .collect()
}

#[inline]
fn dist3(a: [f64; 3], b: [f64; 3]) -> f64 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}
