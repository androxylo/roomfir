// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Fallback measurement readers: mono REW IR `.wav` (reusing `ap-dsp`) and REW FR `.txt`.

use std::fs;
use std::path::Path;

use ap_dsp::convolution::load_mono_wav;

use crate::analysis::argmax_abs;
use crate::io::{
    CalibrationState, Channel, FrequencyResponse, Measurement, classify_channel,
    parse_numeric_columns,
};

/// Load a mono REW-exported impulse-response WAV file using [`ap_dsp::convolution::load_mono_wav`].
///
/// Calibration state defaults to [`CalibrationState::Unknown`] so external mic calibration is
/// never silently double-applied onto an already-calibrated REW export (M3).
pub fn load_ir_wav(
    path: &Path,
    channel_override: Option<Channel>,
    used_timing_ref: bool,
) -> Result<Measurement, String> {
    let mono = load_mono_wav(path)?;
    let label = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| mono.label.clone());
    let channel = channel_override.or_else(|| classify_channel(&label, None));
    let ir_peak_index = argmax_abs(&mono.samples);

    Ok(Measurement {
        label,
        channel,
        sample_rate_hz: Some(mono.sample_rate_hz),
        ir: Some(mono.samples),
        ir_peak_index,
        ir_start_time_s: 0.0,
        used_timing_ref,
        timing_offset_s: 0.0,
        uses_embedded_cal: false,
        cal_state: CalibrationState::Unknown,
        applied_cal: None,
        spl_offset_db: 0.0,
        output_name: None,
        input_source_name: None,
        active_profile_hash: None,
        mic_angle_deg: None,
        position_label: None,
        position_m: None,
        fr: None,
        distortion: None,
    })
}

/// Load a REW-exported frequency response `.txt` file (`freq_hz spl_db [phase_deg]`).
///
/// Detects REW calibration header comments (`* Calibration: ...`) when present, otherwise defaults
/// to [`CalibrationState::Unknown`] so calibration is never accidentally applied twice (M3).
pub fn load_fr_txt(
    path: &Path,
    channel_override: Option<Channel>,
) -> Result<Measurement, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("failed to read REW FR .txt '{}': {e}", path.display()))?;
    let label = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let fr = parse_fr_txt(&text, &label)?;
    let channel = channel_override.or_else(|| classify_channel(&label, None));
    let cal_state = detect_rew_txt_cal_state(&text);

    Ok(Measurement {
        label,
        channel,
        sample_rate_hz: None,
        ir: None,
        ir_peak_index: None,
        ir_start_time_s: 0.0,
        used_timing_ref: false,
        timing_offset_s: 0.0,
        uses_embedded_cal: cal_state == CalibrationState::Embedded,
        cal_state,
        applied_cal: None,
        spl_offset_db: 0.0,
        output_name: None,
        input_source_name: None,
        active_profile_hash: None,
        mic_angle_deg: None,
        position_label: None,
        position_m: None,
        fr: Some(fr),
        distortion: None,
    })
}

/// Parse REW-exported frequency response text (`freq_hz spl_db [phase_deg]`), handling comma decimals.
pub fn parse_fr_txt(text: &str, source_name: &str) -> Result<FrequencyResponse, String> {
    let rows = parse_numeric_columns(text, source_name)?;
    // Verify strictly increasing frequencies to catch malformed exports.
    for w in rows.windows(2) {
        if w[1].0 <= w[0].0 {
            return Err(format!(
                "FR text '{source_name}' frequencies must be strictly increasing ({} followed by {})",
                w[0].0, w[1].0
            ));
        }
    }

    let has_phase = rows.iter().all(|r| r.2.is_some());
    let freqs_hz = rows.iter().map(|r| r.0).collect();
    let spl_db = rows.iter().map(|r| r.1).collect();
    let phase_deg = if has_phase {
        Some(rows.into_iter().filter_map(|r| r.2).collect())
    } else {
        None
    };

    Ok(FrequencyResponse {
        freqs_hz,
        spl_db,
        phase_deg,
    })
}

fn detect_rew_txt_cal_state(text: &str) -> CalibrationState {
    for raw in text.lines() {
        let line = raw.trim();
        if !line.starts_with('*') {
            continue;
        }
        // Match anchored REW header keys only so notes like "* Vertical: none" don't false-match (IO12).
        let body = line.trim_start_matches('*').trim().to_ascii_lowercase();
        let is_cal_key = body.starts_with("cal:")
            || body.starts_with("calibration:")
            || body.starts_with("mic cal:")
            || body.starts_with("mic calibration:")
            || body.starts_with("cal file:")
            || body.starts_with("calibration file:")
            || body.starts_with("mic cal file:");
        if is_cal_key {
            let val = body.split_once(':').map(|(_, v)| v.trim()).unwrap_or("");
            if val.is_empty() || val == "none" || val.starts_with("no cal") || val.starts_with("none ") {
                return CalibrationState::Uncalibrated;
            }
            return CalibrationState::Embedded;
        }
    }
    CalibrationState::Unknown
}
