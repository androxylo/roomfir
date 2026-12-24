// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Acoustic measurement analysis: arrival detection, FDW, multi-position spatial averaging,
//! psychoacoustic smoothing, CSD decay analysis, harmonic distortion, and bass resonance detection.

pub mod decay;
pub mod fdw;
pub mod harmonics;
pub mod modes;
pub mod phase;
pub mod reflections;
pub mod resonance;
pub mod sbir;
pub mod smoothing;
pub mod spatial;

/// Minimum linear magnitude floor (`-300 dB`) to prevent `log10(0)`.
pub const MAG_FLOOR: f64 = 1e-15;

/// Convert linear amplitude to decibels (`20 * log10(max(mag, MAG_FLOOR))`).
#[inline]
pub fn mag_to_db(mag: f64) -> f64 {
    20.0 * mag.abs().max(MAG_FLOOR).log10()
}

/// Convert decibels to linear amplitude (`10^(db / 20)`).
#[inline]
pub fn db_to_mag(db: f64) -> f64 {
    10.0_f64.powf(db / 20.0)
}

/// Convert linear power (`|H|^2`) to decibels (`10 * log10(max(p, MAG_FLOOR^2))`).
#[inline]
pub fn power_to_db(power: f64) -> f64 {
    10.0 * power.max(MAG_FLOOR * MAG_FLOOR).log10()
}

/// Convert decibels to linear power (`10^(db / 10)`).
#[inline]
pub fn db_to_power(db: f64) -> f64 {
    10.0_f64.powf(db / 10.0)
}

/// Index of maximum absolute amplitude in a slice (`None` if empty).
#[inline]
pub fn argmax_abs(samples: &[f64]) -> Option<usize> {
    samples
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
        .map(|(i, _)| i)
}

/// Right-half Tukey window weight for sample distance `k in 1..=len` from the peak:
/// `1.0` over the flat region, smoothly cosine-tapering to `0.0` over the outer `taper_fraction`.
#[inline]
pub fn half_tukey_weight(k: usize, len: usize, taper_fraction: f64) -> f64 {
    if len == 0 {
        return 1.0;
    }
    let frac = taper_fraction.clamp(0.0, 1.0);
    let x = (k as f64) / (len as f64);
    let flat_end = 1.0 - frac;
    if x <= flat_end || frac <= 1e-12 {
        1.0
    } else {
        let t = ((x - flat_end) / frac).clamp(0.0, 1.0);
        0.5 * (1.0 + (std::f64::consts::PI * t).cos())
    }
}

/// Logarithmically spaced frequency grid (`PPO` points per octave) used across analysis & design.
#[derive(Debug, Clone, PartialEq)]
pub struct LogFreqGrid {
    pub f_min_hz: f64,
    pub f_max_hz: f64,
    pub points_per_octave: f64,
    pub freqs_hz: Vec<f64>,
}

impl LogFreqGrid {
    /// Construct a log-spaced grid covering `[f_min_hz, f_max_hz]` at `points_per_octave` (e.g. 96).
    pub fn new(f_min_hz: f64, f_max_hz: f64, points_per_octave: f64) -> Result<Self, String> {
        if !f_min_hz.is_finite() || f_min_hz <= 0.0 {
            return Err(format!("invalid grid f_min_hz={f_min_hz}"));
        }
        if !f_max_hz.is_finite() || f_max_hz <= f_min_hz {
            return Err(format!(
                "invalid grid f_max_hz={f_max_hz} (must be > f_min_hz={f_min_hz})"
            ));
        }
        if !points_per_octave.is_finite() || points_per_octave < 1.0 {
            return Err(format!("invalid points_per_octave={points_per_octave}"));
        }
        let octaves = (f_max_hz / f_min_hz).log2();
        let steps = (octaves * points_per_octave).ceil() as usize;
        let ratio = 2.0_f64.powf(1.0 / points_per_octave);
        let mut freqs_hz = Vec::with_capacity(steps + 1);
        for i in 0..=steps {
            let f = f_min_hz * ratio.powi(i as i32);
            if f > f_max_hz * (1.0 + 1e-9) {
                break;
            }
            freqs_hz.push(f.min(f_max_hz));
        }
        if freqs_hz.len() < 2 {
            return Err("frequency grid has fewer than 2 points".to_string());
        }
        Ok(Self {
            f_min_hz,
            f_max_hz,
            points_per_octave,
            freqs_hz,
        })
    }

    /// Standard audio analysis grid: `20 Hz – 20,000 Hz` at `96` points per octave (~957 bins).
    pub fn standard_audio() -> Self {
        Self::new(20.0, 20_000.0, 96.0).expect("valid standard grid")
    }

    pub fn len(&self) -> usize {
        self.freqs_hz.len()
    }

    pub fn is_empty(&self) -> bool {
        self.freqs_hz.is_empty()
    }

    /// Return the index of the frequency bin nearest in log-frequency to `freq_hz`.
    pub fn nearest_index(&self, freq_hz: f64) -> usize {
        if self.freqs_hz.len() <= 1 || freq_hz <= self.freqs_hz[0] {
            return 0;
        }
        let last = self.freqs_hz.len() - 1;
        if freq_hz >= self.freqs_hz[last] {
            return last;
        }
        let idx = self.freqs_hz.partition_point(|&f| f < freq_hz);
        if idx == 0 {
            0
        } else if idx >= self.freqs_hz.len() {
            last
        } else {
            let d0 = (freq_hz / self.freqs_hz[idx - 1]).ln().abs();
            let d1 = (self.freqs_hz[idx] / freq_hz).ln().abs();
            if d0 <= d1 { idx - 1 } else { idx }
        }
    }
}

/// Interpolate a sorted `(freqs, values)` curve onto `target_freqs` in log-frequency space
/// (clamping safely at endpoints without panicking on malformed inputs, AN11).
pub fn interp_log_freq(src_freqs: &[f64], src_vals: &[f64], target_freqs: &[f64]) -> Vec<f64> {
    let n = src_freqs.len().min(src_vals.len());
    if n == 0 {
        return vec![0.0; target_freqs.len()];
    }
    let sf = &src_freqs[..n];
    let sv = &src_vals[..n];
    let last = n - 1;
    let mut out = Vec::with_capacity(target_freqs.len());
    for &f in target_freqs {
        if !f.is_finite() || f <= 0.0 || !sf[0].is_finite() || f <= sf[0] {
            out.push(if sv[0].is_finite() { sv[0] } else { 0.0 });
            continue;
        }
        if !sf[last].is_finite() || f >= sf[last] {
            out.push(if sv[last].is_finite() { sv[last] } else { 0.0 });
            continue;
        }
        let idx = sf.partition_point(|&x| x < f).clamp(1, last);
        let f0 = sf[idx - 1];
        let f1 = sf[idx];
        let v0 = if sv[idx - 1].is_finite() {
            sv[idx - 1]
        } else {
            0.0
        };
        let v1 = if sv[idx].is_finite() { sv[idx] } else { v0 };
        let t = if f0.is_finite() && f1.is_finite() && f0 > 0.0 && f1 > f0 {
            let denom = (f1 / f0).ln();
            if denom.abs() < 1e-12 {
                0.0
            } else {
                ((f / f0).ln() / denom).clamp(0.0, 1.0)
            }
        } else {
            0.0
        };
        out.push(v0 + t * (v1 - v0));
    }
    out
}

/// Direct-sound arrival estimate for a time-domain impulse response.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ArrivalInfo {
    /// Sample index of maximum absolute amplitude (`argmax |h[n]|`).
    pub peak_index: usize,
    /// Parabolic sub-sample refined peak index.
    pub fractional_peak_index: f64,
    /// First sample leading into the peak exceeding `-20 dB` (`0.1 * |peak|`).
    pub onset_index: usize,
    /// Signed amplitude at `peak_index`.
    pub peak_value: f64,
}

/// Locate the direct-sound peak and causal onset in a time-domain impulse response.
pub fn find_direct_arrival(ir: &[f64], hint_peak: Option<usize>) -> Result<ArrivalInfo, String> {
    if ir.is_empty() {
        return Err("cannot detect direct arrival in empty impulse response".to_string());
    }
    let (global_idx, &global_val) = ir
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
        .ok_or_else(|| "empty impulse response".to_string())?;
    let global_abs = global_val.abs();
    if global_abs == 0.0 || !global_abs.is_finite() {
        return Err("impulse response is silent or non-finite".to_string());
    }

    // Use REW's hint peak if it sits on (within 1 dB of) the global peak, otherwise global peak.
    let peak_index = match hint_peak {
        Some(h) if h < ir.len() && ir[h].abs() >= global_abs * 0.89 => h,
        _ => global_idx,
    };
    let peak_value = ir[peak_index];

    // 3-point parabolic interpolation on signed h[n] (aligned to peak polarity) so opposite-sign
    // neighboring samples never bias fractional peak refinement (D11).
    let fractional_peak_index = if peak_index > 0 && peak_index + 1 < ir.len() {
        let sign = if peak_value >= 0.0 { 1.0 } else { -1.0 };
        let y0 = ir[peak_index - 1] * sign;
        let y1 = ir[peak_index] * sign;
        let y2 = ir[peak_index + 1] * sign;
        let denom = y0 - 2.0 * y1 + y2;
        if denom < -1e-18 {
            let delta = (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5);
            (peak_index as f64) + delta
        } else {
            peak_index as f64
        }
    } else {
        peak_index as f64
    };

    // Walk backward up to 512 samples (~10.7 ms at 48 kHz) to locate the -20 dB causal onset (D11).
    let threshold = peak_value.abs() * 0.1;
    let search_start = peak_index.saturating_sub(512);
    let onset_index = (search_start..=peak_index)
        .find(|&i| ir[i].abs() >= threshold)
        .unwrap_or(peak_index);

    Ok(ArrivalInfo {
        peak_index,
        fractional_peak_index,
        onset_index,
        peak_value,
    })
}
