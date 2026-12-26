// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Bass resonance detection and natural low-frequency `-6 dB` rolloff estimation (C3 + anti-boom).

use serde::{Deserialize, Serialize};

use crate::analysis::db_to_power;
use crate::analysis::decay::{DecayAnalysis, local_log_median};
use crate::analysis::harmonics::HarmonicAnalysis;
use crate::analysis::modes::{DEFAULT_MODAL_FMAX_HZ, ModeKind, match_nearest_mode, predict_modes};
use crate::analysis::phase::PhaseAnalysis;
use crate::analysis::reflections::GeometryReflectionMatch;
use crate::analysis::sbir::{DEFAULT_SBIR_FMAX_HZ, match_sbir, predict_sbir_for_channel};
use crate::analysis::smoothing::smooth_fractional_octave;
use crate::config::RoomGeometryConfig;
use crate::io::Channel;

/// Configuration for bass resonance and natural LF rolloff detection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResonanceConfig {
    /// Lower search bound for bass resonances (Hz, default `18.0` so sub-50 Hz resonances are found).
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
            bass_min_hz: 18.0,
            bass_max_hz: 200.0,
            midband_ref_range_hz: (200.0, 1_000.0),
            lf_rolloff_drop_db: 6.0,
            min_prominence_db: 2.5,
            full_severity_prominence_db: 10.0,
        }
    }
}

/// A detected low-frequency room or enclosure bass resonance peak.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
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

/// Pair of distinct bass resonances below `100 Hz` plus the saddle/valley between them.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Sub100ResonancePair {
    pub low_res: BassResonance,
    pub high_res: BassResonance,
    /// Frequency of the deepest magnitude valley between `low_res` and `high_res` (Hz).
    pub valley_hz: f64,
    /// Depth of the valley below the average peak level of `(low_res, high_res)` (dB, `>= 0`).
    pub valley_depth_db: f64,
}

/// Provenance of the effective low-frequency speaker protection corner (`FIR-3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LfCornerSource {
    /// Explicitly configured via `target.speaker_lf_corner_hz` or vented `target.port_tuning_hz`.
    Config,
    /// Estimated by fitting a 2nd-order Butterworth high-pass model to the bottom-edge rolloff
    /// against the bass passband when room gain masks the in-room `-6 dB` drop.
    FittedHpModel,
    /// Lowered to `target.open_baffle_lf_floor_hz` for a detected 3-way open-baffle dipole.
    OpenBaffleFloor,
    /// Fallback: in-room `-6 dB` point relative to the `200–1000 Hz` midband reference.
    #[default]
    InRoomMinus6DbFallback,
}

impl LfCornerSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::FittedHpModel => "fitted_hp_model",
            Self::OpenBaffleFloor => "open_baffle_floor",
            Self::InRoomMinus6DbFallback => "in_room_minus6db_fallback",
        }
    }

    #[inline]
    pub fn is_fallback(&self) -> bool {
        matches!(self, Self::InRoomMinus6DbFallback)
    }
}

/// Summary of low-frequency speaker behavior and detected boomy bass resonances.
#[derive(Debug, Clone)]
pub struct BassAnalysis {
    /// Reference midband SPL (median over `midband_ref_range_hz`).
    pub midband_ref_db: f64,
    /// Estimated natural `-6 dB` low-frequency speaker rolloff corner (Hz).
    pub lf_rolloff_hz: f64,
    /// Fitted or explicit system resonance / `-3 dB` pole frequency `f0` (Hz), when known
    /// (used directly by the LF excursion boost cap so `F6` is never mistaken for `f0`).
    pub lf_f0_hz: Option<f64>,
    /// Assumed or fitted 2nd-order quality factor `Q` (default `1/sqrt(2)` Butterworth).
    pub lf_q: f64,
    /// Provenance of `lf_rolloff_hz` (explicit config, HP2 fit, OB floor, or in-room fallback).
    pub lf_corner_source: LfCornerSource,
    /// Strongest detected bass resonance (if any).
    pub primary_resonance: Option<BassResonance>,
    /// All significant bass resonances in `[bass_min_hz, bass_max_hz]`, sorted by descending severity.
    pub resonances: Vec<BassResonance>,
    /// All distinct resonances strictly below `100 Hz` (including iterative sub-50 Hz search).
    pub sub_100_resonances: Vec<BassResonance>,
    /// Secondary resonance found strictly below a penalized `~50 Hz` peak (if present, `18..44 Hz`).
    pub sub_50_resonance: Option<BassResonance>,
    /// Strongest pair of distinct `< 100 Hz` resonances & the inter-resonance valley between them.
    pub sub_100_pair: Option<Sub100ResonancePair>,
}

/// Detect the speaker's natural `-6 dB` LF rolloff and boomy bass resonance peak(s).
pub fn analyze_bass(
    freqs_hz: &[f64],
    mag_db: &[f64],
    decay: Option<&DecayAnalysis>,
    cfg: &ResonanceConfig,
) -> Result<BassAnalysis, String> {
    if freqs_hz.len() != mag_db.len() || freqs_hz.len() < 4 {
        return Err(
            "bass analysis requires matching frequency/magnitude arrays (>= 4 bins)".to_string(),
        );
    }
    // Guard mismatched decay grid instead of silently mispairing bins (D8).
    if let Some(d) = decay
        && (d.freqs_hz.len() != freqs_hz.len()
            || (d.freqs_hz[0] - freqs_hz[0]).abs() > 1e-3
            || (d.freqs_hz[d.freqs_hz.len() - 1] - freqs_hz[freqs_hz.len() - 1]).abs() > 1e-1)
    {
        return Err("bass analysis decay grid does not match freqs_hz".to_string());
    }

    // 1. Midband reference SPL (median over [200, 1000] Hz).
    let midband_ref_db = median_in_range(
        freqs_hz,
        mag_db,
        cfg.midband_ref_range_hz.0,
        cfg.midband_ref_range_hz.1,
    );

    // 2. Smooth at 1/6-octave so isolated narrow room nulls do not fool the LF -6 dB rolloff
    //    estimate (handled by `recovers_below`) while strong narrow bass modes (~50 Hz) do not
    //    smear +6 dB downward across a full 1/3 octave and mask a speaker's true rolloff.
    let (lf_rolloff_hz, lf_f0_hz, lf_corner_source) =
        estimate_lf_corner_with_f0_and_source(freqs_hz, mag_db, midband_ref_db, cfg)?;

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

    // 4. Dedicated dual sub-100 Hz resonance finder (including iterative sub-50 Hz search below
    //    any penalized ~50 Hz resonance, even on the natural LF rolloff slope!).
    let (sub_100_resonances, sub_50_resonance, sub_100_pair) = detect_sub100_dual_resonances(
        freqs_hz,
        &fine_smooth,
        decay,
        midband_ref_db,
        lf_rolloff_hz,
        cfg,
    );

    // Ensure any newly discovered prominent ~45-95 Hz sub-100 Hz resonance is also represented in
    // `resonances` so anti-boom penalty covers it (e.g. a 50 Hz resonance on a 3-way speaker).
    let mut merged_resonances = resonances;
    for sr in &sub_100_resonances {
        if sr.freq_hz >= 42.0 && sr.freq_hz <= 98.0 {
            let exists = merged_resonances
                .iter()
                .any(|r| (sr.freq_hz / r.freq_hz).log2().abs() < 0.22);
            if !exists {
                merged_resonances.push(*sr);
            }
        }
    }
    merged_resonances.sort_by(|a, b| {
        b.severity_01
            .total_cmp(&a.severity_01)
            .then_with(|| b.prominence_db.total_cmp(&a.prominence_db))
    });

    Ok(BassAnalysis {
        midband_ref_db,
        lf_rolloff_hz,
        lf_f0_hz,
        lf_q: std::f64::consts::FRAC_1_SQRT_2,
        lf_corner_source,
        primary_resonance: primary_resonance.or_else(|| merged_resonances.first().copied()),
        resonances: merged_resonances,
        sub_100_resonances,
        sub_50_resonance,
        sub_100_pair,
    })
}

/// Detect up to two distinct bass resonances strictly below `100 Hz`:
/// 1. Scans `[18 Hz .. 98 Hz]` against a tight local saddle baseline (`±0.35 oct` + detrended slope)
///    so adjacent resonances (e.g. `50 Hz` & `75 Hz`, or `30 Hz` & `52 Hz`) don't hide each other.
/// 2. After finding any peak around `~45–95 Hz` (e.g. `50 Hz`), synthetically removes its bell and
///    actively searches strictly BELOW `min(44 Hz, f_upper * 0.78)` down to `18 Hz` on the
///    rolloff-detrended curve for a lower second resonance (`sub_50_resonance`).
/// 3. Identifies the strongest separated `< 100 Hz` resonance pair and the valley between them.
fn detect_sub100_dual_resonances(
    freqs_hz: &[f64],
    fine_smooth: &[f64],
    decay: Option<&DecayAnalysis>,
    midband_ref_db: f64,
    lf_rolloff_hz: f64,
    cfg: &ResonanceConfig,
) -> (
    Vec<BassResonance>,
    Option<BassResonance>,
    Option<Sub100ResonancePair>,
) {
    let n = freqs_hz.len();
    let mut found: Vec<BassResonance> = Vec::new();
    let local_base = local_log_median(freqs_hz, fine_smooth, 0.35);

    // Helper: local peak prominence above neighboring minima within ±0.35 oct.
    let measure_local_prom = |idx: usize, curve: &[f64]| -> f64 {
        let f = freqs_hz[idx];
        let mut min_l = curve[idx];
        let mut j = idx;
        while j > 0 && (f / freqs_hz[j]).log2() <= 0.40 {
            j -= 1;
            min_l = min_l.min(curve[j]);
        }
        let mut min_r = curve[idx];
        let mut k = idx;
        while k + 1 < n && (freqs_hz[k] / f).log2() <= 0.40 {
            k += 1;
            min_r = min_r.min(curve[k]);
        }
        let saddle_ref = 0.5 * (min_l + min_r);
        (curve[idx] - saddle_ref)
            .max(curve[idx] - local_base[idx])
            .max(0.0)
    };

    // Pass 1: find all distinct peaks in [max(18, lf_rolloff*0.45) .. 98 Hz] with >= 2.0 dB prominence.
    let scan_lo = (lf_rolloff_hz * 0.45).clamp(18.0, cfg.bass_min_hz.max(18.0));
    let excess_lin: Vec<f64> = fine_smooth
        .iter()
        .zip(local_base.iter())
        .map(|(&m, &b)| (db_to_power(m) - db_to_power(b)).max(0.0))
        .collect();
    let mut raw_peaks: Vec<(usize, f64)> = Vec::new();
    for i in 1..(n - 1) {
        let f = freqs_hz[i];
        if !(scan_lo..=98.0).contains(&f) {
            continue;
        }
        if fine_smooth[i] >= fine_smooth[i - 1] && fine_smooth[i] >= fine_smooth[i + 1] {
            let prom = measure_local_prom(i, fine_smooth);
            // Ignore deep sub-noise peaks more than 24 dB below midband.
            if prom >= 2.0 && fine_smooth[i] >= midband_ref_db - 24.0 {
                raw_peaks.push((i, prom));
            }
        }
    }
    raw_peaks.sort_by(|a, b| b.1.total_cmp(&a.1));

    // ANL2: measure true -3 dB half-power bandwidth & Q on linear excess instead of hardcoding 6.5!
    let make_res = |idx: usize, prom: f64| -> BassResonance {
        let f = freqs_hz[idx];
        let decay_ex = decay
            .and_then(|d| d.excess_db.get(idx).copied())
            .unwrap_or(0.0);
        let peak_ex = excess_lin[idx];
        let (f_lo, f_hi) = if peak_ex > 0.0 {
            let half_ex = 0.5 * peak_ex;
            let mut l = idx;
            while l > 0 && excess_lin[l] > half_ex && (f / freqs_hz[l]).log2() < 0.75 {
                l -= 1;
            }
            let fl = if l < idx && excess_lin[l] <= half_ex && excess_lin[l + 1] > half_ex {
                let frac = ((half_ex - excess_lin[l]) / (excess_lin[l + 1] - excess_lin[l]))
                    .clamp(0.0, 1.0);
                freqs_hz[l] * (freqs_hz[l + 1] / freqs_hz[l]).powf(frac)
            } else {
                freqs_hz[l]
            };
            let mut r = idx;
            while r + 1 < n && excess_lin[r] > half_ex && (freqs_hz[r] / f).log2() < 0.75 {
                r += 1;
            }
            let fh = if r > idx && excess_lin[r] <= half_ex && excess_lin[r - 1] > half_ex {
                let frac = ((excess_lin[r - 1] - half_ex) / (excess_lin[r - 1] - excess_lin[r]))
                    .clamp(0.0, 1.0);
                freqs_hz[r - 1] * (freqs_hz[r] / freqs_hz[r - 1]).powf(frac)
            } else {
                freqs_hz[r]
            }
            .max(fl * 1.01);
            (fl, fh)
        } else {
            (f * 2.0_f64.powf(-0.15), f * 2.0_f64.powf(0.15))
        };
        let bandwidth_oct = (f_hi / f_lo).log2().max(1.0 / 32.0);
        let q_factor = (f / (f_hi - f_lo)).clamp(0.5, 30.0);
        let span = (cfg.full_severity_prominence_db - 2.0).max(1.0);
        let mag_s = ((prom - 2.0) / span).clamp(0.0, 1.0);
        let dec_b = ((decay_ex - 3.0).max(0.0) / 10.0).clamp(0.0, 0.35);
        BassResonance {
            freq_hz: f,
            prominence_db: prom,
            decay_excess_db: decay_ex,
            bandwidth_oct,
            q_factor,
            severity_01: (mag_s + dec_b).clamp(0.0, 1.0),
        }
    };

    for (idx, prom) in raw_peaks {
        let f = freqs_hz[idx];
        let too_close = found.iter().any(|r| (f / r.freq_hz).log2().abs() < 0.28);
        if !too_close {
            found.push(make_res(idx, prom));
        }
    }

    // Pass 2: Penalize any ~44–65 Hz resonance and keep searching strictly BELOW it (18..44 Hz)
    // on a rolloff-detrended curve so a lower enclosure/port resonance isn't hidden on the slope!
    let mut sub_50_resonance = found.iter().copied().find(|r| r.freq_hz < 44.0);

    if sub_50_resonance.is_none() {
        let upper_50 = found
            .iter()
            .find(|r| (44.0..=68.0).contains(&r.freq_hz))
            .copied();
        let search_hi = upper_50
            .map(|r| (r.freq_hz * 0.78).min(44.0))
            .unwrap_or(44.0);
        // Detrend smooth 2nd-order Butterworth LF rolloff below lf_rolloff_hz before scanning!
        let lf_corner = (lf_rolloff_hz * 3.0_f64.powf(0.25)).max(15.0);
        let mut detrended = vec![0.0_f64; n];
        for i in 0..n {
            let f = freqs_hz[i].max(1.0);
            let rolloff = -10.0 * (1.0 + (lf_corner / f).powi(4)).log10();
            let mut v = fine_smooth[i] - rolloff;
            if let Some(u50) = upper_50 {
                let oct = (f / u50.freq_hz).log2();
                v -= u50.prominence_db * (-0.5 * (oct / 0.16).powi(2)).exp();
            }
            detrended[i] = v;
        }
        let mut best_sub: Option<(usize, f64)> = None;
        for i in 1..(n - 1) {
            let f = freqs_hz[i];
            if f < 18.0 || f > search_hi {
                continue;
            }
            if detrended[i] >= detrended[i - 1]
                && detrended[i] >= detrended[i + 1]
                && fine_smooth[i] >= midband_ref_db - 24.0
            {
                let prom = measure_local_prom(i, &detrended);
                if prom >= 2.2 && best_sub.is_none_or(|(_, bp)| prom > bp) {
                    best_sub = Some((i, prom));
                }
            }
        }
        if let Some((idx, prom)) = best_sub {
            let r = make_res(idx, prom);
            sub_50_resonance = Some(r);
            if !found
                .iter()
                .any(|x| (r.freq_hz / x.freq_hz).log2().abs() < 0.25)
            {
                found.push(r);
            }
        }
    }

    found.sort_by(|a, b| a.freq_hz.total_cmp(&b.freq_hz));

    // Pick the strongest separated pair below 100 Hz using true topographic saddle depth
    // `min(peak_lo, peak_hi) - valley_min` and preferring pairs inside the speaker's usable
    // passband (above ~0.75 * lf_rolloff_hz) so the inter-resonance bump acts on audible bass!
    let mut best_pair: Option<(Sub100ResonancePair, f64)> = None;
    for a in 0..found.len() {
        for b in (a + 1)..found.len() {
            let low = found[a];
            let high = found[b];
            if (high.freq_hz / low.freq_hz).log2() < 0.28 {
                continue;
            }
            let i_lo = freqs_hz.partition_point(|&f| f < low.freq_hz).min(n - 1);
            let i_hi = freqs_hz.partition_point(|&f| f < high.freq_hz).min(n - 1);
            if i_hi <= i_lo + 2 {
                continue;
            }
            let (val_idx, &val_db) = fine_smooth[i_lo..=i_hi]
                .iter()
                .enumerate()
                .min_by(|(_, x), (_, y)| x.total_cmp(y))
                .map(|(off, v)| (i_lo + off, v))
                .unwrap();
            let lower_peak_db = fine_smooth[i_lo].min(fine_smooth[i_hi]);
            let depth = (lower_peak_db - val_db).max(0.0);
            let valley_hz = freqs_hz[val_idx];
            if depth >= 1.5 {
                // Down-weight deep sub-rolloff pairs where the valley lies >12 dB below midband
                // (still selectable if it's the only < 100 Hz pair!).
                let valley_level_rel = val_db - midband_ref_db;
                let passband_weight =
                    if valley_hz >= lf_rolloff_hz * 0.85 && valley_level_rel >= -12.0 {
                        2.0
                    } else if valley_level_rel >= -15.0 {
                        1.0
                    } else {
                        0.35
                    };
                let score = depth * passband_weight;
                let candidate = Sub100ResonancePair {
                    low_res: low,
                    high_res: high,
                    valley_hz,
                    valley_depth_db: depth,
                };
                if best_pair.is_none_or(|(_, bs)| score > bs) {
                    best_pair = Some((candidate, score));
                }
            }
        }
    }

    (found, sub_50_resonance, best_pair.map(|(p, _)| p))
}

/// Estimate a channel's natural `-6 dB` low-frequency rolloff against an explicit reference SPL
/// (`ref_db`, e.g. the shared stereo `common_midband_ref_db` after L/R level anchoring) using
/// `1/6`-octave smoothing so strong narrow bass modes do not artificially smear downward.
pub fn estimate_lf_rolloff_hz_against_ref(
    freqs_hz: &[f64],
    mag_db: &[f64],
    ref_db: f64,
    cfg: &ResonanceConfig,
) -> Result<f64, String> {
    estimate_lf_corner_with_source(freqs_hz, mag_db, ref_db, cfg).map(|(f, _)| f)
}

/// Estimate the low-frequency speaker protection corner along with its [`LfCornerSource`].
///
/// When room gain keeps the in-room `-6 dB` crossing hidden (either the `60–180 Hz` bass passband
/// sits more than `1.5 dB` above `midband_ref_db` or the crossing collapses to `freqs_hz[0]`),
/// attempts to fit a 2nd-order Butterworth high-pass model to the bottom-edge rolloff below `80 Hz`.
pub fn estimate_lf_corner_with_source(
    freqs_hz: &[f64],
    mag_db: &[f64],
    midband_ref_db: f64,
    cfg: &ResonanceConfig,
) -> Result<(f64, LfCornerSource), String> {
    let (f6, _, src) =
        estimate_lf_corner_with_f0_and_source(freqs_hz, mag_db, midband_ref_db, cfg)?;
    Ok((f6, src))
}

/// Estimate the low-frequency `-6 dB` corner (`F6`), optional fitted Butterworth `-3 dB` pole `f0`,
/// and [`LfCornerSource`].
pub fn estimate_lf_corner_with_f0_and_source(
    freqs_hz: &[f64],
    mag_db: &[f64],
    midband_ref_db: f64,
    cfg: &ResonanceConfig,
) -> Result<(f64, Option<f64>, LfCornerSource), String> {
    let smooth6 = smooth_fractional_octave(freqs_hz, mag_db, 1.0 / 6.0)?;
    let in_room_hz = estimate_lf_rolloff_hz(freqs_hz, &smooth6, midband_ref_db, cfg);
    let bass_ref_db = median_in_range(freqs_hz, &smooth6, 60.0, 180.0);
    let fitted = estimate_hp2_lf_corner_hz(freqs_hz, &smooth6, midband_ref_db, bass_ref_db);
    let room_gain_masked = bass_ref_db > midband_ref_db + 1.5 || in_room_hz <= freqs_hz[0] + 1.0;
    if room_gain_masked
        && let Some((f_minus6, f0_hz)) = fitted
        && f_minus6 > in_room_hz + 1.0
    {
        return Ok((f_minus6, Some(f0_hz), LfCornerSource::FittedHpModel));
    }
    Ok((in_room_hz, None, LfCornerSource::InRoomMinus6DbFallback))
}

fn estimate_hp2_lf_corner_hz(
    freqs_hz: &[f64],
    smooth6: &[f64],
    midband_ref_db: f64,
    bass_ref_db: f64,
) -> Option<(f64, f64)> {
    let ref_db = midband_ref_db.max(bass_ref_db);
    if freqs_hz.len() < 8 || smooth6[0] >= ref_db - 3.0 {
        return None;
    }
    let target_hi = (freqs_hz[0] * 1.4).min(35.0);
    let mut hi_slope_idx = 0usize;
    let mut best_dist = f64::INFINITY;
    for (i, &f) in freqs_hz.iter().enumerate() {
        let d = (f - target_hi).abs();
        if d < best_dist {
            best_dist = d;
            hi_slope_idx = i;
        }
    }
    if freqs_hz[hi_slope_idx] <= freqs_hz[0] * 1.1 {
        return None;
    }
    let oct_span = (freqs_hz[hi_slope_idx] / freqs_hz[0]).log2();
    let slope_db_per_oct = (smooth6[hi_slope_idx] - smooth6[0]) / oct_span;
    if slope_db_per_oct < 4.0 {
        return None;
    }

    let fit_indices: Vec<usize> = freqs_hz
        .iter()
        .enumerate()
        .filter_map(|(i, &f)| (f <= 80.0 && smooth6[i] < ref_db - 1.5).then_some(i))
        .collect();
    if fit_indices.len() < 5 {
        return None;
    }

    let mut best_fc = 15.0_f64;
    let mut best_mse = f64::INFINITY;
    for step in 0..=210 {
        let fc = 15.0 + 0.5 * (step as f64);
        let mut sse = 0.0_f64;
        for &i in &fit_indices {
            let ratio = fc / freqs_hz[i];
            let pred = ref_db - 10.0 * (1.0 + ratio.powi(4)).log10();
            let err = smooth6[i] - pred;
            sse += err * err;
        }
        let mse = sse / (fit_indices.len() as f64);
        if mse < best_mse {
            best_mse = mse;
            best_fc = fc;
        }
    }
    let rmse = best_mse.sqrt();
    // `best_fc` is the 2nd-order Butterworth -3.01 dB corner (`1 + (fc/f)^4 = 2`).
    // Convert to the -6.02 dB point (`f_-6 = fc / 3^(1/4)`) because `BassAnalysis::lf_rolloff_hz`
    // and all downstream consumers (`base_psychoacoustic_curve`, pass-2 detrending) treat it as F6.
    let f_minus6 = best_fc / 3.0_f64.powf(0.25);
    if rmse <= 3.5 && f_minus6 > freqs_hz[0] + 1.0 {
        Some((f_minus6, best_fc))
    } else {
        None
    }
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
                if i < start_idx && broad_smooth_db[i + 1] >= threshold {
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

/// Physical cause attribution for a detected room resonance or interference anomaly (Issue #8 A3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResonanceCause {
    /// Standing-wave shoebox room eigenmode `(nx, ny, nz)`.
    Modal {
        order: (u32, u32, u32),
        mode_kind: ModeKind,
        predicted_hz: f64,
    },
    /// Speaker-Boundary Interference Response (quarter-wave null or half-wave reinforcement).
    Sbir {
        surface: String,
        distance_m: f64,
        predicted_hz: f64,
    },
    /// Early boundary reflection comb-filtering matched via ETC image-source delay.
    Reflection { surface: String, delay_ms: f64 },
    /// Geometry absent or no single physical mechanism matched within tolerance.
    #[default]
    Unknown,
}

/// Multi-method fused room resonance record combining magnitude prominence, CSD slow decay,
/// excess group delay, harmonic distortion excitation, and optional theoretical modal/SBIR
/// attribution — plus exact FIR dampening applied!
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FusedRoomResonance {
    pub freq_hz: f64,
    pub prominence_db: f64,
    pub decay_excess_db: f64,
    pub excess_gd_ms: f64,
    pub harmonic_annoyance_01: f64,
    pub q_factor: f64,
    /// Names of independent acoustic methods that confirmed this resonance.
    pub methods: Vec<String>,
    /// Multi-method consensus confidence in `0.0..=1.0`.
    pub confidence_01: f64,
    /// True if confirmed as a resonant room mode (magnitude + slow CSD decay, >= 2 methods,
    /// or corroborated by theoretical shoebox modal model).
    pub is_true_room_mode: bool,
    /// Attributed physical cause (`Modal`, `Sbir`, `Reflection`, or `Unknown`).
    #[serde(default)]
    pub cause: ResonanceCause,
    /// FIR attenuation applied at this frequency (dB, negative = dampened / cut).
    pub dampening_applied_db: Option<f64>,
    /// Measured live acoustic change `active_db - bypass_db` at this frequency (dB, negative = reduced).
    pub measured_reduction_db: Option<f64>,
}

/// Detect and cross-validate room resonances across up to 4 independent measurement methods
/// (without geometry attribution). For geometry-aware 5-method modal/SBIR/reflection fusion, call
/// [`detect_room_resonances_with_geometry`].
#[allow(clippy::too_many_arguments)]
pub fn detect_room_resonances_multi_method(
    freqs_hz: &[f64],
    bass: &BassAnalysis,
    decay: Option<&DecayAnalysis>,
    phase: Option<&PhaseAnalysis>,
    harmonics: Option<&HarmonicAnalysis>,
    correction_db: Option<&[f64]>,
    active_minus_bypass_db: Option<&[f64]>,
) -> Vec<FusedRoomResonance> {
    detect_room_resonances_with_geometry(
        freqs_hz,
        bass,
        decay,
        phase,
        harmonics,
        correction_db,
        active_minus_bypass_db,
        None,
        None,
        None,
    )
}

/// Detect and cross-validate room resonances across up to 5 independent methods:
/// 1. `magnitude_prominence` (1/12-oct bass + sub-100 Hz dual/sub-50 Hz resonance peaks)
/// 2. `csd_slow_decay` (8-cycle Cumulative Spectral Decay lingering energy ridges)
/// 3. `excess_group_delay` (phase/group-delay anomaly peaks in `20–350 Hz`)
/// 4. `harmonic_excitation` (elevated perceptually weighted H2/H3 distortion coincidence)
/// 5. `theoretical_room_mode` (shoebox eigenmode prediction when `geometry` is supplied, ±7% tol)
///
/// Also attributes each resonance's physical [`ResonanceCause`] (`Modal`, `Sbir`, `Reflection`,
/// or `Unknown`) so downstream advisors can recommend targeted placement/treatment fixes.
#[allow(clippy::too_many_arguments)]
pub fn detect_room_resonances_with_geometry(
    freqs_hz: &[f64],
    bass: &BassAnalysis,
    decay: Option<&DecayAnalysis>,
    phase: Option<&PhaseAnalysis>,
    harmonics: Option<&HarmonicAnalysis>,
    correction_db: Option<&[f64]>,
    active_minus_bypass_db: Option<&[f64]>,
    geometry: Option<&RoomGeometryConfig>,
    channel: Option<Channel>,
    etc_matches: Option<&[GeometryReflectionMatch]>,
) -> Vec<FusedRoomResonance> {
    let modal_preds = geometry
        .and_then(|g| predict_modes(g, DEFAULT_MODAL_FMAX_HZ).ok())
        .unwrap_or_default();
    let sbir_preds = match (geometry, channel) {
        (Some(g), Some(ch)) => {
            predict_sbir_for_channel(g, ch, DEFAULT_SBIR_FMAX_HZ).unwrap_or_default()
        }
        (Some(g), None) => {
            predict_sbir_for_channel(g, Channel::Left, DEFAULT_SBIR_FMAX_HZ).unwrap_or_default()
        }
        _ => Vec::new(),
    };
    // Collect candidate resonance frequencies from all independent methods across 18..400 Hz.
    let mut seed_freqs: Vec<f64> = Vec::new();
    for r in &bass.resonances {
        if r.freq_hz <= 400.0 {
            seed_freqs.push(r.freq_hz);
        }
    }
    for r in &bass.sub_100_resonances {
        seed_freqs.push(r.freq_hz);
    }
    if let Some(s50) = bass.sub_50_resonance {
        seed_freqs.push(s50.freq_hz);
    }
    if let Some(d) = decay {
        for p in &d.peaks {
            if (20.0..=400.0).contains(&p.freq_hz) && p.excess_db >= 4.5 {
                seed_freqs.push(p.freq_hz);
            }
        }
    }
    if let Some(ph) = phase {
        // Local excess GD peaks in 25..350 Hz (phase-domain room mode signature).
        let gd = &ph.excess_gd_ms;
        for i in 1..gd.len().saturating_sub(1) {
            let f = ph.freqs_hz[i];
            if (25.0..=350.0).contains(&f)
                && gd[i] >= gd[i - 1]
                && gd[i] >= gd[i + 1]
                && gd[i] >= 1.5
                && gd[i] <= 25.0
            {
                seed_freqs.push(f);
            }
        }
    }

    seed_freqs.sort_by(f64::total_cmp);
    // Cluster nearby detections within 1/5 octave (15%) into unified physical modes.
    let mut clusters: Vec<f64> = Vec::new();
    for f in seed_freqs {
        if !clusters.iter().any(|&c| (f / c).log2().abs() < 0.20) {
            clusters.push(f);
        }
    }

    let nearest = |f_target: f64| -> usize {
        let p = freqs_hz.partition_point(|&f| f < f_target);
        if p == 0 {
            0
        } else if p >= freqs_hz.len() {
            freqs_hz.len() - 1
        } else if (freqs_hz[p] - f_target).abs() < (freqs_hz[p - 1] - f_target).abs() {
            p
        } else {
            p - 1
        }
    };

    let mut fused = Vec::new();
    for f_c in clusters {
        // Find matching magnitude resonance (if any within 0.22 oct).
        let mag_match = bass
            .resonances
            .iter()
            .chain(bass.sub_100_resonances.iter())
            .chain(bass.sub_50_resonance.iter())
            .filter(|r| (r.freq_hz / f_c).log2().abs() < 0.22)
            .max_by(|a, b| a.prominence_db.total_cmp(&b.prominence_db));

        let prominence_db = mag_match.map(|r| r.prominence_db).unwrap_or(0.0);
        let q_factor = mag_match.map(|r| r.q_factor).unwrap_or(6.0);

        // Local max CSD decay excess within ±0.15 oct.
        let decay_excess_db = decay
            .map(|d| {
                d.freqs_hz
                    .iter()
                    .zip(d.excess_db.iter())
                    .filter(|&(&f, _)| (f / f_c).log2().abs() <= 0.15)
                    .map(|(_, &e)| e)
                    .fold(0.0_f64, f64::max)
            })
            .unwrap_or(0.0);

        // Local max excess group delay within ±0.15 oct.
        let excess_gd_ms = phase
            .map(|ph| {
                ph.freqs_hz
                    .iter()
                    .zip(ph.excess_gd_ms.iter())
                    .filter(|&(&f, _)| (f / f_c).log2().abs() <= 0.15)
                    .map(|(_, &g)| g.abs())
                    .fold(0.0_f64, f64::max)
            })
            .unwrap_or(0.0);

        let harmonic_annoyance_01 = harmonics
            .map(|h| {
                h.freqs_hz
                    .iter()
                    .zip(h.annoyance_score_01.iter())
                    .filter(|&(&f, _)| (f / f_c).log2().abs() <= 0.15)
                    .map(|(_, &s)| s)
                    .fold(0.0_f64, f64::max)
            })
            .unwrap_or(0.0);

        let mut methods = Vec::new();
        if prominence_db >= 2.0 {
            methods.push("magnitude_prominence".to_string());
        }
        if decay_excess_db >= 3.0 {
            methods.push("csd_slow_decay".to_string());
        }
        if excess_gd_ms >= 0.85 {
            methods.push("excess_group_delay".to_string());
        }
        if harmonic_annoyance_01 >= 0.15 {
            methods.push("harmonic_excitation".to_string());
        }
        if methods.is_empty() {
            continue;
        }

        let resolved_freq_hz = mag_match.map(|r| r.freq_hz).unwrap_or(f_c);
        let resolved_idx = nearest(resolved_freq_hz);

        // 5th contributor (Issue #8 A3): corroborate with theoretical shoebox eigenmode & SBIR/ETC!
        // Tolerance ±7% accounts for ~10 cm approximate room dimension uncertainty.
        let mut cause = ResonanceCause::Unknown;
        let mut modal_bonus = 0.0_f64;
        if let Some(m) = match_nearest_mode(&modal_preds, resolved_freq_hz, channel, 0.07) {
            let excite = match channel {
                Some(ch) => m.speaker_excite_01(ch),
                None => m.speaker_l_excite_01.max(m.speaker_r_excite_01),
            };
            if excite >= 0.25 && m.listener_level_01 >= 0.20 {
                methods.push("theoretical_room_mode".to_string());
                modal_bonus = 0.14 * m.kind.energy_weight();
                cause = ResonanceCause::Modal {
                    order: m.order,
                    mode_kind: m.kind,
                    predicted_hz: m.freq_hz,
                };
            }
        }
        if matches!(cause, ResonanceCause::Unknown)
            && let Some(s) = match_sbir(&sbir_preds, resolved_freq_hz, false, 0.09)
        {
            cause = ResonanceCause::Sbir {
                surface: s.surface.clone(),
                distance_m: s.distance_m,
                predicted_hz: s.first_peak_hz,
            };
        }
        if matches!(cause, ResonanceCause::Unknown)
            && let Some(matches) = etc_matches
        {
            // Attribute comb-filter ripples (> 120 Hz) to the strongest matched early reflection
            // whose first constructive comb harmonic `k / delay_s` lies near `resolved_freq_hz`.
            if resolved_freq_hz >= 120.0 {
                let best_refl = matches
                    .iter()
                    .filter_map(|gm| {
                        let d_ms = gm.measured_delay_ms.unwrap_or(gm.predicted_delay_ms);
                        let lvl = gm.measured_level_db.unwrap_or(gm.predicted_level_db);
                        if d_ms >= 1.0 && lvl >= -20.0 {
                            let f_comb = 1_000.0 / d_ms;
                            let k = (resolved_freq_hz / f_comb).round().max(1.0);
                            let rel_err =
                                ((resolved_freq_hz - k * f_comb).abs()) / resolved_freq_hz;
                            if rel_err <= 0.08 {
                                return Some((gm, d_ms, lvl));
                            }
                        }
                        None
                    })
                    .max_by(|a, b| a.2.total_cmp(&b.2));
                if let Some((gm, d_ms, _)) = best_refl {
                    cause = ResonanceCause::Reflection {
                        surface: gm.surface.clone(),
                        delay_ms: d_ms,
                    };
                }
            }
        }

        let mag_score = (prominence_db / 10.0).clamp(0.0, 1.0);
        let dec_score = (decay_excess_db / 12.0).clamp(0.0, 1.0);
        let gd_score = (excess_gd_ms / 4.0).clamp(0.0, 1.0);
        let method_bonus = ((methods.len().saturating_sub(1)) as f64 * 0.15).clamp(0.0, 0.35);
        let confidence_01 =
            (0.45 * mag_score + 0.30 * dec_score + 0.15 * gd_score + method_bonus + modal_bonus)
                .clamp(0.0, 1.0);
        let is_true_room_mode = matches!(cause, ResonanceCause::Modal { .. })
            || methods.len() >= 2
            || prominence_db >= 5.0
            || decay_excess_db >= 6.0;

        let dampening_applied_db = correction_db.and_then(|c| c.get(resolved_idx).copied());
        let measured_reduction_db =
            active_minus_bypass_db.and_then(|d| d.get(resolved_idx).copied());

        fused.push(FusedRoomResonance {
            freq_hz: resolved_freq_hz,
            prominence_db,
            decay_excess_db,
            excess_gd_ms,
            harmonic_annoyance_01,
            q_factor,
            methods,
            confidence_01,
            is_true_room_mode,
            cause,
            dampening_applied_db,
            measured_reduction_db,
        });
    }

    fused.sort_by(|a, b| {
        b.confidence_01
            .total_cmp(&a.confidence_01)
            .then_with(|| a.freq_hz.total_cmp(&b.freq_hz))
    });
    // Deduplicate entries whose resolved `freq_hz` snapped to the same physical mode (within 0.15 oct).
    let mut deduped: Vec<FusedRoomResonance> = Vec::with_capacity(fused.len());
    for item in fused {
        if !deduped
            .iter()
            .any(|existing| (item.freq_hz / existing.freq_hz).log2().abs() < 0.15)
        {
            deduped.push(item);
        }
    }
    deduped
}
