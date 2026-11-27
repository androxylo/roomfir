// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! REW / UMIK-1 / iMM-6 microphone calibration `.txt` parser and double-calibration guard.

use std::fs;
use std::path::Path;

use crate::io::{FrequencyResponse, Measurement};

/// Parsed microphone calibration curve (frequency in Hz, mic response error in dB, optional phase).
#[derive(Debug, Clone, PartialEq)]
pub struct MicCalibration {
    pub source_name: String,
    pub sensitivity_db: Option<f64>,
    pub freqs_hz: Vec<f64>,
    pub gain_db: Vec<f64>,
    pub phase_deg: Option<Vec<f64>>,
}

impl MicCalibration {
    /// Load and parse a REW-compatible mic calibration file from disk.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("failed to read mic cal file '{}': {e}", path.display()))?;
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        Self::parse(&text, name)
    }

    /// Parse UMIK-1 (`Sens Factor =...`), iMM-6 (`*1000Hz -39.0`), or generic 2/3-column REW `.txt`.
    pub fn parse(text: &str, source_name: impl Into<String>) -> Result<Self, String> {
        let source_name = source_name.into();
        let mut sensitivity_db = None;
        let mut rows: Vec<(f64, f64, Option<f64>)> = Vec::new();

        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            // Extract optional UMIK-1 / iMM-6 sensitivity headers.
            if let Some(rest) = line.strip_prefix('*') {
                if let Some(val) = extract_trailing_number(rest) {
                    sensitivity_db = Some(val);
                }
                continue;
            }
            if line.starts_with('"') || line.starts_with('#') || line.starts_with(';') {
                if line.to_ascii_lowercase().contains("sens factor")
                    && let Some(eq_pos) = line.find('=')
                    && let Some(val) = extract_leading_number(&line[eq_pos + 1..])
                {
                    sensitivity_db = Some(val);
                }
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
            let Ok(gain) = tokens[1].parse::<f64>() else {
                continue;
            };
            if !freq.is_finite() || freq <= 0.0 || !gain.is_finite() {
                continue;
            }
            let phase = tokens
                .get(2)
                .and_then(|t| t.parse::<f64>().ok())
                .filter(|p| p.is_finite());
            rows.push((freq, gain, phase));
        }

        if rows.len() < 2 {
            return Err(format!(
                "mic calibration '{source_name}' contains fewer than 2 valid frequency points"
            ));
        }

        rows.sort_by(|a, b| a.0.total_cmp(&b.0));
        let has_phase = rows.iter().all(|r| r.2.is_some());
        let mut freqs_hz = Vec::with_capacity(rows.len());
        let mut gain_db = Vec::with_capacity(rows.len());
        let mut phase_vec = if has_phase {
            Some(Vec::with_capacity(rows.len()))
        } else {
            None
        };

        for (f, g, p) in rows {
            freqs_hz.push(f);
            gain_db.push(g);
            if let (Some(pv), Some(ph)) = (phase_vec.as_mut(), p) {
                pv.push(ph);
            }
        }

        Ok(Self {
            source_name,
            sensitivity_db,
            freqs_hz,
            gain_db,
            phase_deg: phase_vec,
        })
    }

    /// Interpolate microphone response error (in dB) at `freq_hz` in log-frequency space,
    /// clamping safely outside the calibrated range.
    pub fn gain_db_at(&self, freq_hz: f64) -> f64 {
        if self.freqs_hz.is_empty() || !freq_hz.is_finite() || freq_hz <= 0.0 {
            return 0.0;
        }
        if freq_hz <= self.freqs_hz[0] {
            return self.gain_db[0];
        }
        let last = self.freqs_hz.len() - 1;
        if freq_hz >= self.freqs_hz[last] {
            return self.gain_db[last];
        }
        let idx = self
            .freqs_hz
            .partition_point(|&f| f < freq_hz)
            .clamp(1, last);
        let f0 = self.freqs_hz[idx - 1];
        let f1 = self.freqs_hz[idx];
        let g0 = self.gain_db[idx - 1];
        let g1 = self.gain_db[idx];
        let denom = (f1 / f0).ln();
        if denom.abs() < 1e-12 {
            return g0;
        }
        let t = ((freq_hz / f0).ln() / denom).clamp(0.0, 1.0);
        g0 + t * (g1 - g0)
    }

    /// Apply this microphone calibration curve to a measured frequency response.
    ///
    /// REW calibration files express microphone deviation relative to 1 kHz (e.g. `-1.8 dB` at
    /// 20 Hz means the mic reads 1.8 dB low), so the true acoustic SPL is `measured - cal_gain_db`.
    pub fn apply_to_fr(&self, fr: &mut FrequencyResponse) {
        for (f, spl) in fr.freqs_hz.iter().zip(fr.spl_db.iter_mut()) {
            *spl -= self.gain_db_at(*f);
        }
    }
}

/// Guard preventing double-application of microphone calibration.
///
/// Returns `Ok(false)` when the measurement already has embedded calibration (`uses_embedded_cal`)
/// and `force` is `false`. Returns `Ok(true)` when external calibration should be applied.
pub fn should_apply_external_cal(meas: &Measurement, force: bool) -> bool {
    force || !meas.uses_embedded_cal
}

fn extract_trailing_number(s: &str) -> Option<f64> {
    s.split_whitespace()
        .rev()
        .find_map(|tok| tok.trim_end_matches("dB").parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

fn extract_leading_number(s: &str) -> Option<f64> {
    let trimmed = s.trim();
    let end = trimmed
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E')))
        .unwrap_or(trimmed.len());
    trimmed[..end].parse::<f64>().ok().filter(|v| v.is_finite())
}
