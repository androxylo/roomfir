// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Step X12 tests (D12 — Left/right match with FIR convolution):
//! 1. Synthetic L/R driver spread (±0.5 dB, fs ±5%, smooth HF tilt) corrected to < 0.25 dB RMS;
//!    output stereo WAV loads cleanly in `audiophile-player-dsp` UPOLS convolver; `verify_pair_fir` passes.
//! 2. Correction cap (`max_correction_db`) and no-boost-into-nulls guard enforced.
//! 3. Suspected passive network fault (from §7.7 decomposition) refuses FIR design with explanation.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use roomfir_core::report::verify_filter_wav;
use roomfir_core::xover::XO_PROJECT_SCHEMA;
use roomfir_core::xover::digest::compute_and_store_digest;
use roomfir_core::xover::ingest::{ImportMappingItem, import_measurements};
use roomfir_core::xover::pair_fir::{PairFirRequest, design_pair_matching_fir, verify_pair_fir};
use roomfir_core::xover::provenance::now_utc_iso8601;
use roomfir_core::xover::schema::{
    AuthorKind, BandPlanSpec, CrossoverPoint, DriverMounting, DriverSpec, MeasurementDefaults,
    MeasurementKind, MicPosition, ProjectGoals, Side, SpeakerSpec, TargetGoal, TargetGoalKind,
    TimingBasis, VerdictPriority, XoProject,
};
use roomfir_core::xover::store::XoProjectStore;

fn make_x12_project(tag: &str) -> (PathBuf, XoProjectStore) {
    let mut root = PathBuf::from(std::env::temp_dir());
    root.push(format!("roomfir_xo_x12_{tag}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let mut drivers = BTreeMap::new();
    for w in ["woofer", "tweeter"] {
        drivers.insert(
            w.into(),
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
        "P1".into(),
        MicPosition {
            description: Some("1m on-axis".into()),
            distance_m: Some(1.0),
            axis: Some("tweeter".into()),
            h_deg: Some(0.0),
            v_deg: Some(0.0),
            nearfield: false,
        },
    );
    let proj = XoProject {
        schema: XO_PROJECT_SCHEMA.into(),
        name: "X12 Pair FIR Test".into(),
        created: now_utc_iso8601(),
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
            alignment_intent: Some("LR4".into()),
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
    };
    let store = XoProjectStore::init(&root, "x12-pair", proj, None, None, AuthorKind::Cli)
        .unwrap()
        .value;
    store.promote_state("S0001", AuthorKind::Cli).unwrap();
    store.promote_state("S0002", AuthorKind::Cli).unwrap();
    (root, store)
}

fn write_fr_curve<F>(path: &Path, spl_fn: F)
where
    F: Fn(f64) -> f64,
{
    let mut f = File::create(path).unwrap();
    writeln!(f, "* X12 synthetic FR").unwrap();
    for i in 0..320 {
        let freq = 20.0 * (20_000.0 / 20.0_f64).powf(i as f64 / 319.0);
        writeln!(f, "{freq:.3} {:.4} 0.0", spl_fn(freq)).unwrap();
    }
}

fn import_fr(
    store: &XoProjectStore,
    path: &Path,
    side: Side,
    state: Option<&str>,
    kind: MeasurementKind,
    ways: Vec<&str>,
    fir: Option<&str>,
) -> String {
    let m = import_measurements(
        store,
        path,
        &[ImportMappingItem {
            rew_index: 0,
            side,
            state: state.map(str::to_string),
            session: Some("SE0001".into()),
            kind,
            active_ways: ways.into_iter().map(str::to_string).collect(),
            inactive_handling: Default::default(),
            polarity_override: BTreeMap::new(),
            crossover: None,
            position: "P1".into(),
            angle: None,
            drive: None,
            timing: None,
            gating: None,
            mounting: if kind.is_networkless() {
                Some(DriverMounting::InCabinet)
            } else {
                None
            },
            probe: None,
            fir: fir.map(str::to_string),
            conditions: None,
            repeat_of: None,
        }],
        AuthorKind::Cli,
    )
    .unwrap()
    .value;
    compute_and_store_digest(store, &m[0].id, false, AuthorKind::Cli).unwrap();
    m[0].id.clone()
}

#[test]
fn x12_corrects_lr_driver_spread_under_0_25_db_loads_in_ap_dsp_and_verifies() {
    let (root, store) = make_x12_project("spread");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();

    // Realistic unit-to-unit spread: smooth ±0.7 dB shelf + 5% fs difference + gentle HF spread
    let l_spl = |f: f64| -> f64 {
        let hp_l = 20.0 * ((f / 50.0).powi(2) / (1.0 + (f / 50.0).powi(2))).log10();
        85.0 + hp_l + 0.4 * (f / 1000.0).ln().sin()
    };
    let r_spl = |f: f64| -> f64 {
        let hp_r = 20.0 * ((f / 52.5).powi(2) / (1.0 + (f / 52.5).powi(2))).log10();
        84.6 + hp_r - 0.5 * (f / 1000.0).ln().sin() + 0.8 * ((f / 4000.0).clamp(0.1, 4.0)).ln()
    };

    let fl = data.join("L_sum.txt");
    let fr = data.join("R_sum.txt");
    write_fr_curve(&fl, l_spl);
    write_fr_curve(&fr, r_spl);

    import_fr(
        &store,
        &fl,
        Side::Left,
        Some("S0001"),
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
    );
    import_fr(
        &store,
        &fr,
        Side::Right,
        Some("S0002"),
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
    );

    let req = PairFirRequest {
        band_hz: [200.0, 16_000.0],
        max_correction_db: 3.0,
        taps: 8_192,
        ..PairFirRequest::default()
    };
    let res = design_pair_matching_fir(&store, &req, AuthorKind::Mcp)
        .expect("pair FIR design should succeed on smooth driver spread");
    let mf = res.value;

    assert!(
        mf.before_inband_rms_db > 0.5,
        "expected significant initial L/R spread (>0.5 dB), got {:.2}",
        mf.before_inband_rms_db
    );
    assert!(
        mf.predicted_after_inband_rms_db < 0.25,
        "X12 target failed: predicted after RMS = {:.3} dB (must be < 0.25 dB)",
        mf.predicted_after_inband_rms_db
    );

    // Verify all exported files exist and stereo_384000.f64.wav loads in audiophile-player-dsp UPOLS convolver!
    let wav384 = store.root().join(&mf.files.stereo_384000_wav);
    assert!(store.root().join(&mf.files.left_wav).is_file());
    assert!(store.root().join(&mf.files.right_wav).is_file());
    assert!(wav384.is_file());
    assert!(store.root().join(&mf.files.stereo_352800_wav).is_file());
    assert!(
        store
            .root()
            .join("fir")
            .join(&mf.id)
            .join("fir.yaml")
            .is_file()
    );

    let ver_wav = verify_filter_wav(&wav384)
        .expect("verify_filter_wav must verify exported 384k stereo pair-matching FIR");
    assert!(ver_wav.rate_supported_8fs);
    assert!(ver_wav.upols_impulse_ok);
    assert!(ver_wav.gc_parity_err_db < 1e-6);

    // Verification flow: import post-FIR matched summed curves tagged `fir: F0001`
    let fl_post = data.join("L_sum_post.txt");
    let fr_post = data.join("R_sum_post.txt");
    write_fr_curve(&fl_post, |f| 0.5 * (l_spl(f) + r_spl(f)) + 0.05);
    write_fr_curve(&fr_post, |f| 0.5 * (l_spl(f) + r_spl(f)) - 0.05);
    import_fr(
        &store,
        &fl_post,
        Side::Left,
        Some("S0001"),
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        Some(&mf.id),
    );
    import_fr(
        &store,
        &fr_post,
        Side::Right,
        Some("S0002"),
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        Some(&mf.id),
    );

    let ver = verify_pair_fir(&store, &mf.id, Some("P1"), AuthorKind::Mcp)
        .expect("verify_pair_fir should succeed");
    assert!(ver.improved);
    assert!(ver.measured_after_rms_db < 0.25);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn x12_enforces_cap_no_boost_into_null_and_network_fault_refusal_guards() {
    // 1. Cap & no-boost-into-nulls guard
    let (root1, store1) = make_x12_project("guards");
    let d1 = root1.join("data");
    fs::create_dir_all(&d1).unwrap();

    // Left has a deep narrow -12 dB acoustic null at 1800 Hz + a +5 dB broad shelf difference
    let l_null = |f: f64| -> f64 {
        let null_dip = -12.0 * (-((f / 1800.0).ln() / 0.04).powi(2)).exp();
        let shelf = if f > 3000.0 { -4.0 } else { 0.0 };
        85.0 + null_dip + shelf
    };
    let r_flat = |_f: f64| -> f64 { 85.0 };

    let fl1 = d1.join("L_null.txt");
    let fr1 = d1.join("R_flat.txt");
    write_fr_curve(&fl1, l_null);
    write_fr_curve(&fr1, r_flat);
    import_fr(
        &store1,
        &fl1,
        Side::Left,
        Some("S0001"),
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
    );
    import_fr(
        &store1,
        &fr1,
        Side::Right,
        Some("S0002"),
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
    );

    // D2-6 / D-13: 4.38 dB mismatch (> 3.0 dB FIR cap -> !fir_friendly) MUST be refused unless forced!
    let req1_unforced = PairFirRequest {
        max_correction_db: 1.5,
        taps: 4_096,
        force_ignore_network_fault: false,
        ..PairFirRequest::default()
    };
    let unforced_err =
        design_pair_matching_fir(&store1, &req1_unforced, AuthorKind::Cli).unwrap_err();
    assert!(
        unforced_err.contains("NOT FIR-friendly"),
        "D2-6: !fir_friendly mismatch must be refused unless forced, got: {unforced_err}"
    );

    // With force_ignore_network_fault=true, cap + no-boost-into-nulls + missing-decomposition warning apply.
    let req1 = PairFirRequest {
        max_correction_db: 1.5,
        taps: 4_096,
        force_ignore_network_fault: true,
        ..PairFirRequest::default()
    };
    let mut1 = design_pair_matching_fir(&store1, &req1, AuthorKind::Cli)
        .expect("forced cap + null guard test should succeed");
    assert!(
        mut1.warnings
            .iter()
            .any(|w| w.contains("network-fault decomposition could not run")),
        "D2-6: missing solo/naked decomposition must emit warning: {:?}",
        mut1.warnings
    );
    let mf1 = mut1.value;
    assert!(
        mf1.applied_max_boost_db <= 1.51 && mf1.applied_max_cut_db >= -1.51,
        "correction exceeded ±1.5 dB cap: boost={}, cut={}",
        mf1.applied_max_boost_db,
        mf1.applied_max_cut_db
    );
    assert!(
        mf1.null_guarded_bins > 0,
        "expected deep -12 dB null at 1800 Hz to trigger no-boost-into-nulls guard"
    );
    let _ = fs::remove_dir_all(&root1);

    // 2. Network-fault refusal guard (identical naked drivers, huge passive network discrepancy!)
    let (root2, store2) = make_x12_project("netfault");
    let d2 = root2.join("data");
    fs::create_dir_all(&d2).unwrap();

    let flat_85 = |_f: f64| -> f64 { 85.0 };
    let faulty_r = |f: f64| -> f64 {
        // Huge +5 dB step above 2 kHz caused by wrong tweeter L-pad resistor on Right
        if f > 2000.0 { 90.0 } else { 85.0 }
    };
    let wn_l = d2.join("wn_l.txt");
    let wn_r = d2.join("wn_r.txt");
    let tn_l = d2.join("tn_l.txt");
    let tn_r = d2.join("tn_r.txt");
    let ts_l = d2.join("ts_l.txt");
    let ts_r = d2.join("ts_r.txt");
    let sum_l = d2.join("sum_l.txt");
    let sum_r = d2.join("sum_r.txt");
    for p in [&wn_l, &wn_r, &tn_l, &tn_r, &ts_l, &sum_l] {
        write_fr_curve(p, flat_85);
    }
    write_fr_curve(&ts_r, faulty_r);
    write_fr_curve(&sum_r, faulty_r);

    import_fr(
        &store2,
        &wn_l,
        Side::Left,
        None,
        MeasurementKind::DriverNaked,
        vec!["woofer"],
        None,
    );
    import_fr(
        &store2,
        &wn_r,
        Side::Right,
        None,
        MeasurementKind::DriverNaked,
        vec!["woofer"],
        None,
    );
    import_fr(
        &store2,
        &tn_l,
        Side::Left,
        None,
        MeasurementKind::DriverNaked,
        vec!["tweeter"],
        None,
    );
    import_fr(
        &store2,
        &tn_r,
        Side::Right,
        None,
        MeasurementKind::DriverNaked,
        vec!["tweeter"],
        None,
    );
    import_fr(
        &store2,
        &ts_l,
        Side::Left,
        Some("S0001"),
        MeasurementKind::DriverSolo,
        vec!["tweeter"],
        None,
    );
    import_fr(
        &store2,
        &ts_r,
        Side::Right,
        Some("S0002"),
        MeasurementKind::DriverSolo,
        vec!["tweeter"],
        None,
    );
    import_fr(
        &store2,
        &sum_l,
        Side::Left,
        Some("S0001"),
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
    );
    import_fr(
        &store2,
        &sum_r,
        Side::Right,
        Some("S0002"),
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
    );

    let err =
        design_pair_matching_fir(&store2, &PairFirRequest::default(), AuthorKind::Cli).unwrap_err();
    assert!(
        err.to_ascii_lowercase().contains("network fault"),
        "expected network-fault refusal, got: {err}"
    );
    // D-16: refused FIR design must NOT leave side-effect comparisons on disk
    let comp_dir = store2.root().join("comparisons");
    let comp_count = fs::read_dir(&comp_dir)
        .map(|it| it.flatten().count())
        .unwrap_or(0);
    assert_eq!(
        comp_count, 0,
        "D-16: refused pair FIR must not persist side-effect comparisons"
    );

    // D-19: NaN band_hz / smoothing_oct rejected
    let bad_nan = PairFirRequest {
        band_hz: [f64::NAN, 18_000.0],
        ..PairFirRequest::default()
    };
    assert!(design_pair_matching_fir(&store2, &bad_nan, AuthorKind::Cli).is_err());

    let _ = fs::remove_dir_all(&root2);
}

#[test]
fn r5_verify_pair_fir_unchanged_is_not_improved_and_stopband_tolerance_not_fault() {
    use roomfir_core::xover::pair::evaluate_pair_match;

    let (root, store) = make_x12_project("r5_pair_fir");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();

    // Shelf difference above 3 kHz (ref_band 300-3000 Hz has 0 dB offset; in-band RMS > 0.5 dB)
    let l_spl = |f: f64| -> f64 { if f > 3000.0 { 86.5 } else { 85.0 } };
    let r_spl = |_f: f64| -> f64 { 85.0 };

    // D-3: Benign tweeter stopband difference below 1 kHz (where tweeter is -25 dB below sum!)
    //      must NOT trigger suspected_network_fault!
    let wn_l = data.join("wn_l.txt");
    let wn_r = data.join("wn_r.txt");
    let tn_l = data.join("tn_l.txt");
    let tn_r = data.join("tn_r.txt");
    let ts_l = data.join("ts_l.txt");
    let ts_r = data.join("ts_r.txt");
    let sum_l = data.join("sum_l.txt");
    let sum_r = data.join("sum_r.txt");
    write_fr_curve(&wn_l, r_spl);
    write_fr_curve(&wn_r, r_spl);
    write_fr_curve(&tn_l, l_spl);
    write_fr_curve(&tn_r, r_spl);
    // Tweeter solos match tweeter naked in passband, differ by 2 dB ONLY in deep stopband (<1 kHz, -25 dB below sum)
    write_fr_curve(&ts_l, |f| if f < 1000.0 { 58.0 } else { l_spl(f) });
    write_fr_curve(&ts_r, |f| if f < 1000.0 { 60.0 } else { r_spl(f) });
    write_fr_curve(&sum_l, l_spl);
    write_fr_curve(&sum_r, r_spl);

    import_fr(
        &store,
        &wn_l,
        Side::Left,
        None,
        MeasurementKind::DriverNaked,
        vec!["woofer"],
        None,
    );
    import_fr(
        &store,
        &wn_r,
        Side::Right,
        None,
        MeasurementKind::DriverNaked,
        vec!["woofer"],
        None,
    );
    import_fr(
        &store,
        &tn_l,
        Side::Left,
        None,
        MeasurementKind::DriverNaked,
        vec!["tweeter"],
        None,
    );
    import_fr(
        &store,
        &tn_r,
        Side::Right,
        None,
        MeasurementKind::DriverNaked,
        vec!["tweeter"],
        None,
    );
    import_fr(
        &store,
        &ts_l,
        Side::Left,
        Some("S0001"),
        MeasurementKind::DriverSolo,
        vec!["tweeter"],
        None,
    );
    import_fr(
        &store,
        &ts_r,
        Side::Right,
        Some("S0002"),
        MeasurementKind::DriverSolo,
        vec!["tweeter"],
        None,
    );
    import_fr(
        &store,
        &sum_l,
        Side::Left,
        Some("S0001"),
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
    );
    import_fr(
        &store,
        &sum_r,
        Side::Right,
        Some("S0002"),
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
    );

    let pm = evaluate_pair_match(
        &store,
        MeasurementKind::Summed,
        "P1",
        None,
        None,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;
    assert!(
        !pm.suspected_network_fault,
        "D-3: deep stopband cap tolerance must NOT flag suspected_network_fault: {:?}",
        pm.bands
    );

    let mf = design_pair_matching_fir(
        &store,
        &PairFirRequest {
            taps: 4_096,
            ..PairFirRequest::default()
        },
        AuthorKind::Cli,
    )
    .unwrap()
    .value;

    // D-2: Re-importing UNCHANGED curves tagged with fir=<id> MUST report improved=false!
    import_fr(
        &store,
        &sum_l,
        Side::Left,
        Some("S0001"),
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        Some(&mf.id),
    );
    import_fr(
        &store,
        &sum_r,
        Side::Right,
        Some("S0002"),
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        Some(&mf.id),
    );
    let ver = verify_pair_fir(&store, &mf.id, Some("P1"), AuthorKind::Cli).unwrap();
    assert!(
        !ver.improved,
        "D-2: verify_pair_fir on unchanged curves must report improved=false (before={}, after={})",
        ver.before_rms_db, ver.measured_after_rms_db
    );
    assert!(
        (ver.before_rms_db - ver.measured_after_rms_db).abs() < 0.05,
        "D-2: before and after RMS must agree on identical curves (before={}, after={})",
        ver.before_rms_db,
        ver.measured_after_rms_db
    );

    let _ = fs::remove_dir_all(&root);
}
