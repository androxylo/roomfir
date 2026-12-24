// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Step X7 tests: comparability guard, way-aware normalization & control-band violation,
//! session naked-control drift, hypothesis evaluation & contradicted anomaly, 4-state
//! iteration verdict sequence & problem lifecycle (including sticky accepted/wontfix),
//! top-priority regression cap, and informational L/R pair match + decomposition (D12).

mod support;

use std::collections::BTreeMap;
use std::path::PathBuf;

use roomfir_core::xover::compare::{compare_measurements, evaluate_iteration_verdict};
use roomfir_core::xover::ingest::{ImportMappingItem, import_measurements};
use roomfir_core::xover::null_test::evaluate_null_test;
use roomfir_core::xover::pair::evaluate_pair_match;
use roomfir_core::xover::problems::{load_problems_ledger, update_problem_status};
use roomfir_core::xover::schema::{
    AuthorKind, BandPlanSpec, BlockKind, BlockSpec, ChangeOp, ConfidenceLevel, CrossoverPoint,
    DriverMounting, DriverSpec, ExpectedDirection, ExpectedOutcome, HypothesisResult,
    ImpedanceExpr, InactiveHandling, MeasurementDefaults, MeasurementKind, MicPosition,
    NetworkItem, PartSpec, Polarity, ProblemKind, ProblemSide, ProblemStatus, ProjectGoals, Side,
    SpeakerSpec, StateKind, StateStatus, TargetGoal, TargetGoalKind, TimingBasis, VerdictKind,
    VerdictPriority, WaySpec, XoProject, XoState,
};
use roomfir_core::xover::store::XoProjectStore;
use roomfir_core::xover::units::UnitField;
use roomfir_core::xover::{XO_PROJECT_SCHEMA, XO_STATE_SCHEMA};

use support::xo_synth::{
    DriverModel, GoldenScenarios, SessionOffset, synthesize_ir, write_mono_f32_wav,
};

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(
        format!(
            "roomfir_x7_{tag}_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        )
        .replace(['(', ')', ' '], "_"),
    );
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn make_x7_store(root: &std::path::Path) -> XoProjectStore {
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
    positions.insert(
        "P2".into(),
        MicPosition {
            description: Some("off-axis".into()),
            distance_m: Some(1.0),
            axis: Some("tweeter".into()),
            h_deg: Some(30.0),
            v_deg: Some(0.0),
            nearfield: false,
        },
    );

    let proj = XoProject {
        schema: XO_PROJECT_SCHEMA.into(),
        name: "X7 Compare Test".into(),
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
            tolerance_db: 1.0,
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
            default_position: Some("P1".into()),
            positions,
            repeatability: BTreeMap::new(),
        },
    };

    let mut tw_parts = BTreeMap::new();
    tw_parts.insert(
        "series".into(),
        ImpedanceExpr::Part(PartSpec {
            r: Some(UnitField::text("4.7R")),
            measured: Some(UnitField::text("4.71R")),
            ..Default::default()
        }),
    );
    tw_parts.insert(
        "shunt".into(),
        ImpedanceExpr::Part(PartSpec {
            r: Some(UnitField::text("10R")),
            measured: Some(UnitField::text("10.01R")),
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
            polarity: Polarity::Normal,
            alignment_intent: Some("LR4@2200Hz".into()),
            network: vec![NetworkItem::Block(BlockSpec {
                block: BlockKind::Lpad,
                id: "lpad".into(),
                order: None,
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
    let base_l = XoState {
        schema: XO_STATE_SCHEMA.into(),
        id: "S0001".into(),
        side: Some(Side::Left),
        title: "Baseline".into(),
        parent: None,
        based_on: None,
        asymmetry_reason: None,
        rationale: None,
        created: "2026-12-11".into(),
        author: Some(AuthorKind::Mcp),
        tags: Vec::new(),
        status: StateStatus::Active,
        notes: None,
        change: None,
        kind: StateKind::Passive,
        ways,
    };

    XoProjectStore::init(root, "x7-proj", proj, Some(base_l), None, AuthorKind::Mcp)
        .unwrap()
        .value
}

#[allow(clippy::too_many_arguments)]
fn import_ir(
    store: &XoProjectStore,
    root: &std::path::Path,
    fname: &str,
    ir: &[f64],
    side: Side,
    state: Option<&str>,
    session: &str,
    kind: MeasurementKind,
    ways: Vec<&str>,
    xo: Option<&str>,
    flip: Option<&str>,
    pos: &str,
) -> String {
    let p = root.join(fname);
    write_mono_f32_wav(&p, 48_000, ir).unwrap();
    let mut pol_ov = BTreeMap::new();
    if let Some(fw) = flip {
        pol_ov.insert(fw.to_string(), Polarity::Inverted);
    }
    let item = ImportMappingItem {
        rew_index: 0,
        side,
        state: state.map(String::from),
        session: Some(session.to_string()),
        kind,
        active_ways: ways.into_iter().map(String::from).collect(),
        inactive_handling: InactiveHandling::Disconnected,
        polarity_override: pol_ov,
        crossover: xo.map(String::from),
        position: pos.to_string(),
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
fn end_to_end_four_state_iteration_verdicts_hypothesis_and_problem_lifecycle() {
    let root = temp_dir("lifecycle_4states");
    let store = make_x7_store(&root);

    // State S0001 (baseline): tweeter -2.2 dB shelf + 15° phase error
    let mut spk1 = GoldenScenarios::phase_error_15deg();
    spk1.ways[1].gain_trim_db = -2.2;
    let s1_sum = import_ir(
        &store,
        &root,
        "s1_sum.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk1.eval_sum(&["woofer", "tweeter"], None, f)
        }),
        Side::Left,
        Some("S0001"),
        "SE0001",
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
        "P1",
    );
    let s1_null = import_ir(
        &store,
        &root,
        "s1_null.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk1.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
        }),
        Side::Left,
        Some("S0001"),
        "SE0001",
        MeasurementKind::NullReverse,
        vec!["woofer", "tweeter"],
        Some("X1"),
        Some("tweeter"),
        "P1",
    );
    let _ = evaluate_null_test(&store, &s1_null, Some(&s1_sum), AuthorKind::Mcp).unwrap();

    // State S0003: raise tweeter L-pad series 4.7R -> 3.3R (closes -2.2 dB shelf, keeps 15° phase error)
    let s3 = store
        .create_state_from_ops(
            "S0001",
            vec![ChangeOp::SetValue {
                target: "tweeter.lpad.series".into(),
                from: Some(UnitField::text("4.7R")),
                to: UnitField::text("3.3R"),
            }],
            "Raise tweeter level +2.2 dB".into(),
            Some("Close tweeter shelf".into()),
            Some("Tweeter band up +2.2 dB".into()),
            vec![ExpectedOutcome {
                measurement_kind: "summed".into(),
                band_hz: Some([4400.0, 10_000.0]),
                metric: "level_mean_db".into(),
                direction: ExpectedDirection::Up,
                amount_db: Some(2.2),
                tolerance_db: Some(0.5),
            }],
            None,
            true,
            AuthorKind::Mcp,
        )
        .unwrap()
        .value;
    assert_eq!(s3.id, "S0003");

    let spk3 = GoldenScenarios::phase_error_15deg(); // 0 dB trim (shelf closed), still 15° phase error
    let s3_sum = import_ir(
        &store,
        &root,
        "s3_sum.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk3.eval_sum(&["woofer", "tweeter"], None, f)
        }),
        Side::Left,
        Some("S0003"),
        "SE0001",
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
        "P1",
    );
    let s3_null = import_ir(
        &store,
        &root,
        "s3_null.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk3.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
        }),
        Side::Left,
        Some("S0003"),
        "SE0001",
        MeasurementKind::NullReverse,
        vec!["woofer", "tweeter"],
        Some("X1"),
        Some("tweeter"),
        "P1",
    );
    let _ = evaluate_null_test(&store, &s3_null, Some(&s3_sum), AuthorKind::Mcp).unwrap();

    let c1 = compare_measurements(&store, &s1_sum, &s3_sum, false, None, AuthorKind::Mcp)
        .unwrap()
        .value;
    assert_eq!(c1.verdict, VerdictKind::Improved);
    // Normalization MUST choose woofer passband B2 because tweeter changed (never normalizes away tweeter L-pad!)
    assert_eq!(c1.normalization.as_ref().unwrap().band, "B2");
    assert!(c1.normalization.as_ref().unwrap().ok);
    assert_eq!(c1.hypothesis_check[0].result, HypothesisResult::Met);
    assert!(c1.anomalies.is_empty());

    // State S0004: brand swap with ZERO acoustic change -> NoSignificantChange
    let _s4 = store
        .create_state_from_ops(
            "S0003",
            vec![ChangeOp::ReplacePart {
                target: "tweeter.lpad.shunt".into(),
                part: PartSpec {
                    r: Some(UnitField::text("10R")),
                    measured: Some(UnitField::text("10.01R")),
                    part: Some("Mills MRA-12 10R".into()),
                    ..Default::default()
                },
            }],
            "Swap shunt resistor brand".into(),
            None,
            None,
            Vec::new(),
            None,
            true,
            AuthorKind::Mcp,
        )
        .unwrap()
        .value;
    let s4_sum = import_ir(
        &store,
        &root,
        "s4_sum.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk3.eval_sum(&["woofer", "tweeter"], None, f)
        }),
        Side::Left,
        Some("S0004"),
        "SE0001",
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
        "P1",
    );
    let c2 = compare_measurements(&store, &s3_sum, &s4_sum, false, None, AuthorKind::Mcp)
        .unwrap()
        .value;
    assert_eq!(c2.verdict, VerdictKind::NoSignificantChange);

    // State S0005: align phase (15° -> 3.6°, null deepens -17.6 -> -30 dB)
    let _s5 = store
        .create_state_from_ops(
            "S0004",
            vec![ChangeOp::SetValue {
                target: "tweeter.lpad.series".into(),
                from: Some(UnitField::text("3.3R")),
                to: UnitField::text("3.2R"),
            }],
            "Phase alignment tweak".into(),
            None,
            None,
            Vec::new(),
            None,
            true,
            AuthorKind::Mcp,
        )
        .unwrap()
        .value;
    let spk5 = GoldenScenarios::lr4_aligned();
    let s5_sum = import_ir(
        &store,
        &root,
        "s5_sum.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk5.eval_sum(&["woofer", "tweeter"], None, f)
        }),
        Side::Left,
        Some("S0005"),
        "SE0001",
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
        "P1",
    );
    // First compare S0001 vs S0003 nulls (before S0005's deep null is evaluated) so shallow_null is open
    let _ = compare_measurements(&store, &s1_null, &s3_null, false, None, AuthorKind::Mcp).unwrap();
    let ledger_before = load_problems_ledger(&store).unwrap();
    assert!(
        ledger_before
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::ShallowNull && p.status != ProblemStatus::Resolved)
    );

    let s5_null = import_ir(
        &store,
        &root,
        "s5_null.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk5.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
        }),
        Side::Left,
        Some("S0005"),
        "SE0001",
        MeasurementKind::NullReverse,
        vec!["woofer", "tweeter"],
        Some("X1"),
        Some("tweeter"),
        "P1",
    );
    let _ = evaluate_null_test(&store, &s5_null, Some(&s5_sum), AuthorKind::Mcp).unwrap();

    // Iteration verdict S0003 -> S0005 across summed + null_reverse -> Improved, shallow_null resolved!
    let iter_rep =
        evaluate_iteration_verdict(&store, Side::Left, "S0003", "S0005", "P1", AuthorKind::Mcp)
            .unwrap();
    assert_eq!(iter_rep.verdict, VerdictKind::Improved);
    let ledger_after = load_problems_ledger(&store).unwrap();
    assert!(
        ledger_after
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::ShallowNull
                && p.status == ProblemStatus::Resolved
                && p.resolved_by.as_deref() == Some("S0005")),
        "expected shallow_null resolved by S0005: {:?}",
        ledger_after.problems
    );

    // Sticky status test: mark a problem Accepted -> subsequent comparisons never overwrite it
    let pid = ledger_after.problems[0].id.clone();
    update_problem_status(
        &store,
        &pid,
        ProblemStatus::Accepted,
        Some("ok by ear".into()),
        AuthorKind::Human,
    )
    .unwrap();
    let _ = compare_measurements(&store, &s3_sum, &s5_sum, false, None, AuthorKind::Mcp).unwrap();
    let ledger_sticky = load_problems_ledger(&store).unwrap();
    assert_eq!(
        ledger_sticky
            .problems
            .iter()
            .find(|p| p.id == pid)
            .unwrap()
            .status,
        ProblemStatus::Accepted
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn contradicted_hypothesis_control_band_violation_session_drift_and_d12_pair_isolation() {
    let root = temp_dir("guards_and_d12");
    let store = make_x7_store(&root);

    let spk_flat = GoldenScenarios::lr4_aligned();
    let m_a = import_ir(
        &store,
        &root,
        "a_sum.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk_flat.eval_sum(&["woofer", "tweeter"], None, f)
        }),
        Side::Left,
        Some("S0001"),
        "SE0001",
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
        "P1",
    );

    // Naked control sweep in SE0001
    let wf = DriverModel::default_woofer();
    let _n1 = import_ir(
        &store,
        &root,
        "naked_se1.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| wf.acoustic_response(f)),
        Side::Left,
        None,
        "SE0001",
        MeasurementKind::DriverNaked,
        vec!["woofer"],
        None,
        None,
        "P1",
    );

    // State S0003 expects tweeter UP +1.5 dB, but we feed a measurement where tweeter went DOWN -2.0 dB
    // AND we also add a strong tilt in session SE0002 to trigger BOTH contradicted anomaly AND control-band/session drift!
    let _s3 = store
        .create_state_from_ops(
            "S0001",
            vec![ChangeOp::SetValue {
                target: "tweeter.lpad.series".into(),
                from: Some(UnitField::text("4.7R")),
                to: UnitField::text("3.3R"),
            }],
            "Expect tweeter UP".into(),
            None,
            Some("Tweeter up +1.5 dB".into()),
            vec![ExpectedOutcome {
                measurement_kind: "summed".into(),
                band_hz: Some([4400.0, 10_000.0]),
                metric: "level_mean_db".into(),
                direction: ExpectedDirection::Up,
                amount_db: Some(1.5),
                tolerance_db: Some(0.4),
            }],
            None,
            true,
            AuthorKind::Mcp,
        )
        .unwrap();

    let mut spk_wrong = GoldenScenarios::lr4_aligned();
    spk_wrong.ways[1].gain_trim_db = -2.0; // opposite of expected!
    spk_wrong.session_offset = SessionOffset {
        level_db: 0.0,
        tilt_db_per_dec: -2.5, // big synthetic mic tilt violating control band B2 without canceling -2 dB!
        delta_dist_m: 0.0,
    };
    let m_b = import_ir(
        &store,
        &root,
        "b_sum.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk_wrong.eval_sum(&["woofer", "tweeter"], None, f)
        }),
        Side::Left,
        Some("S0003"),
        "SE0002",
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
        "P1",
    );

    // Drifted naked control sweep in SE0002 (+1.8 dB level drift!)
    let _n2 = import_ir(
        &store,
        &root,
        "naked_se2.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            wf.acoustic_response(f) * 10.0_f64.powf(1.8 / 20.0)
        }),
        Side::Left,
        None,
        "SE0002",
        MeasurementKind::DriverNaked,
        vec!["woofer"],
        None,
        None,
        "P1",
    );

    let comp = compare_measurements(&store, &m_a, &m_b, false, None, AuthorKind::Mcp)
        .unwrap()
        .value;
    assert_eq!(
        comp.hypothesis_check[0].result,
        HypothesisResult::Contradicted
    );
    assert!(
        !comp.anomalies.is_empty(),
        "contradicted expectation must raise anomaly"
    );
    assert!(
        !comp.normalization.as_ref().unwrap().ok,
        "mic tilt must fail control-band check"
    );
    assert!(
        comp.session_check.as_ref().unwrap().drifted,
        "session naked drift must be detected"
    );
    assert_eq!(comp.confidence, ConfidenceLevel::Low);

    // Comparability guard refuses mismatched positions
    let m_p2 = import_ir(
        &store,
        &root,
        "p2_sum.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk_flat.eval_sum(&["woofer", "tweeter"], None, f)
        }),
        Side::Left,
        Some("S0003"),
        "SE0001",
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
        "P2",
    );
    let nc = compare_measurements(&store, &m_a, &m_p2, false, None, AuthorKind::Mcp)
        .unwrap()
        .value;
    assert_eq!(nc.verdict, VerdictKind::NotComparable);

    // D12 test: huge L/R mismatch on right speaker produces informational `pair` report +
    // `side: pair` problem (`deferred_to_fir`) and NEVER alters same-side left verdicts!
    let mut spk_right_diff = GoldenScenarios::lr4_aligned();
    spk_right_diff.ways[1].gain_trim_db = -2.0; // smooth 2 dB tweeter difference between L and R
    let _r_sum = import_ir(
        &store,
        &root,
        "r_sum.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk_right_diff.eval_sum(&["woofer", "tweeter"], None, f)
        }),
        Side::Right,
        Some("S0002"),
        "SE0003",
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
        "P1",
    );
    // Add matching naked & solo on both sides so decomposition runs
    let _r_naked_w = import_ir(
        &store,
        &root,
        "r_naked_w.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| wf.acoustic_response(f)),
        Side::Right,
        None,
        "SE0003",
        MeasurementKind::DriverNaked,
        vec!["woofer"],
        None,
        None,
        "P1",
    );

    let pair_rep = evaluate_pair_match(
        &store,
        MeasurementKind::Summed,
        "P1",
        Some("S0001"),
        Some("S0002"),
        AuthorKind::Mcp,
    )
    .unwrap()
    .value;
    assert!(pair_rep.bands.iter().any(|b| b.exceeds_info_tolerance));
    let ledger_pair = load_problems_ledger(&store).unwrap();
    assert!(
        ledger_pair
            .problems
            .iter()
            .any(|p| p.side == ProblemSide::Pair
                && p.kind == ProblemKind::PairMismatch
                && p.status == ProblemStatus::DeferredToFir),
        "expected informational pair_mismatch with status DeferredToFir"
    );

    // Verify left same-side comparison (identical curve) is STILL NoSignificantChange despite L/R mismatch (D12!)
    let m_a_copy = import_ir(
        &store,
        &root,
        "a_sum_copy.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk_flat.eval_sum(&["woofer", "tweeter"], None, f)
        }),
        Side::Left,
        Some("S0001"),
        "SE0001",
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
        "P1",
    );
    let same_side = compare_measurements(&store, &m_a, &m_a_copy, false, None, AuthorKind::Mcp)
        .unwrap()
        .value;
    assert_eq!(same_side.verdict, VerdictKind::NoSignificantChange);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r5_review_fixes_solo_norm_verdict_not_comparable_recurrence_and_idempotence() {
    use roomfir_core::xover::digest::compute_and_store_digest;
    use roomfir_core::xover::problems::{DetectedProblem, reconcile_detected_problems};
    use roomfir_core::xover::schema::{ProblemKind, ProblemSeverity};

    let root = temp_dir("r5_fixes");
    let store = make_x7_store(&root);

    // 1. C-1 / D-1: Tweeter solo digest anchors ref_level_db on tweeter passband (>3.3 kHz),
    //    AND comparing two tweeter solos with a 3 dB L-pad change preserves the 3 dB delta!
    let spk_a = GoldenScenarios::lr4_aligned();
    let mut spk_b = GoldenScenarios::lr4_aligned();
    spk_b.ways[1].reference_spl_db -= 3.0;
    let m_tw_a = import_ir(
        &store,
        &root,
        "tw_solo_a.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| spk_a.eval_solo("tweeter", f)),
        Side::Left,
        Some("S0001"),
        "SE0001",
        MeasurementKind::DriverSolo,
        vec!["tweeter"],
        None,
        None,
        "P1",
    );
    let _s3 = store
        .create_state_from_ops(
            "S0001",
            vec![ChangeOp::SetValue {
                target: "tweeter.lpad.series".into(),
                from: Some(UnitField::text("4.7R")),
                to: UnitField::text("5.6R"),
            }],
            "Attenuate tweeter 3 dB".into(),
            None,
            None,
            Vec::new(),
            None,
            true,
            AuthorKind::Mcp,
        )
        .unwrap();
    let m_tw_b = import_ir(
        &store,
        &root,
        "tw_solo_b.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| spk_b.eval_solo("tweeter", f)),
        Side::Left,
        Some("S0003"),
        "SE0001",
        MeasurementKind::DriverSolo,
        vec!["tweeter"],
        None,
        None,
        "P1",
    );
    let dig_tw_a = compute_and_store_digest(&store, &m_tw_a, false, AuthorKind::Cli)
        .unwrap()
        .digest;
    // Tweeter passband level should be near 0 dB (not -16 dB from 300-3000 Hz stopband!)
    let tw_pb = dig_tw_a
        .evaluation
        .bands
        .iter()
        .find(|b| b.name.contains("tweeter_passband"))
        .expect("tweeter_passband band must exist");
    assert!(
        tw_pb.metrics.level_mean_db.unwrap().abs() < 2.0,
        "C-1: tweeter solo passband should anchor near 0 dB, got {:?}",
        tw_pb.metrics.level_mean_db
    );
    let solo_cmp = compare_measurements(&store, &m_tw_a, &m_tw_b, false, None, AuthorKind::Mcp)
        .unwrap()
        .value;
    assert!(
        solo_cmp.normalization.is_none(),
        "D-1: driver_solo comparison must not normalize away L-pad level changes"
    );
    let tw_lvl_delta = solo_cmp
        .bands
        .iter()
        .find(|b| b.id == tw_pb.id && b.metric == "level_mean_db")
        .expect("tweeter passband level delta must exist");
    assert!(
        (tw_lvl_delta.delta - (-3.0)).abs() < 0.6,
        "D-1: expected ~-3.0 dB L-pad change on tweeter solo, got {:.2} dB",
        tw_lvl_delta.delta
    );

    // 2. D-27: Cross-side compare MUST error even when force=true
    let m_right = import_ir(
        &store,
        &root,
        "r_sum.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk_a.eval_sum(&["woofer", "tweeter"], None, f)
        }),
        Side::Right,
        Some("S0002"),
        "SE0001",
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
        "P1",
    );
    assert!(
        compare_measurements(&store, &m_tw_a, &m_right, true, None, AuthorKind::Mcp).is_err(),
        "D-27: cross-side compare must fail even with force=true"
    );

    // 3. D-5: active_ways order difference must NOT make measurements NotComparable
    let m_sum_wt = import_ir(
        &store,
        &root,
        "sum_wt.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk_a.eval_sum(&["woofer", "tweeter"], None, f)
        }),
        Side::Left,
        Some("S0001"),
        "SE0001",
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
        "P1",
    );
    let m_sum_tw = import_ir(
        &store,
        &root,
        "sum_tw.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk_a.eval_sum(&["woofer", "tweeter"], None, f)
        }),
        Side::Left,
        Some("S0003"),
        "SE0001",
        MeasurementKind::Summed,
        vec!["tweeter", "woofer"],
        None,
        None,
        "P1",
    );
    let cmp_order =
        compare_measurements(&store, &m_sum_wt, &m_sum_tw, false, None, AuthorKind::Mcp)
            .unwrap()
            .value;
    assert_ne!(
        cmp_order.verdict,
        VerdictKind::NotComparable,
        "D-5: active_ways order difference must not cause NotComparable: {:?}",
        cmp_order.reasons
    );

    // 4. D-6, D-7, D-8, D-10: Resolved ShallowNull recurring -> Regressed (NOT Improving!),
    //    DataQuality higher SNR -> Improving, and duplicate reconciliation is idempotent!
    let sn_prob = DetectedProblem {
        side: ProblemSide::Left,
        kind: ProblemKind::ShallowNull,
        crossover: Some("X1".into()),
        band: Some("xo:X1".into()),
        range_hz: [1100.0, 4400.0],
        title: "Shallow null -12 dB".into(),
        severity: ProblemSeverity::High,
        value: -12.0,
        initial_status: ProblemStatus::Open,
    };
    let d1 = reconcile_detected_problems(
        &store,
        ProblemSide::Left,
        Some("S0001"),
        "M0001",
        std::slice::from_ref(&sn_prob),
        &[ProblemKind::ShallowNull],
        AuthorKind::Cli,
    )
    .unwrap();
    assert_eq!(d1.new.len(), 1);
    // Re-running same measurement is idempotent (D-10)
    let d1_again = reconcile_detected_problems(
        &store,
        ProblemSide::Left,
        Some("S0001"),
        "M0001",
        std::slice::from_ref(&sn_prob),
        &[ProblemKind::ShallowNull],
        AuthorKind::Cli,
    )
    .unwrap();
    assert!(
        d1_again.new.is_empty() && d1_again.improved.is_empty() && d1_again.regressed.is_empty()
    );

    // Resolve on S0003
    let d2 = reconcile_detected_problems(
        &store,
        ProblemSide::Left,
        Some("S0003"),
        "M0002",
        &[],
        &[ProblemKind::ShallowNull],
        AuthorKind::Cli,
    )
    .unwrap();
    assert_eq!(d2.resolved.len(), 1);

    // Recur on S0004 at -12 dB -> MUST be Regressed (NOT Improving from 0.0 sentinel, D-6!)
    let d3 = reconcile_detected_problems(
        &store,
        ProblemSide::Left,
        Some("S0004"),
        "M0003",
        &[sn_prob],
        &[ProblemKind::ShallowNull],
        AuthorKind::Cli,
    )
    .unwrap();
    assert_eq!(
        d3.regressed.len(),
        1,
        "D-6: recurring resolved ShallowNull must be Regressed: {d3:?}"
    );
    assert!(
        d3.improved.is_empty(),
        "D-6: recurring ShallowNull must NOT be Improving"
    );

    // D-7: DataQuality higher SNR is Improving
    let dq1 = DetectedProblem {
        side: ProblemSide::Left,
        kind: ProblemKind::DataQuality,
        crossover: None,
        band: None,
        range_hz: [20.0, 20_000.0],
        title: "Low SNR".into(),
        severity: ProblemSeverity::Medium,
        value: 10.0,
        initial_status: ProblemStatus::Open,
    };
    let mut dq2 = dq1.clone();
    dq2.value = 14.0; // higher SNR = better!
    reconcile_detected_problems(
        &store,
        ProblemSide::Left,
        Some("S0001"),
        "M0010",
        &[dq1],
        &[ProblemKind::DataQuality],
        AuthorKind::Cli,
    )
    .unwrap();
    let dq_delta = reconcile_detected_problems(
        &store,
        ProblemSide::Left,
        Some("S0003"),
        "M0011",
        &[dq2],
        &[ProblemKind::DataQuality],
        AuthorKind::Cli,
    )
    .unwrap();
    assert_eq!(
        dq_delta.improved.len(),
        1,
        "D-7: higher SNR DataQuality must be Improving: {dq_delta:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r2_step5_solo_lpad_verdict_dev_rms_hypothesis_problem_collision_stale_guard_and_comparability() {
    use roomfir_core::xover::problems::{DetectedProblem, reconcile_detected_problems};
    use roomfir_core::xover::schema::{
        ExpectedDirection, ExpectedOutcome, ProblemKind, ProblemSeverity,
    };

    let root = temp_dir("r2_step5");
    let store = make_x7_store(&root);

    // 1. D2-1: Pure ±3 dB tweeter solo L-pad change & +0.4 dB mic drift must NOT give Mixed/Regressed!
    let spk_base = GoldenScenarios::lr4_aligned();
    let mut spk_down3 = GoldenScenarios::lr4_aligned();
    spk_down3.ways[1].reference_spl_db -= 3.0;
    let mut spk_drift04 = GoldenScenarios::lr4_aligned();
    spk_drift04.ways[1].reference_spl_db += 0.4;

    let m_tw_0 = import_ir(
        &store,
        &root,
        "d2_tw0.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk_base.eval_solo("tweeter", f)
        }),
        Side::Left,
        Some("S0001"),
        "SE0001",
        MeasurementKind::DriverSolo,
        vec!["tweeter"],
        None,
        None,
        "P1",
    );
    let s3 = store
        .create_state_from_ops(
            "S0001",
            vec![ChangeOp::SetValue {
                target: "tweeter.lpad.series".into(),
                from: Some(UnitField::text("4.7R")),
                to: UnitField::text("5.6R"),
            }],
            "Attenuate tweeter 3 dB".into(),
            None,
            None,
            Vec::new(),
            None,
            true,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;
    let m_tw_dn = import_ir(
        &store,
        &root,
        "d2_twdn.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk_down3.eval_solo("tweeter", f)
        }),
        Side::Left,
        Some(&s3.id),
        "SE0001",
        MeasurementKind::DriverSolo,
        vec!["tweeter"],
        None,
        None,
        "P1",
    );
    let m_tw_drift = import_ir(
        &store,
        &root,
        "d2_twdr.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk_drift04.eval_solo("tweeter", f)
        }),
        Side::Left,
        Some("S0001"),
        "SE0001",
        MeasurementKind::DriverSolo,
        vec!["tweeter"],
        None,
        None,
        "P1",
    );

    let cmp_dn = compare_measurements(&store, &m_tw_0, &m_tw_dn, false, None, AuthorKind::Cli)
        .unwrap()
        .value;
    assert_eq!(
        cmp_dn.verdict,
        VerdictKind::NoSignificantChange,
        "D2-1: pure -3 dB L-pad level shift on solo must NOT score Regressed/Mixed: {:?}",
        cmp_dn.bands
    );
    let cmp_drift =
        compare_measurements(&store, &m_tw_0, &m_tw_drift, false, None, AuthorKind::Cli)
            .unwrap()
            .value;
    assert_eq!(
        cmp_drift.verdict,
        VerdictKind::NoSignificantChange,
        "D2-1: +0.4 dB broadband mic drift on solo must NOT score Mixed"
    );

    // 2. D2-2: Raising a too-quiet tweeter (-3 -> 0 dB) with expectation `dev_rms_db Down 2.5`
    //    must evaluate Met (against rms_b - rms_a), NOT Contradicted with a polarity anomaly!
    let mut spk_quiet_tw = GoldenScenarios::lr4_aligned();
    spk_quiet_tw.ways[1].reference_spl_db -= 3.0;
    let m_sum_quiet = import_ir(
        &store,
        &root,
        "d2_sum_q.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk_quiet_tw.eval_sum(&["woofer", "tweeter"], None, f)
        }),
        Side::Left,
        Some(&s3.id),
        "SE0001",
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
        "P1",
    );
    let s4 = store
        .create_state_from_ops(
            &s3.id,
            vec![ChangeOp::SetValue {
                target: "tweeter.lpad.series".into(),
                from: Some(UnitField::text("5.6R")),
                to: UnitField::text("4.7R"),
            }],
            "Raise tweeter back to flat".into(),
            None,
            Some("Tweeter band flatness improves".into()),
            vec![ExpectedOutcome {
                measurement_kind: "summed".into(),
                band_hz: Some([4400.0, 10_000.0]),
                metric: "dev_rms_db".into(),
                direction: ExpectedDirection::Down,
                amount_db: Some(2.5),
                tolerance_db: Some(1.0),
            }],
            None,
            true,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;
    let m_sum_flat = import_ir(
        &store,
        &root,
        "d2_sum_f.wav",
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk_base.eval_sum(&["woofer", "tweeter"], None, f)
        }),
        Side::Left,
        Some(&s4.id),
        "SE0001",
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
        "P1",
    );
    let cmp_hyp = compare_measurements(
        &store,
        &m_sum_quiet,
        &m_sum_flat,
        false,
        None,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;
    assert_eq!(cmp_hyp.hypothesis_check.len(), 1);
    assert_eq!(
        cmp_hyp.hypothesis_check[0].result,
        HypothesisResult::Met,
        "D2-2: dev_rms_db Down must evaluate against rms_b - rms_a, got: {:?}",
        cmp_hyp.hypothesis_check[0]
    );
    assert!(
        !cmp_hyp.anomalies.iter().any(|a| a.contains("opposite")),
        "D2-2: must not emit false wiring/polarity anomaly: {:?}",
        cmp_hyp.anomalies
    );

    // 3. D-12: comparing passive (fir=None) vs FIR-tagged (fir=Some) must be NotComparable
    let fir_map = roomfir_core::xover::ingest::ImportMappingItem {
        rew_index: 0,
        side: Side::Left,
        state: Some(s4.id.clone()),
        session: Some("SE0001".into()),
        kind: MeasurementKind::Summed,
        active_ways: vec!["woofer".into(), "tweeter".into()],
        inactive_handling: Default::default(),
        polarity_override: BTreeMap::new(),
        crossover: None,
        position: "P1".into(),
        angle: None,
        drive: None,
        timing: None,
        gating: None,
        mounting: None,
        probe: None,
        fir: Some("F0001".into()),
        conditions: None,
        repeat_of: None,
    };
    let wav_fir = root.join("d2_sum_fir.wav");
    write_mono_f32_wav(
        &wav_fir,
        48_000,
        &synthesize_ir(48_000, 16_384, 512, true, |f| {
            spk_base.eval_sum(&["woofer", "tweeter"], None, f)
        }),
    )
    .unwrap();
    let m_fir = roomfir_core::xover::ingest::import_measurements(
        &store,
        &wav_fir,
        &[fir_map],
        AuthorKind::Cli,
    )
    .unwrap()
    .value[0]
        .id
        .clone();
    let cmp_fir = compare_measurements(&store, &m_sum_flat, &m_fir, false, None, AuthorKind::Cli)
        .unwrap()
        .value;
    assert_eq!(
        cmp_fir.verdict,
        VerdictKind::NotComparable,
        "D-12: passive vs FIR-tagged comparison must be NotComparable"
    );

    // 4. D2-3: two nearby peaks in one digest must open TWO distinct ledger entries (no collapse!)
    let p_a = DetectedProblem {
        side: ProblemSide::Left,
        kind: ProblemKind::Peak,
        crossover: None,
        band: Some("B3".into()),
        range_hz: [840.0, 1190.0],
        title: "peak 1000 Hz".into(),
        severity: ProblemSeverity::Medium,
        value: 4.5,
        initial_status: ProblemStatus::Open,
    };
    let p_b = DetectedProblem {
        side: ProblemSide::Left,
        kind: ProblemKind::Peak,
        crossover: None,
        band: Some("B3".into()),
        range_hz: [965.0, 1365.0],
        title: "peak 1150 Hz".into(),
        severity: ProblemSeverity::Medium,
        value: 4.0,
        initial_status: ProblemStatus::Open,
    };
    let d_two = reconcile_detected_problems(
        &store,
        ProblemSide::Left,
        Some(&s4.id),
        "M0050",
        &[p_a.clone(), p_b],
        &[ProblemKind::Peak],
        AuthorKind::Cli,
    )
    .unwrap();
    assert_eq!(
        d_two.new.len(),
        2,
        "D2-3: two overlapping peaks in one digest must open 2 distinct problems: {d_two:?}"
    );
    assert!(
        d_two.improved.is_empty(),
        "D2-3: must not self-match as improved"
    );

    // 5. D2-5: resolving on M0051 then re-reconciling older M0050 must NOT reopen as Regressed!
    let d_res = reconcile_detected_problems(
        &store,
        ProblemSide::Left,
        Some(&s4.id),
        "M0051",
        &[],
        &[ProblemKind::Peak],
        AuthorKind::Cli,
    )
    .unwrap();
    assert_eq!(d_res.resolved.len(), 2);
    let d_stale = reconcile_detected_problems(
        &store,
        ProblemSide::Left,
        Some(&s4.id),
        "M0050",
        &[p_a],
        &[ProblemKind::Peak],
        AuthorKind::Cli,
    )
    .unwrap();
    assert!(
        d_stale.regressed.is_empty() && d_stale.new.is_empty(),
        "D2-5: stale older measurement M0050 must not reopen resolved problems: {d_stale:?}"
    );

    // 6. D2-11: PairMismatch recurring after resolution MUST emit delta.regressed!
    let pm = DetectedProblem {
        side: ProblemSide::Pair,
        kind: ProblemKind::PairMismatch,
        crossover: None,
        band: Some("B4".into()),
        range_hz: [3300.0, 10_000.0],
        title: "L/R mismatch 2.2 dB".into(),
        severity: ProblemSeverity::Low,
        value: 2.2,
        initial_status: ProblemStatus::DeferredToFir,
    };
    let _ = reconcile_detected_problems(
        &store,
        ProblemSide::Pair,
        None,
        "M0060",
        std::slice::from_ref(&pm),
        &[ProblemKind::PairMismatch],
        AuthorKind::Cli,
    )
    .unwrap();
    let _ = reconcile_detected_problems(
        &store,
        ProblemSide::Pair,
        None,
        "M0061",
        &[],
        &[ProblemKind::PairMismatch],
        AuthorKind::Cli,
    )
    .unwrap();
    let pm_recur = reconcile_detected_problems(
        &store,
        ProblemSide::Pair,
        None,
        "M0062",
        &[pm],
        &[ProblemKind::PairMismatch],
        AuthorKind::Cli,
    )
    .unwrap();
    assert_eq!(
        pm_recur.regressed.len(),
        1,
        "D2-11: recurring resolved PairMismatch must emit delta.regressed: {pm_recur:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r3_step6_summed_crossover_tag_gating_unobservable_ledger_stopband_and_rebuild() {
    use roomfir_core::xover::bands::derive_band_plan;
    use roomfir_core::xover::digest::compute_and_store_digest;
    use roomfir_core::xover::problems::{
        DetectedProblem, rebuild_problems_ledger, reconcile_detected_problems,
        reconcile_problems_for_digest,
    };
    use roomfir_core::xover::schema::{GatingMeta, MicMeta, ProblemSeverity};

    let root = temp_dir("r3_step6");
    let store = make_x7_store(&root);
    let proj = store.load_project().unwrap();

    let spk = GoldenScenarios::lr4_aligned();
    let ir_sum = synthesize_ir(48_000, 16_384, 512, true, |f| {
        spk.eval_sum(&["woofer", "tweeter"], None, f)
    });

    // 1. D3-1: Summed measurement with crossover=None vs summed with crossover=Some("X1") MUST be
    //    comparable (NOT NotComparable!) AND matched by evaluate_iteration_verdict!
    let s3 = store
        .create_state_from_ops(
            "S0001",
            vec![ChangeOp::AddBlock {
                way: "tweeter".into(),
                after: "start".into(),
                block: NetworkItem::Block(BlockSpec {
                    block: BlockKind::SeriesResistor,
                    id: "T_TRIM".into(),
                    order: None,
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
                    parts: BTreeMap::from([(
                        "R".into(),
                        ImpedanceExpr::Part(PartSpec {
                            r: Some(UnitField::text("2.2R")),
                            ..PartSpec::default()
                        }),
                    )]),
                }),
            }],
            "tweeter trim".into(),
            None,
            None,
            Vec::new(),
            None,
            true,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;
    let m_none = import_ir(
        &store,
        &root,
        "s1_sum_none.wav",
        &ir_sum,
        Side::Left,
        Some("S0001"),
        "SE0001",
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        None,
        None,
        "P1",
    );
    let m_x1 = import_ir(
        &store,
        &root,
        "s3_sum_x1.wav",
        &ir_sum,
        Side::Left,
        Some(&s3.id),
        "SE0001",
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        Some("X1"),
        None,
        "P1",
    );
    let cmp_xo = compare_measurements(&store, &m_none, &m_x1, false, None, AuthorKind::Cli)
        .unwrap()
        .value;
    assert_ne!(
        cmp_xo.verdict,
        VerdictKind::NotComparable,
        "D3-1: summed None vs Some(X1) must be comparable: {:?}",
        cmp_xo.reasons
    );
    let iter_rep =
        evaluate_iteration_verdict(&store, Side::Left, "S0001", &s3.id, "P1", AuthorKind::Cli)
            .unwrap();
    assert_eq!(
        iter_rep.comparisons.len(),
        1,
        "D3-1: iteration verdict must match summed None vs Some(X1)"
    );

    // 2. G3-4 / D3-9: Ungated vs 4.5 ms gated comparison MUST be NotComparable (unless forced)!
    let m_gated = import_ir(
        &store,
        &root,
        "s3_sum_gated.wav",
        &ir_sum,
        Side::Left,
        Some(&s3.id),
        "SE0001",
        MeasurementKind::Summed,
        vec!["woofer", "tweeter"],
        Some("X1"),
        None,
        "P1",
    );
    let mut meta_g = roomfir_core::xover::ingest::load_measurement_meta(&store, &m_gated).unwrap();
    meta_g.gating = Some(GatingMeta { window_ms: 4.5 });
    // Also set mic.cal to test G3-10 (applied mic cal must NOT say "mic calibration state is Unknown")
    meta_g.mic = Some(MicMeta {
        cal: "7211809.txt".into(),
        cal_sha256: Some("abc123".into()),
        angle_deg: Some(0.0),
    });
    std::fs::write(
        store
            .root()
            .join("measurements")
            .join(&m_gated)
            .join("meta.yaml"),
        serde_yaml::to_string(&meta_g).unwrap(),
    )
    .unwrap();
    let dig_g = compute_and_store_digest(&store, &m_gated, true, AuthorKind::Cli)
        .unwrap()
        .digest;
    assert!(
        !dig_g
            .quality
            .reasons
            .iter()
            .any(|r| r.contains("mic calibration state is")),
        "G3-10: applied mic.cal='7211809.txt' must not report Unknown mic cal: {:?}",
        dig_g.quality.reasons
    );

    let cmp_gate = compare_measurements(&store, &m_none, &m_gated, false, None, AuthorKind::Cli)
        .unwrap()
        .value;
    assert_eq!(
        cmp_gate.verdict,
        VerdictKind::NotComparable,
        "G3-4/D3-9: ungated vs 4.5 ms gated must be NotComparable"
    );
    assert!(
        cmp_gate.reasons.iter().any(|r| r.contains("gating")),
        "D3-9: expected gating mismatch reason, got: {:?}",
        cmp_gate.reasons
    );

    // 3. G3-1 / D3-7: 4.5 ms gated capture (valid >= 333 Hz) MUST NOT resolve an open 80-150 Hz LF peak!
    let lf_prob = DetectedProblem {
        side: ProblemSide::Left,
        kind: ProblemKind::Peak,
        crossover: None,
        band: Some("lf".into()),
        range_hz: [70.0, 140.0],
        title: "LF room peak at 100 Hz (+6.0 dB)".into(),
        severity: ProblemSeverity::High,
        value: 6.0,
        initial_status: ProblemStatus::Open,
    };
    let _ = reconcile_detected_problems(
        &store,
        ProblemSide::Left,
        Some("S0001"),
        &m_none,
        &[lf_prob],
        &[ProblemKind::Peak],
        AuthorKind::Cli,
    )
    .unwrap();
    let bands = derive_band_plan(&proj);
    let delta_g =
        reconcile_problems_for_digest(&store, &dig_g, &proj, &bands, AuthorKind::Cli).unwrap();
    assert!(
        delta_g.resolved.is_empty(),
        "G3-1/D3-7: 4.5 ms gated capture (>=333 Hz) must NOT resolve 70-140 Hz LF problem! delta={delta_g:?}"
    );
    let ledger_after = load_problems_ledger(&store).unwrap();
    let lf_entry = ledger_after
        .problems
        .iter()
        .find(|p| p.range_hz == [70.0, 140.0])
        .expect("LF problem still present");
    assert_ne!(
        lf_entry.status,
        ProblemStatus::Resolved,
        "G3-1/D3-7: LF problem must remain Open (unobservable under 4.5 ms gate)"
    );

    // 4. G3-17: rebuild_problems_ledger cleanly rebuilds ledger from measurement digests
    let rebuilt = rebuild_problems_ledger(&store, AuthorKind::Cli).unwrap();
    assert!(rebuilt.problems.iter().all(|p| p.history.len() <= 5));

    let _ = std::fs::remove_dir_all(&root);
}
