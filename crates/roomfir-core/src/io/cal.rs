// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! REW / UMIK-1 / iMM-6 microphone calibration `.txt` parser, IR-domain complex/minimum-phase
//! calibration applicator, dual 0°/90° angle selector, and double-calibration guard.

use std::f64::consts::PI;
use std::fs;
use std::path::Path;

use audiophile_player_dsp::phase::{MAX_CEPSTRUM_K, min_phase_spectrum_from_mag};
use realfft::RealFftPlanner;
use realfft::num_complex::Complex;

use crate::analysis::db_to_mag;
use crate::io::{CalibrationState, FrequencyResponse, Measurement, parse_numeric_columns};

/// Parsed microphone calibration curve (frequency in Hz, mic response error in dB, optional phase).
///
/// `sensitivity_db` is preserved as informational metadata (UMIK-1 `Sens Factor` / iMM-6 `*1000Hz`
/// header); `apply_to_ir` and `apply_to_fr_raw` intentionally apply only the relative frequency
/// response (`gain_db`) so relative SPL anchoring remains invariant across mics.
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

    /// Deterministic 128-bit FNV-1a provenance hash of this calibration curve (Phase 0 / SV §6).
    pub fn content_hash(&self) -> String {
        const FNV_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
        const FNV_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
        let mut h = FNV_OFFSET;
        let mut feed = |bytes: &[u8]| {
            for &b in bytes {
                h ^= u128::from(b);
                h = h.wrapping_mul(FNV_PRIME);
            }
        };
        feed(self.source_name.as_bytes());
        feed(&(self.freqs_hz.len() as u64).to_le_bytes());
        for (&f, &g) in self.freqs_hz.iter().zip(self.gain_db.iter()) {
            feed(&f.to_bits().to_le_bytes());
            feed(&g.to_bits().to_le_bytes());
        }
        if let Some(ph) = &self.phase_deg {
            for &p in ph {
                feed(&p.to_bits().to_le_bytes());
            }
        }
        format!("fnv1a128:{h:032x}")
    }

    /// Apply microphone calibration directly in the time/IR domain by dividing the IR's complex
    /// spectrum by the microphone's response (explicit `phase_deg` when present, otherwise causal
    /// minimum-phase via `audiophile-player-dsp`'s audited cepstrum so direct arrival timing is preserved).
    pub fn apply_to_ir(&self, ir: &[f64], sample_rate_hz: u32) -> Result<Vec<f64>, String> {
        if ir.is_empty() {
            return Err("cannot apply mic calibration to an empty IR".to_string());
        }
        if sample_rate_hz == 0 {
            return Err("cannot apply mic calibration to IR with sample_rate_hz == 0".to_string());
        }
        let n = ir.len();
        // IO20: strictly require fft_len >= 2*n to prevent circular-deconvolution aliasing!
        let fft_len = n.saturating_mul(2).next_power_of_two().max(4_096);
        if fft_len > MAX_CEPSTRUM_K {
            return Err(format!(
                "IR length {n} requires non-aliasing FFT size {fft_len} exceeding max cepstrum FFT size ({MAX_CEPSTRUM_K})"
            ));
        }

        let mut planner = RealFftPlanner::<f64>::new();
        let r2c = planner.plan_fft_forward(fft_len);
        let c2r = planner.plan_fft_inverse(fft_len);
        let mut r2c_scratch = r2c.make_scratch_vec();
        let mut c2r_scratch = c2r.make_scratch_vec();

        let mut buf = vec![0.0_f64; fft_len];
        buf[..n].copy_from_slice(ir);
        let mut spec = r2c.make_output_vec();
        r2c.process_with_scratch(&mut buf, &mut spec, &mut r2c_scratch)
            .map_err(|e| format!("IR mic-cal forward FFT failed: {e}"))?;

        let bin_hz = f64::from(sample_rate_hz) / (fft_len as f64);
        let spec_len = spec.len();
        let mut inv_mag = Vec::with_capacity(spec_len);
        for k in 0..spec_len {
            let f = if k == 0 {
                self.freqs_hz.first().copied().unwrap_or(1.0)
            } else {
                (k as f64) * bin_hz
            };
            // Dividing by mic error H_mic(f) multiplies by 10^(-gain_db / 20), clamped to ±24 dB
            // so a pathological calibration file cannot cause 10^10 blowup (IO23).
            let corr_db = (-self.gain_db_at(f)).clamp(-24.0, 24.0);
            inv_mag.push(db_to_mag(corr_db));
        }

        let c_inv: Vec<Complex<f64>> = if self.phase_deg.is_some() {
            let mut out = Vec::with_capacity(spec_len);
            for (k, &m) in inv_mag.iter().enumerate() {
                let f = if k == 0 {
                    self.freqs_hz.first().copied().unwrap_or(1.0)
                } else {
                    (k as f64) * bin_hz
                };
                let ph_rad = if k == 0 || k + 1 == spec_len {
                    0.0
                } else {
                    -self.phase_deg_at(f).unwrap_or(0.0) * (PI / 180.0)
                };
                out.push(Complex::from_polar(m, ph_rad));
            }
            out
        } else {
            // Causal minimum-phase inverse calibration spectrum via audiophile-player-dsp (zero pre-ringing).
            min_phase_spectrum_from_mag(&inv_mag)?
        };

        for (h, &inv) in spec.iter_mut().zip(c_inv.iter()) {
            *h *= inv;
        }
        spec[0].im = 0.0;
        spec[spec_len - 1].im = 0.0;

        c2r.process_with_scratch(&mut spec, &mut buf, &mut c2r_scratch)
            .map_err(|e| format!("IR mic-cal inverse FFT failed: {e}"))?;
        let inv_n = 1.0 / (fft_len as f64);
        let mut out = Vec::with_capacity(n);
        for &v in &buf[..n] {
            out.push(v * inv_n);
        }
        Ok(out)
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

/// Dual-orientation microphone calibration pair (`0°` direct on-axis and `90°` vertical listening-position)
/// for UMIK-1 / iMM-6 self-verification workflows (SV §6).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DualMicCalibration {
    /// On-axis (`0°`) calibration curve (e.g. `7xxxxxx.txt`).
    pub direct_0deg: Option<MicCalibration>,
    /// Vertical (`90°`) calibration curve (e.g. `7xxxxxx_90deg.txt`, default for listening-position sweeps).
    pub vertical_90deg: Option<MicCalibration>,
}

impl DualMicCalibration {
    pub fn load(direct_path: Option<&Path>, vertical_path: Option<&Path>) -> Result<Self, String> {
        let direct_0deg = direct_path.map(MicCalibration::load).transpose()?;
        let vertical_90deg = vertical_path.map(MicCalibration::load).transpose()?;
        Ok(Self {
            direct_0deg,
            vertical_90deg,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.direct_0deg.is_none() && self.vertical_90deg.is_none()
    }

    /// Select the appropriate calibration curve for `mic_angle_deg`:
    /// - `>= 45°` (or `None` when vertical is present and direct is not): prefers `90°` vertical cal.
    /// - `< 45°`: prefers `0°` direct cal.
    /// Falls back to whichever single file was supplied if only one is loaded.
    pub fn select_for_angle(&self, mic_angle_deg: Option<f64>) -> Option<&MicCalibration> {
        let wants_vertical = mic_angle_deg.is_some_and(|a| a.abs() >= 45.0);
        if wants_vertical {
            self.vertical_90deg.as_ref().or(self.direct_0deg.as_ref())
        } else if mic_angle_deg.is_some() {
            self.direct_0deg.as_ref().or(self.vertical_90deg.as_ref())
        } else {
            // Unspecified angle: prefer direct if present, else vertical.
            self.direct_0deg.as_ref().or(self.vertical_90deg.as_ref())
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
    let n = freqs.len().min(vals.len());
    if n == 0 || !freq_hz.is_finite() || freq_hz <= 0.0 {
        return 0.0;
    }
    let freqs = &freqs[..n];
    let vals = &vals[..n];
    if freq_hz <= freqs[0] {
        return vals[0];
    }
    let last = n - 1;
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
