// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Step X11 tests:
//! 1. `xo_report` Markdown + vector SVG generation, XML well-formedness & XSS sanitization,
//!    plus verification of the checked-in `samples/xo/example_2way.xoproj` example project.
//! 2. Adversarial / fuzz-style hardening of unit grammar, YAML validator, and NTFS path guards.
//! 3. 100-measurement performance check: `project_status < 200 ms`, full `refresh_digests < 30 s`.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use roomfir_core::xover::XO_PROJECT_SCHEMA;
use roomfir_core::xover::digest::{RefreshScope, compute_and_store_digest, refresh_digests};
use roomfir_core::xover::ingest::{ImportMappingItem, import_measurements};
use roomfir_core::xover::plan::project_status;
use roomfir_core::xover::provenance::{now_utc_iso8601, validate_ntfs_safe_name};
use roomfir_core::xover::report::generate_xo_report;
use roomfir_core::xover::schema::{
    AuthorKind, BandPlanSpec, CrossoverPoint, DriverDatasheet, DriverSpec, MeasurementDefaults,
    MeasurementKind, MicMeta, MicPosition, Polarity, ProjectGoals, Side, SpeakerSpec, TargetGoal,
    TargetGoalKind, TimingBasis, VerdictPriority, XoMeasurementMeta, XoProject,
};
use roomfir_core::xover::simulate::simulate_state;
use roomfir_core::xover::store::XoProjectStore;
use roomfir_core::xover::units::parse_any_quantity;
use roomfir_core::xover::validate::{validate_project, validate_state, validate_yaml_str};

fn write_compact_fr_txt(path: &Path, offset_db: f64, is_null: bool) {
    let mut f = File::create(path).unwrap();
    writeln!(f, "* X11 synthetic FR").unwrap();
    for i in 0..160 {
        let freq = 20.0 * (20_000.0 / 20.0_f64).powf(i as f64 / 159.0);
        let spl = if is_null {
            let dist = ((freq / 2200.0).ln() / 0.18).powi(2);
            85.0 + offset_db - 26.0 * (-dist).exp()
        } else {
            85.0 + offset_db + 0.3 * (freq / 500.0).ln().sin()
        };
        writeln!(f, "{freq:.2} {spl:.3} 0.0").unwrap();
    }
}

#[test]
fn x11_example_project_validates_and_xo_report_emits_clean_markdown_and_svg() {
    // 1. Validate checked-in samples/xo/example_2way.xoproj
    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let ex_dir = workspace_root.join("samples/xo/example_2way.xoproj");
    assert!(
        ex_dir.join("project.yaml").is_file(),
        "example project missing at {}",
        ex_dir.display()
    );
    let ex_store = XoProjectStore::open(&ex_dir).expect("open example project");
    let ex_proj = ex_store.load_project().unwrap();
    let proj_rep = validate_project(&ex_proj);
    assert!(
        proj_rep.valid,
        "example project.yaml invalid: {:?}",
        proj_rep.errors
    );
    for sid in ["S0001", "S0002"] {
        let st = ex_store.load_state(sid).unwrap();
        let st_rep = validate_state(&st, Some(&ex_proj));
        assert!(st_rep.valid, "example {sid} invalid: {:?}", st_rep.errors);
    }

    // 2. Generate report into a temp dir with XML-dangerous project name to verify escaping
    let mut tmp = PathBuf::from(std::env::temp_dir());
    tmp.push(format!("roomfir_xo_x11_report_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let mut proj = ex_proj.clone();
    proj.name = "Monitor <script>alert('x')</script> & | Pipe".to_string();
    let store = XoProjectStore::init(
        &tmp,
        "report-demo",
        proj,
        Some(ex_store.load_state("S0001").unwrap()),
        Some(ex_store.load_state("S0002").unwrap()),
        AuthorKind::Cli,
    )
    .unwrap()
    .value;

    let sum_p = tmp.join("sum.txt");
    let null_p = tmp.join("null.txt");
    write_compact_fr_txt(&sum_p, 0.0, false);
    write_compact_fr_txt(&null_p, 0.0, true);

    let m_sum = import_measurements(
        &store,
        &sum_p,
        &[ImportMappingItem {
            rew_index: 0,
            side: Side::Left,
            state: Some("S0001".into()),
            session: None,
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
            fir: None,
            conditions: None,
            repeat_of: None,
        }],
        AuthorKind::Cli,
    )
    .unwrap()
    .value;
    compute_and_store_digest(&store, &m_sum[0].id, false, AuthorKind::Cli).unwrap();

    let mut pol_ov = BTreeMap::new();
    pol_ov.insert("tweeter".into(), Polarity::Inverted);
    let m_null = import_measurements(
        &store,
        &null_p,
        &[ImportMappingItem {
            rew_index: 0,
            side: Side::Left,
            state: Some("S0001".into()),
            session: None,
            kind: MeasurementKind::NullReverse,
            active_ways: vec!["woofer".into(), "tweeter".into()],
            inactive_handling: Default::default(),
            polarity_override: pol_ov,
            crossover: Some("X1".into()),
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
    .value;
    compute_and_store_digest(&store, &m_null[0].id, false, AuthorKind::Cli).unwrap();

    let rep = generate_xo_report(&store, Some(Side::Left), Some("S0001"), None)
        .expect("generate_xo_report should succeed");
    assert_eq!(
        rep.chart_paths.len(),
        3,
        "expected summed_and_null.svg + electrical_transfer.svg + impedance.svg"
    );

    let md = fs::read_to_string(&rep.markdown_path).unwrap();
    assert!(md.contains("## Step-by-Step Build & Design Log"));
    assert!(md.contains("## Chronological Project Journal"));
    assert!(md.contains("## State Tree"));
    assert!(md.contains("## Current Circuit Description"));
    assert!(md.contains("## Problems Ledger"));
    assert!(md.contains("## Comparison & Verdict History"));
    // Best/current schematic must appear at the very top, ahead of overview, charts, and build log.
    let pos_sched = md.find("## Current Circuit Description").unwrap();
    let pos_overview = md.find("## Project Overview").unwrap();
    let pos_charts = md.find("## Acoustic & Electrical Curves").unwrap();
    let pos_log = md.find("## Step-by-Step Build & Design Log").unwrap();
    assert!(
        pos_sched < pos_overview && pos_overview < pos_charts && pos_charts < pos_log,
        "expected schematic at top before overview/charts/log (got {pos_sched}, {pos_overview}, {pos_charts}, {pos_log})"
    );
    assert!(md.contains("charts/report-demo_left_summed_and_null.svg"));
    assert!(md.contains("charts/report-demo_left_electrical_transfer.svg"));
    assert!(md.contains("charts/report-demo_left_impedance.svg"));
    assert!(
        !md.contains("<script>"),
        "Markdown must escape raw '<script>' tags"
    );
    assert!(
        md.contains("&lt;script&gt;"),
        "expected HTML-escaped title in Markdown"
    );

    for cp in &rep.chart_paths {
        let svg = fs::read_to_string(cp).unwrap();
        assert!(svg.starts_with("<svg ") && svg.trim_end().ends_with("</svg>"));
        assert!(
            !svg.contains("<script>"),
            "SVG must escape raw '<script>' tags"
        );
        assert!(
            svg.contains("&lt;script&gt;"),
            "expected XML-escaped title in SVG"
        );
    }

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn x11_adversarial_parser_validator_and_path_hardening_never_panics() {
    let weird_units = [
        "",
        "   ",
        "42",
        "NaN",
        "inf",
        "1e999R",
        "-5uF",
        "0R",
        "3R3R3",
        "10mHextra",
        "\0\n\r\t",
        "🔥🔥🔥",
        "999999999999999999999999999999999999999999999999999999999999uF",
    ];
    for s in weird_units {
        let _ = parse_any_quantity(s);
    }

    let weird_yamls = [
        "",
        ":::invalid{{{",
        "schema: roomfir.xo_state/1\n",
        "schema: roomfir.xo_project/1\nname: 123\n",
        "schema: unknown/999\nfoo: bar\n",
        "schema: roomfir.xo_state/1\nid: S0001\nside: left\ntitle: t\ncreated: x\nkind: passive\nways:\n  woofer:\n    driver: woofer\n    polarity: normal\n    network:\n      - block: lowpass\n        id: B1\n        order: 99\n        parts:\n          L1: { L: 1.5 }\n",
        "- [ - [ - [ - [ ] ] ] ]",
    ];
    for y in weird_yamls {
        let _ = validate_yaml_str(y, None);
    }

    for bad_name in [
        "",
        "..",
        "../evil",
        "a/b",
        "a\\b",
        "CON",
        "NUL",
        "COM1",
        "LPT9",
        ".hidden",
        "trailing.",
        "trailing ",
        "bad:colon",
    ] {
        assert!(
            validate_ntfs_safe_name(bad_name).is_err(),
            "expected NTFS guard to reject '{bad_name}'"
        );
    }
}

#[test]
fn x11_performance_100_measurements_status_under_200ms_and_full_refresh_under_30s() {
    let mut tmp = PathBuf::from(std::env::temp_dir());
    tmp.push(format!("roomfir_xo_x11_perf100_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let mut drivers = BTreeMap::new();
    for w in ["woofer", "tweeter"] {
        drivers.insert(
            w.into(),
            DriverSpec {
                model: format!("{w} perf"),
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
            description: Some("1m".into()),
            distance_m: Some(1.0),
            axis: Some("tweeter".into()),
            h_deg: Some(0.0),
            v_deg: Some(0.0),
            nearfield: false,
        },
    );
    let proj = XoProject {
        schema: XO_PROJECT_SCHEMA.into(),
        name: "Perf 100".into(),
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
    let store = XoProjectStore::init(&tmp, "perf-100", proj, None, None, AuthorKind::Cli)
        .unwrap()
        .value;

    let src_file = tmp.join("fr_perf.txt");
    write_compact_fr_txt(&src_file, 0.0, false);

    // Import 100 measurements (deduplicated raw file, 100 meta.yaml folders)
    let mappings: Vec<ImportMappingItem> = (0..100)
        .map(|_| ImportMappingItem {
            rew_index: 0,
            side: Side::Left,
            state: Some("S0001".into()),
            session: None,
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
            fir: None,
            conditions: None,
            repeat_of: None,
        })
        .collect();
    let imported = import_measurements(&store, &src_file, &mappings, AuthorKind::Cli)
        .unwrap()
        .value;
    assert_eq!(imported.len(), 100);

    // 1. Full digest refresh over all 100 measurements must finish < 30 s
    let t_ref = Instant::now();
    let refreshed = refresh_digests(&store, RefreshScope::All, AuthorKind::Cli).unwrap();
    let ref_elapsed = t_ref.elapsed();
    assert_eq!(refreshed.len(), 100);
    assert!(
        ref_elapsed.as_secs_f64() < 30.0,
        "X11 perf failed: full 100-measurement refresh took {:.2} s (budget < 30 s)",
        ref_elapsed.as_secs_f64()
    );

    // 2. `project_status` over 100 measurements must finish < 200 ms (warm read)
    let t_st = Instant::now();
    let st = project_status(&store, None).unwrap();
    let st_elapsed = t_st.elapsed();
    assert_eq!(st.measurement_count, 100);
    assert_eq!(st.stale_digest_count, 0);
    assert!(
        st_elapsed.as_millis() < 200,
        "X11 perf failed: project_status over 100 measurements took {} ms (budget < 200 ms)",
        st_elapsed.as_millis()
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn r8_report_markdown_escaping_side_derivation_and_example_lr4_values() {
    // A-29: Verify checked-in samples/xo/example_2way.xoproj S0001 has textbook ~2200 Hz LR4 corners
    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let ex_dir = workspace_root.join("samples/xo/example_2way.xoproj");
    let ex_store = XoProjectStore::open(&ex_dir).expect("open example project");
    let sim = simulate_state(&ex_store, "S0001", None).expect("simulate S0001");
    let w_m6 = sim.ways["woofer"]
        .minus_6db_hz
        .expect("woofer -6 dB corner");
    let t_m6 = sim.ways["tweeter"]
        .minus_6db_hz
        .expect("tweeter -6 dB corner");
    assert!(
        (w_m6 - 2200.0).abs() < 300.0,
        "A-29: example S0001 woofer -6 dB should be near 2200 Hz, got {w_m6:.1} Hz"
    );
    assert!(
        (t_m6 - 2200.0).abs() < 300.0,
        "A-29: example S0001 tweeter -6 dB should be near 2200 Hz, got {t_m6:.1} Hz"
    );

    // D-20 & D-21: Markdown escaping of HTML/links/backticks/fences + side derived from state_override + stale chart cleanup
    let mut tmp = PathBuf::from(std::env::temp_dir());
    tmp.push(format!("roomfir_xo_r8_report_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let ex_proj = ex_store.load_project().unwrap();
    let mut s1 = ex_store.load_state("S0001").unwrap();
    s1.title = r"Evil <img src=x onerror=1> \| \[link\](javascript:x) ```fence```".into();
    let mut s2 = ex_store.load_state("S0002").unwrap();
    s2.title = "Right side <b>clean</b>".into();

    let store = XoProjectStore::init(
        &tmp,
        "r8-demo",
        ex_proj,
        Some(s1),
        Some(s2),
        AuthorKind::Cli,
    )
    .unwrap()
    .value;

    // Report for S0001 escapes dangerous HTML/link/backtick chars in Markdown
    let rep_left = generate_xo_report(&store, Some(Side::Left), Some("S0001"), None).unwrap();
    let md_left = fs::read_to_string(&rep_left.markdown_path).unwrap();
    assert!(!md_left.contains("<img"), "D-20: raw <img> must be escaped");
    assert!(
        md_left.contains("&lt;img"),
        "D-20: expected HTML-escaped <img>"
    );
    assert!(
        !md_left.contains("[link](javascript:x)"),
        "D-20: markdown link must be escaped"
    );
    assert!(
        md_left.contains(r"\\\|") && md_left.contains(r"\\\[link\\\]"),
        "D2-7: backslash must be escaped before | and [ so \\| / \\[x](...) cannot inject"
    );

    // D-21: conflicting explicit (side=Left, state=Right-side S0002) MUST be rejected
    assert!(
        generate_xo_report(&store, Some(Side::Left), Some("S0002"), None).is_err(),
        "D-21: conflicting side/state must return Err"
    );

    // Pre-create a stale right-side summed chart for r8-demo and verify generate_xo_report(side=None, state=Some("S0002"))
    // derives Side::Right and deletes the stale right-side summed chart while preserving Left's charts.
    let stale_chart = store
        .root()
        .join("reports/charts/r8-demo_right_summed_and_null.svg");
    fs::create_dir_all(stale_chart.parent().unwrap()).unwrap();
    fs::write(&stale_chart, "<svg>stale</svg>").unwrap();

    let rep_right = generate_xo_report(&store, None, Some("S0002"), None).unwrap();
    assert_eq!(
        rep_right.side,
        Side::Right,
        "D-21: side must be derived from state_override S0002"
    );
    assert!(
        !stale_chart.exists(),
        "D-21: stale right-side summed chart must be deleted when absent"
    );
    assert_eq!(
        rep_right.chart_paths.len(),
        2,
        "expected electrical_transfer.svg + impedance.svg"
    );
    assert!(
        rep_right.chart_paths[0].ends_with("r8-demo_right_electrical_transfer.svg"),
        "R3-2: expected side-scoped chart filename, got {}",
        rep_right.chart_paths[0]
    );
    assert!(
        rep_right.chart_paths[1].ends_with("r8-demo_right_impedance.svg"),
        "R3-2: expected side-scoped impedance SVG chart, got {}",
        rep_right.chart_paths[1]
    );
    // Left report and charts generated earlier must still exist untouched (R3-2).
    assert!(
        PathBuf::from(&rep_left.markdown_path).is_file(),
        "R3-2: generating Right report must not overwrite Left report"
    );
    for lcp in &rep_left.chart_paths {
        assert!(
            PathBuf::from(lcp).is_file(),
            "R3-2: generating Right report must not delete Left chart {lcp}"
        );
    }
    let md_right = fs::read_to_string(&rep_right.markdown_path).unwrap();
    assert!(
        !md_right.contains("<b>clean</b>"),
        "D-20: raw <b> must be escaped"
    );
    assert!(md_right.contains("&lt;b&gt;clean&lt;/b&gt;"));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn report_pins_best_schematic_at_top_and_tracks_champion() {
    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let ex_store =
        XoProjectStore::open(&workspace_root.join("samples/xo/example_2way.xoproj")).unwrap();
    let mut ex_proj = ex_store.load_project().unwrap();
    ex_proj.champion_state.clear();

    let mut tmp = PathBuf::from(std::env::temp_dir());
    tmp.push(format!("roomfir_xo_top_schematic_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let store = XoProjectStore::init(
        &tmp,
        "top-sched",
        ex_proj,
        Some(ex_store.load_state("S0001").unwrap()),
        Some(ex_store.load_state("S0002").unwrap()),
        AuthorKind::Cli,
    )
    .unwrap()
    .value;

    // Promote right-side S0002 to champion while left has no champion.
    store.promote_state("S0002", AuthorKind::Cli).unwrap();

    // Default report (side=None, state=None) should automatically focus the championed right side
    // and pin S0002's schematic at the very top.
    let rep1 = generate_xo_report(&store, None, None, None).unwrap();
    assert_eq!(rep1.side, Side::Right);
    let md1 = fs::read_to_string(&rep1.markdown_path).unwrap();
    let p_sched1 = md1
        .find("## Current Circuit Description & Best Schematic (`S0002` — `right`, Champion & Active)")
        .expect("S0002 champion schematic header missing");
    let p_overview1 = md1.find("## Project Overview").unwrap();
    let p_log1 = md1.find("## Step-by-Step Build & Design Log").unwrap();
    assert!(p_sched1 < p_overview1 && p_overview1 < p_log1);
    assert!(md1[p_sched1..p_overview1].contains("AMP+"));

    // Create an unpromoted WIP child S0003 on right side (changing tweeter cap or series R):
    // top schematic must remain pinned to Champion S0002 until S0003 is promoted.
    let s2_yaml = store.load_state_yaml("S0002").unwrap();
    let mut s3_val: serde_yaml::Value = serde_yaml::from_str(&s2_yaml).unwrap();
    s3_val["id"] = serde_yaml::Value::String("S0003".into());
    s3_val["parent"] = serde_yaml::Value::String("S0002".into());
    s3_val["title"] = serde_yaml::Value::String("WIP experiment S0003".into());
    // Adjust a component value so S0003 differs from S0002
    s3_val["ways"]["woofer"]["network"][0]["parts"]["L1"]["L"] =
        serde_yaml::Value::String("1.8mH".into());
    let s3_yaml = serde_yaml::to_string(&s3_val).unwrap();
    store
        .create_state_from_yaml(&s3_yaml, true, AuthorKind::Cli)
        .unwrap();

    let rep2 = generate_xo_report(&store, Some(Side::Right), None, None).unwrap();
    let md2 = fs::read_to_string(&rep2.markdown_path).unwrap();
    assert!(
        md2.contains("## Current Circuit Description & Best Schematic (`S0002` — `right`, Champion — Best So Far)"),
        "top schematic should stay pinned to Champion S0002 while S0003 is unpromoted WIP"
    );
    assert!(
        md2.contains("### Active Work-in-Progress Schematic (`S0003`)"),
        "expected active WIP subsection when active differs from champion"
    );

    // Promote S0003 to champion -> top schematic must now update to S0003!
    store.promote_state("S0003", AuthorKind::Cli).unwrap();
    let rep3 = generate_xo_report(&store, None, None, None).unwrap();
    let md3 = fs::read_to_string(&rep3.markdown_path).unwrap();
    let p_sched3 = md3
        .find("## Current Circuit Description & Best Schematic (`S0003` — `right`, Champion & Active)")
        .expect("S0003 should now be the pinned top schematic");
    let p_overview3 = md3.find("## Project Overview").unwrap();
    assert!(md3[p_sched3..p_overview3].contains("1.8mH"));
    assert!(!md3.contains("### Active Work-in-Progress Schematic"));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn r3_step7_impedance_log_axis_side_scoping_abandoned_champion_and_escaping() {
    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let ex_store =
        XoProjectStore::open(&workspace_root.join("samples/xo/example_2way.xoproj")).unwrap();
    let mut ex_proj = ex_store.load_project().unwrap();
    ex_proj.champion_state.clear();
    // R3-7: Put a tilde fence in project description to verify escape_md_block neutralizes it.
    ex_proj.description = Some("Bench notes:\n~~~\nnot a fence\n~~~".into());
    // R3-1: Give woofer a high-Q fs resonance peak (~110 Ohm) so linear 60-unit clamping would
    // crush Z_min (~4-8 Ohm) flat onto the bottom plot border.
    if let Some(w) = ex_proj.drivers.get_mut("woofer") {
        w.datasheet = Some(DriverDatasheet {
            re_ohm: Some(5.2),
            le_mh: Some(0.5),
            fs_hz: Some(45.0),
            qms: Some(7.5),
            qes: Some(0.40),
            qts: Some(0.38),
            sensitivity_db: Some(88.0),
        });
    }

    let mut tmp = PathBuf::from(std::env::temp_dir());
    tmp.push(format!("roomfir_xo_r3_step7_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let store = XoProjectStore::init(
        &tmp,
        "r3-step7",
        ex_proj,
        Some(ex_store.load_state("S0001").unwrap()),
        Some(ex_store.load_state("S0002").unwrap()),
        AuthorKind::Cli,
    )
    .unwrap()
    .value;

    // R3-5c: project_status summary must never leak `Some(...)` Debug formatting.
    let status = project_status(&store, None).unwrap();
    assert!(
        !status.summary.contains("Some("),
        "R3-5c: project_status summary leaked Debug formatting: {}",
        status.summary
    );

    // Import two summed curves on Left (S0001 and child S0003) with a +8 dB cross-session level
    // shift and a mic cal containing a backtick (R3-4, R3-6).
    let s1_yaml = store.load_state_yaml("S0001").unwrap();
    let mut s3_val: serde_yaml::Value = serde_yaml::from_str(&s1_yaml).unwrap();
    s3_val["id"] = serde_yaml::Value::String("S0003".into());
    s3_val["parent"] = serde_yaml::Value::String("S0001".into());
    s3_val["title"] = serde_yaml::Value::String("Child +8 dB session shift".into());
    store
        .create_state_from_yaml(
            &serde_yaml::to_string(&s3_val).unwrap(),
            true,
            AuthorKind::Cli,
        )
        .unwrap();

    let fr_s1 = tmp.join("s1_sum.txt");
    let fr_s3 = tmp.join("s3_sum.txt");
    write_compact_fr_txt(&fr_s1, 0.0, false);
    write_compact_fr_txt(&fr_s3, 8.0, false);

    let m1 = import_measurements(
        &store,
        &fr_s1,
        &[ImportMappingItem {
            rew_index: 0,
            side: Side::Left,
            state: Some("S0001".into()),
            session: None,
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
            fir: None,
            conditions: None,
            repeat_of: None,
        }],
        AuthorKind::Cli,
    )
    .unwrap()
    .value;
    // Inject a mic cal with a backtick into M0001 meta.yaml to verify CommonMark code-span safety (R3-6).
    let m1_meta_path = store
        .root()
        .join("measurements")
        .join(&m1[0].id)
        .join("meta.yaml");
    let mut m1_meta: XoMeasurementMeta =
        serde_yaml::from_str(&fs::read_to_string(&m1_meta_path).unwrap()).unwrap();
    m1_meta.mic = Some(MicMeta {
        cal: "umik`cal&test".into(),
        cal_sha256: None,
        angle_deg: None,
    });
    fs::write(&m1_meta_path, serde_yaml::to_string(&m1_meta).unwrap()).unwrap();
    compute_and_store_digest(&store, &m1[0].id, false, AuthorKind::Cli).unwrap();

    let m2 = import_measurements(
        &store,
        &fr_s3,
        &[ImportMappingItem {
            rew_index: 0,
            side: Side::Left,
            state: Some("S0003".into()),
            session: None,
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
            fir: None,
            conditions: None,
            repeat_of: None,
        }],
        AuthorKind::Cli,
    )
    .unwrap()
    .value;
    compute_and_store_digest(&store, &m2[0].id, false, AuthorKind::Cli).unwrap();

    // Generate Left report -> verify R3-1, R3-4, R3-5, R3-6, R3-7
    let rep_l = generate_xo_report(&store, Some(Side::Left), Some("S0003"), None).unwrap();
    let md_l = fs::read_to_string(&rep_l.markdown_path).unwrap();
    assert!(
        !md_l.contains("Some(") && !md_l.contains("None°"),
        "R3-5: report must not leak Debug Option formatting"
    );
    assert!(
        md_l.contains(r"\~~~"),
        "R3-7: leading tilde fence in project description must be escaped"
    );
    assert!(
        md_l.contains("cal=``umik`cal&test``"),
        "R3-6: backtick inside code span must use multi-backtick delimiter without backslash/entity escapes"
    );

    // R3-1: Check impedance SVG uses log-Ohm axis and Z_min points are NOT clamped to bottom border (y = 366.0).
    let imp_path = rep_l
        .chart_paths
        .iter()
        .find(|p| p.ends_with("r3-step7_left_impedance.svg"))
        .expect("expected side-scoped impedance chart");
    let imp_svg = fs::read_to_string(imp_path).unwrap();
    assert!(
        imp_svg.contains("Impedance (Ohm, log)"),
        "R3-1: impedance chart must use log-Ohm y-axis label"
    );
    // Plot bottom is pad_t (48) + plot_h (318) = 366.0; verify no polyline point is clamped onto 366.0.
    let poly_start = imp_svg
        .find("points=\"")
        .expect("impedance polyline missing")
        + 8;
    let poly_end = imp_svg[poly_start..].find('"').unwrap() + poly_start;
    let y_vals: Vec<f64> = imp_svg[poly_start..poly_end]
        .split_whitespace()
        .filter_map(|pair| pair.split(',').nth(1)?.parse::<f64>().ok())
        .collect();
    assert!(!y_vals.is_empty());
    let max_svg_y = y_vals.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    assert!(
        max_svg_y < 362.0,
        "R3-1: Z_min must NOT be clamped flat against bottom border (366.0); got max y={max_svg_y:.1}"
    );

    // R3-4: Progression chart should exist and normalize the +8 dB shift between S0001 and S0003
    // so both polylines overlap at the same relative dB level.
    let prog_path = rep_l
        .chart_paths
        .iter()
        .find(|p| p.ends_with("r3-step7_left_progression.svg"))
        .expect("expected side-scoped progression chart");
    let prog_svg = fs::read_to_string(prog_path).unwrap();
    assert!(prog_svg.contains("Relative SPL (dB)"));
    let mut poly_y_medians: Vec<f64> = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = prog_svg[search_from..].find("points=\"") {
        let s = search_from + rel + 8;
        let e = prog_svg[s..].find('"').unwrap() + s;
        let mut ys: Vec<f64> = prog_svg[s..e]
            .split_whitespace()
            .filter_map(|p| p.split(',').nth(1)?.parse::<f64>().ok())
            .collect();
        ys.sort_by(|a, b| a.total_cmp(b));
        if !ys.is_empty() {
            poly_y_medians.push(ys[ys.len() / 2]);
        }
        search_from = e + 1;
    }
    assert_eq!(
        poly_y_medians.len(),
        2,
        "expected 2 curves in progression chart"
    );
    assert!(
        (poly_y_medians[0] - poly_y_medians[1]).abs() < 2.0,
        "R3-4: +8 dB session shift must be level-normalized in progression chart (medians {:?})",
        poly_y_medians
    );

    // R3-3: Promote S0002 on Right, then abandon it -> champion_state must be cleared,
    // re-promoting an abandoned state must fail, and reporting on S0002 must NOT say "Best Schematic".
    store.promote_state("S0002", AuthorKind::Cli).unwrap();
    assert_eq!(
        store
            .load_project()
            .unwrap()
            .champion_state
            .get(&Side::Right)
            .and_then(|v| v.as_deref()),
        Some("S0002")
    );
    let aband = store
        .abandon_state("S0002", Some("reverted experiment".into()), AuthorKind::Cli)
        .unwrap();
    assert!(
        !aband.warnings.is_empty(),
        "R3-3: abandoning champion should emit a warning"
    );
    assert_eq!(
        store
            .load_project()
            .unwrap()
            .champion_state
            .get(&Side::Right)
            .and_then(|v| v.as_deref()),
        None,
        "R3-3: abandoning champion must clear champion_state"
    );
    assert!(
        store.promote_state("S0002", AuthorKind::Cli).is_err(),
        "R3-3: promoting an Abandoned state must be refused"
    );
    let rep_r = generate_xo_report(&store, Some(Side::Right), Some("S0002"), None).unwrap();
    let md_r = fs::read_to_string(&rep_r.markdown_path).unwrap();
    assert!(
        md_r.contains("Abandoned (NOT Best)") && !md_r.contains("Best Schematic"),
        "R3-3: report on abandoned state must mark Abandoned and never say Best Schematic"
    );

    let _ = fs::remove_dir_all(&tmp);
}
