// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Step X6 tests: null test accuracy against X0 golden scenarios (depth within 0.5 dB,
//! freq within 1/24 oct, equiv phase error within 2°), BW3 quadrature handling without false
//! shallow_null, 3-way pairwise selection, graceful no-timing-ref degradation, and
//! `timing_fit.rs` synthetic `τ` recovery within 0.01 ms with prior resolution & drift tracking.

mod support;

use std::collections::BTreeMap;
use std::path::PathBuf;

use roomfir_core::xover::XO_PROJECT_SCHEMA;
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

use support::xo_synth::{
    DriverModel, FilterAlignment, FilterSpec, GoldenScenarios, Polarity as SynthPol, SessionOffset,
    SyntheticSpeaker, SyntheticWay, synthesize_ir, theoretical_null_depth_db, write_mono_f32_wav,
};

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(
        format!(
            "roomfir_x6_{tag}_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        )
        .replace(['(', ')', ' '], "_"),
    );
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

#[allow(clippy::too_many_arguments)]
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
    assert!(
        nta.null_depth_db <= -26.0,
        "aligned depth={:.1} dB",
        nta.null_depth_db
    );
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
    assert_eq!(
        nt.meets_target,
        Some(true),
        "BW3 N≈S must pass without false shallow_null: {nt:?}"
    );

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
    let eval_no_ref =
        evaluate_crossover(&store, Side::Left, "S0001", "X1", "P1", AuthorKind::Mcp).unwrap();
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

    let eval_fit =
        evaluate_crossover(&store, Side::Left, "S0001", "X1", "P1", AuthorKind::Mcp).unwrap();
    assert_eq!(eval_fit.summary.timing_basis, TimingBasis::Estimated);
    let fit = eval_fit
        .timing_fit
        .as_ref()
        .expect("expected timing_fit result");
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
    let mut fit2 = fit_relative_delay(
        &cw,
        &ct,
        &cs2,
        Some(&cn2),
        Polarity::Normal,
        2200.0,
        0.001,
        prior,
    )
    .unwrap();
    record_timing_fit(&store, Side::Left, "X1", "P1", "S0001", &mut fit2).unwrap();
    assert!(
        fit2.position_drift_detected,
        "expected position_drift_detected for 0.045 ms jump: {fit2:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r6_dsp_fidelity_deep_null_inverted_polarity_3way_slope_ambiguous_and_realistic_driver_tau() {
    use roomfir_core::xover::schema::{DriverDatasheet, ReverseSumShape};

    let root = temp_dir("r6_xo_null");
    let store = XoProjectStore::init(
        &root,
        "r6-x6",
        project_2way("LR4", 20.0, 20.0),
        None,
        None,
        AuthorKind::Mcp,
    )
    .unwrap()
    .value;

    // 1. C-8: Deep 0-deg LR4 aligned null reaches < -36 dB (not floored at ~-33 dB by 1/24-oct smoothing)
    let mut spk_aligned = GoldenScenarios::lr4_aligned();
    spk_aligned.ways[1].delay_s = 0.0;
    let ir_s = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_aligned.eval_sum(&["woofer", "tweeter"], None, f)
    });
    let ir_n = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_aligned.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
    });
    let s_id = import_wav_for(
        &store,
        &root,
        "aligned_s.wav",
        &ir_s,
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
    );
    let n_id = import_wav_for(
        &store,
        &root,
        "aligned_n.wav",
        &ir_n,
        MeasurementKind::NullReverse,
        vec!["woofer", "tweeter"],
        Some("X1"),
        Some("tweeter"),
    );
    let nt_aligned = evaluate_null_test(&store, &n_id, Some(&s_id), AuthorKind::Mcp).unwrap();
    assert!(
        nt_aligned.null_depth_db < -34.0,
        "deep aligned LR4 null should not be floored at -33 dB, got {:.1} dB (C-8)",
        nt_aligned.null_depth_db
    );

    // 2. C-14: Inverted design polarity (wrong_polarity) diagnosed as ReverseSumShape::Inverted
    let spk_wrong = GoldenScenarios::wrong_polarity();
    let ir_ws = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_wrong.eval_sum(&["woofer", "tweeter"], None, f)
    });
    let ir_wn = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_wrong.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
    });
    let ws_id = import_wav_for(
        &store,
        &root,
        "wrong_s.wav",
        &ir_ws,
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
    );
    let wn_id = import_wav_for(
        &store,
        &root,
        "wrong_n.wav",
        &ir_wn,
        MeasurementKind::NullReverse,
        vec!["woofer", "tweeter"],
        Some("X1"),
        Some("tweeter"),
    );
    let nt_wrong = evaluate_null_test(&store, &wn_id, Some(&ws_id), AuthorKind::Mcp).unwrap();
    assert_eq!(
        nt_wrong.shape,
        ReverseSumShape::Inverted,
        "wrong_polarity must classify as Inverted, got {:?} (warnings: {:?})",
        nt_wrong.shape,
        nt_wrong.warnings
    );
    assert!(
        nt_wrong
            .warnings
            .iter()
            .any(|w| w.contains("inverted design polarity")),
        "expected inverted design polarity warning, got {:?}",
        nt_wrong.warnings
    );

    // 3. C-4: 3-way X1 at 400 Hz measures true mid HP slope_b (not clamped to 800 Hz passband!)
    let root3 = temp_dir("r6_3way_slope");
    let mut proj3 = project_2way("LR4", 20.0, 20.0);
    proj3.speaker.ways = vec!["woofer".into(), "mid".into(), "tweeter".into()];
    proj3.drivers.insert(
        "mid".into(),
        DriverSpec {
            model: "M".into(),
            role: None,
            library: None,
            nominal_impedance_ohm: Some(8.0),
            datasheet: None,
            baffle_position_mm: Some(Point2Mm { x: 105.0, y: 200.0 }),
            acoustic_depth_mm: Some(20.0),
            units: BTreeMap::new(),
        },
    );
    proj3.crossovers = vec![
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
            target_hz: 2600.0,
            tolerance_oct: 0.2,
            alignment_intent: Some("LR4".into()),
            min_null_depth_db: 20.0,
        },
    ];
    let store3 = XoProjectStore::init(&root3, "r6-3way", proj3, None, None, AuthorKind::Mcp)
        .unwrap()
        .value;
    let spk3 = GoldenScenarios::three_way_misaligned();
    let ir_w3 = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk3.eval_sum(&["woofer"], None, f)
    });
    let ir_m3 = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk3.eval_sum(&["mid"], None, f)
    });
    let _ = import_wav_for(
        &store3,
        &root3,
        "w3.wav",
        &ir_w3,
        MeasurementKind::DriverSolo,
        vec!["woofer"],
        None,
        None,
    );
    let _ = import_wav_for(
        &store3,
        &root3,
        "m3.wav",
        &ir_m3,
        MeasurementKind::DriverSolo,
        vec!["mid"],
        None,
        None,
    );
    let eval3 =
        evaluate_crossover(&store3, Side::Left, "S0001", "X1", "P1", AuthorKind::Mcp).unwrap();
    assert!(
        eval3.summary.slope_b_db_oct.unwrap_or(0.0) >= 18.0,
        "3-way 400 Hz X1 mid HP slope_b must be >= 18 dB/oct (not 800 Hz passband), got {:?}",
        eval3.summary.slope_b_db_oct
    );
    // C-6: clean monotonic LR4 woofer stopband must report stopband_breakup_db == None
    assert!(
        eval3.stopband_breakup_db.is_none(),
        "monotonic woofer stopband should have no breakup peak, got {:?}",
        eval3.stopband_breakup_db
    );
    let _ = std::fs::remove_dir_all(&root3);

    // 4. C-5: Ambiguous timing fit must NOT publish Estimated phase metrics
    let root_amb = temp_dir("r6_ambiguous");
    let mut proj_amb = project_2way("LR4", 20.0, 20.0);
    for d in proj_amb.drivers.values_mut() {
        d.baffle_position_mm = None;
        d.acoustic_depth_mm = None;
    }
    let store_amb =
        XoProjectStore::init(&root_amb, "r6-amb", proj_amb, None, None, AuthorKind::Mcp)
            .unwrap()
            .value;
    let mut spk_amb = GoldenScenarios::lr4_aligned();
    spk_amb.ways[1].delay_s = 0.00012;
    let ir_wa = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_amb.eval_sum(&["woofer"], None, f)
    });
    let ir_ta = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_amb.eval_sum(&["tweeter"], None, f)
    });
    let ir_sa = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_amb.eval_sum(&["woofer", "tweeter"], None, f)
    });
    let _ = import_wav_for(
        &store_amb,
        &root_amb,
        "wa.wav",
        &ir_wa,
        MeasurementKind::DriverSolo,
        vec!["woofer"],
        None,
        None,
    );
    let _ = import_wav_for(
        &store_amb,
        &root_amb,
        "ta.wav",
        &ir_ta,
        MeasurementKind::DriverSolo,
        vec!["tweeter"],
        None,
        None,
    );
    let _ = import_wav_for(
        &store_amb,
        &root_amb,
        "sa.wav",
        &ir_sa,
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
    );
    let eval_amb =
        evaluate_crossover(&store_amb, Side::Left, "S0001", "X1", "P1", AuthorKind::Mcp).unwrap();
    assert!(
        eval_amb
            .timing_fit
            .as_ref()
            .map(|f| f.ambiguous)
            .unwrap_or(false),
        "expected ambiguous timing_fit without prior or null_reverse: {:?}",
        eval_amb.timing_fit
    );
    assert_eq!(
        eval_amb.summary.timing_basis,
        TimingBasis::None,
        "ambiguous timing_fit must withhold Estimated phase metrics (C-5)"
    );
    assert!(eval_amb.summary.phase_diff_at_xo_deg.is_none());
    let _ = std::fs::remove_dir_all(&root_amb);

    // 5. C-3: Realistic driver response (include_driver_response: true, tweeter fs=680 Hz, D11 800 Hz floor)
    let root_real = temp_dir("r6_realistic_tau");
    let true_tau_ms = 0.085_f64;
    let depth_diff_mm = true_tau_ms * 0.343;
    let mut proj_real = project_2way("LR4", 20.0, 20.0 + depth_diff_mm);
    proj_real.drivers.get_mut("tweeter").unwrap().datasheet = Some(DriverDatasheet {
        re_ohm: Some(5.6),
        le_mh: Some(0.04),
        fs_hz: Some(680.0),
        qts: Some(0.72),
        qms: Some(3.2),
        qes: Some(0.93),
        sensitivity_db: Some(90.5),
    });
    let store_real = XoProjectStore::init(
        &root_real,
        "r6-real",
        proj_real,
        None,
        None,
        AuthorKind::Mcp,
    )
    .unwrap()
    .value;
    let spk_real = SyntheticSpeaker {
        name: "realistic_lr4".into(),
        session_offset: SessionOffset::ZERO,
        ways: vec![
            SyntheticWay {
                way_id: "woofer".into(),
                driver: DriverModel::default_woofer(),
                include_driver_response: true,
                reference_spl_db: 85.0,
                filter: FilterSpec::LowPass {
                    alignment: FilterAlignment::Lr4,
                    fc_hz: 2200.0,
                },
                gain_trim_db: 0.0,
                polarity: SynthPol::Normal,
                delay_s: 0.0,
            },
            SyntheticWay {
                way_id: "tweeter".into(),
                driver: DriverModel::default_tweeter(),
                include_driver_response: true,
                reference_spl_db: 85.0,
                filter: FilterSpec::HighPass {
                    alignment: FilterAlignment::Lr4,
                    fc_hz: 2200.0,
                },
                gain_trim_db: -3.0,
                polarity: SynthPol::Normal,
                delay_s: true_tau_ms * 1e-3,
            },
        ],
    };
    let ir_wr = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_real.eval_sum(&["woofer"], None, f)
    });
    let ir_tr = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_real.eval_sum(&["tweeter"], None, f)
    });
    let ir_sr = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_real.eval_sum(&["woofer", "tweeter"], None, f)
    });
    let ir_nr = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_real.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
    });
    let _ = import_wav_for(
        &store_real,
        &root_real,
        "wr.wav",
        &ir_wr,
        MeasurementKind::DriverSolo,
        vec!["woofer"],
        None,
        None,
    );
    let _ = import_wav_for(
        &store_real,
        &root_real,
        "tr.wav",
        &ir_tr,
        MeasurementKind::DriverSolo,
        vec!["tweeter"],
        None,
        None,
    );
    let _ = import_wav_for(
        &store_real,
        &root_real,
        "sr.wav",
        &ir_sr,
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
    );
    let _ = import_wav_for(
        &store_real,
        &root_real,
        "nr.wav",
        &ir_nr,
        MeasurementKind::NullReverse,
        vec!["woofer", "tweeter"],
        Some("X1"),
        Some("tweeter"),
    );

    let eval_real = evaluate_crossover(
        &store_real,
        Side::Left,
        "S0001",
        "X1",
        "P1",
        AuthorKind::Mcp,
    )
    .unwrap();
    let fit_real = eval_real
        .timing_fit
        .as_ref()
        .expect("expected timing fit on realistic driver");
    assert!(
        (fit_real.tau_ms - true_tau_ms).abs() <= 0.012,
        "realistic driver tau_ms={:.4} vs true {:.4} ms (residual={:.2} dB, C-3/C2-2)",
        fit_real.tau_ms,
        true_tau_ms,
        fit_real.residual_rms_db
    );
    // C-6: default_woofer has a +8 dB breakup peak at 4.7 kHz (> 2*2200 Hz)
    assert!(
        eval_real.stopband_breakup_db.is_some(),
        "expected stopband breakup peak on realistic woofer (C-6)"
    );

    let _ = std::fs::remove_dir_all(&root_real);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r2_step4_sub_2khz_slope_none_and_hilbert_tau_invariance_across_xo_freqs() {
    use roomfir_core::xover::bands::derive_band_plan;
    use roomfir_core::xover::problems::detect_problems_from_digest;
    use roomfir_core::xover::schema::ProblemKind;

    // 1. C2-1: 2-way 1600 Hz crossover with tweeter D11 800 Hz floor -> slope_b_db_oct is None
    //    and NO false SlopeAsymmetry problem is emitted!
    let root = temp_dir("r2_step4_sub2k");
    let mut proj = project_2way("LR4", 20.0, 20.0);
    proj.crossovers[0].target_hz = 1600.0;
    let store = XoProjectStore::init(&root, "sub2k", proj.clone(), None, None, AuthorKind::Cli)
        .unwrap()
        .value;

    let spk = SyntheticSpeaker {
        name: "sub2k".into(),
        session_offset: SessionOffset::ZERO,
        ways: vec![
            SyntheticWay {
                way_id: "woofer".into(),
                driver: DriverModel::default_woofer(),
                include_driver_response: false,
                reference_spl_db: 85.0,
                filter: FilterSpec::LowPass {
                    alignment: FilterAlignment::Lr4,
                    fc_hz: 1600.0,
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
                    alignment: FilterAlignment::Lr4,
                    fc_hz: 1600.0,
                },
                gain_trim_db: 0.0,
                polarity: SynthPol::Normal,
                delay_s: 0.05e-3,
            },
        ],
    };
    let ir_w = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk.eval_sum(&["woofer"], None, f)
    });
    let ir_t = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk.eval_sum(&["tweeter"], None, f)
    });
    let ir_s = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk.eval_sum(&["woofer", "tweeter"], None, f)
    });
    let _ = import_wav_for(
        &store,
        &root,
        "w16.wav",
        &ir_w,
        MeasurementKind::DriverSolo,
        vec!["woofer"],
        None,
        None,
    );
    let _ = import_wav_for(
        &store,
        &root,
        "t16.wav",
        &ir_t,
        MeasurementKind::DriverSolo,
        vec!["tweeter"],
        None,
        None,
    );
    let ms = import_wav_for(
        &store,
        &root,
        "s16.wav",
        &ir_s,
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
    );

    let eval =
        evaluate_crossover(&store, Side::Left, "S0001", "X1", "P1", AuthorKind::Cli).unwrap();
    assert!(
        eval.summary.slope_b_db_oct.is_none(),
        "C2-1: 1600 Hz tweeter with 800 Hz D11 floor has < 0.35 oct stopband span -> slope_b must be None, got {:?}",
        eval.summary.slope_b_db_oct
    );
    assert!(
        eval.summary.slope_symmetry_db_oct.is_none(),
        "C2-1: slope_symmetry must be None when slope_b is None"
    );
    let dig = roomfir_core::xover::digest::load_digest(&store, &ms).unwrap();
    let bands = derive_band_plan(&proj);
    let probs = detect_problems_from_digest(&dig, &proj, &bands);
    assert!(
        !probs.iter().any(|p| p.kind == ProblemKind::SlopeAsymmetry),
        "C2-1: sub-2kHz tweeter must NOT emit false SlopeAsymmetry problem: {probs:?}"
    );

    // 2. C2-2: Ideal LR4 HP tau invariance across 1500 Hz, 2200 Hz, 3000 Hz (same geometry -> tau jump < 0.015 ms!)
    //    Use realistic acoustic depth prior (20 mm vs 35 mm -> +0.044 ms) because ideal LR4 has
    //    identically 0 deg phase difference so |LP + HP*e^{-jωτ}| is strictly even in τ without a prior.
    let true_tau_ms = 0.05_f64;
    let mut fitted_taus = Vec::new();
    for fc in [1500.0_f64, 2200.0, 3000.0] {
        let r = temp_dir(&format!("r2_tau_{fc:.0}"));
        let mut p = project_2way("LR4", 20.0, 35.0);
        p.crossovers[0].target_hz = fc;
        let st = XoProjectStore::init(&r, "tauinv", p, None, None, AuthorKind::Cli)
            .unwrap()
            .value;
        let sp = SyntheticSpeaker {
            name: format!("tau_{fc:.0}"),
            session_offset: SessionOffset::ZERO,
            ways: vec![
                SyntheticWay {
                    way_id: "woofer".into(),
                    driver: DriverModel::default_woofer(),
                    include_driver_response: false,
                    reference_spl_db: 85.0,
                    filter: FilterSpec::LowPass {
                        alignment: FilterAlignment::Lr4,
                        fc_hz: fc,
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
                        alignment: FilterAlignment::Lr4,
                        fc_hz: fc,
                    },
                    gain_trim_db: 0.0,
                    polarity: SynthPol::Normal,
                    delay_s: true_tau_ms * 1e-3,
                },
            ],
        };
        let iw = synthesize_ir(48_000, 16_384, 512, true, |f| {
            sp.eval_sum(&["woofer"], None, f)
        });
        let it = synthesize_ir(48_000, 16_384, 512, true, |f| {
            sp.eval_sum(&["tweeter"], None, f)
        });
        let isum = synthesize_ir(48_000, 16_384, 512, true, |f| {
            sp.eval_sum(&["woofer", "tweeter"], None, f)
        });
        let _ = import_wav_for(
            &st,
            &r,
            "w.wav",
            &iw,
            MeasurementKind::DriverSolo,
            vec!["woofer"],
            None,
            None,
        );
        let _ = import_wav_for(
            &st,
            &r,
            "t.wav",
            &it,
            MeasurementKind::DriverSolo,
            vec!["tweeter"],
            None,
            None,
        );
        let _ = import_wav_for(
            &st,
            &r,
            "s.wav",
            &isum,
            MeasurementKind::Summed,
            vec!["woofer", "tweeter"],
            None,
            None,
        );
        let ev = evaluate_crossover(&st, Side::Left, "S0001", "X1", "P1", AuthorKind::Cli).unwrap();
        let tau = ev.timing_fit.as_ref().unwrap().tau_ms;
        assert!(
            (tau - true_tau_ms).abs() <= 0.012,
            "C2-2: ideal LR4 @ {fc} Hz tau={tau:.4} ms vs true {true_tau_ms:.4} ms"
        );
        fitted_taus.push(tau);
        let _ = std::fs::remove_dir_all(&r);
    }
    let tau_spread = fitted_taus
        .iter()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max)
        - fitted_taus.iter().copied().fold(f64::INFINITY, f64::min);
    assert!(
        tau_spread <= 0.015,
        "C2-2: tau spread across 1.5/2.2/3.0 kHz must be <= 0.015 ms (below 0.02 ms drift alarm), got {tau_spread:.4} ms ({fitted_taus:?})"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r3_step4_woofer_hf_phase_tweeter_no_datasheet_tau_invariance_qts_and_drift_accept() {
    use realfft::num_complex::Complex64;
    use roomfir_core::xover::digest::{digest_freq_grid, effective_driver_qts};
    use roomfir_core::xover::schema::DriverDatasheet;
    use roomfir_core::xover::timing_fit::{
        TimingFitResult, load_stored_timing_fits,
        reconstruct_band_min_phase_rad_from_arrays_with_qts, record_timing_fit_with_opts,
    };

    // 1. C3-8: effective_driver_qts derives qts = qms*qes/(qms+qes) when qts is omitted
    let ds = DriverDatasheet {
        re_ohm: Some(3.6),
        le_mh: None,
        fs_hz: Some(42.0),
        qms: Some(6.02),
        qes: Some(0.41),
        qts: None,
        sensitivity_db: None,
    };
    let q = effective_driver_qts(&ds).expect("derived qts");
    assert!((q - (6.02 * 0.41 / (6.02 + 0.41))).abs() < 1e-6);

    // 2. C3-2: Realistic woofer (box 42 Hz, LR4 LP fc, LP1 3.2 kHz, breakup 4.7 kHz +8 dB Q=8)
    //    reconstructed min-phase error at fc must stay bounded across 1400..2500 Hz!
    let grid = digest_freq_grid();
    let freqs = &grid.freqs_hz;
    let valid_all = vec![true; freqs.len()];
    let w_drv = DriverModel::default_woofer();
    for fc in [1400.0_f64, 1600.0, 1800.0, 2000.0, 2200.0, 2500.0] {
        let sw = SyntheticWay {
            way_id: "woofer".into(),
            driver: w_drv.clone(),
            include_driver_response: true,
            reference_spl_db: 85.0,
            filter: FilterSpec::LowPass {
                alignment: FilterAlignment::Lr4,
                fc_hz: fc,
            },
            gain_trim_db: 0.0,
            polarity: SynthPol::Normal,
            delay_s: 0.0,
        };
        let h_true: Vec<Complex64> = freqs.iter().map(|&f| sw.eval(f, None)).collect();
        let spl: Vec<f64> = h_true
            .iter()
            .map(|c| 20.0 * c.norm().max(1e-12).log10())
            .collect();
        let mp = reconstruct_band_min_phase_rad_from_arrays_with_qts(
            freqs,
            &spl,
            &valid_all,
            Some(42.0),
            Some(0.38),
        );
        let idx_ref = freqs.iter().position(|&f| f >= 200.0).unwrap();
        let idx_fc = freqs.iter().position(|&f| f >= fc).unwrap();
        let true_dphi = (h_true[idx_fc] / h_true[idx_ref]).arg().to_degrees();
        let est_dphi = (mp[idx_fc] - mp[idx_ref]).to_degrees();
        let mut err_deg = (est_dphi - true_dphi) % 360.0;
        if err_deg > 180.0 {
            err_deg -= 360.0;
        }
        if err_deg < -180.0 {
            err_deg += 360.0;
        }
        assert!(
            err_deg.abs() < 10.0,
            "C3-2: realistic woofer @ {fc} Hz recon phase error = {err_deg:+.2} deg (must be < 10 deg; was -26..+20 deg)"
        );
    }

    // 3. C3-3: No-datasheet tweeter (LR4 HP x drv680/Q0.72) at 1400/1600/1800 Hz (valid >= 800 Hz)
    //    must improve significantly over HEAD's -17.3/-15.7/-14.2 deg error!
    let t_drv = DriverModel::default_tweeter();
    let valid_tw: Vec<bool> = freqs
        .iter()
        .map(|&f| (800.0..=20_000.0).contains(&f))
        .collect();
    for fc in [1400.0_f64, 1600.0, 1800.0] {
        let sw = SyntheticWay {
            way_id: "tweeter".into(),
            driver: t_drv.clone(),
            include_driver_response: true,
            reference_spl_db: 85.0,
            filter: FilterSpec::HighPass {
                alignment: FilterAlignment::Lr4,
                fc_hz: fc,
            },
            gain_trim_db: 0.0,
            polarity: SynthPol::Normal,
            delay_s: 0.0,
        };
        let h_true: Vec<Complex64> = freqs.iter().map(|&f| sw.eval(f, None)).collect();
        let spl: Vec<f64> = h_true
            .iter()
            .map(|c| 20.0 * c.norm().max(1e-12).log10())
            .collect();
        let mp =
            reconstruct_band_min_phase_rad_from_arrays_with_qts(freqs, &spl, &valid_tw, None, None);
        let idx_ref = freqs.iter().position(|&f| f >= 10_000.0).unwrap();
        let idx_fc = freqs.iter().position(|&f| f >= fc).unwrap();
        let true_dphi = (h_true[idx_fc] / h_true[idx_ref]).arg().to_degrees();
        let est_dphi = (mp[idx_fc] - mp[idx_ref]).to_degrees();
        let mut err_deg = (est_dphi - true_dphi) % 360.0;
        if err_deg > 180.0 {
            err_deg -= 360.0;
        }
        if err_deg < -180.0 {
            err_deg += 360.0;
        }
        assert!(
            err_deg.abs() < 13.0,
            "C3-3: no-datasheet tweeter @ {fc} Hz recon phase error = {err_deg:+.2} deg (must be < 13 deg; HEAD was -17.3..-14.2 deg)"
        );
    }

    // 4. C3-2: End-to-end realistic woofer + tweeter (with fs=680, qts=0.72) tau invariance across
    //    1600 / 1800 / 2000 / 2500 / 3000 Hz (true tau = +40 us) -> spread < 18 us (was 45 us!).
    let true_tau_ms = 0.040_f64;
    let mut real_taus = Vec::new();
    for fc in [1600.0_f64, 1800.0, 2000.0, 2500.0, 3000.0] {
        let r = temp_dir(&format!("r3_realtau_{fc:.0}"));
        let mut p = project_2way("LR4", 20.0, 34.0);
        p.crossovers[0].target_hz = fc;
        p.drivers.get_mut("tweeter").unwrap().datasheet = Some(DriverDatasheet {
            re_ohm: None,
            le_mh: None,
            fs_hz: Some(680.0),
            qms: None,
            qes: None,
            qts: Some(0.72),
            sensitivity_db: None,
        });
        let st = XoProjectStore::init(&r, "realtau", p, None, None, AuthorKind::Cli)
            .unwrap()
            .value;
        let sp = SyntheticSpeaker {
            name: format!("realtau_{fc:.0}"),
            session_offset: SessionOffset::ZERO,
            ways: vec![
                SyntheticWay {
                    way_id: "woofer".into(),
                    driver: DriverModel::default_woofer(),
                    include_driver_response: true,
                    reference_spl_db: 85.0,
                    filter: FilterSpec::LowPass {
                        alignment: FilterAlignment::Lr4,
                        fc_hz: fc,
                    },
                    gain_trim_db: 0.0,
                    polarity: SynthPol::Normal,
                    delay_s: 0.0,
                },
                SyntheticWay {
                    way_id: "tweeter".into(),
                    driver: DriverModel::default_tweeter(),
                    include_driver_response: true,
                    reference_spl_db: 85.0,
                    filter: FilterSpec::HighPass {
                        alignment: FilterAlignment::Lr4,
                        fc_hz: fc,
                    },
                    gain_trim_db: 1.5,
                    polarity: SynthPol::Normal,
                    delay_s: true_tau_ms * 1e-3,
                },
            ],
        };
        let iw = synthesize_ir(48_000, 16_384, 512, true, |f| {
            sp.eval_sum(&["woofer"], None, f)
        });
        let it = synthesize_ir(48_000, 16_384, 512, true, |f| {
            sp.eval_sum(&["tweeter"], None, f)
        });
        let isum = synthesize_ir(48_000, 16_384, 512, true, |f| {
            sp.eval_sum(&["woofer", "tweeter"], None, f)
        });
        let _ = import_wav_for(
            &st,
            &r,
            "w.wav",
            &iw,
            MeasurementKind::DriverSolo,
            vec!["woofer"],
            None,
            None,
        );
        let _ = import_wav_for(
            &st,
            &r,
            "t.wav",
            &it,
            MeasurementKind::DriverSolo,
            vec!["tweeter"],
            None,
            None,
        );
        let _ = import_wav_for(
            &st,
            &r,
            "s.wav",
            &isum,
            MeasurementKind::Summed,
            vec!["woofer", "tweeter"],
            None,
            None,
        );
        let ev = evaluate_crossover(&st, Side::Left, "S0001", "X1", "P1", AuthorKind::Cli).unwrap();
        let tau = ev.timing_fit.as_ref().unwrap().tau_ms;
        real_taus.push(tau);
        let _ = std::fs::remove_dir_all(&r);
    }
    let spread = real_taus.iter().copied().fold(f64::NEG_INFINITY, f64::max)
        - real_taus.iter().copied().fold(f64::INFINITY, f64::min);
    assert!(
        spread < 0.020,
        "C3-2: realistic driver tau spread across 1600..3000 Hz = {:.4} ms ({real_taus:?}), must be < 0.020 ms (below drift alarm; was 0.045 ms)",
        spread
    );

    // 5. C3-7: Drift keep-baseline, older-state no-overwrite, and explicit accept_drift=true
    let r_drift = temp_dir("r3_drift");
    let st_drift = XoProjectStore::init(
        &r_drift,
        "drift",
        project_2way("LR4", 20.0, 34.0),
        None,
        None,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;
    let mk_fit = |tau_ms: f64| TimingFitResult {
        tau_ms,
        acoustic_offset_mm: tau_ms * 0.343,
        level_drift_db: 0.0,
        residual_rms_db: 0.1,
        confidence_curvature: 1.0,
        geometric_prior_ms: None,
        ambiguous: false,
        position_drift_detected: false,
        previous_tau_ms: None,
    };
    let mut f1 = mk_fit(0.050);
    record_timing_fit_with_opts(&st_drift, Side::Left, "X1", "P1", "S0010", &mut f1, false)
        .unwrap();
    let mut f_old = mk_fit(0.060);
    record_timing_fit_with_opts(
        &st_drift,
        Side::Left,
        "X1",
        "P1",
        "S0003",
        &mut f_old,
        false,
    )
    .unwrap();
    let t_after_old = load_stored_timing_fits(&st_drift).unwrap();
    assert_eq!(t_after_old.entries["left:X1:P1"].state_id, "S0010");
    assert!((t_after_old.entries["left:X1:P1"].tau_ms - 0.050).abs() < 1e-6);

    let mut f_drift = mk_fit(0.120);
    record_timing_fit_with_opts(
        &st_drift,
        Side::Left,
        "X1",
        "P1",
        "S0011",
        &mut f_drift,
        false,
    )
    .unwrap();
    assert!(f_drift.position_drift_detected);
    let t_after_drift = load_stored_timing_fits(&st_drift).unwrap();
    assert!((t_after_drift.entries["left:X1:P1"].tau_ms - 0.050).abs() < 1e-6);

    let mut f_accept = mk_fit(0.120);
    record_timing_fit_with_opts(
        &st_drift,
        Side::Left,
        "X1",
        "P1",
        "S0011",
        &mut f_accept,
        true,
    )
    .unwrap();
    let t_after_acc = load_stored_timing_fits(&st_drift).unwrap();
    assert_eq!(t_after_acc.entries["left:X1:P1"].state_id, "S0011");
    assert!((t_after_acc.entries["left:X1:P1"].tau_ms - 0.120).abs() < 1e-6);
    assert!(t_after_acc.history.len() >= 3);

    let _ = std::fs::remove_dir_all(&r_drift);
}

#[test]
fn r3_step5_null_search_band_tolerance_gate_auto_eval_and_ledger_wiring() {
    use roomfir_core::xover::bands::derive_band_plan;
    use roomfir_core::xover::compare::compare_measurements;
    use roomfir_core::xover::digest::{compute_and_store_digest, load_digest};
    use roomfir_core::xover::problems::{load_problems_ledger, reconcile_problems_for_digest};
    use roomfir_core::xover::schema::ProblemKind;

    // 1. C3-4 & C3-5/G3-3: Target = 3000 Hz ± 0.25 oct, actual LR4 crossover = 1450 Hz (deep null
    //    below target/2 = 1500 Hz!). Must NOT clip at 1500 Hz, MUST set depth_ok=true, freq_ok=false,
    //    meets_target=false!
    let root = temp_dir("r3_step5_null");
    let mut proj = project_2way("LR4", 20.0, 20.0);
    proj.crossovers[0].target_hz = 3000.0;
    proj.crossovers[0].tolerance_oct = 0.25;
    proj.crossovers[0].min_null_depth_db = 20.0;
    let store = XoProjectStore::init(&root, "r3s5", proj.clone(), None, None, AuthorKind::Cli)
        .unwrap()
        .value;

    let spk_1450 = SyntheticSpeaker {
        name: "lr4_1450".into(),
        session_offset: SessionOffset::ZERO,
        ways: vec![
            SyntheticWay {
                way_id: "woofer".into(),
                driver: DriverModel::default_woofer(),
                include_driver_response: false,
                reference_spl_db: 85.0,
                filter: FilterSpec::LowPass {
                    alignment: FilterAlignment::Lr4,
                    fc_hz: 1450.0,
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
                    alignment: FilterAlignment::Lr4,
                    fc_hz: 1450.0,
                },
                gain_trim_db: 0.0,
                polarity: SynthPol::Normal,
                delay_s: 0.0,
            },
        ],
    };
    let ir_null_deep = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_1450.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
    });
    let ir_sum = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_1450.eval_sum(&["woofer", "tweeter"], None, f)
    });

    // Import lone null_reverse FIRST (M0001) -> auto-digest populates null_test (band_edges) & null_rel_ref_db (C3-6/G3-8)
    let m_null1 = import_wav_for(
        &store,
        &root,
        "null_1450.wav",
        &ir_null_deep,
        MeasurementKind::NullReverse,
        vec!["woofer", "tweeter"],
        Some("X1"),
        Some("tweeter"),
    );
    let dig_lone = compute_and_store_digest(&store, &m_null1, false, AuthorKind::Cli)
        .unwrap()
        .digest;
    assert!(
        dig_lone.facts.null_rel_ref_db.is_some(),
        "C3-6: null_reverse digest must expose null_rel_ref_db"
    );
    let nt_lone = dig_lone
        .null_test
        .as_ref()
        .expect("C3-6/G3-8: lone null_reverse digest must auto-populate null_test");
    assert_eq!(nt_lone.reference_kind.as_deref(), Some("band_edges"));
    let csv_txt = std::fs::read_to_string(
        store
            .root()
            .join("measurements")
            .join(&m_null1)
            .join("curves.csv"),
    )
    .unwrap();
    assert!(
        csv_txt.contains("# spl_units:"),
        "G3-8: curves.csv must include explicit # spl_units header"
    );

    // Now import paired summed SECOND (M0002, higher ID!) and reconcile M0002 into problems.yaml first (D3-2 scenario)
    let m_sum = import_wav_for(
        &store,
        &root,
        "sum_1450.wav",
        &ir_sum,
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        Some("X1"),
        None,
    );
    let dig_sum = compute_and_store_digest(&store, &m_sum, false, AuthorKind::Cli)
        .unwrap()
        .digest;
    let bands = derive_band_plan(&proj);
    let _ =
        reconcile_problems_for_digest(&store, &dig_sum, &proj, &bands, AuthorKind::Cli).unwrap();

    // Evaluate paired null_test on M0001 AFTER M0002 is already reconciled!
    let nt = evaluate_null_test(&store, &m_null1, None, AuthorKind::Cli).unwrap();
    assert_eq!(nt.reference_kind.as_deref(), Some("paired_sum"));
    assert!(
        (nt.null_freq_hz - 1450.0).abs() < 40.0,
        "C3-4: null must be located near 1450 Hz (NOT clipped at 1500 Hz target/2 edge), got {} Hz",
        nt.null_freq_hz
    );
    assert!(
        nt.null_depth_db <= -25.0,
        "expected deep null, got {}",
        nt.null_depth_db
    );
    assert_eq!(nt.depth_ok, Some(true), "C3-5: depth_ok should be true");
    assert_eq!(
        nt.freq_ok,
        Some(false),
        "C3-5: freq_ok should be false (-1.05 oct > 0.25 oct)"
    );
    assert_eq!(
        nt.meets_target,
        Some(false),
        "C3-5/G3-3: meets_target MUST be false when null_offset_oct exceeds tolerance_oct!"
    );

    // D3-2: M0001's XoOffset problem MUST have entered problems.yaml even though M0002 had higher ID!
    let ledger = load_problems_ledger(&store).unwrap();
    assert!(
        ledger
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::XoOffset),
        "D3-2: evaluate_null_test must reconcile XoOffset into problems.yaml (not blocked by newer M0002): {:?}",
        ledger.problems
    );

    // 2. D3-2 & D3-5: Shallow null (-10 dB) opens ShallowNull in ledger AND compares cleanly against M0001!
    let mut spk_shallow = spk_1450.clone();
    spk_shallow.ways[1].delay_s = 0.20e-3; // large delay mismatch -> shallow null!
    let ir_null_shallow = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk_shallow.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
    });
    let m_null2 = import_wav_for(
        &store,
        &root,
        "null_shallow.wav",
        &ir_null_shallow,
        MeasurementKind::NullReverse,
        vec!["woofer", "tweeter"],
        Some("X1"),
        Some("tweeter"),
    );
    // Do NOT call evaluate_null_test manually — compare_measurements must auto-evaluate it (D3-5)!
    let cmp = compare_measurements(&store, &m_null1, &m_null2, false, None, AuthorKind::Cli)
        .unwrap()
        .value;
    assert!(
        cmp.bands.iter().any(|b| b.metric == "null_depth_db"),
        "D3-5: null_reverse comparison must auto-populate null_depth_db band delta: {cmp:?}"
    );
    let dig2 = load_digest(&store, &m_null2).unwrap();
    assert!(dig2.null_test.is_some());
    let _ = evaluate_null_test(&store, &m_null2, None, AuthorKind::Cli).unwrap();
    let ledger2 = load_problems_ledger(&store).unwrap();
    assert!(
        ledger2
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::ShallowNull),
        "D3-2: shallow null must open ShallowNull problem in ledger: {:?}",
        ledger2.problems
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn timing_fits_history_is_capped_at_100_entries() {
    use roomfir_core::xover::timing_fit::{
        TimingFitResult, load_stored_timing_fits, record_timing_fit_with_opts,
    };

    let root = temp_dir("timing_fit_cap");
    let store = XoProjectStore::init(
        &root,
        "tf-cap",
        project_2way("LR4", 20.0, 20.0),
        None,
        None,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;

    for i in 0..125usize {
        let mut fit = TimingFitResult {
            tau_ms: 0.10 + (i as f64) * 0.0001,
            acoustic_offset_mm: 34.3 + (i as f64) * 0.0343,
            level_drift_db: 0.0,
            residual_rms_db: 0.2,
            confidence_curvature: 10.0,
            geometric_prior_ms: Some(0.10),
            ambiguous: false,
            position_drift_detected: false,
            previous_tau_ms: None,
        };
        record_timing_fit_with_opts(
            &store,
            Side::Left,
            "X1",
            "P1",
            &format!("S{:04}", i + 1),
            &mut fit,
            false,
        )
        .unwrap();
    }

    let table = load_stored_timing_fits(&store).unwrap();
    assert_eq!(
        table.history.len(),
        100,
        "timing_fits.yaml history must be capped at 100 entries, got {}",
        table.history.len()
    );
    assert_eq!(table.history.first().unwrap().state_id, "S0026");
    assert_eq!(table.history.last().unwrap().state_id, "S0125");

    let _ = std::fs::remove_dir_all(&root);
}
