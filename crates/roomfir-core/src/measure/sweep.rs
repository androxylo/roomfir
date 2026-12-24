// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Farina (2000) Exponential Sine Sweep (ESS) generator and exact unity-normalized inverse filter.

use std::f64::consts::PI;

use realfft::RealFftPlanner;

use crate::analysis::db_to_mag;

/// Configuration for generating an Exponential Sine Sweep (ESS).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SweepConfig {
    pub sample_rate_hz: u32,
    pub start_hz: f64,
    pub end_hz: f64,
    pub duration_s: f64,
    /// Playback peak amplitude in dBFS (`<= 0.0`, default `-18.0` dBFS).
    pub level_dbfs: f64,
}

impl SweepConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.sample_rate_hz < 8_000 {
            return Err(format!(
                "sweep sample_rate_hz {} too low",
                self.sample_rate_hz
            ));
        }
        let nyq = 0.5 * f64::from(self.sample_rate_hz);
        if !self.start_hz.is_finite()
            || !self.end_hz.is_finite()
            || self.start_hz <= 0.0
            || self.end_hz <= self.start_hz
            || self.end_hz >= nyq
        {
            return Err(format!(
                "invalid sweep range [{}, {}] Hz for sample_rate_hz={}",
                self.start_hz, self.end_hz, self.sample_rate_hz
            ));
        }
        if !self.duration_s.is_finite() || !(0.1..=60.0).contains(&self.duration_s) {
            return Err(format!("invalid sweep duration_s={}", self.duration_s));
        }
        if !self.level_dbfs.is_finite() || !(-80.0..=0.0).contains(&self.level_dbfs) {
            return Err(format!("invalid sweep level_dbfs={}", self.level_dbfs));
        }
        Ok(())
    }
}

/// Generated Exponential Sine Sweep and its matched Farina inverse deconvolution filter.
#[derive(Debug, Clone)]
pub struct ExponentialSweep {
    pub config: SweepConfig,
    /// Farina rate constant `L = T / ln(f2 / f1)` in seconds (used to locate pre-impulse harmonics).
    pub rate_l_s: f64,
    /// Time-domain excitation sweep (`peak_abs == 10^(level_dbfs / 20)`).
    pub samples: Vec<f64>,
    /// Unity-normalized Farina inverse filter (`sweep ⊛ inverse ≈ unit_impulse` in `[start_hz, end_hz]`).
    pub inverse_filter: Vec<f64>,
}

/// Generate a Farina Exponential Sine Sweep (`samples`) and its matched unity-gain inverse filter.
pub fn generate_exponential_sweep(cfg: SweepConfig) -> Result<ExponentialSweep, String> {
    cfg.validate()?;
    let fs = f64::from(cfg.sample_rate_hz);
    let n = (cfg.duration_s * fs).round() as usize;
    if n < 256 {
        return Err(format!("sweep too short ({n} samples)"));
    }

    let duration_exact = (n as f64) / fs;
    let ratio = cfg.end_hz / cfg.start_hz;
    let rate_l_s = duration_exact / ratio.ln();
    let w1 = 2.0 * PI * cfg.start_hz;
    let amp = db_to_mag(cfg.level_dbfs);

    // Crisp raised-cosine fade-in (<= 15 ms / 1.5%) and fade-out (<= 8 ms / 1%) prevent clicks
    // while keeping low frequencies (>= 40 Hz) strictly flat with zero Fresnel droop.
    let fade_in = ((0.015 * fs).round() as usize).min(n / 60).max(8);
    let fade_out = ((0.008 * fs).round() as usize).min(n / 100).max(8);

    let mut samples = Vec::with_capacity(n);
    for i in 0..n {
        let t = (i as f64) / fs;
        let phase = w1 * rate_l_s * ((t / rate_l_s).exp() - 1.0);
        let mut w = 1.0_f64;
        if i < fade_in {
            let u = (i as f64) / (fade_in as f64);
            w = 0.5 * (1.0 - (PI * u).cos());
        } else if i >= n - fade_out {
            let u = ((n - 1 - i) as f64) / (fade_out as f64);
            w = 0.5 * (1.0 - (PI * u).cos());
        }
        samples.push(amp * w * phase.sin());
    }

    // Pure analytical Farina inverse filter: time-reversed sweep decaying by -6 dB/octave along `i`
    // (`exp(-t_inv / L)`), zero circular wrap-around and exact unity midband normalization.
    let mut inv = Vec::with_capacity(n);
    for i in 0..n {
        let src_idx = n - 1 - i;
        let t_inv = (i as f64) / fs;
        let mod_env = (-t_inv / rate_l_s).exp();
        inv.push(samples[src_idx] * mod_env);
    }

    let fft_len = (n * 2).next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let mut scratch = r2c.make_scratch_vec();

    let mut buf = vec![0.0_f64; fft_len];
    buf[..n].copy_from_slice(&samples);
    let mut s_spec = r2c.make_output_vec();
    r2c.process_with_scratch(&mut buf, &mut s_spec, &mut scratch)
        .map_err(|e| format!("sweep norm forward FFT failed: {e}"))?;

    buf.fill(0.0);
    buf[..n].copy_from_slice(&inv);
    let mut i_spec = r2c.make_output_vec();
    r2c.process_with_scratch(&mut buf, &mut i_spec, &mut scratch)
        .map_err(|e| format!("sweep inverse norm FFT failed: {e}"))?;

    let bin_hz = fs / (fft_len as f64);
    let f_mid_lo = (cfg.start_hz * 3.0).max(100.0).min(cfg.end_hz * 0.4);
    let f_mid_hi = (cfg.end_hz * 0.4).max(f_mid_lo * 1.2);
    let b0 = ((f_mid_lo / bin_hz).ceil() as usize).clamp(1, s_spec.len() - 1);
    let b1 = ((f_mid_hi / bin_hz).floor() as usize).clamp(b0, s_spec.len() - 1);

    let mut mags = Vec::with_capacity(b1 - b0 + 1);
    for k in b0..=b1 {
        mags.push((s_spec[k] * i_spec[k]).norm());
    }
    mags.sort_by(f64::total_cmp);
    let med_gain = mags[mags.len() / 2];
    if !med_gain.is_finite() || med_gain <= 1e-18 {
        return Err("failed to normalize ESS inverse filter (near-zero midband gain)".to_string());
    }
    let scale = 1.0 / med_gain;
    for v in &mut inv {
        *v *= scale;
    }

    Ok(ExponentialSweep {
        config: cfg,
        rate_l_s,
        samples,
        inverse_filter: inv,
    })
}
