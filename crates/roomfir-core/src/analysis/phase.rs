// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Direct-sound acoustic phase analysis, crossover frequency detection, and smooth
//! bandwidth-limited crossover phase linearization (all-pass excess-phase smoothing).

use std::f64::consts::PI;

use audiophile_player_dsp::phase::min_phase_spectrum_from_mag;
use serde::{Deserialize, Serialize};

use crate::analysis::fdw::{FdwConfig, compute_fdw_spectrum};
use crate::analysis::smoothing::smooth_db_hann;
use crate::analysis::{ArrivalInfo, LogFreqGrid, db_to_mag};

/// Default minimum cross-seat circular phase coherence `rho(f)` required for excess-phase
/// correction (`FIR-10`, §7.2).
pub const DEFAULT_PHASE_MIN_COHERENCE: f64 = 0.8;

/// Default DRC-style frequency-dependent excess-phase pre-response window length `N` in cycles
/// (`FIR-10`, §7.2).
pub const DEFAULT_EXCESS_PHASE_WINDOW_CYCLES: f64 = 5.0;

fn default_seat_count() -> usize {
    1
}

/// Automatically inferred per-channel speaker crossover topology (handles asymmetric DIY pairs!).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpeakerTopology {
    ThreeWay {
        low_mid_crossover_hz: f64,
        mid_high_crossover_hz: f64,
        low_mid_excess_gd_ms: f64,
        mid_high_excess_gd_ms: f64,
    },
    TwoWay {
        crossover_hz: f64,
        excess_gd_ms: f64,
    },
    FullRangeOrUnknown,
}

/// Direct-sound phase and crossover diagnostic analysis for one channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PhaseAnalysis {
    pub freqs_hz: Vec<f64>,
    /// Unwrapped direct-sound measured phase relative to sub-sample direct arrival peak (rad).
    pub measured_phase_rad: Vec<f64>,
    /// Minimum-phase reconstructed from FDW direct-sound magnitude (rad).
    pub min_phase_rad: Vec<f64>,
    /// Unwrapped excess phase `measured_phase_rad - min_phase_rad` anchored near 0 in treble (rad).
    pub excess_phase_rad: Vec<f64>,
    /// 1/3-octave smoothed excess group delay `-d(phi_ex)/d(omega)` (ms) from direct-sound FDW
    /// (8-cycle / 40 ms bass-floor window, preventing 50–80 ms room reflection comb spikes while
    /// resolving >= 4 cycles above ~100 Hz for 2-way & 3-way crossover detection).
    pub excess_gd_ms: Vec<f64>,
    /// Low/mid excess group delay (ms) used for 3-way low/mid crossover detection (direct-sound
    /// 8-cycle / 40 ms FDW window; see ANL1).
    pub low_mid_excess_gd_ms: Vec<f64>,
    /// Auto-detected mid/high acoustic crossover frequency (Hz) in `1,000–6,000 Hz`.
    pub detected_crossover_hz: Option<f64>,
    /// Peak smoothed excess group delay at `detected_crossover_hz` (ms).
    pub crossover_excess_gd_ms: Option<f64>,
    /// Total excess phase rotation across `[f_xo / 2 .. f_xo * 2]` (degrees).
    pub crossover_phase_span_deg: Option<f64>,
    /// Auto-detected secondary low/mid crossover frequency (Hz) in `120–1,000 Hz` (present on 3-way speakers).
    pub detected_low_mid_crossover_hz: Option<f64>,
    /// Peak smoothed excess group delay at `detected_low_mid_crossover_hz` (ms).
    pub low_mid_crossover_gd_ms: Option<f64>,
    /// Peak smoothed bass excess group delay in `30–90 Hz` (ms; elevated on 3-way woofer/vent alignments).
    pub bass_excess_gd_peak_ms: f64,
    /// Inferred per-channel speaker topology (2-way vs 3-way).
    pub topology: SpeakerTopology,
    /// Per-bin circular excess-phase coherence `rho(f) = |mean exp(j * phi_ex)|` in `[0.0, 1.0]`
    /// across seats (`vec![1.0; freqs_hz.len()]` for single-seat, `FIR-10`).
    #[serde(default)]
    pub seat_coherence: Vec<f64>,
    /// Number of seat measurements aggregated into this phase analysis (`1` for single-seat).
    #[serde(default = "default_seat_count")]
    pub seat_count: usize,
}

/// Parameters controlling smooth bandwidth-limited crossover phase linearization.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CrossoverPhaseConfig {
    /// Center crossover frequency (Hz).
    pub crossover_hz: f64,
    /// Total frequency window width around `crossover_hz` in octaves (default `2.5` oct).
    pub window_oct: f64,
    /// Correction strength in `0.0..=1.0` (default `0.85` for smooth, artifact-free alignment).
    pub strength: f64,
    /// Shared causal bulk delay (seconds) budgeted for the all-pass phase filter (default `0.008` s).
    pub bulk_delay_s: f64,
    /// Upper frequency cap (Hz, strictly below measurement Nyquist so ultrasonic phase stays 0).
    pub max_corr_hz: f64,
    /// Minimum cross-seat circular phase coherence `rho(f)` required to apply correction (`FIR-10`).
    pub min_coherence: f64,
    /// Enable Blauert–Laws / Lipshitz excess-GD audibility threshold gating (`FIR-10`).
    pub audibility_gate: bool,
    /// DRC-style frequency-dependent pre-response window length `N` in cycles (`FIR-10`).
    pub window_cycles: f64,
}

/// Log-frequency interpolated excess group-delay audibility threshold (ms) matching §7.2(2):
/// `~1.5 ms` at `1–4 kHz`, rising to `~5–10 ms` below `300 Hz`.
pub fn excess_gd_audibility_threshold_ms(f_hz: f64) -> f64 {
    const KNOTS: [(f64, f64); 6] = [
        (100.0, 10.0),
        (300.0, 5.0),
        (1_000.0, 1.5),
        (4_000.0, 1.5),
        (8_000.0, 2.0),
        (16_000.0, 3.0),
    ];
    let f = f_hz.max(1e-6);
    if f <= KNOTS[0].0 {
        return KNOTS[0].1;
    }
    let last = KNOTS[KNOTS.len() - 1];
    if f >= last.0 {
        return last.1;
    }
    let lf = f.log2();
    for pair in KNOTS.windows(2) {
        let (f0, y0) = pair[0];
        let (f1, y1) = pair[1];
        if f <= f1 {
            let l0 = f0.log2();
            let l1 = f1.log2();
            let t = ((lf - l0) / (l1 - l0).max(1e-12)).clamp(0.0, 1.0);
            return y0 + t * (y1 - y0);
        }
    }
    last.1
}

/// DRC-style frequency-dependent excess-phase pre-response window duration (seconds):
/// `cycles / f` capped at `5 ms` below `500 Hz` and `2 ms` above `2 kHz` (log-interpolated between).
pub fn excess_phase_pre_window_s(f_hz: f64, cycles: f64) -> f64 {
    let f = f_hz.max(20.0);
    let cap_s = if f <= 500.0 {
        0.005
    } else if f >= 2_000.0 {
        0.002
    } else {
        let t = ((f.log2() - 500.0_f64.log2()) / (2_000.0_f64.log2() - 500.0_f64.log2()))
            .clamp(0.0, 1.0);
        0.005 + t * (0.002 - 0.005)
    };
    (cycles.max(1.0) / f).min(cap_s).max(0.00025)
}

/// Smooth C1 coherence weight from cross-seat circular mean resultant length `rho(f)` (`FIR-10`).
pub fn coherence_weight(rho: f64, min_coherence: f64) -> f64 {
    if !rho.is_finite() || !min_coherence.is_finite() || rho <= min_coherence {
        return 0.0;
    }
    let r = rho.clamp(0.0, 1.0);
    let ramp_hi = (min_coherence + 0.10).min(0.98);
    if ramp_hi <= min_coherence + 1e-9 || r >= ramp_hi {
        r
    } else {
        let t = ((r - min_coherence) / (ramp_hi - min_coherence)).clamp(0.0, 1.0);
        r * 0.5 * (1.0 - (PI * t).cos())
    }
}

/// Smooth C1 audibility gate weight comparing `|excess_gd_ms|` against
/// [`excess_gd_audibility_threshold_ms`] with a raised-cosine ramp across `[thresh, 1.4 * thresh]`.
pub fn audibility_gate_weight(abs_gd_ms: f64, f_hz: f64) -> f64 {
    let thresh = excess_gd_audibility_threshold_ms(f_hz);
    if !abs_gd_ms.is_finite() || abs_gd_ms <= thresh {
        return 0.0;
    }
    let ramp_hi = 1.4 * thresh;
    if abs_gd_ms >= ramp_hi {
        1.0
    } else {
        let t = ((abs_gd_ms - thresh) / (ramp_hi - thresh)).clamp(0.0, 1.0);
        0.5 * (1.0 - (PI * t).cos())
    }
}

struct TopologyClassification {
    detected_crossover_hz: Option<f64>,
    crossover_excess_gd_ms: Option<f64>,
    crossover_phase_span_deg: Option<f64>,
    detected_low_mid_crossover_hz: Option<f64>,
    low_mid_crossover_gd_ms: Option<f64>,
    bass_excess_gd_peak_ms: f64,
    topology: SpeakerTopology,
}

fn classify_crossover_topology(
    freqs_hz: &[f64],
    excess_gd_ms: &[f64],
    excess_phase_rad: &[f64],
    low_mid_excess_gd_ms: &[f64],
) -> TopologyClassification {
    let (detected_crossover_hz, crossover_excess_gd_ms, crossover_phase_span_deg) =
        detect_crossover_from_curves(freqs_hz, excess_gd_ms, excess_phase_rad);
    let (detected_low_mid_crossover_hz, low_mid_crossover_gd_ms) =
        detect_low_mid_crossover(freqs_hz, low_mid_excess_gd_ms_or_direct(excess_gd_ms));

    // Robust median excess GD across 40-80 Hz from the causal Tukey window.
    let bass_excess_gd_peak_ms =
        median_in_band(freqs_hz, low_mid_excess_gd_ms, 40.0, 80.0).max(0.0);

    // Same-window reference excess GD (260-420 Hz) cancels both peak-origin offset and any flat
    // mid/high crossover shelf (~0.375 ms for 2.4 kHz LR4) to ~0.00 ms on 2-way speakers, while
    // exposing deep 140-260 Hz 3-way woofer/midrange crossovers cleanly!
    let mid_gd_ref = median_in_band(freqs_hz, low_mid_excess_gd_ms, 260.0, 420.0);
    let lower_mid_gd_med = median_in_band(freqs_hz, low_mid_excess_gd_ms, 120.0, 220.0);
    let lower_mid_gd_peak = freqs_hz
        .iter()
        .enumerate()
        .filter(|&(_, &f)| (140.0..=260.0).contains(&f))
        .map(|(i, _)| low_mid_excess_gd_ms[i])
        .fold(f64::NEG_INFINITY, f64::max);

    let has_monotonic_deep_3way_rise = (bass_excess_gd_peak_ms - mid_gd_ref) >= 0.45
        && bass_excess_gd_peak_ms > lower_mid_gd_med + 0.15
        && (lower_mid_gd_med - mid_gd_ref) >= 0.03;
    let has_strong_deep_3way_shelf =
        (bass_excess_gd_peak_ms - mid_gd_ref) >= 0.70 && (lower_mid_gd_peak - mid_gd_ref) >= 0.18;

    let topology = match (
        detected_low_mid_crossover_hz.zip(low_mid_crossover_gd_ms),
        detected_crossover_hz.zip(crossover_excess_gd_ms),
    ) {
        (Some((f_lm, gd_lm)), Some((f_mh, gd_mh))) if f_mh / f_lm >= 1.8 => {
            SpeakerTopology::ThreeWay {
                low_mid_crossover_hz: f_lm,
                mid_high_crossover_hz: f_mh,
                low_mid_excess_gd_ms: gd_lm,
                mid_high_excess_gd_ms: gd_mh,
            }
        }
        (None, Some((f_mh, gd_mh)))
            if has_monotonic_deep_3way_rise || has_strong_deep_3way_shelf =>
        {
            // Deep 3-way woofer/midrange crossover (~140-260 Hz): monotonic low-frequency excess GD
            // rise from midrange (400-900 Hz) -> lower-mid (120-220 Hz) -> bass (40-80 Hz).
            let f_lm = estimate_lower_mid_shelf_hz(
                freqs_hz,
                low_mid_excess_gd_ms,
                mid_gd_ref,
                lower_mid_gd_peak.max(lower_mid_gd_med),
            );
            SpeakerTopology::ThreeWay {
                low_mid_crossover_hz: f_lm,
                mid_high_crossover_hz: f_mh,
                low_mid_excess_gd_ms: lower_mid_gd_peak.max(lower_mid_gd_med),
                mid_high_excess_gd_ms: gd_mh,
            }
        }
        (_, Some((f_mh, gd_mh))) => SpeakerTopology::TwoWay {
            crossover_hz: f_mh,
            excess_gd_ms: gd_mh,
        },
        (Some((f_lm, gd_lm)), None) => SpeakerTopology::TwoWay {
            crossover_hz: f_lm,
            excess_gd_ms: gd_lm,
        },
        (None, None) => SpeakerTopology::FullRangeOrUnknown,
    };

    TopologyClassification {
        detected_crossover_hz,
        crossover_excess_gd_ms,
        crossover_phase_span_deg,
        detected_low_mid_crossover_hz,
        low_mid_crossover_gd_ms,
        bass_excess_gd_peak_ms,
        topology,
    }
}

#[inline]
fn low_mid_excess_gd_ms_or_direct(excess_gd_ms: &[f64]) -> &[f64] {
    excess_gd_ms
}

/// Aggregate per-seat [`PhaseAnalysis`] entries using circular mean of `exp(j * phi_ex)` and
/// per-bin resultant-length coherence `rho(f) = |mean exp(j * phi_ex)|` (`FIR-10`, §7.2).
pub fn aggregate_seat_phase_analyses(
    seat_phases: &[PhaseAnalysis],
) -> Result<PhaseAnalysis, String> {
    if seat_phases.is_empty() {
        return Err("aggregate_seat_phase_analyses requires at least one seat".to_string());
    }
    if seat_phases.len() == 1 {
        let mut out = seat_phases[0].clone();
        out.seat_coherence = vec![1.0; out.freqs_hz.len()];
        out.seat_count = 1;
        return Ok(out);
    }

    let freqs_hz = &seat_phases[0].freqs_hz;
    let n = freqs_hz.len();
    for (idx, sp) in seat_phases.iter().enumerate() {
        if sp.freqs_hz.len() != n
            || sp.excess_phase_rad.len() != n
            || sp.measured_phase_rad.len() != n
            || sp.min_phase_rad.len() != n
            || sp.low_mid_excess_gd_ms.len() != n
        {
            return Err(format!(
                "seat phase grid mismatch at seat {idx} (expected {n} bins)"
            ));
        }
    }

    let inv_m = 1.0 / (seat_phases.len() as f64);
    let mut seat_coherence = Vec::with_capacity(n);
    let mut mean_re_vec = Vec::with_capacity(n);
    let mut mean_im_vec = Vec::with_capacity(n);
    let mut measured_phase_rad = vec![0.0_f64; n];
    let mut min_phase_rad = vec![0.0_f64; n];
    let mut low_mid_excess_gd_ms = vec![0.0_f64; n];

    for i in 0..n {
        let mut sum_re = 0.0_f64;
        let mut sum_im = 0.0_f64;
        for sp in seat_phases {
            let phi = sp.excess_phase_rad[i];
            sum_re += phi.cos();
            sum_im += phi.sin();
            measured_phase_rad[i] += sp.measured_phase_rad[i];
            min_phase_rad[i] += sp.min_phase_rad[i];
            low_mid_excess_gd_ms[i] += sp.low_mid_excess_gd_ms[i];
        }
        let mean_re = sum_re * inv_m;
        let mean_im = sum_im * inv_m;
        seat_coherence.push(mean_re.hypot(mean_im).clamp(0.0, 1.0));
        mean_re_vec.push(mean_re);
        mean_im_vec.push(mean_im);
        measured_phase_rad[i] *= inv_m;
        min_phase_rad[i] *= inv_m;
        low_mid_excess_gd_ms[i] *= inv_m;
    }

    let coh_ramp = |rho: f64| -> f64 {
        if !rho.is_finite() || rho <= 0.5 {
            0.0
        } else if rho >= 0.8 {
            1.0
        } else {
            let t = (rho - 0.5) / 0.3;
            0.5 * (1.0 - (PI * t).cos())
        }
    };
    let mut excess_phase_rad = vec![0.0_f64; n];
    for i in 1..n {
        let rho_pair = seat_coherence[i - 1].min(seat_coherence[i]);
        let w = coh_ramp(rho_pair);
        if w > 0.0 {
            let re = mean_re_vec[i] * mean_re_vec[i - 1] + mean_im_vec[i] * mean_im_vec[i - 1];
            let im = mean_im_vec[i] * mean_re_vec[i - 1] - mean_re_vec[i] * mean_im_vec[i - 1];
            excess_phase_rad[i] = excess_phase_rad[i - 1] + w * im.atan2(re);
        } else {
            excess_phase_rad[i] = excess_phase_rad[i - 1];
        }
    }
    let treble_vals: Vec<f64> = freqs_hz
        .iter()
        .enumerate()
        .filter(|&(_, &f)| (8_000.0..=12_000.0).contains(&f))
        .map(|(i, _)| excess_phase_rad[i])
        .collect();
    if !treble_vals.is_empty() {
        let mean_treble = treble_vals.iter().sum::<f64>() / (treble_vals.len() as f64);
        for p in &mut excess_phase_rad {
            *p -= mean_treble;
        }
    }

    let raw_gd_ms = phase_to_group_delay_ms(freqs_hz, &excess_phase_rad);
    let excess_gd_ms = smooth_db_hann(freqs_hz, &raw_gd_ms, 1.0 / 3.0);
    let primary = &seat_phases[0];

    Ok(PhaseAnalysis {
        freqs_hz: freqs_hz.clone(),
        measured_phase_rad,
        min_phase_rad,
        excess_phase_rad,
        excess_gd_ms,
        low_mid_excess_gd_ms,
        detected_crossover_hz: primary.detected_crossover_hz,
        crossover_excess_gd_ms: primary.crossover_excess_gd_ms,
        crossover_phase_span_deg: primary.crossover_phase_span_deg,
        detected_low_mid_crossover_hz: primary.detected_low_mid_crossover_hz,
        low_mid_crossover_gd_ms: primary.low_mid_crossover_gd_ms,
        bass_excess_gd_peak_ms: primary.bass_excess_gd_peak_ms,
        topology: primary.topology.clone(),
        seat_coherence,
        seat_count: seat_phases.len(),
    })
}

/// Analyze direct-sound measured phase, minimum phase, excess phase, excess group delay,
/// and speaker crossover signature from a time-domain room impulse response.
pub fn analyze_direct_phase(
    ir: &[f64],
    sample_rate_hz: u32,
    arrival: ArrivalInfo,
    grid: &LogFreqGrid,
) -> Result<PhaseAnalysis, String> {
    if ir.is_empty() || sample_rate_hz == 0 {
        return Err(
            "analyze_direct_phase requires non-empty IR and sample_rate_hz > 0".to_string(),
        );
    }
    let fs = f64::from(sample_rate_hz);
    // Use tight direct-sound FDW (8 cycles, 2 ms .. 40 ms) to gate out late room reflections
    // while preserving the speaker's true acoustic crossover phase across 200 Hz - 18 kHz.
    let direct_fdw_cfg = FdwConfig {
        cycles: 8.0,
        cycles_hf: 8.0,
        pre_ratio: 0.25,
        max_pre_s: 0.010,
        min_window_s: 0.002,
        max_window_s: 0.040,
        taper_fraction: 0.5,
        bank_windows: 36,
        ..FdwConfig::default()
    };
    let fdw = compute_fdw_spectrum(
        ir,
        sample_rate_hz,
        arrival.peak_index,
        grid,
        &direct_fdw_cfg,
    )?;

    // Remove sub-sample fractional arrival offset relative to `arrival.peak_index` so t = 0 sits
    // on the exact tweeter impulse peak and treble excess phase is flat near 0 rad.
    let frac_delta_s = (arrival.fractional_peak_index - (arrival.peak_index as f64)) / fs;
    let mut raw_meas_phase = Vec::with_capacity(grid.len());
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        let rot_angle = 2.0 * PI * f * frac_delta_s;
        let rot = realfft::num_complex::Complex::new(rot_angle.cos(), rot_angle.sin());
        let c = fdw.complex[i] * rot;
        raw_meas_phase.push(c.im.atan2(c.re));
    }
    let measured_phase_rad = unwrap_phase(&raw_meas_phase);

    // Reconstruct exact minimum phase from |H_fdw(f)| via audiophile-player-dsp's audited Hilbert cepstrum.
    let k_fft = 8_192usize;
    let half_k = k_fft / 2;
    let bin_hz = fs / (k_fft as f64);
    let mut mag_lin = vec![1.0_f64; half_k + 1];
    let f_min_g = grid.freqs_hz[0];
    let f_max_g = grid.freqs_hz[grid.len() - 1];
    let mut g_idx = 0usize;
    let g_last = grid.len() - 1;
    for (k, slot) in mag_lin.iter_mut().enumerate().take(half_k + 1) {
        let f = (k as f64) * bin_hz;
        let db = if f <= f_min_g {
            fdw.mag_db[0]
        } else if f >= f_max_g {
            fdw.mag_db[g_last]
        } else {
            while g_idx + 1 < g_last && grid.freqs_hz[g_idx + 1] < f {
                g_idx += 1;
            }
            let f0 = grid.freqs_hz[g_idx];
            let f1 = grid.freqs_hz[g_idx + 1];
            let t = ((f / f0).ln() / (f1 / f0).ln().max(1e-12)).clamp(0.0, 1.0);
            fdw.mag_db[g_idx] + t * (fdw.mag_db[g_idx + 1] - fdw.mag_db[g_idx])
        };
        *slot = db_to_mag(db);
    }
    let min_spec = min_phase_spectrum_from_mag(&mag_lin)?;
    let raw_min_uniform: Vec<f64> = min_spec.iter().map(|c| c.im.atan2(c.re)).collect();
    let unwrapped_min_uniform = unwrap_phase(&raw_min_uniform);

    let mut min_phase_rad = Vec::with_capacity(grid.len());
    for &f in &grid.freqs_hz {
        let bin_f = (f / bin_hz).clamp(0.0, half_k as f64);
        let i0 = (bin_f.floor() as usize).min(half_k);
        let i1 = (i0 + 1).min(half_k);
        let frac = bin_f - (i0 as f64);
        min_phase_rad.push(
            unwrapped_min_uniform[i0]
                + frac * (unwrapped_min_uniform[i1] - unwrapped_min_uniform[i0]),
        );
    }

    // Raw excess phase = measured - min_phase, anchored to 0 rad in the treble tweeter band (8-12 kHz).
    let mut excess_phase_rad: Vec<f64> = measured_phase_rad
        .iter()
        .zip(min_phase_rad.iter())
        .map(|(&m, &mp)| m - mp)
        .collect();
    let treble_vals: Vec<f64> = grid
        .freqs_hz
        .iter()
        .enumerate()
        .filter(|&(_, &f)| (8_000.0..=12_000.0).contains(&f))
        .map(|(i, _)| excess_phase_rad[i])
        .collect();
    if !treble_vals.is_empty() {
        let mean_treble = treble_vals.iter().sum::<f64>() / (treble_vals.len() as f64);
        // Remove integer 2*pi wraps plus small residual constant phase offset (polarity).
        for p in &mut excess_phase_rad {
            *p -= mean_treble;
        }
    }

    // Compute central-difference excess group delay `-d(phi_ex)/d(omega)` in ms, linearly smoothed 1/3-oct.
    let raw_gd_ms = phase_to_group_delay_ms(&grid.freqs_hz, &excess_phase_rad);
    let excess_gd_ms = smooth_db_hann(&grid.freqs_hz, &raw_gd_ms, 1.0 / 3.0);

    // Compute `low_mid_excess_gd_ms` from a single causal Tukey flat-top window (flat 0..25ms,
    // half-Hann taper 25..45ms) so `|H_win(f)|` and `angle(H_win(f))` preserve minimum-phase
    // high-pass zeros (collapsing 2-way rolloffs like W6-2313 50 Hz to flat ~0.16-0.26 ms) while
    // exposing deep 3-way woofer/midrange crossovers (e.g. RS225-8 OB + W6-2313) at +0.75-2.8 ms!
    let low_mid_excess_gd_ms =
        compute_single_window_excess_gd_ms(ir, sample_rate_hz, arrival, grid, 0.010, 0.025, 0.045)?;
    let cls = classify_crossover_topology(
        &grid.freqs_hz,
        &excess_gd_ms,
        &excess_phase_rad,
        &low_mid_excess_gd_ms,
    );

    Ok(PhaseAnalysis {
        freqs_hz: grid.freqs_hz.clone(),
        measured_phase_rad,
        min_phase_rad,
        excess_phase_rad,
        excess_gd_ms,
        low_mid_excess_gd_ms,
        detected_crossover_hz: cls.detected_crossover_hz,
        crossover_excess_gd_ms: cls.crossover_excess_gd_ms,
        crossover_phase_span_deg: cls.crossover_phase_span_deg,
        detected_low_mid_crossover_hz: cls.detected_low_mid_crossover_hz,
        low_mid_crossover_gd_ms: cls.low_mid_crossover_gd_ms,
        bass_excess_gd_peak_ms: cls.bass_excess_gd_peak_ms,
        topology: cls.topology,
        seat_coherence: vec![1.0; grid.len()],
        seat_count: 1,
    })
}

fn compute_single_window_excess_gd_ms(
    ir: &[f64],
    sample_rate_hz: u32,
    arrival: ArrivalInfo,
    grid: &LogFreqGrid,
    pre_s: f64,
    flat_post_s: f64,
    total_post_s: f64,
) -> Result<Vec<f64>, String> {
    let fs = f64::from(sample_rate_hz);
    let peak = arrival.peak_index.min(ir.len().saturating_sub(1));
    let pre = ((pre_s * fs).round() as usize).min(peak);
    let post = ((total_post_s * fs).round() as usize).min(ir.len().saturating_sub(peak));
    let flat = ((flat_post_s * fs).round() as usize).min(post);
    let n_fft = ((pre + post + 1) * 4).next_power_of_two().max(16_384);

    // Build a single causal Tukey flat-top windowed impulse (1.0 on [0..flat), smooth half-Hann
    // taper on [flat..post)) aligned with peak at index 0.
    let mut buf = vec![0.0_f64; n_fft];
    let taper_len = post.saturating_sub(flat);
    for i in 0..post {
        let w = if i < flat || taper_len <= 1 {
            1.0
        } else {
            0.5 * (1.0 + (PI * ((i - flat) as f64) / ((taper_len - 1) as f64)).cos())
        };
        buf[i] = ir[peak + i] * w;
    }
    for i in 1..=pre {
        let w = if pre > 1 {
            0.5 * (1.0 + (PI * (i as f64) / (pre as f64)).cos())
        } else {
            1.0
        };
        buf[n_fft - i] = ir[peak - i] * w;
    }

    let mut planner = realfft::RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(n_fft);
    let mut scratch = r2c.make_scratch_vec();
    let mut spec = r2c.make_output_vec();
    r2c.process_with_scratch(&mut buf, &mut spec, &mut scratch)
        .map_err(|e| format!("single-window phase FFT failed: {e}"))?;

    let half_k = spec.len() - 1;
    let bin_hz = fs / (n_fft as f64);
    let mag: Vec<f64> = spec.iter().map(|c| c.norm().max(1e-12)).collect();
    let min_spec = min_phase_spectrum_from_mag(&mag)?;

    let raw_meas: Vec<f64> = spec.iter().map(|c| c.im.atan2(c.re)).collect();
    let raw_min: Vec<f64> = min_spec.iter().map(|c| c.im.atan2(c.re)).collect();
    let un_meas = unwrap_phase(&raw_meas);
    let un_min = unwrap_phase(&raw_min);

    let mut ex_on_grid = Vec::with_capacity(grid.len());
    for &f in &grid.freqs_hz {
        let bin_f = (f / bin_hz).clamp(0.0, half_k as f64);
        let i0 = (bin_f.floor() as usize).min(half_k);
        let i1 = (i0 + 1).min(half_k);
        let frac = bin_f - (i0 as f64);
        let m = un_meas[i0] + frac * (un_meas[i1] - un_meas[i0]);
        let mp = un_min[i0] + frac * (un_min[i1] - un_min[i0]);
        ex_on_grid.push(m - mp);
    }

    let raw_gd = phase_to_group_delay_ms(&grid.freqs_hz, &ex_on_grid);
    Ok(smooth_db_hann(&grid.freqs_hz, &raw_gd, 1.0 / 3.0))
}

fn median_in_band(freqs_hz: &[f64], vals: &[f64], f_lo: f64, f_hi: f64) -> f64 {
    let mut v: Vec<f64> = freqs_hz
        .iter()
        .enumerate()
        .filter(|&(_, &f)| f >= f_lo && f <= f_hi)
        .map(|(i, _)| vals[i])
        .collect();
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn estimate_lower_mid_shelf_hz(freqs_hz: &[f64], gd_ms: &[f64], mid_ref: f64, peak_gd: f64) -> f64 {
    let target = mid_ref + 0.55 * (peak_gd - mid_ref);
    // Walk downward from 300 Hz to 140 Hz to find where excess GD rises above the midpoint of the shelf.
    for (i, &f) in freqs_hz.iter().enumerate().rev() {
        if (140.0..=300.0).contains(&f) && gd_ms[i] >= target {
            return f;
        }
    }
    200.0
}

fn detect_low_mid_crossover(freqs_hz: &[f64], low_mid_gd_ms: &[f64]) -> (Option<f64>, Option<f64>) {
    // Search 180 Hz - 1,000 Hz for a prominent woofer/midrange crossover excess-GD peak or shelf
    // (above room Schroeder / floor-bounce region). Compare against the 1.2-3.5 kHz upper-mid
    // baseline so an LR4 shelf isn't hidden by its own median!
    let hi_baseline = median_in_band(freqs_hz, low_mid_gd_ms, 1_200.0, 3_500.0).max(0.0);

    // M7(a): Score on dimensionless excess cycles `(gd - hi_baseline) * (f / 1000.0)` matching
    // `detect_crossover_from_curves` (analytical LR4 maximum at exact `f = f_xo`, not `0.6436*f_xo`),
    // and require an interior local extremum so band edges (180 Hz / 1000 Hz) cannot false-trigger.
    let cycles: Vec<f64> = freqs_hz
        .iter()
        .zip(low_mid_gd_ms.iter())
        .map(|(&f, &gd)| (gd - hi_baseline).max(0.0) * (f / 1_000.0))
        .collect();

    let mut best: Option<(usize, f64)> = None;
    for i in 1..(freqs_hz.len().saturating_sub(1)) {
        let f = freqs_hz[i];
        if !(180.0..=1_000.0).contains(&f) {
            continue;
        }
        // Strictly interior to the search band so boundary slopes don't latch on 180/1000 Hz.
        if freqs_hz[i - 1] < 180.0 || freqs_hz[i + 1] > 1_000.0 {
            continue;
        }
        let gd = low_mid_gd_ms[i];
        let prominence = gd - hi_baseline;
        let is_local_max = cycles[i] >= cycles[i - 1]
            && cycles[i] >= cycles[i + 1]
            && (cycles[i] > cycles[i - 1] || cycles[i] > cycles[i + 1]);
        // Reject extreme >10 ms spikes (room reflection nulls).
        if is_local_max && (0.65..=10.0).contains(&gd) && prominence >= 0.45 {
            let score = cycles[i];
            if best.is_none_or(|(_, bs)| score > bs) {
                best = Some((i, score));
            }
        }
    }
    match best {
        Some((idx, _)) => (Some(freqs_hz[idx]), Some(low_mid_gd_ms[idx])),
        None => (None, None),
    }
}

/// Build smooth bandwidth-limited all-pass phase correction automatically covering BOTH crossovers
/// on a detected 3-way speaker (or the single crossover on a 2-way speaker), preserving exact unity
/// magnitude everywhere and exact 0.0 rad ultrasonic phase (C7).
pub fn build_topology_phase_correction(
    phase: &PhaseAnalysis,
    fallback_xo_hz: f64,
    window_oct: f64,
    strength: f64,
    bulk_delay_s: f64,
    max_corr_hz: f64,
) -> Result<Vec<f64>, String> {
    build_topology_phase_correction_with_options(
        phase,
        fallback_xo_hz,
        window_oct,
        strength,
        bulk_delay_s,
        max_corr_hz,
        DEFAULT_PHASE_MIN_COHERENCE,
        true,
        DEFAULT_EXCESS_PHASE_WINDOW_CYCLES,
    )
}

/// Build smooth bandwidth-limited all-pass phase correction with explicit coherence gating,
/// excess-GD audibility gating, and frequency-dependent pre-response cycle budget (`FIR-10`).
#[allow(clippy::too_many_arguments)]
pub fn build_topology_phase_correction_with_options(
    phase: &PhaseAnalysis,
    fallback_xo_hz: f64,
    window_oct: f64,
    strength: f64,
    bulk_delay_s: f64,
    max_corr_hz: f64,
    min_coherence: f64,
    audibility_gate: bool,
    window_cycles: f64,
) -> Result<Vec<f64>, String> {
    match &phase.topology {
        SpeakerTopology::ThreeWay {
            low_mid_crossover_hz,
            mid_high_crossover_hz,
            ..
        } => {
            // Smooth mid-high crossover using tight direct-sound excess GD, plus gentle low-mid
            // crossover smoothing (capped strictly inside bulk_delay_s so C5 pre-ringing stays clean!).
            let hi_cfg = CrossoverPhaseConfig {
                crossover_hz: *mid_high_crossover_hz,
                window_oct,
                strength,
                bulk_delay_s: bulk_delay_s * 0.45,
                max_corr_hz,
                min_coherence,
                audibility_gate,
                window_cycles,
            };
            let hi_corr = build_crossover_phase_correction_raw(phase, &hi_cfg)?;

            let mut lm_phase = phase.clone();
            lm_phase.excess_gd_ms = phase.low_mid_excess_gd_ms.clone();
            let lm_cfg = CrossoverPhaseConfig {
                crossover_hz: *low_mid_crossover_hz,
                window_oct: (window_oct * 0.85).clamp(1.5, 2.25),
                strength: (strength * 0.75).clamp(0.0, 1.0),
                bulk_delay_s: bulk_delay_s * 0.45,
                max_corr_hz: (*mid_high_crossover_hz * 0.75).min(max_corr_hz),
                min_coherence,
                audibility_gate,
                window_cycles,
            };
            let lm_corr = build_crossover_phase_correction_raw(&lm_phase, &lm_cfg)?;
            let mut combined: Vec<f64> = hi_corr
                .iter()
                .zip(lm_corr.iter())
                .map(|(&a, &b)| a + b)
                .collect();
            align_dc_phase_to_pi(
                &phase.freqs_hz,
                &mut combined,
                *low_mid_crossover_hz,
                0.5 * lm_cfg.window_oct,
            );
            Ok(combined)
        }
        SpeakerTopology::TwoWay { crossover_hz, .. } => {
            let cfg = CrossoverPhaseConfig {
                crossover_hz: *crossover_hz,
                window_oct,
                strength,
                bulk_delay_s,
                max_corr_hz,
                min_coherence,
                audibility_gate,
                window_cycles,
            };
            build_crossover_phase_correction(phase, &cfg)
        }
        SpeakerTopology::FullRangeOrUnknown => {
            let cfg = CrossoverPhaseConfig {
                crossover_hz: fallback_xo_hz,
                window_oct,
                strength,
                bulk_delay_s,
                max_corr_hz,
                min_coherence,
                audibility_gate,
                window_cycles,
            };
            build_crossover_phase_correction(phase, &cfg)
        }
    }
}

/// Detect the shared speaker crossover frequency across Left & Right channels (`400 Hz – 6,000 Hz`).
/// Averaging L & R excess group delay suppresses uncorrelated room reflections while reinforcing
/// the speaker's true spatially invariant crossover group-delay peak.
pub fn detect_shared_crossover_hz(
    left: Option<&PhaseAnalysis>,
    right: Option<&PhaseAnalysis>,
) -> Option<(f64, f64)> {
    match (left, right) {
        (Some(l), Some(r)) if l.freqs_hz.len() == r.freqs_hz.len() => {
            let avg_gd: Vec<f64> = l
                .excess_gd_ms
                .iter()
                .zip(r.excess_gd_ms.iter())
                .map(|(&a, &b)| 0.5 * (a + b))
                .collect();
            let avg_ph: Vec<f64> = l
                .excess_phase_rad
                .iter()
                .zip(r.excess_phase_rad.iter())
                .map(|(&a, &b)| 0.5 * (a + b))
                .collect();
            let (f_xo, gd, _) = detect_crossover_from_curves(&l.freqs_hz, &avg_gd, &avg_ph);
            f_xo.zip(gd)
        }
        (Some(p), None) | (None, Some(p)) => p.detected_crossover_hz.zip(p.crossover_excess_gd_ms),
        _ => None,
    }
}

fn detect_crossover_from_curves(
    freqs_hz: &[f64],
    excess_gd_ms: &[f64],
    excess_phase_rad: &[f64],
) -> (Option<f64>, Option<f64>, Option<f64>) {
    // Search standard 2-way/3-way mid-high tweeter crossover band [1,000 Hz .. 6,000 Hz] first
    // (so a strong 3-way 300-900 Hz woofer/mid crossover never shadows the 1.5-4 kHz tweeter XO!),
    // falling back to [400 Hz .. 1,000 Hz] only if no tweeter crossover signature exists.
    // Mathematical identity: for an LR4 crossover all-pass, dimensionless excess cycles
    // `f * excess_gd(f)` has its exact local maximum at `f = f_xo`! Prefer interior local maxima
    // of `cycles(f)` in [1,000..6,000 Hz] so the upper tail of a 3-way 300-800 Hz crossover at
    // 1,000 Hz can never beat the genuine tweeter crossover peak at 1.5-4 kHz.
    let cycles: Vec<f64> = freqs_hz
        .iter()
        .zip(excess_gd_ms.iter())
        .map(|(&f, &gd)| gd * (f / 1_000.0))
        .collect();

    let search_band = |f_lo: f64, f_hi: f64| -> Option<(usize, f64)> {
        let mut best_local: Option<(usize, f64)> = None;
        for i in 1..(freqs_hz.len().saturating_sub(1)) {
            let f = freqs_hz[i];
            if !(f_lo..=f_hi).contains(&f) {
                continue;
            }
            // M7(b): Require a true interior local maximum of `cycles` inside `(f_lo, f_hi)` so
            // monotonic slopes never trigger false crossovers on the search boundary (e.g. 6 kHz).
            if freqs_hz[i - 1] < f_lo || freqs_hz[i + 1] > f_hi {
                continue;
            }
            let gd = excess_gd_ms[i];
            if gd < 0.06 {
                continue;
            }
            let score = cycles[i];
            let is_local_max = cycles[i] >= cycles[i - 1]
                && cycles[i] >= cycles[i + 1]
                && (cycles[i] > cycles[i - 1] || cycles[i] > cycles[i + 1]);
            if is_local_max && best_local.is_none_or(|(_, bs)| score > bs) {
                best_local = Some((i, score));
            }
        }
        best_local
    };

    let best = search_band(1_000.0, 6_000.0).or_else(|| search_band(400.0, 1_000.0));
    let Some((idx, _)) = best else {
        return (None, None, None);
    };
    let f_xo = freqs_hz[idx];
    let gd_ms = excess_gd_ms[idx];

    // Measure unwrapped excess phase span across [f_xo / 2 .. f_xo * 2].
    let i_lo = freqs_hz
        .iter()
        .position(|&f| f >= (f_xo * 0.5).max(freqs_hz[0]))
        .unwrap_or(0);
    let i_hi = freqs_hz
        .iter()
        .rposition(|&f| f <= (f_xo * 2.0).min(freqs_hz[freqs_hz.len() - 1]))
        .unwrap_or(freqs_hz.len() - 1);
    let span_deg = (excess_phase_rad[i_hi] - excess_phase_rad[i_lo]).abs() * (180.0 / PI);
    (Some(f_xo), Some(gd_ms), Some(span_deg))
}

/// Build a smooth, bandwidth-limited, zero-wrap excess-phase linearization curve `phase_corr_rad`
/// centered on `cfg.crossover_hz` so applying `exp(j * phase_corr_rad)` flattens crossover excess
/// group delay without disturbing ultrasonic phase (C7) or introducing sharp room-reflection artifacts.
pub fn build_crossover_phase_correction(
    phase: &PhaseAnalysis,
    cfg: &CrossoverPhaseConfig,
) -> Result<Vec<f64>, String> {
    let mut phase_corr_rad = build_crossover_phase_correction_raw(phase, cfg)?;
    align_dc_phase_to_pi(
        &phase.freqs_hz,
        &mut phase_corr_rad,
        cfg.crossover_hz,
        0.5 * cfg.window_oct,
    );
    Ok(phase_corr_rad)
}

fn build_crossover_phase_correction_raw(
    phase: &PhaseAnalysis,
    cfg: &CrossoverPhaseConfig,
) -> Result<Vec<f64>, String> {
    if !cfg.crossover_hz.is_finite() || cfg.crossover_hz <= 20.0 {
        return Err(format!("invalid crossover_hz={}", cfg.crossover_hz));
    }
    if !cfg.window_oct.is_finite() || cfg.window_oct <= 0.25 || cfg.window_oct > 6.0 {
        return Err(format!("invalid window_oct={}", cfg.window_oct));
    }
    if !cfg.strength.is_finite() || !(0.0..=1.0).contains(&cfg.strength) {
        return Err(format!("invalid phase strength={}", cfg.strength));
    }
    if !cfg.min_coherence.is_finite() || cfg.min_coherence <= 0.0 || cfg.min_coherence > 1.0 {
        return Err(format!("invalid phase min_coherence={}", cfg.min_coherence));
    }
    if !cfg.window_cycles.is_finite() || !(2.0..=12.0).contains(&cfg.window_cycles) {
        return Err(format!("invalid phase window_cycles={}", cfg.window_cycles));
    }
    let freqs = &phase.freqs_hz;
    let n = freqs.len();
    if n < 4 || phase.excess_phase_rad.len() != n {
        return Err("phase analysis grid length mismatch".to_string());
    }

    // 1. Compute 1/3-octave smoothed excess group delay (ms) — linear Hann smoothing on linear ms values!
    let smooth_gd_ms = smooth_db_hann(freqs, &phase.excess_gd_ms, 1.0 / 3.0);

    // 2. Window the excess group delay smoothly around `crossover_hz` with a raised-cosine window
    //    spanning `window_oct` octaves, clamped so causal negative delay never exceeds 65% of
    //    `bulk_delay_s` or the DRC frequency-dependent pre-response window, weighted by cross-seat
    //    circular coherence (`rho > min_coherence`) and Blauert–Laws audibility gating (`FIR-10`).
    let half_w = 0.5 * cfg.window_oct;
    let flat_half = 0.25 * cfg.window_oct;
    let log2_xo = cfg.crossover_hz.log2();
    let max_gd_ms = (cfg.bulk_delay_s * 1_000.0 * 0.65).max(0.1);
    let has_coherence = phase.seat_coherence.len() == n;

    let mut corr_gd_ms = vec![0.0_f64; n];
    for (i, &f) in freqs.iter().enumerate() {
        if f > cfg.max_corr_hz {
            continue;
        }
        let d_oct = (f.log2() - log2_xo).abs();
        let w = if d_oct <= flat_half {
            1.0
        } else if d_oct >= half_w {
            0.0
        } else {
            let t = ((d_oct - flat_half) / (half_w - flat_half)).clamp(0.0, 1.0);
            0.5 * (1.0 + (PI * t).cos())
        };
        // Smooth upper taper approaching `max_corr_hz` so ultrasonic phase is strictly 0.0 rad (C7).
        let hi_taper = if f > cfg.max_corr_hz * 0.85 {
            let t = ((f - cfg.max_corr_hz * 0.85) / (cfg.max_corr_hz * 0.15)).clamp(0.0, 1.0);
            0.5 * (1.0 + (PI * t).cos())
        } else {
            1.0
        };
        let coh_w = if has_coherence {
            coherence_weight(phase.seat_coherence[i], cfg.min_coherence)
        } else {
            1.0
        };
        let aud_w = if cfg.audibility_gate {
            audibility_gate_weight(smooth_gd_ms[i].abs(), f)
        } else {
            1.0
        };
        let f_max_gd_ms =
            max_gd_ms.min(excess_phase_pre_window_s(f, cfg.window_cycles) * 1_000.0 * 0.60);
        // Only cancel positive (lagging) speaker crossover group delay (never add negative lag!).
        let target_cancel_ms = smooth_gd_ms[i].clamp(-f_max_gd_ms * 0.5, f_max_gd_ms);
        corr_gd_ms[i] = -cfg.strength * w * hi_taper * coh_w * aud_w * target_cancel_ms;
    }

    // 3. Integrate `d(phi_corr)/d(omega) = -corr_gd` BACKWARD from `max_corr_hz` down to `20 Hz`
    //    so `phase_corr_rad == 0.0` identically across the entire ultrasonic band (C7) and transitions
    //    with C1-smooth derivative right through the crossover!
    let mut phase_corr_rad = vec![0.0_f64; n];
    for i in (0..(n - 1)).rev() {
        let d_omega = 2.0 * PI * (freqs[i + 1] - freqs[i]);
        let avg_gd_s = 0.5 * (corr_gd_ms[i] + corr_gd_ms[i + 1]) * 1e-3;
        // phi(w + dw) - phi(w) = -gd * dw  =>  phi(w) = phi(w + dw) + gd * dw
        phase_corr_rad[i] = phase_corr_rad[i + 1] + avg_gd_s * d_omega;
    }

    Ok(phase_corr_rad)
}

fn align_dc_phase_to_pi(
    freqs: &[f64],
    phase_corr_rad: &mut [f64],
    min_crossover_hz: f64,
    half_window_oct: f64,
) {
    // Keep DC (k=0) strictly real (phase = integer multiple of pi). When uniform scaling by a
    // factor in `0.60..=1.25` reaches a non-zero multiple of pi, gently scale the whole phase
    // curve to hit it cleanly without introducing a localized LF cosine ramp (which would inject
    // pre-ringing).
    let low_phase = phase_corr_rad[0];
    let nearest_pi = (low_phase / PI).round() * PI;
    if low_phase.abs() > 1e-6 {
        let candidates = [nearest_pi, (low_phase / PI).trunc() * PI];
        for target_pi in candidates {
            if target_pi.abs() >= PI - 1e-6 {
                let scale = target_pi / low_phase;
                if (0.60..=1.25).contains(&scale) {
                    for p in phase_corr_rad.iter_mut() {
                        *p *= scale;
                    }
                    return;
                }
            }
        }
    }
    let dc_residual = low_phase - nearest_pi;
    if dc_residual.abs() > 1e-6 {
        let ramp_hi = (min_crossover_hz / 2.0_f64.powf(half_window_oct)).max(120.0);
        let ramp_lo = (ramp_hi * 0.25).max(60.0);
        let log_span = (ramp_hi / ramp_lo).ln().max(1e-6);
        for (i, &f) in freqs.iter().enumerate() {
            if f <= ramp_lo {
                phase_corr_rad[i] -= dc_residual;
            } else if f < ramp_hi {
                let t = ((ramp_hi / f).ln() / log_span).clamp(0.0, 1.0);
                let w = 0.5 * (1.0 - (PI * t).cos());
                phase_corr_rad[i] -= dc_residual * w;
            }
        }
    }
}

/// Unwrap a phase sequence in radians so consecutive jumps lie within `[-pi, +pi]`.
pub fn unwrap_phase(raw_rad: &[f64]) -> Vec<f64> {
    if raw_rad.is_empty() {
        return Vec::new();
    }
    let mut out = vec![0.0_f64; raw_rad.len()];
    out[0] = raw_rad[0];
    let two_pi = 2.0 * PI;
    for i in 1..raw_rad.len() {
        let mut d = raw_rad[i] - raw_rad[i - 1];
        while d > PI {
            d -= two_pi;
        }
        while d < -PI {
            d += two_pi;
        }
        out[i] = out[i - 1] + d;
    }
    out
}

/// Central-difference group delay `-d(phi)/d(omega)` in milliseconds on a strictly increasing frequency grid.
pub fn phase_to_group_delay_ms(freqs_hz: &[f64], unwrapped_phase_rad: &[f64]) -> Vec<f64> {
    let n = freqs_hz.len().min(unwrapped_phase_rad.len());
    if n < 2 {
        return vec![0.0; n];
    }
    let mut gd_ms = vec![0.0_f64; n];
    for (i, slot) in gd_ms.iter_mut().enumerate() {
        let (i0, i1) = if i == 0 {
            (0, 1)
        } else if i == n - 1 {
            (n - 2, n - 1)
        } else {
            (i - 1, i + 1)
        };
        let d_omega = 2.0 * PI * (freqs_hz[i1] - freqs_hz[i0]);
        if d_omega.abs() > 1e-12 {
            let d_phi = unwrapped_phase_rad[i1] - unwrapped_phase_rad[i0];
            let gd_s = -d_phi / d_omega;
            *slot = if gd_s.is_finite() {
                gd_s * 1_000.0
            } else {
                0.0
            };
        }
    }
    gd_ms
}
