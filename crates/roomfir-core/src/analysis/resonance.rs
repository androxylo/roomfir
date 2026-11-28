// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Bass resonance detection and natural low-frequency `-6 dB` rolloff estimation (C3 + anti-boom).

use crate::analysis::db_to_power;
use crate::analysis::decay::{DecayAnalysis, local_log_median};
use crate::analysis::smoothing::smooth_fractional_octave;

/// Configuration for bass resonance and natural LF rolloff detection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResonanceConfig {
    /// Lower search bound for bass resonances (Hz, default `25.0`).
    pub bass_min_hz: f64,
    /// Upper search bound for bass resonances (Hz, default `200.0`).
    pub bass_max_hz: f64,
    /// Midband anchor window `[min, max]` Hz for natural LF `-6 dB` reference (default `[200.0, 1000.0]`).
    pub midband_ref_range_hz: (f64, f64),
    /// Drop below midband reference defining natural LF rolloff (dB, default `6.0` per C3).
    pub lf_rolloff_drop_db: f64,
    /// Minimum prominence above local baseline (dB) to flag a bass resonance (default `2.5`).
    pub min_prominence_db: f64,
    /// Prominence (dB) that saturates resonance severity at `1.0` (default `10.0`).
    pub full_severity_prominence_db: f64,
}

impl Default for ResonanceConfig {
    fn default() -> Self {
        Self {
            bass_min_hz: 25.0,
            bass_max_hz: 200.0,
            midband_ref_range_hz: (200.0, 1_000.0),
            lf_rolloff_drop_db: 6.0,
            min_prominence_db: 2.5,
            full_severity_prominence_db: 10.0,
        }
    }
}

/// A detected low-frequency room or enclosure bass resonance peak.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BassResonance {
    pub freq_hz: f64,
    /// Magnitude prominence above local smoothed baseline (dB).
    pub prominence_db: f64,
    /// Slow-decay excess at this frequency if CSD decay analysis was supplied (dB).
    pub decay_excess_db: f64,
    /// Estimated `-3 dB` bandwidth in octaves.
    pub bandwidth_oct: f64,
    /// Estimated acoustic Q factor (`f0 / (f_hi - f_lo)`).
    pub q_factor: f64,
    /// Combined severity in `0.0..=1.0` (prominence boosted by slow modal decay).
    pub severity_01: f64,
}

/// Summary of low-frequency speaker behavior and detected boomy bass resonances.
#[derive(Debug, Clone)]
pub struct BassAnalysis {
    /// Reference midband SPL (median over `midband_ref_range_hz`).
    pub midband_ref_db: f64,
    /// Estimated natural `-6 dB` low-frequency speaker rolloff corner (Hz).
    pub lf_rolloff_hz: f64,
    /// Strongest detected bass resonance (if any).
    pub primary_resonance: Option<BassResonance>,
    /// All significant bass resonances in `[bass_min_hz, bass_max_hz]`, sorted by descending severity.
    pub resonances: Vec<BassResonance>,
}

/// Detect the speaker's natural `-6 dB` LF rolloff and boomy bass resonance peak(s).
pub fn analyze_bass(
    freqs_hz: &[f64],
    mag_db: &[f64],
    decay: Option<&DecayAnalysis>,
    cfg: &ResonanceConfig,
) -> Result<BassAnalysis, String> {
    if freqs_hz.len() != mag_db.len() || freqs_hz.len() < 4 {
        return Err("bass analysis requires matching frequency/magnitude arrays (>= 4 bins)".to_string());
    }
    // Guard mismatched decay grid instead of silently mispairing bins (D8).
    if let Some(d) = decay {
        if d.freqs_hz.len() != freqs_hz.len()
            || (d.freqs_hz[0] - freqs_hz[0]).abs() > 1e-3
            || (d.freqs_hz[d.freqs_hz.len() - 1] - freqs_hz[freqs_hz.len() - 1]).abs() > 1e-1
        {
            return Err("bass analysis decay grid does not match freqs_hz".to_string());
        }
    }

    // 1. Midband reference SPL (median over [200, 1000] Hz).
    let midband_ref_db = median_in_range(freqs_hz, mag_db, cfg.midband_ref_range_hz.0, cfg.midband_ref_range_hz.1);

    // 2. Smooth at 1/3-octave so isolated narrow room nulls do not fool the LF -6 dB rolloff estimate.
    let broad_smooth = smooth_fractional_octave(freqs_hz, mag_db, 1.0 / 3.0)?;
    let lf_rolloff_hz = estimate_lf_rolloff_hz(freqs_hz, &broad_smooth, midband_ref_db, cfg);

    // 3. Smooth at 1/12-octave to keep modal bass peaks sharp while suppressing bin noise,
    //    then compare against a broad 1.2-octave local median baseline.
    let fine_smooth = smooth_fractional_octave(freqs_hz, mag_db, 1.0 / 12.0)?;
    let baseline = local_log_median(freqs_hz, &fine_smooth, 0.6);

    let n = freqs_hz.len();
    let mut prominence = vec![0.0_f64; n];
    // Linear excess power above local baseline for unbiased half-power (-3 dB) Q estimation (AN4/D9).
    let mut excess_lin = vec![0.0_f64; n];
    for i in 0..n {
        // Also compare against midband_ref_db so a genuine broadband bass peak isn't hidden by its own median.
        let above_local = fine_smooth[i] - baseline[i];
        let above_mid = fine_smooth[i] - midband_ref_db;
        prominence[i] = above_local.max(above_mid * 0.85).max(0.0);
        excess_lin[i] = (db_to_power(fine_smooth[i]) - db_to_power(baseline[i])).max(0.0);
    }

    let mut candidates = Vec::new();
    let span = (cfg.full_severity_prominence_db - cfg.min_prominence_db).max(1.0);

    for i in 1..n - 1 {
        let f = freqs_hz[i];
        if f < cfg.bass_min_hz || f > cfg.bass_max_hz {
            continue;
        }
        // Only treat peaks above the speaker's LF rolloff region (allow slight margin below f3/f6).
        if f < lf_rolloff_hz * 0.75 {
            continue;
        }
        if fine_smooth[i] >= fine_smooth[i - 1]
            && fine_smooth[i] >= fine_smooth[i + 1]
            && prominence[i] >= cfg.min_prominence_db
        {
            let decay_ex = decay
                .and_then(|d| d.excess_db.get(i).copied())
                .unwrap_or(0.0);

            // Half-power crossings measured on linear excess above local baseline (unbiased Q, AN4/D9).
            let peak_ex = excess_lin[i];
            let (f_lo, f_hi) = if peak_ex > 0.0 {
                let half_ex = 0.5 * peak_ex;
                let mut l = i;
                while l > 0 && excess_lin[l] > half_ex && (f / freqs_hz[l]).log2() < 0.75 {
                    l -= 1;
                }
                let f_lo = if l < i && excess_lin[l] <= half_ex && excess_lin[l + 1] > half_ex {
                    let frac = ((half_ex - excess_lin[l]) / (excess_lin[l + 1] - excess_lin[l]))
                        .clamp(0.0, 1.0);
                    freqs_hz[l] * (freqs_hz[l + 1] / freqs_hz[l]).powf(frac)
                } else {
                    freqs_hz[l]
                };

                let mut r = i;
                while r + 1 < n && excess_lin[r] > half_ex && (freqs_hz[r] / f).log2() < 0.75 {
                    r += 1;
                }
                let f_hi = if r > i && excess_lin[r] <= half_ex && excess_lin[r - 1] > half_ex {
                    let frac = ((excess_lin[r - 1] - half_ex)
                        / (excess_lin[r - 1] - excess_lin[r]))
                        .clamp(0.0, 1.0);
                    freqs_hz[r - 1] * (freqs_hz[r] / freqs_hz[r - 1]).powf(frac)
                } else {
                    freqs_hz[r]
                }
                .max(f_lo * 1.01);
                (f_lo, f_hi)
            } else {
                // Fallback when peak rises only above midband_ref (not local baseline).
                (f * 2.0_f64.powf(-0.25), f * 2.0_f64.powf(0.25))
            };

            let bandwidth_oct = (f_hi / f_lo).log2().max(1.0 / 32.0);
            let q_factor = (f / (f_hi - f_lo)).clamp(0.5, 30.0);

            // Slow modal decay amplifies severity (up to +0.35 bonus).
            let mag_score = ((prominence[i] - cfg.min_prominence_db) / span).clamp(0.0, 1.0);
            let decay_bonus = ((decay_ex - 3.0).max(0.0) / 10.0).clamp(0.0, 0.35);
            let severity_01 = (mag_score + decay_bonus).clamp(0.0, 1.0);

            candidates.push(BassResonance {
                freq_hz: f,
                prominence_db: prominence[i],
                decay_excess_db: decay_ex,
                bandwidth_oct,
                q_factor,
                severity_01,
            });
        }
    }

    candidates.sort_by(|a, b| {
        b.severity_01
            .total_cmp(&a.severity_01)
            .then_with(|| b.prominence_db.total_cmp(&a.prominence_db))
    });

    // Deduplicate resonances within 1/4 octave.
    let mut resonances: Vec<BassResonance> = Vec::new();
    for c in candidates {
        let too_close = resonances
            .iter()
            .any(|r| (c.freq_hz / r.freq_hz).log2().abs() < 0.25);
        if !too_close {
            resonances.push(c);
        }
    }

    let primary_resonance = resonances.first().copied();
    Ok(BassAnalysis {
        midband_ref_db,
        lf_rolloff_hz,
        primary_resonance,
        resonances,
    })
}

fn estimate_lf_rolloff_hz(
    freqs_hz: &[f64],
    broad_smooth_db: &[f64],
    midband_ref_db: f64,
    cfg: &ResonanceConfig,
) -> f64 {
    let threshold = midband_ref_db - cfg.lf_rolloff_drop_db;
    let start_idx = freqs_hz
        .partition_point(|&f| f < cfg.midband_ref_range_hz.0)
        .min(freqs_hz.len() - 1);

    // Walk downward from midband edge; require staying below threshold down to f_min
    // (or find the highest frequency below midband where every lower bin is below threshold).
    let mut rolloff_hz = freqs_hz[0];
    for i in (0..=start_idx).rev() {
        if broad_smooth_db[i] < threshold {
            // Confirm this isn't an isolated dip that recovers significantly below.
            let recovers_below = (0..i).any(|j| broad_smooth_db[j] >= threshold + 1.5);
            if !recovers_below {
                // Interpolate crossing between i and i+1 if possible.
                if i + 1 <= start_idx && broad_smooth_db[i + 1] >= threshold {
                    let y0 = broad_smooth_db[i];
                    let y1 = broad_smooth_db[i + 1];
                    let t = ((threshold - y0) / (y1 - y0).max(1e-9)).clamp(0.0, 1.0);
                    rolloff_hz = freqs_hz[i] * (freqs_hz[i + 1] / freqs_hz[i]).powf(t);
                } else {
                    rolloff_hz = freqs_hz[i];
                }
                break;
            }
        }
    }
    rolloff_hz.clamp(freqs_hz[0], cfg.midband_ref_range_hz.0)
}

fn median_in_range(freqs_hz: &[f64], vals: &[f64], f_lo: f64, f_hi: f64) -> f64 {
    let mut slice: Vec<f64> = freqs_hz
        .iter()
        .zip(vals.iter())
        .filter(|(f, _)| **f >= f_lo && **f <= f_hi)
        .map(|(_, &v)| v)
        .collect();
    if slice.is_empty() {
        slice.extend_from_slice(vals);
    }
    slice.sort_by(f64::total_cmp);
    slice[slice.len() / 2]
}
