// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Deterministic synthetic crossover fixture generator (Issue #10, Step X0).
//!
//! Generates analytic driver responses (woofer, midrange, tweeter), ground-truth complex
//! impedance curves, ideal Butterworth/Linkwitz-Riley crossover networks (orders 1–4),
//! acoustic offset delays, naked & series-resistor probe responses, left/right unit spread,
//! session mic offsets, harmonic distortion curves, minimum-phase-consistent impulse-response
//! WAVs (with optional peak alignment for no-timing-ref USB mic simulation per D1), and
//! REW-compatible `.txt` frequency-response exports.

#![allow(dead_code)]

use std::f64::consts::PI;
use std::path::Path;

use realfft::RealFftPlanner;
use realfft::num_complex::Complex64;
use roomfir_core::analysis::argmax_abs;
use roomfir_core::io::{FrequencyResponse, HarmonicDistortion};

/// Hardcoded tweeter-only minimum sweep start frequency in Hz (Decision D11).
pub const TWEETER_MIN_SWEEP_HZ: f64 = 800.0;

/// Speed of sound used for geometric offset conversions (m/s).
pub const SPEED_OF_SOUND_M_S: f64 = 343.0;

/// Deterministic SplitMix64 PRNG (zero external crate dependencies).
#[derive(Debug, Clone)]
pub struct DeterministicRng {
    state: u64,
}

impl DeterministicRng {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform `f64` in `[0.0, 1.0)`.
    pub fn next_f64(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    /// Uniform `f64` in `[-half_span, +half_span]`.
    pub fn signed(&mut self, half_span: f64) -> f64 {
        (self.next_f64() * 2.0 - 1.0) * half_span
    }
}

/// Speaker side (Decision D6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

/// Driver polarity multiplier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Polarity {
    Normal,
    Inverted,
}

impl Polarity {
    pub fn sign(self) -> f64 {
        match self {
            Self::Normal => 1.0,
            Self::Inverted => -1.0,
        }
    }

    pub fn flipped(self) -> Self {
        match self {
            Self::Normal => Self::Inverted,
            Self::Inverted => Self::Normal,
        }
    }
}

/// Analytic acoustic + electro-mechanical model of one physical driver unit.
#[derive(Debug, Clone)]
pub struct DriverModel {
    pub name: String,
    /// Free-air / in-box resonance frequency (Hz).
    pub fs_hz: f64,
    /// Total Q at `fs_hz`.
    pub qts: f64,
    /// Mechanical Q (used for impedance peak).
    pub qms: f64,
    /// Electrical Q (used for impedance peak).
    pub qes: f64,
    /// DC voice-coil resistance (Ohm).
    pub re_ohm: f64,
    /// Voice-coil inductance (mH).
    pub le_mh: f64,
    /// Reference passband sensitivity (dB SPL @ 1 m, 2.83 V).
    pub sensitivity_db: f64,
    /// Optional 1st-order inductance/mass HF roll-off corner (Hz).
    pub lp_corner_hz: Option<f64>,
    /// Optional cone breakup peak `(freq_hz, q, gain_db)`.
    pub breakup: Option<(f64, f64, f64)>,
    /// Optional gentle HF rising shelf `(corner_hz, gain_db)` (e.g. tweeter).
    pub hf_rise: Option<(f64, f64)>,
    /// Whether this driver is a tweeter (enforces D11 800 Hz sweep floor when naked/solo).
    pub is_tweeter: bool,
}

impl DriverModel {
    /// Typical 6.5"–8" woofer: 2nd-order HP at `fs/Qts`, 1st-order LP inductance roll-off,
    /// and a realistic cone breakup peak (Q ≈ 8, +8 dB at 4.7 kHz).
    pub fn default_woofer() -> Self {
        Self {
            name: "woofer".to_string(),
            fs_hz: 42.0,
            qts: 0.38,
            qms: 3.5,
            qes: 0.426,
            re_ohm: 5.8,
            le_mh: 0.65,
            sensitivity_db: 87.5,
            lp_corner_hz: Some(3200.0),
            breakup: Some((4700.0, 8.0, 8.0)),
            hf_rise: None,
            is_tweeter: false,
        }
    }

    /// Typical 4"–5" midrange for 3-way fixtures.
    pub fn default_midrange() -> Self {
        Self {
            name: "mid".to_string(),
            fs_hz: 110.0,
            qts: 0.45,
            qms: 4.0,
            qes: 0.507,
            re_ohm: 6.2,
            le_mh: 0.25,
            sensitivity_db: 89.0,
            lp_corner_hz: Some(8000.0),
            breakup: Some((7500.0, 6.0, 4.0)),
            hf_rise: None,
            is_tweeter: false,
        }
    }

    /// Typical 1" dome tweeter: 2nd-order HP at `fs` with resonance + gentle HF rise.
    pub fn default_tweeter() -> Self {
        Self {
            name: "tweeter".to_string(),
            fs_hz: 680.0,
            qts: 0.72,
            qms: 3.2,
            qes: 0.93,
            re_ohm: 5.6,
            le_mh: 0.04,
            sensitivity_db: 90.5,
            lp_corner_hz: None,
            breakup: None,
            hf_rise: Some((9000.0, 1.5)),
            is_tweeter: true,
        }
    }

    /// Generate a deterministic Left/Right pair of physical driver units with realistic
    /// manufacturing spread (±0.5 dB sensitivity, ±5% `fs`, ±3% `Re`, ±4% `Qts`).
    pub fn pair_with_spread(&self, seed: u64) -> (Self, Self) {
        let mut rng = DeterministicRng::new(seed);
        let apply = |base: &Self, rng: &mut DeterministicRng, tag: &str| -> Self {
            let mut d = base.clone();
            d.name = format!("{}_{}", base.name, tag);
            d.sensitivity_db += rng.signed(0.5);
            d.fs_hz *= 1.0 + rng.signed(0.05);
            let q_scale = 1.0 + rng.signed(0.04);
            d.qts *= q_scale;
            d.qes *= q_scale;
            d.re_ohm *= 1.0 + rng.signed(0.03);
            if let Some((fb, q, g)) = d.breakup {
                d.breakup = Some((fb * (1.0 + rng.signed(0.03)), q, g + rng.signed(0.5)));
            }
            d
        };
        let left = apply(self, &mut rng, "L");
        let right = apply(self, &mut rng, "R");
        (left, right)
    }

    /// Ground-truth complex electrical impedance `Z(jω)` in Ohms.
    ///
    /// Model: `Z(jω) = Re + jωLe + R_es / (1 + j·Qms·(ω/ω_s - ω_s/ω))` where
    /// `R_es = Re * Qms / Qes`. At `f -> 0`, `Z -> Re`; at `f = fs`, the motional
    /// branch reaches its pure resistive peak `R_es`.
    pub fn impedance(&self, freq_hz: f64) -> Complex64 {
        let f = freq_hz.max(1e-6);
        let omega = 2.0 * PI * f;
        let omega_s = 2.0 * PI * self.fs_hz;
        let le_h = self.le_mh * 1e-3;
        let z_coil = Complex64::new(self.re_ohm, omega * le_h);
        let r_es = self.re_ohm * (self.qms / self.qes.max(1e-6));
        let detune = omega / omega_s - omega_s / omega;
        let z_motional = Complex64::new(r_es, 0.0) / Complex64::new(1.0, self.qms * detune);
        z_coil + z_motional
    }

    /// Causal minimum-phase acoustic complex transfer function (linear pressure relative
    /// to 0 dB reference; multiply by `10^(sensitivity_db / 20)` for SPL scale).
    pub fn acoustic_response(&self, freq_hz: f64) -> Complex64 {
        let f = freq_hz.max(1e-6);
        let s = Complex64::new(0.0, 2.0 * PI * f);
        let w_s = 2.0 * PI * self.fs_hz;

        // 2nd-order HP at fs, Qts: s^2 / (s^2 + (w_s / Qts) s + w_s^2)
        let s2 = s * s;
        let mut h = s2 / (s2 + s * (w_s / self.qts) + Complex64::new(w_s * w_s, 0.0));

        // Optional 1st-order LP inductance roll-off
        if let Some(f_lp) = self.lp_corner_hz {
            let w_lp = 2.0 * PI * f_lp;
            h /= Complex64::new(1.0, 0.0) + s / w_lp;
        }

        // Optional minimum-phase resonant breakup peak
        if let Some((f_b, q_b, gain_db)) = self.breakup {
            let w_b = 2.0 * PI * f_b;
            let g = 10.0_f64.powf(gain_db / 20.0);
            let num = s2 + s * (g * w_b / q_b) + Complex64::new(w_b * w_b, 0.0);
            let den = s2 + s * (w_b / q_b) + Complex64::new(w_b * w_b, 0.0);
            h *= num / den;
        }

        // Optional gentle minimum-phase 1st-order HF shelf rise
        if let Some((f_hf, gain_db)) = self.hf_rise {
            let w_hf = 2.0 * PI * f_hf;
            let g = 10.0_f64.powf(gain_db / 20.0);
            // Shelf: (1 + s / (w_hf / sqrt(g))) / (1 + s / (w_hf * sqrt(g)))
            let sg = g.sqrt();
            let num = Complex64::new(1.0, 0.0) + s / (w_hf / sg);
            let den = Complex64::new(1.0, 0.0) + s / (w_hf * sg);
            h *= num / den;
        }

        let sens_lin = 10.0_f64.powf(self.sensitivity_db / 20.0);
        h * sens_lin
    }

    /// Series-resistor probe response: `H_naked(f) * Z(f) / (R_probe + Z(f))`.
    pub fn probe_response(&self, freq_hz: f64, r_probe_ohm: f64) -> Complex64 {
        let z = self.impedance(freq_hz);
        let divider = z / (Complex64::new(r_probe_ohm, 0.0) + z);
        self.acoustic_response(freq_hz) * divider
    }

    /// Synthesize realistic harmonic distortion curves (H2, H3, noise floor) on a log grid.
    pub fn harmonic_distortion(&self, freqs_hz: &[f64]) -> HarmonicDistortion {
        let mut fundamental_spl_db = Vec::with_capacity(freqs_hz.len());
        let mut h2_spl_db = Vec::with_capacity(freqs_hz.len());
        let mut h3_spl_db = Vec::with_capacity(freqs_hz.len());
        let mut noise_floor_spl_db = Vec::with_capacity(freqs_hz.len());

        for &f in freqs_hz {
            let fund = 20.0 * self.acoustic_response(f).norm().max(1e-12).log10();
            fundamental_spl_db.push(fund);

            // Base H2/H3 in dBc plus excursion rise near fs and H3 breakup subharmonic
            let ratio_fs = (self.fs_hz / f.max(1.0)).clamp(0.0, 4.0);
            let lf_rise_h2 = 18.0 * ratio_fs.powf(1.8).min(2.0);
            let lf_rise_h3 = 22.0 * ratio_fs.powf(2.2).min(2.2);

            let breakup_h3 = if let Some((f_b, _, _)) = self.breakup {
                let target = f_b / 3.0;
                let oct_dist = (f / target).log2();
                14.0 * (-0.5 * (oct_dist / 0.12).powi(2)).exp()
            } else {
                0.0
            };

            let h2_dbc = (-52.0 + lf_rise_h2).min(-12.0);
            let h3_dbc = (-62.0 + lf_rise_h3 + breakup_h3).min(-15.0);

            h2_spl_db.push(fund + h2_dbc);
            h3_spl_db.push(fund + h3_dbc);
            noise_floor_spl_db.push(fund - 72.0);
        }

        HarmonicDistortion {
            freqs_hz: freqs_hz.to_vec(),
            fundamental_spl_db,
            harmonics_spl_db: vec![h2_spl_db, h3_spl_db],
            noise_floor_spl_db,
        }
    }
}

/// Ideal crossover filter family and order (1–4).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FilterAlignment {
    Flat,
    Bw1,
    Bw2,
    Bw3,
    Bw4,
    Lr2,
    Lr4,
}

/// Ideal filter passband shape.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FilterSpec {
    Flat,
    LowPass {
        alignment: FilterAlignment,
        fc_hz: f64,
    },
    HighPass {
        alignment: FilterAlignment,
        fc_hz: f64,
    },
    BandPass {
        hp_alignment: FilterAlignment,
        hp_hz: f64,
        lp_alignment: FilterAlignment,
        lp_hz: f64,
    },
}

impl FilterSpec {
    /// Evaluate the exact continuous-time complex transfer function at `freq_hz`.
    pub fn eval(&self, freq_hz: f64) -> Complex64 {
        match *self {
            Self::Flat => Complex64::new(1.0, 0.0),
            Self::LowPass { alignment, fc_hz } => eval_lp(alignment, freq_hz / fc_hz),
            Self::HighPass { alignment, fc_hz } => eval_hp(alignment, freq_hz / fc_hz),
            Self::BandPass {
                hp_alignment,
                hp_hz,
                lp_alignment,
                lp_hz,
            } => eval_hp(hp_alignment, freq_hz / hp_hz) * eval_lp(lp_alignment, freq_hz / lp_hz),
        }
    }
}

fn eval_lp(alignment: FilterAlignment, norm_f: f64) -> Complex64 {
    let s = Complex64::new(0.0, norm_f.max(1e-9));
    let one = Complex64::new(1.0, 0.0);
    let s2 = s * s;
    match alignment {
        FilterAlignment::Flat => one,
        FilterAlignment::Bw1 => one / (s + one),
        FilterAlignment::Bw2 => one / (s2 + s * 2.0_f64.sqrt() + one),
        FilterAlignment::Bw3 => one / ((s + one) * (s2 + s + one)),
        FilterAlignment::Bw4 => {
            let d1 = s2 + s * 0.765_366_864_730_179_5 + one;
            let d2 = s2 + s * 1.847_759_065_022_573_5 + one;
            one / (d1 * d2)
        }
        FilterAlignment::Lr2 => one / ((s + one) * (s + one)),
        FilterAlignment::Lr4 => {
            let d = s2 + s * 2.0_f64.sqrt() + one;
            one / (d * d)
        }
    }
}

fn eval_hp(alignment: FilterAlignment, norm_f: f64) -> Complex64 {
    let s = Complex64::new(0.0, norm_f.max(1e-9));
    let one = Complex64::new(1.0, 0.0);
    let s2 = s * s;
    match alignment {
        FilterAlignment::Flat => one,
        FilterAlignment::Bw1 => s / (s + one),
        FilterAlignment::Bw2 => s2 / (s2 + s * 2.0_f64.sqrt() + one),
        FilterAlignment::Bw3 => (s2 * s) / ((s + one) * (s2 + s + one)),
        FilterAlignment::Bw4 => {
            let d1 = s2 + s * 0.765_366_864_730_179_5 + one;
            let d2 = s2 + s * 1.847_759_065_022_573_5 + one;
            (s2 * s2) / (d1 * d2)
        }
        FilterAlignment::Lr2 => s2 / ((s + one) * (s + one)),
        FilterAlignment::Lr4 => {
            let d = s2 + s * 2.0_f64.sqrt() + one;
            (s2 * s2) / (d * d)
        }
    }
}

/// Session-level mic placement / level perturbation (models repositioning between sessions).
#[derive(Debug, Clone, Copy)]
pub struct SessionOffset {
    /// Constant level shift in dB (e.g. ±0.4 dB).
    pub level_db: f64,
    /// Gentle spectral tilt in dB per decade centered at 1 kHz.
    pub tilt_db_per_dec: f64,
    /// Mic distance offset in meters (shifts arrival time by `delta_dist_m / c`).
    pub delta_dist_m: f64,
}

impl SessionOffset {
    pub const ZERO: Self = Self {
        level_db: 0.0,
        tilt_db_per_dec: 0.0,
        delta_dist_m: 0.0,
    };

    pub fn seeded(seed: u64) -> Self {
        let mut rng = DeterministicRng::new(seed);
        Self {
            level_db: rng.signed(0.35),
            tilt_db_per_dec: rng.signed(0.25),
            delta_dist_m: rng.signed(0.015),
        }
    }

    pub fn eval(&self, freq_hz: f64) -> Complex64 {
        let f = freq_hz.max(1.0);
        let db = self.level_db + self.tilt_db_per_dec * (f / 1000.0).log10();
        let mag = 10.0_f64.powf(db / 20.0);
        let delay_s = self.delta_dist_m / SPEED_OF_SOUND_M_S;
        let phase = -2.0 * PI * f * delay_s;
        Complex64::from_polar(mag, phase)
    }
}

/// One way inside a synthetic multi-way speaker scenario.
#[derive(Debug, Clone)]
pub struct SyntheticWay {
    pub way_id: String,
    /// Optional underlying driver model. When `include_driver_response` is false, the way uses
    /// an idealized flat passband at `reference_spl_db` so analytic crossover formulas hold exact.
    pub driver: DriverModel,
    pub include_driver_response: bool,
    pub reference_spl_db: f64,
    pub filter: FilterSpec,
    pub gain_trim_db: f64,
    pub polarity: Polarity,
    /// Relative acoustic offset delay in seconds (positive = delayed / recessed acoustic center).
    pub delay_s: f64,
}

impl SyntheticWay {
    /// Evaluate this way's complex acoustic pressure response at `freq_hz`.
    pub fn eval(&self, freq_hz: f64, polarity_override: Option<Polarity>) -> Complex64 {
        let pol = polarity_override.unwrap_or(self.polarity).sign();
        let base = if self.include_driver_response {
            self.driver.acoustic_response(freq_hz)
        } else {
            Complex64::new(10.0_f64.powf(self.reference_spl_db / 20.0), 0.0)
        };
        let filt = self.filter.eval(freq_hz);
        let gain = 10.0_f64.powf(self.gain_trim_db / 20.0);
        let delay = Complex64::from_polar(1.0, -2.0 * PI * freq_hz * self.delay_s);
        base * filt * gain * pol * delay
    }
}

/// Complete synthetic speaker scenario supporting solo, summed, pair_sum, and reverse-null curves.
#[derive(Debug, Clone)]
pub struct SyntheticSpeaker {
    pub name: String,
    pub ways: Vec<SyntheticWay>,
    pub session_offset: SessionOffset,
}

impl SyntheticSpeaker {
    /// Evaluate a single way (solo).
    pub fn eval_solo(&self, way_id: &str, freq_hz: f64) -> Complex64 {
        let way = self
            .ways
            .iter()
            .find(|w| w.way_id == way_id)
            .expect("unknown way_id in SyntheticSpeaker");
        way.eval(freq_hz, None) * self.session_offset.eval(freq_hz)
    }

    /// Evaluate the coherent acoustic sum of selected ways (or all ways if `active_ways` is empty),
    /// with an optional polarity flip on one way for reverse-null tests.
    pub fn eval_sum(
        &self,
        active_ways: &[&str],
        flip_way: Option<&str>,
        freq_hz: f64,
    ) -> Complex64 {
        let mut total = Complex64::new(0.0, 0.0);
        for way in &self.ways {
            if !active_ways.is_empty() && !active_ways.iter().any(|&id| id == way.way_id) {
                continue;
            }
            let override_pol = if flip_way == Some(way.way_id.as_str()) {
                Some(way.polarity.flipped())
            } else {
                None
            };
            total += way.eval(freq_hz, override_pol);
        }
        total * self.session_offset.eval(freq_hz)
    }

    /// Analytic null depth in dB at `freq_hz`: `20 * log10(|N(f)| / |S(f)|)`.
    pub fn null_depth_db(&self, active_ways: &[&str], flip_way: &str, freq_hz: f64) -> f64 {
        let s = self.eval_sum(active_ways, None, freq_hz).norm();
        let n = self.eval_sum(active_ways, Some(flip_way), freq_hz).norm();
        20.0 * (n.max(1e-15) / s.max(1e-15)).log10()
    }
}

/// Closed-form null-to-sum depth in dB for amplitude ratio `r = |Hb|/|Ha|` and phase error
/// `delta_phase_deg = ∠Hb − ∠Ha` (§6.4):
/// `20 * log10(|1 - r * e^{jΔφ}| / |1 + r * e^{jΔφ}|)`.
pub fn theoretical_null_depth_db(r: f64, delta_phase_deg: f64) -> f64 {
    let e = Complex64::from_polar(r, delta_phase_deg.to_radians());
    let one = Complex64::new(1.0, 0.0);
    let num = (one - e).norm();
    let den = (one + e).norm();
    20.0 * (num.max(1e-15) / den.max(1e-15)).log10()
}

/// Generate a log-spaced frequency grid (e.g., 96 PPO) from `f_min_hz` to `f_max_hz`.
pub fn log_freq_grid(f_min_hz: f64, f_max_hz: f64, points_per_octave: usize) -> Vec<f64> {
    let octaves = (f_max_hz / f_min_hz).log2();
    let n = (octaves * points_per_octave as f64).round().max(1.0) as usize;
    (0..=n)
        .map(|i| f_min_hz * 2.0_f64.powf(i as f64 / points_per_octave as f64))
        .collect()
}

/// Evaluate a complex frequency response function into a `FrequencyResponse` on `freqs_hz`.
pub fn sample_frequency_response<F>(freqs_hz: &[f64], eval: F) -> FrequencyResponse
where
    F: Fn(f64) -> Complex64,
{
    let mut spl_db = Vec::with_capacity(freqs_hz.len());
    let mut phase_deg = Vec::with_capacity(freqs_hz.len());
    for &f in freqs_hz {
        let h = eval(f);
        spl_db.push(20.0 * h.norm().max(1e-12).log10());
        phase_deg.push(h.arg().to_degrees());
    }
    FrequencyResponse {
        freqs_hz: freqs_hz.to_vec(),
        spl_db,
        phase_deg: Some(phase_deg),
    }
}

/// Synthesize a causal impulse response from a complex transfer function `eval(freq_hz)`.
///
/// - `pre_delay_samples`: causal bulk delay so negative acoustic offsets remain causal.
/// - `peak_align_no_timing_ref`: if `true` (Decision D1), shifts the IR so its maximum
///   absolute sample lands at `pre_delay_samples`, stripping absolute inter-capture timing
///   while preserving the full complex frequency response magnitude and relative intra-IR
///   interference.
pub fn synthesize_ir<F>(
    sample_rate_hz: u32,
    fft_len: usize,
    pre_delay_samples: usize,
    peak_align_no_timing_ref: bool,
    eval: F,
) -> Vec<f64>
where
    F: Fn(f64) -> Complex64,
{
    assert!(fft_len.is_power_of_two() && fft_len >= 512);
    let mut planner = RealFftPlanner::<f64>::new();
    let c2r = planner.plan_fft_inverse(fft_len);
    let bins = fft_len / 2 + 1;
    let df = sample_rate_hz as f64 / fft_len as f64;
    let pre_delay_s = pre_delay_samples as f64 / sample_rate_hz as f64;
    let nyquist = sample_rate_hz as f64 * 0.5;

    let mut spectrum = c2r.make_input_vec();
    spectrum[0] = Complex64::new(0.0, 0.0); // AC-coupled acoustic transducer has 0 DC
    for k in 1..bins - 1 {
        let f = k as f64 * df;
        // Smooth cosine roll-off above 92% of Nyquist to prevent time-domain ringing
        let hf_taper = if f > 0.92 * nyquist {
            let u = ((f - 0.92 * nyquist) / (0.08 * nyquist)).clamp(0.0, 1.0);
            0.5 * (1.0 + (PI * u).cos())
        } else {
            1.0
        };
        let shift = Complex64::from_polar(1.0, -2.0 * PI * f * pre_delay_s);
        spectrum[k] = eval(f) * shift * hf_taper;
    }
    spectrum[bins - 1] = Complex64::new(0.0, 0.0);

    let mut ir = c2r.make_output_vec();
    c2r.process(&mut spectrum, &mut ir)
        .expect("realfft inverse transform failed");
    let inv_n = 1.0 / fft_len as f64;
    for s in &mut ir {
        *s *= inv_n;
    }

    if peak_align_no_timing_ref {
        if let Some(peak_idx) = argmax_abs(&ir) {
            let shift = (pre_delay_samples as isize) - (peak_idx as isize);
            let mut aligned = vec![0.0; fft_len];
            for (i, &v) in ir.iter().enumerate() {
                let dst = (i as isize + shift).rem_euclid(fft_len as isize) as usize;
                aligned[dst] = v;
            }
            return aligned;
        }
    }

    ir
}

/// Write a 1-channel IEEE 32-bit float RIFF/WAVE impulse response readable by
/// `roomfir_core::io::fallback::load_ir_wav`.
pub fn write_mono_f32_wav(path: &Path, sample_rate_hz: u32, samples: &[f64]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create_dir_all: {e}"))?;
    }
    let num_samples = samples.len() as u32;
    let data_bytes = num_samples * 4;
    let riff_size = 4 + (8 + 16) + (8 + data_bytes);

    let mut buf = Vec::with_capacity((riff_size + 8) as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&riff_size.to_le_bytes());
    buf.extend_from_slice(b"WAVE");

    // fmt chunk (IEEE float = 3, 1 channel, 32-bit)
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&3u16.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&sample_rate_hz.to_le_bytes());
    buf.extend_from_slice(&(sample_rate_hz * 4).to_le_bytes());
    buf.extend_from_slice(&4u16.to_le_bytes());
    buf.extend_from_slice(&32u16.to_le_bytes());

    // data chunk
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        buf.extend_from_slice(&(s as f32).to_le_bytes());
    }
    std::fs::write(path, &buf).map_err(|e| format!("write wav {}: {e}", path.display()))
}

/// Format a `FrequencyResponse` as a REW-compatible `.txt` export readable by
/// `roomfir_core::io::fallback::parse_fr_txt`.
pub fn format_rew_fr_txt(label: &str, fr: &FrequencyResponse) -> String {
    let mut out = String::new();
    out.push_str("* Measurement data generated by roomfir xo_synth\n");
    out.push_str(&format!("* Source: {label}\n"));
    out.push_str("* Calibration: none\n");
    out.push_str("* Freq(Hz) SPL(dB) Phase(degrees)\n");
    for i in 0..fr.freqs_hz.len() {
        let f = fr.freqs_hz[i];
        let spl = fr.spl_db[i];
        if let Some(ref ph) = fr.phase_deg {
            out.push_str(&format!("{f:.4} {spl:.4} {:.4}\n", ph[i]));
        } else {
            out.push_str(&format!("{f:.4} {spl:.4}\n"));
        }
    }
    out
}

/// The five canonical X0 golden scenarios (§11 X0).
pub struct GoldenScenarios;

impl GoldenScenarios {
    /// (a) 2-way LR4 aligned at 2.2 kHz with ~3.6° residual phase error → null ≈ −30.0 dB.
    pub fn lr4_aligned() -> SyntheticSpeaker {
        let fc = 2200.0;
        let delay_s = (3.6 / 360.0) / fc;
        SyntheticSpeaker {
            name: "lr4_aligned".to_string(),
            session_offset: SessionOffset::ZERO,
            ways: vec![
                SyntheticWay {
                    way_id: "woofer".to_string(),
                    driver: DriverModel::default_woofer(),
                    include_driver_response: false,
                    reference_spl_db: 85.0,
                    filter: FilterSpec::LowPass {
                        alignment: FilterAlignment::Lr4,
                        fc_hz: fc,
                    },
                    gain_trim_db: 0.0,
                    polarity: Polarity::Normal,
                    delay_s: 0.0,
                },
                SyntheticWay {
                    way_id: "tweeter".to_string(),
                    driver: DriverModel::default_tweeter(),
                    include_driver_response: false,
                    reference_spl_db: 85.0,
                    filter: FilterSpec::HighPass {
                        alignment: FilterAlignment::Lr4,
                        fc_hz: fc,
                    },
                    gain_trim_db: 0.0,
                    polarity: Polarity::Normal,
                    delay_s,
                },
            ],
        }
    }

    /// (b) 2-way LR4 at 2.2 kHz with exact 15° phase error at equal level:
    /// `null = 20·log10(tan 7.5°) ≈ −17.61 dB`.
    pub fn phase_error_15deg() -> SyntheticSpeaker {
        let fc = 2200.0;
        let delay_s = (15.0 / 360.0) / fc;
        let mut spk = Self::lr4_aligned();
        spk.name = "phase_error_15deg".to_string();
        spk.ways[1].delay_s = delay_s;
        spk
    }

    /// (c) 2-way LR4 at 2.2 kHz with wrong tweeter polarity (normal sum has the deep null,
    /// reverse-polarity sum is flat).
    pub fn wrong_polarity() -> SyntheticSpeaker {
        let mut spk = Self::lr4_aligned();
        spk.name = "wrong_polarity".to_string();
        spk.ways[1].polarity = Polarity::Inverted;
        spk
    }

    /// (d) 3-way LR4 (`woofer` / `mid` / `tweeter`):
    /// - Woofer/Mid crossover at 400 Hz: aligned (~3.6° residual → null ≈ −30.0 dB)
    /// - Mid/Tweeter crossover at 3000 Hz: misaligned (30° phase error → null ≈ −11.44 dB)
    pub fn three_way_misaligned() -> SyntheticSpeaker {
        let fc_low = 400.0;
        let fc_high = 3000.0;

        let mid_filter = FilterSpec::BandPass {
            hp_alignment: FilterAlignment::Lr4,
            hp_hz: fc_low,
            lp_alignment: FilterAlignment::Lr4,
            lp_hz: fc_high,
        };
        let woofer_filter = FilterSpec::LowPass {
            alignment: FilterAlignment::Lr4,
            fc_hz: fc_low,
        };
        let tweeter_filter = FilterSpec::HighPass {
            alignment: FilterAlignment::Lr4,
            fc_hz: fc_high,
        };

        // Compensate the midrange upper-corner LP phase lag at 400 Hz on the woofer
        // (physically matching woofer acoustic depth), leaving an exact 3.6° residual.
        let lp_high_lag_rad = -(mid_filter.eval(fc_low) / woofer_filter.eval(fc_low)).arg();
        let delay_woofer = lp_high_lag_rad / (2.0 * PI * fc_low);
        let delay_mid = (3.6 / 360.0) / fc_low;

        // Set tweeter delay so the phase error at 3000 Hz relative to mid is exactly 30°.
        let mid_at_high =
            mid_filter.eval(fc_high) * Complex64::from_polar(1.0, -2.0 * PI * fc_high * delay_mid);
        let tw_zero_at_high = tweeter_filter.eval(fc_high);
        let target_lag_rad = (tw_zero_at_high / mid_at_high).arg() + 30.0_f64.to_radians();
        let delay_tw = target_lag_rad.rem_euclid(2.0 * PI) / (2.0 * PI * fc_high);

        SyntheticSpeaker {
            name: "three_way_misaligned".to_string(),
            session_offset: SessionOffset::ZERO,
            ways: vec![
                SyntheticWay {
                    way_id: "woofer".to_string(),
                    driver: DriverModel::default_woofer(),
                    include_driver_response: false,
                    reference_spl_db: 85.0,
                    filter: woofer_filter,
                    gain_trim_db: 0.0,
                    polarity: Polarity::Normal,
                    delay_s: delay_woofer,
                },
                SyntheticWay {
                    way_id: "mid".to_string(),
                    driver: DriverModel::default_midrange(),
                    include_driver_response: false,
                    reference_spl_db: 85.0,
                    filter: mid_filter,
                    gain_trim_db: 0.0,
                    polarity: Polarity::Normal,
                    delay_s: delay_mid,
                },
                SyntheticWay {
                    way_id: "tweeter".to_string(),
                    driver: DriverModel::default_tweeter(),
                    include_driver_response: false,
                    reference_spl_db: 85.0,
                    filter: tweeter_filter,
                    gain_trim_db: 0.0,
                    polarity: Polarity::Normal,
                    delay_s: delay_tw,
                },
            ],
        }
    }

    /// (e) 2-way LR4 at 2.2 kHz with exact 0° phase error and −2.0 dB tweeter level mismatch
    /// (`r = 10^(-2/20)`, theoretical null depth `≈ −18.82 dB`).
    pub fn level_mismatch_neg2db() -> SyntheticSpeaker {
        let mut spk = Self::lr4_aligned();
        spk.name = "level_mismatch_neg2db".to_string();
        spk.ways[1].delay_s = 0.0;
        spk.ways[1].gain_trim_db = -2.0;
        spk
    }

    /// Realistic 2-way speaker pair (Left & Right) with physical driver models, seeded L/R
    /// spread, acoustic offset delay, and optional session mic offset.
    pub fn realistic_pair(seed: u64) -> (SyntheticSpeaker, SyntheticSpeaker) {
        let (w_l, w_r) = DriverModel::default_woofer().pair_with_spread(seed);
        let (t_l, t_r) = DriverModel::default_tweeter().pair_with_spread(seed ^ 0xA5A5_5A5A);
        let build = |side: Side, w: DriverModel, t: DriverModel, offset: SessionOffset| {
            let tag = match side {
                Side::Left => "left",
                Side::Right => "right",
            };
            SyntheticSpeaker {
                name: format!("realistic_2way_{tag}"),
                session_offset: offset,
                ways: vec![
                    SyntheticWay {
                        way_id: "woofer".to_string(),
                        driver: w,
                        include_driver_response: true,
                        reference_spl_db: 87.5,
                        filter: FilterSpec::LowPass {
                            alignment: FilterAlignment::Lr4,
                            fc_hz: 2200.0,
                        },
                        gain_trim_db: 0.0,
                        polarity: Polarity::Normal,
                        delay_s: 0.000_055, // ~19 mm woofer acoustic center behind tweeter
                    },
                    SyntheticWay {
                        way_id: "tweeter".to_string(),
                        driver: t,
                        include_driver_response: true,
                        reference_spl_db: 90.5,
                        filter: FilterSpec::HighPass {
                            alignment: FilterAlignment::Lr4,
                            fc_hz: 2200.0,
                        },
                        gain_trim_db: -3.0, // typical L-pad attenuation
                        polarity: Polarity::Normal,
                        delay_s: 0.0,
                    },
                ],
            }
        };
        (
            build(Side::Left, w_l, t_l, SessionOffset::ZERO),
            build(Side::Right, w_r, t_r, SessionOffset::seeded(seed ^ 0x5555)),
        )
    }
}
