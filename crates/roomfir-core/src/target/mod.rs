// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Measurement-driven adaptive target curve composer.
//!
//! Combines the base psychoacoustic curve (flat mids/treble + `+3 dB` bass shelf + natural LF
//! rolloff guard) with smooth, conservative, measurement-derived penalties for:
//! - detected boomy bass resonances,
//! - lingering CSD spectral decay ridges, and
//! - perceptually weighted harmonic distortion peaks.
//!
//! Also emits a per-frequency `max_boost_cap_db` mask that smoothly suppresses positive boost
//! (`0.0 dB` at high severity) using `>= 1/3`-octave-smoothed decay/harmonic boost-block scores
//! mapped via a C1 raised cosine, restricts decay-based boost blocking to `< 1 kHz` (`FIR-17`),
//! and ramps smoothly from `0.0 dB` below the speaker's LF protection corner (`FIR-3`).

pub mod curves;

use std::f64::consts::PI;
use std::path::Path;

use crate::analysis::decay::DecayAnalysis;
use crate::analysis::harmonics::HarmonicAnalysis;
use crate::analysis::resonance::{BassAnalysis, LfCornerSource};
use crate::analysis::smoothing::smooth_db_hann;
use crate::config::{AdaptiveTargetConfig, PenaltyConfig};
use crate::target::curves::{base_psychoacoustic_curve, load_rew_target_curve};

/// Upper frequency where decay-based boost blocking retains full weight (Hz, `FIR-17`).
const DECAY_BOOST_BLOCK_FULL_HZ: f64 = 700.0;
/// Frequency at and above which decay-based boost blocking is strictly disabled (Hz, `FIR-17`).
const DECAY_BOOST_BLOCK_ZERO_HZ: f64 = 1_000.0;
/// Minimum Hann support (octaves) for smoothing boost-block scores (`2/3 oct` support = `1/3 oct` FWHM).
const BOOST_BLOCK_SCORE_SMOOTH_OCT: f64 = 2.0 / 3.0;

/// Smooth raised-cosine frequency weight restricting decay-based boost blocking to `< 1 kHz` (`FIR-17`).
#[inline]
fn decay_boost_block_freq_weight(freq_hz: f64) -> f64 {
    if freq_hz <= DECAY_BOOST_BLOCK_FULL_HZ {
        1.0
    } else if freq_hz >= DECAY_BOOST_BLOCK_ZERO_HZ {
        0.0
    } else {
        let span = (DECAY_BOOST_BLOCK_ZERO_HZ / DECAY_BOOST_BLOCK_FULL_HZ).log2();
        let u = ((freq_hz / DECAY_BOOST_BLOCK_FULL_HZ).log2() / span).clamp(0.0, 1.0);
        0.5 * (1.0 + (PI * u).cos())
    }
}

/// C1-continuous raised-cosine boost-block factor in `[0.0, 1.0]`:
/// `1.0` at `score <= 0`, `0.0` at `score >= block_thresh`, with zero slope at both ends (`FIR-17`).
#[inline]
fn smooth_boost_block_factor(score: f64, block_thresh: f64) -> f64 {
    if !score.is_finite() || score <= 0.0 {
        return 1.0;
    }
    if block_thresh <= 1e-6 {
        return 0.0;
    }
    let u = (score / block_thresh).clamp(0.0, 1.0);
    0.5 * (1.0 + (PI * u).cos())
}

/// Complete measurement-driven target curve and boost-cap profile on a shared frequency grid.
#[derive(Debug, Clone)]
pub struct AdaptiveTarget {
    pub freqs_hz: Vec<f64>,
    /// Base psychoacoustic target curve before adaptive penalties (dB SPL).
    pub base_curve_db: Vec<f64>,
    /// Anti-boom attenuation applied for detected bass resonances (`<= 0.0` dB).
    pub bass_resonance_penalty_db: Vec<f64>,
    /// Attenuation applied for slow-decaying CSD ringing ridges (`<= 0.0` dB).
    pub decay_penalty_db: Vec<f64>,
    /// Attenuation applied for elevated perceptually weighted harmonics (`<= 0.0` dB).
    pub harmonic_penalty_db: Vec<f64>,
    /// Smooth, capped combined adaptive penalty (`<= 0.0` dB).
    pub total_penalty_db: Vec<f64>,
    /// Optional smooth inter-resonance lift (`>= 0.0` dB) applied strictly between two `< 100 Hz`
    /// resonances (tapered to `0.0` at both resonance peaks so boominess is never boosted).
    pub inter_resonance_lift_db: Vec<f64>,
    /// Optional smooth omnidirectional sub-`100 Hz` cross-channel bass-sum compensation lift
    /// (`>= 0.0` dB) applied to a capable channel when the opposite speaker rolls off earlier.
    pub omni_bass_compensation_db: Vec<f64>,
    /// Final target magnitude curve
    /// (`base_curve_db + total_penalty_db + inter_resonance_lift_db + omni_bass_compensation_db`, dB SPL).
    pub target_db: Vec<f64>,
    /// Per-bin positive boost ceiling (`0.0..=default_max_boost_db`, dB).
    pub max_boost_cap_db: Vec<f64>,
    pub midband_ref_db: f64,
    pub lf_rolloff_hz: f64,
    pub lf_f0_hz: Option<f64>,
    pub lf_q: f64,
    pub lf_corner_source: LfCornerSource,
}

/// Build an [`AdaptiveTarget`] from acoustic analysis results and configuration.
pub fn build_adaptive_target(
    freqs_hz: &[f64],
    bass: &BassAnalysis,
    decay: Option<&DecayAnalysis>,
    harmonics: Option<&HarmonicAnalysis>,
    target_cfg: &AdaptiveTargetConfig,
    penalty_cfg: &PenaltyConfig,
    default_max_boost_db: f64,
) -> Result<AdaptiveTarget, String> {
    let n = freqs_hz.len();
    if n < 2 {
        return Err("build_adaptive_target requires at least 2 frequency bins".to_string());
    }
    if let Some(d) = decay
        && d.freqs_hz.len() != n
    {
        return Err("decay analysis grid length does not match freqs_hz".to_string());
    }
    if let Some(h) = harmonics
        && h.freqs_hz.len() != n
    {
        return Err("harmonic analysis grid length does not match freqs_hz".to_string());
    }

    // 1. Base target curve (custom REW .txt or parametric flat-mid/treble + 3 dB bass shelf).
    let base_curve_db = if let Some(ref path_str) = target_cfg.custom_curve_path {
        load_rew_target_curve(Path::new(path_str), freqs_hz, bass.midband_ref_db)?
    } else {
        base_psychoacoustic_curve(
            freqs_hz,
            bass.midband_ref_db,
            bass.lf_rolloff_hz,
            target_cfg,
        )
    };

    // 2. Bass resonance anti-boom penalty (smooth log-Gaussian bells around detected resonances).
    //    Use a tighter sigma for the hard boost-block mask so locking boost at a ~50 Hz room mode
    //    does not spill half an octave down and block clean deep-bass capability at 40 Hz!
    let mut raw_bass_pen = vec![0.0_f64; n];
    let mut bass_severity_per_bin = vec![0.0_f64; n];
    for res in &bass.resonances {
        let sigma_oct = (res.bandwidth_oct * 0.65).clamp(0.08, 0.35);
        let boost_sigma_oct = (res.bandwidth_oct * 0.55).clamp(0.12, 0.24);
        let depth = penalty_cfg.max_bass_resonance_penalty_db * res.severity_01;
        for (i, &f) in freqs_hz.iter().enumerate() {
            let oct = (f / res.freq_hz).log2();
            let bell = (-0.5 * (oct / sigma_oct).powi(2)).exp();
            let boost_bell = (-0.5 * (oct / boost_sigma_oct).powi(2)).exp();
            raw_bass_pen[i] = raw_bass_pen[i].min(-depth * bell);
            bass_severity_per_bin[i] = bass_severity_per_bin[i].max(res.severity_01 * boost_bell);
        }
    }

    // 3. Decay (CSD ringing) penalty.
    let mut raw_decay_pen = vec![0.0_f64; n];
    if let Some(d) = decay {
        for i in 0..n {
            raw_decay_pen[i] = -penalty_cfg.max_decay_penalty_db * d.anomaly_score_01[i];
        }
    }

    // 4. Perceptually weighted harmonic distortion penalty.
    let mut raw_harm_pen = vec![0.0_f64; n];
    if let Some(h) = harmonics {
        for i in 0..n {
            raw_harm_pen[i] = -penalty_cfg.max_harmonic_penalty_db * h.annoyance_score_01[i];
        }
    }

    // 5. Smooth each penalty curve in log-frequency so target dips stay gentle & musical,
    //    then combine and clamp to `-max_total_annoyance_penalty_db`.
    let sm_oct = penalty_cfg.penalty_smoothing_oct.max(0.0);
    let bass_resonance_penalty_db = smooth_db_hann(freqs_hz, &raw_bass_pen, sm_oct);
    let decay_penalty_db = smooth_db_hann(freqs_hz, &raw_decay_pen, sm_oct);
    let harmonic_penalty_db = smooth_db_hann(freqs_hz, &raw_harm_pen, sm_oct);

    // 5b. Inter-resonance saddle lift strictly between two detected < 100 Hz resonances:
    //     peaks smoothly at `valley_hz` and returns to exact 0.0 dB at `low_res` & `high_res`
    //     so the area between the two resonances is gently bumped up while the boomy peaks stay cut!
    let mut inter_resonance_lift_db = vec![0.0_f64; n];
    if target_cfg.inter_resonance_bump_db > 1e-6
        && let Some(pair) = bass.sub_100_pair
    {
        let log_lo = pair.low_res.freq_hz.log2();
        let log_hi = pair.high_res.freq_hz.log2();
        let log_val = pair.valley_hz.log2().clamp(log_lo + 0.02, log_hi - 0.02);
        // Scale bump smoothly by actual valley depth (capped at configured `inter_resonance_bump_db`).
        let eff_bump = target_cfg
            .inter_resonance_bump_db
            .min(pair.valley_depth_db * 0.75);
        for (i, &f) in freqs_hz.iter().enumerate() {
            let lf = f.log2();
            if lf > log_lo && lf < log_hi {
                let u = if lf <= log_val {
                    (lf - log_lo) / (log_val - log_lo).max(1e-6)
                } else {
                    (log_hi - lf) / (log_hi - log_val).max(1e-6)
                };
                // Raised-cosine arch: 0 at both resonance peaks, 1.0 at valley_hz!
                let arch = 0.5 * (1.0 - (PI * u.clamp(0.0, 1.0)).cos());
                inter_resonance_lift_db[i] = eff_bump * arch;
            }
        }
    }

    let mut total_penalty_db = Vec::with_capacity(n);
    let mut target_db = Vec::with_capacity(n);
    let mut max_boost_cap_db = Vec::with_capacity(n);

    let max_cap = penalty_cfg.max_total_annoyance_penalty_db.abs();
    let block_thresh = penalty_cfg.block_boost_above_score;

    // Smooth decay and harmonic boost-block scores over >= 1/3 oct FWHM and restrict decay-based
    // boost blocking to < 1 kHz so isolated HF decay anomalies never create comb dropouts (FIR-17).
    let score_smooth_oct = BOOST_BLOCK_SCORE_SMOOTH_OCT.max(2.0 * sm_oct);
    let decay_block_score: Vec<f64> = if let Some(d) = decay {
        let gated_raw: Vec<f64> = freqs_hz
            .iter()
            .zip(d.anomaly_score_01.iter())
            .map(|(&f, &s)| {
                if f < DECAY_BOOST_BLOCK_ZERO_HZ {
                    s.clamp(0.0, 1.0)
                } else {
                    0.0
                }
            })
            .collect();
        let mut sm = smooth_db_hann(freqs_hz, &gated_raw, score_smooth_oct);
        for (i, &f) in freqs_hz.iter().enumerate() {
            sm[i] *= decay_boost_block_freq_weight(f);
        }
        sm
    } else {
        vec![0.0_f64; n]
    };
    let harm_block_score: Vec<f64> = if let Some(h) = harmonics {
        let clamped: Vec<f64> = h
            .annoyance_score_01
            .iter()
            .map(|&s| s.clamp(0.0, 1.0))
            .collect();
        smooth_db_hann(freqs_hz, &clamped, score_smooth_oct)
    } else {
        vec![0.0_f64; n]
    };

    for i in 0..n {
        let sum_pen = (bass_resonance_penalty_db[i] + decay_penalty_db[i] + harmonic_penalty_db[i])
            .clamp(-max_cap, 0.0);
        total_penalty_db.push(sum_pen);
        target_db.push(base_curve_db[i] + sum_pen + inter_resonance_lift_db[i]);

        // Positive boost cap:
        // - 0 dB at and below speaker LF protection corner, ramping smoothly with a raised cosine
        //   to full boost at +0.5 oct above the corner (FIR-3 / §5.7).
        // - Smooth C1 raised-cosine suppression from smoothed resonance / (< 1 kHz) decay /
        //   harmonic scores reaching `0 dB` at `block_boost_above_score` (FIR-17).
        let lf_factor = if target_cfg.respect_lf_rolloff {
            let oct_above = (freqs_hz[i] / bass.lf_rolloff_hz.max(1.0)).log2();
            if oct_above <= 0.0 {
                0.0
            } else if oct_above >= 0.5 {
                1.0
            } else {
                0.5 * (1.0 - (PI * oct_above / 0.5).cos())
            }
        } else {
            1.0
        };

        let bass_factor = smooth_boost_block_factor(bass_severity_per_bin[i], block_thresh);
        let decay_factor = smooth_boost_block_factor(decay_block_score[i], block_thresh);
        let harm_factor = smooth_boost_block_factor(harm_block_score[i], block_thresh);
        let annoyance_factor = bass_factor * decay_factor * harm_factor;

        max_boost_cap_db.push((default_max_boost_db * lf_factor * annoyance_factor).max(0.0));
    }

    Ok(AdaptiveTarget {
        freqs_hz: freqs_hz.to_vec(),
        base_curve_db,
        bass_resonance_penalty_db,
        decay_penalty_db,
        harmonic_penalty_db,
        total_penalty_db,
        inter_resonance_lift_db,
        omni_bass_compensation_db: vec![0.0_f64; n],
        target_db,
        max_boost_cap_db,
        midband_ref_db: bass.midband_ref_db,
        lf_rolloff_hz: bass.lf_rolloff_hz,
        lf_f0_hz: bass.lf_f0_hz,
        lf_q: bass.lf_q,
        lf_corner_source: bass.lf_corner_source,
    })
}

/// Adapt Left and Right target curves independently strictly below `target_cfg.omni_bass_max_hz`
/// (default `100 Hz`) where speaker radiation is strictly omnidirectional and non-localizable:
///
/// 1. **Per-channel capability target (`f < omni_bass_max_hz`):** Removes premature Butterworth
///    rolloff cuts above each speaker's actual playable envelope so a speaker that can cleanly
///    play e.g. `40 Hz` at the same level as `100 Hz` keeps its full bass target, while a
///    smaller/weaker opposite speaker smoothly follows its own natural LF rolloff without
///    requesting impossible boost.
/// 2. **Omnidirectional power-sum compensation (`f < omni_bass_max_hz`):** When one speaker rolls
///    off earlier and leaves a sub-`100 Hz` shortfall, smoothly grants the more capable opposite
///    speaker up to `omni_bass_compensation_max_db` (default `+3.0 dB`, exact incoherent power-sum
///    conservation `10*log10(2 - 10^(-shortfall/10))`), strictly bounded by its own safe C3 boost
///    cap, LF floor, and resonance/decay/harmonic annoyance guards.
/// 3. **Strict stereo invariance (`f >= omni_bass_max_hz`):** Leaves both targets bit-for-bit
///    identical above `omni_bass_max_hz` so stereo imaging and C6/T6 L/R matching are preserved.
#[allow(clippy::too_many_arguments)]
pub fn apply_asymmetric_sub100_targets(
    freqs_hz: &[f64],
    left_meas_smooth_db: &[f64],
    right_meas_smooth_db: &[f64],
    left_target: &mut AdaptiveTarget,
    right_target: &mut AdaptiveTarget,
    common_midband_ref_db: f64,
    headroom_shift_db: f64,
    target_cfg: &AdaptiveTargetConfig,
    max_boost_db: f64,
) -> Result<(), String> {
    if !target_cfg.asymmetric_sub100_target {
        return Ok(());
    }
    let n = freqs_hz.len();
    if n < 2
        || left_meas_smooth_db.len() != n
        || right_meas_smooth_db.len() != n
        || left_target.target_db.len() != n
        || right_target.target_db.len() != n
    {
        return Err("apply_asymmetric_sub100_targets input array length mismatch".to_string());
    }

    // Full-range nominal base curve (no premature LF Butterworth rolloff), aligned to the
    // exact same midband anchor + PreferCuts headroom shift as `left_target` / `right_target`.
    let mut no_rolloff_cfg = target_cfg.clone();
    no_rolloff_cfg.respect_lf_rolloff = false;
    let mut full_base = if let Some(ref path_str) = target_cfg.custom_curve_path {
        load_rew_target_curve(Path::new(path_str), freqs_hz, common_midband_ref_db)?
    } else {
        base_psychoacoustic_curve(freqs_hz, common_midband_ref_db, 10.0, &no_rolloff_cfg)
    };
    for v in &mut full_base {
        *v += headroom_shift_db;
    }

    // Smooth omnidirectional band weight: 1.0 below 0.85 * f_omni, raised-cosine to 0.0 at f_omni,
    // exact 0.0 for all f >= f_omni (default 100 Hz).
    let f_hi = target_cfg.omni_bass_max_hz.max(40.0);
    let f_lo = (f_hi * 0.85).max(10.0);
    let log_span = (f_hi / f_lo).log2().max(1e-6);
    let w_omni: Vec<f64> = freqs_hz
        .iter()
        .map(|&f| {
            if f <= f_lo {
                1.0
            } else if f >= f_hi {
                0.0
            } else {
                let u = ((f / f_lo).log2() / log_span).clamp(0.0, 1.0);
                0.5 * (1.0 + (PI * u).cos())
            }
        })
        .collect();

    let build_cap_profile =
        |meas_sm: &[f64], tgt: &AdaptiveTarget| -> (Vec<f64>, Vec<f64>, Vec<f64>) {
            let mut full_tgt = Vec::with_capacity(n);
            let mut achievable = Vec::with_capacity(n);
            let mut raw_cap = Vec::with_capacity(n);
            for i in 0..n {
                let ft = full_base[i] + tgt.total_penalty_db[i] + tgt.inter_resonance_lift_db[i];
                let safe_boost = tgt.max_boost_cap_db[i].min(max_boost_db).max(0.0);
                let ach = meas_sm[i] + safe_boost;
                full_tgt.push(ft);
                achievable.push(ach);
                raw_cap.push(ft.min(ach));
            }
            // Smooth capability envelope at 1/6-oct so transitions stay gentle, then re-enforce
            // `<= full_tgt` everywhere and `<= achievable` below LF rolloff (strict C3 safety!).
            let mut cap_sm = smooth_db_hann(freqs_hz, &raw_cap, 1.0 / 6.0);
            for i in 0..n {
                let ceil = if freqs_hz[i] <= tgt.lf_rolloff_hz * 1.05 {
                    full_tgt[i].min(achievable[i])
                } else {
                    full_tgt[i]
                };
                cap_sm[i] = cap_sm[i].min(ceil);
            }
            (full_tgt, achievable, cap_sm)
        };

    let (full_l, ach_l, cap_l) = build_cap_profile(left_meas_smooth_db, left_target);
    let (full_r, ach_r, cap_r) = build_cap_profile(right_meas_smooth_db, right_target);

    // Blend per-channel capability targets strictly below `omni_bass_max_hz`.
    // Above `omni_bass_max_hz` (stereo imaging band), channels whose LF rolloff lies below
    // `omni_bass_max_hz` share the exact same `full_base` (eliminating any premature 2nd-order
    // Butterworth tail bleeding into 100–200 Hz and mismatching L/R stereo targets!).
    let l_use_full_above = left_target.lf_rolloff_hz < f_hi;
    let r_use_full_above = right_target.lf_rolloff_hz < f_hi;
    let mut blended_l = vec![0.0_f64; n];
    let mut blended_r = vec![0.0_f64; n];
    for i in 0..n {
        let w = w_omni[i];
        let hi_l = if l_use_full_above {
            full_l[i]
        } else {
            left_target.target_db[i]
        };
        let hi_r = if r_use_full_above {
            full_r[i]
        } else {
            right_target.target_db[i]
        };
        blended_l[i] = hi_l * (1.0 - w) + cap_l[i] * w;
        blended_r[i] = hi_r * (1.0 - w) + cap_r[i] * w;
    }

    // Cross-channel omnidirectional bass-sum compensation: when one speaker rolls off below
    // `omni_bass_max_hz`, the opposite capable speaker smoothly carries the missing acoustic power
    // (`10 * log10(2 - 10^(-shortfall/10))`, <= `omni_bass_compensation_max_db`) within its safe cap.
    let max_comp = target_cfg.omni_bass_compensation_max_db.max(0.0);
    let mut raw_comp_l = vec![0.0_f64; n];
    let mut raw_comp_r = vec![0.0_f64; n];
    if max_comp > 1e-6 {
        let calc_comp =
            |opp_shortfall: f64, own_shortfall: f64, own_pen: f64, own_cap: f64, w: f64| -> f64 {
                if w <= 0.0 || opp_shortfall <= 0.25 || own_shortfall > 0.25 || own_cap <= 0.25 {
                    return 0.0;
                }
                // Never lift a penalized room resonance / slow-decay / harmonic peak.
                let clean_factor = (1.0 + own_pen / 1.5).clamp(0.0, 1.0);
                if clean_factor <= 0.0 {
                    return 0.0;
                }
                let opp_power = 10.0_f64.powf(-opp_shortfall / 10.0);
                let ideal_lift = 10.0 * (2.0 - opp_power).max(1.0).log10();
                (ideal_lift * w * clean_factor).min(max_comp)
            };
        for i in 0..n {
            let sf_l = (full_l[i] - cap_l[i]).max(0.0);
            let sf_r = (full_r[i] - cap_r[i]).max(0.0);
            let cap_lim_l = left_target.max_boost_cap_db[i].min(max_boost_db);
            let cap_lim_r = right_target.max_boost_cap_db[i].min(max_boost_db);
            raw_comp_l[i] = calc_comp(
                sf_r,
                sf_l,
                left_target.total_penalty_db[i],
                cap_lim_l,
                w_omni[i],
            );
            raw_comp_r[i] = calc_comp(
                sf_l,
                sf_r,
                right_target.total_penalty_db[i],
                cap_lim_r,
                w_omni[i],
            );
        }
    }

    let sm_comp_l = smooth_db_hann(freqs_hz, &raw_comp_l, 1.0 / 6.0);
    let sm_comp_r = smooth_db_hann(freqs_hz, &raw_comp_r, 1.0 / 6.0);

    for i in 0..n {
        if w_omni[i] <= 0.0 {
            left_target.omni_bass_compensation_db[i] = 0.0;
            right_target.omni_bass_compensation_db[i] = 0.0;
            left_target.base_curve_db[i] = blended_l[i]
                - left_target.total_penalty_db[i]
                - left_target.inter_resonance_lift_db[i];
            right_target.base_curve_db[i] = blended_r[i]
                - right_target.total_penalty_db[i]
                - right_target.inter_resonance_lift_db[i];
            left_target.target_db[i] = blended_l[i];
            right_target.target_db[i] = blended_r[i];
            continue;
        }
        // Realized compensation strictly respects `<= achievable` so C3/LF/annoyance caps hold.
        let final_l = (blended_l[i] + sm_comp_l[i] * w_omni[i]).min(ach_l[i].max(blended_l[i]));
        let final_r = (blended_r[i] + sm_comp_r[i] * w_omni[i]).min(ach_r[i].max(blended_r[i]));
        let realized_comp_l = (final_l - blended_l[i]).max(0.0);
        let realized_comp_r = (final_r - blended_r[i]).max(0.0);

        left_target.omni_bass_compensation_db[i] = realized_comp_l;
        right_target.omni_bass_compensation_db[i] = realized_comp_r;
        left_target.base_curve_db[i] =
            blended_l[i] - left_target.total_penalty_db[i] - left_target.inter_resonance_lift_db[i];
        right_target.base_curve_db[i] = blended_r[i]
            - right_target.total_penalty_db[i]
            - right_target.inter_resonance_lift_db[i];
        left_target.target_db[i] = final_l;
        right_target.target_db[i] = final_r;
    }

    Ok(())
}
