// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Acceptance criteria evaluator (C1–C7) measured directly on the realized synthesized FIRs
//! (Review #1 Gap 1) plus 1/3-octave boost-map reporting (ULTIMATE §8.2).

use realfft::RealFftPlanner;
use realfft::num_complex::Complex;
use serde::{Deserialize, Serialize};

use crate::analysis::mag_to_db;
use crate::analysis::smoothing::smooth_fractional_octave;
use crate::config::RoomfirConfig;
use crate::design::align::DelaySource;
use crate::design::distortion_budget::{distortion_order_limit_dbc, predicted_harmonic_dbc};
use crate::design::kirkeby::{broadband_cut_offset_db, max_cut_envelope_db};
use crate::design::synthesize::SynthesizedStereoFilter;
use crate::design::{DesignResult, SeatIr};
use crate::report::acoustic_verify::{AcousticCriteriaSummary, AcousticVerificationReport};

/// Approximate Schroeder transition frequency separating modal bass from direct-sound mids (Hz).
pub const DEFAULT_SCHROEDER_HZ: f64 = 250.0;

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

/// Complete C1–C7 evaluation report computed on BOTH realized 352.8 kHz & 384 kHz FIRs (RC2/RC5/RC6/RC13/RC14).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CriteriaReport {
    pub c1_above_schroeder_max_err_db: f64,
    pub c1_below_schroeder_max_err_db: f64,
    /// Number of in-band bins limited by boost/cut caps or C4 null guards (reported explicitly, RC2).
    pub c1_limited_or_guarded_bins: usize,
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

    // Active interior band (where Kirkeby's band_window_weight == 1.0, outside the 0.15-oct edge taper).
    let meas_sr = design
        .inspection
        .left
        .sample_rate_hz
        .or(design.inspection.right.sample_rate_hz)
        .unwrap_or(48_000);
    let trans_factor = 2.0_f64.powf(0.18);
    let eff_hi = cfg
        .design
        .corr_max_hz
        .min(0.45 * f64::from(meas_sr))
        .min(grid.freqs_hz[grid.len() - 1])
        / trans_factor;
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
    let mut c1_limited_or_guarded_bins = 0usize;
    let mut c1_non_finite = false;
    let mut c2_spatial = 0.0_f64;
    let mut c2_non_finite = false;
    let mut c3_below_lf = 0.0_f64;
    let mut c3_non_finite = false;
    let mut c4_null_boost = 0.0_f64;
    let mut c4_null_extra_cut = 0.0_f64;
    let mut c4_non_finite = false;
    let mut c6_lr_max_diff_db = 0.0_f64;
    let mut c6_non_finite = false;

    for (rate_idx, (real_l, real_r)) in [
        (&real_corr_l_384, &real_corr_r_384),
        (&real_corr_l_352, &real_corr_r_352),
    ]
    .into_iter()
    .enumerate()
    {
        // RC2: Predict from UNSMOOTHED measured response + realized FIR (no shift hack!), then smooth ONCE at 1/6-oct.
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
                &pos_preds_l,
                &tgt_l_oct6,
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
                &pos_preds_r,
                &tgt_r_oct6,
                real_r,
                &design.inspection.right.envelope_mag_db,
                &design.inspection.right_target.target_db,
                &design.inspection.right.null_guard,
                &design.right_correction,
                eff_lo_r,
                design.inspection.right_target.lf_rolloff_hz,
            ),
        ];

        for (pred6, pos_preds, tgt6, real_c, meas_sm, tgt, ng, corr, eff_lo, lf_rolloff) in channels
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
                        let err = (pred6[i] - tgt6[i]).abs();
                        if !err.is_finite() {
                            c1_non_finite = true;
                            c2_non_finite = true;
                        } else if f >= DEFAULT_SCHROEDER_HZ {
                            c1_above = c1_above.max(err);
                        } else {
                            c1_below = c1_below.max(err);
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
                            c2_spatial = c2_spatial.max(err);
                        }
                    }
                }
            }
        }

        // C6: 1/3-octave L/R match strictly above the omnidirectional bass band (200 Hz - 10 kHz)
        // on unsmoothed+realized responses; below 100 Hz L/R targets are intentionally independent.
        let pred_l_oct3 = smooth_fractional_octave(&grid.freqs_hz, &raw_pred_l, 1.0 / 3.0)?;
        let pred_r_oct3 = smooth_fractional_octave(&grid.freqs_hz, &raw_pred_r, 1.0 / 3.0)?;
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

    // C3: exact realized G_c measured by ap-dsp on both 352.8k & 384k FIRs (no hidden shift, DS1/RC15).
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

    let c1_pass = !c1_non_finite && c1_above <= 1.0 && c1_below <= 2.0;
    let c2_pass = !c2_non_finite && c2_spatial <= 2.0;
    let c3_pass = !c3_non_finite
        && c3_realized_max_boost_db.is_finite()
        && c3_realized_max_boost_db <= cfg.design.max_boost_db + 0.05
        && c3_below_lf <= 0.25;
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

    let checks = vec![
        CriterionCheck {
            id: "C1".to_string(),
            passed: c1_pass,
            summary: format!(
                "max err above {} Hz = {:.2} dB (<=1.0), below = {:.2} dB (<=2.0) [{} guarded/capped bins]",
                DEFAULT_SCHROEDER_HZ, c1_above, c1_below, c1_limited_or_guarded_bins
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
                "realized G_c = {:.2} dB (<={:.1}), below LF rolloff max boost = {:.2} dB",
                c3_realized_max_boost_db, cfg.design.max_boost_db, c3_below_lf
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
    ];
    let all_passed = checks.iter().all(|c| c.passed);

    let boost_map = build_boost_map(f384)?;
    let headroom = build_headroom_report(design, cfg, c3_realized_max_boost_db);

    Ok(CriteriaReport {
        c1_above_schroeder_max_err_db: c1_above,
        c1_below_schroeder_max_err_db: c1_below,
        c1_limited_or_guarded_bins,
        c2_spatial_max_err_db: c2_spatial,
        c3_realized_max_boost_db,
        c3_below_lf_max_boost_db: c3_below_lf,
        c4_null_max_boost_db: c4_null_boost,
        c4_null_worst_extra_cut_db: c4_null_extra_cut,
        c5_pre_ringing_db,
        c5_prering_gate: Some(c5_prering_gate),
        headroom: Some(headroom),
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
