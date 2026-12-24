// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Measurement and calibration input parsers (REW `.mdat`, calibration `.txt`, WAV/`.txt` fallback).

pub mod cal;
pub mod fallback;
pub mod java_ser;
pub mod mdat;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::analysis::argmax_abs;
use crate::io::cal::{DualMicCalibration, MicCalibration};
use crate::io::fallback::{load_fr_txt, load_ir_wav};
use crate::io::mdat::load_mdat;

/// Stereo speaker channel assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Channel {
    Left,
    Right,
}

/// Explicit calibration-application state on a [`Measurement`] to prevent double calibration (M3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibrationState {
    /// Measurement already includes embedded calibration (e.g. REW `usesEmbeddedCalData = true`).
    Embedded,
    /// External microphone calibration has been applied by `roomfir`.
    ExternalApplied,
    /// Known to be uncalibrated (safe to apply external mic calibration once).
    Uncalibrated,
    /// Unknown provenance (e.g. exported WAV / `.txt` without header confirmation); never apply
    /// external calibration unless the caller explicitly forces it.
    Unknown,
}

/// Frequency-domain magnitude (and optional phase) response curve.
#[derive(Debug, Clone, PartialEq)]
pub struct FrequencyResponse {
    pub freqs_hz: Vec<f64>,
    pub spl_db: Vec<f64>,
    pub phase_deg: Option<Vec<f64>>,
}

/// Harmonic distortion data extracted from REW `DistortionData` (fundamental + H2..Hn).
#[derive(Debug, Clone, PartialEq)]
pub struct HarmonicDistortion {
    /// Frequency axis in Hz (typically 96 PPO log-spaced).
    pub freqs_hz: Vec<f64>,
    /// Fundamental (H1) level in dB SPL per frequency bin (`harmData[1]` in REW).
    pub fundamental_spl_db: Vec<f64>,
    /// Individual harmonic levels in dB SPL: index `0` = H2, `1` = H3, ..., `k-2` = Hk.
    pub harmonics_spl_db: Vec<Vec<f64>>,
    /// Estimated noise floor in dB SPL per frequency bin.
    pub noise_floor_spl_db: Vec<f64>,
}

impl HarmonicDistortion {
    /// Relative level of harmonic `order` (`order >= 2`, e.g., `2` for H2, `3` for H3) in dBc
    /// (`H_k_spl - fundamental_spl`) at frequency index `bin`.
    pub fn harmonic_dbc(&self, order: usize, bin: usize) -> Option<f64> {
        if order < 2 {
            return None;
        }
        let h_spl = *self.harmonics_spl_db.get(order - 2)?.get(bin)?;
        let f_spl = *self.fundamental_spl_db.get(bin)?;
        if !h_spl.is_finite() || !f_spl.is_finite() {
            return None;
        }
        Some(h_spl - f_spl)
    }

    /// Total harmonic distortion (power sum of H2..Hn relative to fundamental) in dBc at `bin`.
    pub fn thd_dbc(&self, bin: usize) -> Option<f64> {
        let f_spl = *self.fundamental_spl_db.get(bin)?;
        if !f_spl.is_finite() {
            return None;
        }
        let mut sum_power = 0.0_f64;
        let mut any = false;
        for h_curve in &self.harmonics_spl_db {
            if let Some(&h_spl) = h_curve.get(bin)
                && h_spl.is_finite()
                && h_spl > -200.0
            {
                sum_power += 10.0_f64.powf(h_spl / 10.0);
                any = true;
            }
        }
        if !any || sum_power <= 0.0 {
            return None;
        }
        Some(10.0 * sum_power.log10() - f_spl)
    }

    /// Total harmonic distortion as a percentage (`100 * 10^(thd_dbc / 20)`) at `bin`.
    pub fn thd_percent(&self, bin: usize) -> Option<f64> {
        self.thd_dbc(bin)
            .map(|dbc| 100.0 * 10.0_f64.powf(dbc / 20.0))
    }
}

/// One acoustic measurement (from REW `.mdat`, mono IR WAV, or FR `.txt`).
///
/// Includes forward-compatible metadata for `ap.measurement_set/1` (ULTIMATE §12.3):
/// active room-profile hash, mic angle, position label, and calibration state.
#[derive(Debug, Clone)]
pub struct Measurement {
    pub label: String,
    pub channel: Option<Channel>,
    /// Measurement sample rate in Hz (`None` only for FR-only text exports without an IR).
    pub sample_rate_hz: Option<u32>,
    pub ir: Option<Vec<f64>>,
    pub ir_peak_index: Option<usize>,
    pub ir_start_time_s: f64,
    pub used_timing_ref: bool,
    pub timing_offset_s: f64,
    pub uses_embedded_cal: bool,
    pub cal_state: CalibrationState,
    /// External microphone calibration applied to this measurement (used on IR/FDW path too, IO1/AN2).
    pub applied_cal: Option<MicCalibration>,
    pub spl_offset_db: f64,
    pub output_name: Option<String>,
    pub input_source_name: Option<String>,
    /// Optional room profile hash that was active during this sweep (ULTIMATE §12.3).
    pub active_profile_hash: Option<String>,
    /// Optional microphone pointing angle in degrees (e.g. `0.0` or `90.0` for Step 1).
    pub mic_angle_deg: Option<f64>,
    /// Optional listening-position identifier (e.g. `"main"`, `"left-30cm"`).
    pub position_label: Option<String>,
    /// Optional 3D microphone coordinates `[x, y, z]` in meters in the same room-corner frame as
    /// `RoomGeometryConfig` (Issue #8, Workstream B1).
    pub position_m: Option<[f64; 3]>,
    pub fr: Option<FrequencyResponse>,
    pub distortion: Option<HarmonicDistortion>,
}

/// Serializable metadata record for a captured or imported measurement, persisted in
/// `ap.room_profile/2` manifests (`profile.yaml`, Issue #8 B1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeasurementMeta {
    pub label: String,
    pub channel: Option<Channel>,
    pub position_label: Option<String>,
    pub position_m: Option<[f64; 3]>,
    pub mic_angle_deg: Option<f64>,
    pub active_profile_hash: Option<String>,
}

impl Measurement {
    /// Extract serializable [`MeasurementMeta`] for manifest persistence.
    pub fn meta(&self) -> MeasurementMeta {
        MeasurementMeta {
            label: self.label.clone(),
            channel: self.channel,
            position_label: self.position_label.clone(),
            position_m: self.position_m,
            mic_angle_deg: self.mic_angle_deg,
            active_profile_hash: self.active_profile_hash.clone(),
        }
    }
    /// Apply an external [`MicCalibration`] curve to this measurement directly in the IR domain
    /// (via causal minimum-phase / complex deconvolution) and to `fr` when present (IO1/AN2/SV Phase 0),
    /// strictly enforcing the double-calibration guard (M3).
    ///
    /// Returns `Ok(true)` if calibration was applied, `Ok(false)` if skipped because calibration
    /// is already embedded/applied or unknown (unless `force == true`).
    /// Never applies calibration a second time once `CalibrationState::ExternalApplied` is set.
    pub fn apply_calibration(&mut self, cal: &MicCalibration, force: bool) -> Result<bool, String> {
        match self.cal_state {
            CalibrationState::ExternalApplied => Ok(false),
            CalibrationState::Embedded if !force => Ok(false),
            CalibrationState::Unknown if !force => Ok(false),
            CalibrationState::Uncalibrated
            | CalibrationState::Embedded
            | CalibrationState::Unknown => {
                if self.fr.is_none() && self.ir.is_none() {
                    return Err(format!(
                        "cannot apply mic calibration to measurement '{}' without IR or FR data",
                        self.label
                    ));
                }
                if let Some(ir) = self.ir.as_deref() {
                    let sr = self.sample_rate_hz.ok_or_else(|| {
                        format!(
                            "cannot apply IR mic calibration to '{}' without sample_rate_hz",
                            self.label
                        )
                    })?;
                    let cal_ir = cal.apply_to_ir(ir, sr)?;
                    self.ir_peak_index = argmax_abs(&cal_ir);
                    self.ir = Some(cal_ir);
                }
                if let Some(fr) = self.fr.as_mut() {
                    cal.apply_to_fr_raw(fr);
                }
                self.applied_cal = Some(cal.clone());
                self.cal_state = CalibrationState::ExternalApplied;
                Ok(true)
            }
        }
    }

    /// Select and apply the matching `0°` or `90°` calibration curve from a [`DualMicCalibration`]
    /// according to `self.mic_angle_deg` (SV §6).
    pub fn apply_dual_calibration(
        &mut self,
        dual: &DualMicCalibration,
        force: bool,
    ) -> Result<bool, String> {
        let Some(cal) = dual.select_for_angle(self.mic_angle_deg) else {
            return Ok(false);
        };
        self.apply_calibration(cal, force)
    }
}

/// Collection of parsed measurements grouped by stereo channel.
#[derive(Debug, Clone, Default)]
pub struct MeasurementSet {
    pub left: Vec<Measurement>,
    pub right: Vec<Measurement>,
    pub unassigned: Vec<Measurement>,
}

impl MeasurementSet {
    pub fn total_count(&self) -> usize {
        self.left.len() + self.right.len() + self.unassigned.len()
    }

    pub fn push(&mut self, meas: Measurement) {
        match meas.channel {
            Some(Channel::Left) => self.left.push(meas),
            Some(Channel::Right) => self.right.push(meas),
            None => self.unassigned.push(meas),
        }
    }

    pub fn extend(&mut self, other: MeasurementSet) {
        self.left.extend(other.left);
        self.right.extend(other.right);
        self.unassigned.extend(other.unassigned);
    }
}

/// Load one or more REW measurement inputs (`.mdat`, mono IR `.wav`, or FR `.txt`) into a single
/// [`MeasurementSet`], optionally applying an external mic calibration `.txt` with double-cal guard.
pub fn load_input_paths(
    inputs: &[PathBuf],
    cal_path: Option<&Path>,
    force_cal: bool,
    wav_used_timing_ref: bool,
) -> Result<MeasurementSet, String> {
    if inputs.is_empty() {
        return Err(
            "at least one input measurement file (.mdat, .wav, or .txt) is required".to_string(),
        );
    }
    let mut set = MeasurementSet::default();
    for path in inputs {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "mdat" => set.extend(load_mdat(path)?),
            "wav" => set.push(load_ir_wav(path, None, wav_used_timing_ref)?),
            "txt" | "frd" => set.push(load_fr_txt(path, None)?),
            other => {
                return Err(format!(
                    "unsupported input extension '.{other}' for '{}' (expected .mdat, .wav, or .txt)",
                    path.display()
                ));
            }
        }
    }

    if let Some(cp) = cal_path {
        let cal = MicCalibration::load(cp)?;
        let mut applied_count = 0usize;
        for m in set
            .left
            .iter_mut()
            .chain(set.right.iter_mut())
            .chain(set.unassigned.iter_mut())
        {
            if m.apply_calibration(&cal, force_cal)? {
                applied_count += 1;
            }
        }
        if applied_count == 0 {
            return Err(format!(
                "external mic calibration '{}' was not applied to any measurement because their \
                 calibration state is Embedded or Unknown (omit --cal, or pass --force-cal if \
                 you are sure these measurements are uncalibrated)",
                cp.display()
            ));
        }
    }

    Ok(set)
}

/// Classify a measurement into Left or Right from its label (`L`, `R`, `L pos1`, `Left`, etc.)
/// with fallback to REW's `outputName` channel token (e.g. `", L, "` / `", R, "`).
///
/// Uses word-boundary checks so words like `"Lowpass"` or `"Room"` are not misclassified.
pub fn classify_channel(label: &str, output_name: Option<&str>) -> Option<Channel> {
    if let Some(ch) = classify_label(label) {
        return Some(ch);
    }
    if let Some(out) = output_name {
        for part in out.split(',') {
            let trimmed = part.trim();
            if trimmed.eq_ignore_ascii_case("L") || trimmed.eq_ignore_ascii_case("Left") {
                return Some(Channel::Left);
            }
            if trimmed.eq_ignore_ascii_case("R") || trimmed.eq_ignore_ascii_case("Right") {
                return Some(Channel::Right);
            }
        }
    }
    None
}

fn classify_label(label: &str) -> Option<Channel> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let first_token = lower
        .split(|c: char| c.is_whitespace() || matches!(c, '_' | '-' | '.' | '/' | ':'))
        .next()
        .unwrap_or("");
    match first_token {
        "l" | "left" | "ch1" => Some(Channel::Left),
        "r" | "right" | "ch2" => Some(Channel::Right),
        _ => None,
    }
}

/// Parse a numeric table of 2 or 3 columns (`freq, value[, phase]`), safely distinguishing
/// European comma-decimals (`20,5\t85,3`) from CSV comma delimiters (`20.5,85.3` or `100, 85.31`) (M4/IO4).
pub(crate) fn parse_numeric_columns(
    text: &str,
    source_name: &str,
) -> Result<Vec<(f64, f64, Option<f64>)>, String> {
    // Detect per-file whether commas are decimal separators (whitespace/tab/semicolon-separated
    // tokens with digits on BOTH sides of the comma like `20,5`, never trailing commas like `100,`).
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
        let ws_parts: Vec<&str> = line.split_whitespace().collect();
        if ws_parts
            .iter()
            .any(|p| p.ends_with(',') || p.starts_with(','))
        {
            csv_comma_votes += 1;
        } else if ws_parts.len() >= 2 && ws_parts.iter().any(|p| looks_like_decimal_comma(p)) {
            decimal_comma_votes += 1;
        } else if line.contains(';') && line.split(';').any(|p| looks_like_decimal_comma(p.trim()))
        {
            decimal_comma_votes += 1;
        } else if ws_parts.len() == 1 && line.contains(',') {
            csv_comma_votes += 1;
        }
    }
    let use_decimal_comma = decimal_comma_votes > csv_comma_votes;

    let mut rows: Vec<(f64, f64, Option<f64>)> = Vec::new();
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

        let tokens: Vec<String> = if use_decimal_comma {
            line.split(|c: char| c.is_whitespace() || c == ';')
                .filter(|s| !s.is_empty())
                .map(|s| s.replace(',', "."))
                .collect()
        } else {
            line.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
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
            _ if !starts_numeric => {
                // Skip non-numeric text headers (e.g. "Freq(Hz) SPL(dB)").
                continue;
            }
            _ => {
                return Err(format!(
                    "invalid frequency '{}' on line {} of '{source_name}'",
                    tokens[0],
                    line_idx + 1
                ));
            }
        };
        let val = match tokens[1].parse::<f64>() {
            Ok(v) if v.is_finite() => v,
            _ => {
                return Err(format!(
                    "invalid second column '{}' on line {} of '{source_name}'",
                    tokens[1],
                    line_idx + 1
                ));
            }
        };
        if tokens.len() > 3 {
            return Err(format!(
                "unexpected extra columns ({} tokens) in numeric row of '{source_name}': '{line}'",
                tokens.len()
            ));
        }
        let phase = if let Some(t2) = tokens.get(2) {
            let p = t2.parse::<f64>().map_err(|_| {
                format!("invalid third column '{t2}' in numeric row of '{source_name}'")
            })?;
            if !p.is_finite() {
                return Err(format!("non-finite phase in '{source_name}'"));
            }
            Some(p)
        } else {
            None
        };
        rows.push((freq, val, phase));
    }

    if rows.len() < 2 {
        return Err(format!(
            "numeric curve '{source_name}' contains fewer than 2 valid data rows"
        ));
    }

    Ok(rows)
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
    let replaced = tok.replace(',', ".");
    replaced.parse::<f64>().is_ok()
}
