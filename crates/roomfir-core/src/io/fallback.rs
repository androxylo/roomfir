// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Fallback measurement readers: mono REW IR `.wav` (reusing `ap-dsp`) and REW FR `.txt`.

use std::fs;
use std::path::Path;

use ap_dsp::convolution::load_mono_wav;

use crate::io::{Channel, FrequencyResponse, Measurement, classify_channel};

/// Load a mono REW-exported impulse-response WAV file using [`ap_dsp::convolution::load_mono_wav`].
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
    let ir_peak_index = mono
        .samples
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
        .map(|(i, _)| i);

    Ok(Measurement {
        label,
        channel,
        sample_rate_hz: mono.sample_rate_hz,
        ir: Some(mono.samples),
        ir_peak_index,
        ir_start_time_s: 0.0,
        used_timing_ref,
        timing_offset_s: 0.0,
        uses_embedded_cal: false,
        spl_offset_db: 0.0,
        output_name: None,
        mic_name: None,
        fr: None,
        distortion: None,
    })
}

/// Load a REW-exported frequency response `.txt` file (`freq_hz spl_db [phase_deg]`).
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

    Ok(Measurement {
        label,
        channel,
        sample_rate_hz: 48_000,
        ir: None,
        ir_peak_index: None,
        ir_start_time_s: 0.0,
        used_timing_ref: false,
        timing_offset_s: 0.0,
        uses_embedded_cal: false,
        spl_offset_db: 0.0,
        output_name: None,
        mic_name: None,
        fr: Some(fr),
        distortion: None,
    })
}

/// Parse REW-exported frequency response text (`freq_hz spl_db [phase_deg]`).
pub fn parse_fr_txt(text: &str, source_name: &str) -> Result<FrequencyResponse, String> {
    let mut freqs_hz = Vec::new();
    let mut spl_db = Vec::new();
    let mut phases: Vec<Option<f64>> = Vec::new();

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
        let Ok(spl) = tokens[1].parse::<f64>() else {
            continue;
        };
        if !freq.is_finite() || freq <= 0.0 || !spl.is_finite() {
            continue;
        }
        let ph = tokens
            .get(2)
            .and_then(|t| t.parse::<f64>().ok())
            .filter(|v| v.is_finite());
        freqs_hz.push(freq);
        spl_db.push(spl);
        phases.push(ph);
    }

    if freqs_hz.len() < 2 {
        return Err(format!(
            "FR text '{source_name}' contains fewer than 2 valid data rows"
        ));
    }

    let phase_deg = if phases.iter().all(Option::is_some) {
        Some(phases.into_iter().flatten().collect())
    } else {
        None
    };

    Ok(FrequencyResponse {
        freqs_hz,
        spl_db,
        phase_deg,
    })
}
