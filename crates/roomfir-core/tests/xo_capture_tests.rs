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

use realfft::RealFftPlanner;
use roomfir_core::measure::session::{
    AcousticTransceiver, CapturedAudio, SimulatedRoomTransceiver,
};
use roomfir_core::xover::XO_PROJECT_SCHEMA;
use roomfir_core::xover::capture::{
    XoCaptureRequest, build_capture_wiring_prompt, capture_xo_measurement,
    capture_xo_measurement_live, compute_xo_detail_band_for_ways, validate_capture_request,
};
use roomfir_core::xover::crossover::evaluate_crossover;
use roomfir_core::xover::null_test::evaluate_null_test;
use roomfir_core::xover::provenance::now_utc_iso8601;
use roomfir_core::xover::schema::{
    AuthorKind, BandPlanSpec, ChangeOp, CrossoverPoint, DriverDatasheet, DriverMounting,
    DriverSpec, MeasurementDefaults, MeasurementKind, MicPosition, NetworkItem, Polarity,
    ProbeSpec, ProjectGoals, Side, SpeakerSpec, TargetGoal, TargetGoalKind, TimingBasis,
    VerdictPriority, WayRole, XoCaptureMeta, XoProject, XoState,
};
use roomfir_core::xover::store::XoProjectStore;
use roomfir_core::xover::units::UnitField;
use support::xo_synth::{GoldenScenarios, synthesize_ir};

fn make_temp_project(tag: &str) -> (PathBuf, XoProjectStore) {
    let mut root = std::env::temp_dir();
    root.push(format!("roomfir_xo_x9_{tag}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let mut drivers = BTreeMap::new();
    for w in ["woofer", "tweeter"] {
        drivers.insert(
            w.to_string(),
            DriverSpec {
                model: format!("Synth {w}"),
                role: None,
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
        xo_detail_sweep: false,
        xo_detail_duration_s: 4.0,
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
    let err = capture_xo_measurement(
        &store,
        &req_no_confirm,
        &mut sim,
        sr,
        None,
        &stop,
        AuthorKind::Mcp,
    )
    .unwrap_err();
    assert!(err.contains("confirm_playback"), "unexpected error: {err}");

    // 2. Tweeter-only capture requesting start_hz=20 Hz MUST clamp to hardcoded 800 Hz (D11)
    let mut req_tw = base_req(MeasurementKind::DriverNaked, &["tweeter"], None);
    req_tw.start_hz = 20.0;
    req_tw.mounting = Some(DriverMounting::InCabinet);
    let res_tw =
        capture_xo_measurement(&store, &req_tw, &mut sim, sr, None, &stop, AuthorKind::Mcp)
            .expect("tweeter naked capture should succeed with 800 Hz floor");
    assert_eq!(res_tw.value.capture.sweep_start_hz, 800.0);
    assert!(res_tw.value.capture.tweeter_floor_clamped);
    assert!(res_tw.warnings.iter().any(|w| w.contains("800")));

    // 3. D5 full raw recording WAV + capture.yaml + meta.yaml + digest.yaml exist on disk
    let meas_dir = store
        .root()
        .join("measurements")
        .join(&res_tw.value.measurement.id);
    assert!(meas_dir.join("meta.yaml").is_file());
    assert!(meas_dir.join("capture.yaml").is_file());
    assert!(meas_dir.join("digest.yaml").is_file());
    let cap_text = fs::read_to_string(meas_dir.join("capture.yaml")).unwrap();
    let cap_parsed: XoCaptureMeta = serde_yaml::from_str(&cap_text).unwrap();
    let rec_rel = cap_parsed
        .full_recording_file
        .expect("full_recording_file must be archived (D5)");
    assert!(store.root().join(&rec_rel).is_file());

    // 4. Probe capture flow succeeds with ProbeSpec
    let mut req_probe = base_req(MeasurementKind::NakedProbe, &["woofer"], None);
    req_probe.mounting = Some(DriverMounting::InCabinet);
    req_probe.probe = Some(ProbeSpec {
        r: UnitField::text("10R"),
        measured: Some(UnitField::text("9.96R")),
    });
    let res_probe = capture_xo_measurement(
        &store,
        &req_probe,
        &mut sim,
        sr,
        None,
        &stop,
        AuthorKind::Mcp,
    )
    .expect("naked_probe capture should succeed");
    assert_eq!(
        res_probe.value.measurement.kind,
        MeasurementKind::NakedProbe
    );

    // Helper: create a child state with a real 2nd-order tweeter high-pass (~2.2 kHz)
    let protected_state_id = add_tweeter_hp_state(&store, "S0001", false);

    // 5. Clipped capture MUST be rejected cleanly (using protected state with real tweeter HP)
    let mut sim_clip = SimulatedRoomTransceiver::new(sr, delta.clone(), delta);
    sim_clip.capture_gain = 100.0;
    let req_sum = base_req(
        MeasurementKind::Summed,
        &["woofer", "tweeter"],
        Some(&protected_state_id),
    );
    let clip_err = capture_xo_measurement(
        &store,
        &req_sum,
        &mut sim_clip,
        sr,
        None,
        &stop,
        AuthorKind::Mcp,
    )
    .unwrap_err();
    assert!(
        clip_err.contains("clipped"),
        "expected clip rejection, got: {clip_err}"
    );

    let _ = fs::remove_dir_all(&root);
}

fn add_tweeter_hp_state(store: &XoProjectStore, parent: &str, bypassed_short: bool) -> String {
    let mut blk_json = serde_json::json!({
        "block": "highpass",
        "id": "HP",
        "order": 2,
        "parts": {
            "C1": { "C": "6.8uF", "measured": "6.80uF" },
            "L1": { "L": "0.68mH", "measured": "0.68mH", "dcr": "0.3R" }
        }
    });
    if bypassed_short {
        blk_json["bypassed"] = serde_json::json!("short");
    }
    let block: NetworkItem = serde_json::from_value(blk_json).expect("valid HP block");
    let res = store
        .create_state_from_ops(
            parent,
            vec![ChangeOp::AddBlock {
                way: "tweeter".to_string(),
                after: "start".to_string(),
                block,
            }],
            "add tweeter HP".to_string(),
            None,
            None,
            Vec::new(),
            None,
            true,
            AuthorKind::Cli,
        )
        .expect("create_state_from_ops should succeed");
    res.value.id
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
        assert_eq!(
            res.value.measurement.timing.reference,
            TimingBasis::Acoustic
        );
        assert_eq!(
            res.value.capture.acoustic_ref_channel.as_deref(),
            Some("right")
        );
        res.value.measurement.id
    };

    let st_id = add_tweeter_hp_state(&store, "S0001", false);

    let _m_w = cap_pass(
        ir_w,
        350,
        base_req(MeasurementKind::DriverSolo, &["woofer"], Some(&st_id)),
    );
    let mut tw_req = base_req(MeasurementKind::DriverSolo, &["tweeter"], Some(&st_id));
    tw_req.start_hz = 800.0;
    let _m_t = cap_pass(ir_t, 913, tw_req);
    let _m_s = cap_pass(
        ir_sum,
        621,
        base_req(
            MeasurementKind::Summed,
            &["woofer", "tweeter"],
            Some(&st_id),
        ),
    );
    let mut null_req = base_req(
        MeasurementKind::NullReverse,
        &["woofer", "tweeter"],
        Some(&st_id),
    );
    null_req.crossover = Some("X1".to_string());
    null_req
        .polarity_override
        .insert("tweeter".to_string(), Polarity::Inverted);
    let m_n = cap_pass(ir_null, 1147, null_req);

    // Evaluate crossover directly using the Acoustic timing reference (no delay fit needed!)
    let xo_eval = evaluate_crossover(&store, Side::Left, &st_id, "X1", "P1", AuthorKind::Mcp)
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

/// Spy transceiver that wraps `SimulatedRoomTransceiver` and records the exact emitted
/// left/right buffers so tests can verify emitted LF energy directly (R1 / T-6).
struct SpyTransceiver {
    inner: SimulatedRoomTransceiver,
    emitted_left: Vec<f64>,
    emitted_right: Vec<f64>,
    play_count: usize,
}

impl SpyTransceiver {
    fn new(sr: u32) -> Self {
        let mut delta = vec![0.0_f64; 1024];
        delta[64] = 0.25;
        Self {
            inner: SimulatedRoomTransceiver::new(sr, delta.clone(), delta),
            emitted_left: Vec::new(),
            emitted_right: Vec::new(),
            play_count: 0,
        }
    }
}

impl AcousticTransceiver for SpyTransceiver {
    fn capture_rate_hz(&self) -> u32 {
        self.inner.capture_rate_hz()
    }
    fn lead_offset_s(&self) -> f64 {
        self.inner.lead_offset_s()
    }
    fn device_names(&self) -> (String, String) {
        self.inner.device_names()
    }
    fn play_and_capture(
        &mut self,
        left: &[f64],
        right: &[f64],
        sample_rate_hz: u32,
        record_duration_s: f64,
        stop_flag: &AtomicBool,
    ) -> Result<audiophile_player_capture::CapturedAudio, String> {
        self.play_count += 1;
        self.emitted_left = left.to_vec();
        self.emitted_right = right.to_vec();
        self.inner
            .play_and_capture(left, right, sample_rate_hz, record_duration_s, stop_flag)
    }
}

fn lf_vs_passband_db(samples: &[f64], sr: u32) -> f64 {
    let n = samples.len().next_power_of_two().max(1024);
    let mut buf = vec![0.0_f64; n];
    buf[..samples.len()].copy_from_slice(samples);
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(n);
    let mut spec = r2c.make_output_vec();
    r2c.process(&mut buf, &mut spec).unwrap();
    let df = f64::from(sr) / (n as f64);
    let mut pb_p = 0.0;
    let mut pb_n = 0usize;
    let mut lf_p = 0.0;
    let mut lf_n = 0usize;
    for (k, c) in spec.iter().enumerate().skip(1) {
        let f = (k as f64) * df;
        let p = c.norm_sqr();
        if (1500.0..=10_000.0).contains(&f) {
            pb_p += p;
            pb_n += 1;
        } else if (40.0..=650.0).contains(&f) {
            lf_p += p;
            lf_n += 1;
        }
    }
    let pb_db = 10.0 * (pb_p / pb_n.max(1) as f64).max(1e-30).log10();
    let lf_db = 10.0 * (lf_p / lf_n.max(1) as f64).max(1e-30).log10();
    lf_db - pb_db
}

#[test]
fn r1_tweeter_safety_guards_block_all_bypass_vectors() {
    let (root, store) = make_temp_project("r1_guards");
    let sr = 48_000u32;
    let stop = AtomicBool::new(false);
    let mut spy = SpyTransceiver::new(sr);

    // E-1: multi-way driver_naked and naked_probe MUST be rejected without emitting audio
    let req_multi_naked = base_req(MeasurementKind::DriverNaked, &["woofer", "tweeter"], None);
    let err = capture_xo_measurement(
        &store,
        &req_multi_naked,
        &mut spy,
        sr,
        None,
        &stop,
        AuthorKind::Mcp,
    )
    .unwrap_err();
    assert!(
        err.contains("requires exactly 1 active way"),
        "E-1 failed: {err}"
    );
    assert_eq!(
        spy.play_count, 0,
        "no audio may be emitted on rejected multi-way naked"
    );

    let mut req_multi_probe = base_req(MeasurementKind::NakedProbe, &["woofer", "tweeter"], None);
    req_multi_probe.probe = Some(ProbeSpec {
        r: UnitField::text("10R"),
        measured: None,
    });
    let err = capture_xo_measurement(
        &store,
        &req_multi_probe,
        &mut spy,
        sr,
        None,
        &stop,
        AuthorKind::Mcp,
    )
    .unwrap_err();
    assert!(
        err.contains("requires exactly 1 active way"),
        "E-1 probe failed: {err}"
    );
    assert_eq!(spy.play_count, 0);

    // E-2: Summed & NullReverse on empty-network S0001 MUST be refused for start_hz < 800
    let req_sum_empty = base_req(
        MeasurementKind::Summed,
        &["woofer", "tweeter"],
        Some("S0001"),
    );
    let err = capture_xo_measurement(
        &store,
        &req_sum_empty,
        &mut spy,
        sr,
        None,
        &stop,
        AuthorKind::Mcp,
    )
    .unwrap_err();
    assert!(
        err.contains("D11 SAFETY REFUSAL") && err.contains("empty network"),
        "E-2 empty failed: {err}"
    );
    assert_eq!(spy.play_count, 0);

    // E-2: Shorted/bypassed tweeter HP MUST also be refused for start_hz < 800
    let st_shorted = add_tweeter_hp_state(&store, "S0001", true);
    let req_sum_shorted = base_req(
        MeasurementKind::Summed,
        &["woofer", "tweeter"],
        Some(&st_shorted),
    );
    let err = capture_xo_measurement(
        &store,
        &req_sum_shorted,
        &mut spy,
        sr,
        None,
        &stop,
        AuthorKind::Mcp,
    )
    .unwrap_err();
    assert!(
        err.contains("D11 SAFETY REFUSAL") && err.contains("insufficient high-pass"),
        "E-2 shorted failed: {err}"
    );
    assert_eq!(spy.play_count, 0);

    // E-2: Unprotected state IS allowed if caller explicitly sweeps >= 800 Hz (with safety warning)
    let mut req_sum_800 = base_req(
        MeasurementKind::Summed,
        &["woofer", "tweeter"],
        Some("S0001"),
    );
    req_sum_800.start_hz = 800.0;
    let res_800 = capture_xo_measurement(
        &store,
        &req_sum_800,
        &mut spy,
        sr,
        None,
        &stop,
        AuthorKind::Mcp,
    )
    .expect("start_hz >= 800 on unprotected state should be allowed with warning");
    assert!(res_800.warnings.iter().any(|w| w.contains("D11 WARNING")));
    assert!(lf_vs_passband_db(&spy.emitted_left, sr) < -50.0);

    // B-2: Distortion & OffAxis on tweeter-only MUST clamp to 800 Hz (and emitted buffer has no LF)
    let st_hp = add_tweeter_hp_state(&store, "S0001", false);
    for kind in [
        MeasurementKind::Distortion,
        MeasurementKind::OffAxis,
        MeasurementKind::Nearfield,
    ] {
        let mut req = base_req(kind, &["tweeter"], Some(&st_hp));
        req.start_hz = 20.0;
        let res = capture_xo_measurement(&store, &req, &mut spy, sr, None, &stop, AuthorKind::Mcp)
            .unwrap_or_else(|e| panic!("B-2 kind {kind:?} should succeed with 800 Hz clamp: {e}"));
        assert_eq!(
            res.value.capture.sweep_start_hz, 800.0,
            "B-2 kind {kind:?} not clamped"
        );
        assert!(res.value.capture.tweeter_floor_clamped);
        let lf_db = lf_vs_passband_db(&spy.emitted_left, sr);
        assert!(
            lf_db < -50.0,
            "B-2 kind {kind:?} emitted LF energy {lf_db:.1} dB!"
        );
    }

    // E-7 / F-4: Raising max_level_dbfs above -6.0 dBFS MUST be rejected
    let mut req_loud = base_req(MeasurementKind::DriverNaked, &["woofer"], None);
    req_loud.level_dbfs = 0.0;
    req_loud.max_level_dbfs = 0.0;
    let prev_plays = spy.play_count;
    let err = capture_xo_measurement(
        &store,
        &req_loud,
        &mut spy,
        sr,
        None,
        &stop,
        AuthorKind::Mcp,
    )
    .unwrap_err();
    assert!(
        err.contains("hardcoded safety ceiling"),
        "E-7 failed: {err}"
    );
    assert_eq!(spy.play_count, prev_plays);

    // E-36: end_hz <= 800 Hz on tweeter MUST give a clear D11 error
    let mut req_bad_end = base_req(MeasurementKind::DriverNaked, &["tweeter"], None);
    req_bad_end.end_hz = 500.0;
    let err = capture_xo_measurement(
        &store,
        &req_bad_end,
        &mut spy,
        sr,
        None,
        &stop,
        AuthorKind::Mcp,
    )
    .unwrap_err();
    assert!(
        err.contains("D11 HARD FLOOR") && err.contains("800"),
        "E-36 failed: {err}"
    );

    // F-9: capture_xo_measurement_live MUST validate BEFORE opening WASAPI or checking confirm_playback
    let mut req_bad_pos = base_req(MeasurementKind::DriverNaked, &["woofer"], None);
    req_bad_pos.position = "NO_SUCH_POS".to_string();
    req_bad_pos.confirm_playback = false;
    let err = capture_xo_measurement_live(&store, &req_bad_pos, None, None, None, AuthorKind::Mcp)
        .unwrap_err();
    assert!(
        err.contains("unknown measurement position"),
        "F-9 live validation failed: {err}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn r1_nonstandard_way_names_and_roles_enforce_d11_protection() {
    let mut root = std::env::temp_dir();
    root.push(format!("roomfir_xo_r1_names_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    // Non-standard reversed order: ways = ["dome", "woofer"] + explicit role test
    let mut drivers = BTreeMap::new();
    drivers.insert(
        "dome".to_string(),
        DriverSpec {
            model: "1in Silk Dome".to_string(),
            role: None, // detected by keyword even though listed first!
            library: None,
            nominal_impedance_ohm: Some(8.0),
            datasheet: None,
            baffle_position_mm: None,
            acoustic_depth_mm: None,
            units: BTreeMap::new(),
        },
    );
    drivers.insert(
        "woofer".to_string(),
        DriverSpec {
            model: "6.5in Cone".to_string(),
            role: Some(WayRole::Woofer),
            library: None,
            nominal_impedance_ohm: Some(8.0),
            datasheet: None,
            baffle_position_mm: None,
            acoustic_depth_mm: None,
            units: BTreeMap::new(),
        },
    );
    let mut positions = BTreeMap::new();
    positions.insert(
        "P1".to_string(),
        MicPosition {
            description: Some("1m".to_string()),
            distance_m: Some(1.0),
            axis: None,
            h_deg: Some(0.0),
            v_deg: Some(0.0),
            nearfield: false,
        },
    );
    let proj = XoProject {
        schema: XO_PROJECT_SCHEMA.to_string(),
        name: "Reversed Ways".to_string(),
        created: now_utc_iso8601(),
        description: None,
        sides: vec![Side::Left],
        active_state: BTreeMap::new(),
        champion_state: BTreeMap::new(),
        speaker: SpeakerSpec {
            ways: vec!["dome".to_string(), "woofer".to_string()],
            cabinet: None,
        },
        drivers,
        crossovers: vec![CrossoverPoint {
            id: "X1".to_string(),
            between: ["woofer".to_string(), "dome".to_string()],
            target_hz: 2200.0,
            tolerance_oct: 0.2,
            alignment_intent: None,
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
            priorities: vec![VerdictPriority::NullDepth],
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

    // Dome listed first MUST still be clamped to 800 Hz (E-3)
    let req_dome = base_req(MeasurementKind::DriverNaked, &["dome"], None);
    let check_dome = validate_capture_request(&proj, None, &req_dome).unwrap();
    assert!(check_dome.tweeter_floor_required);
    assert!(check_dome.tweeter_floor_clamped);
    assert_eq!(check_dome.effective_start_hz, 800.0);

    // Woofer listed last MUST NOT be falsely clamped (B-2)
    let req_woof = base_req(MeasurementKind::DriverNaked, &["woofer"], None);
    let check_woof = validate_capture_request(&proj, None, &req_woof).unwrap();
    assert!(!check_woof.tweeter_floor_required);
    assert_eq!(check_woof.effective_start_hz, 20.0);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn r7_chirp_fractional_delay_phase_rotation_absent_ref_and_discontinuity_guards() {
    use realfft::num_complex::Complex64;
    use std::f64::consts::PI;

    let (root, store) = make_temp_project("r7_chirp");
    let sr = 48_000u32;
    let stop = AtomicBool::new(false);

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

    // E-4: Reference speaker with exact 200.5-sample fractional delay AND 90-degree phase shift
    // (the exact worst-case that caused +/- 2.65 sample carrier-lobe jumps before Hilbert envelope!)
    let mut ir_ref_frac = vec![0.0_f64; 1024];
    for (n, dst) in ir_ref_frac.iter_mut().enumerate() {
        let x = n as f64 - 200.5;
        if x.abs() < 32.0 {
            let win = 0.5 * (1.0 + (PI * x / 32.0).cos());
            let sinc = if x.abs() < 1e-12 {
                1.0
            } else {
                (PI * x).sin() / (PI * x)
            };
            *dst = 0.8 * win * sinc;
        }
    }
    // Apply a 90-deg Hilbert phase rotation to ir_ref_frac for the tweeter capture to test phase invariance
    let ir_ref_90 = {
        let mut planner = RealFftPlanner::<f64>::new();
        let n_fft = 1024usize;
        let r2c = planner.plan_fft_forward(n_fft);
        let c2r = planner.plan_fft_inverse(n_fft);
        let mut buf = ir_ref_frac.clone();
        let mut spec = r2c.make_output_vec();
        r2c.process(&mut buf, &mut spec).unwrap();
        let last = spec.len() - 1;
        for (k, bin) in spec.iter_mut().enumerate() {
            if k > 0 && k < last {
                *bin *= Complex64::new(0.0, 1.0);
            }
        }
        let mut out = vec![0.0_f64; n_fft];
        c2r.process(&mut spec, &mut out).unwrap();
        for v in &mut out {
            *v /= n_fft as f64;
        }
        out
    };

    let st_id = add_tweeter_hp_state(&store, "S0001", false);

    // Capture woofer with 200.5-sample ref, tweeter with 200.5-sample + 90-deg shifted ref, sum with 200.5-sample ref
    let mut req_w = base_req(MeasurementKind::DriverSolo, &["woofer"], Some(&st_id));
    req_w.acoustic_timing_ref = true;
    let mut sim_w = SimulatedRoomTransceiver::new(sr, ir_w, ir_ref_frac.clone());
    sim_w.loop_latency_samples = 407;
    let res_w =
        capture_xo_measurement(&store, &req_w, &mut sim_w, sr, None, &stop, AuthorKind::Mcp)
            .expect("fractional-delay woofer capture must succeed");
    // E-6: post-sweep second chirp estimates ~0 ppm clock drift on zero-drift sim
    let ppm = res_w
        .value
        .capture
        .estimated_clock_drift_ppm
        .expect("estimated_clock_drift_ppm must be populated (E-6)");
    assert!(
        ppm.abs() < 2.0,
        "expected ~0 ppm drift on ideal sim, got {ppm:.2} ppm"
    );

    let mut req_t = base_req(MeasurementKind::DriverSolo, &["tweeter"], Some(&st_id));
    req_t.start_hz = 800.0;
    req_t.acoustic_timing_ref = true;
    let mut sim_t = SimulatedRoomTransceiver::new(sr, ir_t, ir_ref_90);
    sim_t.loop_latency_samples = 819;
    capture_xo_measurement(&store, &req_t, &mut sim_t, sr, None, &stop, AuthorKind::Mcp)
        .expect("90-deg phase-rotated fractional-delay tweeter capture must succeed");

    let mut req_s = base_req(
        MeasurementKind::Summed,
        &["woofer", "tweeter"],
        Some(&st_id),
    );
    req_s.acoustic_timing_ref = true;
    let mut sim_s = SimulatedRoomTransceiver::new(sr, ir_sum, ir_ref_frac);
    sim_s.loop_latency_samples = 523;
    capture_xo_measurement(&store, &req_s, &mut sim_s, sr, None, &stop, AuthorKind::Mcp)
        .expect("sum capture must succeed");

    let xo_eval =
        evaluate_crossover(&store, Side::Left, &st_id, "X1", "P1", AuthorKind::Mcp).unwrap();
    let sum_err = xo_eval.summary.summation_error_rms_db.unwrap();
    assert!(
        sum_err < 0.3,
        "E-4 Hilbert envelope chirp must stay phase-locked under 0.5-sample fractional delay + 90-deg phase shift (got {sum_err:.3} dB >= 0.3 dB)"
    );

    // E-5: Disconnected / silent opposite reference speaker MUST fail with a clear diagnostic error
    let silent_ref = vec![0.0_f64; 1024];
    let mut delta = vec![0.0_f64; 1024];
    delta[64] = 0.25;
    let mut sim_silent = SimulatedRoomTransceiver::new(sr, delta.clone(), silent_ref);
    let mut req_absent = base_req(MeasurementKind::DriverNaked, &["woofer"], None);
    req_absent.mounting = Some(DriverMounting::InCabinet);
    req_absent.acoustic_timing_ref = true;
    let absent_err = capture_xo_measurement(
        &store,
        &req_absent,
        &mut sim_silent,
        sr,
        None,
        &stop,
        AuthorKind::Mcp,
    )
    .unwrap_err();
    assert!(
        absent_err.contains("reference chirp not detected"),
        "expected clear missing-chirp error (E-5), got: {absent_err}"
    );

    // E-8: Discontinuity guard rejects captures when transceiver reports dropped buffers
    struct DiscontinuityTransceiver(SimulatedRoomTransceiver);
    impl AcousticTransceiver for DiscontinuityTransceiver {
        fn capture_rate_hz(&self) -> u32 {
            self.0.capture_rate_hz()
        }
        fn lead_offset_s(&self) -> f64 {
            self.0.lead_offset_s()
        }
        fn device_names(&self) -> (String, String) {
            self.0.device_names()
        }
        fn play_and_capture(
            &mut self,
            left: &[f64],
            right: &[f64],
            render_rate_hz: u32,
            record_duration_s: f64,
            stop_flag: &AtomicBool,
        ) -> Result<roomfir_core::measure::session::CapturedAudio, String> {
            let mut c = self.0.play_and_capture(
                left,
                right,
                render_rate_hz,
                record_duration_s,
                stop_flag,
            )?;
            c.discontinuities = 2;
            Ok(c)
        }
    }
    let mut disc_tx =
        DiscontinuityTransceiver(SimulatedRoomTransceiver::new(sr, delta.clone(), delta));
    let mut req_disc = base_req(MeasurementKind::DriverNaked, &["woofer"], None);
    req_disc.mounting = Some(DriverMounting::InCabinet);
    let disc_err = capture_xo_measurement(
        &store,
        &req_disc,
        &mut disc_tx,
        sr,
        None,
        &stop,
        AuthorKind::Mcp,
    )
    .unwrap_err();
    assert!(
        disc_err.contains("discontinuity"),
        "expected discontinuity rejection (E-8), got: {disc_err}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn two_pass_xo_detail_sweep_splices_cleanly_and_archives_both_recordings() {
    let (root, store) = make_temp_project("xo_detail");
    let sr = 48_000u32;
    let sc = GoldenScenarios::lr4_aligned();
    let mut ir_w = synthesize_ir(sr, 8_192, 512, false, |f| sc.eval_solo("woofer", f));
    let peak = ir_w
        .iter()
        .fold(0.0_f64, |acc, &v| acc.max(v.abs()))
        .max(1e-9);
    for v in &mut ir_w {
        *v *= 0.25 / peak;
    }
    let mut tx = SimulatedRoomTransceiver::new(sr, ir_w.clone(), ir_w);

    let mut req = base_req(MeasurementKind::DriverNaked, &["woofer"], None);
    req.xo_detail_sweep = true;
    req.xo_detail_duration_s = 1.5;
    req.duration_s = 0.8;

    let stop = AtomicBool::new(false);
    let res = capture_xo_measurement(&store, &req, &mut tx, sr, None, &stop, AuthorKind::Cli)
        .expect("two-pass xo_detail capture should succeed")
        .value;

    // Project target_hz=2200 -> xo_lo = 550 Hz, xo_hi = 8800 Hz
    assert_eq!(res.capture.xo_detail_start_hz, Some(550.0));
    assert_eq!(res.capture.xo_detail_end_hz, Some(8800.0));
    assert_eq!(res.capture.xo_detail_duration_s, Some(1.5));
    let rms = res
        .capture
        .xo_detail_agreement_rms_db
        .expect("agreement rms should be recorded");
    assert!(
        rms < 0.25,
        "expected tight Pass 1 vs Pass 2 agreement on synthetic IR, got {rms:.3} dB"
    );
    let rec1 = res.capture.full_recording_file.as_ref().expect("pass1 raw");
    let rec2 = res
        .capture
        .xo_detail_recording_file
        .as_ref()
        .expect("pass2 raw");
    assert_ne!(
        rec1, rec2,
        "Pass 1 and Pass 2 raw recordings must both be archived"
    );
    assert!(store.root().join(rec1).is_file());
    assert!(store.root().join(rec2).is_file());

    // D11 tweeter safety: xo_detail Pass 2 on a naked tweeter must also respect >= 800 Hz floor
    let mut tw_req = base_req(MeasurementKind::DriverNaked, &["tweeter"], None);
    tw_req.start_hz = 20.0;
    tw_req.xo_detail_sweep = true;
    tw_req.xo_detail_duration_s = 1.2;
    tw_req.duration_s = 0.6;
    let tw_res = capture_xo_measurement(&store, &tw_req, &mut tx, sr, None, &stop, AuthorKind::Cli)
        .expect("tweeter two-pass capture should succeed")
        .value;
    assert!(tw_res.capture.tweeter_floor_clamped);
    assert!(
        tw_res.capture.xo_detail_start_hz.unwrap_or(0.0) >= 800.0,
        "D11: Pass 2 tweeter sweep must also stay >= 800 Hz, got {:?}",
        tw_res.capture.xo_detail_start_hz
    );

    // E2-1 time-domain check: compare two-pass (dur=0.8/1.5) ref_level_db against single-pass
    // reference — must match within 0.5 dB (previously dropped ~8 dB due to 40-65 ms double-impulse!)
    let mut req_1p = base_req(MeasurementKind::DriverNaked, &["woofer"], None);
    req_1p.xo_detail_sweep = false;
    req_1p.duration_s = 0.8;
    let res_1p = capture_xo_measurement(&store, &req_1p, &mut tx, sr, None, &stop, AuthorKind::Cli)
        .expect("single-pass reference capture should succeed")
        .value;
    let ref_diff = (res.ref_level_db - res_1p.ref_level_db).abs();
    assert!(
        ref_diff < 0.5,
        "E2-1: two-pass ref_level_db ({:.2} dB) must match single-pass ({:.2} dB), diff={ref_diff:.2} dB",
        res.ref_level_db,
        res_1p.ref_level_db
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn r2_e2_1_to_e2_8_and_f2_5_f2_6_capture_safety_and_timing_fixes() {
    let (root, store) = make_temp_project("r2_e2_fixes");
    let sr = 48_000u32;
    let stop = AtomicBool::new(false);

    // 1. E2-2: acoustic_timing_ref MUST detect chirp with WASAPI-like 1.55 s lead silence + pre-roll
    let mut ir_ref = vec![0.0_f64; 1024];
    ir_ref[64] = 0.35;
    let mut tx_lead = SimulatedRoomTransceiver::new(sr, ir_ref.clone(), ir_ref);
    tx_lead.lead_silence_s = 1.55;
    let mut req_ref = base_req(MeasurementKind::DriverNaked, &["woofer"], None);
    req_ref.acoustic_timing_ref = true;
    req_ref.duration_s = 0.8;
    let ref_res = capture_xo_measurement(
        &store,
        &req_ref,
        &mut tx_lead,
        sr,
        None,
        &stop,
        AuthorKind::Cli,
    )
    .expect("E2-2: acoustic_timing_ref must succeed with 1.55 s hardware lead silence")
    .value;
    assert_eq!(ref_res.measurement.timing.reference, TimingBasis::Acoustic);

    // 2. E2-3: Neutral way names listed tweeter-first MUST fail safe (800 Hz D11 floor)
    let mut proj = store.load_project().unwrap();
    for (hi, lo) in [
        ("treble", "bass"),
        ("hi", "lo"),
        ("hf1", "lf1"),
        ("alpha", "beta"),
    ] {
        let mut p2 = proj.clone();
        p2.speaker.ways = vec![hi.to_string(), lo.to_string()];
        p2.drivers.clear();
        for w in [hi, lo] {
            p2.drivers.insert(
                w.to_string(),
                DriverSpec {
                    model: "Unknown".to_string(),
                    role: None,
                    library: None,
                    nominal_impedance_ohm: Some(8.0),
                    datasheet: None,
                    baffle_position_mm: None,
                    acoustic_depth_mm: None,
                    units: BTreeMap::new(),
                },
            );
        }
        p2.crossovers[0].between = [hi.to_string(), lo.to_string()];
        let r = base_req(MeasurementKind::DriverNaked, &[hi], None);
        let chk = validate_capture_request(&p2, None, &r).unwrap();
        assert!(
            chk.tweeter_floor_required && chk.effective_start_hz >= 800.0,
            "E2-3: neutral tweeter-first way '{hi}' in [{hi},{lo}] bypassed D11!"
        );
    }

    // 3. E2-4: Marginal 1st-order HP (8.2 uF into tweeter with fs=650 Hz -> -4 dB at 600 Hz) MUST be refused
    let mut proj_fs = proj.clone();
    proj_fs.drivers.get_mut("tweeter").unwrap().datasheet = Some(DriverDatasheet {
        re_ohm: Some(5.6),
        le_mh: Some(0.03),
        fs_hz: Some(650.0),
        qms: Some(3.0),
        qes: Some(0.9),
        qts: None,
        sensitivity_db: Some(90.0),
    });
    let st_hp1: XoState = serde_yaml::from_str(
        r#"
schema: roomfir.xo_state/1
id: S0099
side: left
title: Marginal 1st-order HP
created: "2026-01-01T00:00:00Z"
author: cli
kind: passive
ways:
  woofer:
    driver: woofer
    polarity: normal
    network:
      - block: lowpass
        id: W_LP
        order: 2
        parts:
          L1: { L: 1.0mH }
          C1: { C: 10uF }
  tweeter:
    driver: tweeter
    polarity: normal
    network:
      - block: highpass
        id: T_HP
        order: 1
        parts:
          C1: { C: 8.2uF }
"#,
    )
    .unwrap();
    let req_hp1 = base_req(
        MeasurementKind::Summed,
        &["woofer", "tweeter"],
        Some("S0099"),
    );
    let err_hp1 = validate_capture_request(&proj_fs, Some(&st_hp1), &req_hp1).unwrap_err();
    assert!(
        err_hp1.contains("D11 SAFETY REFUSAL") && err_hp1.contains("near fs"),
        "E2-4: marginal 8.2uF HP1 near 650 Hz fs should be refused, got: {err_hp1}"
    );

    // 4. E2-5: Pass 2 failure (dropout) MUST preserve Pass 1 cleanly instead of discarding it
    struct FailSecondPassTx {
        inner: SimulatedRoomTransceiver,
        calls: usize,
    }
    impl AcousticTransceiver for FailSecondPassTx {
        fn device_names(&self) -> (String, String) {
            self.inner.device_names()
        }
        fn capture_rate_hz(&self) -> u32 {
            self.inner.capture_rate_hz()
        }
        fn lead_offset_s(&self) -> f64 {
            self.inner.lead_offset_s()
        }
        fn play_and_capture(
            &mut self,
            l: &[f64],
            r: &[f64],
            rate: u32,
            dur: f64,
            stop: &AtomicBool,
        ) -> Result<CapturedAudio, String> {
            self.calls += 1;
            let mut cap = self.inner.play_and_capture(l, r, rate, dur, stop)?;
            if self.calls == 2 {
                cap.discontinuities = 1;
            }
            Ok(cap)
        }
    }
    let mut ir_d = vec![0.0_f64; 1024];
    ir_d[64] = 0.25;
    let mut fail2_tx = FailSecondPassTx {
        inner: SimulatedRoomTransceiver::new(sr, ir_d.clone(), ir_d),
        calls: 0,
    };
    let mut req_p2 = base_req(MeasurementKind::DriverNaked, &["woofer"], None);
    req_p2.xo_detail_sweep = true;
    req_p2.duration_s = 0.8;
    req_p2.xo_detail_duration_s = 1.5;
    let res_p2 = capture_xo_measurement(
        &store,
        &req_p2,
        &mut fail2_tx,
        sr,
        None,
        &stop,
        AuthorKind::Cli,
    )
    .expect("E2-5: pass-2 dropout should fall back cleanly to pass-1 IR");
    assert!(
        res_p2
            .warnings
            .iter()
            .any(|w| w.contains("kept clean Pass 1")),
        "E2-5: expected fallback warning, got {:?}",
        res_p2.warnings
    );

    // 5. E2-6: 3-way 400 Hz crossover detail band must start well below 300 Hz
    proj.crossovers[0].target_hz = 400.0;
    let (lo400, _) =
        compute_xo_detail_band_for_ways(&proj, &["woofer".to_string()], 20.0, 20_000.0, 1.0, 2.0)
            .expect("detail band for 400 Hz xo");
    assert!(
        lo400 <= 120.0,
        "E2-6: expected xo_lo <= 120 Hz for 400 Hz xo, got {lo400}"
    );

    // 6. F2-5: NullReverse prompt on an already-inverted state shows soldered + effective polarity
    let mut st_inv = st_hp1.clone();
    st_inv.ways.get_mut("tweeter").unwrap().polarity = Polarity::Inverted;
    let mut req_null = base_req(
        MeasurementKind::NullReverse,
        &["woofer", "tweeter"],
        Some("S0099"),
    );
    req_null.crossover = Some("X1".to_string());
    req_null
        .polarity_override
        .insert("tweeter".to_string(), Polarity::Inverted);
    let (prompt, _) = build_capture_wiring_prompt(&proj, Some(&st_inv), &req_null);
    assert!(
        prompt.contains("soldered Inverted -> wire Normal"),
        "F2-5: wiring prompt must show effective polarity, got: {prompt}"
    );

    // 7. F2-6 / E2-10: Out-of-bounds duration_s / end_hz rejected up-front before hardware open
    let mut req_huge = base_req(MeasurementKind::DriverNaked, &["woofer"], None);
    req_huge.duration_s = 1e9;
    assert!(validate_capture_request(&proj, None, &req_huge).is_err());
    req_huge.duration_s = 1.0;
    req_huge.end_hz = 1e9;
    assert!(validate_capture_request(&proj, None, &req_huge).is_err());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn r3_step1_d11_driver_keyed_roles_and_capture_guards() {
    use roomfir_core::xover::capture::validate_capture_request_with_store;
    use roomfir_core::xover::simulate::resolve_driver_impedance;
    use roomfir_core::xover::validate::{validate_project, validate_state};
    use roomfir_core::xover::{TWEETER_MIN_SWEEP_HZ, is_tweeter_way, is_tweeter_way_in_state};

    let (root0, store0) = make_temp_project("r3_step1");
    let mut proj = store0.load_project().unwrap();
    let st1 = store0.load_state("S0001").unwrap();

    // 1. E3-1: Non-keyword tweeter listed first next to a classified woofer MUST fail safe as tweeter
    //    AND fail project validation with ambiguous_way_role!
    for unknown_tw in [
        "compression",
        "t1",
        "beryllium",
        "hochtoener",
        "27tdfc",
        "cd1",
    ] {
        let mut p = proj.clone();
        p.speaker.ways = vec![unknown_tw.into(), "woofer".into()];
        let tw_drv = p.drivers.remove("tweeter").unwrap();
        p.drivers.insert(
            unknown_tw.into(),
            DriverSpec {
                role: None,
                datasheet: None,
                ..tw_drv
            },
        );
        p.crossovers[0].between = [unknown_tw.into(), "woofer".into()];
        assert!(
            is_tweeter_way(&p, unknown_tw),
            "E3-1: unclassified '{unknown_tw}' next to woofer must fail-safe as tweeter"
        );
        let req = base_req(MeasurementKind::DriverNaked, &[unknown_tw], None);
        let chk = validate_capture_request(&p, None, &req).expect("should clamp to 800 Hz");
        assert!(chk.tweeter_floor_clamped && chk.effective_start_hz >= TWEETER_MIN_SWEEP_HZ);
        let vr = validate_project(&p);
        assert!(
            !vr.valid && vr.errors.iter().any(|e| e.code == "ambiguous_way_role"),
            "E3-1: expected ambiguous_way_role error for [{unknown_tw}, woofer], got {:?}",
            vr.errors
        );
    }

    // 2. E3-2: Mis-typed role on way named 'tweeter' MUST NOT turn off D11 and MUST fail validation!
    for bad_role in [WayRole::Woofer, WayRole::Fullrange, WayRole::Midrange] {
        let mut p = proj.clone();
        p.drivers.get_mut("tweeter").unwrap().role = Some(bad_role);
        assert!(
            is_tweeter_way(&p, "tweeter"),
            "E3-2: role={bad_role:?} on 'tweeter' must NOT disable D11"
        );
        let req = base_req(MeasurementKind::DriverNaked, &["tweeter"], None);
        let chk = validate_capture_request(&p, None, &req).unwrap();
        assert!(chk.tweeter_floor_clamped && chk.effective_start_hz >= TWEETER_MIN_SWEEP_HZ);
        let vr = validate_project(&p);
        assert!(
            !vr.valid
                && vr
                    .errors
                    .iter()
                    .any(|e| e.code == "role_name_contradiction"),
            "E3-2: expected role_name_contradiction for role={bad_role:?}, got {:?}",
            vr.errors
        );
    }

    // E3-2b: Both ways set to role: woofer -> validation rejects with missing_tweeter_way and
    // high-side way still gets D11 protection!
    {
        let mut p = proj.clone();
        p.speaker.ways = vec!["low_unit".into(), "high_unit".into()];
        let w = p.drivers.remove("woofer").unwrap();
        let t = p.drivers.remove("tweeter").unwrap();
        p.drivers.insert(
            "low_unit".into(),
            DriverSpec {
                role: Some(WayRole::Woofer),
                datasheet: None,
                ..w
            },
        );
        p.drivers.insert(
            "high_unit".into(),
            DriverSpec {
                role: Some(WayRole::Woofer),
                datasheet: None,
                ..t
            },
        );
        p.crossovers[0].between = ["low_unit".into(), "high_unit".into()];
        assert!(
            is_tweeter_way(&p, "high_unit"),
            "E3-2: high-side way must fail-safe when project has no tweeter"
        );
        let vr = validate_project(&p);
        assert!(
            !vr.valid && vr.errors.iter().any(|e| e.code == "missing_tweeter_way"),
            "E3-2: expected missing_tweeter_way error, got {:?}",
            vr.errors
        );
    }

    // 3. E3-3: Swapping state ways.woofer.driver = "tweeter" MUST trigger D11 AND fail validate_state!
    {
        let mut swapped = st1.clone();
        swapped.ways.get_mut("woofer").unwrap().driver = "tweeter".into();
        swapped.ways.get_mut("tweeter").unwrap().driver = "woofer".into();
        assert!(
            is_tweeter_way_in_state(&proj, Some(&swapped), "woofer"),
            "E3-3: way 'woofer' wired to tweeter driver must be classified as tweeter"
        );
        let req_solo = base_req(MeasurementKind::DriverSolo, &["woofer"], Some(&swapped.id));
        let chk = validate_capture_request(&proj, Some(&swapped), &req_solo).unwrap();
        assert!(
            chk.tweeter_floor_clamped && chk.effective_start_hz >= TWEETER_MIN_SWEEP_HZ,
            "E3-3: driver_solo on way mapped to tweeter driver must clamp to >= 800 Hz"
        );
        let sv = validate_state(&swapped, Some(&proj));
        assert!(
            !sv.valid
                && sv
                    .errors
                    .iter()
                    .any(|e| e.code == "driver_way_role_mismatch"),
            "E3-3: expected driver_way_role_mismatch error, got {:?}",
            sv.errors
        );
    }

    // 4. A3-4: 3-way with "dome" midrange (role: None) warns instead of hard-erroring on low-side X2
    {
        let mut p3 = proj.clone();
        p3.speaker.ways = vec!["woofer".into(), "dome".into(), "tweeter".into()];
        let mid_drv = DriverSpec {
            model: "3-inch dome midrange".into(),
            role: None,
            library: None,
            nominal_impedance_ohm: Some(8.0),
            datasheet: None,
            baffle_position_mm: None,
            acoustic_depth_mm: None,
            units: BTreeMap::new(),
        };
        p3.drivers.insert("dome".into(), mid_drv);
        p3.crossovers = vec![
            CrossoverPoint {
                id: "X1".into(),
                between: ["woofer".into(), "dome".into()],
                target_hz: 600.0,
                tolerance_oct: 0.2,
                alignment_intent: None,
                min_null_depth_db: 20.0,
            },
            CrossoverPoint {
                id: "X2".into(),
                between: ["dome".into(), "tweeter".into()],
                target_hz: 3200.0,
                tolerance_oct: 0.2,
                alignment_intent: None,
                min_null_depth_db: 20.0,
            },
        ];
        let vr3 = validate_project(&p3);
        assert!(
            vr3.valid,
            "A3-4: 3-way with dome midrange must not hard-fail: {:?}",
            vr3.errors
        );
        assert!(
            vr3.warnings
                .iter()
                .any(|w| w.code == "ambiguous_way_role_order"),
            "A3-4: expected ambiguous_way_role_order warning, got {:?}",
            vr3.warnings
        );
    }

    // 5. E3-7: resolve_driver_impedance uses tweeter T/S defaults even when role is None (name-inferred)
    {
        let root =
            std::env::temp_dir().join(format!("roomfir_r3_step1_e37_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        proj.drivers.get_mut("tweeter").unwrap().role = None;
        proj.drivers.get_mut("tweeter").unwrap().datasheet = None;
        let store = XoProjectStore::init(
            &root,
            "e37-test",
            proj.clone(),
            Some(st1.clone()),
            None,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;
        let (tw_model, _) = resolve_driver_impedance(&store, &proj, Side::Left, "tweeter");
        assert!(
            tw_model.fs_hz >= 800.0,
            "E3-7: name-inferred tweeter without datasheet must use tweeter fs default (>=800 Hz), got {}",
            tw_model.fs_hz
        );

        // 6. E3-8 / F2-6: validate_capture_request_with_store rejects nonexistent repeat_of/fir AND 60+60s duration
        let mut req_bad = base_req(MeasurementKind::DriverNaked, &["woofer"], None);
        req_bad.repeat_of = Some("M9999".into());
        assert!(validate_capture_request_with_store(Some(&store), &proj, None, &req_bad).is_err());
        req_bad.repeat_of = None;
        req_bad.fir = Some("F9999".into());
        assert!(validate_capture_request_with_store(Some(&store), &proj, None, &req_bad).is_err());
        req_bad.fir = None;
        req_bad.duration_s = 40.0;
        req_bad.xo_detail_sweep = true;
        req_bad.xo_detail_duration_s = 30.0;
        assert!(
            validate_capture_request_with_store(Some(&store), &proj, None, &req_bad).is_err(),
            "F2-6: combined 40s + 30s sweep must be rejected"
        );
        let _ = fs::remove_dir_all(&root);
    }
    let _ = fs::remove_dir_all(&root0);
}

#[test]
fn r3_step8_pass2_offset_reject_status_and_nonlocked_drift_phase() {
    let (root, store) = make_temp_project("r3_step8_splice");
    let sr = 48_000u32;
    let stop = AtomicBool::new(false);
    let sc = GoldenScenarios::lr4_aligned();
    let mut ir_w = synthesize_ir(sr, 8_192, 512, false, |f| sc.eval_solo("woofer", f));
    let peak = ir_w
        .iter()
        .fold(0.0_f64, |acc, &v| acc.max(v.abs()))
        .max(1e-9);
    for v in &mut ir_w {
        *v *= 0.25 / peak;
    }

    // Helper transceiver that scales Pass 2 by `pass2_gain` and optionally applies `drift_ppm`
    // clock-rate mismatch between DAC and mic via linear interpolation resampling.
    struct PerturbedTwoPassTx {
        inner: SimulatedRoomTransceiver,
        calls: usize,
        pass2_gain: f64,
        drift_ppm: f64,
    }
    impl AcousticTransceiver for PerturbedTwoPassTx {
        fn device_names(&self) -> (String, String) {
            self.inner.device_names()
        }
        fn capture_rate_hz(&self) -> u32 {
            self.inner.capture_rate_hz()
        }
        fn lead_offset_s(&self) -> f64 {
            self.inner.lead_offset_s()
        }
        fn play_and_capture(
            &mut self,
            l: &[f64],
            r: &[f64],
            rate: u32,
            dur: f64,
            stop: &AtomicBool,
        ) -> Result<CapturedAudio, String> {
            self.calls += 1;
            let mut cap = self.inner.play_and_capture(l, r, rate, dur, stop)?;
            if self.calls == 2 && (self.pass2_gain - 1.0).abs() > 1e-12 {
                for s in &mut cap.samples {
                    *s *= self.pass2_gain;
                }
            }
            if self.drift_ppm.abs() > 1e-9 {
                let ratio = 1.0 + self.drift_ppm * 1e-6;
                let src = cap.samples.clone();
                let n = src.len();
                let mut resampled = vec![0.0_f64; n];
                for (i, dst) in resampled.iter_mut().enumerate() {
                    let pos = (i as f64) * ratio;
                    let idx = pos.floor() as usize;
                    let frac = pos - idx as f64;
                    if idx + 1 < n {
                        *dst = src[idx] * (1.0 - frac) + src[idx + 1] * frac;
                    } else if idx < n {
                        *dst = src[idx];
                    }
                }
                cap.samples = resampled;
            }
            Ok(cap)
        }
    }

    // 1. E3-4 & E3-5: Pass 2 with -2.0 dB gain shift MUST be rejected (not spliced with a -2 dB step!),
    //    `xo_detail_status` MUST explicitly say "rejected:", and composite IR must match clean Pass 1!
    let mut tx_ref = SimulatedRoomTransceiver::new(sr, ir_w.clone(), ir_w.clone());
    let mut req_1p = base_req(MeasurementKind::DriverNaked, &["woofer"], None);
    req_1p.xo_detail_sweep = false;
    req_1p.duration_s = 0.8;
    let res_1p = capture_xo_measurement(
        &store,
        &req_1p,
        &mut tx_ref,
        sr,
        None,
        &stop,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;

    let mut tx_shift = PerturbedTwoPassTx {
        inner: SimulatedRoomTransceiver::new(sr, ir_w.clone(), ir_w.clone()),
        calls: 0,
        pass2_gain: 10.0_f64.powf(-2.0 / 20.0), // -2.0 dB shift on Pass 2
        drift_ppm: 0.0,
    };
    let mut req_2p = base_req(MeasurementKind::DriverNaked, &["woofer"], None);
    req_2p.xo_detail_sweep = true;
    req_2p.duration_s = 0.8;
    req_2p.xo_detail_duration_s = 1.5;
    let res_shift = capture_xo_measurement(
        &store,
        &req_2p,
        &mut tx_shift,
        sr,
        None,
        &stop,
        AuthorKind::Cli,
    )
    .unwrap();
    let st_str = res_shift
        .value
        .capture
        .xo_detail_status
        .as_deref()
        .expect("E3-5: xo_detail_status must be set");
    assert!(
        st_str.starts_with("rejected:"),
        "E3-4/E3-5: -2.0 dB pass2 offset must be rejected with explicit status, got '{st_str}'"
    );
    let med = res_shift
        .value
        .capture
        .xo_detail_median_offset_db
        .expect("E3-4: xo_detail_median_offset_db must be recorded");
    assert!(
        (med + 2.0).abs() < 0.25,
        "E3-4: expected median_offset_db near -2.0 dB, got {med:+.2} dB"
    );
    assert!(
        (res_shift.value.ref_level_db - res_1p.ref_level_db).abs() < 0.1,
        "E3-4: rejected pass2 must keep clean Pass 1 level ({:.2} vs {:.2} dB)",
        res_shift.value.ref_level_db,
        res_1p.ref_level_db
    );

    // 2. E3-5: Clean two-pass capture sets `xo_detail_status = Some("spliced")` and records align shift.
    let mut tx_ok = SimulatedRoomTransceiver::new(sr, ir_w.clone(), ir_w.clone());
    let res_ok = capture_xo_measurement(
        &store,
        &req_2p,
        &mut tx_ok,
        sr,
        None,
        &stop,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;
    assert_eq!(res_ok.capture.xo_detail_status.as_deref(), Some("spliced"));
    assert!(res_ok.capture.xo_detail_align_shift_samples.is_some());

    // 3. E3-6: Non-locked two-pass under 60 ppm clock drift must NOT create a phase step at the
    //    splice edges (composite IR phase vs single-pass IR phase with the same 60 ppm drift < 2 deg)!
    let mut tx_1p_drift = PerturbedTwoPassTx {
        inner: SimulatedRoomTransceiver::new(sr, ir_w.clone(), ir_w.clone()),
        calls: 0,
        pass2_gain: 1.0,
        drift_ppm: 60.0,
    };
    let res_1p_drift = capture_xo_measurement(
        &store,
        &req_1p,
        &mut tx_1p_drift,
        sr,
        None,
        &stop,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;

    let mut tx_2p_drift = PerturbedTwoPassTx {
        inner: SimulatedRoomTransceiver::new(sr, ir_w.clone(), ir_w),
        calls: 0,
        pass2_gain: 1.0,
        drift_ppm: 60.0,
    };
    let res_2p_drift = capture_xo_measurement(
        &store,
        &req_2p,
        &mut tx_2p_drift,
        sr,
        None,
        &stop,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;
    assert_eq!(
        res_2p_drift.capture.xo_detail_status.as_deref(),
        Some("spliced"),
        "E3-6: 60 ppm drifted two-pass with identical magnitude should splice cleanly"
    );

    let c1 =
        roomfir_core::xover::digest::load_curves(&store, &res_1p_drift.measurement.id).unwrap();
    let c2 =
        roomfir_core::xover::digest::load_curves(&store, &res_2p_drift.measurement.id).unwrap();
    for &f_chk in &[1000.0_f64, 2200.0, 4000.0, 6500.0, 8500.0] {
        let r1 = c1
            .rows
            .iter()
            .min_by(|a, b| {
                (a.freq_hz - f_chk)
                    .abs()
                    .total_cmp(&(b.freq_hz - f_chk).abs())
            })
            .unwrap();
        let r2 = c2
            .rows
            .iter()
            .min_by(|a, b| {
                (a.freq_hz - f_chk)
                    .abs()
                    .total_cmp(&(b.freq_hz - f_chk).abs())
            })
            .unwrap();
        let (p1, p2) = (r1.phase_deg, r2.phase_deg);
        if p1.is_finite() && p2.is_finite() {
            let mut dp = (p2 - p1) % 360.0;
            if dp > 180.0 {
                dp -= 360.0;
            }
            if dp < -180.0 {
                dp += 360.0;
            }
            assert!(
                dp.abs() < 2.0,
                "E3-6: non-locked 60 ppm drift splice created phase step {dp:+.1} deg at {f_chk:.0} Hz"
            );
        }
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn review_live1_live6_tweeter_thermal_dwell_caps_pass1_and_multiway() {
    let (root, store) = make_temp_project("live1_live6_dwell");
    let proj = store.load_project().unwrap();
    let st_valid_hp: XoState = serde_yaml::from_str(
        r#"
schema: roomfir.xo_state/1
id: S0001
side: left
title: Valid 2nd-order HP
created: "2026-01-01T00:00:00Z"
author: cli
kind: passive
ways:
  woofer:
    driver: woofer
    polarity: normal
    network:
      - block: lowpass
        id: W_LP
        order: 2
        parts:
          L1: { L: 1.0mH }
          C1: { C: 10uF }
  tweeter:
    driver: tweeter
    polarity: normal
    network:
      - block: highpass
        id: T_HP
        order: 2
        parts:
          C1: { C: 6.8uF }
          L1: { L: 0.33mH }
"#,
    )
    .unwrap();
    let state_yaml = serde_yaml::to_string(&st_valid_hp).unwrap();
    fs::write(store.root().join("states").join("S0001.yaml"), state_yaml).unwrap();

    // 1. Tweeter-only naked and solo sweeps clamp both Pass 1 and Pass 2 to 8.0 s.
    for (kind, st) in [
        (MeasurementKind::DriverNaked, None),
        (MeasurementKind::DriverSolo, Some(&st_valid_hp)),
    ] {
        let mut req = base_req(kind, &["tweeter"], st.map(|s| s.id.as_str()));
        req.duration_s = 25.0;
        req.xo_detail_sweep = true;
        req.xo_detail_duration_s = 15.0;
        let chk = validate_capture_request(&proj, st, &req).unwrap();
        assert_eq!(chk.effective_duration_s, 8.0);
        assert_eq!(chk.effective_xo_detail_duration_s, 8.0);
        assert!(chk.tweeter_duration_clamped);
        assert!(
            chk.safety_note
                .as_deref()
                .is_some_and(|n| n.contains("D11 THERMAL DWELL CAP")),
            "expected dwell cap note, got {:?}",
            chk.safety_note
        );
    }

    // 2. Multi-way networked capture including tweeter also clamps both passes to 8.0 s (LIVE-6).
    let mut req_multi = base_req(
        MeasurementKind::Summed,
        &["woofer", "tweeter"],
        Some("S0001"),
    );
    req_multi.duration_s = 20.0;
    req_multi.xo_detail_sweep = true;
    req_multi.xo_detail_duration_s = 14.0;
    let chk_multi = validate_capture_request(&proj, Some(&st_valid_hp), &req_multi).unwrap();
    assert_eq!(chk_multi.effective_duration_s, 8.0);
    assert_eq!(chk_multi.effective_xo_detail_duration_s, 8.0);
    assert!(chk_multi.tweeter_duration_clamped);
    let (prompt, prompt_safety) =
        build_capture_wiring_prompt(&proj, Some(&st_valid_hp), &req_multi);
    assert!(
        prompt.contains("8.0s") && !prompt.contains("20.0s") && !prompt.contains("14.0s"),
        "wiring prompt must reflect clamped 8.0s durations: {prompt}"
    );
    assert!(
        prompt_safety
            .as_deref()
            .is_some_and(|n| n.contains("D11 THERMAL DWELL CAP")),
        "expected dwell cap safety notice, got {prompt_safety:?}"
    );

    // 3. Woofer-only capture is NOT duration-clamped.
    let mut req_woof = base_req(MeasurementKind::DriverNaked, &["woofer"], None);
    req_woof.duration_s = 15.0;
    req_woof.xo_detail_sweep = true;
    req_woof.xo_detail_duration_s = 12.0;
    let chk_woof = validate_capture_request(&proj, None, &req_woof).unwrap();
    assert_eq!(chk_woof.effective_duration_s, 15.0);
    assert_eq!(chk_woof.effective_xo_detail_duration_s, 12.0);
    assert!(!chk_woof.tweeter_duration_clamped);

    // 4. Live capture engine records clamped 8.0 s on both Pass 1 and Pass 2 + warnings.
    let sr = 48_000u32;
    let mut delta = vec![0.0_f64; 1024];
    delta[64] = 0.25;
    let mut tx = SimulatedRoomTransceiver::new(sr, delta.clone(), delta);
    let stop = AtomicBool::new(false);
    req_multi.duration_s = 12.0;
    req_multi.xo_detail_duration_s = 12.0;
    let res = capture_xo_measurement(
        &store,
        &req_multi,
        &mut tx,
        sr,
        None,
        &stop,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;
    assert_eq!(res.measurement.sweep.unwrap().length_s, Some(8.0));
    assert_eq!(res.capture.sweep_duration_s, 8.0);
    assert_eq!(res.capture.xo_detail_duration_s, Some(8.0));
    assert!(
        res.measurement
            .warnings
            .iter()
            .any(|w| w.contains("clamped Pass 1 duration_s from 12.0s to 8.0s")),
        "expected Pass 1 dwell warning, got {:?}",
        res.measurement.warnings
    );
    assert!(
        res.measurement
            .warnings
            .iter()
            .any(|w| w.contains("clamped Pass 2 xo_detail_duration_s from 12.0s to 8.0s")),
        "expected Pass 2 dwell warning, got {:?}",
        res.measurement.warnings
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn validate_project_rejects_explicit_non_tweeter_role_on_tweeter_name() {
    use roomfir_core::xover::validate::validate_project;

    let (root, store) = make_temp_project("role_name_contradiction");
    let base_proj = store.load_project().unwrap();

    // 1. Explicit Woofer or Fullrange on any is_tweeter_name() way must error with role_name_contradiction.
    for way_name in ["horn", "hf", "dome", "amt", "ribbon", "cd", "top", "high"] {
        for bad_role in [WayRole::Woofer, WayRole::Fullrange] {
            let mut p = base_proj.clone();
            p.speaker.ways = vec![way_name.to_string(), "tweeter".to_string()];
            p.drivers.clear();
            p.drivers.insert(
                way_name.to_string(),
                DriverSpec {
                    model: format!("{way_name} driver"),
                    role: Some(bad_role),
                    library: None,
                    nominal_impedance_ohm: Some(8.0),
                    datasheet: None,
                    baffle_position_mm: None,
                    acoustic_depth_mm: None,
                    units: BTreeMap::new(),
                },
            );
            p.drivers.insert(
                "tweeter".to_string(),
                DriverSpec {
                    model: "tweeter".to_string(),
                    role: Some(WayRole::Tweeter),
                    library: None,
                    nominal_impedance_ohm: Some(8.0),
                    datasheet: None,
                    baffle_position_mm: None,
                    acoustic_depth_mm: None,
                    units: BTreeMap::new(),
                },
            );
            p.crossovers = vec![CrossoverPoint {
                id: "X1".into(),
                between: [way_name.to_string(), "tweeter".to_string()],
                target_hz: 2200.0,
                tolerance_oct: 0.2,
                alignment_intent: None,
                min_null_depth_db: 20.0,
            }];
            let vr = validate_project(&p);
            assert!(
                !vr.valid
                    && vr
                        .errors
                        .iter()
                        .any(|e| e.code == "role_name_contradiction"),
                "expected role_name_contradiction for '{way_name}' with role {bad_role:?}, got {:?}",
                vr.errors
            );
        }
    }

    // 2. Strictly-HF names ("hf", "cd", "top", "high") also reject Midrange role.
    for way_name in ["hf", "cd", "top", "high"] {
        let mut p = base_proj.clone();
        p.speaker.ways = vec![
            "woofer".to_string(),
            way_name.to_string(),
            "tweeter".to_string(),
        ];
        p.drivers.insert(
            way_name.to_string(),
            DriverSpec {
                model: format!("{way_name} driver"),
                role: Some(WayRole::Midrange),
                library: None,
                nominal_impedance_ohm: Some(8.0),
                datasheet: None,
                baffle_position_mm: None,
                acoustic_depth_mm: None,
                units: BTreeMap::new(),
            },
        );
        p.crossovers = vec![
            CrossoverPoint {
                id: "X1".into(),
                between: ["woofer".to_string(), way_name.to_string()],
                target_hz: 600.0,
                tolerance_oct: 0.2,
                alignment_intent: None,
                min_null_depth_db: 20.0,
            },
            CrossoverPoint {
                id: "X2".into(),
                between: [way_name.to_string(), "tweeter".to_string()],
                target_hz: 3200.0,
                tolerance_oct: 0.2,
                alignment_intent: None,
                min_null_depth_db: 20.0,
            },
        ];
        let vr = validate_project(&p);
        assert!(
            !vr.valid
                && vr
                    .errors
                    .iter()
                    .any(|e| e.code == "role_name_contradiction"),
            "expected role_name_contradiction for strictly-HF '{way_name}' with role Midrange, got {:?}",
            vr.errors
        );
    }

    // 3. Explicit Midrange on a 3-way dome or horn midrange remains valid.
    for way_name in ["dome", "horn"] {
        let mut p = base_proj.clone();
        p.speaker.ways = vec![
            "woofer".to_string(),
            way_name.to_string(),
            "tweeter".to_string(),
        ];
        p.drivers.insert(
            way_name.to_string(),
            DriverSpec {
                model: format!("{way_name} midrange"),
                role: Some(WayRole::Midrange),
                library: None,
                nominal_impedance_ohm: Some(8.0),
                datasheet: None,
                baffle_position_mm: None,
                acoustic_depth_mm: None,
                units: BTreeMap::new(),
            },
        );
        p.crossovers = vec![
            CrossoverPoint {
                id: "X1".into(),
                between: ["woofer".to_string(), way_name.to_string()],
                target_hz: 600.0,
                tolerance_oct: 0.2,
                alignment_intent: None,
                min_null_depth_db: 20.0,
            },
            CrossoverPoint {
                id: "X2".into(),
                between: [way_name.to_string(), "tweeter".to_string()],
                target_hz: 3200.0,
                tolerance_oct: 0.2,
                alignment_intent: None,
                min_null_depth_db: 20.0,
            },
        ];
        let vr = validate_project(&p);
        assert!(
            vr.valid,
            "3-way {way_name} midrange with explicit role: Midrange must stay valid, got {:?}",
            vr.errors
        );
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn midrange_single_driver_capture_enforces_lf_floor() {
    let (root, store) = make_temp_project("mid_floor");
    let mut proj = store.load_project().unwrap();
    proj.speaker.ways = vec!["woofer".into(), "mid".into(), "tweeter".into()];
    let mut mid_drv = proj.drivers["woofer"].clone();
    mid_drv.role = Some(WayRole::Midrange);
    mid_drv.datasheet = Some(DriverDatasheet {
        re_ohm: None,
        le_mh: None,
        fs_hz: Some(320.0),
        qms: None,
        qes: None,
        qts: None,
        sensitivity_db: None,
    });
    proj.drivers.insert("mid".into(), mid_drv);
    proj.crossovers = vec![
        CrossoverPoint {
            id: "X1".into(),
            between: ["woofer".into(), "mid".into()],
            target_hz: 500.0,
            tolerance_oct: 0.2,
            alignment_intent: None,
            min_null_depth_db: 20.0,
        },
        CrossoverPoint {
            id: "X2".into(),
            between: ["mid".into(), "tweeter".into()],
            target_hz: 3200.0,
            tolerance_oct: 0.2,
            alignment_intent: None,
            min_null_depth_db: 20.0,
        },
    ];
    let req = base_req(MeasurementKind::DriverNaked, &["mid"], None);
    let chk = validate_capture_request(&proj, None, &req).expect("midrange capture clamps");
    // max(150, 0.5 * 500 = 250, 0.75 * 320 = 240) = 250 Hz.
    assert!(
        (chk.effective_start_hz - 250.0).abs() < 1e-6,
        "expected midrange floor 250 Hz, got {}",
        chk.effective_start_hz
    );
    assert!(
        chk.safety_note
            .as_deref()
            .is_some_and(|n| n.contains("MIDRANGE LF FLOOR"))
    );
    let _ = fs::remove_dir_all(&root);
}
