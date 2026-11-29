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
//! Also emits a per-frequency `max_boost_cap_db` mask that forbids positive boost (`0.0 dB`)
//! at flagged resonance/ringing/high-distortion frequencies and below the speaker's `-6 dB`
//! low-frequency rolloff (C3).

pub mod curves;

use std::f64::consts::PI;
use std::path::Path;

use crate::analysis::decay::DecayAnalysis;
use crate::analysis::harmonics::HarmonicAnalysis;
use crate::analysis::resonance::BassAnalysis;
use crate::analysis::smoothing::smooth_db_hann;
use crate::config::{AdaptiveTargetConfig, PenaltyConfig};
use crate::target::curves::{base_psychoacoustic_curve, load_rew_target_curve};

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
    /// Final target magnitude curve (`base_curve_db + total_penalty_db + inter_resonance_lift_db`, dB SPL).
    pub target_db: Vec<f64>,
    /// Per-bin positive boost ceiling (`0.0..=default_max_boost_db`, dB).
    pub max_boost_cap_db: Vec<f64>,
    pub midband_ref_db: f64,
    pub lf_rolloff_hz: f64,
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
        base_psychoacoustic_curve(freqs_hz, bass.midband_ref_db, bass.lf_rolloff_hz, target_cfg)
    };

    // 2. Bass resonance anti-boom penalty (smooth log-Gaussian bells around detected resonances).
    let mut raw_bass_pen = vec![0.0_f64; n];
    let mut bass_severity_per_bin = vec![0.0_f64; n];
    for res in &bass.resonances {
        let sigma_oct = (res.bandwidth_oct * 0.65).clamp(0.08, 0.35);
        let depth = penalty_cfg.max_bass_resonance_penalty_db * res.severity_01;
        for (i, &f) in freqs_hz.iter().enumerate() {
            let oct = (f / res.freq_hz).log2();
            let bell = (-0.5 * (oct / sigma_oct).powi(2)).exp();
            raw_bass_pen[i] = raw_bass_pen[i].min(-depth * bell);
            bass_severity_per_bin[i] = bass_severity_per_bin[i].max(res.severity_01 * bell);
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

    for i in 0..n {
        let sum_pen =
            (bass_resonance_penalty_db[i] + decay_penalty_db[i] + harmonic_penalty_db[i])
                .clamp(-max_cap, 0.0);
        total_penalty_db.push(sum_pen);
        target_db.push(base_curve_db[i] + sum_pen + inter_resonance_lift_db[i]);

        // Positive boost cap:
        // - 0 dB at and below natural LF -6 dB rolloff (with a tiny 0.06-oct zero shoulder and
        //   smooth 0.30-oct raised-cosine ramp to full boost by +0.36 oct, preventing finite-FIR
        //   Gibbs leakage across the C3 LF rolloff floor even for +8 dB open-baffle dipole EQ).
        // - 0 dB wherever resonance / decay / harmonic annoyance exceeds `block_boost_above_score`.
        let lf_factor = if target_cfg.respect_lf_rolloff {
            let oct_above = (freqs_hz[i] / bass.lf_rolloff_hz.max(1.0)).log2();
            if oct_above <= 0.06 {
                0.0
            } else if oct_above >= 0.36 {
                1.0
            } else {
                0.5 * (1.0 - (PI * (oct_above - 0.06) / 0.30).cos())
            }
        } else {
            1.0
        };

        let d_score = decay.map(|d| d.anomaly_score_01[i]).unwrap_or(0.0);
        let h_score = harmonics.map(|h| h.annoyance_score_01[i]).unwrap_or(0.0);
        let peak_annoyance = bass_severity_per_bin[i].max(d_score).max(h_score);
        let annoyance_factor = if peak_annoyance >= block_thresh {
            0.0
        } else if block_thresh > 1e-6 {
            1.0 - (peak_annoyance / block_thresh)
        } else {
            1.0
        };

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
        target_db,
        max_boost_cap_db,
        midband_ref_db: bass.midband_ref_db,
        lf_rolloff_hz: bass.lf_rolloff_hz,
    })
}
