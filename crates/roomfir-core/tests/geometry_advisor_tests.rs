// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! End-to-end TDD validation suite for Issue #8 (Room Geometry, Multi-Position Measurement,
//! Modal/SBIR Physical Models, Better Filter, Bounded Move/Treatment Advisor, `ap.room_profile/2`,
//! and Interactive Acoustic-Panel Placement Loop).

use std::f64::consts::PI;
use std::fs;
use std::path::PathBuf;

use audiophile_player_dsp::convolution::WavOutputFormat;
use roomfir_core::analysis::decay::{DecayConfig, analyze_decay};
use roomfir_core::analysis::fdw::{FdwConfig, compute_fdw_spectrum};
use roomfir_core::analysis::modes::{
    DEFAULT_MODAL_FMAX_HZ, ModeKind, modal_pressure_01, predict_modes, shoebox_eigenfreq_hz,
};
use roomfir_core::analysis::reflections::{
    SPEED_OF_SOUND_M_S, analyze_reflections, compare_etc_to_geometry, predict_shoebox_reflections,
};
use roomfir_core::analysis::resonance::{
    ResonanceCause, ResonanceConfig, analyze_bass, detect_room_resonances_with_geometry,
};
use roomfir_core::analysis::sbir::{DEFAULT_SBIR_FMAX_HZ, predict_sbir_for_channel};
use roomfir_core::analysis::spatial::spatial_power_average_weighted;
use roomfir_core::analysis::{LogFreqGrid, argmax_abs, find_direct_arrival};
use roomfir_core::config::{RoomGeometryConfig, RoomfirConfig, TargetAnchorMode};
use roomfir_core::design::design_stereo_filters;
use roomfir_core::io::{CalibrationState, Channel, Measurement, MeasurementSet};
use roomfir_core::measure::plan::{MeasurementPlanGoal, build_measurement_plan};
use roomfir_core::report::advisor::{
    MoveBoundsConfig, TreatmentKind, build_room_advice, compute_mirror_reflection_point,
};
use roomfir_core::report::panel_experiment::{
    evaluate_panel_candidate_from_irs, load_panel_experiment, plan_panel_experiment,
    record_panel_candidate_result, save_panel_experiment,
};
use roomfir_core::report::rew_export::{
    ExportOptions, ROOM_PROFILE_SCHEMA, ROOM_PROFILE_SCHEMA_V1, export_room_profile_with_options,
    load_room_profile_manifest,
};

fn textbook_room() -> RoomGeometryConfig {
    // 4.0 m (W) x 5.0 m (D) x 2.5 m (H) shoebox room:
    // Axial fundamentals:
    //   (1,0,0) = 343 / 8.0 = 42.875 Hz
    //   (0,1,0) = 343 / 10.0 = 34.300 Hz
    //   (0,2,0) = 343 / 5.0  = 68.600 Hz
    //   (0,0,1) = 343 / 5.0  = 68.600 Hz
    RoomGeometryConfig {
        dims_m: [4.0, 5.0, 2.5],
        speaker_l_m: [0.85, 0.70, 1.00],
        speaker_r_m: [3.15, 0.70, 1.00],
        listener_m: [2.00, 3.20, 1.00],
        surface_absorption: 0.15,
    }
}

fn synth_room_ir_with_mode_and_reflection(
    sr: u32,
    mode_hz: f64,
    mode_amp: f64,
    mode_tau_s: f64,
    refl_delay_ms: f64,
    refl_amp: f64,
) -> Vec<f64> {
    let fs = f64::from(sr);
    let len = 48_000usize;
    let peak = 2_048usize;
    let mut ir = vec![0.0_f64; len];
    ir[peak] = 1.0;

    // Early specular reflection at exact `refl_delay_ms`.
    let refl_idx = peak + ((refl_delay_ms * 1e-3 * fs).round() as usize);
    if refl_idx < len {
        ir[refl_idx] += refl_amp;
    }

    // Slow-decaying resonant room mode at `mode_hz`.
    let w0 = 2.0 * PI * mode_hz / fs;
    for (k, dst) in ir[peak..].iter_mut().enumerate() {
        let t = (k as f64) / fs;
        *dst += mode_amp * (-t / mode_tau_s).exp() * (w0 * (k as f64)).sin();
    }
    ir
}

fn make_meas(
    label: &str,
    ch: Channel,
    sr: u32,
    ir: Vec<f64>,
    pos_label: Option<&str>,
    pos_m: Option<[f64; 3]>,
) -> Measurement {
    let peak = argmax_abs(&ir);
    Measurement {
        label: label.to_string(),
        channel: Some(ch),
        sample_rate_hz: Some(sr),
        ir: Some(ir),
        ir_peak_index: peak,
        ir_start_time_s: 0.0,
        used_timing_ref: true,
        timing_offset_s: 0.0,
        uses_embedded_cal: true,
        cal_state: CalibrationState::Embedded,
        applied_cal: None,
        spl_offset_db: 75.0,
        output_name: None,
        input_source_name: None,
        active_profile_hash: None,
        mic_angle_deg: Some(90.0),
        position_label: pos_label.map(str::to_string),
        position_m: pos_m,
        fr: None,
        distortion: None,
    }
}

#[test]
fn shoebox_modal_eigenfrequencies_and_pressure_nodes_match_hand_computed_theory() {
    let geom = textbook_room();
    let modes = predict_modes(&geom, DEFAULT_MODAL_FMAX_HZ).unwrap();
    assert!(!modes.is_empty());

    // Exact hand-computed fundamentals for 4.0 x 5.0 x 2.5 m at c = 343.0 m/s:
    let m010 = modes.iter().find(|m| m.order == (0, 1, 0)).unwrap();
    assert_eq!(m010.kind, ModeKind::Axial);
    assert_eq!(m010.dominant_axis, Some(1));
    assert!((m010.freq_hz - 34.3).abs() < 1e-9);

    let m100 = modes.iter().find(|m| m.order == (1, 0, 0)).unwrap();
    assert_eq!(m100.kind, ModeKind::Axial);
    assert_eq!(m100.dominant_axis, Some(0));
    assert!((m100.freq_hz - 42.875).abs() < 1e-9);

    let m110 = modes.iter().find(|m| m.order == (1, 1, 0)).unwrap();
    assert_eq!(m110.kind, ModeKind::Tangential);
    let expected_110 =
        0.5 * SPEED_OF_SOUND_M_S * ((1.0 / 4.0_f64).powi(2) + (1.0 / 5.0_f64).powi(2)).sqrt();
    assert!((m110.freq_hz - expected_110).abs() < 1e-9);

    let m111 = modes.iter().find(|m| m.order == (1, 1, 1)).unwrap();
    assert_eq!(m111.kind, ModeKind::Oblique);
    assert!((m111.freq_hz - shoebox_eigenfreq_hz(geom.dims_m, (1, 1, 1))).abs() < 1e-9);

    // Pressure field checks: corner = 1.0 antinode, exact midpoint on (1,0,0) = 0.0 pressure node!
    assert!((modal_pressure_01(geom.dims_m, (1, 0, 0), [0.0, 2.5, 1.25]) - 1.0).abs() < 1e-9);
    assert!(modal_pressure_01(geom.dims_m, (1, 0, 0), [2.0, 2.5, 1.25]) < 1e-9);
    assert!(modal_pressure_01(geom.dims_m, (0, 1, 0), [2.0, 2.5, 1.25]) < 1e-9);
}

#[test]
fn sbir_quarter_wave_nulls_match_c_over_4d_and_cap_boost_in_designer() {
    let geom = textbook_room();
    let sbir_l = predict_sbir_for_channel(&geom, Channel::Left, DEFAULT_SBIR_FMAX_HZ).unwrap();
    let front = sbir_l.iter().find(|s| s.surface == "front_wall").unwrap();
    // Front wall distance = 0.70 m -> c / (4 * 0.70) = 122.5 Hz, half-wave peak = 245.0 Hz.
    assert!((front.distance_m - 0.70).abs() < 1e-9);
    assert!((front.first_null_hz - 122.5).abs() < 1e-6);
    assert!((front.first_peak_hz - 245.0).abs() < 1e-6);
    assert!(front.severity_01 > 0.5);

    // Synthesize a speaker with a deep dip right at 122.5 Hz (front-wall SBIR cancellation)
    // and verify the geometry-aware designer caps boost there ("fix by moving speaker, not boosting").
    let sr = 48_000u32;
    let fs = f64::from(sr);
    let notch_ir = |f0: f64| -> Vec<f64> {
        // Peaking cut biquad (-10 dB at 122.5 Hz, Q = 4.0)
        let a = 10.0_f64.powf(-10.0 / 40.0);
        let w0 = 2.0 * PI * f0 / fs;
        let alpha = w0.sin() / 8.0;
        let (b0, b1, b2) = (1.0 + alpha * a, -2.0 * w0.cos(), 1.0 - alpha * a);
        let (a0, a1, a2) = (1.0 + alpha / a, -2.0 * w0.cos(), 1.0 - alpha / a);
        let mut ir = vec![0.0_f64; 16_384];
        let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
        for (n, dst) in ir[2_048..].iter_mut().enumerate() {
            let x0 = if n == 0 { 1.0 } else { 0.0 };
            let y0 = (b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2) / a0;
            *dst = y0;
            x2 = x1;
            x1 = x0;
            y2 = y1;
            y1 = y0;
        }
        ir
    };
    let set = MeasurementSet {
        left: vec![make_meas(
            "L",
            Channel::Left,
            sr,
            notch_ir(122.5),
            Some("seat"),
            Some(geom.listener_m),
        )],
        right: vec![make_meas(
            "R",
            Channel::Right,
            sr,
            notch_ir(122.5),
            Some("seat"),
            Some(geom.listener_m),
        )],
        unassigned: vec![],
    };

    let mut cfg_no_geom = RoomfirConfig::default();
    cfg_no_geom.design.taps = 32_768;
    cfg_no_geom.target.anchor_mode = TargetAnchorMode::Midband;
    let d_no = design_stereo_filters(&set, &cfg_no_geom).unwrap();

    let mut cfg_geom = cfg_no_geom.clone();
    cfg_geom.geometry = Some(geom);
    let d_yes = design_stereo_filters(&set, &cfg_geom).unwrap();

    let i122 = d_yes.inspection.grid.nearest_index(122.5);
    assert!(
        d_yes.inspection.left.sbir_guarded_bins > 0,
        "expected SBIR-guarded bins at 122.5 Hz front-wall cancellation"
    );
    assert!(
        d_yes.left_correction.correction_db[i122] < d_no.left_correction.correction_db[i122] - 1.0,
        "SBIR boost cap should reduce boost at 122.5 Hz (geom={:+.2} dB vs no_geom={:+.2} dB)",
        d_yes.left_correction.correction_db[i122],
        d_no.left_correction.correction_db[i122]
    );
}

#[test]
fn five_method_fusion_attributes_modal_and_reflection_causes_and_bounds_moves() {
    let mut geom = textbook_room();
    // Place listener directly on the (0,1,0) depth-mode midpoint node (y = 2.50 m)!
    // Moving slightly off y = 2.50 m fills that deep null node.
    geom.listener_m = [2.00, 2.50, 1.00];
    let pred_refl = predict_shoebox_reflections(&geom).unwrap();
    let left_wall_refl = pred_refl
        .left
        .iter()
        .find(|r| r.surface == "left_wall")
        .unwrap();

    let sr = 48_000u32;
    // Inject strong lingering (0,2,0) axial mode at 68.6 Hz AND exact left-wall early reflection!
    let ir_l = synth_room_ir_with_mode_and_reflection(
        sr,
        68.6,
        0.045,
        0.22,
        left_wall_refl.delay_ms,
        0.35,
    );
    let ir_r = synth_room_ir_with_mode_and_reflection(
        sr,
        68.6,
        0.040,
        0.20,
        left_wall_refl.delay_ms + 1.5,
        0.20,
    );

    let grid = LogFreqGrid::standard_audio();
    let arr_l = find_direct_arrival(&ir_l, None).unwrap();
    let fdw_l =
        compute_fdw_spectrum(&ir_l, sr, arr_l.peak_index, &grid, &FdwConfig::default()).unwrap();
    let dec_l = analyze_decay(&ir_l, sr, arr_l.peak_index, &grid, &DecayConfig::default()).unwrap();
    let bass_l = analyze_bass(
        &grid.freqs_hz,
        &fdw_l.mag_db,
        Some(&dec_l),
        &ResonanceConfig::default(),
    )
    .unwrap();
    let etc_l = analyze_reflections(&ir_l, sr).unwrap();
    let matches_l = compare_etc_to_geometry(&etc_l, &pred_refl.left, 1.5);
    assert!(
        matches_l
            .iter()
            .any(|m| m.surface == "left_wall" && m.measured_delay_ms.is_some()),
        "ETC matcher must match injected left_wall reflection: {matches_l:?}"
    );

    let fused_l = detect_room_resonances_with_geometry(
        &grid.freqs_hz,
        &bass_l,
        Some(&dec_l),
        None,
        None,
        None,
        None,
        Some(&geom),
        Some(Channel::Left),
        Some(&matches_l),
    );
    let m68 = fused_l
        .iter()
        .find(|r| (r.freq_hz - 68.6).abs() < 6.0)
        .expect("expected 68.6 Hz mode in 5-method fused resonances");
    assert!(
        m68.methods.iter().any(|m| m == "theoretical_room_mode"),
        "expected 5th method 'theoretical_room_mode', got {:?}",
        m68.methods
    );
    assert!(
        matches!(m68.cause, ResonanceCause::Modal { .. }),
        "expected Modal attribution on 68.6 Hz mode, got {:?}",
        m68.cause
    );

    // Exact 3D mirror point on left_wall must lie strictly on x = 0.0 and obey Snell's law!
    let (hit, desc) = compute_mirror_reflection_point(
        geom.dims_m,
        geom.speaker_l_m,
        geom.listener_m,
        "left_wall",
    )
    .unwrap();
    assert!(hit[0].abs() < 1e-9);
    assert!(desc.contains("Left wall"));
    // Snell's law: dy1/dx1 == dy2/dx2
    let dy1 = (hit[1] - geom.speaker_l_m[1]).abs() / geom.speaker_l_m[0];
    let dy2 = (geom.listener_m[1] - hit[1]).abs() / geom.listener_m[0];
    assert!(
        (dy1 - dy2).abs() < 1e-6,
        "mirror point violated Snell's law: {dy1} vs {dy2}"
    );

    // Bounded move advisor + treatment advisor (Workstream D):
    let bounds = MoveBoundsConfig::default();
    let advice = build_room_advice(
        &geom,
        &fused_l,
        &[],
        &matches_l,
        &[],
        &["main_seat".to_string()],
        &bounds,
    )
    .unwrap();
    assert!(!advice.problems.is_empty());
    assert!(!advice.treatment_suggestions.is_empty());
    // Must suggest BOTH a BroadbandAbsorber on left_wall AND a BassTrap for the 68.6 Hz mode!
    assert!(
        advice
            .treatment_suggestions
            .iter()
            .any(|t| t.kind == TreatmentKind::BroadbandAbsorber
                && t.surface == "left_wall"
                && !t.verified)
    );
    assert!(
        advice
            .treatment_suggestions
            .iter()
            .any(|t| t.kind == TreatmentKind::BassTrap && !t.verified)
    );

    // Every move suggestion must strictly respect hard Euclidean displacement bounds and stay unverified!
    for mv in &advice.move_suggestions {
        assert!(!mv.verified, "predicted move must be marked verified=false");
        let lim = match mv.which {
            roomfir_core::report::advisor::MovablePoint::Listener => bounds.max_listener_move_m,
            _ => bounds.max_speaker_move_m,
        };
        assert!(
            mv.displacement_m <= lim + 1e-6,
            "{:?} move {:.3} m exceeded hard bound {:.3} m",
            mv.which,
            mv.displacement_m,
            lim
        );
    }

    // Export ap.room_profile/2 and verify both /2 round-trip and /1 backward compatibility!
    let set = MeasurementSet {
        left: vec![make_meas(
            "L",
            Channel::Left,
            sr,
            ir_l,
            Some("main"),
            Some(geom.listener_m),
        )],
        right: vec![make_meas(
            "R",
            Channel::Right,
            sr,
            ir_r,
            Some("main"),
            Some(geom.listener_m),
        )],
        unassigned: vec![],
    };
    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 32_768;
    cfg.geometry = Some(geom);
    let design = design_stereo_filters(&set, &cfg).unwrap();
    let mut out_dir = PathBuf::from(std::env::temp_dir());
    out_dir.push(format!("roomfir_v2_schema_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&out_dir);
    let (manifest, _, paths, published) = export_room_profile_with_options(
        &out_dir,
        "synthetic_geom",
        &design,
        &cfg,
        WavOutputFormat::Float64,
        ExportOptions {
            allow_fail: true,
            guard_existing_dir: false,
        },
    )
    .unwrap();
    assert!(published);
    assert_eq!(manifest.schema, ROOM_PROFILE_SCHEMA);
    assert!(manifest.advice.is_some());
    assert_eq!(manifest.measurements.len(), 2);
    assert_eq!(
        manifest.measurements[0].position_m,
        Some([2.00, 2.50, 1.00])
    );
    let md_text = fs::read_to_string(&paths.report_md).unwrap();
    assert!(md_text.contains("Suggested Position Changes (Predicted — Unverified)"));
    assert!(md_text.contains("Suggested Acoustic Treatment (Predicted — Unverified)"));

    // Backward compatibility: a legacy ap.room_profile/1 YAML without measurements/advice still loads!
    let v2_yaml = fs::read_to_string(&paths.profile_yaml).unwrap();
    let v1_dir = out_dir.join("legacy_v1");
    fs::create_dir_all(&v1_dir).unwrap();
    let v1_yaml = v2_yaml.replace(ROOM_PROFILE_SCHEMA, ROOM_PROFILE_SCHEMA_V1);
    fs::write(v1_dir.join("profile.yaml"), v1_yaml).unwrap();
    let loaded_v1 = load_room_profile_manifest(&v1_dir).unwrap();
    assert_eq!(loaded_v1.schema, ROOM_PROFILE_SCHEMA_V1);
    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn coordinate_weighted_spatial_average_and_measurement_plan_work_with_and_without_geometry() {
    let freqs = vec![50.0, 100.0, 200.0];
    let seat = vec![80.0, 80.0, 80.0];
    let far = vec![70.0, 70.0, 70.0];
    let listener = [2.0, 3.0, 1.0];
    let weighted = spatial_power_average_weighted(
        &freqs,
        &[&seat, &far],
        &[Some(listener), Some([3.2, 4.2, 1.0])],
        Some(listener),
        6.0,
    )
    .unwrap();
    let uniform = spatial_power_average_weighted(&freqs, &[&seat, &far], &[], None, 6.0).unwrap();
    // Seat is closer to listener than `far`, so weighted average must sit closer to 80 dB than uniform!
    assert!(weighted.power_avg_db[0] > uniform.power_avg_db[0] + 0.5);
    assert!(weighted.position_dependent_mask[0]);

    // MeasurementPlan with geometry keeps every coordinate strictly inside room bounds.
    let geom = textbook_room();
    for goal in [
        MeasurementPlanGoal::SpatialAverage,
        MeasurementPlanGoal::NullLocalization,
        MeasurementPlanGoal::ModalMapping,
        MeasurementPlanGoal::ReflectionCheck,
        MeasurementPlanGoal::Comprehensive,
    ] {
        let plan = build_measurement_plan(Some(&geom), goal, &[85.0], &[]).unwrap();
        assert!(!plan.steps.is_empty());
        assert_eq!(plan.estimated_passes_capture, plan.steps.len() * 2);
        for st in &plan.steps {
            assert!(st.coordinates_absolute);
            for i in 0..3 {
                assert!(st.target_position_m[i] > 0.0 && st.target_position_m[i] < geom.dims_m[i]);
            }
        }
    }

    // Without geometry, degrades gracefully to relative offsets around [0, 0, 0].
    let rel_plan =
        build_measurement_plan(None, MeasurementPlanGoal::SpatialAverage, &[], &[]).unwrap();
    assert!(rel_plan.steps.len() >= 5);
    assert!(!rel_plan.steps[0].coordinates_absolute);
}

#[test]
fn interactive_panel_experiment_ranks_effective_placement_above_ineffective_spot() {
    let geom = textbook_room();
    let pred_refl = predict_shoebox_reflections(&geom).unwrap();
    let left_wall = pred_refl
        .left
        .iter()
        .find(|r| r.surface == "left_wall")
        .unwrap();

    let sr = 48_000u32;
    // Baseline: strong left_wall reflection (0.40) + lingering 68.6 Hz mode.
    let base_l =
        synth_room_ir_with_mode_and_reflection(sr, 68.6, 0.045, 0.22, left_wall.delay_ms, 0.40);
    let base_r = synth_room_ir_with_mode_and_reflection(
        sr,
        68.6,
        0.040,
        0.20,
        left_wall.delay_ms + 1.0,
        0.25,
    );

    let grid = LogFreqGrid::standard_audio();
    let arr_l = find_direct_arrival(&base_l, None).unwrap();
    let fdw_l =
        compute_fdw_spectrum(&base_l, sr, arr_l.peak_index, &grid, &FdwConfig::default()).unwrap();
    let dec_l = analyze_decay(
        &base_l,
        sr,
        arr_l.peak_index,
        &grid,
        &DecayConfig::default(),
    )
    .unwrap();
    let bass_l = analyze_bass(
        &grid.freqs_hz,
        &fdw_l.mag_db,
        Some(&dec_l),
        &ResonanceConfig::default(),
    )
    .unwrap();
    let etc_l = analyze_reflections(&base_l, sr).unwrap();
    let matches_l = compare_etc_to_geometry(&etc_l, &pred_refl.left, 1.5);
    let fused_l = detect_room_resonances_with_geometry(
        &grid.freqs_hz,
        &bass_l,
        Some(&dec_l),
        None,
        None,
        None,
        None,
        Some(&geom),
        Some(Channel::Left),
        Some(&matches_l),
    );
    let advice = build_room_advice(
        &geom,
        &fused_l,
        &[],
        &matches_l,
        &[],
        &[],
        &MoveBoundsConfig::default(),
    )
    .unwrap();

    let mut exp = plan_panel_experiment(&geom, &advice, 1, 4, &[]).unwrap();
    assert!(exp.candidates.len() >= 2, "expected >= 2 panel candidates");
    let c_good = exp
        .candidates
        .iter()
        .find(|c| c.surface == "left_wall")
        .unwrap()
        .clone();
    let c_other = exp
        .candidates
        .iter()
        .find(|c| c.candidate_id != c_good.candidate_id)
        .unwrap()
        .clone();

    // Candidate 1 (good spot): panel cuts left_wall reflection from 0.40 -> 0.08 (-14 dB!)
    let good_l =
        synth_room_ir_with_mode_and_reflection(sr, 68.6, 0.040, 0.20, left_wall.delay_ms, 0.08);
    let m_good = evaluate_panel_candidate_from_irs(
        &base_l, &base_r, &good_l, &base_r, sr, &geom, &c_good, 0.0,
    )
    .unwrap();
    assert!(
        m_good.reflection_delta_db < -3.0 && m_good.composite_improvement_score > 1.0,
        "expected strong empirical improvement at left_wall mirror spot, got {m_good:?}"
    );

    // Candidate 2 (ineffective spot): virtually identical to baseline.
    let m_other = evaluate_panel_candidate_from_irs(
        &base_l, &base_r, &base_l, &base_r, sr, &geom, &c_other, 0.0,
    )
    .unwrap();

    record_panel_candidate_result(&mut exp, &c_other.candidate_id, m_other, 2).unwrap();
    record_panel_candidate_result(&mut exp, &c_good.candidate_id, m_good, 2).unwrap();

    assert_eq!(
        exp.winner_candidate_id.as_deref(),
        Some(c_good.candidate_id.as_str())
    );
    assert_eq!(exp.results[0].rank, 1);
    assert!(exp.results[0].verified);

    // JSON persistence round-trip + greedy Round 2 excludes Round 1 winner!
    let mut state_path = PathBuf::from(std::env::temp_dir());
    state_path.push(format!("roomfir_panel_exp_{}.json", std::process::id()));
    save_panel_experiment(&state_path, &exp).unwrap();
    let loaded = load_panel_experiment(&state_path).unwrap();
    assert_eq!(loaded, exp);
    let _ = fs::remove_file(&state_path);

    let round2 = plan_panel_experiment(&geom, &advice, 2, 4, &[c_good.clone()]).unwrap();
    assert!(
        round2
            .candidates
            .iter()
            .all(|c| c.surface != c_good.surface || c.location_m != c_good.location_m)
    );
}

#[test]
fn review2_m2_m4_m5_p6_f6_panel_modes_etc_advisor_and_sbir() {
    use roomfir_core::analysis::modes::shoebox_eigenfreq_hz;
    use roomfir_core::analysis::reflections::{EtcAnalysis, PredictedReflection, ReflectionPeak};
    use roomfir_core::report::panel_experiment::PanelCandidate;
    use std::time::Instant;

    let geom = textbook_room();
    let pred_refl = predict_shoebox_reflections(&geom).unwrap();
    let left_wall = pred_refl
        .left
        .iter()
        .find(|r| r.surface == "left_wall")
        .unwrap();
    let back_wall = pred_refl
        .left
        .iter()
        .find(|r| r.surface == "back_wall")
        .unwrap();
    let sr = 48_000u32;

    // Helper: IR with direct impulse + two controllable wall reflections.
    let make_two_refl_ir = |amp_left: f64, amp_back: f64| -> Vec<f64> {
        let mut ir = vec![0.0_f64; 16_384];
        let pk = 1_024usize;
        ir[pk] = 1.0;
        let off_l = ((left_wall.delay_ms * 1e-3) * f64::from(sr)).round() as usize;
        let off_b = ((back_wall.delay_ms * 1e-3) * f64::from(sr)).round() as usize;
        ir[pk + off_l] += amp_left;
        ir[pk + off_b] += amp_back;
        ir
    };

    // M2: Baseline has strong left_wall (0.40) AND strong untreated back_wall (0.35).
    // Complete absorption of left_wall (0.0 -> vanishes from ETC!) must score strictly BETTER
    // than partial attenuation (0.25), never falling back to the untreated back_wall (-9 dB)!
    let base_l = make_two_refl_ir(0.40, 0.35);
    let partial_l = make_two_refl_ir(0.25, 0.35);
    let absorbed_l = make_two_refl_ir(0.0, 0.35);
    let cand_lw = PanelCandidate {
        candidate_id: "c_lw".to_string(),
        surface: "left_wall".to_string(),
        kind: TreatmentKind::BroadbandAbsorber,
        location_m: [0.0, 1.5, 1.0],
        location_description: "left wall mirror".to_string(),
        target_freq_hz: 500.0,
        predicted_improvement_db: 6.0,
        rationale: "absorb left wall".to_string(),
    };
    let m_partial = evaluate_panel_candidate_from_irs(
        &base_l, &base_l, &partial_l, &base_l, sr, &geom, &cand_lw, 0.0,
    )
    .unwrap();
    let m_absorbed = evaluate_panel_candidate_from_irs(
        &base_l,
        &base_l,
        &absorbed_l,
        &base_l,
        sr,
        &geom,
        &cand_lw,
        0.0,
    )
    .unwrap();
    assert!(
        m_absorbed.reflection_delta_db < m_partial.reflection_delta_db - 4.0,
        "M2: full absorption ({:+.2} dB) must beat partial attenuation ({:+.2} dB)",
        m_absorbed.reflection_delta_db,
        m_partial.reflection_delta_db
    );
    assert!(
        m_absorbed.composite_improvement_score > m_partial.composite_improvement_score,
        "M2: full absorption score ({:.2}) must beat partial score ({:.2})",
        m_absorbed.composite_improvement_score,
        m_partial.composite_improvement_score
    );

    // M4: 50 m cube @ 2000 Hz must reject fast without hanging; zero dimension returns NaN.
    assert!(shoebox_eigenfreq_hz([0.0, 4.0, 3.0], (1, 0, 0)).is_nan());
    let huge_geom = RoomGeometryConfig {
        dims_m: [50.0, 50.0, 50.0],
        speaker_l_m: [10.0, 10.0, 2.0],
        speaker_r_m: [20.0, 10.0, 2.0],
        listener_m: [15.0, 20.0, 2.0],
        surface_absorption: 0.15,
    };
    let t0 = Instant::now();
    let res_huge = predict_modes(&huge_geom, 2_000.0);
    assert!(
        res_huge.is_err() && t0.elapsed().as_millis() < 200,
        "M4: huge room @ 2000 Hz must fail fast (<200ms), got {:?} in {:?}",
        res_huge.is_ok(),
        t0.elapsed()
    );

    // M5: One measured ETC peak near two predicted surfaces must match AT MOST ONE surface!
    let etc_one = EtcAnalysis {
        sample_rate_hz: 48_000,
        direct_peak_index: 1000,
        direct_arrival_ms: 20.83,
        direct_peak_db: 0.0,
        reflections: vec![ReflectionPeak {
            sample_index: 1242,
            delay_ms: 5.05,
            level_db: -10.0,
            path_diff_m: 1.73,
        }],
        first_reflection_ms: Some(5.05),
        first_reflection_level_db: Some(-10.0),
        edt_ms: 200.0,
        t20_ms: 250.0,
        decay_slope_db_per_s: -240.0,
    };
    let two_preds = vec![
        PredictedReflection {
            surface: "floor".to_string(),
            path_diff_m: 1.72,
            delay_ms: 5.00,
            predicted_level_db: -10.0,
        },
        PredictedReflection {
            surface: "front_wall".to_string(),
            path_diff_m: 1.76,
            delay_ms: 5.15,
            predicted_level_db: -11.0,
        },
    ];
    let matches_1to1 = compare_etc_to_geometry(&etc_one, &two_preds, 1.5);
    let matched_count = matches_1to1
        .iter()
        .filter(|m| m.measured_delay_ms.is_some())
        .count();
    assert_eq!(
        matched_count, 1,
        "M5: single measured peak must match at most 1 surface, got {matches_1to1:?}"
    );
    assert!(matches_1to1[0].measured_delay_ms.is_some()); // floor (err 0.05) beats front_wall (err 0.10)
    assert!(matches_1to1[1].measured_delay_ms.is_none());

    // P6: AcousticProblem.measured separates measured ETC matches from pure SBIR/image predictions.
    let advice = build_room_advice(
        &geom,
        &[],
        &[],
        &matches_1to1,
        &[],
        &[],
        &MoveBoundsConfig::default(),
    )
    .unwrap();
    assert!(
        advice
            .problems
            .iter()
            .any(|p| p.measured && matches!(p.cause, ResonanceCause::Reflection { .. })),
        "P6: matched ETC reflection must have measured=true"
    );
    assert!(
        advice
            .problems
            .iter()
            .any(|p| !p.measured && matches!(p.cause, ResonanceCause::Sbir { .. })),
        "P6: pure SBIR prediction must have measured=false"
    );

    // F6: Closer SBIR wall must strictly outrank farther near wall (no saturation at 1.0).
    let mut near_geom = textbook_room();
    near_geom.speaker_l_m = [0.20, 0.50, 1.0];
    let sbir = predict_sbir_for_channel(&near_geom, Channel::Left, 600.0).unwrap();
    let lw = sbir.iter().find(|s| s.surface == "left_wall").unwrap();
    let fw = sbir.iter().find(|s| s.surface == "front_wall").unwrap();
    assert!(
        lw.severity_01 > fw.severity_01 && lw.severity_01 < 1.0,
        "F6: 0.20 m wall ({:.3}) must strictly outrank 0.50 m wall ({:.3}) without saturating",
        lw.severity_01,
        fw.severity_01
    );
}

#[test]
fn review_room1_sbir_cost_includes_near_wall_above_260hz_and_avoids_sub45hz_bias() {
    let geom = RoomGeometryConfig {
        dims_m: [3.6, 5.2, 2.5],
        speaker_l_m: [1.22, 0.30, 0.95],
        speaker_r_m: [2.38, 0.30, 0.95],
        listener_m: [1.80, 2.60, 1.05],
        surface_absorption: 0.15,
    };
    let advice = build_room_advice(
        &geom,
        &[],
        &[],
        &[],
        &[],
        &["listening_position".to_string()],
        &MoveBoundsConfig::default(),
    )
    .unwrap();

    // Near front wall (0.30 m -> ~286 Hz null) must appear in the problem ledger.
    assert!(
        advice.problems.iter().any(|p| {
            matches!(&p.cause, ResonanceCause::Sbir { surface, predicted_hz, .. }
                if surface == "front_wall" && *predicted_hz > 260.0 && *predicted_hz < 320.0)
        }),
        "ROOM-1: expected front_wall SBIR problem around ~286 Hz, got {:?}",
        advice.problems
    );

    // Every move suggestion must stay bounded, avoid pushing speakers closer to the front wall
    // just to disappear past 260 Hz, and label SBIR deltas with a valid surface >= 45 Hz.
    for mv in &advice.move_suggestions {
        if mv.which == roomfir_core::report::advisor::MovablePoint::SpeakerL
            || mv.which == roomfir_core::report::advisor::MovablePoint::SpeakerR
        {
            assert!(
                mv.suggested_m[1] >= mv.current_m[1] - 0.05,
                "ROOM-1: speaker should not be pushed into front wall to hide >260 Hz SBIR null: {mv:?}"
            );
        }
        for d in &mv.predicted_effect {
            if d.problem_label.starts_with("SBIR (") {
                assert!(
                    d.freq_hz >= 45.0,
                    "ROOM-1: SBIR delta must not come from sub-45 Hz far-wall pair: {d:?}"
                );
                assert!(
                    [
                        "left_wall",
                        "right_wall",
                        "front_wall",
                        "back_wall",
                        "floor",
                        "ceiling"
                    ]
                    .iter()
                    .any(|s| d.problem_label == format!("SBIR ({s})")),
                    "ROOM-1: invalid SBIR surface label: {d:?}"
                );
            }
        }
    }
}
