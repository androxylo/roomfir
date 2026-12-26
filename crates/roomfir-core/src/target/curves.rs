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
    // Exact 2nd-order Butterworth -6.02 dB corner: 1 + (f_c / f_-6)^4 = 4 => f_c = f_-6 * 3^(1/4) (D3).
    let lf_corner = (lf_rolloff_hz * 3.0_f64.powf(0.25)).max(10.0);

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

fn looks_like_decimal_comma(tok: &str) -> bool {
    if tok.contains('.') {
        return false;
    }
    let Some((left, right)) = tok.split_once(',') else {
        return false;
    };
    if right.contains(',') || left.is_empty() || right.is_empty() {
        return false;
    }
    if !left.as_bytes().last().is_some_and(u8::is_ascii_digit)
        || !right.as_bytes().first().is_some_and(u8::is_ascii_digit)
    {
        return false;
    }
    tok.replace(',', ".").parse::<f64>().is_ok()
}

fn strip_target_inline_comment(line: &str) -> &str {
    let without_hash = line.split('#').next().unwrap_or("").trim();
    if let Some((before, _)) = without_hash.split_once(';')
        && before.split_whitespace().count() >= 2
    {
        return before.trim();
    }
    without_hash
}

/// Parse a REW house-curve `.txt` file (`freq_hz offset_db`, ignoring `*`/`#`/`;` comments).
///
/// Lenient for hand-edited house curves (N5): supports European decimal-comma files (`20,0 6,5`),
/// skips non-positive frequency rows (`freq <= 0`), and ignores trailing annotation columns/inline
/// comments after column 2 while still rejecting malformed numeric values in columns 1–2.
pub fn parse_fr_target_txt(text: &str) -> Result<(Vec<f64>, Vec<f64>), String> {
    let mut decimal_comma_votes = 0usize;
    let mut csv_comma_votes = 0usize;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with('*')
            || line.starts_with('#')
            || line.starts_with(';')
            || line.starts_with('"')
        {
            continue;
        }
        let data = strip_target_inline_comment(line);
        let ws_parts: Vec<&str> = data.split_whitespace().collect();
        if ws_parts
            .iter()
            .any(|p| p.ends_with(',') || p.starts_with(','))
        {
            csv_comma_votes += 1;
        } else if (ws_parts.len() >= 2 && ws_parts.iter().any(|p| looks_like_decimal_comma(p)))
            || (data.contains(';') && data.split(';').any(|p| looks_like_decimal_comma(p.trim())))
        {
            decimal_comma_votes += 1;
        } else if ws_parts.len() == 1 && data.contains(',') {
            csv_comma_votes += 1;
        }
    }
    let use_decimal_comma = decimal_comma_votes > csv_comma_votes;

    let mut rows: Vec<(f64, f64)> = Vec::new();
    for (line_idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with('*')
            || line.starts_with('#')
            || line.starts_with(';')
            || line.starts_with('"')
        {
            continue;
        }
        let trimmed_comment = strip_target_inline_comment(line);

        let tokens: Vec<String> = if use_decimal_comma {
            trimmed_comment
                .split(|c: char| c.is_whitespace() || c == ';')
                .filter(|s| !s.is_empty())
                .map(|s| s.replace(',', "."))
                .collect()
        } else {
            trimmed_comment
                .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        };
        if tokens.len() < 2 {
            continue;
        }
        let starts_numeric = tokens[0]
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-'));
        let freq = match tokens[0].parse::<f64>() {
            Ok(v) if v.is_finite() && v > 0.0 => v,
            Ok(v) if v.is_finite() && v <= 0.0 => continue,
            _ if !starts_numeric => continue,
            _ => {
                return Err(format!(
                    "invalid frequency '{}' on line {} of 'REW target curve'",
                    tokens[0],
                    line_idx + 1
                ));
            }
        };
        let offset_db = match tokens[1].parse::<f64>() {
            Ok(v) if v.is_finite() => v,
            _ => {
                return Err(format!(
                    "invalid second column '{}' on line {} of 'REW target curve'",
                    tokens[1],
                    line_idx + 1
                ));
            }
        };
        rows.push((freq, offset_db));
    }
    if rows.len() < 2 {
        return Err(
            "numeric curve 'REW target curve' contains fewer than 2 valid data rows".to_string(),
        );
    }
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    let freqs = rows.iter().map(|r| r.0).collect();
    let offsets = rows.iter().map(|r| r.1).collect();
    Ok((freqs, offsets))
}

/// Load a two-column FR target `.txt` file and evaluate it relative to `midband_ref_db` on `freqs_hz`.
pub fn load_fr_target_curve(
    path: &Path,
    freqs_hz: &[f64],
    midband_ref_db: f64,
) -> Result<Vec<f64>, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("failed to read target curve '{}': {e}", path.display()))?;
    let (src_f, src_db) = parse_fr_target_txt(&text)?;
    let interp = interp_log_freq(&src_f, &src_db, freqs_hz);
    Ok(interp.into_iter().map(|v| midband_ref_db + v).collect())
}

/// Legacy alias for [`parse_fr_target_txt`].
#[deprecated(since = "0.4.0", note = "renamed to parse_fr_target_txt")]
pub fn parse_rew_target_txt(text: &str) -> Result<(Vec<f64>, Vec<f64>), String> {
    parse_fr_target_txt(text)
}

/// Legacy alias for [`load_fr_target_curve`].
#[deprecated(since = "0.4.0", note = "renamed to load_fr_target_curve")]
pub fn load_rew_target_curve(
    path: &Path,
    freqs_hz: &[f64],
    midband_ref_db: f64,
) -> Result<Vec<f64>, String> {
    load_fr_target_curve(path, freqs_hz, midband_ref_db)
}
