// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Step X5 tests: band plan derivation, peak/dip finder accuracy (freq ±1/48 oct, depth ±0.3 dB,
//! Q ±25%), facts-vs-evaluation staleness caching (P3), byte determinism, `curves.csv` round-trip,
//! D11 tweeter masking, naked-driver digest, repeatability baseline, and normal-detail size budget.

mod support;

use std::collections::BTreeMap;
use std::path::PathBuf;

use realfft::num_complex::Complex64;
use roomfir_core::xover::bands::derive_band_plan;
use roomfir_core::xover::digest::{
    DigestStaleness, compute_and_store_digest, compute_repeatability_sigma, digest_freq_grid,
    digest_staleness, find_spectral_features, format_digest_detail, load_curves,
    record_repeatability_baseline,
};
use roomfir_core::xover::ingest::{ImportMappingItem, import_measurements};
use roomfir_core::xover::schema::{
    AuthorKind, BandPlanSpec, BandVerdict, CrossoverPoint, CurvesTable, DetailLevel, DriverMounting,
    DriverSpec, FeatureType, InactiveHandling, MeasurementDefaults, MeasurementKind, MicPosition,
    ProjectGoals, Side, SpeakerSpec, TargetGoal, TargetGoalKind, TimingBasis, VerdictPriority,
    XoProject,
};
use roomfir_core::xover::store::XoProjectStore;
use roomfir_core::xover::XO_PROJECT_SCHEMA;

use support::xo_synth::{
    DriverModel, GoldenScenarios, format_rew_fr_txt, log_freq_grid, sample_frequency_response,
    synthesize_ir, write_mono_f32_wav,
};

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "roomfir_x5_{tag}_{}_{:?}",
        std::process::id(),
        std::thread::current().id()
    )
    .replace(['(', ')', ' '], "_"));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn sample_project_2way() -> XoProject {
    let mut drivers = BTreeMap::new();
    for w in ["woofer", "tweeter"] {
        drivers.insert(
            w.to_string(),
            DriverSpec {
                model: format!("Sample {w}"),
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
            description: Some("1m tweeter axis".into()),
            distance_m: Some(1.0),
            axis: Some("tweeter".into()),
            h_deg: Some(0.0),
            v_deg: Some(0.0),
            nearfield: false,
        },
    );
    XoProject {
        schema: XO_PROJECT_SCHEMA.to_string(),
        name: "X5 Digest Test".into(),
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
    }
}

#[test]
fn band_plan_derivation_for_2way_and_3way_is_contiguous() {
    let p2 = sample_project_2way();
    let b2 = derive_band_plan(&p2);
    assert_eq!(b2.len(), 5);
    assert_eq!(b2[0].name, "lf");
    assert_eq!(b2[0].range_hz, [20.0, 200.0]);
    assert_eq!(b2[1].name, "woofer_passband");
    assert_eq!(b2[1].range_hz, [200.0, 1100.0]);
    assert_eq!(b2[2].name, "xo:X1");
    assert_eq!(b2[2].range_hz, [1100.0, 4400.0]);
    assert_eq!(b2[3].name, "tweeter_passband");
    assert_eq!(b2[3].range_hz, [4400.0, 10_000.0]);
    assert_eq!(b2[4].name, "air");
    assert_eq!(b2[4].range_hz, [10_000.0, 20_000.0]);

    // 3-way with overlapping 2-oct windows (e.g. 500 Hz & 1500 Hz -> 2*500=1000 > 1500/2=750)
    let mut p3 = p2.clone();
    p3.speaker.ways = vec!["woofer".into(), "mid".into(), "tweeter".into()];
    p3.crossovers = vec![
        CrossoverPoint {
            id: "X1".into(),
            between: ["woofer".into(), "mid".into()],
            target_hz: 500.0,
            tolerance_oct: 0.2,
            alignment_intent: Some("LR4".into()),
            min_null_depth_db: 20.0,
        },
        CrossoverPoint {
            id: "X2".into(),
            between: ["mid".into(), "tweeter".into()],
            target_hz: 1500.0,
            tolerance_oct: 0.2,
            alignment_intent: Some("LR4".into()),
            min_null_depth_db: 20.0,
        },
    ];
    let b3 = derive_band_plan(&p3);
    for w in b3.windows(2) {
        assert_eq!(
            w[0].range_hz[1], w[1].range_hz[0],
            "3-way bands must be strictly contiguous: {:?} vs {:?}",
            w[0], w[1]
        );
    }
}

#[test]
fn feature_finder_recovers_synthetic_peak_freq_depth_and_q_within_spec() {
    let grid = digest_freq_grid();
    let freqs = &grid.freqs_hz;
    let f0_true = 4700.0_f64;
    let q_true = 8.0_f64;
    let gain_true = 8.0_f64;
    let g_lin = 10.0_f64.powf(gain_true / 20.0);

    // Exact 2nd-order peaking filter on flat 85 dB baseline
    let spl: Vec<f64> = freqs
        .iter()
        .map(|&f| {
            let s = Complex64::new(0.0, f / f0_true);
            let s2 = s * s;
            let num = s2 + s * (g_lin / q_true) + Complex64::new(1.0, 0.0);
            let den = s2 + s * (1.0 / q_true) + Complex64::new(1.0, 0.0);
            85.0 + 20.0 * (num / den).norm().log10()
        })
        .collect();
    let valid = vec![true; freqs.len()];

    let feats = find_spectral_features(freqs, &spl, &valid);
    assert!(!feats.is_empty(), "expected peak feature to be found");
    let pk = &feats[0];
    assert_eq!(pk.feature_type, FeatureType::Peak);

    let freq_err_oct = (pk.f_hz / f0_true).log2().abs();
    assert!(
        freq_err_oct <= 1.0 / 48.0,
        "peak freq {} Hz vs {} Hz (err {:.4} oct > 1/48)",
        pk.f_hz,
        f0_true,
        freq_err_oct
    );
    assert!(
        (pk.magnitude_db - gain_true).abs() <= 0.3,
        "peak height {:.2} dB vs {:.2} dB",
        pk.magnitude_db,
        gain_true
    );
    let q_rel_err = (pk.q - q_true).abs() / q_true;
    assert!(
        q_rel_err <= 0.25,
        "peak Q {:.2} vs {:.2} (rel err {:.1}%)",
        pk.q,
        q_true,
        q_rel_err * 100.0
    );
}

#[test]
fn digest_staleness_determinism_naked_d11_repeatability_and_size_budget() {
    let root = temp_dir("digest_e2e");
    let store = XoProjectStore::init(
        &root,
        "x5-proj",
        sample_project_2way(),
        None,
        None,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;

    // 1. Import a summed synthetic WAV
    let spk = GoldenScenarios::lr4_aligned();
    let ir_sum = synthesize_ir(48_000, 8192, 256, true, |f| {
        spk.eval_sum(&["woofer", "tweeter"], None, f)
    });
    let wav1 = root.join("sum1.wav");
    write_mono_f32_wav(&wav1, 48_000, &ir_sum).unwrap();

    // Slightly perturbed repeat (+0.15 dB) for repeatability test
    let ir_sum2: Vec<f64> = ir_sum
        .iter()
        .map(|&s| s * 10.0_f64.powf(0.15 / 20.0))
        .collect();
    let wav2 = root.join("sum2.wav");
    write_mono_f32_wav(&wav2, 48_000, &ir_sum2).unwrap();

    let map_sum = ImportMappingItem {
        rew_index: 0,
        side: Side::Left,
        state: Some("S0001".into()),
        session: Some("SE0001".into()),
        kind: MeasurementKind::Summed,
        active_ways: vec!["woofer".into(), "tweeter".into()],
        inactive_handling: InactiveHandling::Disconnected,
        polarity_override: BTreeMap::new(),
        crossover: None,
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
    let m1 = import_measurements(&store, &wav1, &[map_sum.clone()], AuthorKind::Mcp)
        .unwrap()
        .value[0]
        .id
        .clone();
    let mut map_rep = map_sum;
    map_rep.repeat_of = Some(m1.clone());
    let m2 = import_measurements(&store, &wav2, &[map_rep], AuthorKind::Mcp)
        .unwrap()
        .value[0]
        .id
        .clone();

    // Missing -> Fresh
    assert_eq!(digest_staleness(&store, &m1).unwrap(), DigestStaleness::Missing);
    let r1 = compute_and_store_digest(&store, &m1, false, AuthorKind::Mcp).unwrap();
    assert!(r1.recomputed_facts && r1.recomputed_evaluation);
    assert_eq!(digest_staleness(&store, &m1).unwrap(), DigestStaleness::Fresh);

    // Byte determinism check (forced recompute produces byte-identical digest.yaml & curves.csv)
    let d_yaml_1 = std::fs::read_to_string(store.root().join("measurements/M0001/digest.yaml")).unwrap();
    let c_csv_1 = std::fs::read_to_string(store.root().join("measurements/M0001/curves.csv")).unwrap();
    let _ = compute_and_store_digest(&store, &m1, true, AuthorKind::Mcp).unwrap();
    let d_yaml_2 = std::fs::read_to_string(store.root().join("measurements/M0001/digest.yaml")).unwrap();
    let c_csv_2 = std::fs::read_to_string(store.root().join("measurements/M0001/curves.csv")).unwrap();
    assert_eq!(d_yaml_1, d_yaml_2, "digest.yaml must be byte-deterministic");
    assert_eq!(c_csv_1, c_csv_2, "curves.csv must be byte-deterministic");

    // Normal detail size budget <= 6 KB
    let normal = format_digest_detail(&r1.digest, DetailLevel::Normal, None);
    let normal_yaml = serde_yaml::to_string(&normal).unwrap();
    assert!(
        normal_yaml.len() <= 6144,
        "normal digest exceeded 6 KB budget: {} bytes",
        normal_yaml.len()
    );

    // Curves CSV round-trip
    let curves1 = CurvesTable::from_csv(&c_csv_1).unwrap();
    assert!(curves1.rows.len() > 500 && curves1.rows.len() < 600);
    assert_eq!(curves1.phase_ref, "own_peak");

    // Change project goals -> EvaluationStale -> ONLY evaluation recomputed (P3!)
    let mut proj = store.load_project().unwrap();
    proj.goals.tolerance_db = 0.8;
    let p_yaml = serde_yaml::to_string(&proj).unwrap();
    std::fs::write(store.root().join("project.yaml"), p_yaml).unwrap();

    assert_eq!(
        digest_staleness(&store, &m1).unwrap(),
        DigestStaleness::EvaluationStale
    );
    let r_reeval = compute_and_store_digest(&store, &m1, false, AuthorKind::Mcp).unwrap();
    assert!(
        !r_reeval.recomputed_facts && r_reeval.recomputed_evaluation,
        "goal change must recompute ONLY evaluation, not raw facts"
    );

    // Repeatability sigma between M0001 and M0002 (~0.15 dB offset -> sigma = 0.15 / sqrt(2) ≈ 0.11 dB)
    let _ = compute_and_store_digest(&store, &m2, false, AuthorKind::Mcp).unwrap();
    let curves2 = load_curves(&store, &m2).unwrap();
    let bands = derive_band_plan(&store.load_project().unwrap());
    let rep = compute_repeatability_sigma(&m1, &curves1, &m2, &curves2, &bands, false).unwrap();
    assert!(
        (rep.broadband_sigma_db - (0.15 / 2.0_f64.sqrt())).abs() < 0.03,
        "repeatability sigma={:.3} dB",
        rep.broadband_sigma_db
    );
    record_repeatability_baseline(&store, Side::Left, "P1", &rep, AuthorKind::Mcp).unwrap();
    let proj_after = store.load_project().unwrap();
    assert_eq!(
        proj_after.measurement.repeatability[&Side::Left]["P1"].static_sigma_db,
        Some(rep.broadband_sigma_db)
    );

    // Naked woofer & naked tweeter (D11 < 800 Hz masked invalid)
    let wf = DriverModel::default_woofer();
    let grid_full = log_freq_grid(20.0, 20_000.0, 96);
    let fr_wf = sample_frequency_response(&grid_full, |f| wf.acoustic_response(f));
    let wf_txt = root.join("woofer_naked.txt");
    std::fs::write(&wf_txt, format_rew_fr_txt("woofer naked", &fr_wf)).unwrap();

    let tw = DriverModel::default_tweeter();
    let fr_tw = sample_frequency_response(&grid_full, |f| tw.acoustic_response(f));
    let tw_txt = root.join("tweeter_naked.txt");
    std::fs::write(&tw_txt, format_rew_fr_txt("tweeter naked", &fr_tw)).unwrap();

    let m_wf_id = import_measurements(
        &store,
        &wf_txt,
        &[ImportMappingItem {
            rew_index: 0,
            side: Side::Left,
            state: None,
            session: Some("SE0001".into()),
            kind: MeasurementKind::DriverNaked,
            active_ways: vec!["woofer".into()],
            inactive_handling: InactiveHandling::Disconnected,
            polarity_override: BTreeMap::new(),
            crossover: None,
            position: "P1".into(),
            angle: None,
            drive: None,
            timing: None,
            gating: None,
            mounting: Some(DriverMounting::InCabinet),
            probe: None,
            fir: None,
            conditions: None,
            repeat_of: None,
        }],
        AuthorKind::Mcp,
    )
    .unwrap()
    .value[0]
        .id
        .clone();

    let d_wf = compute_and_store_digest(&store, &m_wf_id, false, AuthorKind::Mcp)
        .unwrap()
        .digest;
    let naked_wf = d_wf.facts.naked.as_ref().expect("expected naked driver facts");
    assert!(!naked_wf.required_network_db.is_empty());
    assert!(
        naked_wf
            .breakup_peaks
            .iter()
            .any(|p| (p.f_hz - 4700.0).abs() < 250.0),
        "expected woofer 4.7 kHz breakup peak in naked facts: {:?}",
        naked_wf.breakup_peaks
    );

    let m_tw_id = import_measurements(
        &store,
        &tw_txt,
        &[ImportMappingItem {
            rew_index: 0,
            side: Side::Left,
            state: None,
            session: Some("SE0001".into()),
            kind: MeasurementKind::DriverNaked,
            active_ways: vec!["tweeter".into()],
            inactive_handling: InactiveHandling::Disconnected,
            polarity_override: BTreeMap::new(),
            crossover: None,
            position: "P1".into(),
            angle: None,
            drive: None,
            timing: None,
            gating: None,
            mounting: Some(DriverMounting::InCabinet),
            probe: None,
            fir: None,
            conditions: None,
            repeat_of: None,
        }],
        AuthorKind::Mcp,
    )
    .unwrap()
    .value[0]
        .id
        .clone();

    let d_tw = compute_and_store_digest(&store, &m_tw_id, false, AuthorKind::Mcp)
        .unwrap()
        .digest;
    assert_eq!(d_tw.quality.tweeter_floor_hz, Some(800.0));
    // LF band (20-200 Hz) must be InvalidData due to D11 800 Hz tweeter floor
    assert_eq!(d_tw.evaluation.bands[0].verdict, BandVerdict::InvalidData);
    let tw_curves = load_curves(&store, &m_tw_id).unwrap();
    assert!(
        tw_curves
            .rows
            .iter()
            .filter(|r| r.freq_hz < 800.0)
            .all(|r| !r.valid),
        "all tweeter-only bins below 800 Hz must be valid=false (D11)"
    );

    let _ = std::fs::remove_dir_all(&root);
}
