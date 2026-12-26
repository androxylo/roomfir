// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! SV Phase 4 integration tests: ETC early reflections, shoebox image-source geometry,
//! positive + negative T1–T9 / real C8 / acoustic C5 & C6 / aggregate C9 checks,
//! and atomic verification report export.

use std::fs;
use std::sync::atomic::AtomicBool;

use roomfir_core::analysis::reflections::{
    SPEED_OF_SOUND_M_S, analyze_reflections, compare_etc_to_geometry, predict_shoebox_reflections,
};
use roomfir_core::config::{RoomGeometryConfig, RoomfirConfig, TargetAnchorMode};
use roomfir_core::design::design_stereo_filters;
use roomfir_core::io::cal::{DualMicCalibration, MicCalibration};
use roomfir_core::io::{CalibrationState, Channel, Measurement, MeasurementSet};
use roomfir_core::measure::session::{
    PlaybackTier, SessionConfig, SimulatedRoomTransceiver, run_verification_session,
};
use roomfir_core::report::acoustic_verify::{
    AcousticReference, evaluate_acoustic_verification, export_acoustic_verification_report,
};
use roomfir_core::report::criteria::evaluate_criteria;
use roomfir_core::report::profile_export::stereo_ir_fingerprint;

fn peaking_biquad_ir(sr: u32, f0_hz: f64, gain_db: f64, q: f64, len: usize) -> Vec<f64> {
    let a = 10.0_f64.powf(gain_db / 40.0);
    let w0 = 2.0 * std::f64::consts::PI * f0_hz / f64::from(sr);
    let alpha = w0.sin() / (2.0 * q);
    let cos_w0 = w0.cos();

    let b0 = 1.0 + alpha * a;
    let b1 = -2.0 * cos_w0;
    let b2 = 1.0 - alpha * a;
    let a0 = 1.0 + alpha / a;
    let a1 = -2.0 * cos_w0;
    let a2 = 1.0 - alpha / a;

    let (b0, b1, b2, a1, a2) = (b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0);
    let mut y = vec![0.0_f64; len];
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    for (n, out) in y.iter_mut().enumerate() {
        let x0 = if n == 0 { 1.0 } else { 0.0 };
        let yn = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        *out = yn;
        x2 = x1;
        x1 = x0;
        y2 = y1;
        y1 = yn;
    }
    y
}

fn make_seed_measurement(label: &str, ch: Channel, sr: u32, ir: Vec<f64>) -> Measurement {
    let peak = ir
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
        .map(|(i, _)| i)
        .unwrap_or(0);
    Measurement {
        label: label.to_string(),
        channel: Some(ch),
        sample_rate_hz: Some(sr),
        ir: Some(ir),
        ir_peak_index: Some(peak),
        ir_start_time_s: 0.0,
        used_timing_ref: true,
        timing_offset_s: 0.0,
        uses_embedded_cal: false,
        cal_state: CalibrationState::Embedded,
        applied_cal: None,
        spl_offset_db: 0.0,
        output_name: None,
        input_source_name: None,
        active_profile_hash: None,
        mic_angle_deg: Some(90.0),
        position_label: Some("main".to_string()),
        position_m: None,
        fr: None,
        distortion: None,
    }
}

fn fast_test_config() -> RoomfirConfig {
    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 65_536;
    cfg.target.bass_bump_db = 0.0;
    cfg.target.respect_lf_rolloff = false;
    cfg.target.anchor_mode = TargetAnchorMode::Midband;
    cfg.penalties.max_bass_resonance_penalty_db = 0.0;
    cfg.penalties.max_decay_penalty_db = 0.0;
    cfg.penalties.max_harmonic_penalty_db = 0.0;
    cfg.penalties.max_total_annoyance_penalty_db = 0.0;
    cfg.verify.sweep_duration_s = 1.0;
    cfg.verify.sweep_level_dbfs = -18.0;
    cfg
}

#[test]
fn etc_detects_synthetic_early_reflections_and_matches_hand_computed_shoebox_geometry() {
    let sr = 48_000u32;
    let mut ir = vec![0.0_f64; sr as usize];
    let direct_idx = 200usize;
    ir[direct_idx] = 1.0;
    // Inject two distinct early reflections: +4.0 ms (-10 dB) and +12.0 ms (-16 dB).
    let r1_idx = direct_idx + ((0.004 * f64::from(sr)).round() as usize);
    let r2_idx = direct_idx + ((0.012 * f64::from(sr)).round() as usize);
    ir[r1_idx] = 10.0_f64.powf(-10.0 / 20.0);
    ir[r2_idx] = -10.0_f64.powf(-16.0 / 20.0);
    // Add gentle deterministic exponentially decaying tail so EDT/T20 reflect a real room (~200 ms).
    for (i, slot) in ir
        .iter_mut()
        .enumerate()
        .take(direct_idx + 20_000)
        .skip(r2_idx + 10)
    {
        let t = ((i - direct_idx) as f64) / f64::from(sr);
        let sign = if (i * 17 + 3) % 2 == 0 { 1.0 } else { -1.0 };
        *slot += sign * 0.015 * (-t * 14.0).exp();
    }

    let etc = analyze_reflections(&ir, sr).expect("ETC analysis");
    assert_eq!(etc.direct_peak_index, direct_idx);
    assert!(
        etc.reflections.len() >= 2,
        "expected >= 2 reflections, got {:?}",
        etc.reflections
    );
    let near_4ms = etc
        .reflections
        .iter()
        .find(|r| (r.delay_ms - 4.0).abs() < 0.15)
        .expect("4 ms reflection missing");
    assert!(
        (near_4ms.level_db - (-10.0)).abs() < 1.0,
        "4 ms reflection level={:.2} dB",
        near_4ms.level_db
    );
    let near_12ms = etc
        .reflections
        .iter()
        .find(|r| (r.delay_ms - 12.0).abs() < 0.15)
        .expect("12 ms reflection missing");
    assert!(
        (near_12ms.level_db - (-16.0)).abs() < 1.0,
        "12 ms reflection level={:.2} dB",
        near_12ms.level_db
    );
    assert!(etc.edt_ms > 0.0 && etc.edt_ms.is_finite());
    assert!(etc.t20_ms > 0.0 && etc.t20_ms.is_finite());
    assert!(etc.decay_slope_db_per_s < 0.0 && etc.decay_slope_db_per_s.is_finite());

    // Hand-computed shoebox geometry check (SV §9 Phase 7 test).
    let geom = RoomGeometryConfig {
        dims_m: [4.0, 5.0, 3.0],
        speaker_l_m: [1.0, 1.0, 1.0],
        speaker_r_m: [3.0, 1.0, 1.0],
        listener_m: [2.0, 3.0, 1.0],
        surface_absorption: 0.19, // sqrt(1 - 0.19) = 0.9 exactly
    };
    let pred = predict_shoebox_reflections(&geom).expect("shoebox predict");
    // Direct distance L->listener: sqrt((2-1)^2 + (3-1)^2 + 0) = sqrt(5) m.
    let d0 = 5.0_f64.sqrt();
    assert!((pred.direct_distance_l_m - d0).abs() < 1e-12);
    assert!((pred.direct_distance_r_m - d0).abs() < 1e-12);
    assert!(pred.expected_lr_delay_us.abs() < 1e-9);

    // Floor image of L is [1.0, 1.0, -1.0] -> distance to [2.0, 3.0, 1.0] is sqrt(1 + 4 + 4) = 3.0 m.
    let floor_pred = pred
        .left
        .iter()
        .find(|r| r.surface == "floor")
        .expect("floor reflection");
    let expected_floor_delay_ms = ((3.0 - d0) / SPEED_OF_SOUND_M_S) * 1_000.0;
    assert!(
        (floor_pred.delay_ms - expected_floor_delay_ms).abs() < 1e-9,
        "floor delay {} vs hand-computed {}",
        floor_pred.delay_ms,
        expected_floor_delay_ms
    );
    let expected_floor_level_db = 20.0 * ((d0 / 3.0) * 0.9).log10();
    assert!((floor_pred.predicted_level_db - expected_floor_level_db).abs() < 1e-9);

    // Build an IR with a reflection right at floor's predicted arrival delay and confirm match!
    let mut geo_ir = vec![0.0_f64; 16_384];
    geo_ir[100] = 1.0;
    let floor_samp = 100 + ((expected_floor_delay_ms * 1e-3 * f64::from(sr)).round() as usize);
    geo_ir[floor_samp] = (d0 / 3.0) * 0.9;
    let geo_etc = analyze_reflections(&geo_ir, sr).expect("geo ETC");
    let matches = compare_etc_to_geometry(&geo_etc, &pred.left, 0.5);
    let floor_match = matches
        .iter()
        .find(|m| m.surface == "floor")
        .expect("floor match entry");
    assert!(
        floor_match.measured_delay_ms.is_some() && floor_match.delay_err_ms.unwrap().abs() < 0.15,
        "expected floor match within 0.15 ms, got {floor_match:?}"
    );
}

#[test]
fn phase4_matching_room_passes_all_t1_to_t9_and_c8_c9_and_exports_atomically() {
    let sr = 48_000u32;
    let cfg = fast_test_config();
    let room_l = peaking_biquad_ir(sr, 120.0, 6.0, 3.0, 8_192);
    let room_r = peaking_biquad_ir(sr, 120.0, 6.0, 3.0, 8_192);

    let seed_meas = MeasurementSet {
        left: vec![make_seed_measurement(
            "L_main",
            Channel::Left,
            sr,
            room_l.clone(),
        )],
        right: vec![make_seed_measurement(
            "R_main",
            Channel::Right,
            sr,
            room_r.clone(),
        )],
        unassigned: vec![],
    };
    let design = design_stereo_filters(&seed_meas, &cfg).expect("design");
    let static_criteria = evaluate_criteria(&design, &cfg).expect("static criteria");
    assert!(
        static_criteria.all_passed,
        "static criteria failed: {:?}",
        static_criteria.checks
    );

    let f384 = &design.filter_384000;
    let active_hash = stereo_ir_fingerprint(f384.sample_rate_hz, &f384.left, &f384.right);

    let cal_90 = MicCalibration::parse(
        "\"Sens Factor = -0.5dB\"\n20.0 0.0\n100.0 0.0\n1000.0 0.0\n5000.0 -3.0\n12000.0 -6.0\n20000.0 -6.0\n",
        "umik_90deg.txt",
    )
    .expect("cal90");
    let dual_cal = DualMicCalibration {
        direct_0deg: None,
        vertical_90deg: Some(cal_90.clone()),
    };

    let mut sim = SimulatedRoomTransceiver::new(sr, room_l, room_r);
    sim.mic_error_cal = Some(cal_90);

    let sess_cfg = SessionConfig {
        verify: cfg.verify.clone(),
        mic_angle_deg: 90.0,
        position_label: "main_seat".to_string(),
        position_m: None,
        campaign_pass_offset: 0,
        campaign_total_passes: None,
        playback_gain_db: -3.0,
        active_profile_hash: Some(active_hash.clone()),
        tail_s: 0.45,
        playback_tier: PlaybackTier::TierAFilterIsolation,
        reject_clipped_capture: true,
    };
    let stop = AtomicBool::new(false);
    let session = run_verification_session(
        &mut sim,
        &f384.left,
        &f384.right,
        f384.sample_rate_hz,
        &dual_cal,
        &sess_cfg,
        &stop,
    )
    .expect("run 6-pass session");

    let reference =
        AcousticReference::from_design(&design, &cfg, Some(active_hash.clone())).expect("ref");
    let report =
        evaluate_acoustic_verification(&session, &reference, &cfg).expect("acoustic verify");

    assert!(report.t1_passed, "T1 failed: {:?}", report.checks);
    assert!(
        report.t2_passed && report.c8_passed,
        "T2/C8 failed: {:?}",
        report.checks
    );
    assert!(report.t3_passed, "T3 failed: {:?}", report.checks);
    assert!(report.t4_passed, "T4/C5 failed: {:?}", report.checks);
    assert!(report.t6_passed, "T6/C6 failed: {:?}", report.checks);
    assert!(report.t8_passed, "T8 failed: {:?}", report.checks);
    assert!(report.t9_passed, "T9 failed: {:?}", report.checks);
    assert!(report.c9_passed, "C9 failed: {:?}", report.checks);

    // Fold into CriteriaReport and confirm C8/C9 attached cleanly.
    let combined = static_criteria.with_acoustic_verification(&report);
    assert!(combined.all_passed);
    assert!(combined.acoustic_verification.as_ref().unwrap().c9_passed);
    assert!(combined.checks.iter().any(|c| c.id == "T2/C8" && c.passed));
    assert!(combined.checks.iter().any(|c| c.id == "C9" && c.passed));

    // Export atomically to a temp directory and confirm all artifacts exist cleanly.
    let out_dir = std::env::temp_dir().join(format!(
        "roomfir_phase4_verify_export_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&out_dir);
    let exported = export_acoustic_verification_report(&out_dir, &report).expect("atomic export");
    assert!(exported.report_json.is_file());
    assert!(exported.report_md.is_file());
    for fname in [
        "verified_left_bypass.txt",
        "verified_right_bypass.txt",
        "verified_both_bypass.txt",
        "verified_left_active.txt",
        "verified_right_active.txt",
        "verified_both_active.txt",
    ] {
        assert!(
            exported.rew_dir.join(fname).is_file(),
            "missing overlay {fname}"
        );
    }
    let md = fs::read_to_string(&exported.report_md).expect("read md");
    assert!(md.contains("Verdict (`C9`):** **PASS**"));
    assert!(md.contains(&active_hash));
    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn phase4_negative_tests_genuinely_fail_t1_t2_t4_t6_t8_t9_and_c9() {
    let sr = 48_000u32;
    let cfg = fast_test_config();
    let room_l = peaking_biquad_ir(sr, 120.0, 6.0, 3.0, 8_192);
    let room_r = peaking_biquad_ir(sr, 120.0, 6.0, 3.0, 8_192);

    let seed_meas = MeasurementSet {
        left: vec![make_seed_measurement(
            "L_main",
            Channel::Left,
            sr,
            room_l.clone(),
        )],
        right: vec![make_seed_measurement(
            "R_main",
            Channel::Right,
            sr,
            room_r.clone(),
        )],
        unassigned: vec![],
    };
    let design = design_stereo_filters(&seed_meas, &cfg).expect("design");
    let f384 = &design.filter_384000;
    let active_hash = stereo_ir_fingerprint(f384.sample_rate_hz, &f384.left, &f384.right);
    let reference =
        AcousticReference::from_design(&design, &cfg, Some(active_hash.clone())).expect("ref");
    let no_cal = DualMicCalibration::default();
    let sess_cfg = SessionConfig {
        verify: cfg.verify.clone(),
        mic_angle_deg: 90.0,
        position_label: "main_seat".to_string(),
        position_m: None,
        campaign_pass_offset: 0,
        campaign_total_passes: None,
        playback_gain_db: -3.0,
        active_profile_hash: Some(active_hash.clone()),
        tail_s: 0.45,
        playback_tier: PlaybackTier::TierAFilterIsolation,
        reject_clipped_capture: true,
    };
    let stop = AtomicBool::new(false);

    // 1. Negative T1: wrong speaker/mic position (+8 dB 1 kHz bump absent from seed) MUST fail T1 & C9.
    let wrong_room = peaking_biquad_ir(sr, 1_000.0, 8.0, 2.0, 8_192);
    let mut sim_wrong = SimulatedRoomTransceiver::new(sr, wrong_room.clone(), wrong_room);
    let sess_wrong = run_verification_session(
        &mut sim_wrong,
        &f384.left,
        &f384.right,
        f384.sample_rate_hz,
        &no_cal,
        &sess_cfg,
        &stop,
    )
    .expect("wrong room session");
    let rep_wrong = evaluate_acoustic_verification(&sess_wrong, &reference, &cfg).expect("eval");
    assert!(!rep_wrong.t1_passed, "T1 MUST fail on mismatched room");
    assert!(!rep_wrong.c9_passed, "C9 MUST fail when T1 fails");

    // 2. Negative T2/C8 & T3: bypass/unity FIR against +6 dB room mode -> T1 passes, T2/C8 & T3 MUST fail!
    let mut unity_fir = vec![0.0_f64; 1024];
    unity_fir[0] = 1.0;
    let mut sim_match = SimulatedRoomTransceiver::new(sr, room_l.clone(), room_r.clone());
    let sess_flat = run_verification_session(
        &mut sim_match,
        &unity_fir,
        &unity_fir,
        f384.sample_rate_hz,
        &no_cal,
        &sess_cfg,
        &stop,
    )
    .expect("flat fir session");
    let rep_flat = evaluate_acoustic_verification(&sess_flat, &reference, &cfg).expect("eval");
    assert!(rep_flat.t1_passed, "T1 should still pass on matching room");
    assert!(
        !rep_flat.t2_passed && !rep_flat.c8_passed,
        "T2/C8 MUST fail with uncorrected FIR"
    );
    assert!(
        !rep_flat.t3_passed,
        "T3 MUST fail when realized delta != predicted FIR"
    );
    assert!(!rep_flat.c9_passed, "C9 MUST fail when C8 fails");

    // 3. Negative T4/C5: inject strong symmetric pre-ringing before the direct peak -> T4 & C9 MUST fail!
    let mut sess_prering = run_verification_session(
        &mut sim_match,
        &f384.left,
        &f384.right,
        f384.sample_rate_hz,
        &no_cal,
        &sess_cfg,
        &stop,
    )
    .expect("base passing session");
    let base_rep = evaluate_acoustic_verification(&sess_prering, &reference, &cfg).expect("base");
    assert!(base_rep.c9_passed, "sanity: base session must pass C9");

    // Negative C9 hash guard: clearing active_profile_hash MUST fail C9 even when T1..T9 pass!
    let mut sess_no_hash = sess_prering.clone();
    sess_no_hash.active_profile_hash = None;
    let rep_no_hash =
        evaluate_acoustic_verification(&sess_no_hash, &reference, &cfg).expect("eval");
    assert!(
        !rep_no_hash.c9_passed,
        "C9 MUST fail when active_profile_hash is missing"
    );

    // Inject linear-phase pre-ringing 8 ms before direct arrival in left_active IR.
    if let Some(ref mut ir) = sess_prering.left_active.measurement.ir {
        let pk = sess_prering
            .left_active
            .measurement
            .ir_peak_index
            .unwrap_or(200);
        let ring_start = pk.saturating_sub(400);
        for k in 0..200 {
            let amp = 0.25 * (2.0 * std::f64::consts::PI * (k as f64) / 20.0).sin();
            ir[ring_start + k] += amp;
        }
    }
    let rep_prering =
        evaluate_acoustic_verification(&sess_prering, &reference, &cfg).expect("eval");
    assert!(
        !rep_prering.t4_passed,
        "T4/C5 MUST fail on pre-ringing (got {:.1} dB)",
        rep_prering.t4_pre_ringing_db
    );
    assert!(!rep_prering.c9_passed, "C9 MUST fail when T4 fails");

    // 4. Negative T6/C6: misaligned Right channel (+3 dB gain & +20 samples = 417 us delay) MUST fail T6 & C9!
    let mut shifted_r = vec![0.0_f64; room_r.len() + 20];
    let gain_3db = 10.0_f64.powf(3.0 / 20.0);
    for (i, &v) in room_r.iter().enumerate() {
        shifted_r[i + 20] = v * gain_3db;
    }
    let mut sim_lr_bad = SimulatedRoomTransceiver::new(sr, room_l.clone(), shifted_r);
    let sess_lr_bad = run_verification_session(
        &mut sim_lr_bad,
        &f384.left,
        &f384.right,
        f384.sample_rate_hz,
        &no_cal,
        &sess_cfg,
        &stop,
    )
    .expect("lr bad session");
    let rep_lr_bad = evaluate_acoustic_verification(&sess_lr_bad, &reference, &cfg).expect("eval");
    assert!(
        !rep_lr_bad.t6_passed,
        "T6/C6 MUST fail on L/R level/delay mismatch (diff={:.2} dB, delay={:.1} us)",
        rep_lr_bad.t6_lr_level_max_diff_db, rep_lr_bad.t6_lr_delay_diff_us
    );
    assert!(!rep_lr_bad.c9_passed);

    // 5. Negative T8 & T9: H2 post-capture clip guard rejects clipped capture by default, AND when
    //    evaluating a clipped session directly (reject_clipped_capture=false), T8, T9, and C9 MUST fail!
    let mut sim_clip = SimulatedRoomTransceiver::new(sr, room_l, room_r);
    sim_clip.h2_coeff = 0.6;
    sim_clip.capture_gain = 15.0;
    let clip_err = run_verification_session(
        &mut sim_clip,
        &f384.left,
        &f384.right,
        f384.sample_rate_hz,
        &no_cal,
        &sess_cfg,
        &stop,
    );
    assert!(
        clip_err.is_err() && clip_err.unwrap_err().contains("post-capture clip guard"),
        "H2: default SessionConfig must reject clipped microphone capture"
    );
    let mut allow_clip_cfg = sess_cfg.clone();
    allow_clip_cfg.reject_clipped_capture = false;
    let sess_clip = run_verification_session(
        &mut sim_clip,
        &f384.left,
        &f384.right,
        f384.sample_rate_hz,
        &no_cal,
        &allow_clip_cfg,
        &stop,
    )
    .expect("clip session with post-capture guard disabled");
    let rep_clip = evaluate_acoustic_verification(&sess_clip, &reference, &cfg).expect("eval");
    assert!(
        !rep_clip.t8_passed,
        "T8 MUST fail on high THD / capture clipping"
    );
    assert!(!rep_clip.t9_passed, "T9 MUST fail on capture overs");
    assert!(!rep_clip.c9_passed);

    // 6. RPT4: T3-only failure (tampered predicted_corr_left_db) MUST fail C9!
    let mut bad_t3_ref = reference.clone();
    for v in &mut bad_t3_ref.predicted_corr_left_db {
        *v += 6.0;
    }
    let rep_t3_only = evaluate_acoustic_verification(&sess_prering, &bad_t3_ref, &cfg).expect("t3");
    assert!(
        !rep_t3_only.t3_passed,
        "RPT4: tampered predicted FIR must fail T3"
    );
    assert!(!rep_t3_only.c9_passed, "RPT4: C9 MUST fail when T3 fails");

    // 7. OPT5 / RPT5: empty/degenerate evaluation band MUST fail T2/C8, T3, T6, and C9 (never vacuous PASS)!
    let mut deg_ref = reference.clone();
    deg_ref.eff_lo_hz = 18_000.0;
    deg_ref.eff_hi_hz = 17_000.0; // inverted empty band!
    let rep_deg = evaluate_acoustic_verification(&sess_prering, &deg_ref, &cfg).expect("deg");
    assert!(
        !rep_deg.t2_passed && !rep_deg.c8_passed,
        "RPT5: empty band MUST fail T2/C8"
    );
    assert!(!rep_deg.t3_passed, "RPT5: empty band MUST fail T3");
    assert!(!rep_deg.c9_passed, "RPT5: empty band MUST fail C9");
}

#[test]
fn phase6_tier_a_and_tier_b_full_player_pipeline_agree_and_pass_c8_c9() {
    let sr = 48_000u32;
    let cfg = fast_test_config();
    let room_l = peaking_biquad_ir(sr, 120.0, 6.0, 3.0, 8_192);
    let room_r = peaking_biquad_ir(sr, 120.0, 6.0, 3.0, 8_192);

    let seed_meas = MeasurementSet {
        left: vec![make_seed_measurement(
            "L_main",
            Channel::Left,
            sr,
            room_l.clone(),
        )],
        right: vec![make_seed_measurement(
            "R_main",
            Channel::Right,
            sr,
            room_r.clone(),
        )],
        unassigned: vec![],
    };
    let design = design_stereo_filters(&seed_meas, &cfg).expect("design");
    let f384 = &design.filter_384000;
    let active_hash = stereo_ir_fingerprint(f384.sample_rate_hz, &f384.left, &f384.right);
    let reference =
        AcousticReference::from_design(&design, &cfg, Some(active_hash.clone())).expect("ref");
    let no_cal = DualMicCalibration::default();
    let stop = AtomicBool::new(false);

    // Run Tier A (deterministic filter isolation)
    let mut sim_a = SimulatedRoomTransceiver::new(sr, room_l.clone(), room_r.clone());
    let sess_a = run_verification_session(
        &mut sim_a,
        &f384.left,
        &f384.right,
        f384.sample_rate_hz,
        &no_cal,
        &SessionConfig {
            verify: cfg.verify.clone(),
            mic_angle_deg: 90.0,
            position_label: "main".to_string(),
            position_m: None,
            campaign_pass_offset: 0,
            campaign_total_passes: None,
            playback_gain_db: -3.0,
            active_profile_hash: Some(active_hash.clone()),
            tail_s: 0.45,
            playback_tier: PlaybackTier::TierAFilterIsolation,
            reject_clipped_capture: true,
        },
        &stop,
    )
    .expect("Tier A session");
    let rep_a = evaluate_acoustic_verification(&sess_a, &reference, &cfg).expect("Tier A eval");
    assert!(
        rep_a.c8_passed && rep_a.c9_passed,
        "Tier A failed: {:?}",
        rep_a.checks
    );

    // Run Tier B (authentic full audiophile_player AudioPipeline: headroom + polyphase upsampler + UPOLS + quantizer)
    let mut sim_b = SimulatedRoomTransceiver::new(sr, room_l, room_r);
    let sess_b = run_verification_session(
        &mut sim_b,
        &f384.left,
        &f384.right,
        f384.sample_rate_hz,
        &no_cal,
        &SessionConfig {
            verify: cfg.verify.clone(),
            mic_angle_deg: 90.0,
            position_label: "main".to_string(),
            position_m: None,
            campaign_pass_offset: 0,
            campaign_total_passes: None,
            playback_gain_db: -3.0,
            active_profile_hash: Some(active_hash),
            tail_s: 0.45,
            playback_tier: PlaybackTier::TierBFullPlayerPipeline,
            reject_clipped_capture: true,
        },
        &stop,
    )
    .expect("Tier B session");
    let rep_b = evaluate_acoustic_verification(&sess_b, &reference, &cfg).expect("Tier B eval");
    assert_eq!(rep_b.playback_tier, "tier_b_full_player_pipeline");
    assert!(
        rep_b.c8_passed && rep_b.c9_passed,
        "Tier B full-chain AudioPipeline failed: {:?}",
        rep_b.checks
    );

    // SV §9 Phase 6 acceptance: Tier A vs Tier B realized active curves must agree tightly (< 0.25 dB across 40 Hz - 15 kHz).
    let mut max_tier_diff = 0.0_f64;
    for (i, &f) in rep_a.freqs_hz.iter().enumerate() {
        if (40.0..=15_000.0).contains(&f) {
            max_tier_diff = max_tier_diff
                .max((rep_a.left_active_db[i] - rep_b.left_active_db[i]).abs())
                .max((rep_a.right_active_db[i] - rep_b.right_active_db[i]).abs());
        }
    }
    assert!(
        max_tier_diff < 0.25,
        "Tier A vs Tier B max diff (40 Hz - 15 kHz) = {max_tier_diff:.3} dB (expected < 0.25 dB)"
    );
}

#[test]
fn review2_m1_m3_nan_and_excess_gd_fail_acoustic_gates() {
    let sr = 48_000u32;
    let cfg = fast_test_config();
    let room_l = peaking_biquad_ir(sr, 120.0, 5.0, 3.0, 8_192);
    let room_r = peaking_biquad_ir(sr, 120.0, 5.0, 3.0, 8_192);
    let seed_meas = MeasurementSet {
        left: vec![make_seed_measurement(
            "L_main",
            Channel::Left,
            sr,
            room_l.clone(),
        )],
        right: vec![make_seed_measurement(
            "R_main",
            Channel::Right,
            sr,
            room_r.clone(),
        )],
        unassigned: vec![],
    };
    let design = design_stereo_filters(&seed_meas, &cfg).expect("design");
    let f384 = &design.filter_384000;
    let active_hash = stereo_ir_fingerprint(f384.sample_rate_hz, &f384.left, &f384.right);
    let reference =
        AcousticReference::from_design(&design, &cfg, Some(active_hash.clone())).expect("ref");
    let mut sim = SimulatedRoomTransceiver::new(sr, room_l, room_r);
    let stop = AtomicBool::new(false);
    let sess = run_verification_session(
        &mut sim,
        &f384.left,
        &f384.right,
        f384.sample_rate_hz,
        &DualMicCalibration::default(),
        &SessionConfig {
            verify: cfg.verify.clone(),
            mic_angle_deg: 90.0,
            position_label: "main".to_string(),
            position_m: None,
            campaign_pass_offset: 0,
            campaign_total_passes: None,
            playback_gain_db: -3.0,
            active_profile_hash: Some(active_hash),
            tail_s: 0.45,
            playback_tier: PlaybackTier::TierAFilterIsolation,
            reject_clipped_capture: true,
        },
        &stop,
    )
    .expect("session");

    // M1: Injecting NaN into target_left_db must never PASS (either Err or FAIL T2/C8/T6/C9).
    let mut nan_ref = reference.clone();
    let i1k = nan_ref.grid.nearest_index(1_000.0);
    nan_ref.target_left_db[i1k] = f64::NAN;
    match evaluate_acoustic_verification(&sess, &nan_ref, &cfg) {
        Err(_) => {}
        Ok(rep_nan_tgt) => {
            assert!(
                !rep_nan_tgt.t2_passed && !rep_nan_tgt.c8_passed,
                "M1: NaN target must fail T2/C8"
            );
            assert!(!rep_nan_tgt.t6_passed, "M1: NaN target must fail T6");
            assert!(!rep_nan_tgt.c9_passed, "M1: NaN target must fail C9");
        }
    }

    // M1: Injecting NaN into playback_peak_abs / THD (bypassing smoothing!) must FAIL T8/T9 & C9.
    let mut nan_peak_sess = sess.clone();
    nan_peak_sess.left_active.playback_peak_abs = f64::NAN;
    let rep_nan_t9 = evaluate_acoustic_verification(&nan_peak_sess, &reference, &cfg).expect("t9");
    assert!(
        !rep_nan_t9.t9_passed && !rep_nan_t9.c9_passed,
        "M1: NaN playback peak must fail T9 & C9"
    );

    let mut nan_thd_sess = sess.clone();
    nan_thd_sess.left_active.distortion.broadband_thd_percent = f64::NAN;
    let rep_nan_t8 = evaluate_acoustic_verification(&nan_thd_sess, &reference, &cfg).expect("t8");
    assert!(
        !rep_nan_t8.t8_passed && !rep_nan_t8.c9_passed,
        "M1: NaN THD must fail T8 & C9"
    );

    // M3: Inject purely causal excess phase (2nd-order all-pass biquad cascade at 1 kHz) into
    // `left_active` IR so magnitude & pre-ringing stay clean while excess group delay exceeds
    // `t4_max_excess_gd_ms` -> must FAIL T4/C5 and C9!
    let mut egd_sess = sess.clone();
    let fs_cap = egd_sess.capture_rate_hz as f64;
    let w0 = 2.0 * std::f64::consts::PI * 1000.0 / fs_cap;
    let alpha = w0.sin() / (2.0 * 0.8);
    let a0 = 1.0 + alpha;
    let b0 = (1.0 - alpha) / a0;
    let b1 = (-2.0 * w0.cos()) / a0;
    let b2 = (1.0 + alpha) / a0;
    let a1 = (-2.0 * w0.cos()) / a0;
    let a2 = (1.0 - alpha) / a0;
    for _ in 0..8 {
        let mut x1 = 0.0;
        let mut x2 = 0.0;
        let mut y1 = 0.0;
        let mut y2 = 0.0;
        for sample in egd_sess
            .left_active
            .measurement
            .ir
            .as_mut()
            .expect("ir")
            .iter_mut()
        {
            let x0 = *sample;
            let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
            x2 = x1;
            x1 = x0;
            y2 = y1;
            y1 = y0;
            *sample = y0;
        }
    }
    let mut tight_gd_cfg = cfg.clone();
    tight_gd_cfg.verify.t4_max_excess_gd_ms = 0.10;
    let rep_gd =
        evaluate_acoustic_verification(&egd_sess, &reference, &tight_gd_cfg).expect("gd eval");
    assert!(
        rep_gd.t4_pre_ringing_db <= tight_gd_cfg.verify.t4_max_prering_db,
        "M3 setup: causal all-pass must keep pre-ringing passing (got {:.2} dB)",
        rep_gd.t4_pre_ringing_db
    );
    assert!(
        rep_gd.t4_excess_gd_median_ms > tight_gd_cfg.verify.t4_max_excess_gd_ms,
        "M3 setup: causal all-pass must raise excess GD above 0.10 ms (got {:.3} ms)",
        rep_gd.t4_excess_gd_median_ms
    );
    assert!(
        !rep_gd.t4_passed && !rep_gd.c9_passed,
        "M3: T4/C5 must fail when excess GD ({:.3} ms) exceeds t4_max_excess_gd_ms",
        rep_gd.t4_excess_gd_median_ms
    );
}

#[test]
fn non_8fs_or_mismatched_negotiated_dac_rate_is_rejected() {
    use roomfir_core::design::optimize::{OptimizeConfig, run_recursive_optimization};
    use roomfir_core::measure::session::{
        ensure_render_rate_is_8fs, ensure_render_rate_matches_fir,
    };

    assert!(ensure_render_rate_matches_fir(384_000, 384_000).is_ok());
    assert!(ensure_render_rate_matches_fir(192_000, 384_000).is_err());
    assert!(ensure_render_rate_matches_fir(352_800, 384_000).is_err());
    assert!(ensure_render_rate_is_8fs(352_800).is_ok());
    assert!(ensure_render_rate_is_8fs(384_000).is_ok());
    assert!(ensure_render_rate_is_8fs(192_000).is_err());
    assert!(ensure_render_rate_is_8fs(48_000).is_err());

    let sr = 48_000u32;
    let ir_l = peaking_biquad_ir(sr, 63.0, 6.0, 5.0, 4096);
    let ir_r = peaking_biquad_ir(sr, 63.0, 6.0, 5.0, 4096);
    let set = MeasurementSet {
        left: vec![make_seed_measurement("L", Channel::Left, sr, ir_l.clone())],
        right: vec![make_seed_measurement("R", Channel::Right, sr, ir_r.clone())],
        unassigned: Vec::new(),
    };
    let stop = AtomicBool::new(false);
    let cfg = RoomfirConfig::default();
    let sess_cfg = SessionConfig {
        verify: cfg.verify.clone(),
        ..SessionConfig::default()
    };

    // 1. Simulated DAC locked to 192 kHz must be rejected by run_verification_session against 384 kHz FIR.
    let mut sim_192 = SimulatedRoomTransceiver::new(sr, ir_l.clone(), ir_r.clone())
        .with_negotiated_render_rate(192_000);
    let fir = vec![0.0_f64; 1024];
    let err = run_verification_session(
        &mut sim_192,
        &fir,
        &fir,
        384_000,
        &DualMicCalibration::default(),
        &sess_cfg,
        &stop,
    )
    .expect_err("192 kHz negotiated DAC must fail against 384 kHz FIR");
    assert!(
        err.contains("192000") && err.contains("384000"),
        "unexpected error: {err}"
    );

    // 2. Simulated DAC locked to 352.8 kHz must also fail against a 384 kHz FIR.
    let mut sim_352 = SimulatedRoomTransceiver::new(sr, ir_l.clone(), ir_r.clone())
        .with_negotiated_render_rate(352_800);
    let err352 = run_verification_session(
        &mut sim_352,
        &fir,
        &fir,
        384_000,
        &DualMicCalibration::default(),
        &sess_cfg,
        &stop,
    )
    .expect_err("352.8 kHz negotiated DAC must fail against 384 kHz FIR");
    assert!(
        err352.contains("352800") && err352.contains("384000"),
        "unexpected error: {err352}"
    );

    // 3. run_recursive_optimization must refuse a non-8fS DAC rate BEFORE iteration 0.
    let mut sim_opt_192 =
        SimulatedRoomTransceiver::new(sr, ir_l, ir_r).with_negotiated_render_rate(192_000);
    let err_opt = run_recursive_optimization(
        &set,
        &mut sim_opt_192,
        192_000,
        &DualMicCalibration::default(),
        &cfg,
        &OptimizeConfig::default(),
        &sess_cfg,
        &stop,
    )
    .expect_err("optimize must reject non-8fS 192 kHz render rate before iteration 0");
    assert!(
        err_opt.contains("192000") && err_opt.contains("8fS"),
        "unexpected optimize error: {err_opt}"
    );
}
