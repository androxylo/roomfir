// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Recursive self-improving closed-loop FIR room-correction experiment engine.
//!
//! Runs iterative Design -> Live (or Simulated) 6-Pass Acoustic Measurement -> Residual
//! Magnitude & Crossover-Phase Evaluation -> Damped Safe Update cycles, automatically handling:
//! - Asymmetric per-channel speaker topology (e.g. 3-way Left + 2-way Right),
//! - Dual `< 100 Hz` bass resonances (penalizing boomy ~50 Hz peaks while keeping sub-50 Hz search
//!   and lifting the target curve smoothly in the inter-resonance valley),
//! - Strict C3 boost caps, C4 non-minimum-phase null guards, C5 pre-ringing safety, and exact
//!   `0.0000 dB` ultrasonic unity (C7) across every iteration,
//! - Automatic best-iteration retention and early-stop convergence when error plateaus or regresses.

use std::f64::consts::PI;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};

use crate::TARGET_RATES_HZ;
use crate::analysis::phase::{
    CrossoverPhaseConfig, PhaseAnalysis, SpeakerTopology, analyze_direct_phase,
    build_crossover_phase_correction, build_topology_phase_correction_with_options,
};
use crate::analysis::resonance::{BassResonance, Sub100ResonancePair};
use crate::analysis::smoothing::{smooth_db_hann, smooth_fractional_octave};
use crate::analysis::spatial::SpatialAverage;
use crate::analysis::{db_to_mag, find_direct_arrival};
use crate::config::RoomfirConfig;
use crate::design::kirkeby::{
    CorrectionCurve, SOFT_LIMIT_POWER, broadband_cut_offset_db, lipschitz_limit_signed,
    max_boost_envelope_db, max_cut_envelope_db, slope_limit_db_per_oct, soft_limit,
    soft_limit_with_broadband_cut,
};
use crate::design::synthesize::synthesize_stereo_filter_with_phase_cycles;
use crate::design::{DesignResult, design_stereo_filters};
use crate::io::MeasurementSet;
use crate::io::cal::DualMicCalibration;
use crate::measure::session::{
    AcousticTransceiver, CapturedSession, SessionConfig, ensure_render_rate_is_8fs,
    ensure_render_rate_matches_fir, run_verification_session,
};
use crate::report::acoustic_verify::{
    AcousticReference, AcousticVerificationReport, evaluate_acoustic_verification,
};
use crate::report::criteria::{
    DEFAULT_LOO_MAX_GAP_DB, LooGeneralizationReport, realized_response_db_on_grid,
};
use crate::report::profile_export::stereo_ir_fingerprint;

/// Hyperparameters for the recursive self-improving closed-loop optimizer.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OptimizeConfig {
    /// Total number of closed-loop iterations (`1..=6`; iter 0 = initial design, iters 1..N = refinements).
    pub max_iterations: usize,
    /// Damping factor for residual magnitude feedback (`0.10..=0.85`, default `0.55`).
    pub mag_damping: f64,
    /// Damping factor for residual crossover excess-phase feedback (`0.0..=0.85`, default `0.50`).
    pub phase_damping: f64,
    /// Maximum single-iteration residual magnitude adjustment (dB, default `3.0`).
    pub max_residual_trim_db: f64,
    /// Minimum composite score improvement required to keep iterating (default `0.02`).
    pub min_score_improvement: f64,
}

impl Default for OptimizeConfig {
    fn default() -> Self {
        Self {
            max_iterations: 3,
            mag_damping: 0.55,
            phase_damping: 0.50,
            max_residual_trim_db: 3.0,
            min_score_improvement: 0.02,
        }
    }
}

impl OptimizeConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.max_iterations == 0 || self.max_iterations > 6 {
            return Err(format!(
                "optimize.max_iterations={} must be in 1..=6",
                self.max_iterations
            ));
        }
        if !self.mag_damping.is_finite() || !(0.05..=0.95).contains(&self.mag_damping) {
            return Err(format!(
                "optimize.mag_damping={} must be in 0.05..=0.95",
                self.mag_damping
            ));
        }
        if !self.phase_damping.is_finite() || !(0.0..=0.95).contains(&self.phase_damping) {
            return Err(format!(
                "optimize.phase_damping={} must be in 0.0..=0.95",
                self.phase_damping
            ));
        }
        if !self.max_residual_trim_db.is_finite()
            || !(0.25..=6.0).contains(&self.max_residual_trim_db)
        {
            return Err(format!(
                "optimize.max_residual_trim_db={} must be in 0.25..=6.0",
                self.max_residual_trim_db
            ));
        }
        if !self.min_score_improvement.is_finite() || self.min_score_improvement < 0.0 {
            return Err(format!(
                "optimize.min_score_improvement={} must be finite and >= 0.0",
                self.min_score_improvement
            ));
        }
        Ok(())
    }
}

/// Metrics recorded for one closed-loop optimization iteration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentIterationReport {
    pub iteration: usize,
    /// Composite objective score (lower is strictly better).
    #[serde(with = "crate::report::json_f64")]
    pub score: f64,
    /// Un-guarded in-band RMS error vs adaptive target on Left (dB).
    #[serde(with = "crate::report::json_f64")]
    pub mag_rms_err_l_db: f64,
    /// Un-guarded in-band RMS error vs adaptive target on Right (dB).
    #[serde(with = "crate::report::json_f64")]
    pub mag_rms_err_r_db: f64,
    /// RMS error specifically inside the `< 100 Hz` inter-resonance band on Left (dB, if pair exists).
    pub inter_res_err_l_db: Option<f64>,
    /// RMS error specifically inside the `< 100 Hz` inter-resonance band on Right (dB, if pair exists).
    pub inter_res_err_r_db: Option<f64>,
    /// Measured active L vs R magnitude mismatch RMS across active band (dB).
    #[serde(with = "crate::report::json_f64")]
    pub lr_match_rms_db: f64,
    /// Measured peak absolute crossover excess group delay on active Left IR (ms).
    #[serde(with = "crate::report::json_f64")]
    pub xo_excess_gd_l_ms: f64,
    /// Measured peak absolute crossover excess group delay on active Right IR (ms).
    #[serde(with = "crate::report::json_f64")]
    pub xo_excess_gd_r_ms: f64,
    #[serde(with = "crate::report::json_f64")]
    pub t2_above_schroeder_max_err_db: f64,
    #[serde(with = "crate::report::json_f64")]
    pub t2_below_schroeder_max_err_db: f64,
    #[serde(with = "crate::report::json_f64")]
    pub t3_delta_rms_db: f64,
    #[serde(with = "crate::report::json_f64")]
    pub t4_prering_db: f64,
    #[serde(with = "crate::report::json_f64")]
    pub t6_lr_delay_diff_us: f64,
    #[serde(with = "crate::report::json_f64")]
    pub t8_max_thd_percent: f64,
    pub t9_clipped: usize,
    #[serde(with = "crate::report::json_f64")]
    pub max_boost_db: f64,
    pub c8_passed: bool,
    pub c9_passed: bool,
    pub improved: bool,
    /// Leave-one-seat-out 20–250 Hz p95 error on Left (dB, multi-seat only, `FIR-16`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loo_p95_20_250_l_db: Option<f64>,
    /// Leave-one-seat-out 20–250 Hz p95 error on Right (dB, multi-seat only, `FIR-16`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loo_p95_20_250_r_db: Option<f64>,
    /// Worst-channel LOO − in-sample 20–250 Hz p95 generalization gap (dB, `FIR-16`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loo_gap_20_250_db: Option<f64>,
    /// Whether the LOO generalization gate passed for this iteration (`FIR-16`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loo_passed: Option<bool>,
}

/// Complete output of a recursive self-improving acoustic experiment.
#[derive(Debug, Clone)]
pub struct ExperimentResult {
    pub opt_config: OptimizeConfig,
    pub left_topology: Option<SpeakerTopology>,
    pub right_topology: Option<SpeakerTopology>,
    pub left_sub100_pair: Option<Sub100ResonancePair>,
    pub right_sub100_pair: Option<Sub100ResonancePair>,
    pub left_sub50_resonance: Option<BassResonance>,
    pub right_sub50_resonance: Option<BassResonance>,
    pub iterations: Vec<ExperimentIterationReport>,
    pub best_iteration: usize,
    pub best_design: DesignResult,
    pub best_session: CapturedSession,
    pub best_verify_report: AcousticVerificationReport,
    /// Leave-one-seat-out generalization report for the selected best design (`FIR-16`).
    pub best_loo: Option<LooGeneralizationReport>,
}

/// JSON-serializable summary of the experiment log (without raw multi-megabyte FIR tap buffers).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExperimentLogSummary {
    pub opt_config: OptimizeConfig,
    pub left_topology: Option<SpeakerTopology>,
    pub right_topology: Option<SpeakerTopology>,
    pub left_sub100_pair: Option<Sub100ResonancePair>,
    pub right_sub100_pair: Option<Sub100ResonancePair>,
    pub left_sub50_resonance: Option<BassResonance>,
    pub right_sub50_resonance: Option<BassResonance>,
    pub best_iteration: usize,
    pub iterations: Vec<ExperimentIterationReport>,
    /// Leave-one-seat-out generalization report for the selected best design (`FIR-16`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_loo: Option<LooGeneralizationReport>,
}

impl ExperimentResult {
    pub fn log_summary(&self) -> ExperimentLogSummary {
        ExperimentLogSummary {
            opt_config: self.opt_config,
            left_topology: self.left_topology.clone(),
            right_topology: self.right_topology.clone(),
            left_sub100_pair: self.left_sub100_pair,
            right_sub100_pair: self.right_sub100_pair,
            left_sub50_resonance: self.left_sub50_resonance,
            right_sub50_resonance: self.right_sub50_resonance,
            best_iteration: self.best_iteration,
            iterations: self.iterations.clone(),
            best_loo: self.best_loo.clone(),
        }
    }
}

/// Paths written by [`export_experiment_report`].
#[derive(Debug, Clone)]
pub struct ExperimentReportPaths {
    pub log_json: PathBuf,
    pub report_md: PathBuf,
}

/// Execute a recursive self-improving closed-loop experiment:
/// 1. Designs an initial topology-aware, dual-resonance-aware filter from `seed_set`.
/// 2. Verifies it through the real (or simulated) acoustic transceiver (6-pass session).
/// 3. Measures residual magnitude error (including inter-resonance valley) and residual crossover
///    excess group delay on the live filtered IRs, computes a damped C3/C4/C7-safe update,
///    re-synthesizes paired `352.8 kHz` and `384 kHz` FIRs, and re-verifies!
/// 4. Retains the strictly best-scoring iteration and stops early on convergence or regression.
#[allow(clippy::too_many_arguments)]
pub fn run_recursive_optimization<T: AcousticTransceiver>(
    seed_set: &MeasurementSet,
    transceiver: &mut T,
    render_rate_hz: u32,
    dual_cal: &DualMicCalibration,
    cfg: &RoomfirConfig,
    opt_cfg: &OptimizeConfig,
    sess_cfg: &SessionConfig,
    stop_flag: &AtomicBool,
) -> Result<ExperimentResult, String> {
    cfg.validate()?;
    opt_cfg.validate()?;
    if let Some(neg_rate) = transceiver.negotiated_render_rate_hz() {
        ensure_render_rate_matches_fir(neg_rate, render_rate_hz)?;
    }
    ensure_render_rate_is_8fs(render_rate_hz)?;

    // Iteration 0 baseline design from seed measurement.
    let mut current_design = design_stereo_filters(seed_set, cfg)?;
    let inspection = current_design.inspection.clone();
    let grid = inspection.grid.clone();
    let meas_sr = inspection
        .left
        .sample_rate_hz
        .or(inspection.right.sample_rate_hz)
        .unwrap_or(48_000);
    let bulk_delay_s = if cfg.design.crossover_phase_linearize {
        cfg.design.crossover_phase_bulk_delay_ms * 1e-3
    } else {
        0.0
    };
    let max_phase_hz = cfg.design.corr_max_hz.min(0.42 * f64::from(meas_sr));

    // Reconstruct initial phase correction curves so subsequent iterations can accumulate damped
    // residual phase refinements cleanly on top of Iteration 0!
    let (mut left_phase_corr, mut right_phase_corr) = if cfg.design.crossover_phase_linearize {
        let fallback_xo = inspection.detected_crossover_hz.unwrap_or(2_500.0);
        let build_init = |phase: &PhaseAnalysis| -> Result<Vec<f64>, String> {
            if let Some(f_xo) = cfg.design.crossover_hz_override {
                build_crossover_phase_correction(
                    phase,
                    &CrossoverPhaseConfig {
                        crossover_hz: f_xo,
                        window_oct: cfg.design.crossover_phase_window_oct,
                        strength: cfg.design.crossover_phase_strength,
                        bulk_delay_s,
                        max_corr_hz: max_phase_hz,
                        min_coherence: cfg.design.crossover_phase_min_coherence,
                        audibility_gate: cfg.design.crossover_phase_audibility_gate,
                        window_cycles: cfg.design.crossover_phase_window_cycles,
                    },
                )
            } else {
                build_topology_phase_correction_with_options(
                    phase,
                    fallback_xo,
                    cfg.design.crossover_phase_window_oct,
                    cfg.design.crossover_phase_strength,
                    bulk_delay_s,
                    max_phase_hz,
                    cfg.design.crossover_phase_min_coherence,
                    cfg.design.crossover_phase_audibility_gate,
                    cfg.design.crossover_phase_window_cycles,
                )
            }
        };
        (
            inspection.left.phase.as_ref().map(build_init).transpose()?,
            inspection
                .right
                .phase
                .as_ref()
                .map(build_init)
                .transpose()?,
        )
    } else {
        (None, None)
    };

    let left_topo = inspection.left.phase.as_ref().map(|p| p.topology.clone());
    let right_topo = inspection.right.phase.as_ref().map(|p| p.topology.clone());
    let left_pair = inspection.left.bass.sub_100_pair;
    let right_pair = inspection.right.bass.sub_100_pair;
    let left_sub50 = inspection.left.bass.sub_50_resonance;
    let right_sub50 = inspection.right.bass.sub_50_resonance;

    let mut iterations: Vec<ExperimentIterationReport> = Vec::with_capacity(opt_cfg.max_iterations);
    let mut best_iteration = 0usize;
    let mut best_passes_gates = false;
    let mut best_score = f64::INFINITY;
    let mut best_design: Option<DesignResult> = None;
    let mut best_session: Option<CapturedSession> = None;
    let mut best_verify_report: Option<AcousticVerificationReport> = None;
    let mut best_loo: Option<LooGeneralizationReport> = None;

    for iter in 0..opt_cfg.max_iterations {
        let active_fir = if render_rate_hz == TARGET_RATES_HZ[0] {
            &current_design.filter_352800
        } else {
            &current_design.filter_384000
        };
        let iter_hash = stereo_ir_fingerprint(render_rate_hz, &active_fir.left, &active_fir.right);
        let mut iter_sess_cfg = sess_cfg.clone();
        iter_sess_cfg.active_profile_hash = Some(iter_hash.clone());

        let session = run_verification_session(
            transceiver,
            &active_fir.left,
            &active_fir.right,
            render_rate_hz,
            dual_cal,
            &iter_sess_cfg,
            stop_flag,
        )?;

        let reference = AcousticReference::from_design(&current_design, cfg, Some(iter_hash))?;
        let verify_report = evaluate_acoustic_verification(&session, &reference, cfg)?;
        // OPT1 + OPT3: re-evaluate static criteria (including C2 spatial spread & C3/C4/C7) on
        // every candidate iteration so the optimizer cannot overfit or ship a failing design.
        let static_criteria = crate::report::criteria::evaluate_criteria(&current_design, cfg)?;

        // Analyze live active direct-sound phase on L & R to quantify residual crossover group delay!
        let active_phase_l = analyze_captured_phase(&session.left_active.measurement, &grid);
        let active_phase_r = analyze_captured_phase(&session.right_active.measurement, &grid);

        let xo_gd_l = measure_topology_xo_gd_ms(
            active_phase_l.as_ref(),
            left_topo.as_ref(),
            inspection.detected_crossover_hz.unwrap_or(2_500.0),
        );
        let xo_gd_r = measure_topology_xo_gd_ms(
            active_phase_r.as_ref(),
            right_topo.as_ref(),
            inspection.detected_crossover_hz.unwrap_or(2_500.0),
        );

        let (mag_rms_l, inter_res_l, aligned_l) = compute_channel_residual_metrics(
            &grid.freqs_hz,
            &verify_report.left_active_db,
            &inspection.left_target.target_db,
            &reference.guarded_or_capped_left,
            reference.eff_lo_left_hz,
            reference.eff_hi_hz,
            left_pair,
        );
        let (mag_rms_r, inter_res_r, aligned_r) = compute_channel_residual_metrics(
            &grid.freqs_hz,
            &verify_report.right_active_db,
            &inspection.right_target.target_db,
            &reference.guarded_or_capped_right,
            reference.eff_lo_right_hz,
            reference.eff_hi_hz,
            right_pair,
        );
        // Strictly apply L/R matching above the omnidirectional bass band (>= omni_bass_max_hz,
        // default 100 Hz) so below 100 Hz each speaker is judged strictly against its own target
        // rather than being penalized for asymmetric deep-bass capability!
        let lr_match_lo = if cfg.target.asymmetric_sub100_target {
            cfg.target.omni_bass_max_hz.max(reference.eff_lo_hz)
        } else {
            reference.eff_lo_hz
        };
        let lr_match_rms = compute_lr_match_rms(
            &grid.freqs_hz,
            &aligned_l,
            &aligned_r,
            lr_match_lo,
            reference.eff_hi_hz,
        );

        let inter_res_term = match (inter_res_l, inter_res_r) {
            (Some(a), Some(b)) => 0.5 * (a + b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => 0.0,
        };
        let prering_pen = (verify_report.t4_pre_ringing_db - (-20.0)).max(0.0) * 0.5;
        let spatial_pen = (static_criteria.c2_spatial_max_err_db - 2.0).max(0.0) * 0.5;
        let clip_pen = if verify_report.t9_playback_clipped_samples > 0
            || verify_report.t8_capture_clipped_samples > 0
        {
            25.0
        } else {
            0.0
        };
        let loo_pen = static_criteria.loo.as_ref().map_or(0.0, |l| {
            (l.worst_gap_20_250_db - DEFAULT_LOO_MAX_GAP_DB).max(0.0) * 0.5
        });
        let score = 0.5 * (mag_rms_l + mag_rms_r)
            + 0.75 * inter_res_term
            + 0.55 * lr_match_rms
            + 1.5 * (xo_gd_l + xo_gd_r)
            + prering_pen
            + spatial_pen
            + clip_pen
            + loo_pen;

        // OPT1: strict lexicographic selection — a criteria-passing design (C9 && static C1–C7)
        // ALWAYS beats a failing design, regardless of magnitude-only score!
        let iter_passes_gates = verify_report.c9_passed && static_criteria.all_passed;
        let is_new_best = if iter == 0 {
            true
        } else if iter_passes_gates != best_passes_gates {
            iter_passes_gates
        } else {
            score < best_score
        };
        let improved = if iter == 0 || (iter_passes_gates && !best_passes_gates) {
            true
        } else if !iter_passes_gates && best_passes_gates {
            false
        } else {
            score < best_score - opt_cfg.min_score_improvement
        };
        let iter_rep = ExperimentIterationReport {
            iteration: iter,
            score,
            mag_rms_err_l_db: mag_rms_l,
            mag_rms_err_r_db: mag_rms_r,
            inter_res_err_l_db: inter_res_l,
            inter_res_err_r_db: inter_res_r,
            lr_match_rms_db: lr_match_rms,
            xo_excess_gd_l_ms: xo_gd_l,
            xo_excess_gd_r_ms: xo_gd_r,
            t2_above_schroeder_max_err_db: verify_report.t2_above_schroeder_max_err_db,
            t2_below_schroeder_max_err_db: verify_report.t2_below_schroeder_max_err_db,
            t3_delta_rms_db: verify_report.t3_delta_rms_err_db,
            t4_prering_db: verify_report.t4_pre_ringing_db,
            t6_lr_delay_diff_us: verify_report.t6_lr_delay_diff_us,
            t8_max_thd_percent: verify_report.t8_max_thd_percent,
            t9_clipped: verify_report.t9_playback_clipped_samples
                + verify_report.t8_capture_clipped_samples,
            max_boost_db: active_fir.realized_gains.max_boost_db,
            c8_passed: verify_report.c8_passed,
            c9_passed: verify_report.c9_passed,
            improved,
            loo_p95_20_250_l_db: static_criteria
                .loo
                .as_ref()
                .and_then(|l| l.left.as_ref().map(|c| c.loo_p95_20_250_db)),
            loo_p95_20_250_r_db: static_criteria
                .loo
                .as_ref()
                .and_then(|l| l.right.as_ref().map(|c| c.loo_p95_20_250_db)),
            loo_gap_20_250_db: static_criteria.loo.as_ref().map(|l| l.worst_gap_20_250_db),
            loo_passed: static_criteria.loo.as_ref().map(|l| l.passed),
        };
        iterations.push(iter_rep);

        // L4: snapshot current-iteration live distortion before `session` may move into `best_session`.
        let cur_dist_l = session.left_active.measurement.distortion.clone();
        let cur_dist_r = session.right_active.measurement.distortion.clone();

        if is_new_best {
            best_passes_gates = iter_passes_gates;
            best_score = score;
            best_iteration = iter;
            best_design = Some(current_design.clone());
            best_session = Some(session);
            best_verify_report = Some(verify_report);
            best_loo = static_criteria.loo.clone();
        }

        // Stop if we've reached max_iterations or the previous refinement regressed / plateaued.
        if iter + 1 >= opt_cfg.max_iterations || (iter > 0 && !improved) {
            break;
        }

        // Compute damped, seat-consistent, C3/C4/C7-safe & distortion-guarded residual magnitude updates for L & R.
        let mut next_left_corr = update_correction_curve_from_residual(
            &current_design.left_correction,
            &inspection.left.envelope_mag_db,
            &inspection.left_target.target_db,
            &aligned_l,
            &inspection.left.null_guard,
            &inspection.left.spatial,
            inspection.left_target.lf_rolloff_hz,
            cur_dist_l.as_ref(),
            meas_sr,
            cfg,
            opt_cfg,
        )?;
        let mut next_right_corr = update_correction_curve_from_residual(
            &current_design.right_correction,
            &inspection.right.envelope_mag_db,
            &inspection.right_target.target_db,
            &aligned_r,
            &inspection.right.null_guard,
            &inspection.right.spatial,
            inspection.right_target.lf_rolloff_hz,
            cur_dist_r.as_ref(),
            meas_sr,
            cfg,
            opt_cfg,
        )?;

        // Compute damped residual crossover phase refinement from the live active IRs!
        if cfg.design.crossover_phase_linearize && opt_cfg.phase_damping > 1e-6 {
            let fallback_xo = inspection.detected_crossover_hz.unwrap_or(2_500.0);
            let res_strength =
                (opt_cfg.phase_damping * cfg.design.crossover_phase_strength).clamp(0.0, 0.75);
            if let (Some(base_l), Some(act_l)) = (left_phase_corr.as_mut(), active_phase_l.as_ref())
            {
                let delta_l = build_residual_phase_delta(
                    act_l,
                    left_topo.as_ref(),
                    cfg.design.crossover_hz_override,
                    fallback_xo,
                    cfg.design.crossover_phase_window_oct,
                    res_strength,
                    bulk_delay_s * 0.5,
                    max_phase_hz,
                    cfg.design.crossover_phase_min_coherence,
                    cfg.design.crossover_phase_audibility_gate,
                    cfg.design.crossover_phase_window_cycles,
                )?;
                for (b, d) in base_l.iter_mut().zip(delta_l.iter()) {
                    *b += *d;
                }
            }
            if let (Some(base_r), Some(act_r)) =
                (right_phase_corr.as_mut(), active_phase_r.as_ref())
            {
                let delta_r = build_residual_phase_delta(
                    act_r,
                    right_topo.as_ref(),
                    cfg.design.crossover_hz_override,
                    fallback_xo,
                    cfg.design.crossover_phase_window_oct,
                    res_strength,
                    bulk_delay_s * 0.5,
                    max_phase_hz,
                    cfg.design.crossover_phase_min_coherence,
                    cfg.design.crossover_phase_audibility_gate,
                    cfg.design.crossover_phase_window_cycles,
                )?;
                for (b, d) in base_r.iter_mut().zip(delta_r.iter()) {
                    *b += *d;
                }
            }
        }

        // Re-synthesize both 352.8 kHz and 384 kHz stereo FIRs cleanly.
        let filter_352800 = synthesize_stereo_filter_with_phase_cycles(
            &next_left_corr,
            &next_right_corr,
            left_phase_corr.as_deref(),
            right_phase_corr.as_deref(),
            bulk_delay_s,
            meas_sr,
            TARGET_RATES_HZ[0],
            cfg.design.taps,
            inspection.alignment.left_delay_s,
            inspection.alignment.right_delay_s,
            cfg.design.max_boost_db,
            cfg.design.crossover_phase_window_cycles,
        )?;
        let filter_384000 = synthesize_stereo_filter_with_phase_cycles(
            &next_left_corr,
            &next_right_corr,
            left_phase_corr.as_deref(),
            right_phase_corr.as_deref(),
            bulk_delay_s,
            meas_sr,
            TARGET_RATES_HZ[1],
            cfg.design.taps,
            inspection.alignment.left_delay_s,
            inspection.alignment.right_delay_s,
            cfg.design.max_boost_db,
            cfg.design.crossover_phase_window_cycles,
        )?;

        let real_l_db = realized_response_db_on_grid(
            &filter_384000.left,
            filter_384000.sample_rate_hz,
            &grid.freqs_hz,
        )?;
        let real_r_db = realized_response_db_on_grid(
            &filter_384000.right,
            filter_384000.sample_rate_hz,
            &grid.freqs_hz,
        )?;
        for i in 0..grid.freqs_hz.len() {
            next_left_corr.predicted_db[i] = inspection.left.envelope_mag_db[i] + real_l_db[i];
            next_right_corr.predicted_db[i] = inspection.right.envelope_mag_db[i] + real_r_db[i];
        }

        current_design = DesignResult {
            inspection: inspection.clone(),
            left_correction: next_left_corr,
            right_correction: next_right_corr,
            filter_352800,
            filter_384000,
        };
    }

    Ok(ExperimentResult {
        opt_config: *opt_cfg,
        left_topology: left_topo,
        right_topology: right_topo,
        left_sub100_pair: left_pair,
        right_sub100_pair: right_pair,
        left_sub50_resonance: left_sub50,
        right_sub50_resonance: right_sub50,
        iterations,
        best_iteration,
        best_design: best_design.expect("at least iteration 0 executed"),
        best_session: best_session.expect("at least iteration 0 executed"),
        best_verify_report: best_verify_report.expect("at least iteration 0 executed"),
        best_loo,
    })
}

fn analyze_captured_phase(
    m: &crate::io::Measurement,
    grid: &crate::analysis::LogFreqGrid,
) -> Option<PhaseAnalysis> {
    let ir = m.ir.as_deref()?;
    let sr = m.sample_rate_hz?;
    let arr = find_direct_arrival(ir, m.ir_peak_index).ok()?;
    analyze_direct_phase(ir, sr, arr, grid).ok()
}

fn measure_topology_xo_gd_ms(
    phase: Option<&PhaseAnalysis>,
    seed_topo: Option<&SpeakerTopology>,
    fallback_xo_hz: f64,
) -> f64 {
    let Some(p) = phase else {
        return 0.0;
    };
    let max_abs_around = |freqs: &[f64], gd: &[f64], f_c: f64| -> f64 {
        freqs
            .iter()
            .zip(gd.iter())
            .filter(|&(&f, _)| (f / f_c).log2().abs() <= 0.35)
            .map(|(_, &g)| g.abs())
            .fold(0.0_f64, f64::max)
    };
    match seed_topo {
        Some(SpeakerTopology::ThreeWay {
            low_mid_crossover_hz,
            mid_high_crossover_hz,
            ..
        }) => {
            let lm = max_abs_around(&p.freqs_hz, &p.low_mid_excess_gd_ms, *low_mid_crossover_hz);
            let mh = max_abs_around(&p.freqs_hz, &p.excess_gd_ms, *mid_high_crossover_hz);
            0.5 * lm + mh
        }
        Some(SpeakerTopology::TwoWay { crossover_hz, .. }) => {
            max_abs_around(&p.freqs_hz, &p.excess_gd_ms, *crossover_hz)
        }
        _ => max_abs_around(&p.freqs_hz, &p.excess_gd_ms, fallback_xo_hz),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_residual_phase_delta(
    active_phase: &PhaseAnalysis,
    seed_topo: Option<&SpeakerTopology>,
    xo_override: Option<f64>,
    fallback_xo_hz: f64,
    window_oct: f64,
    strength: f64,
    bulk_delay_s: f64,
    max_corr_hz: f64,
    min_coherence: f64,
    audibility_gate: bool,
    window_cycles: f64,
) -> Result<Vec<f64>, String> {
    if let Some(f_xo) = xo_override {
        return build_crossover_phase_correction(
            active_phase,
            &CrossoverPhaseConfig {
                crossover_hz: f_xo,
                window_oct,
                strength,
                bulk_delay_s,
                max_corr_hz,
                min_coherence,
                audibility_gate,
                window_cycles,
            },
        );
    }
    // Pin refinement to the seed speaker's physical crossover frequencies so residual optimization
    // always targets the real speaker crossovers even after Iteration 0 already flattened them!
    let mut anchored = active_phase.clone();
    if let Some(topo) = seed_topo {
        anchored.topology = topo.clone();
    }
    build_topology_phase_correction_with_options(
        &anchored,
        fallback_xo_hz,
        window_oct,
        strength,
        bulk_delay_s,
        max_corr_hz,
        min_coherence,
        audibility_gate,
        window_cycles,
    )
}

fn compute_channel_residual_metrics(
    freqs_hz: &[f64],
    active_db: &[f64],
    target_db: &[f64],
    guarded_mask: &[bool],
    eff_lo_hz: f64,
    eff_hi_hz: f64,
    pair: Option<Sub100ResonancePair>,
) -> (f64, Option<f64>, Vec<f64>) {
    // Align measured active curve to target curve by midband median (300-2000 Hz).
    let mut diffs: Vec<f64> = freqs_hz
        .iter()
        .enumerate()
        .filter(|&(_, &f)| (300.0..=2_000.0).contains(&f))
        .map(|(i, _)| target_db[i] - active_db[i])
        .collect();
    diffs.sort_by(f64::total_cmp);
    let offset = diffs.get(diffs.len() / 2).copied().unwrap_or(0.0);
    let aligned: Vec<f64> = active_db.iter().map(|&v| v + offset).collect();

    let mut sq_sum = 0.0_f64;
    let mut cnt = 0usize;
    for (i, &f) in freqs_hz.iter().enumerate() {
        if f >= eff_lo_hz && f <= eff_hi_hz && !guarded_mask[i] {
            let e = target_db[i] - aligned[i];
            sq_sum += e * e;
            cnt += 1;
        }
    }
    let rms = if cnt > 0 {
        (sq_sum / (cnt as f64)).sqrt()
    } else {
        0.0
    };

    let inter_res_rms = pair.map(|p| {
        let mut s2 = 0.0_f64;
        let mut c = 0usize;
        for (i, &f) in freqs_hz.iter().enumerate() {
            if f >= p.low_res.freq_hz && f <= p.high_res.freq_hz && !guarded_mask[i] {
                let e = target_db[i] - aligned[i];
                s2 += e * e;
                c += 1;
            }
        }
        if c > 0 { (s2 / (c as f64)).sqrt() } else { 0.0 }
    });

    (rms, inter_res_rms, aligned)
}

fn compute_lr_match_rms(
    freqs_hz: &[f64],
    aligned_l: &[f64],
    aligned_r: &[f64],
    eff_lo_hz: f64,
    eff_hi_hz: f64,
) -> f64 {
    let mut sq = 0.0_f64;
    let mut cnt = 0usize;
    for (i, &f) in freqs_hz.iter().enumerate() {
        if f >= eff_lo_hz && f <= eff_hi_hz {
            let d = aligned_l[i] - aligned_r[i];
            sq += d * d;
            cnt += 1;
        }
    }
    if cnt > 0 {
        (sq / (cnt as f64)).sqrt()
    } else {
        0.0
    }
}

/// Smooth C1 seat-consistency weight in `[0.0, 1.0]` for closed-loop residual updates (`FIR-16`).
///
/// Returns all `1.0` for single-seat measurements (`position_count <= 1`). For multi-seat
/// sets, smoothly down-weights and zeroes bins with high cross-seat standard deviation
/// (`1.5..4.0 dB`) or peak-to-trough spread (`0.5 * spread_threshold_db .. spread_threshold_db`),
/// using `max(raw, 1/6-oct Hann)` so narrow high-variance spikes are never chased.
pub fn seat_consistency_weights(
    freqs_hz: &[f64],
    spatial: &SpatialAverage,
    spread_threshold_db: f64,
) -> Vec<f64> {
    let n = freqs_hz.len();
    if spatial.position_count <= 1 || spatial.std_db.len() != n || spatial.spread_db.len() != n {
        return vec![1.0; n];
    }
    const STD_LO_DB: f64 = 1.5;
    const STD_HI_DB: f64 = 4.0;
    let spread_hi = spread_threshold_db.max(1.0);
    let spread_lo = 0.5 * spread_hi;

    let cos_taper = |x: f64, lo: f64, hi: f64| -> f64 {
        if !x.is_finite() {
            return 0.0;
        }
        if x <= lo {
            1.0
        } else if x >= hi {
            0.0
        } else {
            let t = ((x - lo) / (hi - lo).max(1e-9)).clamp(0.0, 1.0);
            0.5 * (1.0 + (PI * t).cos())
        }
    };

    let smooth_std = smooth_db_hann(freqs_hz, &spatial.std_db, 1.0 / 6.0);
    let smooth_spread = smooth_db_hann(freqs_hz, &spatial.spread_db, 1.0 / 6.0);
    (0..n)
        .map(|i| {
            let eff_std = spatial.std_db[i].max(smooth_std[i]);
            let eff_spread = spatial.spread_db[i].max(smooth_spread[i]);
            cos_taper(eff_std, STD_LO_DB, STD_HI_DB) * cos_taper(eff_spread, spread_lo, spread_hi)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn update_correction_curve_from_residual(
    prev: &CorrectionCurve,
    measured_smooth_db: &[f64],
    target_db: &[f64],
    aligned_active_db: &[f64],
    null_guard: &crate::design::null_guard::NullGuardMap,
    spatial: &SpatialAverage,
    lf_rolloff_hz: f64,
    live_distortion: Option<&crate::io::HarmonicDistortion>,
    meas_sr: u32,
    cfg: &RoomfirConfig,
    opt_cfg: &OptimizeConfig,
) -> Result<CorrectionCurve, String> {
    let freqs = &prev.freqs_hz;
    let n = freqs.len();
    let raw_err: Vec<f64> = (0..n)
        .map(|i| target_db[i] - aligned_active_db[i])
        .collect();
    let smooth_err = smooth_fractional_octave(freqs, &raw_err, 1.0 / 6.0)?;
    let consistency_w = seat_consistency_weights(freqs, spatial, cfg.design.spatial_null_spread_db);

    let meas_edge_hz = 0.45 * f64::from(meas_sr);
    let eff_high_hz = cfg.design.corr_max_hz.min(meas_edge_hz).min(freqs[n - 1]);
    let eff_low_hz = cfg
        .design
        .corr_min_hz
        .max(freqs[0])
        .min(eff_high_hz * 0.5)
        .max(1.0);
    let trans_oct = 0.15_f64;
    let log2_lo = eff_low_hz.log2();
    let log2_hi = eff_high_hz.log2();

    let log2_f: Vec<f64> = freqs.iter().map(|&f| f.max(1e-6).log2()).collect();
    let slope_lim: Vec<f64> = freqs.iter().map(|&f| slope_limit_db_per_oct(f)).collect();
    let lf_ramp_hi = lf_rolloff_hz.max(1.0) * std::f64::consts::SQRT_2;
    let bb_cut =
        broadband_cut_offset_db(freqs, target_db, measured_smooth_db, cfg.design.max_cut_db);
    let remaining_cut_room = (cfg.design.max_cut_db.abs() - bb_cut).max(0.0);

    let mut band_ws = vec![0.0_f64; n];
    let mut boost_pre = vec![0.0_f64; n];
    let mut cut_pre = vec![0.0_f64; n];
    for i in 0..n {
        let f = freqs[i];
        let lf = log2_f[i];
        let band_w = if lf <= log2_lo || lf >= log2_hi {
            0.0
        } else {
            let lo_w = if lf < log2_lo + trans_oct {
                let t = ((lf - log2_lo) / trans_oct).clamp(0.0, 1.0);
                0.5 * (1.0 - (PI * t).cos())
            } else {
                1.0
            };
            let hi_w = if lf > log2_hi - trans_oct {
                let t = ((log2_hi - lf) / trans_oct).clamp(0.0, 1.0);
                0.5 * (1.0 - (PI * t).cos())
            } else {
                1.0
            };
            lo_w * hi_w
        };
        band_ws[i] = band_w;

        let null_factor = 1.0 - null_guard.null_severity_01[i].clamp(0.0, 1.0);
        let mut step = opt_cfg.mag_damping
            * smooth_err[i].clamp(-opt_cfg.max_residual_trim_db, opt_cfg.max_residual_trim_db)
            * null_factor
            * consistency_w[i];

        // OPT4 / FIR-5 / FIR-8: Smoothly respect C4 null guard, C3 raised-cosine LF floor ramp,
        // and live H2/H3 excursion guard (< 80 Hz above -30 dBc ≈ 3.2%, FIR-8).
        let high_lf_distortion = f < 80.0
            && live_distortion.is_some_and(|d| {
                if d.freqs_hz.is_empty() {
                    return false;
                }
                let idx = d
                    .freqs_hz
                    .partition_point(|&df| df < f)
                    .min(d.freqs_hz.len() - 1);
                let h2 = d.harmonic_dbc(2, idx).unwrap_or(-120.0);
                let h3 = d.harmonic_dbc(3, idx).unwrap_or(-120.0);
                h2 > -30.0 || h3 > -30.0
            });
        if step > 0.0 {
            let lf_factor = if f <= lf_rolloff_hz {
                0.0
            } else if f >= lf_ramp_hi {
                1.0
            } else {
                let t = ((f / lf_rolloff_hz.max(1.0)).log2() / 0.5).clamp(0.0, 1.0);
                0.5 * (1.0 - (PI * t).cos())
            };
            step *= lf_factor;
            if high_lf_distortion {
                step = 0.0;
            }
        }

        let prev_modal = prev
            .modal_notches_db
            .get(i)
            .copied()
            .unwrap_or(0.0)
            .min(0.0);
        let prev_freeform = prev.correction_db[i] - prev_modal;
        if band_w <= 0.0 {
            boost_pre[i] = 0.0;
            cut_pre[i] = 0.0;
        } else if step.abs() <= 1e-12 {
            // Preserve previously shaped free-form bins exactly when no residual update applies
            // (avoiding repeated band-window or soft-limit shrinkage on zero-weight bins, FIR-16).
            boost_pre[i] = prev_freeform.max(0.0);
            cut_pre[i] = (-prev_freeform).max(0.0);
        } else {
            let candidate = prev_freeform + step * band_w;
            let eff_cap = (prev.effective_boost_cap_db[i]
                .min(max_boost_envelope_db(f, cfg.design.max_boost_db))
                * crate::design::kirkeby::modal_notch_boost_factor(prev_modal))
            .max(0.0);
            let spectral_cut_cap = (max_cut_envelope_db(f, cfg.design.max_cut_db) + prev_modal)
                .max(0.25)
                .min(remaining_cut_room);
            boost_pre[i] = soft_limit(candidate.max(0.0), eff_cap, SOFT_LIMIT_POWER);
            cut_pre[i] = soft_limit_with_broadband_cut(
                (-candidate).max(0.0),
                bb_cut,
                spectral_cut_cap,
                SOFT_LIMIT_POWER,
            );
        }
    }

    let (boost, cut) = lipschitz_limit_signed(&boost_pre, &cut_pre, &log2_f, &slope_lim);
    let mut correction_db = vec![0.0_f64; n];
    let mut correction_linear = vec![1.0_f64; n];
    let mut predicted_db = vec![0.0_f64; n];
    let mut max_boost_db = 0.0_f64;
    let mut max_cut_db = 0.0_f64;
    for i in 0..n {
        let prev_modal = prev
            .modal_notches_db
            .get(i)
            .copied()
            .unwrap_or(0.0)
            .min(0.0);
        let resid = if band_ws[i] <= 0.0 {
            0.0
        } else {
            boost[i] - cut[i]
        };
        let g = resid + prev_modal;
        correction_db[i] = g;
        correction_linear[i] = db_to_mag(g);
        predicted_db[i] = measured_smooth_db[i] + g;
        if g > max_boost_db {
            max_boost_db = g;
        }
        if g < max_cut_db {
            max_cut_db = g;
        }
    }

    Ok(CorrectionCurve {
        freqs_hz: freqs.clone(),
        correction_db,
        correction_linear,
        predicted_db,
        effective_boost_cap_db: prev.effective_boost_cap_db.clone(),
        max_boost_db,
        max_cut_db,
        subsonic_hpf_hz: prev.subsonic_hpf_hz,
        modal_notches: prev.modal_notches.clone(),
        modal_notches_db: if prev.modal_notches_db.len() == n {
            prev.modal_notches_db.clone()
        } else {
            vec![0.0; n]
        },
    })
}

/// Export `experiment_log.json` and `experiment_report.md` into `out_dir`.
pub fn export_experiment_report(
    out_dir: &Path,
    result: &ExperimentResult,
) -> Result<ExperimentReportPaths, String> {
    fs::create_dir_all(out_dir)
        .map_err(|e| format!("failed to create '{}': {e}", out_dir.display()))?;
    let log_json = out_dir.join("experiment_log.json");
    let report_md = out_dir.join("experiment_report.md");

    let summary = result.log_summary();
    let json_text = serde_json::to_string_pretty(&summary)
        .map_err(|e| format!("failed to serialize experiment_log.json: {e}"))?;
    fs::write(&log_json, json_text)
        .map_err(|e| format!("failed to write '{}': {e}", log_json.display()))?;

    let mut md = String::new();
    let _ = writeln!(md, "# RoomFIR Recursive Self-Improving Experiment Report\n");
    let _ = writeln!(
        md,
        "## 1. Detected Speaker Topology & Sub-100 Hz Resonances\n"
    );
    for (name, topo, pair, sub50) in [
        (
            "Left",
            &result.left_topology,
            result.left_sub100_pair,
            result.left_sub50_resonance,
        ),
        (
            "Right",
            &result.right_topology,
            result.right_sub100_pair,
            result.right_sub50_resonance,
        ),
    ] {
        let topo_str = match topo {
            Some(SpeakerTopology::ThreeWay {
                low_mid_crossover_hz,
                mid_high_crossover_hz,
                low_mid_excess_gd_ms,
                mid_high_excess_gd_ms,
            }) => format!(
                "**3-Way** (low/mid `{:.0} Hz` [`{:.2} ms`], mid/high `{:.0} Hz` [`{:.2} ms`])",
                low_mid_crossover_hz,
                low_mid_excess_gd_ms,
                mid_high_crossover_hz,
                mid_high_excess_gd_ms
            ),
            Some(SpeakerTopology::TwoWay {
                crossover_hz,
                excess_gd_ms,
            }) => format!(
                "**2-Way** (mid/high `{:.0} Hz` [`{:.2} ms`])",
                crossover_hz, excess_gd_ms
            ),
            _ => "Full-Range / Unknown".to_string(),
        };
        let pair_str = match pair {
            Some(p) => format!(
                "`{:.1} Hz` (+{:.1} dB) & `{:.1} Hz` (+{:.1} dB) — valley at `{:.1} Hz` (depth `{:.1} dB`)",
                p.low_res.freq_hz,
                p.low_res.prominence_db,
                p.high_res.freq_hz,
                p.high_res.prominence_db,
                p.valley_hz,
                p.valley_depth_db
            ),
            None => "none".to_string(),
        };
        let sub50_str = match sub50 {
            Some(r) => format!("`{:.1} Hz` (+{:.1} dB)", r.freq_hz, r.prominence_db),
            None => "none".to_string(),
        };
        let _ = writeln!(md, "- **{name}:** {topo_str}");
        let _ = writeln!(md, "  - `< 100 Hz` Resonance Pair: {pair_str}");
        let _ = writeln!(md, "  - Sub-50 Hz Secondary Mode: {sub50_str}");
    }

    let _ = writeln!(
        md,
        "\n## 2. Closed-Loop Iteration Log (Selected Best: Iteration {})\n",
        result.best_iteration
    );
    let _ = writeln!(
        md,
        "| Iter | Score | Mag RMS L/R (dB) | Inter-Res Err L/R (dB) | L/R Match (dB) | XO GD L/R (ms) | T3 Delta (dB) | T4 Pre-Ring (dB) | Max Boost (dB) | LOO Gap (dB) | C8 / C9 | Kept |"
    );
    let _ = writeln!(
        md,
        "|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|:---:|:---:|"
    );
    for it in &result.iterations {
        let ir_str = format!(
            "{} / {}",
            it.inter_res_err_l_db
                .map(|v| format!("{v:.2}"))
                .unwrap_or_else(|| "-".to_string()),
            it.inter_res_err_r_db
                .map(|v| format!("{v:.2}"))
                .unwrap_or_else(|| "-".to_string())
        );
        let loo_str = it
            .loo_gap_20_250_db
            .map(|v| format!("{v:+.2}"))
            .unwrap_or_else(|| "-".to_string());
        let best_mark = if it.iteration == result.best_iteration {
            "**BEST**"
        } else if it.improved {
            "improved"
        } else {
            "stopped"
        };
        let _ = writeln!(
            md,
            "| {} | {:.3} | {:.2} / {:.2} | {} | {:.2} | {:.3} / {:.3} | {:.2} | {:.1} | {:.2} | {} | {} / {} | {} |",
            it.iteration,
            it.score,
            it.mag_rms_err_l_db,
            it.mag_rms_err_r_db,
            ir_str,
            it.lr_match_rms_db,
            it.xo_excess_gd_l_ms,
            it.xo_excess_gd_r_ms,
            it.t3_delta_rms_db,
            it.t4_prering_db,
            it.max_boost_db,
            loo_str,
            if it.c8_passed { "PASS" } else { "FAIL" },
            if it.c9_passed { "PASS" } else { "FAIL" },
            best_mark
        );
    }

    if let Some(ref loo) = result.best_loo {
        let _ = writeln!(md, "\n## 3. Leave-One-Seat-Out (LOO) Generalization\n");
        let _ = writeln!(
            md,
            "- **Status:** {} (worst 20–250 Hz p95 gap `{:+.2} dB`, limit `<= +{:.2} dB`)\n",
            if loo.passed { "PASS" } else { "FAIL" },
            loo.worst_gap_20_250_db,
            DEFAULT_LOO_MAX_GAP_DB
        );
        let _ = writeln!(
            md,
            "| Channel | Seats | In-Sample 20–250 p95 (dB) | LOO 20–250 p95 (dB) | Gap (dB) | LOO 250–2k p95 (dB) | LOO 2–20k mean (dB) |"
        );
        let _ = writeln!(md, "|:---|---:|---:|---:|---:|---:|---:|");
        for (name, ch_opt) in [("Left", &loo.left), ("Right", &loo.right)] {
            if let Some(ch) = ch_opt {
                let _ = writeln!(
                    md,
                    "| {name} | {} | {:.2} | {:.2} | {:+.2} | {:.2} | {:.2} |",
                    ch.seats,
                    ch.in_sample_p95_20_250_db,
                    ch.loo_p95_20_250_db,
                    ch.generalization_gap_20_250_db,
                    ch.loo_p95_250_2k_db,
                    ch.loo_mean_2k_20k_db
                );
            }
        }
    }

    fs::write(&report_md, md)
        .map_err(|e| format!("failed to write '{}': {e}", report_md.display()))?;

    Ok(ExperimentReportPaths {
        log_json,
        report_md,
    })
}
