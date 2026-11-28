// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! REW / UMIK-1 / iMM-6 microphone calibration `.txt` parser and double-calibration guard.

use std::fs;
use std::path::Path;

use crate::io::{CalibrationState, FrequencyResponse, Measurement, parse_numeric_columns};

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

        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let lower = line.to_ascii_lowercase();
            // Match explicit sensitivity headers only (never mistake serial numbers for sensitivity, L5).
            if let Some(pos) = lower.find("sens factor") {
                if let Some(eq_pos) = line[pos..].find('=')
                    && let Some(val) = extract_leading_number(&line[pos + eq_pos + 1..])
                {
                    sensitivity_db = Some(val);
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix('*') {
                let trimmed = rest.trim();
                let tlow = trimmed.to_ascii_lowercase();
                if tlow.starts_with("1000hz") || tlow.starts_with("sensitivity") {
                    if let Some(val) = trimmed
                        .split_whitespace()
                        .nth(1)
                        .and_then(extract_leading_number)
                    {
                        sensitivity_db = Some(val);
                    }
                }
            }
        }

        let mut rows = parse_numeric_columns(text, &source_name)?;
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
        interp_sorted_log(&self.freqs_hz, &self.gain_db, freq_hz)
    }

    /// Interpolate optional microphone phase error (in degrees) at `freq_hz`.
    pub fn phase_deg_at(&self, freq_hz: f64) -> Option<f64> {
        self.phase_deg
            .as_ref()
            .map(|ph| interp_sorted_log(&self.freqs_hz, ph, freq_hz))
    }

    /// Internal helper called only via [`Measurement::apply_calibration`] so calibration state
    /// tracking and double-calibration guards are always enforced (M3).
    pub(crate) fn apply_to_fr_raw(&self, fr: &mut FrequencyResponse) {
        for (f, spl) in fr.freqs_hz.iter().zip(fr.spl_db.iter_mut()) {
            *spl -= self.gain_db_at(*f);
        }
        if let (Some(cal_ph), Some(fr_ph)) = (&self.phase_deg, fr.phase_deg.as_mut()) {
            for (f, ph) in fr.freqs_hz.iter().zip(fr_ph.iter_mut()) {
                *ph -= interp_sorted_log(&self.freqs_hz, cal_ph, *f);
            }
        }
    }
}

/// Guard preventing double-application of microphone calibration (M3).
///
/// Returns `true` only when the measurement is known to be uncalibrated, or when `force == true`
/// and external calibration has not already been applied by `roomfir`.
pub fn should_apply_external_cal(meas: &Measurement, force: bool) -> bool {
    match meas.cal_state {
        CalibrationState::ExternalApplied => false,
        CalibrationState::Uncalibrated => true,
        CalibrationState::Embedded | CalibrationState::Unknown => force,
    }
}

fn interp_sorted_log(freqs: &[f64], vals: &[f64], freq_hz: f64) -> f64 {
    if freqs.is_empty() || !freq_hz.is_finite() || freq_hz <= 0.0 {
        return 0.0;
    }
    if freq_hz <= freqs[0] {
        return vals[0];
    }
    let last = freqs.len() - 1;
    if freq_hz >= freqs[last] {
        return vals[last];
    }
    let idx = freqs.partition_point(|&f| f < freq_hz).clamp(1, last);
    let f0 = freqs[idx - 1];
    let f1 = freqs[idx];
    let denom = (f1 / f0).ln();
    if denom.abs() < 1e-12 {
        return vals[idx - 1];
    }
    let t = ((freq_hz / f0).ln() / denom).clamp(0.0, 1.0);
    vals[idx - 1] + t * (vals[idx] - vals[idx - 1])
}

fn extract_leading_number(s: &str) -> Option<f64> {
    let trimmed = s.trim();
    let end = trimmed
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E')))
        .unwrap_or(trimmed.len());
    trimmed[..end].parse::<f64>().ok().filter(|v| v.is_finite())
}
