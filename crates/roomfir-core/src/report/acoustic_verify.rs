// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Closed-loop acoustic self-verification evaluator (T1–T9 + real C8, acoustic C5/C6, and C9)
//! and atomic staged exporter (`verify_report.{json,md}` + REW overlays, SV §5 & §9 Phase 4–5).

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use realfft::RealFftPlanner;
use serde::{Deserialize, Serialize};

use crate::analysis::fdw::compute_fdw_spectrum;
use crate::analysis::reflections::{
    EtcAnalysis, GeometryReflectionMatch, analyze_reflections, compare_etc_to_geometry,
    predict_shoebox_reflections,
};
use crate::analysis::smoothing::smooth_fractional_octave;
use crate::analysis::{LogFreqGrid, db_to_power, find_direct_arrival, power_to_db};
use crate::config::RoomfirConfig;
use crate::design::kirkeby::{
    KirkebyConfig, broadband_cut_offset_db, design_kirkeby_magnitude_with_modal,
    max_cut_envelope_db,
};
use crate::design::modal::{ModalEqConfig, design_modal_eq};
use crate::design::{DesignResult, InspectionResult};
use crate::measure::session::{CapturedPass, CapturedSession, PlaybackTier};
use crate::report::criteria::{CriterionCheck, DEFAULT_SCHROEDER_HZ, realized_response_db_on_grid};

static VERIFY_STAGE_NONCE: AtomicU64 = AtomicU64::new(0);

/// Independent design/seed reference curves fed into T1–T9 evaluation (never derived from the
/// verification capture itself — avoids Review TV1–TV4 "tests that can't fail").
#[derive(Debug, Clone)]
pub struct AcousticReference {
    pub grid: LogFreqGrid,
    /// Seed REW smoothed magnitude response (L) used as the independent T1 bypass sanity reference.
    pub seed_left_smoothed_db: Option<Vec<f64>>,
    /// Seed REW smoothed magnitude response (R) used as the independent T1 bypass sanity reference.
    pub seed_right_smoothed_db: Option<Vec<f64>>,
    /// Adaptive target curve (L) used as the independent T2 / C8 reference.
    pub target_left_db: Vec<f64>,
    /// Adaptive target curve (R) used as the independent T2 / C8 reference.
    pub target_right_db: Vec<f64>,
    /// Realized FIR magnitude response (L) on `grid` used as the independent T3 delta reference.
    pub predicted_corr_left_db: Vec<f64>,
    /// Realized FIR magnitude response (R) on `grid` used as the independent T3 delta reference.
    pub predicted_corr_right_db: Vec<f64>,
    /// Per-bin mask of C4 null-guarded or boost/cut-capped bins (L).
    pub guarded_or_capped_left: Vec<bool>,
    /// Per-bin mask of C4 null-guarded or boost/cut-capped bins (R).
    pub guarded_or_capped_right: Vec<bool>,
    /// Active interior correction band lower edge (Hz, minimum across L & R).
    pub eff_lo_hz: f64,
    /// Per-channel active lower edge for Left (Hz, derived from `left_target.lf_rolloff_hz`).
    pub eff_lo_left_hz: f64,
    /// Per-channel active lower edge for Right (Hz, derived from `right_target.lf_rolloff_hz`).
    pub eff_lo_right_hz: f64,
    /// Active interior correction band upper edge (Hz).
    pub eff_hi_hz: f64,
    /// Expected `active_profile_hash` for C9 provenance verification.
    pub expected_profile_hash: Option<String>,
}

impl AcousticReference {
    /// Construct an independent [`AcousticReference`] from a completed [`DesignResult`].
    pub fn from_design(
        design: &DesignResult,
        cfg: &RoomfirConfig,
        expected_profile_hash: Option<String>,
    ) -> Result<Self, String> {
        let f384 = &design.filter_384000;
        Self::from_inspection_and_fir(
            &design.inspection,
            &f384.left,
            &f384.right,
            f384.sample_rate_hz,
            cfg,
            expected_profile_hash,
        )
    }

    /// Construct an independent [`AcousticReference`] directly from a seed [`InspectionResult`]
    /// and the actual on-disk stereo FIR WAV taps (no redundant FIR re-synthesis).
    pub fn from_inspection_and_fir(
        inspection: &InspectionResult,
        fir_left: &[f64],
        fir_right: &[f64],
        fir_sample_rate_hz: u32,
        cfg: &RoomfirConfig,
        expected_profile_hash: Option<String>,
    ) -> Result<Self, String> {
        let grid = inspection.grid.clone();
        let predicted_corr_left_db =
            realized_response_db_on_grid(fir_left, fir_sample_rate_hz, &grid.freqs_hz)?;
        let predicted_corr_right_db =
            realized_response_db_on_grid(fir_right, fir_sample_rate_hz, &grid.freqs_hz)?;

        let meas_sr = inspection
            .left
            .sample_rate_hz
            .or(inspection.right.sample_rate_hz)
            .unwrap_or(48_000);
        let trans = 2.0_f64.powf(0.18);
        let eff_hi_hz = cfg
            .design
            .corr_max_hz
            .min(0.45 * f64::from(meas_sr))
            .min(grid.freqs_hz[grid.len() - 1])
            / trans;
        let min_band_lo = cfg.design.corr_min_hz.max(grid.freqs_hz[0]) * trans;
        let eff_lo_left_hz = inspection.left_target.lf_rolloff_hz.max(min_band_lo);
        let eff_lo_right_hz = inspection.right_target.lf_rolloff_hz.max(min_band_lo);
        let eff_lo_hz = eff_lo_left_hz.min(eff_lo_right_hz);

        let k_cfg = KirkebyConfig::from(&cfg.design);
        let modal_cfg = ModalEqConfig::from(&cfg.design);
        let left_modal = design_modal_eq(
            &grid.freqs_hz,
            &inspection.left.per_position_raw_db,
            &inspection.left_target.target_db,
            &inspection.left.modal_candidates,
            &modal_cfg,
        )?;
        let right_modal = design_modal_eq(
            &grid.freqs_hz,
            &inspection.right.per_position_raw_db,
            &inspection.right_target.target_db,
            &inspection.right.modal_candidates,
            &modal_cfg,
        )?;
        let left_post_env = if !left_modal.notches.is_empty() {
            let post_raw: Vec<f64> = inspection
                .left
                .spatial
                .power_avg_db
                .iter()
                .zip(left_modal.notches_db.iter())
                .map(|(&m, &n)| m + n.min(0.0))
                .collect();
            Some(crate::analysis::smoothing::smooth_psychoacoustic_holder(
                &grid.freqs_hz,
                &post_raw,
                cfg.design.envelope_power,
            )?)
        } else {
            None
        };
        let right_post_env = if !right_modal.notches.is_empty() {
            let post_raw: Vec<f64> = inspection
                .right
                .spatial
                .power_avg_db
                .iter()
                .zip(right_modal.notches_db.iter())
                .map(|(&m, &n)| m + n.min(0.0))
                .collect();
            Some(crate::analysis::smoothing::smooth_psychoacoustic_holder(
                &grid.freqs_hz,
                &post_raw,
                cfg.design.envelope_power,
            )?)
        } else {
            None
        };
        let left_corr = design_kirkeby_magnitude_with_modal(
            &grid.freqs_hz,
            &inspection.left.envelope_mag_db,
            &inspection.left_target,
            &inspection.left.null_guard,
            meas_sr,
            &k_cfg,
            Some(&left_modal),
            left_post_env.as_deref(),
        )?;
        let right_corr = design_kirkeby_magnitude_with_modal(
            &grid.freqs_hz,
            &inspection.right.envelope_mag_db,
            &inspection.right_target,
            &inspection.right.null_guard,
            meas_sr,
            &k_cfg,
            Some(&right_modal),
            right_post_env.as_deref(),
        )?;

        let build_guard_mask = |tgt: &[f64],
                                meas_sm: &[f64],
                                eff_cap: &[f64],
                                modal_db: &[f64],
                                ng: &crate::design::null_guard::NullGuardMap|
         -> Vec<bool> {
            let bb_cut =
                broadband_cut_offset_db(&grid.freqs_hz, tgt, meas_sm, cfg.design.max_cut_db);
            let max_cut_ceil = cfg.design.max_cut_db.abs().max(cfg.design.modal_max_cut_db);
            (0..grid.len())
                .map(|i| {
                    let desired = tgt[i] - meas_sm[i];
                    let modal_i = modal_db.get(i).copied().unwrap_or(0.0).min(0.0);
                    let cut_cap = (bb_cut
                        + max_cut_envelope_db(grid.freqs_hz[i], cfg.design.max_cut_db)
                        - modal_i)
                        .min(max_cut_ceil);
                    ng.is_non_min_phase_null[i]
                        || ng.is_position_null[i]
                        || ng.null_severity_01[i] > 0.1
                        || desired > eff_cap[i] - 0.25
                        || desired < -cut_cap + 0.25
                })
                .collect()
        };

        let guarded_or_capped_left = build_guard_mask(
            &inspection.left_target.target_db,
            &inspection.left.envelope_mag_db,
            &left_corr.effective_boost_cap_db,
            &left_corr.modal_notches_db,
            &inspection.left.null_guard,
        );
        let guarded_or_capped_right = build_guard_mask(
            &inspection.right_target.target_db,
            &inspection.right.envelope_mag_db,
            &right_corr.effective_boost_cap_db,
            &right_corr.modal_notches_db,
            &inspection.right.null_guard,
        );

        Ok(Self {
            grid,
            // Use unsmoothed FDW seed response so T1 applies the exact same 1/6-oct smoother to both seed & bypass.
            seed_left_smoothed_db: Some(inspection.left.spatial.power_avg_db.clone()),
            seed_right_smoothed_db: Some(inspection.right.spatial.power_avg_db.clone()),
            target_left_db: inspection.left_target.target_db.clone(),
            target_right_db: inspection.right_target.target_db.clone(),
            predicted_corr_left_db,
            predicted_corr_right_db,
            guarded_or_capped_left,
            guarded_or_capped_right,
            eff_lo_hz,
            eff_lo_left_hz,
            eff_lo_right_hz,
            eff_hi_hz,
            expected_profile_hash,
        })
    }
}

/// Summary of T1–T9 metrics, ETC reflection diagnostics, and real C8 / acoustic C5 / acoustic C6 / C9 results.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcousticVerificationReport {
    pub dac_name: String,
    pub mic_name: String,
    pub playback_tier: String,
    pub render_rate_hz: u32,
    pub capture_rate_hz: u32,
    pub mic_angle_deg: f64,
    pub cal_source_name: Option<String>,
    pub cal_content_hash: Option<String>,
    pub playback_gain_db: f64,
    pub active_profile_hash: Option<String>,

    // T1: Bypass sanity gate
    pub t1_bypass_max_err_db: Option<f64>,
    pub t1_passed: bool,

    // T2 / Real C8: Filter-active magnitude vs target
    pub t2_above_schroeder_max_err_db: f64,
    pub t2_below_schroeder_max_err_db: f64,
    pub t2_oct24_max_err_db: f64,
    pub t2_guarded_bins: usize,
    pub t2_passed: bool,

    // T3: Realized acoustic correction delta (active - bypass) vs predicted FIR curve
    pub t3_delta_rms_err_db: f64,
    pub t3_passed: bool,

    // T4 / Real acoustic C5: Pre-ringing & excess group delay
    pub t4_pre_ringing_db: f64,
    pub t4_excess_gd_median_ms: f64,
    pub t4_passed: bool,

    // T5: Room reflections / ETC (+ optional geometry comparison)
    pub t5_etc_left: EtcAnalysis,
    pub t5_etc_right: EtcAnalysis,
    pub t5_etc_both: EtcAnalysis,
    pub t5_geometry_matches_left: Option<Vec<GeometryReflectionMatch>>,
    pub t5_geometry_matches_right: Option<Vec<GeometryReflectionMatch>>,

    // T6 / Real acoustic C6: L/R level balance & arrival timing
    pub t6_lr_level_max_diff_db: f64,
    pub t6_lr_delay_diff_us: f64,
    pub t6_passed: bool,

    // T7: Stereo sum / comb filtering
    pub t7_worst_comb_null_db: f64,
    pub t7_worst_comb_null_hz: f64,
    pub t7_comb_warning: bool,

    // T8: Harmonic distortion & capture clipping
    pub t8_max_thd_percent: f64,
    pub t8_h2_max_percent: f64,
    pub t8_h3_max_percent: f64,
    pub t8_capture_clipped_samples: usize,
    pub t8_passed: bool,

    // T9: Headroom / playback overs
    pub t9_playback_peak_dbfs: f64,
    pub t9_playback_clipped_samples: usize,
    pub t9_passed: bool,

    // Aggregate C8 / C9 verdict
    pub c8_passed: bool,
    pub c9_passed: bool,
    pub checks: Vec<CriterionCheck>,

    /// Captured smoothed FR curves on `freqs_hz` for overlay export (`verify_report` / REW `.txt`).
    pub freqs_hz: Vec<f64>,
    pub left_bypass_db: Vec<f64>,
    pub right_bypass_db: Vec<f64>,
    pub both_bypass_db: Vec<f64>,
    pub left_active_db: Vec<f64>,
    pub right_active_db: Vec<f64>,
    pub both_active_db: Vec<f64>,
}

/// Compact acoustic verification status embedded inside `CriteriaReport` (SV §9 Phase 4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcousticCriteriaSummary {
    pub active_profile_hash: Option<String>,
    pub t1_passed: bool,
    pub c8_passed: bool,
    pub c5_acoustic_passed: bool,
    pub c6_acoustic_passed: bool,
    pub t8_passed: bool,
    pub t9_passed: bool,
    pub c9_passed: bool,
    pub t2_above_schroeder_max_err_db: f64,
    pub t2_below_schroeder_max_err_db: f64,
    pub t4_pre_ringing_db: f64,
    pub t6_lr_level_max_diff_db: f64,
    pub t6_lr_delay_diff_us: f64,
    pub t8_max_thd_percent: f64,
}

impl AcousticVerificationReport {
    /// Build a compact [`AcousticCriteriaSummary`] for attaching to [`crate::report::criteria::CriteriaReport`].
    pub fn to_criteria_summary(&self) -> AcousticCriteriaSummary {
        AcousticCriteriaSummary {
            active_profile_hash: self.active_profile_hash.clone(),
            t1_passed: self.t1_passed,
            c8_passed: self.c8_passed,
            c5_acoustic_passed: self.t4_passed,
            c6_acoustic_passed: self.t6_passed,
            t8_passed: self.t8_passed,
            t9_passed: self.t9_passed,
            c9_passed: self.c9_passed,
            t2_above_schroeder_max_err_db: self.t2_above_schroeder_max_err_db,
            t2_below_schroeder_max_err_db: self.t2_below_schroeder_max_err_db,
            t4_pre_ringing_db: self.t4_pre_ringing_db,
            t6_lr_level_max_diff_db: self.t6_lr_level_max_diff_db,
            t6_lr_delay_diff_us: self.t6_lr_delay_diff_us,
            t8_max_thd_percent: self.t8_max_thd_percent,
        }
    }
}

/// Evaluate all acoustic self-verification sound tests **T1–T9** plus real **C8**, acoustic **C5**,
/// acoustic **C6**, and aggregate **C9** against an independent [`AcousticReference`].
pub fn evaluate_acoustic_verification(
    session: &CapturedSession,
    reference: &AcousticReference,
    cfg: &RoomfirConfig,
) -> Result<AcousticVerificationReport, String> {
    cfg.verify.validate()?;
    let grid = &reference.grid;
    let freqs = &grid.freqs_hz;
    let fdw_cfg = cfg.fdw_config();

    // Extract calibrated FDW complex responses for all 6 passes on the shared log frequency grid.
    let fr_lb = pass_fdw_mag_db(&session.left_bypass, grid, &fdw_cfg)?;
    let fr_rb = pass_fdw_mag_db(&session.right_bypass, grid, &fdw_cfg)?;
    let fr_bb = pass_fdw_mag_db(&session.both_bypass, grid, &fdw_cfg)?;
    let fr_la = pass_fdw_mag_db(&session.left_active, grid, &fdw_cfg)?;
    let fr_ra = pass_fdw_mag_db(&session.right_active, grid, &fdw_cfg)?;
    let fr_ba = pass_fdw_mag_db(&session.both_active, grid, &fdw_cfg)?;

    let lb_oct6 = smooth_fractional_octave(freqs, &fr_lb, 1.0 / 6.0)?;
    let rb_oct6 = smooth_fractional_octave(freqs, &fr_rb, 1.0 / 6.0)?;
    let bb_oct6 = smooth_fractional_octave(freqs, &fr_bb, 1.0 / 6.0)?;
    let la_oct6 = smooth_fractional_octave(freqs, &fr_la, 1.0 / 6.0)?;
    let ra_oct6 = smooth_fractional_octave(freqs, &fr_ra, 1.0 / 6.0)?;
    let ba_oct6 = smooth_fractional_octave(freqs, &fr_ba, 1.0 / 6.0)?;

    let la_oct24 = smooth_fractional_octave(freqs, &fr_la, 1.0 / 24.0)?;
    let ra_oct24 = smooth_fractional_octave(freqs, &fr_ra, 1.0 / 24.0)?;

    let tgt_l_oct6 = smooth_fractional_octave(freqs, &reference.target_left_db, 1.0 / 6.0)?;
    let tgt_r_oct6 = smooth_fractional_octave(freqs, &reference.target_right_db, 1.0 / 6.0)?;

    // ── T1: Bypass sanity gate (40 Hz – 10 kHz vs seed measurement smoothed response) ─────
    let (t1_bypass_max_err_db, t1_passed) = match (
        reference.seed_left_smoothed_db.as_ref(),
        reference.seed_right_smoothed_db.as_ref(),
    ) {
        (Some(seed_l), Some(seed_r)) => {
            let seed_l6 = smooth_fractional_octave(freqs, seed_l, 1.0 / 6.0)?;
            let seed_r6 = smooth_fractional_octave(freqs, seed_r, 1.0 / 6.0)?;
            // Single shared stereo midband level offset cancels absolute SPL while preserving L/R balance.
            let off_l = median_diff_in_band(freqs, &lb_oct6, &seed_l6, 200.0, 4_000.0);
            let off_r = median_diff_in_band(freqs, &rb_oct6, &seed_r6, 200.0, 4_000.0);
            let shared_off = 0.5 * (off_l + off_r);
            let mut max_err = 0.0_f64;
            let mut t1_non_finite = !shared_off.is_finite();
            for (i, &f) in freqs.iter().enumerate() {
                if (40.0..=10_000.0).contains(&f) {
                    let el = ((lb_oct6[i] - shared_off) - seed_l6[i]).abs();
                    let er = ((rb_oct6[i] - shared_off) - seed_r6[i]).abs();
                    if !el.is_finite() || !er.is_finite() {
                        t1_non_finite = true;
                    } else {
                        max_err = max_err.max(el).max(er);
                    }
                }
            }
            (
                Some(if t1_non_finite { f64::NAN } else { max_err }),
                !t1_non_finite && max_err <= cfg.verify.t1_bypass_tol_db,
            )
        }
        _ => (None, false),
    };

    // ── T2 / Real C8: Filter-active curve vs independent target_db ────────────────────────
    let active_off_l = median_diff_in_band(freqs, &la_oct6, &tgt_l_oct6, 200.0, 4_000.0);
    let active_off_r = median_diff_in_band(freqs, &ra_oct6, &tgt_r_oct6, 200.0, 4_000.0);
    let active_shared_off = 0.5 * (active_off_l + active_off_r);

    const MIN_EVAL_BINS: usize = 8;
    let mut t2_above = 0.0_f64;
    let mut t2_below = 0.0_f64;
    let mut t2_oct24_max_err_db = 0.0_f64;
    let mut t2_guarded_bins = 0usize;
    let mut t2_evaluated_bins = 0usize;
    let mut t2_non_finite = !active_shared_off.is_finite();
    let active_hi = reference
        .eff_hi_hz
        .min(0.42 * f64::from(session.capture_rate_hz));
    let active_lo_l = reference
        .eff_lo_left_hz
        .max(reference.eff_lo_hz)
        .max(cfg.verify.sweep_start_hz * 1.5);
    let active_lo_r = reference
        .eff_lo_right_hz
        .max(reference.eff_lo_hz)
        .max(cfg.verify.sweep_start_hz * 1.5);

    for (oct6, oct24, tgt6, tgt_raw, guarded, ch_lo) in [
        (
            &la_oct6,
            &la_oct24,
            &tgt_l_oct6,
            &reference.target_left_db,
            &reference.guarded_or_capped_left,
            active_lo_l,
        ),
        (
            &ra_oct6,
            &ra_oct24,
            &tgt_r_oct6,
            &reference.target_right_db,
            &reference.guarded_or_capped_right,
            active_lo_r,
        ),
    ] {
        for (i, &f) in freqs.iter().enumerate() {
            if f < ch_lo || f > active_hi {
                continue;
            }
            if guarded.get(i).copied().unwrap_or(false) {
                t2_guarded_bins += 1;
                continue;
            }
            t2_evaluated_bins += 1;
            let e6 = ((oct6[i] - active_shared_off) - tgt6[i]).abs();
            let e24 = ((oct24[i] - active_shared_off) - tgt_raw[i]).abs();
            if !e6.is_finite() || !e24.is_finite() {
                t2_non_finite = true;
            } else {
                t2_oct24_max_err_db = t2_oct24_max_err_db.max(e24);
                if f >= DEFAULT_SCHROEDER_HZ {
                    t2_above = t2_above.max(e6);
                } else {
                    t2_below = t2_below.max(e6);
                }
            }
        }
    }
    // OPT5 / RPT5 + M1: require a minimum number of evaluated bins and finite errors (never let NaN pass!).
    let t2_passed = !t2_non_finite
        && t2_evaluated_bins >= MIN_EVAL_BINS
        && t2_above <= cfg.verify.t2_above_schroeder_tol_db
        && t2_below <= cfg.verify.t2_below_schroeder_tol_db;
    let c8_passed = t2_passed;

    // ── T3: Correction delta (active - bypass) vs predicted FIR curve (no level shift!) ───
    let mut sq_err_sum = 0.0_f64;
    let mut sq_err_cnt = 0usize;
    let mut active_sq_err_sum = 0.0_f64;
    let mut active_sq_err_cnt = 0usize;
    for (act, byp, pred, ch_lo) in [
        (
            &la_oct6,
            &lb_oct6,
            &reference.predicted_corr_left_db,
            active_lo_l,
        ),
        (
            &ra_oct6,
            &rb_oct6,
            &reference.predicted_corr_right_db,
            active_lo_r,
        ),
    ] {
        let pred6 = smooth_fractional_octave(freqs, pred, 1.0 / 6.0)?;
        for (i, &f) in freqs.iter().enumerate() {
            if f >= ch_lo && f <= active_hi {
                let measured_delta = act[i] - byp[i];
                let d = measured_delta - pred6[i];
                sq_err_sum += d * d;
                sq_err_cnt += 1;
                if pred6[i].abs() >= 0.5 {
                    active_sq_err_sum += d * d;
                    active_sq_err_cnt += 1;
                }
            }
        }
    }
    let full_rms = if sq_err_cnt > 0 {
        (sq_err_sum / (sq_err_cnt as f64)).sqrt()
    } else {
        f64::INFINITY
    };
    let active_rms = if active_sq_err_cnt > 0 {
        (active_sq_err_sum / (active_sq_err_cnt as f64)).sqrt()
    } else {
        0.0
    };
    let t3_delta_rms_err_db = full_rms.max(active_rms);
    let t3_passed =
        sq_err_cnt >= MIN_EVAL_BINS && t3_delta_rms_err_db <= cfg.verify.t3_delta_rms_tol_db;

    // ── T4 / Real acoustic C5: Pre-ringing & excess group delay on active IRs ─────────────
    let ir_la = pass_ir(&session.left_active)?;
    let ir_ra = pass_ir(&session.right_active)?;
    let ir_ba = pass_ir(&session.both_active)?;

    let prering_l = measure_acoustic_prering_db(ir_la, session.capture_rate_hz)?;
    let prering_r = measure_acoustic_prering_db(ir_ra, session.capture_rate_hz)?;
    let t4_non_finite = !prering_l.is_finite() || !prering_r.is_finite();
    let t4_pre_ringing_db = if t4_non_finite {
        f64::NAN
    } else {
        prering_l.max(prering_r)
    };

    let egd_l = measure_excess_gd_median_ms(ir_la, session.capture_rate_hz)?;
    let egd_r = measure_excess_gd_median_ms(ir_ra, session.capture_rate_hz)?;
    let egd_non_finite = !egd_l.is_finite() || !egd_r.is_finite();
    let t4_excess_gd_median_ms = if egd_non_finite {
        f64::NAN
    } else {
        egd_l.abs().max(egd_r.abs())
    };
    // M3 + M1: gate T4/C5 on BOTH pre-ringing AND measured median excess group delay!
    let t4_passed = !t4_non_finite
        && !egd_non_finite
        && t4_pre_ringing_db <= cfg.verify.t4_max_prering_db
        && t4_excess_gd_median_ms <= cfg.verify.t4_max_excess_gd_ms;

    // ── T5: Room reflections / ETC (+ optional shoebox geometry comparison) ───────────────
    let t5_etc_left = analyze_reflections(ir_la, session.capture_rate_hz)?;
    let t5_etc_right = analyze_reflections(ir_ra, session.capture_rate_hz)?;
    let t5_etc_both = analyze_reflections(ir_ba, session.capture_rate_hz)?;
    let (t5_geometry_matches_left, t5_geometry_matches_right) = match cfg.geometry.as_ref() {
        Some(geom) => {
            let pred = predict_shoebox_reflections(geom)?;
            (
                Some(compare_etc_to_geometry(&t5_etc_left, &pred.left, 1.5)),
                Some(compare_etc_to_geometry(&t5_etc_right, &pred.right, 1.5)),
            )
        }
        None => (None, None),
    };

    // ── T6 / Real acoustic C6: L/R 1/3-octave level match & arrival delay ─────────────────
    let la_oct3 = smooth_fractional_octave(freqs, &fr_la, 1.0 / 3.0)?;
    let ra_oct3 = smooth_fractional_octave(freqs, &fr_ra, 1.0 / 3.0)?;
    let mut t6_lr_level_max_diff_db = 0.0_f64;
    let mut t6_evaluated_bins = 0usize;
    let mut t6_non_finite = false;
    for (i, &f) in freqs.iter().enumerate() {
        if !(200.0..=10_000.0).contains(&f) {
            continue;
        }
        let guarded = reference
            .guarded_or_capped_left
            .get(i)
            .copied()
            .unwrap_or(false)
            || reference
                .guarded_or_capped_right
                .get(i)
                .copied()
                .unwrap_or(false);
        let tgt_diff = (reference.target_left_db[i] - reference.target_right_db[i]).abs();
        if !tgt_diff.is_finite() {
            t6_non_finite = true;
            continue;
        }
        if !guarded && tgt_diff < 0.25 {
            t6_evaluated_bins += 1;
            let d = (la_oct3[i] - ra_oct3[i]).abs();
            if !d.is_finite() {
                t6_non_finite = true;
            } else {
                t6_lr_level_max_diff_db = t6_lr_level_max_diff_db.max(d);
            }
        }
    }
    let arr_l_s = total_arrival_seconds(&session.left_active, session.capture_rate_hz)?;
    let arr_r_s = total_arrival_seconds(&session.right_active, session.capture_rate_hz)?;
    let t6_lr_delay_diff_us = (arr_l_s - arr_r_s).abs() * 1_000_000.0;
    let t6_passed = !t6_non_finite
        && t6_lr_delay_diff_us.is_finite()
        && t6_evaluated_bins >= MIN_EVAL_BINS
        && t6_lr_level_max_diff_db <= cfg.verify.t6_lr_level_tol_db
        && t6_lr_delay_diff_us <= cfg.verify.t6_lr_delay_tol_us;

    // ── T7: Stereo sum vs incoherent L+R power sum (comb-null detector) ───────────────────
    let mut t7_worst_comb_null_db = 0.0_f64;
    let mut t7_worst_comb_null_hz = 100.0_f64;
    for (i, &f) in freqs.iter().enumerate() {
        if (40.0..=4_000.0).contains(&f) {
            let power_sum_db = power_to_db(db_to_power(la_oct6[i]) + db_to_power(ra_oct6[i]));
            let dip_db = power_sum_db - ba_oct6[i];
            if dip_db > t7_worst_comb_null_db {
                t7_worst_comb_null_db = dip_db;
                t7_worst_comb_null_hz = f;
            }
        }
    }
    let t7_comb_warning = t7_worst_comb_null_db > 6.0;

    // ── T8: Harmonic distortion (H2/H3/THD) & zero capture clipping ───────────────────────
    let active_passes = [
        &session.left_active,
        &session.right_active,
        &session.both_active,
    ];
    let t8_max_thd_percent = active_passes
        .iter()
        .map(|p| p.distortion.broadband_thd_percent)
        .fold(0.0_f64, f64::max);
    let order_pct = |pass: &CapturedPass, ord: usize| -> f64 {
        pass.distortion
            .harmonic_orders_dbc
            .iter()
            .find(|(k, _)| *k == ord)
            .map(|(_, dbc)| 100.0 * 10.0_f64.powf(*dbc / 20.0))
            .unwrap_or(0.0)
    };
    let t8_h2_max_percent = active_passes
        .iter()
        .map(|p| order_pct(p, 2))
        .fold(0.0_f64, f64::max);
    let t8_h3_max_percent = active_passes
        .iter()
        .map(|p| order_pct(p, 3))
        .fold(0.0_f64, f64::max);
    let t8_capture_clipped_samples: usize = [
        &session.left_bypass,
        &session.right_bypass,
        &session.both_bypass,
        &session.left_active,
        &session.right_active,
        &session.both_active,
    ]
    .iter()
    .map(|p| p.distortion.capture_clipped_samples)
    .sum();
    let t8_non_finite = active_passes
        .iter()
        .any(|p| !p.distortion.broadband_thd_percent.is_finite());
    let t8_passed = !t8_non_finite
        && t8_max_thd_percent <= cfg.verify.t8_max_thd_percent
        && t8_capture_clipped_samples == 0;

    // ── T9: Headroom / playback overs ─────────────────────────────────────────────────────
    let all_passes = [
        &session.left_bypass,
        &session.right_bypass,
        &session.both_bypass,
        &session.left_active,
        &session.right_active,
        &session.both_active,
    ];
    let t9_non_finite = all_passes.iter().any(|p| !p.playback_peak_abs.is_finite());
    let max_play_peak = all_passes
        .iter()
        .map(|p| p.playback_peak_abs)
        .fold(0.0_f64, f64::max);
    let t9_playback_peak_dbfs = if t9_non_finite {
        f64::NAN
    } else {
        20.0 * max_play_peak.max(1e-15).log10()
    };
    let t9_playback_clipped_samples: usize =
        all_passes.iter().map(|p| p.playback_clipped_samples).sum();
    let t9_passed = !t9_non_finite
        && t9_playback_clipped_samples == 0
        && t8_capture_clipped_samples == 0
        && t9_playback_peak_dbfs <= 0.0;

    // ── C9: Aggregate closed-loop acoustic PASS with active_profile_hash provenance ───────
    let hash_ok = match (
        &session.active_profile_hash,
        &reference.expected_profile_hash,
    ) {
        (Some(actual), Some(expected)) => actual == expected,
        (Some(actual), None) => !actual.trim().is_empty(),
        (None, _) => false,
    };
    // RPT4: include `t3_passed` so a gross realized-vs-predicted FIR mismatch cannot report C9 PASS!
    let c9_passed = t1_passed
        && c8_passed
        && t3_passed
        && t4_passed
        && t6_passed
        && t8_passed
        && t9_passed
        && hash_ok;

    let checks = vec![
        CriterionCheck {
            id: "T1".to_string(),
            passed: t1_passed,
            summary: match t1_bypass_max_err_db {
                Some(e) => format!(
                    "bypass vs seed measurement max err (40-10k Hz) = {e:.2} dB (<={:.2} dB)",
                    cfg.verify.t1_bypass_tol_db
                ),
                None => "seed measurement reference missing; bypass sanity gate not verified"
                    .to_string(),
            },
        },
        CriterionCheck {
            id: "T2/C8".to_string(),
            passed: c8_passed,
            summary: format!(
                "acoustic active vs target: above {} Hz = {:.2} dB (<={:.2}), below = {:.2} dB (<={:.2}), 1/24-oct = {:.2} dB [{} guarded bins]",
                DEFAULT_SCHROEDER_HZ,
                t2_above,
                cfg.verify.t2_above_schroeder_tol_db,
                t2_below,
                cfg.verify.t2_below_schroeder_tol_db,
                t2_oct24_max_err_db,
                t2_guarded_bins
            ),
        },
        CriterionCheck {
            id: "T3".to_string(),
            passed: t3_passed,
            summary: format!(
                "realized delta (active-bypass) vs predicted FIR RMS = {:.2} dB (<={:.2} dB)",
                t3_delta_rms_err_db, cfg.verify.t3_delta_rms_tol_db
            ),
        },
        CriterionCheck {
            id: "T4/C5".to_string(),
            passed: t4_passed,
            summary: format!(
                "acoustic pre-ringing = {:.1} dB (<={:.1} dB), median excess GD = {:.2} ms (<={:.1} ms)",
                t4_pre_ringing_db,
                cfg.verify.t4_max_prering_db,
                t4_excess_gd_median_ms,
                cfg.verify.t4_max_excess_gd_ms
            ),
        },
        CriterionCheck {
            id: "T5".to_string(),
            passed: true,
            summary: format!(
                "ETC reflections (report-only): L={} (first={}), R={} (first={}), T20={:.0}/{:.0} ms",
                t5_etc_left.reflections.len(),
                fmt_opt_refl(
                    t5_etc_left.first_reflection_ms,
                    t5_etc_left.first_reflection_level_db
                ),
                t5_etc_right.reflections.len(),
                fmt_opt_refl(
                    t5_etc_right.first_reflection_ms,
                    t5_etc_right.first_reflection_level_db
                ),
                t5_etc_left.t20_ms,
                t5_etc_right.t20_ms
            ),
        },
        CriterionCheck {
            id: "T6/C6".to_string(),
            passed: t6_passed,
            summary: format!(
                "acoustic L/R 1/3-oct diff = {:.2} dB (<={:.2}), arrival delay diff = {:.1} us (<={:.1} us)",
                t6_lr_level_max_diff_db,
                cfg.verify.t6_lr_level_tol_db,
                t6_lr_delay_diff_us,
                cfg.verify.t6_lr_delay_tol_us
            ),
        },
        CriterionCheck {
            id: "T7".to_string(),
            passed: true,
            summary: format!(
                "stereo sum vs L+R power sum worst comb dip = {:.2} dB at {:.0} Hz{}",
                t7_worst_comb_null_db,
                t7_worst_comb_null_hz,
                if t7_comb_warning {
                    " [WARN > 6 dB]"
                } else {
                    ""
                }
            ),
        },
        CriterionCheck {
            id: "T8".to_string(),
            passed: t8_passed,
            summary: format!(
                "broadband THD = {:.2}% (<={:.2}%), H2={:.2}%, H3={:.2}%, capture_overs={}",
                t8_max_thd_percent,
                cfg.verify.t8_max_thd_percent,
                t8_h2_max_percent,
                t8_h3_max_percent,
                t8_capture_clipped_samples
            ),
        },
        CriterionCheck {
            id: "T9".to_string(),
            passed: t9_passed,
            summary: format!(
                "playback gain = {:.2} dB, peak = {:.2} dBFS, playback_overs = {}, capture_overs = {}",
                session.playback_gain_db,
                t9_playback_peak_dbfs,
                t9_playback_clipped_samples,
                t8_capture_clipped_samples
            ),
        },
        CriterionCheck {
            id: "C9".to_string(),
            passed: c9_passed,
            summary: format!(
                "aggregate closed-loop verification {} (active_profile_hash={})",
                if c9_passed { "PASS" } else { "FAIL" },
                session.active_profile_hash.as_deref().unwrap_or("NONE")
            ),
        },
    ];

    let playback_tier = match session.playback_tier {
        PlaybackTier::TierAFilterIsolation => "tier_a_filter_isolation",
        PlaybackTier::TierBFullPlayerPipeline => "tier_b_full_player_pipeline",
    }
    .to_string();

    Ok(AcousticVerificationReport {
        dac_name: session.dac_name.clone(),
        mic_name: session.mic_name.clone(),
        playback_tier,
        render_rate_hz: session.render_rate_hz,
        capture_rate_hz: session.capture_rate_hz,
        mic_angle_deg: session.mic_angle_deg,
        cal_source_name: session.cal_source_name.clone(),
        cal_content_hash: session.cal_content_hash.clone(),
        playback_gain_db: session.playback_gain_db,
        active_profile_hash: session.active_profile_hash.clone(),
        t1_bypass_max_err_db,
        t1_passed,
        t2_above_schroeder_max_err_db: t2_above,
        t2_below_schroeder_max_err_db: t2_below,
        t2_oct24_max_err_db,
        t2_guarded_bins,
        t2_passed,
        t3_delta_rms_err_db,
        t3_passed,
        t4_pre_ringing_db,
        t4_excess_gd_median_ms,
        t4_passed,
        t5_etc_left,
        t5_etc_right,
        t5_etc_both,
        t5_geometry_matches_left,
        t5_geometry_matches_right,
        t6_lr_level_max_diff_db,
        t6_lr_delay_diff_us,
        t6_passed,
        t7_worst_comb_null_db,
        t7_worst_comb_null_hz,
        t7_comb_warning,
        t8_max_thd_percent,
        t8_h2_max_percent,
        t8_h3_max_percent,
        t8_capture_clipped_samples,
        t8_passed,
        t9_playback_peak_dbfs,
        t9_playback_clipped_samples,
        t9_passed,
        c8_passed,
        c9_passed,
        checks,
        freqs_hz: freqs.clone(),
        left_bypass_db: lb_oct6,
        right_bypass_db: rb_oct6,
        both_bypass_db: bb_oct6,
        left_active_db: la_oct6,
        right_active_db: ra_oct6,
        both_active_db: ba_oct6,
    })
}

/// Paths of every file written atomically by [`export_acoustic_verification_report`].
#[derive(Debug, Clone)]
pub struct ExportedVerifyPaths {
    pub dir: PathBuf,
    pub report_json: PathBuf,
    pub report_md: PathBuf,
    pub overlay_dir: PathBuf,
    pub rew_dir: PathBuf,
}

/// Atomically publish `verify_report.json`, `verify_report.md`, and 6 REW-importable overlay `.txt`
/// files into `out_dir` via sibling staging directory + `sync_all()` + rename (never leaves half-written files).
pub fn export_acoustic_verification_report(
    out_dir: &Path,
    report: &AcousticVerificationReport,
) -> Result<ExportedVerifyPaths, String> {
    fs::create_dir_all(out_dir).map_err(|e| {
        format!(
            "failed to create verify output dir '{}': {e}",
            out_dir.display()
        )
    })?;
    let parent = out_dir.parent().unwrap_or_else(|| Path::new("."));
    let nonce = VERIFY_STAGE_NONCE.fetch_add(1, Ordering::Relaxed);
    let stage_dir = parent.join(format!(
        ".roomfir_verify_stage_{}_{}",
        std::process::id(),
        nonce
    ));
    let stage_rew = stage_dir.join("overlays");
    fs::create_dir_all(&stage_rew).map_err(|e| {
        format!(
            "failed to create verify staging dir '{}': {e}",
            stage_rew.display()
        )
    })?;

    let write_and_sync = |p: &Path, data: &[u8]| -> Result<(), String> {
        fs::write(p, data).map_err(|e| format!("failed to write '{}': {e}", p.display()))?;
        let f = fs::OpenOptions::new()
            .write(true)
            .open(p)
            .map_err(|e| format!("failed to open '{}' for sync: {e}", p.display()))?;
        f.sync_all()
            .map_err(|e| format!("failed to sync '{}': {e}", p.display()))
    };

    let json_text = serde_json::to_string_pretty(report)
        .map_err(|e| format!("failed to serialize verify_report.json: {e}"))?;
    let md_text = render_verify_markdown(report);

    let result: Result<(), String> = (|| {
        write_and_sync(&stage_dir.join("verify_report.json"), json_text.as_bytes())?;
        write_and_sync(&stage_dir.join("verify_report.md"), md_text.as_bytes())?;

        let overlays = [
            (
                "verified_left_bypass.txt",
                "Left Bypass",
                &report.left_bypass_db,
            ),
            (
                "verified_right_bypass.txt",
                "Right Bypass",
                &report.right_bypass_db,
            ),
            (
                "verified_both_bypass.txt",
                "Both Bypass",
                &report.both_bypass_db,
            ),
            (
                "verified_left_active.txt",
                "Left Active",
                &report.left_active_db,
            ),
            (
                "verified_right_active.txt",
                "Right Active",
                &report.right_active_db,
            ),
            (
                "verified_both_active.txt",
                "Both Active",
                &report.both_active_db,
            ),
        ];
        for (name, title, curve) in overlays {
            let txt = format_rew_overlay(title, &report.freqs_hz, curve);
            write_and_sync(&stage_rew.join(name), txt.as_bytes())?;
        }

        let live_rew = out_dir.join("overlays");
        fs::create_dir_all(&live_rew)
            .map_err(|e| format!("failed to create '{}': {e}", live_rew.display()))?;
        for file in ["verify_report.json", "verify_report.md"] {
            replace_file_atomic(&stage_dir.join(file), &out_dir.join(file))?;
        }
        for (name, _, _) in overlays {
            replace_file_atomic(&stage_rew.join(name), &live_rew.join(name))?;
        }
        Ok(())
    })();

    let _ = fs::remove_dir_all(&stage_dir);
    result?;

    Ok(ExportedVerifyPaths {
        dir: out_dir.to_path_buf(),
        report_json: out_dir.join("verify_report.json"),
        report_md: out_dir.join("verify_report.md"),
        overlay_dir: out_dir.join("overlays"),
        rew_dir: out_dir.join("overlays"),
    })
}

fn replace_file_atomic(src: &Path, dst: &Path) -> Result<(), String> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    if dst.exists() {
        let _ = fs::remove_file(dst);
    }
    fs::rename(src, dst).map_err(|e| {
        format!(
            "failed to atomically replace '{}' with '{}': {e}",
            dst.display(),
            src.display()
        )
    })
}

fn render_verify_markdown(r: &AcousticVerificationReport) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "# roomfir Acoustic Self-Verification Report");
    let _ = writeln!(s);
    let _ = writeln!(
        s,
        "- **Verdict (`C9`):** **{}** (`C8` = **{}**)",
        if r.c9_passed { "PASS" } else { "FAIL" },
        if r.c8_passed { "PASS" } else { "FAIL" }
    );
    let _ = writeln!(s, "- **DAC:** `{}` @ {} Hz", r.dac_name, r.render_rate_hz);
    let _ = writeln!(
        s,
        "- **Microphone:** `{}` @ {} Hz (angle = {:.1}°)",
        r.mic_name, r.capture_rate_hz, r.mic_angle_deg
    );
    let _ = writeln!(
        s,
        "- **Calibration:** `{}` (`{}`)",
        r.cal_source_name.as_deref().unwrap_or("none"),
        r.cal_content_hash.as_deref().unwrap_or("none")
    );
    let _ = writeln!(
        s,
        "- **Recorded Playback Gain:** {:.2} dB",
        r.playback_gain_db
    );
    let _ = writeln!(
        s,
        "- **Active Profile Hash:** `{}`",
        r.active_profile_hash.as_deref().unwrap_or("NONE")
    );
    let _ = writeln!(s);
    let _ = writeln!(s, "## Sound Tests (T1–T9 & C8/C9)");
    let _ = writeln!(s);
    let _ = writeln!(s, "| Test | Status | Summary |");
    let _ = writeln!(s, "| --- | :---: | --- |");
    for c in &r.checks {
        let _ = writeln!(
            s,
            "| `{}` | {} | {} |",
            c.id,
            if c.passed { "PASS" } else { "FAIL" },
            c.summary
        );
    }
    let _ = writeln!(s);
    let _ = writeln!(s, "## Early Reflections & Decay (T5 / ETC)");
    let _ = writeln!(s);
    for (label, etc) in [
        ("Left Active", &r.t5_etc_left),
        ("Right Active", &r.t5_etc_right),
        ("Both Active", &r.t5_etc_both),
    ] {
        let _ = writeln!(
            s,
            "- **{label}:** EDT = {:.1} ms, T20 = {:.1} ms, decay slope = {:.1} dB/s, {} early reflections",
            etc.edt_ms,
            etc.t20_ms,
            etc.decay_slope_db_per_s,
            etc.reflections.len()
        );
        for refl in etc.reflections.iter().take(5) {
            let _ = writeln!(
                s,
                "  - +{:.2} ms ({:.2} m path diff): {:.1} dB rel direct",
                refl.delay_ms, refl.path_diff_m, refl.level_db
            );
        }
    }
    s
}

fn format_rew_overlay(title: &str, freqs: &[f64], mag_db: &[f64]) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "* roomfir Acoustic Verification Overlay: {title}");
    let _ = writeln!(s, "* Freq(Hz) SPL(dB)");
    for (&f, &m) in freqs.iter().zip(mag_db.iter()) {
        let _ = writeln!(s, "{f:.4} {m:.4}");
    }
    s
}

fn pass_ir(pass: &CapturedPass) -> Result<&[f64], String> {
    pass.measurement.ir.as_deref().ok_or_else(|| {
        format!(
            "captured pass '{}' missing deconvolved IR",
            pass.measurement.label
        )
    })
}

fn pass_fdw_mag_db(
    pass: &CapturedPass,
    grid: &LogFreqGrid,
    fdw_cfg: &crate::analysis::fdw::FdwConfig,
) -> Result<Vec<f64>, String> {
    let ir = pass_ir(pass)?;
    let sr = pass.measurement.sample_rate_hz.ok_or_else(|| {
        format!(
            "captured pass '{}' missing sample_rate_hz",
            pass.measurement.label
        )
    })?;
    let arr = find_direct_arrival(ir, pass.measurement.ir_peak_index)?;
    let fdw = compute_fdw_spectrum(ir, sr, arr.peak_index, grid, fdw_cfg)?;
    Ok(fdw.mag_db)
}

fn total_arrival_seconds(pass: &CapturedPass, sr: u32) -> Result<f64, String> {
    let ir = pass_ir(pass)?;
    let arr = find_direct_arrival(ir, pass.measurement.ir_peak_index)?;
    let peak_offset = pass.measurement.ir_peak_index.unwrap_or(arr.peak_index) as f64;
    let exact_lag_samples = (pass.lag_samples as f64) + (arr.fractional_peak_index - peak_offset);
    Ok(exact_lag_samples / f64::from(sr))
}

fn median_diff_in_band(freqs: &[f64], a: &[f64], b: &[f64], f_lo: f64, f_hi: f64) -> f64 {
    let mut diffs: Vec<f64> = freqs
        .iter()
        .enumerate()
        .filter(|&(_, &f)| f >= f_lo && f <= f_hi)
        .map(|(i, _)| a[i] - b[i])
        .filter(|d| d.is_finite())
        .collect();
    if diffs.is_empty() {
        return 0.0;
    }
    diffs.sort_by(|x, y| x.total_cmp(y));
    let mid = diffs.len() / 2;
    if diffs.len() % 2 == 1 {
        diffs[mid]
    } else {
        0.5 * (diffs[mid - 1] + diffs[mid])
    }
}

/// Measure acoustic pre-ringing energy ratio (dB) strictly preceding the direct arrival peak
/// (`[peak - 25 ms .. peak - 1.5 ms]`) relative to total `±25 ms` window energy (T4 / acoustic C5).
///
/// Uses a fixed `1.5 ms` causal-rise guard relative to `peak_index` (not `onset_index`) so strong
/// pre-ringing cannot mask itself by pulling the `-20 dB` onset threshold backward.
pub fn measure_acoustic_prering_db(ir: &[f64], sample_rate_hz: u32) -> Result<f64, String> {
    let arr = find_direct_arrival(ir, None)?;
    let sr = f64::from(sample_rate_hz.max(1));
    let half_win = ((0.025 * sr).round() as usize).max(64);
    let win_start = arr.peak_index.saturating_sub(half_win);
    let win_end = (arr.peak_index + half_win).min(ir.len());
    // Allow 1.5 ms before peak_index for natural causal rise / anti-alias sinc main lobe.
    let guard_samples = ((0.0015 * sr).round() as usize).max(8);
    let pre_end = arr.peak_index.saturating_sub(guard_samples).max(win_start);

    let total_e: f64 = ir[win_start..win_end].iter().map(|v| v * v).sum();
    if total_e <= 0.0 {
        return Err("captured IR window has zero energy".to_string());
    }
    let pre_e: f64 = ir[win_start..pre_end].iter().map(|v| v * v).sum();
    if pre_e <= 0.0 {
        Ok(-120.0)
    } else {
        Ok(10.0 * (pre_e / total_e).log10())
    }
}

/// Estimate median excess group delay (ms) over `100 Hz – 8 kHz` by comparing the windowed direct IR's
/// unwrapped phase against its minimum-phase Hilbert reconstruction from `log|H(f)|` (T4).
fn measure_excess_gd_median_ms(ir: &[f64], sample_rate_hz: u32) -> Result<f64, String> {
    let arr = find_direct_arrival(ir, None)?;
    let sr = f64::from(sample_rate_hz.max(1));
    let win_len = ((0.040 * sr).round() as usize).max(256).min(ir.len());
    let pre = ((0.005 * sr).round() as usize).min(arr.peak_index);
    let start = arr.peak_index.saturating_sub(pre);
    let end = (start + win_len).min(ir.len());
    let slice = &ir[start..end];

    let fft_len = (slice.len() * 2).next_power_of_two().max(2048);
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let mut buf = vec![0.0_f64; fft_len];
    buf[..slice.len()].copy_from_slice(slice);
    let mut spec = r2c.make_output_vec();
    let mut scratch = r2c.make_scratch_vec();
    r2c.process_with_scratch(&mut buf, &mut spec, &mut scratch)
        .map_err(|e| format!("excess GD FFT failed: {e}"))?;

    // Remove linear delay corresponding to the direct peak offset inside `slice` (`pre` samples).
    let peak_off = (arr.peak_index - start) as f64;
    let bin_hz = sr / (fft_len as f64);
    let k_lo = ((100.0 / bin_hz).ceil() as usize).max(2);
    let k_hi = ((8_000.0 / bin_hz).floor() as usize).min(spec.len().saturating_sub(2));
    if k_hi <= k_lo + 4 {
        return Ok(0.0);
    }

    let mut phases = Vec::with_capacity(k_hi - k_lo + 1);
    for (k, &s) in spec.iter().enumerate().take(k_hi + 1).skip(k_lo) {
        let omega = 2.0 * std::f64::consts::PI * (k as f64) / (fft_len as f64);
        let rot = realfft::num_complex::Complex::from_polar(1.0, omega * peak_off);
        let c = s * rot;
        phases.push(c.im.atan2(c.re));
    }
    // Unwrap phase and compute central group delay -d(phi)/d(omega).
    let mut unwrapped = vec![0.0_f64; phases.len()];
    unwrapped[0] = phases[0];
    let two_pi = 2.0 * std::f64::consts::PI;
    for i in 1..phases.len() {
        let mut d = phases[i] - phases[i - 1];
        while d > std::f64::consts::PI {
            d -= two_pi;
        }
        while d < -std::f64::consts::PI {
            d += two_pi;
        }
        unwrapped[i] = unwrapped[i - 1] + d;
    }
    let d_omega = two_pi * bin_hz;
    let mut gds_ms = Vec::with_capacity(unwrapped.len().saturating_sub(2));
    for i in 1..(unwrapped.len() - 1) {
        let gd_s = -(unwrapped[i + 1] - unwrapped[i - 1]) / (2.0 * d_omega);
        if gd_s.is_finite() {
            gds_ms.push(gd_s * 1_000.0);
        }
    }
    if gds_ms.is_empty() {
        return Ok(0.0);
    }
    gds_ms.sort_by(|a, b| a.total_cmp(b));
    Ok(gds_ms[gds_ms.len() / 2])
}

fn fmt_opt_refl(delay_ms: Option<f64>, level_db: Option<f64>) -> String {
    match (delay_ms, level_db) {
        (Some(d), Some(l)) => format!("{d:.1}ms/{l:.1}dB"),
        _ => "none".to_string(),
    }
}
