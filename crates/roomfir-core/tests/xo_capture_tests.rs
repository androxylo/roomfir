// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Hardware-free Step X9 live-capture tests using `SimulatedRoomTransceiver`:
//! - D11 hardcoded 800 Hz tweeter floor (clamped, no override)
//! - `confirm_playback` safety guard & clip rejection
//! - Full raw mic recording WAV + `capture.yaml` + `meta.yaml` + `digest.yaml` archival (D5)
//! - Acoustic timing reference chirp phase consistency across independent captures with
//!   varying USB loop latency (`predicted_sum` vs `captured_sum` error < 0.3 dB)
//! - Naked & probe capture flows

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use roomfir_core::measure::session::SimulatedRoomTransceiver;
use roomfir_core::xover::XO_PROJECT_SCHEMA;
use roomfir_core::xover::capture::{XoCaptureRequest, capture_xo_measurement};
use roomfir_core::xover::crossover::evaluate_crossover;
use roomfir_core::xover::null_test::evaluate_null_test;
use roomfir_core::xover::provenance::now_utc_iso8601;
use roomfir_core::xover::schema::{
    AuthorKind, BandPlanSpec, CrossoverPoint, DriverMounting, DriverSpec, MeasurementDefaults,
    MeasurementKind, MicPosition, Polarity, ProbeSpec, ProjectGoals, Side, SpeakerSpec, TargetGoal,
    TargetGoalKind, TimingBasis, VerdictPriority, XoCaptureMeta, XoProject,
};
use roomfir_core::xover::store::XoProjectStore;
use roomfir_core::xover::units::UnitField;
use support::xo_synth::{GoldenScenarios, synthesize_ir};

fn make_temp_project(tag: &str) -> (PathBuf, XoProjectStore) {
    let mut root = PathBuf::from(std::env::temp_dir());
    root.push(format!("roomfir_xo_x9_{tag}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let mut drivers = BTreeMap::new();
    for w in ["woofer", "tweeter"] {
        drivers.insert(
            w.to_string(),
            DriverSpec {
                model: format!("Synth {w}"),
                library: None,
                nominal_impedance_ohm: Some(8.0),
                datasheet: None,
                baffle_position_mm: None,
                acoustic_depth_mm: None,
                units: BTreeMap::new(),
            },
        );
    }
    let mut positions = BTreeMap::new();
    positions.insert(
        "P1".to_string(),
        MicPosition {
            description: Some("1m on-axis".to_string()),
            distance_m: Some(1.0),
            axis: Some("tweeter".to_string()),
            h_deg: Some(0.0),
            v_deg: Some(0.0),
            nearfield: false,
        },
    );
    let proj = XoProject {
        schema: XO_PROJECT_SCHEMA.to_string(),
        name: "X9 Capture Test".to_string(),
        created: now_utc_iso8601(),
        description: None,
        sides: vec![Side::Left, Side::Right],
        active_state: BTreeMap::new(),
        champion_state: BTreeMap::new(),
        speaker: SpeakerSpec {
            ways: vec!["woofer".to_string(), "tweeter".to_string()],
            cabinet: None,
        },
        drivers,
        crossovers: vec![CrossoverPoint {
            id: "X1".to_string(),
            between: ["woofer".to_string(), "tweeter".to_string()],
            target_hz: 2200.0,
            tolerance_oct: 0.2,
            alignment_intent: Some("LR4".to_string()),
            min_null_depth_db: 20.0,
        }],
        goals: ProjectGoals {
            target: TargetGoal {
                kind: TargetGoalKind::Flat,
                tilt_db_per_oct: None,
                curve_file: None,
                ref_band_hz: [300.0, 3000.0],
            },
            tolerance_db: 1.5,
            priorities: vec![
                VerdictPriority::NullDepth,
                VerdictPriority::OnAxisFlatness,
                VerdictPriority::Distortion,
                VerdictPriority::PhaseTracking,
            ],
            distortion_limits: None,
            pair_match: None,
        },
        band_plan: BandPlanSpec::Auto,
        measurement: MeasurementDefaults {
            reference_drive_vrms: 2.83,
            timing_default: TimingBasis::None,
            mic: None,
            default_position: Some("P1".to_string()),
            positions,
            repeatability: BTreeMap::new(),
        },
    };
    let store = XoProjectStore::init(&root, "x9-test", proj, None, None, AuthorKind::Cli)
        .unwrap()
        .value;
    (root, store)
}

fn base_req(kind: MeasurementKind, ways: &[&str], state: Option<&str>) -> XoCaptureRequest {
    XoCaptureRequest {
        side: Side::Left,
        state: state.map(str::to_string),
        session: None,
        kind,
        active_ways: ways.iter().map(|s| (*s).to_string()).collect(),
        inactive_handling: Default::default(),
        polarity_override: BTreeMap::new(),
        crossover: None,
        position: "P1".to_string(),
        angle: None,
        mounting: None,
        probe: None,
        fir: None,
        repeat_of: None,
        conditions: None,
        start_hz: 20.0,
        end_hz: 20_000.0,
        duration_s: 1.0,
        level_dbfs: -12.0,
        max_level_dbfs: -6.0,
        playback_gain_db: -3.0,
        acoustic_timing_ref: false,
        excitation_channel: None,
        confirm_playback: true,
        mic_angle_deg: Some(0.0),
    }
}

#[test]
fn x9_enforces_d11_800hz_tweeter_floor_confirm_playback_clip_guard_and_d5_archival() {
    let (root, store) = make_temp_project("safety");
    let sr = 48_000u32;
    let mut delta = vec![0.0_f64; 1024];
    delta[64] = 0.25;
    let stop = AtomicBool::new(false);

    // 1. confirm_playback=false MUST fail without playing audio
    let mut req_no_confirm = base_req(MeasurementKind::DriverSolo, &["tweeter"], Some("S0001"));
    req_no_confirm.confirm_playback = false;
    let mut sim = SimulatedRoomTransceiver::new(sr, delta.clone(), delta.clone());
    let err = capture_xo_measurement(&store, &req_no_confirm, &mut sim, sr, None, &stop, AuthorKind::Mcp)
        .unwrap_err();
    assert!(err.contains("confirm_playback"), "unexpected error: {err}");

    // 2. Tweeter-only capture requesting start_hz=20 Hz MUST clamp to hardcoded 800 Hz (D11)
    let mut req_tw = base_req(MeasurementKind::DriverNaked, &["tweeter"], None);
    req_tw.start_hz = 20.0;
    req_tw.mounting = Some(DriverMounting::InCabinet);
    let res_tw = capture_xo_measurement(&store, &req_tw, &mut sim, sr, None, &stop, AuthorKind::Mcp)
        .expect("tweeter naked capture should succeed with 800 Hz floor");
    assert_eq!(res_tw.value.capture.sweep_start_hz, 800.0);
    assert!(res_tw.value.capture.tweeter_floor_clamped);
    assert!(res_tw.warnings.iter().any(|w| w.contains("800")));

    // 3. D5 full raw recording WAV + capture.yaml + meta.yaml + digest.yaml exist on disk
    let meas_dir = store.root().join("measurements").join(&res_tw.value.measurement.id);
    assert!(meas_dir.join("meta.yaml").is_file());
    assert!(meas_dir.join("capture.yaml").is_file());
    assert!(meas_dir.join("digest.yaml").is_file());
    let cap_text = fs::read_to_string(meas_dir.join("capture.yaml")).unwrap();
    let cap_parsed: XoCaptureMeta = serde_yaml::from_str(&cap_text).unwrap();
    let rec_rel = cap_parsed.full_recording_file.expect("full_recording_file must be archived (D5)");
    assert!(store.root().join(&rec_rel).is_file());

    // 4. Probe capture flow succeeds with ProbeSpec
    let mut req_probe = base_req(MeasurementKind::NakedProbe, &["woofer"], None);
    req_probe.mounting = Some(DriverMounting::InCabinet);
    req_probe.probe = Some(ProbeSpec {
        r: UnitField::text("10R"),
        measured: Some(UnitField::text("9.96R")),
    });
    let res_probe = capture_xo_measurement(&store, &req_probe, &mut sim, sr, None, &stop, AuthorKind::Mcp)
        .expect("naked_probe capture should succeed");
    assert_eq!(res_probe.value.measurement.kind, MeasurementKind::NakedProbe);

    // 5. Clipped capture MUST be rejected cleanly
    let mut sim_clip = SimulatedRoomTransceiver::new(sr, delta.clone(), delta);
    sim_clip.capture_gain = 100.0;
    let req_sum = base_req(MeasurementKind::Summed, &["woofer", "tweeter"], Some("S0001"));
    let clip_err = capture_xo_measurement(&store, &req_sum, &mut sim_clip, sr, None, &stop, AuthorKind::Mcp)
        .unwrap_err();
    assert!(clip_err.contains("clipped"), "expected clip rejection, got: {clip_err}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn x9_acoustic_timing_ref_keeps_separate_captures_phase_locked_under_latency_jitter() {
    let (root, store) = make_temp_project("phase_lock");
    let sr = 48_000u32;
    let stop = AtomicBool::new(false);

    // Synthesize exact LR4 2.2 kHz woofer solo, tweeter solo, sum, and reverse-null IRs
    // (NOT peak-aligned — true physical arrival time relative to t=0!)
    let spk = GoldenScenarios::lr4_aligned();
    let mut ir_w = synthesize_ir(sr, 8_192, 512, false, |f| spk.eval_solo("woofer", f));
    let mut ir_t = synthesize_ir(sr, 8_192, 512, false, |f| spk.eval_solo("tweeter", f));
    let peak = ir_w
        .iter()
        .chain(ir_t.iter())
        .fold(0.0_f64, |acc, &v| acc.max(v.abs()))
        .max(1e-9);
    let scale = 0.2 / peak;
    for v in &mut ir_w {
        *v *= scale;
    }
    for v in &mut ir_t {
        *v *= scale;
    }
    let ir_sum: Vec<f64> = ir_w.iter().zip(ir_t.iter()).map(|(a, b)| a + b).collect();
    let ir_null: Vec<f64> = ir_w.iter().zip(ir_t.iter()).map(|(a, b)| a - b).collect();

    // Opposite-channel reference speaker IR (fixed position -> fixed delay = 200 samples)
    let mut ir_ref_speaker = vec![0.0_f64; 1024];
    ir_ref_speaker[200] = 0.8;

    // Run 4 independent captures with DIFFERENT random USB loop latencies (350, 913, 621, 1147 samples)!
    let cap_pass = |ir_left: Vec<f64>, latency: usize, mut req: XoCaptureRequest| -> String {
        req.acoustic_timing_ref = true;
        req.duration_s = 1.0;
        let mut sim = SimulatedRoomTransceiver::new(sr, ir_left, ir_ref_speaker.clone());
        sim.loop_latency_samples = latency;
        let res = capture_xo_measurement(&store, &req, &mut sim, sr, None, &stop, AuthorKind::Mcp)
            .expect("simulated acoustic-ref capture should succeed");
        assert_eq!(res.value.measurement.timing.reference, TimingBasis::Acoustic);
        assert_eq!(res.value.capture.acoustic_ref_channel.as_deref(), Some("right"));
        res.value.measurement.id
    };

    let _m_w = cap_pass(ir_w, 350, base_req(MeasurementKind::DriverSolo, &["woofer"], Some("S0001")));
    let mut tw_req = base_req(MeasurementKind::DriverSolo, &["tweeter"], Some("S0001"));
    tw_req.start_hz = 800.0;
    let _m_t = cap_pass(ir_t, 913, tw_req);
    let _m_s = cap_pass(ir_sum, 621, base_req(MeasurementKind::Summed, &["woofer", "tweeter"], Some("S0001")));
    let mut null_req = base_req(MeasurementKind::NullReverse, &["woofer", "tweeter"], Some("S0001"));
    null_req.crossover = Some("X1".to_string());
    null_req.polarity_override.insert("tweeter".to_string(), Polarity::Inverted);
    let m_n = cap_pass(ir_null, 1147, null_req);

    // Evaluate crossover directly using the Acoustic timing reference (no delay fit needed!)
    let xo_eval = evaluate_crossover(&store, Side::Left, "S0001", "X1", "P1", AuthorKind::Mcp)
        .expect("evaluate_crossover should succeed on acoustic-ref captures");
    assert_eq!(xo_eval.summary.timing_basis, TimingBasis::Acoustic);
    let sum_err = xo_eval
        .summary
        .summation_error_rms_db
        .expect("summation_error_rms_db must be computed");
    assert!(
        sum_err < 0.3,
        "X9 acceptance failed: predicted sum vs captured sum error = {sum_err:.3} dB (must be < 0.3 dB)"
    );

    let null_eval = evaluate_null_test(&store, &m_n, None, AuthorKind::Mcp)
        .expect("evaluate_null_test should succeed");
    assert!(
        null_eval.null_depth_db < -20.0,
        "expected deep LR4 null (< -20 dB), got {:.2} dB",
        null_eval.null_depth_db
    );

    let _ = fs::remove_dir_all(&root);
}
