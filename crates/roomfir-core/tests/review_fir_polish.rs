// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Integration tests for Step 10 (`FIR-4, FIR-11, FIR-12, FIR-16`, Issue #18):
//! - `FIR-4`: `MagnitudeShapingConfig` / `design_magnitude_correction` cleanup & wrapper parity
//! - `FIR-12`: Doc/default alignment (`crossover_phase_bulk_delay_ms == 8.0`)
//! - `FIR-11`: Local linear-domain `G_c` overshoot trim preserving distant boosts & other channel
//! - `FIR-16`: Seat-consistent residual optimizer weighting & LOO generalization reporting

mod common;

use std::fs;
use std::sync::atomic::AtomicBool;

use common::Scenario;
use roomfir_core::analysis::LogFreqGrid;
use roomfir_core::analysis::spatial::SpatialAverage;
use roomfir_core::config::{FilterDesignConfig, RoomfirConfig, TargetAnchorMode};
use roomfir_core::design::design_stereo_filters;
use roomfir_core::design::kirkeby::{
    CorrectionCurve, KirkebyConfig, MagnitudeShapingConfig, design_kirkeby_magnitude,
    design_magnitude_correction,
};
use roomfir_core::design::null_guard::NullGuardMap;
use roomfir_core::design::optimize::{
    ExperimentLogSummary, OptimizeConfig, export_experiment_report, run_recursive_optimization,
    seat_consistency_weights,
};
use roomfir_core::design::synthesize::{
    synthesize_channel_min_phase, synthesize_stereo_filter, trim_curve_for_gc_overshoot,
};
use roomfir_core::io::cal::DualMicCalibration;
use roomfir_core::measure::session::{PlaybackTier, SessionConfig, SimulatedRoomTransceiver};
use roomfir_core::report::criteria::{evaluate_slope_gate, realized_response_db_on_grid};
use roomfir_core::target::AdaptiveTarget;

fn make_curve(freqs_hz: &[f64], db: Vec<f64>) -> CorrectionCurve {
    let n = freqs_hz.len();
    let max_boost_db = db.iter().copied().fold(0.0_f64, f64::max);
    let max_cut_db = db.iter().copied().fold(0.0_f64, f64::min);
    let correction_linear = db.iter().map(|&g| 10.0_f64.powf(g / 20.0)).collect();
    CorrectionCurve {
        freqs_hz: freqs_hz.to_vec(),
        correction_db: db,
        correction_linear,
        predicted_db: vec![0.0; n],
        effective_boost_cap_db: vec![6.0; n],
        max_boost_db,
        max_cut_db,
        subsonic_hpf_hz: None,
        modal_notches: Vec::new(),
        modal_notches_db: vec![0.0; n],
    }
}

fn nearest_bin(freqs_hz: &[f64], target_hz: f64) -> usize {
    freqs_hz
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            ((*a) - target_hz)
                .abs()
                .total_cmp(&((*b) - target_hz).abs())
        })
        .map(|(i, _)| i)
        .expect("non-empty grid")
}

#[test]
fn fir4_magnitude_shaping_config_and_wrapper_parity() {
    let mcfg = MagnitudeShapingConfig::default();
    let kcfg = KirkebyConfig::default();
    assert_eq!(mcfg, kcfg);
    assert!((mcfg.edge_transition_oct - 0.15).abs() < 1e-12);
    assert!((FilterDesignConfig::default().crossover_phase_bulk_delay_ms - 8.0).abs() < 1e-12);

    let grid = LogFreqGrid::standard_audio();
    let n = grid.freqs_hz.len();
    let meas_db: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| {
            4.0 * (-(f / 90.0).log2().powi(2) / 0.08).exp() - 3.0 * (f / 2_000.0).log2().tanh()
        })
        .collect();
    let target = AdaptiveTarget {
        freqs_hz: grid.freqs_hz.clone(),
        base_curve_db: vec![0.0; n],
        bass_resonance_penalty_db: vec![0.0; n],
        decay_penalty_db: vec![0.0; n],
        harmonic_penalty_db: vec![0.0; n],
        total_penalty_db: vec![0.0; n],
        inter_resonance_lift_db: vec![0.0; n],
        omni_bass_compensation_db: vec![0.0; n],
        target_db: vec![0.0; n],
        max_boost_cap_db: vec![6.0; n],
        midband_ref_db: 0.0,
        lf_rolloff_hz: 35.0,
        lf_f0_hz: None,
        lf_q: std::f64::consts::FRAC_1_SQRT_2,
        lf_corner_source: roomfir_core::analysis::resonance::LfCornerSource::InRoomMinus6DbFallback,
    };
    let ng = NullGuardMap {
        freqs_hz: grid.freqs_hz.clone(),
        dip_depth_db: vec![0.0; n],
        excess_gd_cycles: vec![0.0; n],
        is_non_min_phase_null: vec![false; n],
        is_position_null: vec![false; n],
        null_severity_01: vec![0.0; n],
    };

    let c1 = design_magnitude_correction(&grid.freqs_hz, &meas_db, &target, &ng, 48_000, &mcfg)
        .expect("canonical shaping");
    let c2 = design_kirkeby_magnitude(&grid.freqs_hz, &meas_db, &target, &ng, 48_000, &kcfg)
        .expect("compat wrapper");
    assert_eq!(c1.correction_db, c2.correction_db);
    assert_eq!(c1.effective_boost_cap_db, c2.effective_boost_cap_db);
}

#[test]
fn fir11_gc_overshoot_trim_local_preserves_small_boosts_and_other_channel() {
    let grid = LogFreqGrid::standard_audio();
    let fs_meas = 48_000u32;
    let fs_out = 384_000u32;
    let taps = 32_768usize;
    let cap_db = 5.5_f64;

    let left_db: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| {
            let pk_hi = 6.0 * (-((f / 1_000.0).log2() / 0.10).powi(2)).exp();
            let pk_lo = 1.0 * (-((f / 180.0).log2() / 0.15).powi(2)).exp();
            pk_hi + pk_lo
        })
        .collect();
    let right_db: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| 1.5 * (-((f / 500.0).log2() / 0.25).powi(2)).exp())
        .collect();

    let left_orig = make_curve(&grid.freqs_hz, left_db);
    let right_orig = make_curve(&grid.freqs_hz, right_db);

    let (ir_l, _, _) =
        synthesize_channel_min_phase(&left_orig, fs_meas, fs_out, taps, 0.0, 0.0).expect("synth L");
    let (ir_r, _, _) = synthesize_channel_min_phase(&right_orig, fs_meas, fs_out, taps, 0.0, 0.0)
        .expect("synth R");

    let mut left_trim = left_orig.clone();
    let mut right_trim = right_orig.clone();
    let did_l = trim_curve_for_gc_overshoot(&mut left_trim, &ir_l, fs_out, cap_db).expect("trim L");
    let did_r =
        trim_curve_for_gc_overshoot(&mut right_trim, &ir_r, fs_out, cap_db).expect("trim R");

    assert!(did_l, "expected Left channel to overshoot {cap_db} dB");
    assert!(
        !did_r,
        "expected Right channel not to overshoot {cap_db} dB"
    );
    assert_eq!(
        right_trim.correction_db, right_orig.correction_db,
        "non-overshooting Right curve must remain identical"
    );

    let i_180 = nearest_bin(&grid.freqs_hz, 180.0);
    let i_1000 = nearest_bin(&grid.freqs_hz, 1_000.0);
    assert!(
        left_trim.correction_db[i_180] >= 0.99,
        "expected distant +1.0 dB boost at 180 Hz preserved, got {:.3} dB",
        left_trim.correction_db[i_180]
    );
    assert!(
        left_trim.correction_db[i_1000] < left_orig.correction_db[i_1000] - 0.3,
        "expected overshooting 1 kHz peak trimmed: before={:.3}, after={:.3}",
        left_orig.correction_db[i_1000],
        left_trim.correction_db[i_1000]
    );

    let synth = synthesize_stereo_filter(
        &left_orig,
        &right_orig,
        fs_meas,
        fs_out,
        taps,
        0.0,
        0.0,
        cap_db,
    )
    .expect("synthesize_stereo_filter");
    assert!(
        synth.realized_gains.max_boost_db <= cap_db + 1e-3,
        "expected realized G_c <= {cap_db}, got {:.4} dB",
        synth.realized_gains.max_boost_db
    );
    let real_l = realized_response_db_on_grid(&synth.left, fs_out, &grid.freqs_hz).expect("real L");
    let real_r =
        realized_response_db_on_grid(&synth.right, fs_out, &grid.freqs_hz).expect("real R");
    let i_500 = nearest_bin(&grid.freqs_hz, 500.0);
    assert!(
        (real_l[i_180] - left_orig.correction_db[i_180]).abs() <= 0.15,
        "expected realized Left 180 Hz boost preserved within 0.15 dB: target={:.3}, realized={:.3}",
        left_orig.correction_db[i_180],
        real_l[i_180]
    );
    assert!(
        (real_r[i_500] - right_orig.correction_db[i_500]).abs() <= 0.15,
        "expected realized Right 500 Hz boost preserved within 0.15 dB: target={:.3}, realized={:.3}",
        right_orig.correction_db[i_500],
        real_r[i_500]
    );
}

#[test]
fn fir16_seat_consistency_weights_and_optimizer_loo_reporting() {
    let grid = LogFreqGrid::standard_audio();
    let n = grid.freqs_hz.len();

    // Single seat -> all 1.0.
    let single = SpatialAverage {
        freqs_hz: grid.freqs_hz.clone(),
        power_avg_db: vec![0.0; n],
        spread_db: vec![12.0; n],
        std_db: vec![6.0; n],
        position_dependent_mask: vec![true; n],
        position_count: 1,
    };
    assert!(
        seat_consistency_weights(&grid.freqs_hz, &single, 6.0)
            .iter()
            .all(|&w| (w - 1.0).abs() < 1e-12)
    );

    // Multi-seat -> consistent = 1.0, inconsistent comb = 0.0, intermediate in (0, 1).
    let mut std_db = vec![0.4; n];
    let mut spread_db = vec![1.0; n];
    let i_consistent = nearest_bin(&grid.freqs_hz, 120.0);
    let i_mid = nearest_bin(&grid.freqs_hz, 600.0);
    let i_bad = nearest_bin(&grid.freqs_hz, 3_000.0);
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        if (f / 600.0).log2().abs() < 0.35 {
            std_db[i] = 2.5;
            spread_db[i] = 4.0;
        } else if (f / 3_000.0).log2().abs() < 0.35 {
            std_db[i] = 4.5;
            spread_db[i] = 9.0;
        }
    }
    let multi = SpatialAverage {
        freqs_hz: grid.freqs_hz.clone(),
        power_avg_db: vec![0.0; n],
        spread_db,
        std_db,
        position_dependent_mask: vec![false; n],
        position_count: 5,
    };
    let w = seat_consistency_weights(&grid.freqs_hz, &multi, 6.0);
    assert!((w[i_consistent] - 1.0).abs() < 1e-12);
    assert!(
        w[i_mid] > 0.05 && w[i_mid] < 0.95,
        "expected intermediate weight in (0,1), got {}",
        w[i_mid]
    );
    assert!(
        w[i_bad].abs() < 1e-12,
        "expected 0.0 at comb bin, got {}",
        w[i_bad]
    );

    // End-to-end 5-seat optimizer run with LOO reporting & slope gate check.
    let seed_set = common::synth_room_set(5, Scenario::Dips);
    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 32_768;
    cfg.design.corr_min_hz = 40.0;
    cfg.design.max_boost_db = 4.0;
    cfg.target.bass_bump_db = 0.0;
    cfg.target.speaker_lf_corner_hz = Some(42.0);
    cfg.target.anchor_mode = TargetAnchorMode::Midband;
    cfg.verify.sweep_duration_s = 1.0;
    cfg.verify.sweep_start_hz = 40.0;

    let init_design = design_stereo_filters(&seed_set, &cfg).expect("init design");
    let opt_cfg = OptimizeConfig {
        max_iterations: 2,
        mag_damping: 0.55,
        phase_damping: 0.0,
        max_residual_trim_db: 3.0,
        min_score_improvement: 0.01,
    };
    let sess_cfg = SessionConfig {
        verify: cfg.verify.clone(),
        mic_angle_deg: 90.0,
        position_label: "sim".to_string(),
        position_m: None,
        campaign_pass_offset: 0,
        campaign_total_passes: None,
        active_profile_hash: None,
        playback_gain_db: -3.0,
        tail_s: 0.25,
        playback_tier: PlaybackTier::TierAFilterIsolation,
        reject_clipped_capture: true,
    };
    let ir_l = seed_set.left[0].ir.clone().expect("L ir");
    let ir_r = seed_set.right[0].ir.clone().expect("R ir");
    let mut sim = SimulatedRoomTransceiver::new(48_000, ir_l, ir_r);
    let stop = AtomicBool::new(false);

    let res = run_recursive_optimization(
        &seed_set,
        &mut sim,
        384_000,
        &DualMicCalibration::default(),
        &cfg,
        &opt_cfg,
        &sess_cfg,
        &stop,
    )
    .expect("recursive optimization");

    assert!(res.best_loo.is_some(), "expected best_loo on 5-seat room");
    for it in &res.iterations {
        assert!(it.loo_p95_20_250_l_db.is_some());
        assert!(it.loo_p95_20_250_r_db.is_some());
        assert!(it.loo_gap_20_250_db.is_some());
        assert!(it.loo_passed.is_some());
    }
    assert!(
        evaluate_slope_gate(&res.best_design, &cfg, 48_000).passed,
        "expected optimizer best_design to satisfy SLOPE gate"
    );

    // At seat-inconsistent bins (weight < 0.01), optimizer must not chase a large free-form delta.
    let w_l = seat_consistency_weights(
        &res.best_design.inspection.grid.freqs_hz,
        &res.best_design.inspection.left.spatial,
        cfg.design.spatial_null_spread_db,
    );
    let ff_init = init_design.left_correction.freeform_correction_db();
    let ff_best = res.best_design.left_correction.freeform_correction_db();
    for (i, &wi) in w_l.iter().enumerate() {
        if wi < 0.01 {
            let delta = (ff_best[i] - ff_init[i]).abs();
            assert!(
                delta < 0.5,
                "expected damped/zero residual delta at seat-inconsistent bin {i} ({:.1} Hz, w={wi:.4}), got delta={delta:.3} dB",
                res.best_design.inspection.grid.freqs_hz[i]
            );
        }
    }

    let tmp_dir = std::env::temp_dir().join(format!("roomfir_polish_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    let paths = export_experiment_report(&tmp_dir, &res).expect("export_experiment_report");
    let md = fs::read_to_string(&paths.report_md).expect("read report_md");
    assert!(
        md.contains("Leave-One-Seat-Out (LOO) Generalization"),
        "expected LOO section in experiment_report.md"
    );
    let json_text = fs::read_to_string(&paths.log_json).expect("read log_json");
    let parsed: ExperimentLogSummary = serde_json::from_str(&json_text).expect("parse log_json");
    assert!(parsed.best_loo.is_some());
    let _ = fs::remove_dir_all(&tmp_dir);
}
