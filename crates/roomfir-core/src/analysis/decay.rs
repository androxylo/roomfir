// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Cumulative Spectral Decay (CSD) / cycle-normalized late-energy decay analyzer.
//!
//! For each log-spaced delay slice `delay`, computes a matched-length constant-Q pair:
//! - Early reference: right-half Hann window of length `win(delay)` starting at `peak_index`
//! - Late slice: full symmetric Hann window of identical length `win(delay)` starting at `peak_index + delay`
//!
//! Because both windows share identical coherent gain (`sum(w) ~= 0.5 * L`) and zero step-edge
//! discontinuity, a non-decaying mode yields `residual_db ~= 0 dB`, clean impulses decay rapidly,
//! and lingering bass modes (60 Hz) and short tweeter breakups (4–10 kHz) are resolved fairly on
//! the same cycle-normalized scale.

use std::f64::consts::PI;

use realfft::RealFftPlanner;
use serde::{Deserialize, Serialize};

use crate::analysis::smoothing::smooth_fractional_octave;
use crate::analysis::{LogFreqGrid, mag_to_db};

/// Default fractional Gaussian bandwidth (`sigma_f / f0`) for narrowband per-mode T20 estimation.
pub const DEFAULT_NARROWBAND_REL_BW: f64 = 0.02;
/// `ln(1000) ~= 6.907755`, relating `T60` to modal Q via `Q = pi * f0 * T60 / ln(1000)`.
pub(crate) const LN_1000: f64 = 3.0 * std::f64::consts::LN_10;

/// Refined modal frequency, median Schroeder `T60`, and decay-derived `Q` across seat IRs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModeDecayEstimate {
    pub freq_hz: f64,
    pub t60_s: Option<f64>,
    pub q_mode: Option<f64>,
}

/// Parameters controlling cycle-normalized spectral decay analysis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecayConfig {
    /// Post-peak delay (in acoustic cycles) where the late residual slice begins (default `8.0`).
    pub late_cycles: f64,
    /// Minimum late-slice start delay in seconds (default `0.002` s = 2 ms).
    pub min_delay_s: f64,
    /// Maximum late-slice start delay in seconds (default `0.250` s = 250 ms).
    pub max_delay_s: f64,
    /// Maximum analysis slice window duration in seconds (default `0.250` s).
    pub slice_window_s: f64,
    /// Number of log-spaced delay slices in the CSD FFT bank (default `24`).
    pub bank_slices: usize,
    /// Excess residual energy above local median (dB) considered a ringing anomaly (default `4.5`).
    pub anomaly_excess_db: f64,
    /// Full-severity excess residual energy (dB) mapping to `anomaly_score_01 = 1.0` (default `14.0`).
    pub full_severity_excess_db: f64,
    /// Ignore bins whose late residual sits below this absolute floor relative to early (default `-35.0` dB).
    pub min_residual_db: f64,
}

impl Default for DecayConfig {
    fn default() -> Self {
        Self {
            late_cycles: 8.0,
            min_delay_s: 0.002,
            max_delay_s: 0.250,
            slice_window_s: 0.250,
            bank_slices: 24,
            anomaly_excess_db: 4.5,
            full_severity_excess_db: 14.0,
            min_residual_db: -35.0,
        }
    }
}

/// A detected frequency ridge exhibiting slower-than-neighborhood energy decay (ringing/resonance).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecayPeak {
    pub freq_hz: f64,
    /// Late residual energy relative to early spectrum (dB; higher = longer ring).
    pub residual_db: f64,
    /// Excess residual energy above local neighborhood median baseline (dB).
    pub excess_db: f64,
    /// Estimated `-3 dB` excess bandwidth in octaves.
    pub bandwidth_oct: f64,
}

/// Frequency-resolved CSD / late-energy decay analysis on a [`LogFreqGrid`].
#[derive(Debug, Clone)]
pub struct DecayAnalysis {
    pub freqs_hz: Vec<f64>,
    /// Late-to-early spectral energy ratio in dB at `late_cycles` per frequency.
    pub residual_db: Vec<f64>,
    /// Local neighborhood median of `residual_db`.
    pub baseline_db: Vec<f64>,
    /// Excess lingering energy above local baseline (`residual_db - baseline_db`, clamped `>= 0`).
    pub excess_db: Vec<f64>,
    /// Normalized ringing annoyance score in `0.0..=1.0`.
    pub anomaly_score_01: Vec<f64>,
    /// Prominent detected ringing ridges sorted by descending `excess_db`.
    pub peaks: Vec<DecayPeak>,
}

/// Analyze cycle-normalized late-energy decay across `grid` for an impulse response.
pub fn analyze_decay(
    ir: &[f64],
    sample_rate_hz: u32,
    peak_index: usize,
    grid: &LogFreqGrid,
    cfg: &DecayConfig,
) -> Result<DecayAnalysis, String> {
    if ir.is_empty() {
        return Err("decay analysis requires a non-empty impulse response".to_string());
    }
    if sample_rate_hz == 0 {
        return Err("decay analysis sample_rate_hz must be > 0".to_string());
    }
    if peak_index >= ir.len() {
        return Err(format!(
            "decay analysis peak_index {peak_index} out of bounds for IR length {}",
            ir.len()
        ));
    }

    let fs = f64::from(sample_rate_hz);
    let post_avail = ir.len() - peak_index;
    // Guard cropped/truncated IRs cleanly instead of panicking in Ord::clamp (D4).
    if post_avail < 64 {
        return Err(format!(
            "decay analysis requires at least 64 post-peak samples, got {post_avail}"
        ));
    }
    let avail_s = (post_avail as f64) / fs;

    let max_win_samples = ((cfg.slice_window_s * fs).round() as usize)
        .min(post_avail)
        .max(64)
        .min(1 << 16);
    let fft_len = (max_win_samples * 2)
        .next_power_of_two()
        .clamp(4_096, 1 << 17);
    let bin_hz = fs / (fft_len as f64);
    let max_bin = fft_len / 2;

    let max_delay_s = cfg.max_delay_s.min((avail_s * 0.55).max(1.0 / fs));
    let min_delay_s = cfg.min_delay_s.min(max_delay_s).max(1.0 / fs);

    let bank_count = cfg.bank_slices.clamp(2, 64);
    let mut delays_s = Vec::with_capacity(bank_count);
    if (max_delay_s / min_delay_s).abs() < 1.0 + 1e-9 {
        delays_s.push(max_delay_s);
    } else {
        for i in 0..bank_count {
            let t = (i as f64) / ((bank_count - 1) as f64);
            delays_s.push(min_delay_s * (max_delay_s / min_delay_s).powf(t));
        }
    }

    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let mut scratch = r2c.make_scratch_vec();
    let mut time_buf = vec![0.0_f64; fft_len];

    // Precompute matched-window ratio `late_db - early_db` per bank delay.
    let mut ratio_specs: Vec<Vec<f64>> = Vec::with_capacity(delays_s.len());
    for &delay_s in &delays_s {
        let start_off = ((delay_s * fs).round() as usize).min(post_avail.saturating_sub(1));
        let win_hi = cfg.slice_window_s.max(0.001);
        let win_lo = 0.004_f64.min(win_hi);
        let win_s = (delay_s * 2.5).clamp(win_lo, win_hi);
        let win_samples = ((win_s * fs).round() as usize)
            .clamp(64, max_win_samples)
            .min(post_avail.saturating_sub(start_off).max(64));

        let early_db = compute_windowed_slice_db(
            ir,
            peak_index,
            0,
            win_samples,
            true,
            &*r2c,
            &mut time_buf,
            &mut scratch,
        )?;
        let late_db = compute_windowed_slice_db(
            ir,
            peak_index,
            start_off,
            win_samples,
            false,
            &*r2c,
            &mut time_buf,
            &mut scratch,
        )?;

        let ratio: Vec<f64> = late_db
            .iter()
            .zip(early_db.iter())
            .map(|(&l, &e)| (l - e).clamp(-120.0, 6.0))
            .collect();
        ratio_specs.push(ratio);
    }

    let n = grid.len();
    let mut residual_db = Vec::with_capacity(n);
    for &f in &grid.freqs_hz {
        let target_delay_s = (cfg.late_cycles / f).clamp(min_delay_s, max_delay_s);
        let val = if delays_s.len() == 1 {
            eval_mag_db(&ratio_specs[0], f, bin_hz, max_bin)
        } else {
            let hi = delays_s
                .partition_point(|&d| d < target_delay_s)
                .clamp(1, delays_s.len() - 1);
            let lo = hi - 1;
            let d0 = delays_s[lo];
            let d1 = delays_s[hi];
            let alpha = ((target_delay_s / d0).ln() / (d1 / d0).ln()).clamp(0.0, 1.0);
            let r0 = eval_mag_db(&ratio_specs[lo], f, bin_hz, max_bin);
            let r1 = eval_mag_db(&ratio_specs[hi], f, bin_hz, max_bin);
            r0 + alpha * (r1 - r0)
        };
        residual_db.push(val);
    }

    let baseline_db = local_log_median(&grid.freqs_hz, &residual_db, 0.75);
    let mut excess_db = Vec::with_capacity(n);
    let mut anomaly_score_01 = Vec::with_capacity(n);
    let denom = (cfg.full_severity_excess_db - cfg.anomaly_excess_db).max(1.0);

    for i in 0..n {
        let ex = if residual_db[i] < cfg.min_residual_db {
            0.0
        } else {
            (residual_db[i] - baseline_db[i]).max(0.0)
        };
        excess_db.push(ex);
        let score = if ex <= cfg.anomaly_excess_db {
            0.0
        } else {
            ((ex - cfg.anomaly_excess_db) / denom).clamp(0.0, 1.0)
        };
        anomaly_score_01.push(score);
    }

    let peaks = extract_decay_peaks(
        &grid.freqs_hz,
        &residual_db,
        &excess_db,
        cfg.anomaly_excess_db,
    );

    Ok(DecayAnalysis {
        freqs_hz: grid.freqs_hz.clone(),
        residual_db,
        baseline_db,
        excess_db,
        anomaly_score_01,
        peaks,
    })
}

/// Multi-slice Cumulative Spectral Decay (CSD) room waterfall matrix (`times_ms × freqs_hz`),
/// normalized so peak `0 ms` energy = `0.0 dB` for room-mode ridge visualization and decay comparison.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaterfallMatrix {
    pub freqs_hz: Vec<f64>,
    pub times_ms: Vec<f64>,
    /// `slices_db[t_idx][f_idx]` in dB relative to `peak_ref_db` (clamped to `[-54.0, 0.0]`).
    pub slices_db: Vec<Vec<f64>>,
    pub peak_ref_db: f64,
}

/// Compute a Cumulative Spectral Decay (CSD) room waterfall matrix across `[f_min_hz, f_max_hz]`
/// (typically `20..500 Hz`) at the requested post-peak delay slices `times_ms`.
pub fn compute_csd_waterfall(
    ir: &[f64],
    sample_rate_hz: u32,
    peak_index: usize,
    f_min_hz: f64,
    f_max_hz: f64,
    times_ms: &[f64],
) -> Result<WaterfallMatrix, String> {
    if ir.is_empty() || sample_rate_hz == 0 || peak_index >= ir.len() {
        return Err("compute_csd_waterfall requires valid non-empty IR and peak_index".to_string());
    }
    if times_ms.is_empty() {
        return Err("compute_csd_waterfall requires at least one time slice".to_string());
    }
    let fs = f64::from(sample_rate_hz);
    let post_avail = ir.len() - peak_index;
    if post_avail < 128 {
        return Err("compute_csd_waterfall requires at least 128 post-peak samples".to_string());
    }

    let grid = LogFreqGrid::new(f_min_hz.max(15.0), f_max_hz.min(0.45 * fs), 36.0)?;
    // Use a 180 ms analysis window so 20-500 Hz room modes resolve cleanly across every slice.
    let win_samples = ((0.180 * fs).round() as usize)
        .min(post_avail)
        .max(128)
        .min(1 << 16);
    let fft_len = (win_samples * 2).next_power_of_two().clamp(8_192, 1 << 17);
    let bin_hz = fs / (fft_len as f64);
    let max_bin = fft_len / 2;

    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let mut scratch = r2c.make_scratch_vec();
    let mut time_buf = vec![0.0_f64; fft_len];

    let mut raw_slices: Vec<Vec<f64>> = Vec::with_capacity(times_ms.len());
    for (s_idx, &t_ms) in times_ms.iter().enumerate() {
        let start_off =
            ((t_ms.max(0.0) * 1e-3 * fs).round() as usize).min(post_avail.saturating_sub(1));
        let is_early = s_idx == 0 && t_ms <= 0.5;
        let spec_db = compute_windowed_slice_db(
            ir,
            peak_index,
            start_off,
            win_samples,
            is_early,
            &*r2c,
            &mut time_buf,
            &mut scratch,
        )?;
        let raw_grid: Vec<f64> = grid
            .freqs_hz
            .iter()
            .map(|&f| eval_mag_db(&spec_db, f, bin_hz, max_bin))
            .collect();
        let smoothed = smooth_fractional_octave(&grid.freqs_hz, &raw_grid, 1.0 / 12.0)?;
        raw_slices.push(smoothed);
    }

    // Normalize relative to the maximum level of the initial (0 ms) slice.
    let peak_ref_db = raw_slices[0]
        .iter()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    let norm_ref = if peak_ref_db.is_finite() {
        peak_ref_db
    } else {
        0.0
    };
    let slices_db: Vec<Vec<f64>> = raw_slices
        .into_iter()
        .map(|s| {
            s.into_iter()
                .map(|v| (v - norm_ref).clamp(-54.0, 0.0))
                .collect()
        })
        .collect();

    Ok(WaterfallMatrix {
        freqs_hz: grid.freqs_hz,
        times_ms: times_ms.to_vec(),
        slices_db,
        peak_ref_db: norm_ref,
    })
}

#[allow(clippy::too_many_arguments)]
fn compute_windowed_slice_db(
    ir: &[f64],
    peak_index: usize,
    start_offset: usize,
    win_len: usize,
    is_early_ref: bool,
    r2c: &dyn realfft::RealToComplex<f64>,
    time_buf: &mut [f64],
    scratch: &mut [realfft::num_complex::Complex<f64>],
) -> Result<Vec<f64>, String> {
    time_buf.fill(0.0);
    let start = peak_index + start_offset;
    let avail = ir
        .len()
        .saturating_sub(start)
        .min(win_len)
        .min(time_buf.len());
    if avail < 4 {
        return Ok(vec![-120.0; time_buf.len() / 2 + 1]);
    }

    let denom = (avail - 1) as f64;
    let mut win_sum = 0.0_f64;

    if is_early_ref {
        // Right-half Hann window starting at peak_index (w[0] = 1.0, smooth zero at end).
        for i in 0..avail {
            let w = 0.5 * (1.0 + (PI * (i as f64) / denom).cos());
            time_buf[i] = ir[start + i] * w;
            win_sum += w;
        }
        // Include tiny pre-peak causal lead-in wrapped circularly if present, and include its
        // window weight in `win_sum` so `residual_db` is not biased negative.
        let pre = peak_index.min(16);
        let n = time_buf.len();
        for k in 1..=pre {
            let w = 0.5 * (1.0 + (PI * (k as f64) / (pre as f64)).cos());
            time_buf[n - k] = ir[peak_index - k] * w;
            win_sum += w;
        }
    } else {
        // Full symmetric Hann window on late slice (zero step discontinuity at both ends).
        for i in 0..avail {
            let w = 0.5 * (1.0 - (2.0 * PI * (i as f64) / denom).cos());
            time_buf[i] = ir[start + i] * w;
            win_sum += w;
        }
    }

    let norm = 1.0 / win_sum.max(1e-12);
    let mut spec = r2c.make_output_vec();
    r2c.process_with_scratch(time_buf, &mut spec, scratch)
        .map_err(|e| format!("CSD slice FFT failed: {e}"))?;
    Ok(spec.iter().map(|c| mag_to_db(c.norm() * norm)).collect())
}

#[inline]
fn eval_mag_db(spec_db: &[f64], freq_hz: f64, bin_hz: f64, max_bin: usize) -> f64 {
    let bin_f = (freq_hz / bin_hz).clamp(0.0, max_bin as f64);
    let i0 = (bin_f.floor() as usize).min(max_bin);
    let i1 = (i0 + 1).min(max_bin);
    let frac = bin_f - (i0 as f64);
    spec_db[i0] + frac * (spec_db[i1] - spec_db[i0])
}

pub(crate) fn local_log_median(freqs_hz: &[f64], values: &[f64], half_oct: f64) -> Vec<f64> {
    let n = freqs_hz.len();
    let log2_f: Vec<f64> = freqs_hz.iter().map(|&f| f.max(1e-6).log2()).collect();
    let mut scratch = Vec::with_capacity(256);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let c = log2_f[i];
        let lo = log2_f.partition_point(|&lf| lf < c - half_oct);
        let hi = log2_f.partition_point(|&lf| lf <= c + half_oct);
        scratch.clear();
        scratch.extend_from_slice(&values[lo..hi]);
        scratch.sort_by(f64::total_cmp);
        let med = if scratch.is_empty() {
            values[i]
        } else {
            scratch[scratch.len() / 2]
        };
        out.push(med);
    }
    out
}

fn extract_decay_peaks(
    freqs_hz: &[f64],
    residual_db: &[f64],
    excess_db: &[f64],
    min_excess_db: f64,
) -> Vec<DecayPeak> {
    let n = freqs_hz.len();
    let mut candidates = Vec::new();
    for i in 1..n.saturating_sub(1) {
        if excess_db[i] >= min_excess_db
            && excess_db[i] >= excess_db[i - 1]
            && excess_db[i] >= excess_db[i + 1]
        {
            let half_level = excess_db[i] - 3.0;
            let mut l = i;
            while l > 0 && excess_db[l] > half_level {
                l -= 1;
            }
            let mut r = i;
            while r + 1 < n && excess_db[r] > half_level {
                r += 1;
            }
            let bw_oct = (freqs_hz[r] / freqs_hz[l]).log2().max(1.0 / 48.0);
            candidates.push(DecayPeak {
                freq_hz: freqs_hz[i],
                residual_db: residual_db[i],
                excess_db: excess_db[i],
                bandwidth_oct: bw_oct,
            });
        }
    }
    candidates.sort_by(|a, b| b.excess_db.total_cmp(&a.excess_db));

    let mut merged: Vec<DecayPeak> = Vec::new();
    for p in candidates {
        let too_close = merged
            .iter()
            .any(|m| (p.freq_hz / m.freq_hz).log2().abs() < 1.0 / 6.0);
        if !too_close {
            merged.push(p);
        }
    }
    merged
}

/// Estimate modal `T60` (seconds) via Schroeder backward integration (`-5..-25 dB`, T20 fit) on a
/// Gaussian narrowband slice centered at `f0_hz` with relative bandwidth `rel_bw = sigma_f / f0`.
pub fn estimate_narrowband_t20_s(
    ir: &[f64],
    sample_rate_hz: u32,
    f0_hz: f64,
    rel_bw: f64,
) -> Option<f64> {
    if ir.len() < 128
        || sample_rate_hz == 0
        || !f0_hz.is_finite()
        || f0_hz <= 0.0
        || !rel_bw.is_finite()
        || rel_bw <= 0.0
    {
        return None;
    }
    let fs = f64::from(sample_rate_hz);
    if f0_hz >= 0.49 * fs {
        return None;
    }

    let n = ir.len();
    let peak_idx = ir
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
        .map(|(i, _)| i)
        .unwrap_or(0);
    if n.saturating_sub(peak_idx) < 64 {
        return None;
    }

    let sigma_hz = rel_bw * f0_hz;
    // Pad by ±4*sigma_t so the zero-phase Gaussian's left wing never wraps into the IR tail.
    let pad = (4.0 * fs / (2.0 * PI * sigma_hz)).ceil() as usize;
    let min_k = n.next_power_of_two();
    let k = n
        .saturating_add(pad.saturating_mul(2))
        .next_power_of_two()
        .min(1 << 19)
        .max(min_k);
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(k);
    let c2r = planner.plan_fft_inverse(k);
    let mut buf = vec![0.0_f64; k];
    buf[..n].copy_from_slice(ir);
    let mut spec = r2c.make_output_vec();
    let mut scratch_fwd = r2c.make_scratch_vec();
    r2c.process_with_scratch(&mut buf, &mut spec, &mut scratch_fwd)
        .ok()?;

    let bin_hz = fs / (k as f64);
    for (j, bin) in spec.iter_mut().enumerate() {
        let fb = (j as f64) * bin_hz;
        let z = (fb - f0_hz) / sigma_hz;
        let g = (-0.5 * z * z).exp();
        bin.re *= g;
        bin.im *= g;
    }
    spec[0].im = 0.0;
    let nyq = spec.len() - 1;
    spec[nyq].im = 0.0;

    let mut scratch_inv = c2r.make_scratch_vec();
    c2r.process_with_scratch(&mut spec, &mut buf, &mut scratch_inv)
        .ok()?;
    let inv_k = 1.0 / (k as f64);
    let post = &mut buf[peak_idx..n];
    for v in post.iter_mut() {
        *v *= inv_k;
    }

    let mut energy = vec![0.0_f64; post.len()];
    let mut acc = 0.0_f64;
    for i in (0..post.len()).rev() {
        acc += post[i] * post[i];
        energy[i] = acc;
    }
    let e0 = energy[0];
    if e0 <= 0.0 || !e0.is_finite() {
        return None;
    }

    let mut sum_t = 0.0_f64;
    let mut sum_y = 0.0_f64;
    let mut count = 0usize;
    let mut samples: Vec<(f64, f64)> = Vec::new();
    for (i, &ei) in energy.iter().enumerate() {
        let edb = 10.0 * (ei / e0 + 1e-30).log10();
        if (-25.0..=-5.0).contains(&edb) {
            let t = (i as f64) / fs;
            sum_t += t;
            sum_y += edb;
            count += 1;
            samples.push((t, edb));
        }
    }
    if count < 10 {
        return None;
    }
    let inv_n = 1.0 / (count as f64);
    let mean_t = sum_t * inv_n;
    let mean_y = sum_y * inv_n;
    let mut num = 0.0_f64;
    let mut den = 0.0_f64;
    for (t, y) in samples {
        let dt = t - mean_t;
        num += dt * (y - mean_y);
        den += dt * dt;
    }
    if den <= 1e-18 {
        return None;
    }
    let slope = num / den;
    if !slope.is_finite() || slope >= -1e-6 {
        return None;
    }
    Some(-60.0 / slope)
}

/// Return the median finite positive narrowband Schroeder `T20` (`T60` s) across multiple seat IRs.
pub fn median_narrowband_t20_s(irs: &[(&[f64], u32)], f0_hz: f64, rel_bw: f64) -> Option<f64> {
    let mut vals: Vec<f64> = irs
        .iter()
        .filter_map(|&(ir, sr)| estimate_narrowband_t20_s(ir, sr, f0_hz, rel_bw))
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect();
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(f64::total_cmp);
    let mid = vals.len() / 2;
    if vals.len() % 2 == 1 {
        Some(vals[mid])
    } else {
        Some(0.5 * (vals[mid - 1] + vals[mid]))
    }
}

/// Refine a mode's center frequency `f0` within `±1/10` octave from oversampled seat IR spectra,
/// then estimate its median Schroeder `T60` and decay-derived `Q_mode = pi * f0 * T60 / ln(1000)`.
pub fn refine_mode_f0_and_q(
    irs: &[(&[f64], u32)],
    f0_init_hz: f64,
    q_max: f64,
    rel_bw: f64,
) -> ModeDecayEstimate {
    if irs.is_empty() || !f0_init_hz.is_finite() || f0_init_hz <= 0.0 {
        return ModeDecayEstimate {
            freq_hz: f0_init_hz,
            t60_s: None,
            q_mode: None,
        };
    }

    let f_lo = f0_init_hz * 2.0_f64.powf(-0.1);
    let f_hi = f0_init_hz * 2.0_f64.powf(0.1);

    let mut planner = RealFftPlanner::<f64>::new();
    let mut band_freqs: Vec<f64> = Vec::new();
    let mut ref_bin_hz = 0.0_f64;
    let mut band_pow: Vec<f64> = Vec::new();
    let mut cached_plan: Option<(usize, std::sync::Arc<dyn realfft::RealToComplex<f64>>)> = None;
    let mut buf: Vec<f64> = Vec::new();
    let mut spec: Vec<realfft::num_complex::Complex<f64>> = Vec::new();
    let mut scratch: Vec<realfft::num_complex::Complex<f64>> = Vec::new();

    for &(ir, sr) in irs {
        if ir.len() < 128 || sr == 0 {
            continue;
        }
        let fs = f64::from(sr);
        if f_hi >= 0.49 * fs {
            continue;
        }
        let k_fft = (ir.len().saturating_mul(2))
            .next_power_of_two()
            .clamp(65_536, 1 << 18);
        let r2c = match &cached_plan {
            Some((k, plan)) if *k == k_fft => plan.clone(),
            _ => {
                let plan = planner.plan_fft_forward(k_fft);
                buf = vec![0.0_f64; k_fft];
                spec = plan.make_output_vec();
                scratch = plan.make_scratch_vec();
                cached_plan = Some((k_fft, plan.clone()));
                plan
            }
        };
        buf.fill(0.0);
        let copy_len = ir.len().min(k_fft);
        buf[..copy_len].copy_from_slice(&ir[..copy_len]);
        if r2c
            .process_with_scratch(&mut buf, &mut spec, &mut scratch)
            .is_err()
        {
            continue;
        }
        let bin_hz = fs / (k_fft as f64);
        let max_bin = spec.len() - 1;

        if band_freqs.is_empty() {
            let b0 = ((f_lo / bin_hz).floor() as usize).clamp(1, max_bin);
            let b1 = ((f_hi / bin_hz).ceil() as usize).clamp(b0, max_bin);
            ref_bin_hz = bin_hz;
            band_freqs = (b0..=b1).map(|b| (b as f64) * bin_hz).collect();
            let raw_p: Vec<f64> = spec[b0..=b1].iter().map(|c| c.norm_sqr()).collect();
            let pk = raw_p.iter().copied().fold(0.0_f64, f64::max);
            if pk > 0.0 && pk.is_finite() {
                band_pow = raw_p.into_iter().map(|p| p / pk).collect();
            } else {
                band_freqs.clear();
            }
        } else {
            let raw_p: Vec<f64> = band_freqs
                .iter()
                .map(|&f| {
                    let bf = (f / bin_hz).clamp(0.0, max_bin as f64);
                    let i0 = (bf.floor() as usize).min(max_bin);
                    let i1 = (i0 + 1).min(max_bin);
                    let frac = bf - (i0 as f64);
                    let p0 = spec[i0].norm_sqr();
                    let p1 = spec[i1].norm_sqr();
                    p0 + frac * (p1 - p0)
                })
                .collect();
            let pk = raw_p.iter().copied().fold(0.0_f64, f64::max);
            if pk > 0.0 && pk.is_finite() {
                for (dst, p) in band_pow.iter_mut().zip(raw_p.into_iter()) {
                    *dst += p / pk;
                }
            }
        }
    }

    let refined_f0 = if band_pow.is_empty() {
        f0_init_hz
    } else {
        let mut peak_off = 0usize;
        let mut peak_val = f64::NEG_INFINITY;
        for (idx, &p) in band_pow.iter().enumerate() {
            if p > peak_val {
                peak_val = p;
                peak_off = idx;
            }
        }
        if peak_off > 0 && peak_off + 1 < band_pow.len() {
            let l = band_pow[peak_off - 1].max(1e-30).ln();
            let c = band_pow[peak_off].max(1e-30).ln();
            let r = band_pow[peak_off + 1].max(1e-30).ln();
            let denom = l - 2.0 * c + r;
            let delta = if denom.abs() > 1e-12 {
                (0.5 * (l - r) / denom).clamp(-0.5, 0.5)
            } else {
                0.0
            };
            (band_freqs[peak_off] + delta * ref_bin_hz).clamp(f_lo, f_hi)
        } else {
            band_freqs[peak_off].clamp(f_lo, f_hi)
        }
    };

    let t60_floor = 0.6575 / (rel_bw * refined_f0).max(1e-6);
    let t60_s = median_narrowband_t20_s(irs, refined_f0, rel_bw).and_then(|t_raw| {
        if t_raw <= 1.15 * t60_floor {
            None
        } else {
            Some((t_raw * t_raw - t60_floor * t60_floor).sqrt())
        }
    });
    let q_mode = t60_s.map(|t| (PI * refined_f0 * t / LN_1000).clamp(2.0, q_max.max(2.0)));

    ModeDecayEstimate {
        freq_hz: refined_f0,
        t60_s,
        q_mode,
    }
}
