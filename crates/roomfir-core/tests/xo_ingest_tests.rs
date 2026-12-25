// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Step X4 tests: ordered `.mdat` entries, FRD/ZMA parsers, name-pattern mapping helper,
//! strict mapping validation, effective polarity, raw SHA-256 deduplication, D11 800 Hz
//! tweeter floor warnings, and D10 LCR warnings.

mod support;

use std::collections::BTreeMap;
use std::path::PathBuf;

use roomfir_core::io::fallback::{parse_frd, parse_zma};
use roomfir_core::io::mdat::load_mdat_entries;
use roomfir_core::xover::ingest::{
    ImportMappingItem, LoadedMeasurementData, import_measurements, list_measurements,
    list_source_entries, load_measurement_data, propose_mapping_from_name,
};
use roomfir_core::xover::schema::{
    AuthorKind, BandPlanSpec, BlockKind, BlockSpec, CrossoverPoint, DriverMounting, DriverSpec,
    ImpedanceExpr, InactiveHandling, MeasurementDefaults, MeasurementKind, MicPosition,
    NetworkItem, PartSpec, Polarity, ProbeSpec, ProjectGoals, Side, SpeakerSpec, StateKind,
    StateStatus, TargetGoal, TargetGoalKind, TimingBasis, VerdictPriority, WaySpec, XoProject,
    XoState,
};
use roomfir_core::xover::store::XoProjectStore;
use roomfir_core::xover::units::UnitField;
use roomfir_core::xover::{TWEETER_MIN_SWEEP_HZ, XO_PROJECT_SCHEMA, XO_STATE_SCHEMA};

use support::xo_synth::{
    DriverModel, GoldenScenarios, format_rew_fr_txt, log_freq_grid, sample_frequency_response,
    synthesize_ir, write_mono_f32_wav,
};

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(
        format!(
            "roomfir_x4_{tag}_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        )
        .replace(['(', ')', ' '], "_"),
    );
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn make_store_with_2way(root: &std::path::Path) -> XoProjectStore {
    let mut drivers = BTreeMap::new();
    for w in ["woofer", "tweeter"] {
        drivers.insert(
            w.to_string(),
            DriverSpec {
                model: format!("Test {w}"),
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
    let proj = XoProject {
        schema: XO_PROJECT_SCHEMA.to_string(),
        name: "X4 Ingest Test".into(),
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
    };

    // Baseline state with nominal-only tweeter HP cap (to exercise D10 warning) & inverted tweeter
    let mut tw_parts = BTreeMap::new();
    tw_parts.insert(
        "C1".into(),
        ImpedanceExpr::Part(PartSpec {
            c: Some(UnitField::text("6.8uF")),
            ..Default::default()
        }),
    );
    let mut ways = BTreeMap::new();
    ways.insert(
        "woofer".into(),
        WaySpec {
            driver: "woofer".into(),
            polarity: Polarity::Normal,
            alignment_intent: Some("LR4@2200Hz".into()),
            network: Vec::new(),
        },
    );
    ways.insert(
        "tweeter".into(),
        WaySpec {
            driver: "tweeter".into(),
            polarity: Polarity::Inverted,
            alignment_intent: Some("LR4@2200Hz".into()),
            network: vec![NetworkItem::Block(BlockSpec {
                block: BlockKind::Highpass,
                id: "HP".into(),
                order: Some(1),
                topology: None,
                role: None,
                kind: None,
                target: None,
                target_hz: None,
                target_db: None,
                mode: None,
                alignment_intent: None,
                intent: None,
                bypassed: None,
                parts: tw_parts,
            })],
        },
    );
    let left_base = XoState {
        schema: XO_STATE_SCHEMA.to_string(),
        id: "S0001".into(),
        side: Some(Side::Left),
        title: "Baseline".into(),
        parent: None,
        based_on: None,
        asymmetry_reason: None,
        rationale: None,
        created: "2026-12-11".into(),
        author: Some(AuthorKind::Cli),
        tags: Vec::new(),
        status: StateStatus::Active,
        notes: None,
        change: None,
        kind: StateKind::Passive,
        ways,
    };

    XoProjectStore::init(
        root,
        "x4-proj",
        proj,
        Some(left_base),
        None,
        AuthorKind::Cli,
    )
    .unwrap()
    .value
}

fn base_mapping(kind: MeasurementKind, active_ways: Vec<&str>) -> ImportMappingItem {
    ImportMappingItem {
        rew_index: 0,
        side: Side::Left,
        state: if kind.is_networkless() {
            None
        } else {
            Some("S0001".into())
        },
        session: Some("SE0001".into()),
        kind,
        active_ways: active_ways.into_iter().map(String::from).collect(),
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
    }
}

#[test]
fn frd_and_zma_parsers_and_name_pattern_helper() {
    let frd_txt = "* comment\n20.0 82.1 -15.0\n100.0 85.4 -5.0\n1000.0 87.0 0.0\n";
    let fr = parse_frd(frd_txt, "woofer.frd").unwrap();
    assert_eq!(fr.freqs_hz.len(), 3);
    assert!(fr.phase_deg.is_some());

    let zma_txt = "; ZMA file\n20.0 6.1 10.2\n42.0 48.5 0.1\n1000.0 7.2 18.4\n";
    let z = parse_zma(zma_txt, "woofer.zma").unwrap();
    assert_eq!(z.freqs_hz.len(), 3);
    assert!((z.mag_ohm[1] - 48.5).abs() < 1e-9);
    // Reject non-positive impedance and non-monotonic frequency
    assert!(parse_zma("20.0 -5.0 0.0\n40.0 6.0 0.0\n", "bad.zma").is_err());
    assert!(parse_zma("100.0 6.0\n50.0 6.0\n", "bad_order.zma").is_err());

    let p = propose_mapping_from_name("S4 left null tw normal P1", None);
    assert_eq!(p.side, Some(Side::Left));
    assert_eq!(p.state.as_deref(), Some("S0004"));
    assert_eq!(p.kind, Some(MeasurementKind::NullReverse));
    assert!(p.active_ways.contains(&"tweeter".to_string()));
}

#[test]
fn ingest_session_dedup_effective_polarity_d10_d11_and_rejections() {
    let root = temp_dir("session");
    let store = make_store_with_2way(&root);
    let proj = store.load_project().unwrap();

    // Synthesize WAV (summed), REW .txt (null_reverse), .frd (tweeter naked safe >= 800 Hz
    // AND unsafe < 800 Hz), and .zma (impedance)
    let spk = GoldenScenarios::lr4_aligned();
    let ir_sum = synthesize_ir(48_000, 8192, 256, true, |f| {
        spk.eval_sum(&["woofer", "tweeter"], None, f)
    });
    let sum_wav = root.join("S1_left_summed_P1.wav");
    write_mono_f32_wav(&sum_wav, 48_000, &ir_sum).unwrap();

    let grid_full = log_freq_grid(20.0, 20_000.0, 48);
    let fr_null = sample_frequency_response(&grid_full, |f| {
        spk.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
    });
    let null_txt = root.join("S1_left_null_P1.txt");
    std::fs::write(&null_txt, format_rew_fr_txt("S1 null", &fr_null)).unwrap();

    let tw = DriverModel::default_tweeter();
    let grid_safe = log_freq_grid(TWEETER_MIN_SWEEP_HZ, 20_000.0, 48);
    let fr_tw_safe = sample_frequency_response(&grid_safe, |f| tw.acoustic_response(f));
    let tw_safe_frd = root.join("tweeter_naked_safe.frd");
    std::fs::write(&tw_safe_frd, format_rew_fr_txt("tw safe", &fr_tw_safe)).unwrap();

    let fr_tw_unsafe = sample_frequency_response(&grid_full, |f| tw.acoustic_response(f));
    let tw_unsafe_frd = root.join("tweeter_naked_unsafe.frd");
    std::fs::write(
        &tw_unsafe_frd,
        format_rew_fr_txt("tw unsafe", &fr_tw_unsafe),
    )
    .unwrap();

    let wf_zma = root.join("woofer_imp.zma");
    let mut zma_buf = String::new();
    for &f in &[20.0, 42.0, 100.0, 1000.0, 10_000.0] {
        let z = DriverModel::default_woofer().impedance(f);
        zma_buf.push_str(&format!(
            "{f:.2} {:.4} {:.2}\n",
            z.norm(),
            z.arg().to_degrees()
        ));
    }
    std::fs::write(&wf_zma, zma_buf).unwrap();

    // 1. list_source_entries works on WAV, TXT, FRD, ZMA
    let listed = list_source_entries(&sum_wav, Some(&proj)).unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].has_ir);
    assert_eq!(listed[0].proposed.kind, Some(MeasurementKind::Summed));

    // 2. Import summed WAV twice -> raw SHA-256 deduplicated (only 1 file in raw/ for this hash)
    let m_sum = base_mapping(MeasurementKind::Summed, vec!["woofer", "tweeter"]);
    let r1 = import_measurements(
        &store,
        &sum_wav,
        std::slice::from_ref(&m_sum),
        AuthorKind::Mcp,
    )
    .unwrap();
    assert_eq!(r1.value[0].id, "M0001");
    // D10 warning surfaced because S0001 tweeter HP cap has no LCR measured value
    assert!(
        r1.warnings.iter().any(|w| w.contains("no LCR value")),
        "expected D10 warning, got {:?}",
        r1.warnings
    );

    let r2 = import_measurements(&store, &sum_wav, &[m_sum], AuthorKind::Mcp).unwrap();
    assert_eq!(r2.value[0].id, "M0002");
    assert_eq!(r1.value[0].source.file, r2.value[0].source.file);
    assert_eq!(r1.value[0].source.sha256, r2.value[0].source.sha256);

    // 3. Import null_reverse: S0001 tweeter is Inverted, so polarity_override { tweeter: normal }
    // flips it to effective Normal!
    let mut m_null = base_mapping(MeasurementKind::NullReverse, vec!["woofer", "tweeter"]);
    m_null.crossover = Some("X1".into());
    m_null
        .polarity_override
        .insert("tweeter".into(), Polarity::Normal);
    let r_null = import_measurements(&store, &null_txt, &[m_null], AuthorKind::Mcp).unwrap();
    assert_eq!(
        r_null.value[0].effective_polarity["woofer"],
        Polarity::Normal
    );
    assert_eq!(
        r_null.value[0].effective_polarity["tweeter"],
        Polarity::Normal
    );

    // 4. D11 tweeter floor: safe >= 800 Hz has NO sub-800Hz data_quality warning; unsafe < 800 Hz DOES!
    let mut m_tw_safe = base_mapping(MeasurementKind::DriverNaked, vec!["tweeter"]);
    m_tw_safe.mounting = Some(DriverMounting::InCabinet);
    let r_safe =
        import_measurements(&store, &tw_safe_frd, &[m_tw_safe.clone()], AuthorKind::Mcp).unwrap();
    assert!(
        !r_safe
            .warnings
            .iter()
            .any(|w| w.contains("swept below the 800 Hz")),
        "unexpected sub-800Hz warning on >= 800 Hz tweeter sweep: {:?}",
        r_safe.warnings
    );

    let r_unsafe =
        import_measurements(&store, &tw_unsafe_frd, &[m_tw_safe], AuthorKind::Mcp).unwrap();
    assert!(
        r_unsafe
            .warnings
            .iter()
            .any(|w| w.contains("swept below the 800 Hz")),
        "expected D11 sub-800Hz warning, got {:?}",
        r_unsafe.warnings
    );

    // 5. Probe measurement with valid probe R
    let mut m_probe = base_mapping(MeasurementKind::NakedProbe, vec!["tweeter"]);
    m_probe.probe = Some(ProbeSpec {
        r: UnitField::text("10R"),
        measured: Some(UnitField::text("9.96R")),
    });
    let r_probe = import_measurements(&store, &tw_safe_frd, &[m_probe], AuthorKind::Mcp).unwrap();
    assert_eq!(r_probe.value[0].kind, MeasurementKind::NakedProbe);

    // 6. ZMA impedance import & reload round-trip
    let mut m_imp = base_mapping(MeasurementKind::Impedance, vec!["woofer"]);
    m_imp.state = None;
    let r_imp = import_measurements(&store, &wf_zma, &[m_imp], AuthorKind::Mcp).unwrap();
    let loaded_z = load_measurement_data(&store, &r_imp.value[0]).unwrap();
    assert!(matches!(loaded_z, LoadedMeasurementData::Impedance(z) if z.freqs_hz.len() == 5));

    // Reload WAV measurement round-trip
    let loaded_wav = load_measurement_data(&store, &r1.value[0]).unwrap();
    assert!(matches!(loaded_wav, LoadedMeasurementData::Acoustic(m) if m.ir.is_some()));

    assert_eq!(list_measurements(&store).unwrap().len(), 7);

    // 7. Rejection cases (§11 X4 tests)
    // a) null_reverse without override
    let mut bad_null = base_mapping(MeasurementKind::NullReverse, vec!["woofer", "tweeter"]);
    bad_null.crossover = Some("X1".into());
    assert!(import_measurements(&store, &null_txt, &[bad_null], AuthorKind::Cli).is_err());

    // b) driver_solo with 2 active ways
    let bad_solo = base_mapping(MeasurementKind::DriverSolo, vec!["woofer", "tweeter"]);
    assert!(import_measurements(&store, &sum_wav, &[bad_solo], AuthorKind::Cli).is_err());

    // c) unknown position
    let mut bad_pos = base_mapping(MeasurementKind::Summed, vec!["woofer", "tweeter"]);
    bad_pos.position = "NO_SUCH_POS".into();
    assert!(import_measurements(&store, &sum_wav, &[bad_pos], AuthorKind::Cli).is_err());

    // d) driver_naked with non-null state
    let mut bad_naked = base_mapping(MeasurementKind::DriverNaked, vec!["woofer"]);
    bad_naked.state = Some("S0001".into());
    assert!(import_measurements(&store, &sum_wav, &[bad_naked], AuthorKind::Cli).is_err());

    // e) naked_probe missing probe R
    let bad_probe = base_mapping(MeasurementKind::NakedProbe, vec!["woofer"]);
    assert!(import_measurements(&store, &sum_wav, &[bad_probe], AuthorKind::Cli).is_err());

    // f) cross-side state (S0002 is right, mapping says left)
    let mut bad_side = base_mapping(MeasurementKind::Summed, vec!["woofer", "tweeter"]);
    bad_side.state = Some("S0002".into());
    assert!(import_measurements(&store, &sum_wav, &[bad_side], AuthorKind::Cli).is_err());

    // g) ZMA imported with non-impedance kind
    let bad_zma_kind = base_mapping(MeasurementKind::DriverSolo, vec!["woofer"]);
    assert!(import_measurements(&store, &wf_zma, &[bad_zma_kind], AuthorKind::Cli).is_err());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn optional_real_mdat_entries_listing_if_present() {
    let local_sample = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../samples/rs225_2.mdat");
    let sample = if local_sample.is_file() && !support::corpus::is_lfs_pointer(&local_sample) {
        local_sample
    } else if let Some(p) = support::corpus::find_named(
        "optional_real_mdat_entries_listing_if_present",
        "rs225_2.mdat",
    ) {
        p
    } else {
        return;
    };
    let entries = load_mdat_entries(&sample).unwrap();
    assert!(!entries.is_empty());
    for (i, e) in entries.iter().enumerate() {
        assert_eq!(e.rew_index, i);
        assert!(!e.name.is_empty());
    }
}
