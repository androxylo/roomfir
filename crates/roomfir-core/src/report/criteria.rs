// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Acceptance criteria evaluator (C1–C7) measured directly on the realized synthesized FIRs
//! (Review #1 Gap 1) plus 1/3-octave boost-map reporting (ULTIMATE §8.2).

use realfft::RealFftPlanner;
use serde::{Deserialize, Serialize};

use crate::analysis::mag_to_db;
use crate::analysis::smoothing::smooth_fractional_octave;
use crate::config::RoomfirConfig;
use crate::design::DesignResult;
use crate::design::align::DelaySource;
use crate::design::kirkeby::{broadband_cut_offset_db, max_cut_envelope_db};
use crate::design::synthesize::SynthesizedStereoFilter;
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
            if matches!(c.id.as_str(), "T1" | "T2/C8" | "T4/C5" | "T6/C6" | "T8" | "T9" | "C9") {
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
        return Err("cannot evaluate acceptance criteria on empty/degenerate frequency grid".to_string());
    }
    let f384 = &design.filter_384000;
    let f352 = &design.filter_352800;

    // Evaluate BOTH 352.8 kHz and 384 kHz realized FIRs (RC14).
    let real_corr_l_384 = realized_response_db_on_grid(&f384.left, f384.sample_rate_hz, &grid.freqs_hz)?;
    let real_corr_r_384 = realized_response_db_on_grid(&f384.right, f384.sample_rate_hz, &grid.freqs_hz)?;
    let real_corr_l_352 = realized_response_db_on_grid(&f352.left, f352.sample_rate_hz, &grid.freqs_hz)?;
    let real_corr_r_352 = realized_response_db_on_grid(&f352.right, f352.sample_rate_hz, &grid.freqs_hz)?;

    let tgt_l_oct6 = smooth_fractional_octave(&grid.freqs_hz, &design.inspection.left_target.target_db, 1.0 / 6.0)?;
    let tgt_r_oct6 = smooth_fractional_octave(&grid.freqs_hz, &design.inspection.right_target.target_db, 1.0 / 6.0)?;

    // Active interior band (where Kirkeby's band_window_weight == 1.0, outside the 0.15-oct edge taper).
    let meas_sr = design
        .inspection
        .left
        .sample_rate_hz
        .or(design.inspection.right.sample_rate_hz)
        .unwrap_or(48_000);
    let trans_factor = 2.0_f64.powf(0.18);
    let eff_hi = cfg.design.corr_max_hz.min(0.45 * f64::from(meas_sr)).min(grid.freqs_hz[grid.len() - 1]) / trans_factor;
    let eff_lo_l = design.inspection.left_target.lf_rolloff_hz.max(cfg.design.corr_min_hz.max(grid.freqs_hz[0]) * trans_factor);
    let eff_lo_r = design.inspection.right_target.lf_rolloff_hz.max(cfg.design.corr_min_hz.max(grid.freqs_hz[0]) * trans_factor);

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
            let p: Vec<f64> = pos_raw.iter().zip(real_l.iter()).map(|(&m, &c)| m + c).collect();
            pos_preds_l.push(smooth_fractional_octave(&grid.freqs_hz, &p, 1.0 / 6.0)?);
        }
        let mut pos_preds_r = Vec::with_capacity(design.inspection.right.per_position_raw_db.len());
        for pos_raw in &design.inspection.right.per_position_raw_db {
            let p: Vec<f64> = pos_raw.iter().zip(real_r.iter()).map(|(&m, &c)| m + c).collect();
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

        for (pred6, pos_preds, tgt6, real_c, meas_sm, tgt, ng, corr, eff_lo, lf_rolloff) in channels {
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

    // C5: measure actual pre-ringing energy before folded onset on both realized FIRs (RC6).
    // When crossover all-pass phase linearization is enabled, causal pre-alignment energy sits inside
    // the budgeted bulk_delay window (verifying zero wrap-around before the window's leading edge);
    // real acoustic pre-ringing is then verified in-room by T4/C5.
    let c5_guard_352 = if cfg.design.crossover_phase_linearize {
        (cfg.design.crossover_phase_bulk_delay_ms * 1e-3 * 0.75 * f64::from(f352.sample_rate_hz))
            .round() as usize
    } else {
        0
    };
    let c5_guard_384 = if cfg.design.crossover_phase_linearize {
        (cfg.design.crossover_phase_bulk_delay_ms * 1e-3 * 0.75 * f64::from(f384.sample_rate_hz))
            .round() as usize
    } else {
        0
    };
    let c5_vals = [
        measure_pre_ringing_db(
            &f352.left,
            (f352.folded_delay_samples.0.round() as usize).saturating_sub(c5_guard_352),
        ),
        measure_pre_ringing_db(
            &f352.right,
            (f352.folded_delay_samples.1.round() as usize).saturating_sub(c5_guard_352),
        ),
        measure_pre_ringing_db(
            &f384.left,
            (f384.folded_delay_samples.0.round() as usize).saturating_sub(c5_guard_384),
        ),
        measure_pre_ringing_db(
            &f384.right,
            (f384.folded_delay_samples.1.round() as usize).saturating_sub(c5_guard_384),
        ),
    ];
    let c5_pre_ringing_db = if c5_vals.iter().any(|v| !v.is_finite()) {
        f64::NAN
    } else {
        c5_vals.into_iter().fold(f64::NEG_INFINITY, f64::max)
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
    let c5_limit_db = if cfg.design.crossover_phase_linearize { -40.0 } else { -120.0 };
    let c5_pass = c5_pre_ringing_db.is_finite() && c5_pre_ringing_db <= c5_limit_db;
    let c6_delay_tol_samples = if cfg.design.crossover_phase_linearize { 24.0 } else { 1.0 };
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
            summary: format!("per-position / spatial max err = {:.2} dB (<=2.0)", c2_spatial),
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
                let sbir_bins =
                    design.inspection.left.sbir_guarded_bins + design.inspection.right.sbir_guarded_bins;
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
                "measured pre-ringing before causal onset = {:.1} dB (<={:.0} dB)",
                c5_pre_ringing_db, c5_limit_db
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
                f352.ultrasonic_max_dev_db, f384.ultrasonic_max_dev_db, truncation_error_db, MAX_TRUNCATION_ERROR_DB
            ),
        },
    ];
    let all_passed = checks.iter().all(|c| c.passed);

    let boost_map = build_boost_map(f384)?;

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
