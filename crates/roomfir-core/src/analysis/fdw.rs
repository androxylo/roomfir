// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Frequency-Dependent Windowing (FDW): keeps room modes below the Schroeder frequency
//! and isolates direct sound at high frequencies via an `N`-cycle time window per frequency.

use std::f64::consts::PI;

use realfft::RealFftPlanner;
use realfft::num_complex::Complex;

use crate::analysis::{LogFreqGrid, half_tukey_weight, mag_to_db};

/// Parameters controlling Frequency-Dependent Windowing (FDW).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FdwConfig {
    /// Post-peak window length in acoustic cycles below `transition_lo_hz` (default `15.0` cycles,
    /// matching REW so low-frequency room modes remain resolved).
    pub cycles: f64,
    /// Post-peak window length in acoustic cycles above `transition_hi_hz` (default `7.0` cycles,
    /// tightening high-frequency gating to exclude early reflections, `FIR-15`).
    pub cycles_hf: f64,
    /// Lower frequency (Hz) of the log-frequency raised-cosine cycle blend (default `200.0`).
    pub transition_lo_hz: f64,
    /// Upper frequency (Hz) of the log-frequency raised-cosine cycle blend (default `500.0`).
    pub transition_hi_hz: f64,
    /// Pre-peak window duration as a fraction of post-peak duration (default `0.25`).
    pub pre_ratio: f64,
    /// Upper clamp on pre-peak window duration in seconds (default `0.025` s).
    pub max_pre_s: f64,
    /// Lower clamp on post-peak window duration in seconds (default `0.0015` s).
    pub min_window_s: f64,
    /// Upper clamp on post-peak window duration in seconds (default `0.500` s).
    pub max_window_s: f64,
    /// Fraction of each half-window spent in cosine (Tukey) rolloff (`0.0..=1.0`, default `0.5`).
    pub taper_fraction: f64,
    /// Number of log-spaced window lengths in the FFT bank (default `36`).
    pub bank_windows: usize,
}

impl Default for FdwConfig {
    fn default() -> Self {
        Self {
            cycles: 15.0,
            cycles_hf: 7.0,
            transition_lo_hz: 200.0,
            transition_hi_hz: 500.0,
            pre_ratio: 0.25,
            max_pre_s: 0.025,
            min_window_s: 0.0015,
            max_window_s: 0.500,
            taper_fraction: 0.5,
            bank_windows: 36,
        }
    }
}

impl FdwConfig {
    /// Effective FDW window length (in acoustic cycles) at frequency `freq_hz`, smoothly blending
    /// from `cycles` below `transition_lo_hz` to `cycles_hf` above `transition_hi_hz` (`FIR-15`).
    pub fn effective_cycles_at(&self, freq_hz: f64) -> f64 {
        if (self.cycles_hf - self.cycles).abs() <= 1e-12
            || !self.transition_lo_hz.is_finite()
            || !self.transition_hi_hz.is_finite()
            || self.transition_lo_hz <= 0.0
            || self.transition_hi_hz <= self.transition_lo_hz
        {
            return self.cycles;
        }
        if freq_hz <= self.transition_lo_hz {
            return self.cycles;
        }
        if freq_hz >= self.transition_hi_hz {
            return self.cycles_hf;
        }
        let lo = self.transition_lo_hz.log2();
        let hi = self.transition_hi_hz.log2();
        let t = ((freq_hz.log2() - lo) / (hi - lo)).clamp(0.0, 1.0);
        let w = 0.5 * (1.0 - (PI * t).cos());
        self.cycles + w * (self.cycles_hf - self.cycles)
    }
}

/// Frequency-dependent-windowed complex spectrum evaluated on a [`LogFreqGrid`].
#[derive(Debug, Clone)]
pub struct FdwSpectrum {
    pub freqs_hz: Vec<f64>,
    pub complex: Vec<Complex<f64>>,
    pub mag_db: Vec<f64>,
}

/// Compute a Frequency-Dependent Windowed (FDW) complex spectrum from a time-domain IR.
///
/// The time origin `t = 0` is circularly aligned to `peak_index` so every window length shares
/// zero linear phase ramp and adjacent windows in the FFT bank interpolate coherently.
pub fn compute_fdw_spectrum(
    ir: &[f64],
    sample_rate_hz: u32,
    peak_index: usize,
    grid: &LogFreqGrid,
    cfg: &FdwConfig,
) -> Result<FdwSpectrum, String> {
    if ir.is_empty() {
        return Err("FDW requires a non-empty impulse response".to_string());
    }
    if sample_rate_hz == 0 {
        return Err("FDW sample_rate_hz must be > 0".to_string());
    }
    if peak_index >= ir.len() {
        return Err(format!(
            "FDW peak_index {peak_index} out of bounds for IR length {}",
            ir.len()
        ));
    }
    if !cfg.cycles.is_finite() || cfg.cycles <= 0.0 {
        return Err(format!("invalid FDW cycles={}", cfg.cycles));
    }
    if !cfg.cycles_hf.is_finite() || cfg.cycles_hf <= 0.0 {
        return Err(format!("invalid FDW cycles_hf={}", cfg.cycles_hf));
    }
    if !cfg.transition_lo_hz.is_finite()
        || cfg.transition_lo_hz <= 0.0
        || !cfg.transition_hi_hz.is_finite()
        || cfg.transition_hi_hz < cfg.transition_lo_hz
    {
        return Err(format!(
            "invalid FDW transition range [{}, {}] Hz",
            cfg.transition_lo_hz, cfg.transition_hi_hz
        ));
    }

    let fs = f64::from(sample_rate_hz);
    let max_avail_post_s = ((ir.len() - 1 - peak_index) as f64 / fs).max(1.0 / fs);
    let max_avail_pre_s = (peak_index as f64 / fs).max(0.0);

    let max_post_s = cfg.max_window_s.min(max_avail_post_s).max(1.0 / fs);
    let min_post_s = cfg.min_window_s.min(max_post_s).max(1.0 / fs);

    let max_post_samples = ((max_post_s * fs).ceil() as usize).min(ir.len() - 1 - peak_index);
    let max_pre_samples = ((cfg
        .max_pre_s
        .min(max_post_s * cfg.pre_ratio)
        .min(max_avail_pre_s)
        * fs)
        .ceil() as usize)
        .min(peak_index);

    // Zero-pad >= 8x the active window span (up to 2^19 = 524,288 -> 0.092 Hz bins @ 48 kHz)
    // so linear complex-bin interpolation on long modal tails stays < 0.1 dB ripple (D5/AN5).
    let needed = (max_post_samples + max_pre_samples + 2)
        .saturating_mul(8)
        .max(65_536);
    let fft_len = needed.next_power_of_two().clamp(65_536, 1 << 19);

    // Build log-spaced bank of post-window durations covering [min_post_s, max_post_s].
    let bank_count = cfg.bank_windows.clamp(2, 128);
    let mut durations_s = Vec::with_capacity(bank_count);
    if (max_post_s / min_post_s).abs() < 1.0 + 1e-9 {
        durations_s.push(max_post_s);
    } else {
        for i in 0..bank_count {
            let t = (i as f64) / ((bank_count - 1) as f64);
            durations_s.push(min_post_s * (max_post_s / min_post_s).powf(t));
        }
    }

    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let mut scratch = r2c.make_scratch_vec();
    let mut time_buf = vec![0.0_f64; fft_len];

    let mut bank_spectra: Vec<Vec<Complex<f64>>> = Vec::with_capacity(durations_s.len());
    for &post_s in &durations_s {
        time_buf.fill(0.0);

        let post_n = ((post_s * fs).round() as usize)
            .min(ir.len() - 1 - peak_index)
            .min(fft_len / 2 - 1);
        let pre_s = (post_s * cfg.pre_ratio)
            .min(cfg.max_pre_s)
            .min(max_avail_pre_s);
        let pre_n = ((pre_s * fs).round() as usize)
            .min(peak_index)
            .min(fft_len / 2 - 1);

        // Peak at index 0 (t = 0).
        time_buf[0] = ir[peak_index];

        // Causal post-peak samples [1..=post_n] with right-half Tukey taper.
        for k in 1..=post_n {
            let w = half_tukey_weight(k, post_n, cfg.taper_fraction);
            time_buf[k] = ir[peak_index + k] * w;
        }

        // Pre-peak samples wrapped circularly to [fft_len - k] with left-half Tukey taper.
        for k in 1..=pre_n {
            let w = half_tukey_weight(k, pre_n, cfg.taper_fraction);
            time_buf[fft_len - k] = ir[peak_index - k] * w;
        }

        let mut spec = r2c.make_output_vec();
        r2c.process_with_scratch(&mut time_buf, &mut spec, &mut scratch)
            .map_err(|e| format!("FDW forward FFT failed: {e}"))?;
        bank_spectra.push(spec);
    }

    let bin_hz = fs / (fft_len as f64);
    let max_bin = fft_len / 2;

    let mut complex_out = Vec::with_capacity(grid.len());
    let mut mag_db = Vec::with_capacity(grid.len());

    for &f in &grid.freqs_hz {
        let target_post_s = (cfg.effective_cycles_at(f) / f).clamp(min_post_s, max_post_s);
        let c = if durations_s.len() == 1 {
            eval_spectrum_at_freq(&bank_spectra[0], f, bin_hz, max_bin)
        } else {
            let hi = durations_s
                .partition_point(|&d| d < target_post_s)
                .clamp(1, durations_s.len() - 1);
            let lo = hi - 1;
            let d0 = durations_s[lo];
            let d1 = durations_s[hi];
            let alpha = ((target_post_s / d0).ln() / (d1 / d0).ln()).clamp(0.0, 1.0);
            let c0 = eval_spectrum_at_freq(&bank_spectra[lo], f, bin_hz, max_bin);
            let c1 = eval_spectrum_at_freq(&bank_spectra[hi], f, bin_hz, max_bin);
            Complex::new(
                c0.re + alpha * (c1.re - c0.re),
                c0.im + alpha * (c1.im - c0.im),
            )
        };
        mag_db.push(mag_to_db(c.norm()));
        complex_out.push(c);
    }

    Ok(FdwSpectrum {
        freqs_hz: grid.freqs_hz.clone(),
        complex: complex_out,
        mag_db,
    })
}

/// Linearly interpolate a complex RFFT spectrum at arbitrary frequency `f` (Hz).
#[inline]
fn eval_spectrum_at_freq(
    spec: &[Complex<f64>],
    freq_hz: f64,
    bin_hz: f64,
    max_bin: usize,
) -> Complex<f64> {
    let bin_f = (freq_hz / bin_hz).clamp(0.0, max_bin as f64);
    let idx0 = (bin_f.floor() as usize).min(max_bin);
    let idx1 = (idx0 + 1).min(max_bin);
    let frac = bin_f - (idx0 as f64);
    let a = spec[idx0];
    let b = spec[idx1];
    Complex::new(a.re + frac * (b.re - a.re), a.im + frac * (b.im - a.im))
}
