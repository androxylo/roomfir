// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Step X6 tests: null test accuracy against X0 golden scenarios (depth within 0.5 dB,
//! freq within 1/24 oct, equiv phase error within 2°), BW3 quadrature handling without false
//! shallow_null, 3-way pairwise selection, graceful no-timing-ref degradation, and
//! `timing_fit.rs` synthetic `τ` recovery within 0.01 ms with prior resolution & drift tracking.

mod support;

use std::collections::BTreeMap;
use std::path::PathBuf;

use roomfir_core::xover::crossover::evaluate_crossover;
use roomfir_core::xover::digest::{compute_and_store_digest, load_curves};
use roomfir_core::xover::ingest::{ImportMappingItem, import_measurements};
use roomfir_core::xover::null_test::evaluate_null_test;
use roomfir_core::xover::schema::{
    AuthorKind, BandPlanSpec, CrossoverPoint, DriverSpec, InactiveHandling, MeasurementDefaults,
    MeasurementKind, MicPosition, Point2Mm, Polarity, ProjectGoals, Side, SpeakerSpec, TargetGoal,
    TargetGoalKind, TimingBasis, VerdictPriority, XoProject,
};
use roomfir_core::xover::store::XoProjectStore;
use roomfir_core::xover::timing_fit::{
    fit_relative_delay, geometric_prior_delay_s, record_timing_fit,
};
use roomfir_core::xover::XO_PROJECT_SCHEMA;

use support::xo_synth::{
    DriverModel, FilterAlignment, FilterSpec, GoldenScenarios, Polarity as SynthPol,
    SessionOffset, SyntheticSpeaker, SyntheticWay, synthesize_ir, theoretical_null_depth_db,
    write_mono_f32_wav,
};

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "roomfir_x6_{tag}_{}_{:?}",
        std::process::id(),
        std::thread::current().id()
    )
    .replace(['(', ')', ' '], "_"));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn project_2way(alignment: &str, depth_woofer_mm: f64, depth_tweeter_mm: f64) -> XoProject {
    let mut drivers = BTreeMap::new();
    drivers.insert(
        "woofer".into(),
        DriverSpec {
            model: "W".into(),
            role: None,
            library: None,
            nominal_impedance_ohm: Some(8.0),
            datasheet: None,
            baffle_position_mm: Some(Point2Mm { x: 105.0, y: 110.0 }),
            acoustic_depth_mm: Some(depth_woofer_mm),
            units: BTreeMap::new(),
        },
    );
    drivers.insert(
        "tweeter".into(),
        DriverSpec {
            model: "T".into(),
            role: None,
            library: None,
            nominal_impedance_ohm: Some(6.0),
            datasheet: None,
            baffle_position_mm: Some(Point2Mm { x: 105.0, y: 290.0 }),
            acoustic_depth_mm: Some(depth_tweeter_mm),
            units: BTreeMap::new(),
        },
    );
    let mut positions = BTreeMap::new();
    positions.insert(
        "P1".into(),
        MicPosition {
            description: Some("1m on tweeter axis".into()),
            distance_m: Some(1.0),
            axis: Some("tweeter".into()),
            h_deg: Some(0.0),
            v_deg: Some(0.0),
            nearfield: false,
        },
    );
    XoProject {
        schema: XO_PROJECT_SCHEMA.into(),
        name: "X6 Test".into(),
        created: "2026-12-11".into(),
        description: None,
        sides: vec![Side::Left, Side::Right],
        active_state: BTreeMap::new(),
        champion_state: BTreeMap::new(),
        speaker: SpeakerSpec {
            ways: vec!["woofer".into(), "tweeter".into()],
            cabinet: None,
        },
        drivers,
        crossovers: vec![CrossoverPoint {
            id: "X1".into(),
            between: ["woofer".into(), "tweeter".into()],
            target_hz: 2200.0,
            tolerance_oct: 0.2,
            alignment_intent: Some(alignment.into()),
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
            priorities: vec![VerdictPriority::NullDepth, VerdictPriority::OnAxisFlatness],
            distortion_limits: None,
            pair_match: None,
        },
        band_plan: BandPlanSpec::Auto,
        measurement: MeasurementDefaults {
            reference_drive_vrms: 2.83,
            timing_default: TimingBasis::None,
            mic: None,
            default_position: Some("P1".into()),
            positions,
            repeatability: BTreeMap::new(),
        },
    }
}

fn import_wav_for(
    store: &XoProjectStore,
    root: &std::path::Path,
    fname: &str,
    ir: &[f64],
    kind: MeasurementKind,
    active_ways: Vec<&str>,
    crossover: Option<&str>,
    flip_way: Option<&str>,
) -> String {
    let p = root.join(fname);
    write_mono_f32_wav(&p, 48_000, ir).unwrap();
    let mut pol_ov = BTreeMap::new();
    if let Some(fw) = flip_way {
        pol_ov.insert(fw.to_string(), Polarity::Inverted);
    }
    let item = ImportMappingItem {
        rew_index: 0,
        side: Side::Left,
        state: Some("S0001".into()),
        session: Some("SE0001".into()),
        kind,
        active_ways: active_ways.into_iter().map(String::from).collect(),
        inactive_handling: InactiveHandling::Disconnected,
        polarity_override: pol_ov,
        crossover: crossover.map(String::from),
        position: "P1".into(),
        angle: None,
        drive: None,
        timing: None,
        gating: None,
        mounting: None,
        probe: None,
        fir: None,
        conditions: None,
        repeat_of: None,
    };
    import_measurements(store, &p, &[item], AuthorKind::Mcp)
        .unwrap()
        .value[0]
        .id
        .clone()
}

#[test]
fn golden_null_tests_match_analytic_depth_freq_and_equiv_phase_error() {
    let root = temp_dir("golden_null");
    let store = XoProjectStore::init(
        &root,
        "x6-null",
        project_2way("LR4", 20.0, 20.0),
        None,
        None,
        AuthorKind::Mcp,
    )
    .unwrap()
    .value;

    // Scenario (b): 15° phase error at 2200 Hz -> exact null = -17.61 dB, equiv phase error = 15.0°
    let spk_15 = GoldenScenarios::phase_error_15deg();
    let ir_sum = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_15.eval_sum(&["woofer", "tweeter"], None, f)
    });
    let ir_null = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_15.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
    });
    let sum_id = import_wav_for(
        &store,
        &root,
        "b_sum.wav",
        &ir_sum,
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
    );
    let null_id = import_wav_for(
        &store,
        &root,
        "b_null.wav",
        &ir_null,
        MeasurementKind::NullReverse,
        vec!["woofer", "tweeter"],
        Some("X1"),
        Some("tweeter"),
    );

    let nt = evaluate_null_test(&store, &null_id, Some(&sum_id), AuthorKind::Mcp).unwrap();
    let expected_depth = theoretical_null_depth_db(1.0, 15.0);
    assert!(
        (nt.null_depth_db - expected_depth).abs() <= 0.5,
        "15deg null_depth={:.2} dB vs expected {:.2} dB",
        nt.null_depth_db,
        expected_depth
    );
    assert!(
        (nt.null_freq_hz / 2200.0).log2().abs() <= 1.0 / 24.0,
        "null_freq={} Hz vs 2200 Hz",
        nt.null_freq_hz
    );
    assert!(
        (nt.equiv_phase_error_deg - 15.0).abs() <= 2.0,
        "equiv_phase_error={:.1} deg vs 15.0 deg",
        nt.equiv_phase_error_deg
    );
    assert_eq!(nt.meets_target, Some(false)); // -17.6 > -20 dB target

    // Scenario (a): LR4 aligned (~ -30.0 dB at 2200 Hz) meets -20 dB target
    let spk_a = GoldenScenarios::lr4_aligned();
    let ir_sa = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_a.eval_sum(&["woofer", "tweeter"], None, f)
    });
    let ir_na = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_a.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
    });
    let sa_id = import_wav_for(
        &store,
        &root,
        "a_sum.wav",
        &ir_sa,
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
    );
    let na_id = import_wav_for(
        &store,
        &root,
        "a_null.wav",
        &ir_na,
        MeasurementKind::NullReverse,
        vec!["woofer", "tweeter"],
        Some("X1"),
        Some("tweeter"),
    );
    let nta = evaluate_null_test(&store, &na_id, Some(&sa_id), AuthorKind::Mcp).unwrap();
    assert!(nta.null_depth_db <= -26.0, "aligned depth={:.1} dB", nta.null_depth_db);
    assert_eq!(nta.meets_target, Some(true));

    // Scenario (e): -2 dB level mismatch at 0° phase error -> -18.82 dB
    let spk_e = GoldenScenarios::level_mismatch_neg2db();
    let ir_se = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_e.eval_sum(&["woofer", "tweeter"], None, f)
    });
    let ir_ne = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_e.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
    });
    let se_id = import_wav_for(
        &store,
        &root,
        "e_sum.wav",
        &ir_se,
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
    );
    let ne_id = import_wav_for(
        &store,
        &root,
        "e_null.wav",
        &ir_ne,
        MeasurementKind::NullReverse,
        vec!["woofer", "tweeter"],
        Some("X1"),
        Some("tweeter"),
    );
    // Scenario (e): -2 dB tweeter level mismatch at 0° phase error:
    // Because LR4 phase tracks at 0° everywhere, the equal-level cancellation shifts UPWARD
    // from 2200 Hz to ~2331 Hz (+0.08 oct) where |W| == |T|, while at 2200 Hz itself N - S = -18.82 dB!
    let nte = evaluate_null_test(&store, &ne_id, Some(&se_id), AuthorKind::Mcp).unwrap();
    assert!(
        nte.null_offset_oct > 0.04 && nte.null_offset_oct < 0.14,
        "level_mismatch should shift null upward ~+0.08 oct, got {:+.3} oct (f={} Hz)",
        nte.null_offset_oct,
        nte.null_freq_hz
    );
    let cs_e = load_curves(&store, &se_id).unwrap();
    let cn_e = load_curves(&store, &ne_id).unwrap();
    let fs_e: Vec<f64> = cs_e.rows.iter().map(|r| r.freq_hz).collect();
    let ss_e: Vec<f64> = cs_e.rows.iter().map(|r| r.spl_db).collect();
    let nn_e: Vec<f64> = cn_e.rows.iter().map(|r| r.spl_db).collect();
    let s_2200 = roomfir_core::analysis::interp_log_freq(&fs_e, &ss_e, &[2200.0])[0];
    let n_2200 = roomfir_core::analysis::interp_log_freq(&fs_e, &nn_e, &[2200.0])[0];
    let diff_at_2200 = n_2200 - s_2200;
    let exp_e = theoretical_null_depth_db(10.0_f64.powf(-2.0 / 20.0), 0.0);
    assert!(
        (diff_at_2200 - exp_e).abs() <= 0.5,
        "level_mismatch N-S at 2200 Hz = {:.2} dB vs {:.2} dB",
        diff_at_2200,
        exp_e
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn quadrature_bw3_handled_without_false_shallow_null_and_3way_pairwise_works() {
    let root = temp_dir("bw3_and_3way");

    // 1. BW3 quadrature (Δφ = 90° -> |S| == |N| == 1.0 at crossover, NO deep null expected!)
    let store_bw3 = XoProjectStore::init(
        &root,
        "bw3-proj",
        project_2way("BW3", 10.0, 10.0),
        None,
        None,
        AuthorKind::Mcp,
    )
    .unwrap()
    .value;

    let bw3_spk = SyntheticSpeaker {
        name: "bw3".into(),
        session_offset: SessionOffset::ZERO,
        ways: vec![
            SyntheticWay {
                way_id: "woofer".into(),
                driver: DriverModel::default_woofer(),
                include_driver_response: false,
                reference_spl_db: 85.0,
                filter: FilterSpec::LowPass {
                    alignment: FilterAlignment::Bw3,
                    fc_hz: 2200.0,
                },
                gain_trim_db: 0.0,
                polarity: SynthPol::Normal,
                delay_s: 0.0,
            },
            SyntheticWay {
                way_id: "tweeter".into(),
                driver: DriverModel::default_tweeter(),
                include_driver_response: false,
                reference_spl_db: 85.0,
                filter: FilterSpec::HighPass {
                    alignment: FilterAlignment::Bw3,
                    fc_hz: 2200.0,
                },
                gain_trim_db: 0.0,
                polarity: SynthPol::Normal,
                delay_s: 0.0,
            },
        ],
    };
    let s_ir = synthesize_ir(48_000, 16_384, 512, true, |f| {
        bw3_spk.eval_sum(&["woofer", "tweeter"], None, f)
    });
    let n_ir = synthesize_ir(48_000, 16_384, 512, true, |f| {
        bw3_spk.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
    });
    let sid = import_wav_for(
        &store_bw3,
        &root,
        "bw3_sum.wav",
        &s_ir,
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
    );
    let nid = import_wav_for(
        &store_bw3,
        &root,
        "bw3_null.wav",
        &n_ir,
        MeasurementKind::NullReverse,
        vec!["woofer", "tweeter"],
        Some("X1"),
        Some("tweeter"),
    );
    let nt = evaluate_null_test(&store_bw3, &nid, Some(&sid), AuthorKind::Mcp).unwrap();
    assert!(nt.quadrature_expected);
    assert_eq!(nt.meets_target, Some(true), "BW3 N≈S must pass without false shallow_null: {nt:?}");

    // 2. 3-way pairwise selection (X1 woofer/mid aligned, X2 mid/tweeter misaligned by 30°)
    let mut p3 = project_2way("LR4", 20.0, 5.0);
    p3.speaker.ways = vec!["woofer".into(), "mid".into(), "tweeter".into()];
    p3.drivers.insert(
        "mid".into(),
        DriverSpec {
            model: "M".into(),
            role: None,
            library: None,
            nominal_impedance_ohm: Some(8.0),
            datasheet: None,
            baffle_position_mm: Some(Point2Mm { x: 105.0, y: 200.0 }),
            acoustic_depth_mm: Some(12.0),
            units: BTreeMap::new(),
        },
    );
    p3.crossovers = vec![
        CrossoverPoint {
            id: "X1".into(),
            between: ["woofer".into(), "mid".into()],
            target_hz: 400.0,
            tolerance_oct: 0.2,
            alignment_intent: Some("LR4".into()),
            min_null_depth_db: 20.0,
        },
        CrossoverPoint {
            id: "X2".into(),
            between: ["mid".into(), "tweeter".into()],
            target_hz: 3000.0,
            tolerance_oct: 0.2,
            alignment_intent: Some("LR4".into()),
            min_null_depth_db: 20.0,
        },
    ];
    let store3 = XoProjectStore::init(&root, "three-way", p3, None, None, AuthorKind::Mcp)
        .unwrap()
        .value;

    let spk3 = GoldenScenarios::three_way_misaligned();
    let s_hi = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk3.eval_sum(&["mid", "tweeter"], None, f)
    });
    let n_hi = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk3.eval_sum(&["mid", "tweeter"], Some("tweeter"), f)
    });
    let s_hi_id = import_wav_for(
        &store3,
        &root,
        "x2_pair.wav",
        &s_hi,
        MeasurementKind::PairSum,
        vec!["mid", "tweeter"],
        Some("X2"),
        None,
    );
    let n_hi_id = import_wav_for(
        &store3,
        &root,
        "x2_null.wav",
        &n_hi,
        MeasurementKind::NullReverse,
        vec!["mid", "tweeter"],
        Some("X2"),
        Some("tweeter"),
    );
    let nt_x2 = evaluate_null_test(&store3, &n_hi_id, Some(&s_hi_id), AuthorKind::Mcp).unwrap();
    let exp_30 = theoretical_null_depth_db(1.0, 30.0);
    assert!(
        (nt_x2.null_depth_db - exp_30).abs() <= 0.6,
        "3-way X2 misaligned null={:.2} dB vs {:.2} dB",
        nt_x2.null_depth_db,
        exp_30
    );
    assert_eq!(nt_x2.meets_target, Some(false));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn timing_fit_recovers_synthetic_tau_within_0_01_ms_resolves_prior_and_detects_drift() {
    let root = temp_dir("timing_fit");
    // True relative delay of tweeter relative to woofer: tau = +0.055 ms (18.9 mm recessed tweeter)
    // Wait: set woofer depth=3.0 mm, tweeter depth=21.9 mm => geometric prior ≈ +0.055 ms!
    let true_tau_ms = 0.055_f64;
    let store = XoProjectStore::init(
        &root,
        "x6-tfit",
        project_2way("LR4", 3.0, 21.9),
        None,
        None,
        AuthorKind::Mcp,
    )
    .unwrap()
    .value;

    let mut spk = GoldenScenarios::lr4_aligned();
    spk.ways[0].delay_s = 0.0;
    spk.ways[1].delay_s = true_tau_ms * 1e-3;

    // Synthesize PEAK-ALIGNED (no timing ref, D1!) solo, sum, and null IRs!
    let ir_w = synthesize_ir(48_000, 16_384, 512, true, |f| spk.eval_solo("woofer", f));
    let ir_t = synthesize_ir(48_000, 16_384, 512, true, |f| spk.eval_solo("tweeter", f));
    let ir_s = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk.eval_sum(&["woofer", "tweeter"], None, f)
    });
    let ir_n = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
    });

    let id_w = import_wav_for(
        &store,
        &root,
        "w_solo.wav",
        &ir_w,
        MeasurementKind::DriverSolo,
        vec!["woofer"],
        None,
        None,
    );
    let id_t = import_wav_for(
        &store,
        &root,
        "t_solo.wav",
        &ir_t,
        MeasurementKind::DriverSolo,
        vec!["tweeter"],
        None,
        None,
    );

    // 1. Before importing S/N, evaluate_crossover degrades gracefully (timing_basis = None)
    let eval_no_ref = evaluate_crossover(&store, Side::Left, "S0001", "X1", "P1", AuthorKind::Mcp).unwrap();
    assert_eq!(eval_no_ref.summary.timing_basis, TimingBasis::None);
    assert!(eval_no_ref.summary.phase_diff_at_xo_deg.is_none());
    assert!(
        (eval_no_ref.summary.acoustic_xo_hz - 2200.0).abs() < 80.0,
        "xo={}",
        eval_no_ref.summary.acoustic_xo_hz
    );

    // 2. Import S & N and run evaluate_crossover -> timing_fit recovers true_tau_ms within 0.01 ms!
    let id_s = import_wav_for(
        &store,
        &root,
        "sum.wav",
        &ir_s,
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
    );
    let id_n = import_wav_for(
        &store,
        &root,
        "null.wav",
        &ir_n,
        MeasurementKind::NullReverse,
        vec!["woofer", "tweeter"],
        Some("X1"),
        Some("tweeter"),
    );

    let eval_fit = evaluate_crossover(&store, Side::Left, "S0001", "X1", "P1", AuthorKind::Mcp).unwrap();
    assert_eq!(eval_fit.summary.timing_basis, TimingBasis::Estimated);
    let fit = eval_fit.timing_fit.as_ref().expect("expected timing_fit result");
    assert!(
        (fit.tau_ms - true_tau_ms).abs() <= 0.01,
        "fitted tau_ms={:.4} vs true {:.4} ms (residual={:.2} dB)",
        fit.tau_ms,
        true_tau_ms,
        fit.residual_rms_db
    );
    assert!(!fit.ambiguous);
    assert!(eval_fit.summary.phase_diff_at_xo_deg.is_some());
    assert!(eval_fit.summary.summation_error_rms_db.unwrap() < 0.5);

    // 3. Verify tau stability tracking detects position_drift when mic/speaker shifts by 0.04 ms (> 0.02 ms)
    let _ = compute_and_store_digest(&store, &id_w, false, AuthorKind::Mcp).unwrap();
    let _ = compute_and_store_digest(&store, &id_t, false, AuthorKind::Mcp).unwrap();
    let _ = compute_and_store_digest(&store, &id_s, false, AuthorKind::Mcp).unwrap();
    let _ = compute_and_store_digest(&store, &id_n, false, AuthorKind::Mcp).unwrap();

    let mut spk_moved = spk.clone();
    spk_moved.ways[1].delay_s = (true_tau_ms + 0.045) * 1e-3;
    let ir_s2 = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_moved.eval_sum(&["woofer", "tweeter"], None, f)
    });
    let ir_n2 = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_moved.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
    });
    let id_s2 = import_wav_for(
        &store,
        &root,
        "sum_moved.wav",
        &ir_s2,
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
    );
    let id_n2 = import_wav_for(
        &store,
        &root,
        "null_moved.wav",
        &ir_n2,
        MeasurementKind::NullReverse,
        vec!["woofer", "tweeter"],
        Some("X1"),
        Some("tweeter"),
    );
    let _ = compute_and_store_digest(&store, &id_s2, false, AuthorKind::Mcp).unwrap();
    let _ = compute_and_store_digest(&store, &id_n2, false, AuthorKind::Mcp).unwrap();

    let cw = load_curves(&store, &id_w).unwrap();
    let ct = load_curves(&store, &id_t).unwrap();
    let cs2 = load_curves(&store, &id_s2).unwrap();
    let cn2 = load_curves(&store, &id_n2).unwrap();
    let proj = store.load_project().unwrap();
    let prior = geometric_prior_delay_s(&proj, "woofer", "tweeter", "P1");
    let mut fit2 = fit_relative_delay(&cw, &ct, &cs2, Some(&cn2), Polarity::Normal, 2200.0, 0.001, prior).unwrap();
    record_timing_fit(&store, Side::Left, "X1", "P1", "S0001", &mut fit2).unwrap();
    assert!(
        fit2.position_drift_detected,
        "expected position_drift_detected for 0.045 ms jump: {fit2:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
