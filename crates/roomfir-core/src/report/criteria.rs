// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Acceptance criteria evaluator (C1–C7) measured directly on the realized synthesized FIRs
//! (Review #1 Gap 1) plus 1/3-octave boost-map reporting (ULTIMATE §8.2).

use realfft::RealFftPlanner;
use realfft::num_complex::Complex;
use serde::{Deserialize, Serialize};

use crate::analysis::decay::{DEFAULT_NARROWBAND_REL_BW, median_narrowband_t20_s};
use crate::analysis::mag_to_db;
use crate::analysis::smoothing::{smooth_fractional_octave, smooth_psychoacoustic_holder};
use crate::analysis::spatial::spatial_power_average;
use crate::config::RoomfirConfig;
use crate::design::align::DelaySource;
use crate::design::distortion_budget::{distortion_order_limit_dbc, predicted_harmonic_dbc};
use crate::design::kirkeby::{
    KirkebyConfig, apply_subsonic_hpf_4th_order, broadband_cut_offset_db,
    design_kirkeby_magnitude_with_modal, max_cut_envelope_db, slope_limit_db_per_oct,
    subsonic_hpf4_db,
};
use crate::design::modal::{ModalEqConfig, design_modal_eq};
use crate::design::null_guard::{NullGuardConfig, build_null_guard};
use crate::design::synthesize::SynthesizedStereoFilter;
use crate::design::{ChannelAnalysis, DesignResult, SeatIr};
use crate::report::acoustic_verify::{AcousticCriteriaSummary, AcousticVerificationReport};
use crate::target::AdaptiveTarget;

/// Approximate Schroeder transition frequency separating modal bass from direct-sound mids (Hz).
pub const DEFAULT_SCHROEDER_HZ: f64 = 250.0;
/// Maximum allowed filter self-ringing duration (cycles to `-40 dB` envelope, `FIR-13`, §5.8).
pub const DEFAULT_MAX_SELF_RING_CYCLES: f64 = 35.0;
/// Maximum allowed leave-one-seat-out p95 generalization gap in `20..250 Hz` (`FIR-13`, §9).
pub const DEFAULT_LOO_MAX_GAP_DB: f64 = 1.5;
/// Numerical epsilon (dB/oct) allowed above the Lipschitz slope limit `S(f)` (`FIR-13`, §5.8).
pub const SLOPE_GATE_EPS_DB_PER_OCT: f64 = 0.05;

/// Perceptually weighted C1 error tolerance (dB) by frequency band (`FIR-13`, §5.8):
/// `±3.0 dB` (`20–60 Hz`), `±2.0 dB` (`60–250 Hz`), `±1.5 dB` (`250 Hz–5 kHz`), `±2.0 dB` (`>5 kHz`).
pub fn c1_tolerance_db(freq_hz: f64) -> f64 {
    if freq_hz < 60.0 {
        3.0
    } else if freq_hz < DEFAULT_SCHROEDER_HZ {
        2.0
    } else if freq_hz < 5_000.0 {
        1.5
    } else {
        2.0
    }
}

/// Pass/fail status and diagnostic value for a single acceptance criterion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CriterionCheck {
    pub id: String,
    pub passed: bool,
    pub summary: String,
}

/// Per-1/3-octave band gain summary on the realized filter (ULTIMATE §8.2 boost map).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BandGainEntry {
    pub band_hz: f64,
    pub left_db: f64,
    pub right_db: f64,
    pub max_boost_db: f64,
}

/// Per-1/3-octave-band pre-ringing gate diagnostic result (`FIR-9`, §7.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreRingingGateResult {
    pub passed: bool,
    /// Maximum over all bands `b` and `t < 0` of `(E_b(t) - E_b(0)) + M(t)` (dB); `<= 0.0` passes.
    pub worst_excess_db: f64,
    /// Relative band energy `E_b(t) - E_b(0)` (dB) at the worst point (`-300.0` if zero pre-energy).
    pub worst_rel_db: f64,
    /// Center frequency (Hz) of the band with `worst_excess_db`.
    pub worst_band_hz: f64,
    /// Time before main arrival (ms, `<= 0.0`) of the worst point.
    pub worst_time_ms: f64,
    /// Backward-masking margin `M(|t|)` (dB) at `worst_time_ms`.
    pub worst_mask_db: f64,
}

/// Aggregated C5 pre-ringing gate summary embedded on [`CriteriaReport`] (`FIR-9`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreRingingGateSummary {
    pub passed: bool,
    pub worst_excess_db: f64,
    pub worst_rel_db: f64,
    pub worst_band_hz: f64,
    pub worst_time_ms: f64,
    pub worst_mask_db: f64,
    pub worst_source: String,
    /// Full-window worst excess on realized `352.8 kHz` and `384 kHz` FIRs alone (dB).
    pub fir_worst_excess_db: f64,
    /// Full-window worst excess on `filter ⊗ measured IR` across all seats (dB; `None` if FR-only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat_conv_worst_excess_db: Option<f64>,
    /// Total number of seat IRs evaluated (`left + right`).
    pub seats_evaluated: usize,
}

/// Dynamic-range headroom cost `max(G_c, 0)` and distortion budget summary (`FIR-8`, §8.6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeadroomReport {
    pub left_cost_db: f64,
    pub right_cost_db: f64,
    pub realized_cost_db: f64,
    pub listening_level_db_spl: Option<f64>,
    pub left_sweep_ref_spl_db: Option<f64>,
    pub right_sweep_ref_spl_db: Option<f64>,
    pub level_scaling_applied: bool,
    pub distortion_seats_left: usize,
    pub distortion_seats_right: usize,
    pub distortion_capped_bins: usize,
    pub excursion_capped_bins: usize,
    /// Worst predicted `Hn_dBc'(f) - L_n` across channels, bins, and valid orders (`None` if no data).
    pub worst_predicted_margin_db: Option<f64>,
}

/// Perceptually weighted C1 band errors and worst tolerance excess (`FIR-13`, §5.8).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct C1WeightedSummary {
    pub band_20_60_max_err_db: f64,
    pub band_60_250_max_err_db: f64,
    pub band_250_5k_max_err_db: f64,
    pub band_5k_20k_max_err_db: f64,
    pub worst_excess_db: f64,
    pub worst_freq_hz: f64,
}

/// Per-channel in-sample vs leave-one-seat-out (LOO) generalization metrics (`FIR-13`, §5.8/§9).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LooChannelMetrics {
    pub seats: usize,
    pub in_sample_mean_20_250_db: f64,
    pub in_sample_p95_20_250_db: f64,
    pub loo_mean_20_250_db: f64,
    pub loo_p95_20_250_db: f64,
    pub generalization_gap_20_250_db: f64,
    pub in_sample_p95_250_2k_db: f64,
    pub loo_p95_250_2k_db: f64,
    pub in_sample_mean_2k_20k_db: f64,
    pub loo_mean_2k_20k_db: f64,
}

/// Held-out seat leave-one-seat-out (LOO) generalization summary (`FIR-13`, §5.8/§9).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LooGeneralizationReport {
    pub passed: bool,
    pub worst_gap_20_250_db: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<LooChannelMetrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right: Option<LooChannelMetrics>,
}

/// Free-form residual Lipschitz slope gate summary (`FIR-13`, §5.8).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlopeGateSummary {
    pub passed: bool,
    pub max_freeform_slope_db_per_oct: f64,
    pub worst_excess_db_per_oct: f64,
    pub worst_freq_hz: f64,
    pub bins_above_limit: usize,
}

/// Per-mode narrowband Schroeder `T20` decay gate check (`FIR-13`, §5.8).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModalDecayModeCheck {
    pub channel: String,
    pub freq_hz: f64,
    pub before_t20_s: f64,
    pub after_t20_s: f64,
    pub limit_s: f64,
    pub passed: bool,
}

/// Aggregated modal decay gate summary across treated modes (`FIR-13`, §5.8).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModalDecayGateSummary {
    pub passed: bool,
    pub modes_evaluated: usize,
    pub worst_excess_s: f64,
    pub modes: Vec<ModalDecayModeCheck>,
}

/// Per-1/3-octave filter self-ringing gate summary (`-40 dB` envelope decay in cycles, `FIR-13`, §5.8).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelfRingingGateSummary {
    pub passed: bool,
    pub max_allowed_cycles: f64,
    pub worst_ring_cycles: f64,
    pub worst_ring_ms: f64,
    pub worst_band_hz: f64,
    pub worst_source: String,
}

/// Complete C1–C7 evaluation report computed on BOTH realized 352.8 kHz & 384 kHz FIRs (RC2/RC5/RC6/RC13/RC14).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CriteriaReport {
    pub c1_above_schroeder_max_err_db: f64,
    pub c1_below_schroeder_max_err_db: f64,
    /// Number of in-band bins limited by boost/cut caps or C4 null guards (reported explicitly, RC2).
    pub c1_limited_or_guarded_bins: usize,
    /// Perceptually weighted C1 band errors and worst excess (`FIR-13`, §5.8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub c1_weighted: Option<C1WeightedSummary>,
    /// Worst-case over frequency of mean per-position 1/6-oct error across listening seats (RC5).
    pub c2_spatial_max_err_db: f64,
    pub c3_realized_max_boost_db: f64,
    pub c3_below_lf_max_boost_db: f64,
    pub c4_null_max_boost_db: f64,
    pub c4_null_worst_extra_cut_db: f64,
    /// Measured pre-peak energy ratio (dB) before folded causal onset on realized FIRs (RC6).
    pub c5_pre_ringing_db: f64,
    /// Detailed per-1/3-octave pre-ringing gate summary over realized FIRs and `filter ⊗ seat IR` (`FIR-9`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub c5_prering_gate: Option<PreRingingGateSummary>,
    /// Dynamic-range headroom cost `max(G_c, 0)` and distortion budget summary (`FIR-8`, §8.6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headroom: Option<HeadroomReport>,
    /// Held-out seat leave-one-seat-out (LOO) generalization summary (`FIR-13`, §5.8/§9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loo: Option<LooGeneralizationReport>,
    /// Free-form residual Lipschitz slope gate summary (`FIR-13`, §5.8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slope_gate: Option<SlopeGateSummary>,
    /// Modal decay gate summary across treated modes (`FIR-13`, §5.8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modal_decay_gate: Option<ModalDecayGateSummary>,
    /// Filter self-ringing gate summary (`-40 dB` within `max_allowed_cycles`, `FIR-13`, §5.8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_ringing_gate: Option<SelfRingingGateSummary>,
    pub c6_lr_max_diff_db: f64,
    /// Realized L/R peak arrival error in samples at 8fS relative to target folded delay (RC6).
    pub c6_delay_err_samples: f64,
    pub c6_delay_source: String,
    pub c7_ultrasonic_max_dev_352800_db: f64,
    pub c7_ultrasonic_max_dev_384000_db: f64,
    /// Worst-case tail truncation + taper energy ratio across both rates (dB, DS3).
    pub truncation_error_db: f64,
    pub checks: Vec<CriterionCheck>,
    pub all_passed: bool,
    pub boost_map: Vec<BandGainEntry>,
    /// Optional closed-loop acoustic self-verification results (real C8, acoustic C5/C6, and C9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acoustic_verification: Option<AcousticCriteriaSummary>,
}

impl CriteriaReport {
    /// Fold a closed-loop [`AcousticVerificationReport`] into this [`CriteriaReport`], adding real
    /// `C8`, acoustic `C5`, acoustic `C6`, and aggregate `C9` checks and updating `all_passed`.
    pub fn with_acoustic_verification(&self, acoustic: &AcousticVerificationReport) -> Self {
        let mut out = self.clone();
        out.acoustic_verification = Some(acoustic.to_criteria_summary());
        for c in &acoustic.checks {
            if matches!(
                c.id.as_str(),
                "T1" | "T2/C8" | "T4/C5" | "T6/C6" | "T8" | "T9" | "C9"
            ) {
                out.checks.push(c.clone());
            }
        }
        out.all_passed = out.all_passed && acoustic.c9_passed;
        out
    }
}

/// Standard ISO 1/3-octave center frequencies (20 Hz – 20 kHz, 31 bands).
pub const ISO_THIRD_OCTAVE_HZ: [f64; 31] = [
    20.0, 25.0, 31.5, 40.0, 50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0,
    500.0, 630.0, 800.0, 1_000.0, 1_250.0, 1_600.0, 2_000.0, 2_500.0, 3_150.0, 4_000.0, 5_000.0,
    6_300.0, 8_000.0, 10_000.0, 12_500.0, 16_000.0, 20_000.0,
];

/// Evaluate the realized transfer magnitude (in dB) of an `8fS` FIR filter on `freqs_hz`.
pub fn realized_response_db_on_grid(
    ir: &[f64],
    sample_rate_hz: u32,
    freqs_hz: &[f64],
) -> Result<Vec<f64>, String> {
    if ir.is_empty() {
        return Err("cannot evaluate response of empty IR".to_string());
    }
    let fft_len = ir.len().next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let mut buf = vec![0.0_f64; fft_len];
    buf[..ir.len()].copy_from_slice(ir);
    let mut spec = r2c.make_output_vec();
    let mut scratch = r2c.make_scratch_vec();
    r2c.process_with_scratch(&mut buf, &mut spec, &mut scratch)
        .map_err(|e| format!("realized response FFT failed: {e}"))?;

    let bin_hz = f64::from(sample_rate_hz) / (fft_len as f64);
    let max_bin = fft_len / 2;
    let mut out = Vec::with_capacity(freqs_hz.len());
    for &f in freqs_hz {
        let bin_f = (f / bin_hz).clamp(0.0, max_bin as f64);
        let i0 = (bin_f.floor() as usize).min(max_bin);
        let i1 = (i0 + 1).min(max_bin);
        let frac = bin_f - (i0 as f64);
        let m0 = mag_to_db(spec[i0].norm());
        let m1 = mag_to_db(spec[i1].norm());
        out.push(m0 + frac * (m1 - m0));
    }
    Ok(out)
}

/// Evaluate acceptance criteria C1–C7 directly against BOTH realized 352.8 kHz & 384 kHz FIRs,
/// using unsmoothed measured responses (non-tautological C1/C2, RC2/RC5), measured pre-ringing
/// (C5, RC6), measured realized delay error (C6, RC6), and strict 0 dB ultrasonic unity (C7, DS1).
pub fn evaluate_criteria(
    design: &DesignResult,
    cfg: &RoomfirConfig,
) -> Result<CriteriaReport, String> {
    let grid = &design.inspection.grid;
    if grid.len() < 2 {
        return Err(
            "cannot evaluate acceptance criteria on empty/degenerate frequency grid".to_string(),
        );
    }
    let f384 = &design.filter_384000;
    let f352 = &design.filter_352800;

    // Evaluate BOTH 352.8 kHz and 384 kHz realized FIRs (RC14).
    let real_corr_l_384 =
        realized_response_db_on_grid(&f384.left, f384.sample_rate_hz, &grid.freqs_hz)?;
    let real_corr_r_384 =
        realized_response_db_on_grid(&f384.right, f384.sample_rate_hz, &grid.freqs_hz)?;
    let real_corr_l_352 =
        realized_response_db_on_grid(&f352.left, f352.sample_rate_hz, &grid.freqs_hz)?;
    let real_corr_r_352 =
        realized_response_db_on_grid(&f352.right, f352.sample_rate_hz, &grid.freqs_hz)?;

    let tgt_l_oct6 = smooth_fractional_octave(
        &grid.freqs_hz,
        &design.inspection.left_target.target_db,
        1.0 / 6.0,
    )?;
    let tgt_r_oct6 = smooth_fractional_octave(
        &grid.freqs_hz,
        &design.inspection.right_target.target_db,
        1.0 / 6.0,
    )?;
    let tgt_l_oct3 = smooth_fractional_octave(
        &grid.freqs_hz,
        &design.inspection.left_target.target_db,
        1.0 / 3.0,
    )?;
    let tgt_r_oct3 = smooth_fractional_octave(
        &grid.freqs_hz,
        &design.inspection.right_target.target_db,
        1.0 / 3.0,
    )?;

    // Active interior band (where Kirkeby's band_window_weight == 1.0, outside the 0.15-oct edge taper).
    let meas_sr = design
        .inspection
        .left
        .sample_rate_hz
        .or(design.inspection.right.sample_rate_hz)
        .unwrap_or(48_000);
    let trans_factor = 2.0_f64.powf(0.18);
    let eff_hi_base = cfg
        .design
        .corr_max_hz
        .min(0.45 * f64::from(meas_sr))
        .min(grid.freqs_hz[grid.len() - 1]);
    let eff_hi = eff_hi_base / trans_factor;
    let eff_hi_oct3 = eff_hi_base / 2.0_f64.powf(0.45);
    let eff_lo_l = design
        .inspection
        .left_target
        .lf_rolloff_hz
        .max(cfg.design.corr_min_hz.max(grid.freqs_hz[0]) * trans_factor);
    let eff_lo_r = design
        .inspection
        .right_target
        .lf_rolloff_hz
        .max(cfg.design.corr_min_hz.max(grid.freqs_hz[0]) * trans_factor);

    let mut c1_above = 0.0_f64;
    let mut c1_below = 0.0_f64;
    let mut c1_band_20_60 = 0.0_f64;
    let mut c1_band_60_250 = 0.0_f64;
    let mut c1_band_250_5k = 0.0_f64;
    let mut c1_band_5k_20k = 0.0_f64;
    let mut c1_has_bins = false;
    let mut c1_worst_excess_db = f64::NEG_INFINITY;
    let mut c1_worst_freq_hz = 0.0_f64;
    let mut c1_limited_or_guarded_bins = 0usize;
    let mut c1_non_finite = false;
    let mut c2_spatial = 0.0_f64;
    let mut c2_non_finite = false;
    let mut c3_below_lf = 0.0_f64;
    let mut c3_designed_below_lf = 0.0_f64;
    let mut c3_non_finite = false;
    let mut c4_null_boost = 0.0_f64;
    let mut c4_null_extra_cut = 0.0_f64;
    let mut c4_non_finite = false;
    let mut c6_lr_max_diff_db = 0.0_f64;
    let mut c6_non_finite = false;

    for (corr, lf_rolloff) in [
        (
            &design.left_correction,
            design.inspection.left_target.lf_rolloff_hz,
        ),
        (
            &design.right_correction,
            design.inspection.right_target.lf_rolloff_hz,
        ),
    ] {
        for (i, &f) in grid.freqs_hz.iter().enumerate() {
            if f <= lf_rolloff {
                let g = corr.correction_db[i];
                if !g.is_finite() {
                    c3_non_finite = true;
                } else if g > c3_designed_below_lf {
                    c3_designed_below_lf = g;
                }
            }
        }
    }

    for (rate_idx, (real_l, real_r)) in [
        (&real_corr_l_384, &real_corr_r_384),
        (&real_corr_l_352, &real_corr_r_352),
    ]
    .into_iter()
    .enumerate()
    {
        // RC2: Predict from UNSMOOTHED measured response + realized FIR (no shift hack!), then smooth once.
        let raw_pred_l: Vec<f64> = design
            .inspection
            .left
            .spatial
            .power_avg_db
            .iter()
            .zip(real_l.iter())
            .map(|(&m, &c)| m + c)
            .collect();
        let raw_pred_r: Vec<f64> = design
            .inspection
            .right
            .spatial
            .power_avg_db
            .iter()
            .zip(real_r.iter())
            .map(|(&m, &c)| m + c)
            .collect();

        let pred_l_oct6 = smooth_fractional_octave(&grid.freqs_hz, &raw_pred_l, 1.0 / 6.0)?;
        let pred_r_oct6 = smooth_fractional_octave(&grid.freqs_hz, &raw_pred_r, 1.0 / 6.0)?;
        let pred_l_oct3 = smooth_fractional_octave(&grid.freqs_hz, &raw_pred_l, 1.0 / 3.0)?;
        let pred_r_oct3 = smooth_fractional_octave(&grid.freqs_hz, &raw_pred_r, 1.0 / 3.0)?;

        // RC5: Per-position realized predictions (1/6-oct smoothed) for independent multi-position C2.
        let mut pos_preds_l = Vec::with_capacity(design.inspection.left.per_position_raw_db.len());
        for pos_raw in &design.inspection.left.per_position_raw_db {
            let p: Vec<f64> = pos_raw
                .iter()
                .zip(real_l.iter())
                .map(|(&m, &c)| m + c)
                .collect();
            pos_preds_l.push(smooth_fractional_octave(&grid.freqs_hz, &p, 1.0 / 6.0)?);
        }
        let mut pos_preds_r = Vec::with_capacity(design.inspection.right.per_position_raw_db.len());
        for pos_raw in &design.inspection.right.per_position_raw_db {
            let p: Vec<f64> = pos_raw
                .iter()
                .zip(real_r.iter())
                .map(|(&m, &c)| m + c)
                .collect();
            pos_preds_r.push(smooth_fractional_octave(&grid.freqs_hz, &p, 1.0 / 6.0)?);
        }

        let channels = [
            (
                &pred_l_oct6,
                &pred_l_oct3,
                &pos_preds_l,
                &tgt_l_oct6,
                &tgt_l_oct3,
                real_l,
                &design.inspection.left.envelope_mag_db,
                &design.inspection.left_target.target_db,
                &design.inspection.left.null_guard,
                &design.left_correction,
                eff_lo_l,
                design.inspection.left_target.lf_rolloff_hz,
            ),
            (
                &pred_r_oct6,
                &pred_r_oct3,
                &pos_preds_r,
                &tgt_r_oct6,
                &tgt_r_oct3,
                real_r,
                &design.inspection.right.envelope_mag_db,
                &design.inspection.right_target.target_db,
                &design.inspection.right.null_guard,
                &design.right_correction,
                eff_lo_r,
                design.inspection.right_target.lf_rolloff_hz,
            ),
        ];

        for (
            pred6,
            pred3,
            pos_preds,
            tgt6,
            tgt3,
            real_c,
            meas_sm,
            tgt,
            ng,
            corr,
            eff_lo,
            lf_rolloff,
        ) in channels
        {
            let bb_cut =
                broadband_cut_offset_db(&grid.freqs_hz, tgt, meas_sm, cfg.design.max_cut_db);
            for (i, &f) in grid.freqs_hz.iter().enumerate() {
                let c_db = real_c[i];
                let desired = tgt[i] - meas_sm[i];

                if f <= lf_rolloff {
                    if !c_db.is_finite() {
                        c3_non_finite = true;
                    } else if c_db > c3_below_lf {
                        c3_below_lf = c_db;
                    }
                }

                let is_null = ng.is_non_min_phase_null[i] || ng.is_position_null[i];
                if is_null {
                    if !c_db.is_finite() || !desired.is_finite() {
                        c4_non_finite = true;
                    } else {
                        if c_db > c4_null_boost {
                            c4_null_boost = c_db;
                        }
                        let modal_i = corr.modal_notches_db.get(i).copied().unwrap_or(0.0);
                        let expected_floor = (desired - modal_i).min(0.0) + modal_i;
                        let extra_cut = (expected_floor - c_db).max(0.0);
                        if extra_cut > c4_null_extra_cut {
                            c4_null_extra_cut = extra_cut;
                        }
                    }
                    if rate_idx == 0 && f >= eff_lo && f <= eff_hi {
                        c1_limited_or_guarded_bins += 1;
                    }
                    continue;
                }

                let cut_cap = (bb_cut + max_cut_envelope_db(f, cfg.design.max_cut_db))
                    .min(cfg.design.max_cut_db.abs());
                let boost_limited = desired > corr.effective_boost_cap_db[i] - 0.25
                    || desired < -cut_cap + 0.25
                    || ng.null_severity_01[i] > 0.1
                    || (desired > 0.25 && cfg.design.dip_fill < 1.0 - 1e-6);
                if f >= eff_lo && f <= eff_hi {
                    if boost_limited {
                        if rate_idx == 0 {
                            c1_limited_or_guarded_bins += 1;
                        }
                    } else {
                        let err = if f >= DEFAULT_SCHROEDER_HZ {
                            (pred3[i] - tgt3[i]).abs()
                        } else {
                            (pred6[i] - tgt6[i]).abs()
                        };
                        if !err.is_finite() {
                            c1_non_finite = true;
                            c2_non_finite = true;
                        } else if f < DEFAULT_SCHROEDER_HZ || f <= eff_hi_oct3 {
                            c1_has_bins = true;
                            if f < 60.0 {
                                c1_band_20_60 = c1_band_20_60.max(err);
                                c1_below = c1_below.max(err);
                            } else if f < DEFAULT_SCHROEDER_HZ {
                                c1_band_60_250 = c1_band_60_250.max(err);
                                c1_below = c1_below.max(err);
                            } else if f < 5_000.0 {
                                c1_band_250_5k = c1_band_250_5k.max(err);
                                c1_above = c1_above.max(err);
                            } else {
                                c1_band_5k_20k = c1_band_5k_20k.max(err);
                                c1_above = c1_above.max(err);
                            }
                            let excess = err - c1_tolerance_db(f);
                            if excess > c1_worst_excess_db {
                                c1_worst_excess_db = excess;
                                c1_worst_freq_hz = f;
                            }
                        }
                        // C2: spatial robustness across individual positions (or primary when M=1).
                        if pos_preds.len() > 1 {
                            let mean_pos_err = pos_preds
                                .iter()
                                .map(|pp| (pp[i] - tgt6[i]).abs())
                                .sum::<f64>()
                                / (pos_preds.len() as f64);
                            if !mean_pos_err.is_finite() {
                                c2_non_finite = true;
                            } else {
                                c2_spatial = c2_spatial.max(mean_pos_err);
                            }
                        } else if err.is_finite() {
                            c2_spatial = c2_spatial.max((pred6[i] - tgt6[i]).abs());
                        }
                    }
                }
            }
        }

        // C6: 1/3-octave L/R match strictly above the omnidirectional bass band (200 Hz - 10 kHz)
        // on unsmoothed+realized responses; below 100 Hz L/R targets are intentionally independent.
        for (i, &f) in grid.freqs_hz.iter().enumerate() {
            if !(200.0..=10_000.0).contains(&f) {
                continue;
            }
            let capped_l = (design.inspection.left_target.target_db[i]
                - design.inspection.left.envelope_mag_db[i])
                > design.left_correction.effective_boost_cap_db[i] - 0.25;
            let capped_r = (design.inspection.right_target.target_db[i]
                - design.inspection.right.envelope_mag_db[i])
                > design.right_correction.effective_boost_cap_db[i] - 0.25;
            let either_null = design.inspection.left.null_guard.null_severity_01[i] > 0.1
                || design.inspection.right.null_guard.null_severity_01[i] > 0.1;
            let tgt_diff = (design.inspection.left_target.target_db[i]
                - design.inspection.right_target.target_db[i])
                .abs();
            if !capped_l && !capped_r && !either_null && tgt_diff < 0.25 {
                let d = (pred_l_oct3[i] - pred_r_oct3[i]).abs();
                if !d.is_finite() {
                    c6_non_finite = true;
                } else if d > c6_lr_max_diff_db {
                    c6_lr_max_diff_db = d;
                }
            }
        }
    }

    let max_strict = |a: f64, b: f64| -> f64 {
        if !a.is_finite() || !b.is_finite() {
            f64::NAN
        } else {
            a.max(b)
        }
    };

    // C3: exact realized G_c measured by audiophile-player-dsp on both 352.8k & 384k FIRs (no hidden shift, DS1/RC15).
    let c3_realized_max_boost_db = max_strict(
        f352.realized_gains.max_boost_db,
        f384.realized_gains.max_boost_db,
    );

    // C5 (`FIR-9`, §7.3): full-window per-1/3-octave pre-ringing gate E_b(t) <= E_b(0) - M(t)
    // evaluated on BOTH realized 8fS FIRs (352.8k & 384k) AND `filter ⊗ measured IR` across all
    // seats, with zero truncation of the bulk-delay window.
    let onset_352_l = f352.folded_delay_samples.0.round().max(0.0) as usize;
    let onset_352_r = f352.folded_delay_samples.1.round().max(0.0) as usize;
    let onset_384_l = f384.folded_delay_samples.0.round().max(0.0) as usize;
    let onset_384_r = f384.folded_delay_samples.1.round().max(0.0) as usize;

    let fir_specs: [(&str, &[f64], u32, usize); 4] = [
        ("fir_352800_L", &f352.left, f352.sample_rate_hz, onset_352_l),
        (
            "fir_352800_R",
            &f352.right,
            f352.sample_rate_hz,
            onset_352_r,
        ),
        ("fir_384000_L", &f384.left, f384.sample_rate_hz, onset_384_l),
        (
            "fir_384000_R",
            &f384.right,
            f384.sample_rate_hz,
            onset_384_r,
        ),
    ];

    let mut fir_non_finite = false;
    let mut fir_worst_excess_db = f64::NEG_INFINITY;
    let mut fir_full_results = Vec::with_capacity(4);
    let mut fir_far_results = Vec::with_capacity(4);
    for (name, fir, sr, onset) in fir_specs {
        let full = evaluate_prering_gate(fir, sr, onset);
        if !full.worst_excess_db.is_finite() {
            fir_non_finite = true;
        } else {
            fir_worst_excess_db = fir_worst_excess_db.max(full.worst_excess_db);
        }
        fir_full_results.push((name.to_string(), full));
        if cfg.design.crossover_phase_linearize {
            let far = evaluate_prering_gate_min_pre_ms(fir, sr, onset, 5.0);
            if !far.worst_excess_db.is_finite() {
                fir_non_finite = true;
            }
            fir_far_results.push((format!("{name}_far"), far));
        }
    }
    if fir_non_finite {
        fir_worst_excess_db = f64::NAN;
    }

    let mut seat_conv_results: Vec<(String, PreRingingGateResult)> = Vec::new();
    let mut after_irs_l_384: Vec<Vec<f64>> = Vec::new();
    let mut after_irs_r_384: Vec<Vec<f64>> = Vec::new();
    let mut seat_conv_non_finite = false;
    let mut seat_conv_worst_excess_db = f64::NEG_INFINITY;
    let mut seats_evaluated = 0usize;

    let left_sr = design.inspection.left.sample_rate_hz;
    let right_sr = design.inspection.right.sample_rate_hz;
    if let Some(sr) = left_sr
        && !design.inspection.left.per_position_irs.is_empty()
    {
        seats_evaluated += design.inspection.left.per_position_irs.len();
        for (rate_tag, fir, fir_sr, onset_8fs) in [
            (
                "352800",
                f352.left.as_slice(),
                f352.sample_rate_hz,
                onset_352_l,
            ),
            (
                "384000",
                f384.left.as_slice(),
                f384.sample_rate_hz,
                onset_384_l,
            ),
        ] {
            if fir.iter().any(|v| !v.is_finite()) {
                seat_conv_non_finite = true;
                continue;
            }
            let rf = resample_fir_for_seat_conv(fir, fir_sr, sr, onset_8fs)?;
            for seat in &design.inspection.left.per_position_irs {
                if seat.ir.iter().any(|v| !v.is_finite()) {
                    seat_conv_non_finite = true;
                    continue;
                }
                let (conv, exp_onset) = convolve_resampled_fir_with_seat_ir(&rf, seat)?;
                let res = evaluate_prering_gate(&conv, sr, exp_onset);
                if !res.worst_excess_db.is_finite() {
                    seat_conv_non_finite = true;
                } else {
                    seat_conv_worst_excess_db = seat_conv_worst_excess_db.max(res.worst_excess_db);
                }
                if rate_tag == "384000" {
                    let end = (rf.target_shift_samples
                        + seat.ir.len()
                        + (0.25 * f64::from(sr)).round() as usize)
                        .min(conv.len());
                    if end > rf.target_shift_samples {
                        after_irs_l_384.push(conv[rf.target_shift_samples..end].to_vec());
                    }
                }
                seat_conv_results.push((format!("conv_{rate_tag}_L_{}", seat.label), res));
            }
        }
    }
    if let Some(sr) = right_sr
        && !design.inspection.right.per_position_irs.is_empty()
    {
        seats_evaluated += design.inspection.right.per_position_irs.len();
        for (rate_tag, fir, fir_sr, onset_8fs) in [
            (
                "352800",
                f352.right.as_slice(),
                f352.sample_rate_hz,
                onset_352_r,
            ),
            (
                "384000",
                f384.right.as_slice(),
                f384.sample_rate_hz,
                onset_384_r,
            ),
        ] {
            if fir.iter().any(|v| !v.is_finite()) {
                seat_conv_non_finite = true;
                continue;
            }
            let rf = resample_fir_for_seat_conv(fir, fir_sr, sr, onset_8fs)?;
            for seat in &design.inspection.right.per_position_irs {
                if seat.ir.iter().any(|v| !v.is_finite()) {
                    seat_conv_non_finite = true;
                    continue;
                }
                let (conv, exp_onset) = convolve_resampled_fir_with_seat_ir(&rf, seat)?;
                let res = evaluate_prering_gate(&conv, sr, exp_onset);
                if !res.worst_excess_db.is_finite() {
                    seat_conv_non_finite = true;
                } else {
                    seat_conv_worst_excess_db = seat_conv_worst_excess_db.max(res.worst_excess_db);
                }
                if rate_tag == "384000" {
                    let end = (rf.target_shift_samples
                        + seat.ir.len()
                        + (0.25 * f64::from(sr)).round() as usize)
                        .min(conv.len());
                    if end > rf.target_shift_samples {
                        after_irs_r_384.push(conv[rf.target_shift_samples..end].to_vec());
                    }
                }
                seat_conv_results.push((format!("conv_{rate_tag}_R_{}", seat.label), res));
            }
        }
    }
    let seat_conv_opt = if seats_evaluated == 0 {
        None
    } else if seat_conv_non_finite {
        Some(f64::NAN)
    } else {
        Some(seat_conv_worst_excess_db)
    };

    let c5_broadband_non_finite;
    let c5_broadband_db = if !cfg.design.crossover_phase_linearize {
        let vals = [
            measure_pre_ringing_db(&f352.left, onset_352_l),
            measure_pre_ringing_db(&f352.right, onset_352_r),
            measure_pre_ringing_db(&f384.left, onset_384_l),
            measure_pre_ringing_db(&f384.right, onset_384_r),
        ];
        c5_broadband_non_finite = vals.iter().any(|v| !v.is_finite());
        if c5_broadband_non_finite {
            f64::NAN
        } else {
            vals.into_iter().fold(f64::NEG_INFINITY, f64::max)
        }
    } else {
        c5_broadband_non_finite = false;
        f64::NEG_INFINITY
    };

    let use_seat_plus_far_fir = cfg.design.crossover_phase_linearize && seats_evaluated > 0;
    let mut gated_evals: Vec<(String, PreRingingGateResult)> = Vec::new();
    if use_seat_plus_far_fir {
        gated_evals.extend(seat_conv_results);
        gated_evals.extend(fir_far_results);
    } else {
        gated_evals.extend(fir_full_results);
        gated_evals.extend(seat_conv_results);
    }

    let gate_any_non_finite = fir_non_finite
        || seat_conv_non_finite
        || gated_evals
            .iter()
            .any(|(_, r)| !r.worst_excess_db.is_finite());
    let (worst_source, worst_gate) = if gate_any_non_finite {
        let bad_src = gated_evals
            .iter()
            .find(|(_, r)| !r.worst_excess_db.is_finite())
            .map(|(s, _)| s.clone())
            .unwrap_or_else(|| "fir".to_string());
        (
            bad_src,
            PreRingingGateResult {
                passed: false,
                worst_excess_db: f64::NAN,
                worst_rel_db: f64::NAN,
                worst_band_hz: 0.0,
                worst_time_ms: 0.0,
                worst_mask_db: 0.0,
            },
        )
    } else {
        gated_evals
            .into_iter()
            .max_by(|(_, a), (_, b)| a.worst_excess_db.total_cmp(&b.worst_excess_db))
            .unwrap_or_else(|| {
                (
                    "none".to_string(),
                    PreRingingGateResult {
                        passed: true,
                        worst_excess_db: -260.0,
                        worst_rel_db: -300.0,
                        worst_band_hz: 1_000.0,
                        worst_time_ms: -5.0,
                        worst_mask_db: 40.0,
                    },
                )
            })
    };

    let c5_pre_ringing_db = if gate_any_non_finite || c5_broadband_non_finite {
        f64::NAN
    } else {
        worst_gate.worst_rel_db
    };

    // C6: measure actual realized L/R arrival delay alignment error at 8fS (RC6).
    let c6_delay_err_samples = max_strict(
        measure_delay_err_samples(f352),
        measure_delay_err_samples(f384),
    );

    let c6_delay_source = match design.inspection.alignment.delay_source {
        DelaySource::TimingReference => "timing_reference".to_string(),
        DelaySource::UserOverride => "user_override".to_string(),
        DelaySource::UnreferencedSkipped => "unreferenced_skipped".to_string(),
    };

    let truncation_error_db = max_strict(f352.truncation_error_db, f384.truncation_error_db);

    if !c1_has_bins {
        c1_worst_excess_db = 0.0;
    }
    let c1_pass = !c1_non_finite && c1_worst_excess_db <= 0.0;
    let c1_weighted = C1WeightedSummary {
        band_20_60_max_err_db: c1_band_20_60,
        band_60_250_max_err_db: c1_band_60_250,
        band_250_5k_max_err_db: c1_band_250_5k,
        band_5k_20k_max_err_db: c1_band_5k_20k,
        worst_excess_db: if c1_non_finite {
            f64::NAN
        } else {
            c1_worst_excess_db
        },
        worst_freq_hz: c1_worst_freq_hz,
    };
    let c2_pass = !c2_non_finite && c2_spatial <= 2.0;
    let c3_lf_tol = 0.25;
    let c3_designed_lf_ok = !cfg.target.respect_lf_rolloff || c3_designed_below_lf <= 1e-6;
    let c3_pass = !c3_non_finite
        && c3_realized_max_boost_db.is_finite()
        && c3_realized_max_boost_db <= cfg.design.max_boost_db + 0.05
        && c3_below_lf <= c3_lf_tol
        && c3_designed_lf_ok;
    let c4_pass = !c4_non_finite && c4_null_boost <= 0.25 && c4_null_extra_cut <= 0.5;
    let c5_gate_pass = !gate_any_non_finite && worst_gate.worst_excess_db <= 0.0;
    let c5_pass = if cfg.design.crossover_phase_linearize {
        c5_gate_pass
    } else {
        !c5_broadband_non_finite && c5_broadband_db <= -120.0 && c5_gate_pass
    };
    let c5_prering_gate = PreRingingGateSummary {
        passed: c5_gate_pass,
        worst_excess_db: worst_gate.worst_excess_db,
        worst_rel_db: worst_gate.worst_rel_db,
        worst_band_hz: worst_gate.worst_band_hz,
        worst_time_ms: worst_gate.worst_time_ms,
        worst_mask_db: worst_gate.worst_mask_db,
        worst_source: worst_source.clone(),
        fir_worst_excess_db,
        seat_conv_worst_excess_db: seat_conv_opt,
        seats_evaluated,
    };
    let c6_delay_tol_samples = if cfg.design.crossover_phase_linearize {
        24.0
    } else {
        1.0
    };
    let c6_pass = !c6_non_finite
        && c6_lr_max_diff_db <= 0.5
        && c6_delay_err_samples.is_finite()
        && c6_delay_err_samples <= c6_delay_tol_samples;
    // OPT2 (DS3): Gate tap-tail truncation error inside C7 so a tap-starved filter with an audible
    // truncated tail cannot silently pass C1–C9.
    const MAX_TRUNCATION_ERROR_DB: f64 = -45.0;
    let c7_pass = f352.ultrasonic_max_dev_db.is_finite()
        && f384.ultrasonic_max_dev_db.is_finite()
        && truncation_error_db.is_finite()
        && f352.ultrasonic_max_dev_db <= 0.05
        && f384.ultrasonic_max_dev_db <= 0.05
        && truncation_error_db <= MAX_TRUNCATION_ERROR_DB;

    let slope_gate = evaluate_slope_gate(design, cfg, meas_sr);
    let modal_decay_gate = evaluate_modal_decay_gate(
        design,
        cfg,
        &after_irs_l_384,
        &after_irs_r_384,
        fir_non_finite || seat_conv_non_finite,
    );
    let self_ringing_gate = evaluate_all_self_ringing(&fir_specs, DEFAULT_MAX_SELF_RING_CYCLES);
    let loo = evaluate_loo_generalization(design, cfg)?;

    let mut checks = vec![
        CriterionCheck {
            id: "C1".to_string(),
            passed: c1_pass,
            summary: format!(
                "weighted max err: 20-60={:.2} (<=3.0), 60-250={:.2} (<=2.0), 250-5k[1/3]={:.2} (<=1.5), 5k+[1/3]={:.2} (<=2.0) dB; worst excess={:+.2} dB @ {:.0} Hz [{} guarded/capped bins]",
                c1_band_20_60,
                c1_band_60_250,
                c1_band_250_5k,
                c1_band_5k_20k,
                c1_weighted.worst_excess_db,
                c1_weighted.worst_freq_hz,
                c1_limited_or_guarded_bins
            ),
        },
        CriterionCheck {
            id: "C2".to_string(),
            passed: c2_pass,
            summary: format!(
                "per-position / spatial max err = {:.2} dB (<=2.0)",
                c2_spatial
            ),
        },
        CriterionCheck {
            id: "C3".to_string(),
            passed: c3_pass,
            summary: format!(
                "realized G_c = {:.2} dB (<={:.1}), below LF rolloff boost: designed={:.3} dB, realized={:.2} dB (<={:.2})",
                c3_realized_max_boost_db,
                cfg.design.max_boost_db,
                c3_designed_below_lf,
                c3_below_lf,
                c3_lf_tol
            ),
        },
        CriterionCheck {
            id: "C4".to_string(),
            passed: c4_pass,
            summary: {
                let sbir_bins = design.inspection.left.sbir_guarded_bins
                    + design.inspection.right.sbir_guarded_bins;
                if sbir_bins > 0 {
                    format!(
                        "guarded null max boost = {:.2} dB (<=0.25), worst extra cut = {:.2} dB (<=0.5) [{} SBIR-capped bins: fix by moving speaker, not boosting]",
                        c4_null_boost, c4_null_extra_cut, sbir_bins
                    )
                } else {
                    format!(
                        "guarded null max boost = {:.2} dB (<=0.25), worst extra cut = {:.2} dB (<=0.5)",
                        c4_null_boost, c4_null_extra_cut
                    )
                }
            },
        },
        CriterionCheck {
            id: "C5".to_string(),
            passed: c5_pass,
            summary: format!(
                "per-1/3-oct pre-ringing excess = {:+.1} dB (<=0.0 dB) at {:.0} Hz, {:.2} ms (rel={:.1} dB, mask={:.1} dB, src={}, seats={})",
                c5_prering_gate.worst_excess_db,
                c5_prering_gate.worst_band_hz,
                c5_prering_gate.worst_time_ms,
                c5_prering_gate.worst_rel_db,
                c5_prering_gate.worst_mask_db,
                c5_prering_gate.worst_source,
                c5_prering_gate.seats_evaluated
            ),
        },
        CriterionCheck {
            id: "C6".to_string(),
            passed: c6_pass,
            summary: format!(
                "L/R 1/3-oct match (200-10k Hz) = {:.2} dB (<=0.5), delay_err={:.2} smp (<={:.1}), delay={}",
                c6_lr_max_diff_db, c6_delay_err_samples, c6_delay_tol_samples, c6_delay_source
            ),
        },
        CriterionCheck {
            id: "C7".to_string(),
            passed: c7_pass,
            summary: format!(
                "ultrasonic dev vs 0 dB unity: 352.8k={:.4} dB, 384k={:.4} dB (<=0.05), trunc={:.1} dB (<={:.0} dB)",
                f352.ultrasonic_max_dev_db,
                f384.ultrasonic_max_dev_db,
                truncation_error_db,
                MAX_TRUNCATION_ERROR_DB
            ),
        },
        CriterionCheck {
            id: "SLOPE".to_string(),
            passed: slope_gate.passed,
            summary: format!(
                "free-form max |dG/doct| = {:.2} dB/oct, worst excess = {:+.3} dB/oct @ {:.0} Hz (<={:.2}), bins_over={}",
                slope_gate.max_freeform_slope_db_per_oct,
                slope_gate.worst_excess_db_per_oct,
                slope_gate.worst_freq_hz,
                SLOPE_GATE_EPS_DB_PER_OCT,
                slope_gate.bins_above_limit
            ),
        },
        CriterionCheck {
            id: "DECAY".to_string(),
            passed: modal_decay_gate.passed,
            summary: format!(
                "modal decay: {} modes evaluated, worst excess = {:+.3} s",
                modal_decay_gate.modes_evaluated, modal_decay_gate.worst_excess_s
            ),
        },
        CriterionCheck {
            id: "RING".to_string(),
            passed: self_ringing_gate.passed,
            summary: format!(
                "filter self-ringing (-40 dB) = {:.1} cyc / {:.1} ms (<={:.1} cyc) @ {:.0} Hz (src={})",
                self_ringing_gate.worst_ring_cycles,
                self_ringing_gate.worst_ring_ms,
                self_ringing_gate.max_allowed_cycles,
                self_ringing_gate.worst_band_hz,
                self_ringing_gate.worst_source
            ),
        },
    ];
    if let Some(ref loo_rep) = loo {
        checks.push(CriterionCheck {
            id: "LOO".to_string(),
            passed: loo_rep.passed,
            summary: format!(
                "held-out LOO 20-250 Hz p95 gap = {:+.2} dB (<={:.1} dB)",
                loo_rep.worst_gap_20_250_db, DEFAULT_LOO_MAX_GAP_DB
            ),
        });
    }
    let all_passed = checks.iter().all(|c| c.passed);

    let boost_map = build_boost_map(f384)?;
    let headroom = build_headroom_report(design, cfg, c3_realized_max_boost_db);

    Ok(CriteriaReport {
        c1_above_schroeder_max_err_db: c1_above,
        c1_below_schroeder_max_err_db: c1_below,
        c1_limited_or_guarded_bins,
        c1_weighted: Some(c1_weighted),
        c2_spatial_max_err_db: c2_spatial,
        c3_realized_max_boost_db,
        c3_below_lf_max_boost_db: c3_below_lf,
        c4_null_max_boost_db: c4_null_boost,
        c4_null_worst_extra_cut_db: c4_null_extra_cut,
        c5_pre_ringing_db,
        c5_prering_gate: Some(c5_prering_gate),
        headroom: Some(headroom),
        loo,
        slope_gate: Some(slope_gate),
        modal_decay_gate: Some(modal_decay_gate),
        self_ringing_gate: Some(self_ringing_gate),
        c6_lr_max_diff_db,
        c6_delay_err_samples,
        c6_delay_source,
        c7_ultrasonic_max_dev_352800_db: f352.ultrasonic_max_dev_db,
        c7_ultrasonic_max_dev_384000_db: f384.ultrasonic_max_dev_db,
        truncation_error_db,
        checks,
        all_passed,
        boost_map,
        acoustic_verification: None,
    })
}

fn build_headroom_report(
    design: &DesignResult,
    cfg: &RoomfirConfig,
    c3_realized_max_boost_db: f64,
) -> HeadroomReport {
    let mut worst_margin: Option<f64> = None;
    for (ch, corr) in [
        (&design.inspection.left, &design.left_correction),
        (&design.inspection.right, &design.right_correction),
    ] {
        let Some(ref w) = ch.distortion else {
            continue;
        };
        let n = w.freqs_hz.len().min(corr.correction_db.len());
        for (slot, curve) in w.orders_dbc.iter().enumerate() {
            let order = slot + 2;
            let limit = distortion_order_limit_dbc(order);
            for (i, &dbc) in curve.iter().take(n).enumerate() {
                if !dbc.is_finite() || dbc <= -119.5 {
                    continue;
                }
                let g = corr.correction_db[i];
                if !g.is_finite() {
                    continue;
                }
                let margin = predicted_harmonic_dbc(dbc, order, g) - limit;
                worst_margin = Some(match worst_margin {
                    Some(prev) => prev.max(margin),
                    None => margin,
                });
            }
        }
    }

    let ld = design.inspection.left.distortion.as_ref();
    let rd = design.inspection.right.distortion.as_ref();

    HeadroomReport {
        left_cost_db: design.left_correction.max_boost_db.max(0.0),
        right_cost_db: design.right_correction.max_boost_db.max(0.0),
        realized_cost_db: c3_realized_max_boost_db.max(0.0),
        listening_level_db_spl: cfg.design.listening_level_db_spl,
        left_sweep_ref_spl_db: ld.and_then(|w| w.sweep_ref_spl_db),
        right_sweep_ref_spl_db: rd.and_then(|w| w.sweep_ref_spl_db),
        level_scaling_applied: ld.is_some_and(|w| w.level_scaling_applied)
            || rd.is_some_and(|w| w.level_scaling_applied),
        distortion_seats_left: ld.map_or(0, |w| w.seats),
        distortion_seats_right: rd.map_or(0, |w| w.seats),
        distortion_capped_bins: design.inspection.left.distortion_capped_bins
            + design.inspection.right.distortion_capped_bins,
        excursion_capped_bins: design.inspection.left.excursion_capped_bins
            + design.inspection.right.excursion_capped_bins,
        worst_predicted_margin_db: worst_margin,
    }
}

/// Backward-masking limit `M(|t|)` (dB) for pre-onset time `pre_time_ms >= 0.0` (`FIR-9`, §7.3):
/// `0 dB` for `<= 0.25 ms`, ramping linearly to `20 dB` at `1.0 ms`, `40 dB` at `5.0 ms`, and
/// clamping at `40 dB` beyond `5.0 ms`.
pub fn prering_mask_db(pre_time_ms: f64) -> f64 {
    let t = pre_time_ms.max(0.0);
    if t <= 0.25 {
        0.0
    } else if t <= 1.0 {
        20.0 * (t - 0.25) / 0.75
    } else if t <= 5.0 {
        20.0 + 5.0 * (t - 1.0)
    } else {
        40.0
    }
}

/// Evaluate the full-window per-1/3-octave pre-ringing gate `E_b(t) <= E_b(0) - M(t)` over all
/// samples strictly preceding `onset_idx` using a causal 1/3-octave complex resonator filter bank
/// (`FIR-9`, §7.3).
pub fn evaluate_prering_gate(
    ir: &[f64],
    sample_rate_hz: u32,
    onset_idx: usize,
) -> PreRingingGateResult {
    evaluate_prering_gate_min_pre_ms(ir, sample_rate_hz, onset_idx, 0.0)
}

/// Same as [`evaluate_prering_gate`], checking only pre-onset offsets with `|t| >= min_pre_ms`.
pub fn evaluate_prering_gate_min_pre_ms(
    ir: &[f64],
    sample_rate_hz: u32,
    onset_idx: usize,
    min_pre_ms: f64,
) -> PreRingingGateResult {
    if ir.is_empty()
        || sample_rate_hz == 0
        || !min_pre_ms.is_finite()
        || ir.iter().any(|v| !v.is_finite())
    {
        return PreRingingGateResult {
            passed: false,
            worst_excess_db: f64::NAN,
            worst_rel_db: f64::NAN,
            worst_band_hz: 0.0,
            worst_time_ms: 0.0,
            worst_mask_db: 0.0,
        };
    }

    let fs = f64::from(sample_rate_hz);
    let onset = onset_idx.min(ir.len().saturating_sub(1));
    let first_nz = ir[..onset].iter().position(|v| *v != 0.0).unwrap_or(onset);
    let min_pre = min_pre_ms.max(0.0);
    let default_t_ms = -min_pre.max(5.0);
    if onset == 0 || first_nz == onset {
        return PreRingingGateResult {
            passed: true,
            worst_excess_db: -260.0,
            worst_rel_db: -300.0,
            worst_band_hz: 1_000.0,
            worst_time_ms: default_t_ms,
            worst_mask_db: prering_mask_db(min_pre.max(5.0)),
        };
    }

    let post_samples = ((0.025 * fs).round() as usize).max(16);
    let seg_end = (onset + post_samples).min(ir.len());
    let seg = &ir[first_nz..seg_end];
    let local_onset = onset - first_nz;

    let max_abs = seg.iter().fold(0.0_f64, |acc, v| acc.max(v.abs()));
    if max_abs <= 0.0 {
        return PreRingingGateResult {
            passed: true,
            worst_excess_db: -260.0,
            worst_rel_db: -300.0,
            worst_band_hz: 1_000.0,
            worst_time_ms: default_t_ms,
            worst_mask_db: prering_mask_db(min_pre.max(5.0)),
        };
    }
    let inv_scale = 1.0 / max_abs;
    let bw_ratio = 2.0_f64.powf(1.0 / 6.0) - 2.0_f64.powf(-1.0 / 6.0);
    let max_fc = 0.42 * fs;

    struct BandStat {
        fc: f64,
        e0: f64,
        has_pre: bool,
        best_e: f64,
        best_d_ms: f64,
        best_mask_db: f64,
    }

    let mut stats: Vec<BandStat> = Vec::with_capacity(ISO_THIRD_OCTAVE_HZ.len());
    let mut max_e0 = 0.0_f64;

    for &fc in &ISO_THIRD_OCTAVE_HZ {
        if fc > max_fc {
            continue;
        }
        let bw = fc * bw_ratio;
        let r = (-std::f64::consts::PI * bw / fs).exp();
        let w0 = 2.0 * std::f64::consts::PI * fc / fs;
        let rot_re = r * w0.cos();
        let rot_im = r * w0.sin();
        let g = 1.0 - r;

        let mut z_re = 0.0_f64;
        let mut z_im = 0.0_f64;
        let mut has_pre = false;
        let mut best_weighted = -1.0_f64;
        let mut best_e = 0.0_f64;
        let mut best_d_ms = 0.0_f64;
        let mut best_mask_db = 0.0_f64;
        let mut e0 = 0.0_f64;

        for (idx, &raw) in seg.iter().enumerate() {
            let x = raw * inv_scale;
            let nr = g * x + rot_re * z_re - rot_im * z_im;
            let ni = rot_re * z_im + rot_im * z_re;
            z_re = nr;
            z_im = ni;
            let e = z_re * z_re + z_im * z_im;

            if idx < local_onset {
                let d_ms = ((local_onset - idx) as f64) * 1_000.0 / fs;
                if d_ms < min_pre {
                    continue;
                }
                let mask_db = prering_mask_db(d_ms);
                let weighted = e * 10.0_f64.powf(mask_db / 10.0);
                if !has_pre || weighted > best_weighted {
                    has_pre = true;
                    best_weighted = weighted;
                    best_e = e;
                    best_d_ms = d_ms;
                    best_mask_db = mask_db;
                }
            } else if e > e0 {
                e0 = e;
            }
        }

        if e0 > max_e0 {
            max_e0 = e0;
        }
        stats.push(BandStat {
            fc,
            e0,
            has_pre,
            best_e,
            best_d_ms,
            best_mask_db,
        });
    }

    if max_e0 <= 0.0 {
        return PreRingingGateResult {
            passed: false,
            worst_excess_db: f64::NAN,
            worst_rel_db: f64::NAN,
            worst_band_hz: 0.0,
            worst_time_ms: 0.0,
            worst_mask_db: 0.0,
        };
    }

    let active_floor = 1e-24 * max_e0;
    let mut found = false;
    let mut worst_excess_db = f64::NEG_INFINITY;
    let mut worst_rel_db = -300.0_f64;
    let mut worst_band_hz = 1_000.0_f64;
    let mut worst_time_ms = default_t_ms;
    let mut worst_mask_db = prering_mask_db(min_pre.max(5.0));

    for st in stats {
        if !st.has_pre || st.e0 <= active_floor {
            continue;
        }
        let rel_db = if st.best_e <= 0.0 {
            -300.0
        } else {
            10.0 * (st.best_e / st.e0).log10()
        };
        let excess_db = rel_db + st.best_mask_db;
        if !found || excess_db > worst_excess_db {
            found = true;
            worst_excess_db = excess_db;
            worst_rel_db = rel_db;
            worst_band_hz = st.fc;
            worst_time_ms = -st.best_d_ms;
            worst_mask_db = st.best_mask_db;
        }
    }

    if !found {
        return PreRingingGateResult {
            passed: true,
            worst_excess_db: -260.0,
            worst_rel_db: -300.0,
            worst_band_hz: 1_000.0,
            worst_time_ms: default_t_ms,
            worst_mask_db: prering_mask_db(min_pre.max(5.0)),
        };
    }

    PreRingingGateResult {
        passed: worst_excess_db.is_finite() && worst_excess_db <= 0.0,
        worst_excess_db,
        worst_rel_db,
        worst_band_hz,
        worst_time_ms,
        worst_mask_db,
    }
}

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

struct ResampledFirForConv {
    fir_meas: Vec<f64>,
    target_shift_samples: usize,
}

fn resample_fir_for_seat_conv(
    fir: &[f64],
    fir_sr: u32,
    meas_sr: u32,
    onset_8fs: usize,
) -> Result<ResampledFirForConv, String> {
    if fir.is_empty() || fir_sr == 0 || meas_sr == 0 {
        return Err("cannot resample empty FIR or zero sample rate".to_string());
    }
    let g = gcd_u32(fir_sr, meas_sr);
    let p = (fir_sr / g) as usize;
    let q = (meas_sr / g) as usize;
    let onset_s = (onset_8fs as f64) / f64::from(fir_sr);
    let need_8 = fir.len() + (0.030 * f64::from(fir_sr)).ceil() as usize;
    let min_shift = (0.020 * f64::from(meas_sr)).round() as usize;
    let mut planner = RealFftPlanner::<f64>::new();

    if p <= 2_048 {
        let mut m = 2usize;
        while m.saturating_mul(p) < need_8 || m.saturating_mul(q) < 64 {
            m = m.saturating_mul(2);
        }
        let n8 = m * p;
        let nm = m * q;
        let half_m = nm / 2;
        let target_shift = ((onset_s * f64::from(meas_sr)).ceil() as usize)
            .max(min_shift)
            .min(nm / 4);

        let r2c = planner.plan_fft_forward(n8);
        let mut buf8 = vec![0.0_f64; n8];
        buf8[..fir.len()].copy_from_slice(fir);
        let mut h8 = r2c.make_output_vec();
        let mut fwd_scratch = r2c.make_scratch_vec();
        r2c.process_with_scratch(&mut buf8, &mut h8, &mut fwd_scratch)
            .map_err(|e| format!("FIR pre-ringing FFT failed: {e}"))?;

        let c2r = planner.plan_fft_inverse(nm);
        let mut hm = c2r.make_input_vec();
        let phase_step = 2.0
            * std::f64::consts::PI
            * ((onset_8fs as f64) / (n8 as f64) - (target_shift as f64) / (nm as f64));
        for (k, slot) in hm.iter_mut().enumerate().take(half_m + 1) {
            let ang = phase_step * (k as f64);
            let mut c = h8[k] * Complex::new(ang.cos(), ang.sin());
            if k == 0 || k == half_m {
                c.im = 0.0;
            }
            *slot = c;
        }

        let mut fir_meas = vec![0.0_f64; nm];
        let mut inv_scratch = c2r.make_scratch_vec();
        c2r.process_with_scratch(&mut hm, &mut fir_meas, &mut inv_scratch)
            .map_err(|e| format!("resampled FIR inverse FFT failed: {e}"))?;
        let inv_nm = 1.0 / (nm as f64);
        for v in &mut fir_meas {
            *v *= inv_nm;
        }
        Ok(ResampledFirForConv {
            fir_meas,
            target_shift_samples: target_shift,
        })
    } else {
        let n8 = need_8.next_power_of_two();
        let nm_raw =
            (((n8 as f64) * f64::from(meas_sr) / f64::from(fir_sr)).round() as usize).max(64);
        let nm = if nm_raw % 2 == 1 { nm_raw + 1 } else { nm_raw };
        let half_m = nm / 2;
        let target_shift = ((onset_s * f64::from(meas_sr)).ceil() as usize)
            .max(min_shift)
            .min(nm / 4);

        let r2c = planner.plan_fft_forward(n8);
        let mut buf8 = vec![0.0_f64; n8];
        buf8[..fir.len()].copy_from_slice(fir);
        let mut h8 = r2c.make_output_vec();
        let mut fwd_scratch = r2c.make_scratch_vec();
        r2c.process_with_scratch(&mut buf8, &mut h8, &mut fwd_scratch)
            .map_err(|e| format!("FIR pre-ringing FFT failed: {e}"))?;

        let demod_step = 2.0 * std::f64::consts::PI * (onset_8fs as f64) / (n8 as f64);
        for (k, bin) in h8.iter_mut().enumerate() {
            let ang = demod_step * (k as f64);
            *bin *= Complex::new(ang.cos(), ang.sin());
        }

        let bin_hz_8 = f64::from(fir_sr) / (n8 as f64);
        let bin_hz_m = f64::from(meas_sr) / (nm as f64);
        let max_bin_8 = h8.len().saturating_sub(1);
        let shift_step = -2.0 * std::f64::consts::PI * (target_shift as f64) / (nm as f64);

        let c2r = planner.plan_fft_inverse(nm);
        let mut hm = c2r.make_input_vec();
        for (k, slot) in hm.iter_mut().enumerate().take(half_m + 1) {
            let f = (k as f64) * bin_hz_m;
            let bin_f = (f / bin_hz_8).clamp(0.0, max_bin_8 as f64);
            let i0 = (bin_f.floor() as usize).min(max_bin_8);
            let i1 = (i0 + 1).min(max_bin_8);
            let frac = bin_f - (i0 as f64);
            let h_interp = Complex::new(
                h8[i0].re + frac * (h8[i1].re - h8[i0].re),
                h8[i0].im + frac * (h8[i1].im - h8[i0].im),
            );
            let ang = shift_step * (k as f64);
            let mut c = h_interp * Complex::new(ang.cos(), ang.sin());
            if k == 0 || k == half_m {
                c.im = 0.0;
            }
            *slot = c;
        }

        let mut fir_meas = vec![0.0_f64; nm];
        let mut inv_scratch = c2r.make_scratch_vec();
        c2r.process_with_scratch(&mut hm, &mut fir_meas, &mut inv_scratch)
            .map_err(|e| format!("resampled FIR inverse FFT failed: {e}"))?;
        let inv_nm = 1.0 / (nm as f64);
        for v in &mut fir_meas {
            *v *= inv_nm;
        }
        Ok(ResampledFirForConv {
            fir_meas,
            target_shift_samples: target_shift,
        })
    }
}

fn convolve_resampled_fir_with_seat_ir(
    rf: &ResampledFirForConv,
    seat: &SeatIr,
) -> Result<(Vec<f64>, usize), String> {
    if seat.ir.is_empty() {
        return Err(format!(
            "cannot convolve FIR with empty seat IR '{}'",
            seat.label
        ));
    }
    let n_fft = (rf.fir_meas.len() + seat.ir.len())
        .next_power_of_two()
        .max(4_096);
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(n_fft);
    let c2r = planner.plan_fft_inverse(n_fft);
    let mut fwd_scratch = r2c.make_scratch_vec();

    let mut fir_buf = vec![0.0_f64; n_fft];
    fir_buf[..rf.fir_meas.len()].copy_from_slice(&rf.fir_meas);
    let mut fir_spec = r2c.make_output_vec();
    r2c.process_with_scratch(&mut fir_buf, &mut fir_spec, &mut fwd_scratch)
        .map_err(|e| {
            format!(
                "resampled FIR convolution FFT failed for '{}': {e}",
                seat.label
            )
        })?;

    let mut seat_buf = vec![0.0_f64; n_fft];
    seat_buf[..seat.ir.len()].copy_from_slice(&seat.ir);
    let mut seat_spec = r2c.make_output_vec();
    r2c.process_with_scratch(&mut seat_buf, &mut seat_spec, &mut fwd_scratch)
        .map_err(|e| format!("seat IR FFT failed for '{}': {e}", seat.label))?;

    for (slot, h) in seat_spec.iter_mut().zip(fir_spec.iter()) {
        *slot *= *h;
    }
    seat_spec[0].im = 0.0;
    seat_spec[n_fft / 2].im = 0.0;

    let mut conv = vec![0.0_f64; n_fft];
    let mut inv_scratch = c2r.make_scratch_vec();
    c2r.process_with_scratch(&mut seat_spec, &mut conv, &mut inv_scratch)
        .map_err(|e| {
            format!(
                "convolved pre-ringing inverse FFT failed for '{}': {e}",
                seat.label
            )
        })?;
    let inv_n = 1.0 / (n_fft as f64);
    for v in &mut conv {
        *v *= inv_n;
    }
    Ok((conv, seat.peak_index + rf.target_shift_samples))
}

/// Measure actual pre-ringing energy ratio (dB) strictly preceding `causal_onset_idx` on a realized FIR (RC6).
fn measure_pre_ringing_db(ir: &[f64], causal_onset_idx: usize) -> f64 {
    let total_e: f64 = ir.iter().map(|v| v * v).sum();
    if total_e <= 0.0 {
        return 0.0;
    }
    let pre_end = causal_onset_idx.min(ir.len());
    let pre_e: f64 = ir[..pre_end].iter().map(|v| v * v).sum();
    if pre_e <= 0.0 {
        -300.0
    } else {
        10.0 * (pre_e / total_e).log10()
    }
}

/// Measure realized L/R peak-arrival alignment error in samples against the intended folded delay (RC6).
fn measure_delay_err_samples(filter: &SynthesizedStereoFilter) -> f64 {
    let pk_l = filter
        .left
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
        .map(|(i, _)| i as f64)
        .unwrap_or(0.0);
    let pk_r = filter
        .right
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
        .map(|(i, _)| i as f64)
        .unwrap_or(0.0);
    let realized_diff = pk_l - pk_r;
    let target_diff = filter.folded_delay_samples.0 - filter.folded_delay_samples.1;
    (realized_diff - target_diff).abs()
}

fn build_boost_map(filter: &SynthesizedStereoFilter) -> Result<Vec<BandGainEntry>, String> {
    let freqs = ISO_THIRD_OCTAVE_HZ.to_vec();
    let l_db = realized_response_db_on_grid(&filter.left, filter.sample_rate_hz, &freqs)?;
    let r_db = realized_response_db_on_grid(&filter.right, filter.sample_rate_hz, &freqs)?;
    let mut out = Vec::with_capacity(freqs.len());
    for i in 0..freqs.len() {
        out.push(BandGainEntry {
            band_hz: freqs[i],
            left_db: l_db[i],
            right_db: r_db[i],
            max_boost_db: l_db[i].max(r_db[i]).max(0.0),
        });
    }
    Ok(out)
}

/// Evaluate the Lipschitz slope bound `S(f)` on the free-form residual correction curve
/// (with parametric modal notches and optional subsonic HPF subtracted) (`FIR-13`, §5.8).
pub fn evaluate_slope_gate(
    design: &DesignResult,
    cfg: &RoomfirConfig,
    meas_sr: u32,
) -> SlopeGateSummary {
    let freqs = &design.inspection.grid.freqs_hz;
    if freqs.len() < 2 {
        return SlopeGateSummary {
            passed: false,
            max_freeform_slope_db_per_oct: f64::NAN,
            worst_excess_db_per_oct: f64::NAN,
            worst_freq_hz: 0.0,
            bins_above_limit: 0,
        };
    }
    let eff_hi_edge = cfg
        .design
        .corr_max_hz
        .min(0.45 * f64::from(meas_sr))
        .min(freqs[freqs.len() - 1]);
    let eff_lo_edge = cfg
        .design
        .corr_min_hz
        .max(freqs[0])
        .min(eff_hi_edge * 0.5)
        .max(1.0);
    let trans_factor = 2.0_f64.powf(0.155);
    let interior_lo = eff_lo_edge * trans_factor;
    let interior_hi = eff_hi_edge / trans_factor;

    let mut non_finite = false;
    let mut max_slope = 0.0_f64;
    let mut worst_excess = f64::NEG_INFINITY;
    let mut worst_freq_hz = 0.0_f64;
    let mut bins_above = 0usize;
    let mut saw_pair = false;

    for corr in [&design.left_correction, &design.right_correction] {
        let free: Vec<f64> = freqs
            .iter()
            .enumerate()
            .map(|(i, &f)| {
                let m = corr.modal_notches_db.get(i).copied().unwrap_or(0.0);
                let h = corr
                    .subsonic_hpf_hz
                    .map_or(0.0, |f_sub| subsonic_hpf4_db(f, f_sub));
                corr.correction_db[i] - m - h
            })
            .collect();
        for k in 0..(freqs.len() - 1) {
            let f0 = freqs[k];
            let f1 = freqs[k + 1];
            if f0 < interior_lo || f1 > interior_hi {
                continue;
            }
            let dlf = (f1 / f0).log2();
            if dlf <= 1e-12 {
                continue;
            }
            saw_pair = true;
            let slope = (free[k + 1] - free[k]).abs() / dlf;
            if !slope.is_finite() {
                non_finite = true;
                continue;
            }
            let lim = slope_limit_db_per_oct(f0).min(slope_limit_db_per_oct(f1));
            let excess = slope - lim;
            if slope > max_slope {
                max_slope = slope;
            }
            if excess > worst_excess {
                worst_excess = excess;
                worst_freq_hz = f0;
            }
            if excess > SLOPE_GATE_EPS_DB_PER_OCT {
                bins_above += 1;
            }
        }
    }

    if !saw_pair {
        worst_excess = 0.0;
    }
    if non_finite {
        return SlopeGateSummary {
            passed: false,
            max_freeform_slope_db_per_oct: f64::NAN,
            worst_excess_db_per_oct: f64::NAN,
            worst_freq_hz,
            bins_above_limit: bins_above,
        };
    }
    SlopeGateSummary {
        passed: worst_excess <= SLOPE_GATE_EPS_DB_PER_OCT,
        max_freeform_slope_db_per_oct: max_slope,
        worst_excess_db_per_oct: worst_excess,
        worst_freq_hz,
        bins_above_limit: bins_above,
    }
}

fn evaluate_modal_decay_gate(
    design: &DesignResult,
    cfg: &RoomfirConfig,
    after_irs_l_384: &[Vec<f64>],
    after_irs_r_384: &[Vec<f64>],
    conv_non_finite: bool,
) -> ModalDecayGateSummary {
    if conv_non_finite {
        return ModalDecayGateSummary {
            passed: false,
            modes_evaluated: 0,
            worst_excess_s: f64::NAN,
            modes: Vec::new(),
        };
    }
    let mut modes = Vec::new();
    let mut worst_excess_s = f64::NEG_INFINITY;
    let target_limit = cfg.design.modal_t60_target_s * 1.3;

    for (label, ch, corr, after_irs) in [
        (
            "L",
            &design.inspection.left,
            &design.left_correction,
            after_irs_l_384,
        ),
        (
            "R",
            &design.inspection.right,
            &design.right_correction,
            after_irs_r_384,
        ),
    ] {
        let Some(sr) = ch.sample_rate_hz else {
            continue;
        };
        if corr.modal_notches.is_empty() || ch.per_position_irs.is_empty() || after_irs.is_empty() {
            continue;
        }
        let before_refs: Vec<(&[f64], u32)> = ch
            .per_position_irs
            .iter()
            .map(|s| (s.ir.as_slice(), sr))
            .collect();
        let after_refs: Vec<(&[f64], u32)> = after_irs.iter().map(|v| (v.as_slice(), sr)).collect();

        for (i, notch) in corr.modal_notches.iter().enumerate() {
            let mut min_rel_sep = f64::INFINITY;
            for (j, other) in corr.modal_notches.iter().enumerate() {
                if i == j {
                    continue;
                }
                let sep = (other.freq_hz - notch.freq_hz).abs() / notch.freq_hz.max(1e-6);
                if sep < min_rel_sep {
                    min_rel_sep = sep;
                }
            }
            let rel_bw = (min_rel_sep / 6.0).clamp(DEFAULT_NARROWBAND_REL_BW, 0.08);
            let Some(tb) = median_narrowband_t20_s(&before_refs, notch.freq_hz, rel_bw) else {
                continue;
            };
            let Some(ta) = median_narrowband_t20_s(&after_refs, notch.freq_hz, rel_bw) else {
                continue;
            };
            if !tb.is_finite() || !ta.is_finite() {
                return ModalDecayGateSummary {
                    passed: false,
                    modes_evaluated: modes.len() + 1,
                    worst_excess_s: f64::NAN,
                    modes,
                };
            }
            if tb <= target_limit {
                continue;
            }
            let limit_s = target_limit.max(tb * 1.08) + 0.015;
            let excess_s = ta - limit_s;
            let passed = excess_s <= 0.0;
            worst_excess_s = worst_excess_s.max(excess_s);
            modes.push(ModalDecayModeCheck {
                channel: label.to_string(),
                freq_hz: notch.freq_hz,
                before_t20_s: tb,
                after_t20_s: ta,
                limit_s,
                passed,
            });
        }
    }

    if modes.is_empty() {
        return ModalDecayGateSummary {
            passed: true,
            modes_evaluated: 0,
            worst_excess_s: 0.0,
            modes,
        };
    }
    let passed = modes.iter().all(|m| m.passed);
    ModalDecayGateSummary {
        passed,
        modes_evaluated: modes.len(),
        worst_excess_s,
        modes,
    }
}

/// Evaluate per-1/3-octave filter self-ringing (`-40 dB` envelope decay time in cycles) on one FIR
/// using a causal complex resonator bank (`FIR-13`, §5.8).
pub fn evaluate_filter_self_ringing(
    ir: &[f64],
    sample_rate_hz: u32,
    onset_idx: usize,
    max_cycles: f64,
) -> SelfRingingGateSummary {
    if ir.is_empty()
        || sample_rate_hz == 0
        || !max_cycles.is_finite()
        || max_cycles <= 0.0
        || ir.iter().any(|v| !v.is_finite())
    {
        return SelfRingingGateSummary {
            passed: false,
            max_allowed_cycles: max_cycles,
            worst_ring_cycles: f64::NAN,
            worst_ring_ms: f64::NAN,
            worst_band_hz: 0.0,
            worst_source: "invalid".to_string(),
        };
    }

    let fs = f64::from(sample_rate_hz);
    let onset = onset_idx.min(ir.len().saturating_sub(1));
    let first_nz = ir[..onset].iter().position(|v| *v != 0.0).unwrap_or(onset);
    let max_abs = ir[first_nz..]
        .iter()
        .fold(0.0_f64, |acc, v| acc.max(v.abs()));
    if max_abs <= 0.0 {
        return SelfRingingGateSummary {
            passed: true,
            max_allowed_cycles: max_cycles,
            worst_ring_cycles: 0.0,
            worst_ring_ms: 0.0,
            worst_band_hz: 1_000.0,
            worst_source: "silent".to_string(),
        };
    }
    let inv_scale = 1.0 / max_abs;
    let bw_ratio = 2.0_f64.powf(1.0 / 6.0) - 2.0_f64.powf(-1.0 / 6.0);
    let max_fc = 0.42 * fs;

    struct BandRing {
        fc: f64,
        e_peak: f64,
        ring_cycles: f64,
        ring_ms: f64,
    }

    let mut stats = Vec::with_capacity(ISO_THIRD_OCTAVE_HZ.len());
    let mut max_e_peak = 0.0_f64;

    for &fc in &ISO_THIRD_OCTAVE_HZ {
        if !(25.0..=16_000.0).contains(&fc) || fc > max_fc {
            continue;
        }
        let seg_end = (onset + ((max_cycles + 12.0) * fs / fc).ceil() as usize).min(ir.len());
        if seg_end <= first_nz {
            continue;
        }
        let bw = fc * bw_ratio;
        let r = (-std::f64::consts::PI * bw / fs).exp();
        let w0 = 2.0 * std::f64::consts::PI * fc / fs;
        let rot_re = r * w0.cos();
        let rot_im = r * w0.sin();
        let g = 1.0 - r;

        let mut z_re = 0.0_f64;
        let mut z_im = 0.0_f64;
        let mut e_peak = 0.0_f64;
        let mut peak_idx = 0usize;
        let mut energies = Vec::with_capacity(seg_end - first_nz);

        for (idx, &raw) in ir[first_nz..seg_end].iter().enumerate() {
            let x = raw * inv_scale;
            let nr = g * x + rot_re * z_re - rot_im * z_im;
            let ni = rot_re * z_im + rot_im * z_re;
            z_re = nr;
            z_im = ni;
            let e = z_re * z_re + z_im * z_im;
            if e > e_peak {
                e_peak = e;
                peak_idx = idx;
            }
            energies.push(e);
        }

        if e_peak <= 0.0 {
            continue;
        }
        let thresh = e_peak * 1e-4; // -40 dB energy threshold
        let mut last_above = peak_idx;
        for (idx, &e) in energies.iter().enumerate().skip(peak_idx) {
            if e > thresh {
                last_above = idx;
            }
        }
        let delta = (last_above - peak_idx) as f64;
        let ring_cycles = delta * fc / fs;
        let ring_ms = delta * 1_000.0 / fs;
        if e_peak > max_e_peak {
            max_e_peak = e_peak;
        }
        stats.push(BandRing {
            fc,
            e_peak,
            ring_cycles,
            ring_ms,
        });
    }

    let floor = 1e-12 * max_e_peak;
    let mut worst_cycles = 0.0_f64;
    let mut worst_ms = 0.0_f64;
    let mut worst_band_hz = 1_000.0_f64;
    for st in stats {
        if st.e_peak <= floor {
            continue;
        }
        if st.ring_cycles > worst_cycles {
            worst_cycles = st.ring_cycles;
            worst_ms = st.ring_ms;
            worst_band_hz = st.fc;
        }
    }

    SelfRingingGateSummary {
        passed: worst_cycles.is_finite() && worst_cycles <= max_cycles,
        max_allowed_cycles: max_cycles,
        worst_ring_cycles: worst_cycles,
        worst_ring_ms: worst_ms,
        worst_band_hz,
        worst_source: "fir".to_string(),
    }
}

fn evaluate_all_self_ringing(
    fir_specs: &[(&str, &[f64], u32, usize); 4],
    max_cycles: f64,
) -> SelfRingingGateSummary {
    let mut worst: Option<SelfRingingGateSummary> = None;
    for &(name, fir, sr, onset) in fir_specs {
        let mut r = evaluate_filter_self_ringing(fir, sr, onset, max_cycles);
        r.worst_source = name.to_string();
        if !r.worst_ring_cycles.is_finite() {
            return r;
        }
        let replace = match &worst {
            None => true,
            Some(prev) => r.worst_ring_cycles > prev.worst_ring_cycles,
        };
        if replace {
            worst = Some(r);
        }
    }
    worst.unwrap_or(SelfRingingGateSummary {
        passed: true,
        max_allowed_cycles: max_cycles,
        worst_ring_cycles: 0.0,
        worst_ring_ms: 0.0,
        worst_band_hz: 1_000.0,
        worst_source: "none".to_string(),
    })
}

fn percentile_linear(values: &[f64], q: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    if sorted.len() == 1 {
        return sorted[0];
    }
    let pos = q.clamp(0.0, 1.0) * ((sorted.len() - 1) as f64);
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    let frac = pos - (lo as f64);
    sorted[lo] + frac * (sorted[hi] - sorted[lo])
}

fn band_mean_and_p95(
    freqs_hz: &[f64],
    per_seat_abs_err: &[Vec<f64>],
    lo: f64,
    hi: f64,
    inclusive_hi: bool,
) -> (f64, f64) {
    let mut vals = Vec::new();
    for seat in per_seat_abs_err {
        for (i, &f) in freqs_hz.iter().enumerate() {
            let in_band = if inclusive_hi {
                f >= lo && f <= hi
            } else {
                f >= lo && f < hi
            };
            if in_band && seat[i].is_finite() {
                vals.push(seat[i]);
            }
        }
    }
    if vals.is_empty() {
        return (0.0, 0.0);
    }
    let mean = vals.iter().sum::<f64>() / (vals.len() as f64);
    let p95 = percentile_linear(&vals, 0.95);
    (mean, p95)
}

fn evaluate_channel_loo(
    freqs_hz: &[f64],
    ch: &ChannelAnalysis,
    target: &AdaptiveTarget,
    full_corr: &crate::design::kirkeby::CorrectionCurve,
    cfg: &RoomfirConfig,
) -> Result<Option<LooChannelMetrics>, String> {
    let m = ch.per_position_raw_db.len();
    if m < 2 {
        return Ok(None);
    }
    let tgt_oct6 = smooth_fractional_octave(freqs_hz, &target.target_db, 1.0 / 6.0)?;
    let mut sm6_all = Vec::with_capacity(m);
    let mut in_errs = Vec::with_capacity(m);
    for raw in &ch.per_position_raw_db {
        sm6_all.push(smooth_fractional_octave(freqs_hz, raw, 1.0 / 6.0)?);
        let pred: Vec<f64> = raw
            .iter()
            .zip(full_corr.correction_db.iter())
            .map(|(&r, &g)| r + g)
            .collect();
        let pred6 = smooth_fractional_octave(freqs_hz, &pred, 1.0 / 6.0)?;
        in_errs.push(
            pred6
                .iter()
                .zip(tgt_oct6.iter())
                .map(|(&p, &t)| (p - t).abs())
                .collect::<Vec<f64>>(),
        );
    }

    let meas_sr = ch.sample_rate_hz.unwrap_or(48_000);
    let k_cfg = KirkebyConfig::from(&cfg.design);
    let modal_cfg = ModalEqConfig::from(&cfg.design);
    let egd_opt = ch
        .sample_rate_hz
        .map(|_| ch.null_guard.excess_gd_cycles.as_slice());

    let mut loo_errs = Vec::with_capacity(m);
    for k in 0..m {
        let train_raw: Vec<Vec<f64>> = (0..m)
            .filter(|&s| s != k)
            .map(|s| ch.per_position_raw_db[s].clone())
            .collect();
        let train_raw_refs: Vec<&[f64]> = train_raw.iter().map(Vec::as_slice).collect();
        let train_sm6_refs: Vec<&[f64]> = (0..m)
            .filter(|&s| s != k)
            .map(|s| sm6_all[s].as_slice())
            .collect();
        let train_spatial =
            spatial_power_average(freqs_hz, &train_raw_refs, cfg.design.spatial_null_spread_db)?;
        let train_sm6 =
            spatial_power_average(freqs_hz, &train_sm6_refs, cfg.design.spatial_null_spread_db)?;
        let train_env = smooth_psychoacoustic_holder(
            freqs_hz,
            &train_spatial.power_avg_db,
            cfg.design.envelope_power,
        )?;
        let train_ng = build_null_guard(
            freqs_hz,
            &train_spatial.power_avg_db,
            egd_opt,
            Some(&train_sm6.position_dependent_mask),
            &NullGuardConfig::default(),
        )?;
        let train_modal = design_modal_eq(
            freqs_hz,
            &train_raw,
            &target.target_db,
            &ch.modal_candidates,
            &modal_cfg,
        )?;
        let train_post_env = if !train_modal.notches.is_empty() {
            let post_raw: Vec<f64> = train_spatial
                .power_avg_db
                .iter()
                .zip(train_modal.notches_db.iter())
                .map(|(&r, &n)| r + n.min(0.0))
                .collect();
            Some(smooth_psychoacoustic_holder(
                freqs_hz,
                &post_raw,
                cfg.design.envelope_power,
            )?)
        } else {
            None
        };
        let mut train_corr = design_kirkeby_magnitude_with_modal(
            freqs_hz,
            &train_env,
            target,
            &train_ng,
            meas_sr,
            &k_cfg,
            Some(&train_modal),
            train_post_env.as_deref(),
        )?;
        if let Some(f_sub) = full_corr.subsonic_hpf_hz {
            apply_subsonic_hpf_4th_order(&mut train_corr, f_sub);
        }

        let held_pred: Vec<f64> = ch.per_position_raw_db[k]
            .iter()
            .zip(train_corr.correction_db.iter())
            .map(|(&r, &g)| r + g)
            .collect();
        let held_pred6 = smooth_fractional_octave(freqs_hz, &held_pred, 1.0 / 6.0)?;
        loo_errs.push(
            held_pred6
                .iter()
                .zip(tgt_oct6.iter())
                .map(|(&p, &t)| (p - t).abs())
                .collect::<Vec<f64>>(),
        );
    }

    let (in_mean_bass, in_p95_bass) = band_mean_and_p95(freqs_hz, &in_errs, 20.0, 250.0, false);
    let (loo_mean_bass, loo_p95_bass) = band_mean_and_p95(freqs_hz, &loo_errs, 20.0, 250.0, false);
    let (_, in_p95_mid) = band_mean_and_p95(freqs_hz, &in_errs, 250.0, 2_000.0, false);
    let (_, loo_p95_mid) = band_mean_and_p95(freqs_hz, &loo_errs, 250.0, 2_000.0, false);
    let (in_mean_hi, _) = band_mean_and_p95(freqs_hz, &in_errs, 2_000.0, 20_000.0, true);
    let (loo_mean_hi, _) = band_mean_and_p95(freqs_hz, &loo_errs, 2_000.0, 20_000.0, true);

    Ok(Some(LooChannelMetrics {
        seats: m,
        in_sample_mean_20_250_db: in_mean_bass,
        in_sample_p95_20_250_db: in_p95_bass,
        loo_mean_20_250_db: loo_mean_bass,
        loo_p95_20_250_db: loo_p95_bass,
        generalization_gap_20_250_db: loo_p95_bass - in_p95_bass,
        in_sample_p95_250_2k_db: in_p95_mid,
        loo_p95_250_2k_db: loo_p95_mid,
        in_sample_mean_2k_20k_db: in_mean_hi,
        loo_mean_2k_20k_db: loo_mean_hi,
    }))
}

/// Evaluate leave-one-seat-out (LOO) generalization across multi-seat channels (`FIR-13`, §5.8/§9).
pub fn evaluate_loo_generalization(
    design: &DesignResult,
    cfg: &RoomfirConfig,
) -> Result<Option<LooGeneralizationReport>, String> {
    let freqs = &design.inspection.grid.freqs_hz;
    let left = evaluate_channel_loo(
        freqs,
        &design.inspection.left,
        &design.inspection.left_target,
        &design.left_correction,
        cfg,
    )?;
    let right = evaluate_channel_loo(
        freqs,
        &design.inspection.right,
        &design.inspection.right_target,
        &design.right_correction,
        cfg,
    )?;
    if left.is_none() && right.is_none() {
        return Ok(None);
    }
    let mut worst_gap = f64::NEG_INFINITY;
    for ch in [&left, &right].into_iter().flatten() {
        if !ch.generalization_gap_20_250_db.is_finite() {
            worst_gap = f64::NAN;
            break;
        }
        worst_gap = worst_gap.max(ch.generalization_gap_20_250_db);
    }
    let passed = worst_gap.is_finite() && worst_gap <= DEFAULT_LOO_MAX_GAP_DB;
    Ok(Some(LooGeneralizationReport {
        passed,
        worst_gap_20_250_db: worst_gap,
        left,
        right,
    }))
}
