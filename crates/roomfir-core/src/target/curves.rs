// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Parametric psychoacoustic target curve generator and REW house-curve `.txt` loader.

use std::f64::consts::PI;
use std::fs;
use std::path::Path;

use crate::analysis::interp_log_freq;
use crate::config::AdaptiveTargetConfig;

/// Generate the base psychoacoustic target curve (in dB SPL) anchored at `midband_ref_db`:
/// - Flat mids and treble (with optional user `treble_tilt_db_per_oct` above `treble_tilt_start_hz`).
/// - Smooth `+bass_bump_db` (+3.0 dB default) raised-cosine low shelf below `bass_shelf_hz`.
/// - Smooth natural low-frequency rolloff below `lf_rolloff_hz` when `respect_lf_rolloff` is true
///   so the filter never attempts impossible sub-bass boost below speaker capability (C3).
pub fn base_psychoacoustic_curve(
    freqs_hz: &[f64],
    midband_ref_db: f64,
    lf_rolloff_hz: f64,
    cfg: &AdaptiveTargetConfig,
) -> Vec<f64> {
    let half_w = (0.5 * cfg.bass_shelf_width_oct).max(0.05);
    let log2_shelf = cfg.bass_shelf_hz.max(10.0).log2();
    let log2_tilt_start = cfg.treble_tilt_start_hz.max(100.0).log2();
    // Match natural speaker -6 dB rolloff corner: 2nd-order Butterworth reaches -6 dB at f_c / 1.316.
    // Setting f_c = lf_rolloff_hz * 1.316 yields -6 dB right at lf_rolloff_hz and ~-1.2 dB one
    // half-octave above it, transitioning cleanly out of the bass shelf.
    let lf_corner = (lf_rolloff_hz * 1.19).max(10.0);

    freqs_hz
        .iter()
        .map(|&f| {
            let f_clamped = f.max(1.0);
            let log2_f = f_clamped.log2();

            // 1. Smooth raised-cosine bass shelf: 1.0 below (shelf - half_w), 0.0 above (shelf + half_w).
            let u = ((log2_f - (log2_shelf - half_w)) / (2.0 * half_w)).clamp(0.0, 1.0);
            let shelf_weight = 0.5 * (1.0 + (PI * u).cos());
            let bass_db = cfg.bass_bump_db * shelf_weight;

            // 2. Optional gentle high-frequency tilt (0.0 dB/oct default = flat mids & treble).
            let tilt_db = if cfg.treble_tilt_db_per_oct != 0.0 && log2_f > log2_tilt_start {
                cfg.treble_tilt_db_per_oct * (log2_f - log2_tilt_start)
            } else {
                0.0
            };

            // 3. Natural speaker LF rolloff guard (smooth 2nd-order asymptote below lf_rolloff_hz).
            let rolloff_db = if cfg.respect_lf_rolloff {
                let ratio = lf_corner / f_clamped;
                -10.0 * (1.0 + ratio.powi(4)).log10()
            } else {
                0.0
            };

            midband_ref_db + bass_db + tilt_db + rolloff_db
        })
        .collect()
}

/// Parse a REW house-curve `.txt` file (`freq_hz offset_db`, ignoring `*`/`#`/`;` comments).
pub fn parse_rew_target_txt(text: &str) -> Result<(Vec<f64>, Vec<f64>), String> {
    let mut rows: Vec<(f64, f64)> = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with('*')
            || line.starts_with('#')
            || line.starts_with(';')
        {
            continue;
        }
        let tokens: Vec<&str> = line
            .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
            .filter(|s| !s.is_empty())
            .collect();
        if tokens.len() < 2 {
            continue;
        }
        let Ok(freq) = tokens[0].parse::<f64>() else {
            continue;
        };
        let Ok(offset_db) = tokens[1].parse::<f64>() else {
            continue;
        };
        if freq.is_finite() && freq > 0.0 && offset_db.is_finite() {
            rows.push((freq, offset_db));
        }
    }
    if rows.len() < 2 {
        return Err("REW target curve must contain at least 2 valid frequency points".to_string());
    }
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    let freqs = rows.iter().map(|r| r.0).collect();
    let offsets = rows.iter().map(|r| r.1).collect();
    Ok((freqs, offsets))
}

/// Load a REW-format target `.txt` file and evaluate it relative to `midband_ref_db` on `freqs_hz`.
pub fn load_rew_target_curve(
    path: &Path,
    freqs_hz: &[f64],
    midband_ref_db: f64,
) -> Result<Vec<f64>, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("failed to read target curve '{}': {e}", path.display()))?;
    let (src_f, src_db) = parse_rew_target_txt(&text)?;
    let interp = interp_log_freq(&src_f, &src_db, freqs_hz);
    Ok(interp.into_iter().map(|v| midband_ref_db + v).collect())
}
