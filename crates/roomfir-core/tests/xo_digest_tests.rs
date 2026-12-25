// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Step X5 tests: band plan derivation, peak/dip finder accuracy (freq ±1/48 oct, depth ±0.3 dB,
//! Q ±25%), facts-vs-evaluation staleness caching (P3), byte determinism, `curves.csv` round-trip,
//! D11 tweeter masking, naked-driver digest, repeatability baseline, and normal-detail size budget.

mod support;

use std::collections::BTreeMap;
use std::path::PathBuf;

use realfft::num_complex::Complex64;
use roomfir_core::xover::XO_PROJECT_SCHEMA;
use roomfir_core::xover::bands::derive_band_plan;
use roomfir_core::xover::digest::{
    DigestStaleness, compute_and_store_digest, compute_repeatability_sigma, digest_freq_grid,
    digest_staleness, find_spectral_features, format_digest_detail, load_curves,
    record_repeatability_baseline,
};
use roomfir_core::xover::ingest::{ImportMappingItem, import_measurements};
use roomfir_core::xover::schema::{
    AuthorKind, BandPlanSpec, BandVerdict, CrossoverPoint, CurvesTable, DetailLevel,
    DriverMounting, DriverSpec, FeatureType, InactiveHandling, MeasurementDefaults,
    MeasurementKind, MicPosition, ProjectGoals, Side, SpeakerSpec, TargetGoal, TargetGoalKind,
    TimingBasis, VerdictPriority, XoProject,
};
use roomfir_core::xover::store::XoProjectStore;

use support::xo_synth::{
    DriverModel, GoldenScenarios, format_rew_fr_txt, log_freq_grid, sample_frequency_response,
    synthesize_ir, write_mono_f32_wav,
};

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(
        format!(
            "roomfir_x5_{tag}_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        )
        .replace(['(', ')', ' '], "_"),
    );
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
    let m1 = import_measurements(
        &store,
        &wav1,
        std::slice::from_ref(&map_sum),
        AuthorKind::Mcp,
    )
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
    assert_eq!(
        digest_staleness(&store, &m1).unwrap(),
        DigestStaleness::Missing
    );
    let r1 = compute_and_store_digest(&store, &m1, false, AuthorKind::Mcp).unwrap();
    assert!(r1.recomputed_facts && r1.recomputed_evaluation);
    assert_eq!(
        digest_staleness(&store, &m1).unwrap(),
        DigestStaleness::Fresh
    );

    // Byte determinism check (forced recompute produces byte-identical digest.yaml & curves.csv)
    let d_yaml_1 =
        std::fs::read_to_string(store.root().join("measurements/M0001/digest.yaml")).unwrap();
    let c_csv_1 =
        std::fs::read_to_string(store.root().join("measurements/M0001/curves.csv")).unwrap();
    let _ = compute_and_store_digest(&store, &m1, true, AuthorKind::Mcp).unwrap();
    let d_yaml_2 =
        std::fs::read_to_string(store.root().join("measurements/M0001/digest.yaml")).unwrap();
    let c_csv_2 =
        std::fs::read_to_string(store.root().join("measurements/M0001/curves.csv")).unwrap();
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
    let naked_wf = d_wf
        .facts
        .naked
        .as_ref()
        .expect("expected naked driver facts");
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

#[test]
fn r6_feature_finder_no_rolloff_or_mirror_artifacts_clipping_refresh_and_auto_repeatability() {
    use roomfir_core::xover::digest::{RefreshScope, load_digest, refresh_digests};
    use roomfir_core::xover::null_test::evaluate_null_test;
    use roomfir_core::xover::schema::Polarity;

    let grid = digest_freq_grid();
    let freqs = &grid.freqs_hz;
    let valid = vec![true; freqs.len()];

    // C-2: Clean LR4 LP (2200 Hz) and clean LR4 HP (2200 Hz, tweeter valid >= 800 Hz) must yield 0 features
    let lr4_lp: Vec<f64> = freqs
        .iter()
        .map(|&f| {
            let u = f / 2200.0;
            85.0 + 20.0 * (1.0 / (1.0 + u.powi(4))).max(1e-6).log10()
        })
        .collect();
    let feats_lp = find_spectral_features(freqs, &lr4_lp, &valid);
    assert!(
        feats_lp.is_empty(),
        "clean LR4 LP rolloff must produce 0 fake features, got: {feats_lp:?}"
    );

    let lr4_hp: Vec<f64> = freqs
        .iter()
        .map(|&f| {
            let u = f / 2200.0;
            85.0 + 20.0 * (u.powi(4) / (1.0 + u.powi(4))).max(1e-6).log10()
        })
        .collect();
    let valid_tw: Vec<bool> = freqs
        .iter()
        .map(|&f| (800.0..=20_000.0).contains(&f))
        .collect();
    let feats_hp = find_spectral_features(freqs, &lr4_hp, &valid_tw);
    assert!(
        feats_hp.is_empty(),
        "clean LR4 HP rolloff (with 800 Hz floor) must produce 0 fake features, got: {feats_hp:?}"
    );

    // C-2: Strong +8 dB Q=8 peak must NOT create flanking mirror dips
    let g_lin = 10.0_f64.powf(8.0 / 20.0);
    let spl_pk: Vec<f64> = freqs
        .iter()
        .map(|&f| {
            let s = Complex64::new(0.0, f / 4700.0);
            let s2 = s * s;
            let num = s2 + s * (g_lin / 8.0) + Complex64::new(1.0, 0.0);
            let den = s2 + s * (1.0 / 8.0) + Complex64::new(1.0, 0.0);
            85.0 + 20.0 * (num / den).norm().log10()
        })
        .collect();
    let feats_pk = find_spectral_features(freqs, &spl_pk, &valid);
    assert_eq!(
        feats_pk.len(),
        1,
        "single +8 dB peak must produce exactly 1 feature (no mirror dips), got: {feats_pk:?}"
    );
    assert_eq!(feats_pk[0].feature_type, FeatureType::Peak);

    // Project store tests for C-7, C-10, C-11, C-13, C-15
    let root = temp_dir("r6_digest");
    let store = XoProjectStore::init(
        &root,
        "r6-proj",
        sample_project_2way(),
        None,
        None,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;

    // C-10: Normalized 1.0-peak IR (single peak sample at 1.0) must NOT be flagged as clipped
    let spk = GoldenScenarios::lr4_aligned();
    let mut ir_norm = synthesize_ir(48_000, 8192, 256, true, |f| {
        spk.eval_sum(&["woofer", "tweeter"], None, f)
    });
    let pk = ir_norm.iter().fold(0.0_f64, |a, &x| a.max(x.abs()));
    for s in &mut ir_norm {
        *s /= pk;
    }
    let wav_norm = root.join("norm.wav");
    write_mono_f32_wav(&wav_norm, 48_000, &ir_norm).unwrap();

    // Flat-topped clipped IR (5 consecutive 1.0 samples) MUST be flagged as clipped
    let mut ir_clip = ir_norm.clone();
    for s in ir_clip.iter_mut().skip(254).take(5) {
        *s = 1.0;
    }
    let wav_clip = root.join("clip.wav");
    write_mono_f32_wav(&wav_clip, 48_000, &ir_clip).unwrap();

    let base_map = ImportMappingItem {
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
    let m_norm = import_measurements(
        &store,
        &wav_norm,
        std::slice::from_ref(&base_map),
        AuthorKind::Mcp,
    )
    .unwrap()
    .value[0]
        .id
        .clone();
    let m_clip = import_measurements(
        &store,
        &wav_clip,
        std::slice::from_ref(&base_map),
        AuthorKind::Mcp,
    )
    .unwrap()
    .value[0]
        .id
        .clone();

    let d_norm = compute_and_store_digest(&store, &m_norm, false, AuthorKind::Mcp)
        .unwrap()
        .digest;
    assert_eq!(
        d_norm.quality.clipped_samples, 0,
        "normalized single-peak 1.0 IR must not be flagged as clipped (C-10)"
    );

    // C-15: pure minimum-phase impulse has ~0 excess GD in tweeter/air bands (no 37 us Nyquist cliff lag)
    let ir_flat = synthesize_ir(48_000, 8192, 256, true, |_f| Complex64::new(1.0, 0.0));
    let wav_flat = root.join("flat_mp.wav");
    write_mono_f32_wav(&wav_flat, 48_000, &ir_flat).unwrap();
    let m_flat = import_measurements(
        &store,
        &wav_flat,
        std::slice::from_ref(&base_map),
        AuthorKind::Mcp,
    )
    .unwrap()
    .value[0]
        .id
        .clone();
    let d_flat = compute_and_store_digest(&store, &m_flat, false, AuthorKind::Mcp)
        .unwrap()
        .digest;
    if let Some(&egd_tw) = d_flat.facts.phase.excess_gd_ms_by_band.get("B4") {
        assert!(
            egd_tw.abs() < 0.01,
            "pure minimum-phase IR excess GD in tweeter band must not suffer 37 us Nyquist cliff lag: {egd_tw:.4} ms"
        );
    }

    let d_clip = compute_and_store_digest(&store, &m_clip, false, AuthorKind::Mcp)
        .unwrap()
        .digest;
    assert!(
        d_clip.quality.clipped_samples >= 5,
        "flat-topped clipped IR must report >= 5 clipped samples, got {}",
        d_clip.quality.clipped_samples
    );

    // C-13: repeat_of automatically updates project.yaml measurement.repeatability on digest compute
    let mut rep_map = base_map.clone();
    rep_map.repeat_of = Some(m_norm.clone());
    let m_rep = import_measurements(&store, &wav_norm, &[rep_map], AuthorKind::Mcp)
        .unwrap()
        .value[0]
        .id
        .clone();
    let _ = compute_and_store_digest(&store, &m_rep, false, AuthorKind::Mcp).unwrap();
    let proj_rep = store.load_project().unwrap();
    assert!(
        proj_rep
            .measurement
            .repeatability
            .get(&Side::Left)
            .and_then(|m| m.get("P1"))
            .and_then(|e| e.static_sigma_db)
            .is_some(),
        "repeat_of must auto-record repeatability baseline (C-13)"
    );

    // C-7: refresh_digests(All) must preserve existing null_test
    let ir_null = synthesize_ir(48_000, 8192, 256, true, |f| {
        spk.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
    });
    let wav_null = root.join("null.wav");
    write_mono_f32_wav(&wav_null, 48_000, &ir_null).unwrap();
    let mut null_map = base_map;
    null_map.kind = MeasurementKind::NullReverse;
    null_map.crossover = Some("X1".into());
    null_map
        .polarity_override
        .insert("tweeter".into(), Polarity::Inverted);
    let m_null = import_measurements(&store, &wav_null, &[null_map], AuthorKind::Mcp)
        .unwrap()
        .value[0]
        .id
        .clone();
    let _ = evaluate_null_test(&store, &m_null, Some(&m_norm), AuthorKind::Mcp).unwrap();
    assert!(load_digest(&store, &m_null).unwrap().null_test.is_some());
    let _ = refresh_digests(&store, RefreshScope::All, AuthorKind::Mcp).unwrap();
    assert!(
        load_digest(&store, &m_null).unwrap().null_test.is_some(),
        "refresh_digests(All) must preserve existing null_test (C-7)"
    );

    // C-11: changing goals.target.ref_band_hz invalidates cached facts (FactsStale)
    let mut proj = store.load_project().unwrap();
    proj.goals.target.ref_band_hz = [500.0, 2000.0];
    std::fs::write(
        store.root().join("project.yaml"),
        serde_yaml::to_string(&proj).unwrap(),
    )
    .unwrap();
    assert_eq!(
        digest_staleness(&store, &m_norm).unwrap(),
        DigestStaleness::FactsStale,
        "changing ref_band_hz must trigger FactsStale (C-11)"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r2_step4_lowess_feature_finder_repeat_of_validation_cache_sha_and_solo_stopband() {
    use roomfir_core::xover::schema::DriverDatasheet;

    let grid = digest_freq_grid();
    let freqs = &grid.freqs_hz;
    let valid = vec![true; freqs.len()];

    let peaking_db = |f: f64, f0: f64, gain_db: f64, q: f64| -> f64 {
        let g = 10.0_f64.powf(gain_db.abs() / 20.0);
        let s = Complex64::new(0.0, f / f0);
        let s2 = s * s;
        let (num, den) = if gain_db >= 0.0 {
            (
                s2 + s * (g / q) + Complex64::new(1.0, 0.0),
                s2 + s * (1.0 / q) + Complex64::new(1.0, 0.0),
            )
        } else {
            (
                s2 + s * (1.0 / q) + Complex64::new(1.0, 0.0),
                s2 + s * (g / q) + Complex64::new(1.0, 0.0),
            )
        };
        20.0 * (num / den).norm().log10()
    };

    // 1. C2-3: LR4 LP 2200 Hz + breakup 4.7 kHz +8 dB Q=8 -> count == 1, NO 2x over-read, NO fake knee!
    let lr4_breakup: Vec<f64> = freqs
        .iter()
        .map(|&f| {
            let u = f / 2200.0;
            let lp = 20.0 * (1.0 / (1.0 + u.powi(4))).max(1e-6).log10();
            85.0 + lp + peaking_db(f, 4700.0, 8.0, 8.0)
        })
        .collect();
    let fb = find_spectral_features(freqs, &lr4_breakup, &valid);
    assert_eq!(
        fb.len(),
        1,
        "C2-3: LR4+breakup must detect exactly 1 feature, got: {fb:?}"
    );
    assert_eq!(fb[0].feature_type, FeatureType::Peak);
    assert!(
        (fb[0].magnitude_db - 8.0).abs() <= 1.0,
        "C2-3: on-slope breakup height must be ~8 dB (±1 dB), not 2x over-read: {:?}",
        fb[0]
    );

    // 2. C2-3: Low-Q (Q=1, Q=2) peaks and Q=1 dip are detected cleanly with count == 1 (no W-splitting!)
    for (f0, gain, q, expected_ty) in [
        (1000.0, 6.0, 1.0, FeatureType::Peak),
        (1000.0, 6.0, 2.0, FeatureType::Peak),
        (500.0, -6.0, 1.0, FeatureType::Dip),
        (2000.0, 4.0, 4.0, FeatureType::Peak),
    ] {
        let curve: Vec<f64> = freqs
            .iter()
            .map(|&f| 85.0 + peaking_db(f, f0, gain, q))
            .collect();
        let fs = find_spectral_features(freqs, &curve, &valid);
        assert_eq!(
            fs.len(),
            1,
            "C2-3: f0={f0} gain={gain} Q={q} must produce exactly 1 feature (no miss/split), got: {fs:?}"
        );
        assert_eq!(fs[0].feature_type, expected_ty);
        assert!(
            (fs[0].magnitude_db - gain).abs() <= 1.2,
            "C2-3: f0={f0} gain={gain} Q={q} magnitude mismatch: {:?}",
            fs[0]
        );
    }

    // 3. C2-4 & C2-5 & C2-6: store-level tests
    let root = temp_dir("r2_step4_digest");
    let store = XoProjectStore::init(
        &root,
        "r2s4",
        sample_project_2way(),
        None,
        None,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;
    let spk = GoldenScenarios::lr4_aligned();
    let ir_w = synthesize_ir(48_000, 8192, 256, true, |f| {
        spk.eval_sum(&["woofer"], None, f)
    });
    let wav_w = root.join("w.wav");
    write_mono_f32_wav(&wav_w, 48_000, &ir_w).unwrap();

    let m1 = import_measurements(
        &store,
        &wav_w,
        &[ImportMappingItem {
            rew_index: 0,
            side: Side::Left,
            state: Some("S0001".into()),
            session: Some("SE0001".into()),
            kind: MeasurementKind::DriverSolo,
            active_ways: vec!["woofer".into()],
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
        }],
        AuthorKind::Cli,
    )
    .unwrap()
    .value[0]
        .id
        .clone();
    let d1 = compute_and_store_digest(&store, &m1, false, AuthorKind::Cli)
        .unwrap()
        .digest;

    // C2-6: woofer solo deep stopband (`air`, > 22 dB below ref) must be NotApplicable, NOT Bad!
    let air_band = d1
        .evaluation
        .bands
        .iter()
        .find(|b| b.name == "air")
        .expect("air band");
    assert_eq!(
        air_band.verdict,
        BandVerdict::NotApplicable,
        "C2-6: woofer solo deep stopband must be NotApplicable, got {:?}",
        air_band.verdict
    );

    // C2-4: repeat_of pointing to a DIFFERENT state must NOT overwrite project repeatability
    let s3 = store
        .create_state_from_ops(
            "S0001",
            vec![roomfir_core::xover::schema::ChangeOp::SetPolarity {
                way: "tweeter".into(),
                to: roomfir_core::xover::schema::Polarity::Inverted,
            }],
            "other state".into(),
            None,
            None,
            Vec::new(),
            None,
            true,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;
    let m2 = import_measurements(
        &store,
        &wav_w,
        &[ImportMappingItem {
            rew_index: 0,
            side: Side::Left,
            state: Some(s3.id.clone()),
            session: Some("SE0001".into()),
            kind: MeasurementKind::DriverSolo,
            active_ways: vec!["woofer".into()],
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
            repeat_of: Some(m1.clone()),
        }],
        AuthorKind::Cli,
    )
    .unwrap()
    .value[0]
        .id
        .clone();
    let _ = compute_and_store_digest(&store, &m2, false, AuthorKind::Cli).unwrap();
    let proj_after = store.load_project().unwrap();
    assert!(
        proj_after.measurement.repeatability.is_empty(),
        "C2-4: cross-state repeat_of must NOT record repeatability baseline: {:?}",
        proj_after.measurement.repeatability
    );

    // C2-5: changing crossover target_hz OR adding datasheet.fs_hz must trigger FactsStale
    assert_eq!(
        digest_staleness(&store, &m1).unwrap(),
        DigestStaleness::Fresh
    );
    let mut proj_edit = store.load_project().unwrap();
    proj_edit.crossovers[0].target_hz = 1800.0;
    std::fs::write(
        store.root().join("project.yaml"),
        serde_yaml::to_string(&proj_edit).unwrap(),
    )
    .unwrap();
    assert_eq!(
        digest_staleness(&store, &m1).unwrap(),
        DigestStaleness::FactsStale,
        "C2-5: changing crossover target_hz must trigger FactsStale"
    );
    let _ = compute_and_store_digest(&store, &m1, false, AuthorKind::Cli).unwrap();
    assert_eq!(
        digest_staleness(&store, &m1).unwrap(),
        DigestStaleness::Fresh
    );

    proj_edit.drivers.get_mut("tweeter").unwrap().datasheet = Some(DriverDatasheet {
        re_ohm: None,
        le_mh: None,
        fs_hz: Some(680.0),
        qms: None,
        qes: None,
        qts: Some(0.72),
        sensitivity_db: None,
    });
    std::fs::write(
        store.root().join("project.yaml"),
        serde_yaml::to_string(&proj_edit).unwrap(),
    )
    .unwrap();
    assert_eq!(
        digest_staleness(&store, &m1).unwrap(),
        DigestStaleness::FactsStale,
        "C2-5: editing driver datasheet fs_hz/qts must trigger FactsStale"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r3_step4_whittaker_no_snowball_real_neon_curves_sweep_gate_and_digest_v2() {
    use roomfir_core::xover::schema::{DIGEST_VERSION, GatingMeta, SweepMeta};

    assert_eq!(
        DIGEST_VERSION, 2,
        "C3-10: DIGEST_VERSION must be bumped to 2"
    );

    let grid = digest_freq_grid();
    let freqs = &grid.freqs_hz;
    let valid_all = vec![true; freqs.len()];
    let valid_gated: Vec<bool> = freqs
        .iter()
        .map(|&f| (333.0..=19_200.0).contains(&f))
        .collect();
    let valid_tw: Vec<bool> = freqs
        .iter()
        .map(|&f| (800.0..=19_200.0).contains(&f))
        .collect();

    let peaking_db = |f: f64, f0: f64, gain_db: f64, q: f64| -> f64 {
        let g = 10.0_f64.powf(gain_db.abs() / 20.0);
        let s = Complex64::new(0.0, f / f0);
        let s2 = s * s;
        let (num, den) = if gain_db >= 0.0 {
            (
                s2 + s * (g / q) + Complex64::new(1.0, 0.0),
                s2 + s * (1.0 / q) + Complex64::new(1.0, 0.0),
            )
        } else {
            (
                s2 + s * (1.0 / q) + Complex64::new(1.0, 0.0),
                s2 + s * (g / q) + Complex64::new(1.0, 0.0),
            )
        };
        20.0 * (num / den).norm().log10()
    };

    // 1. C3-1: Woofer LR4 + low-Q baffle hump (ungated & gated >= 333 Hz) must NOT explode to +20/-70 dB!
    for fc in [1600.0_f64, 2000.0, 2500.0] {
        let curve: Vec<f64> = freqs
            .iter()
            .map(|&f| {
                let u = f / fc;
                let lp = 20.0 * (1.0 / (1.0 + u.powi(4))).max(1e-6).log10();
                85.0 + lp + peaking_db(f, 900.0, 2.5, 0.9)
            })
            .collect();
        for (label, mask) in [("ungated", &valid_all), ("gated>=333", &valid_gated)] {
            let feats = find_spectral_features(freqs, &curve, mask);
            for ft in &feats {
                assert!(
                    ft.magnitude_db.abs() <= 5.0,
                    "C3-1: LR4@{fc} + 2.5 dB Q0.9 hump ({label}) exploded to {ft:?}"
                );
            }
        }
    }

    // 2. C3-1: Clean tweeter LR4 HP x drv(680 Hz, Q=0.72) at 1400/1600/1800 Hz (valid >= 800 Hz)
    //    must produce ZERO fake features (no -16 dB dip at 994 Hz)!
    for fc in [1400.0_f64, 1600.0, 1800.0] {
        let curve: Vec<f64> = freqs
            .iter()
            .map(|&f| {
                let u_f = f / fc;
                let hp_lr4 = 20.0 * (u_f.powi(4) / (1.0 + u_f.powi(4))).max(1e-6).log10();
                let u2 = (f / 680.0).powi(2);
                let drv = 20.0
                    * (u2 / ((1.0 - u2).powi(2) + u2 / (0.72 * 0.72)).sqrt())
                        .max(1e-6)
                        .log10();
                85.0 + hp_lr4 + drv
            })
            .collect();
        let feats = find_spectral_features(freqs, &curve, &valid_tw);
        assert!(
            feats.is_empty(),
            "C3-1: clean tweeter LR4@{fc} x drv680 (valid>=800) must produce 0 fake features, got: {feats:?}"
        );
    }

    // 3. C3-1: Real neon curves (when neon.xoproj is present under ROOMFIR_TEST_CORPUS) must NEVER explode!
    if let Some(neon_proj) = support::corpus::find_named_dir_with_files(
        "c3_1_neon_curves",
        "neon.xoproj",
        &["project.yaml"],
    ) {
        let neon_meas = neon_proj.join("measurements");
        if neon_meas.is_dir() {
            for mid in ["M0001", "M0004", "M0005", "M0011", "M0012"] {
                let csv_path = neon_meas.join(mid).join("curves.csv");
                if let Ok(txt) = std::fs::read_to_string(&csv_path) {
                    let mut f_vec = Vec::new();
                    let mut s_vec = Vec::new();
                    let mut v_vec = Vec::new();
                    for line in txt.lines() {
                        if line.starts_with('#')
                            || line.starts_with("freq_hz")
                            || line.trim().is_empty()
                        {
                            continue;
                        }
                        let cols: Vec<&str> = line.split(',').collect();
                        if cols.len() >= 8
                            && let (Ok(f), Ok(s24), Ok(v)) = (
                                cols[0].parse::<f64>(),
                                cols[3].parse::<f64>(),
                                cols[7].parse::<u8>(),
                            )
                        {
                            f_vec.push(f);
                            s_vec.push(s24);
                            v_vec.push(v != 0);
                        }
                    }
                    let feats = find_spectral_features(&f_vec, &s_vec, &v_vec);
                    for ft in &feats {
                        assert!(
                            ft.magnitude_db.abs() <= 24.0,
                            "C3-1: real neon {mid} produced runaway feature {ft:?}"
                        );
                    }
                }
            }
        }
    }

    // 4. G3-2: IR-path valid range respects meta.sweep.end_hz and filters decay peaks below gate!
    let root = temp_dir("r3_step4_g3_2");
    let store = XoProjectStore::init(
        &root,
        "r3s4",
        sample_project_2way(),
        None,
        None,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;
    let spk = GoldenScenarios::lr4_aligned();
    // Inject a 160 Hz ringing resonance (below 333 Hz gate) + 20.2 kHz ringing (above 20 kHz sweep)
    let mut ir = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk.eval_sum(&["woofer", "tweeter"], None, f)
    });
    for (i, s) in ir.iter_mut().enumerate().skip(512) {
        let t = (i - 512) as f64 / 48_000.0;
        *s += 0.08 * (-t * 20.0).exp() * (2.0 * std::f64::consts::PI * 160.0 * t).sin();
        *s += 0.05 * (-t * 40.0).exp() * (2.0 * std::f64::consts::PI * 20_200.0 * t).sin();
    }
    let wav = root.join("gated_sweep.wav");
    write_mono_f32_wav(&wav, 48_000, &ir).unwrap();
    let mid = import_measurements(
        &store,
        &wav,
        &[ImportMappingItem {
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
            gating: Some(GatingMeta { window_ms: 4.5 }),
            mounting: None,
            probe: None,
            fir: None,
            conditions: None,
            repeat_of: None,
        }],
        AuthorKind::Cli,
    )
    .unwrap()
    .value[0]
        .id
        .clone();
    // Stamp meta.sweep (20..20000 Hz) as live capture does
    let mut meta = roomfir_core::xover::ingest::load_measurement_meta(&store, &mid).unwrap();
    meta.sweep = Some(SweepMeta {
        start_hz: Some(20.0),
        end_hz: Some(20_000.0),
        length_s: Some(2.0),
    });
    std::fs::write(
        store
            .root()
            .join("measurements")
            .join(&mid)
            .join("meta.yaml"),
        serde_yaml::to_string(&meta).unwrap(),
    )
    .unwrap();
    let dig = compute_and_store_digest(&store, &mid, true, AuthorKind::Cli)
        .unwrap()
        .digest;
    let curves = load_curves(&store, &mid).unwrap();
    assert!(
        curves
            .rows
            .iter()
            .filter(|r| r.freq_hz >= 20_000.0)
            .all(|r| !r.valid),
        "G3-2: bins >= 20 kHz on a 20 kHz sweep must be marked valid=false"
    );
    assert!(
        dig.facts
            .resonances
            .iter()
            .all(|r| r.f_hz >= dig.quality.gate_valid_above_hz && r.f_hz <= 19_200.0),
        "G3-2: resonances must be restricted to [gate_valid_above_hz, sweep_end*0.96], got: {:?}",
        dig.facts.resonances
    );

    let _ = std::fs::remove_dir_all(&root);
}
