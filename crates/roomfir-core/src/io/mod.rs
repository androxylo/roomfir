// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Measurement and calibration input parsers (REW `.mdat`, calibration `.txt`, WAV/`.txt` fallback).

pub mod cal;
pub mod fallback;
pub mod java_ser;
pub mod mdat;

/// Stereo speaker channel assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Channel {
    Left,
    Right,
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
        self.thd_dbc(bin).map(|dbc| 100.0 * 10.0_f64.powf(dbc / 20.0))
    }
}

/// One acoustic measurement (from REW `.mdat`, mono IR WAV, or FR `.txt`).
#[derive(Debug, Clone)]
pub struct Measurement {
    pub label: String,
    pub channel: Option<Channel>,
    pub sample_rate_hz: u32,
    pub ir: Option<Vec<f64>>,
    pub ir_peak_index: Option<usize>,
    pub ir_start_time_s: f64,
    pub used_timing_ref: bool,
    pub timing_offset_s: f64,
    pub uses_embedded_cal: bool,
    pub spl_offset_db: f64,
    pub output_name: Option<String>,
    pub mic_name: Option<String>,
    pub fr: Option<FrequencyResponse>,
    pub distortion: Option<HarmonicDistortion>,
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
