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
    /// Final target magnitude curve (`base_curve_db + total_penalty_db`, dB SPL).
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
    let bass_resonance_penalty_db = smooth_db_curve(freqs_hz, &raw_bass_pen, sm_oct);
    let decay_penalty_db = smooth_db_curve(freqs_hz, &raw_decay_pen, sm_oct);
    let harmonic_penalty_db = smooth_db_curve(freqs_hz, &raw_harm_pen, sm_oct);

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
        target_db.push(base_curve_db[i] + sum_pen);

        // Positive boost cap:
        // - 0 dB at and below natural LF -6 dB rolloff (smooth 1/4-octave ramp above rolloff, C3).
        // - 0 dB wherever resonance / decay / harmonic annoyance exceeds `block_boost_above_score`.
        let lf_factor = if target_cfg.respect_lf_rolloff {
            let oct_above = (freqs_hz[i] / bass.lf_rolloff_hz.max(1.0)).log2();
            if oct_above <= 0.0 {
                0.0
            } else if oct_above >= 0.25 {
                1.0
            } else {
                0.5 * (1.0 - (PI * oct_above / 0.25).cos())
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
        target_db,
        max_boost_cap_db,
        midband_ref_db: bass.midband_ref_db,
        lf_rolloff_hz: bass.lf_rolloff_hz,
    })
}

/// Smooth a dB penalty curve directly in log-frequency space with a Hann kernel of width `oct_width`.
fn smooth_db_curve(freqs_hz: &[f64], vals_db: &[f64], oct_width: f64) -> Vec<f64> {
    if oct_width <= 1e-6 || freqs_hz.len() < 3 {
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
