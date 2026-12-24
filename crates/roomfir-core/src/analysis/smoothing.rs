// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Fractional-octave, ERB, and variable psychoacoustic smoothing in the power domain and via
//! log-domain Hölder-mean spectral envelopes.

use std::f64::consts::{LN_10, PI};

/// Equivalent Rectangular Bandwidth (ERB) of human hearing in Hz (Glasberg & Moore, 1990).
#[inline]
pub fn erb_hz(freq_hz: f64) -> f64 {
    24.7 * (4.37e-3 * freq_hz.max(1.0) + 1.0)
}

/// Convert ERB bandwidth at `freq_hz` into an equivalent fractional-octave width.
#[inline]
pub fn erb_octaves(freq_hz: f64) -> f64 {
    let f = freq_hz.max(1.0);
    let half_bw = 0.5 * erb_hz(f);
    let f_lo = (f - half_bw).max(1.0);
    let f_hi = f + half_bw;
    (f_hi / f_lo).log2()
}

/// Smooth a magnitude curve (in dB) in the power domain using a constant fractional-octave
/// raised-cosine (Hann) window in log2-frequency space.
///
/// For example, `oct_fraction = 1.0 / 6.0` applies 1/6-octave smoothing (C1/C2), and
/// `oct_fraction = 1.0 / 3.0` applies 1/3-octave smoothing (C6).
pub fn smooth_fractional_octave(
    freqs_hz: &[f64],
    mag_db: &[f64],
    oct_fraction: f64,
) -> Result<Vec<f64>, String> {
    if oct_fraction <= 0.0 || !oct_fraction.is_finite() {
        return Err(format!("invalid oct_fraction={oct_fraction}"));
    }
    smooth_variable_octave(freqs_hz, mag_db, |_| oct_fraction)
}

/// Smooth a magnitude curve (in dB) using a constant fractional-octave raised-cosine (Hann)
/// window and a Hölder (power) mean of exponent `p` in the log domain.
///
/// - `p = 0.0`: geometric mean (= averaging in dB)
/// - `p = 2.0`: power mean (identical to [`smooth_fractional_octave`])
/// - `p > 2.0`: peak-following envelope that suppresses narrow dips while preserving broad dips and peaks
pub fn smooth_holder_fractional_octave(
    freqs_hz: &[f64],
    mag_db: &[f64],
    oct_fraction: f64,
    p: f64,
) -> Result<Vec<f64>, String> {
    if oct_fraction <= 0.0 || !oct_fraction.is_finite() {
        return Err(format!("invalid oct_fraction={oct_fraction}"));
    }
    smooth_holder_variable_octave(freqs_hz, mag_db, |_| oct_fraction, p)
}

/// Smooth a magnitude curve (in dB) using REW-style variable psychoacoustic smoothing:
/// - `1/12` octave below `100 Hz` (resolves narrow room modes)
/// - smooth log-frequency transition from `1/12` to `1/6` octave across `100 Hz – 1,000 Hz`
/// - smooth log-frequency transition from `1/6` to `1/3` octave across `1,000 Hz – 10,000 Hz`
/// - `1/3` octave above `10,000 Hz`
pub fn smooth_psychoacoustic(freqs_hz: &[f64], mag_db: &[f64]) -> Result<Vec<f64>, String> {
    smooth_variable_octave(freqs_hz, mag_db, psychoacoustic_oct_width)
}

/// Smooth a magnitude curve (in dB) using REW-style variable psychoacoustic bandwidths and a
/// log-domain Hölder (power) mean of exponent `p` (`FIR-14`).
pub fn smooth_psychoacoustic_holder(
    freqs_hz: &[f64],
    mag_db: &[f64],
    p: f64,
) -> Result<Vec<f64>, String> {
    smooth_holder_variable_octave(freqs_hz, mag_db, psychoacoustic_oct_width, p)
}

/// Smooth a magnitude curve (in dB) using ERB-scaled smoothing (`erb_scale` × 1 ERB bandwidth).
pub fn smooth_erb(freqs_hz: &[f64], mag_db: &[f64], erb_scale: f64) -> Result<Vec<f64>, String> {
    if erb_scale <= 0.0 || !erb_scale.is_finite() {
        return Err(format!("invalid erb_scale={erb_scale}"));
    }
    smooth_variable_octave(freqs_hz, mag_db, |f| {
        (erb_octaves(f) * erb_scale).clamp(1.0 / 24.0, 0.5)
    })
}

/// Psychoacoustic smoothing width in octaves as a continuous function of frequency.
#[inline]
pub fn psychoacoustic_oct_width(freq_hz: f64) -> f64 {
    let f = freq_hz.max(1.0);
    if f <= 100.0 {
        1.0 / 12.0
    } else if f <= 1_000.0 {
        let t = (f / 100.0).log10(); // 0..1
        (1.0 / 12.0) + t * (1.0 / 6.0 - 1.0 / 12.0)
    } else if f <= 10_000.0 {
        let t = (f / 1_000.0).log10(); // 0..1
        (1.0 / 6.0) + t * (1.0 / 3.0 - 1.0 / 6.0)
    } else {
        1.0 / 3.0
    }
}

/// General variable-bandwidth power-domain smoother with Hann weighting in `log2(f)`.
pub fn smooth_variable_octave<F>(
    freqs_hz: &[f64],
    mag_db: &[f64],
    width_oct_fn: F,
) -> Result<Vec<f64>, String>
where
    F: Fn(f64) -> f64,
{
    smooth_holder_variable_octave(freqs_hz, mag_db, width_oct_fn, 2.0)
}

/// General variable-bandwidth Hölder-mean smoother with Hann weighting in `log2(f)`, evaluated in
/// the log domain (log-sum-exp) so deep nulls and large exponents `p` never overflow or underflow.
///
/// For linear magnitude `m = 10^(db/20)`, computes:
/// - `p = 0`: `20 * sum(wt * log10(m)) / sum(wt)` (= weighted dB mean)
/// - `p > 0`: `max_db + (20 / (p * ln(10))) * ln(sum(wt * exp((p * ln(10) / 20) * (db - max_db))) / sum(wt))`
pub fn smooth_holder_variable_octave<F>(
    freqs_hz: &[f64],
    mag_db: &[f64],
    width_oct_fn: F,
    p: f64,
) -> Result<Vec<f64>, String>
where
    F: Fn(f64) -> f64,
{
    if freqs_hz.len() != mag_db.len() {
        return Err(format!(
            "smoothing freqs/mag length mismatch ({} vs {})",
            freqs_hz.len(),
            mag_db.len()
        ));
    }
    if !p.is_finite() || p < 0.0 {
        return Err(format!("invalid holder power p={p}"));
    }
    let n = freqs_hz.len();
    if n == 0 {
        return Ok(Vec::new());
    }

    let log2_f: Vec<f64> = freqs_hz
        .iter()
        .map(|&f| {
            if !f.is_finite() || f <= 0.0 {
                Err(format!("invalid frequency {f} in smoothing"))
            } else {
                Ok(f.log2())
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    for &db in mag_db {
        if !db.is_finite() {
            return Err(format!("non-finite dB value {db} in smoothing"));
        }
    }

    let bin_df = |idx: usize| -> f64 {
        if n == 1 {
            1.0
        } else if idx == 0 {
            (log2_f[1] - log2_f[0]).abs().max(1e-9)
        } else if idx + 1 == n {
            (log2_f[n - 1] - log2_f[n - 2]).abs().max(1e-9)
        } else {
            0.5 * (log2_f[idx + 1] - log2_f[idx - 1]).abs().max(1e-9)
        }
    };

    let first_lf = log2_f[0];
    let last_lf = log2_f[n - 1];
    let visit_window = |i: usize, f: &mut dyn FnMut(f64, f64)| {
        let center_log2 = log2_f[i];
        // Hann window on [-half_width, +half_width] has FWHM and equivalent rectangular width
        // equal to `half_width`, so `half_width = width` gives true 1/N-octave smoothing (AN1/D10).
        let half_width = width_oct_fn(freqs_hz[i]).max(1e-6);

        let lo = log2_f.partition_point(|&lf| lf < center_log2 - half_width);
        let hi = log2_f.partition_point(|&lf| lf <= center_log2 + half_width);

        for j in lo..hi {
            let d = ((log2_f[j] - center_log2) / half_width).clamp(-1.0, 1.0);
            let w = 0.5 * (1.0 + (PI * d).cos());
            let wt = w * bin_df(j);
            if wt > 0.0 {
                f(mag_db[j], wt);
            }
        }

        // Mirror-reflect grid edges so steep roll-offs near 20 Hz / 20 kHz are not biased one-sided (AN1).
        if n > 1 && center_log2 - half_width < first_lf {
            let mut j = 1usize;
            while j < n {
                let lf_ref = 2.0 * first_lf - log2_f[j];
                if lf_ref < center_log2 - half_width {
                    break;
                }
                let d = ((lf_ref - center_log2) / half_width).clamp(-1.0, 1.0);
                let w = 0.5 * (1.0 + (PI * d).cos());
                let wt = w * bin_df(j);
                if wt > 0.0 {
                    f(mag_db[j], wt);
                }
                j += 1;
            }
        }
        if n > 1 && center_log2 + half_width > last_lf {
            let mut j = n - 2;
            loop {
                let lf_ref = 2.0 * last_lf - log2_f[j];
                if lf_ref > center_log2 + half_width {
                    break;
                }
                let d = ((lf_ref - center_log2) / half_width).clamp(-1.0, 1.0);
                let w = 0.5 * (1.0 + (PI * d).cos());
                let wt = w * bin_df(j);
                if wt > 0.0 {
                    f(mag_db[j], wt);
                }
                if j == 0 {
                    break;
                }
                j -= 1;
            }
        }
    };

    let mut out = Vec::with_capacity(n);
    if p <= 1e-12 {
        for (i, &mag_i) in mag_db.iter().enumerate() {
            let mut num = 0.0_f64;
            let mut den = 0.0_f64;
            visit_window(i, &mut |db, wt| {
                num += wt * db;
                den += wt;
            });
            out.push(if den > 0.0 { num / den } else { mag_i });
        }
    } else {
        let alpha = p * LN_10 / 20.0;
        for (i, &mag_i) in mag_db.iter().enumerate() {
            let mut max_db = f64::NEG_INFINITY;
            visit_window(i, &mut |db, _wt| {
                if db > max_db {
                    max_db = db;
                }
            });
            if !max_db.is_finite() {
                out.push(mag_i);
                continue;
            }
            let mut sum_exp = 0.0_f64;
            let mut den = 0.0_f64;
            visit_window(i, &mut |db, wt| {
                sum_exp += wt * (alpha * (db - max_db)).exp();
                den += wt;
            });
            if den > 0.0 && sum_exp > 0.0 {
                out.push(max_db + (sum_exp / den).ln() / alpha);
            } else {
                out.push(mag_i);
            }
        }
    }

    Ok(out)
}

/// Smooth a dB curve (e.g. target penalty or correction gain) directly in the dB domain using a
/// Hann window of total support `oct_width` octaves in `log2(f)`. Shared by `target` and `design`.
pub fn smooth_db_hann(freqs_hz: &[f64], vals_db: &[f64], oct_width: f64) -> Vec<f64> {
    if oct_width <= 1e-6 || freqs_hz.len() < 3 || freqs_hz.len() != vals_db.len() {
        return vals_db.to_vec();
    }
    let log2_f: Vec<f64> = freqs_hz.iter().map(|&f| f.max(1e-6).log2()).collect();
    let half_w = 0.5 * oct_width;
    let mut out = Vec::with_capacity(vals_db.len());
    for i in 0..vals_db.len() {
        let c = log2_f[i];
        let lo = log2_f.partition_point(|&lf| lf < c - half_w);
        let hi = log2_f.partition_point(|&lf| lf <= c + half_w);
        let mut num = 0.0_f64;
        let mut den = 0.0_f64;
        for j in lo..hi {
            let d = ((log2_f[j] - c) / half_w).clamp(-1.0, 1.0);
            let w = 0.5 * (1.0 + (PI * d).cos());
            num += w * vals_db[j];
            den += w;
        }
        out.push(if den > 0.0 { num / den } else { vals_db[i] });
    }
    out
}
