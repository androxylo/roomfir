// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Comprehensive Step X1 tests: unit grammar, YAML schema round-trip byte-stability,
//! validation error & warning catalog (one test per rule), JSON Schema emitters, and the
//! 4 reference examples (§4.1–4.10).

use std::collections::BTreeMap;

use roomfir_core::xover::schema::{
    XoProject, XoState, xo_project_json_schema, xo_state_json_schema,
};
use roomfir_core::xover::units::{
    QuantityKind, UnitError, canonical_string, parse_capacitance, parse_frequency,
    parse_inductance, parse_power, parse_resistance, parse_tolerance, parse_voltage,
};
use roomfir_core::xover::validate::{
    ValidationReport, validate_project, validate_state, validate_state_with_history,
};

const REF_PROJECT_YAML: &str = r#"
schema: roomfir.xo_project/1
name: "Bookshelf 2-way v2"
created: "2026-12-11"
description: "Sealed->vented 18 L, 6.5in woofer + 1in dome"
sides: [left, right]
active_state:   { left: S0004, right: S0002 }
champion_state: { left: S0003, right: S0002 }

speaker:
  ways: [woofer, tweeter]
  cabinet: { type: vented, volume_l: 18, tuning_hz: 48, baffle_w_mm: 210, baffle_h_mm: 360 }

drivers:
  woofer:
    model: "SB Acoustics SB17NRX2C35-8"
    library: library/drivers/sb-acoustics-sb17nrx2c35-8
    nominal_impedance_ohm: 8
    datasheet: { re_ohm: 5.8, le_mh: 0.35, fs_hz: 37, qms: 3.1, qes: 0.43 }
    baffle_position_mm: { x: 105, y: 110 }
    acoustic_depth_mm: 22
    units:
      left:  { serial: "A1022", re_dmm_ohm: 5.84, notes: "" }
      right: { serial: "A1027", re_dmm_ohm: 5.79 }
  tweeter:
    model: "SB Acoustics SB26STAC-C000-4"
    library: library/drivers/sb-acoustics-sb26stac
    nominal_impedance_ohm: 4
    datasheet: { re_ohm: 3.0, fs_hz: 750, qms: 1.6, qes: 1.1 }
    baffle_position_mm: { x: 105, y: 290 }
    acoustic_depth_mm: 3
    units:
      left:  { serial: "T0311", re_dmm_ohm: 3.02 }
      right: { serial: "T0318", re_dmm_ohm: 3.05 }

crossovers:
  - id: X1
    between: [woofer, tweeter]
    target_hz: 2200
    tolerance_oct: 0.2
    alignment_intent: LR4
    min_null_depth_db: 20

goals:
  target:
    kind: tilt
    tilt_db_per_oct: -0.3
    ref_band_hz: [300, 3000]
  tolerance_db: 1.5
  priorities:
    - null_depth
    - on_axis_flatness
    - distortion
    - phase_tracking
  distortion_limits:
    thd_pct: { "200-2000": 1.0, "2000-20000": 0.5 }
    h3_dbc_max: -50
  pair_match:
    tolerance_db: { "200-5000": 0.5, "5000-20000": 1.0 }
    xo_tolerance_oct: 0.05

band_plan: auto

measurement:
  reference_drive_vrms: 2.83
  timing_default: none
  mic: library/mics/umik1-7211809
  default_position: P1
  positions:
    P1:  { description: "tweeter axis, 1.0 m, height = tweeter center", distance_m: 1.0, axis: tweeter, h_deg: 0, v_deg: 0 }
    P1x: { description: "between drivers axis, 1.0 m", distance_m: 1.0, axis: between, h_deg: 0, v_deg: 0 }
    NFW: { description: "woofer near-field, 5 mm from dust cap", nearfield: true, axis: woofer }
    PRT: { description: "port mouth near-field", nearfield: true, axis: port }
  repeatability:
    left:  { P1: { static: null, repositioned: null } }
    right: { P1: { static: null, repositioned: null } }
"#;

const REF_2WAY_STATE_YAML: &str = r#"
schema: roomfir.xo_state/1
id: S0004
side: left
title: "Tweeter L-pad series 3.9R -> 3.3R"
parent: S0003
based_on: null
asymmetry_reason: null
rationale: >
  P001 (2-5 kHz shelf -1.0 dB) is a level mismatch, not a phase issue: the null is already -27 dB.
created: "2026-12-11T14:02:00Z"
author: mcp
tags: [level-trim]

change:
  summary: "Raise tweeter level ~0.8 dB to fill the 2-5 kHz shelf"
  ops:
    - op: set_value
      target: tweeter.lpad.series
      from: 3.9R
      to: 3.3R
  hypothesis: >
    Tweeter passband +0.8 dB; summed response 2-5 kHz shelf (-1.0 dB) closes.
  expected:
    - { measurement_kind: summed, band_hz: [2000, 5000], metric: level_mean_db, direction: up, amount_db: 0.8, tolerance_db: 0.4 }
    - { measurement_kind: null_reverse, metric: null_depth_db, direction: not_worse }

kind: passive
ways:
  woofer:
    driver: woofer
    polarity: normal
    alignment_intent: LR4@2200Hz
    network:
      - block: lowpass
        id: LP
        order: 2
        parts:
          L1: { L: 0.82mH, measured: 0.815mH, dcr: 0.28R, core: air, part: "Jantzen 18AWG air core" }
          C1: { C: 6.8uF, measured: 6.71uF, part: "Jantzen Cross Cap" }
      - block: notch
        id: N1
        kind: series_shunt
        target_hz: 4700
        intent: "suppress cone breakup peak at 4.7 kHz"
        parts:
          R: { R: 2.2R, measured: 2.21R }
          L: { L: 0.10mH, measured: 0.101mH, dcr: 0.15R }
          C: { C: 11.5uF, measured: 11.4uF }
      - block: zobel
        id: Z
        parts:
          R: { R: 6.8R, measured: 6.82R }
          C: { C: 4.7uF, measured: 4.68uF }

  tweeter:
    driver: tweeter
    polarity: inverted
    alignment_intent: LR4@2200Hz
    network:
      - block: series_resistor
        id: RS
        role: pre_filter
        parts:
          R: { R: 1.5R, measured: 1.51R, power_w: 10, type: wirewound }
      - block: highpass
        id: HP
        order: 3
        parts:
          C1: { C: 8.2uF, measured: 8.18uF }
          L1: { L: 0.33mH, measured: 0.331mH, dcr: 0.40R }
          C2: { C: 22uF, measured: 21.9uF }
      - block: lpad
        id: lpad
        parts:
          series: { R: 3.3R, measured: 3.31R }
          shunt:  { R: 10R, measured: 9.98R }
"#;

const REF_3WAY_STATE_YAML: &str = r#"
schema: roomfir.xo_state/1
id: S0001
side: left
title: "3-way baseline"
created: "2026-12-11T15:00:00Z"
kind: passive
ways:
  woofer:
    driver: woofer
    polarity: normal
    network:
      - block: lowpass
        id: LP
        order: 2
        parts:
          L1: { L: 3.3mH, measured: 3.28mH, dcr: 0.45R, core: air }
          C1: { C: 47uF, measured: 46.5uF }
      - block: bsc
        id: BSC1
        target_db: 3.0
        parts:
          L: { L: 1.5mH, measured: 1.49mH, dcr: 0.35R }
          R: { R: 6.8R, measured: 6.81R }
  mid:
    driver: mid
    polarity: inverted
    network:
      - block: highpass
        id: HP
        order: 2
        parts:
          C1: { C: 47uF, measured: 47.2uF }
          L1: { L: 3.3mH, measured: 3.29mH, dcr: 0.42R }
      - block: lowpass
        id: LP
        order: 2
        parts:
          L1: { L: 0.47mH, measured: 0.468mH, dcr: 0.21R }
          C1: { C: 6.8uF, measured: 6.78uF }
      - block: contour
        id: CT
        kind: series_rc
        parts:
          R: { R: 4.7R, measured: 4.71R }
          C: { C: 10uF, measured: 9.95uF }
  tweeter:
    driver: tweeter
    polarity: normal
    network:
      - block: highpass
        id: HP
        order: 3
        topology: "C L C"
        parts:
          C1: { C: 4.7uF, measured: 4.71uF }
          L1: { L: 0.27mH, measured: 0.268mH, dcr: 0.31R }
          C2: { C: 12uF, measured: 11.95uF }
      - block: bypass_cap
        id: BYP
        parts:
          C: { C: 100nF, measured: 99nF }
      - block: impedance_comp
        id: FSCOMP
        target: fs
        target_hz: 700
        parts:
          R: { R: 8.2R, measured: 8.19R }
          L: { L: 2.2mH, measured: 2.21mH, dcr: 0.50R }
          C: { C: 22uF, measured: 21.8uF }
"#;

const REF_NETLIST_STATE_YAML: &str = r#"
schema: roomfir.xo_state/1
id: S0005
side: right
title: "Lattice all-pass + raw ladder escape hatch"
created: "2026-12-11T16:00:00Z"
kind: passive
ways:
  tweeter:
    driver: tweeter
    polarity: normal
    network:
      - series:
          parallel:
            - { R: 2.2R, measured: 2.21R }
            - { C: 1.5uF, measured: 1.49uF }
        id: RAW_RC
      - netlist:
          id: AP1
          nodes: [in, n1, out, gnd]
          parts:
            - { id: C1, between: [in, n1], C: 4.7uF, measured: 4.70uF }
            - { id: L1, between: [n1, gnd], L: 0.5mH, measured: 0.498mH, dcr: 0.25R }
            - { id: R1, between: [in, out], R: 8R, measured: 8.01R }
            - { id: C2, between: [n1, out], C: 4.7uF, measured: 4.69uF }
      - block: jumper
        id: JMP
        mode: short
"#;

fn has_err(r: &ValidationReport, code: &str) -> bool {
    r.errors.iter().any(|e| e.code == code)
}

fn has_warn(r: &ValidationReport, code: &str) -> bool {
    r.warnings.iter().any(|w| w.code == code)
}

#[test]
fn unit_grammar_table_accepts_all_forms_and_rejects_bare_and_wrong_units() {
    // Resistance
    for (s, exp) in [
        ("3.3R", 3.3),
        ("3R3", 3.3),
        ("3.3ohm", 3.3),
        ("3.3\u{03A9}", 3.3),
        ("3.3\u{2126}", 3.3),
        ("0R28", 0.28),
        ("1k5", 1500.0),
        ("1.5k", 1500.0),
        ("1.5kR", 1500.0),
        ("220mR", 0.22),
    ] {
        let got = parse_resistance(s).unwrap_or_else(|e| panic!("failed on {s}: {e}"));
        assert!((got - exp).abs() < 1e-9, "{s} -> {got}, expected {exp}");
    }
    assert_eq!(canonical_string(QuantityKind::Resistance, 3.3), "3.3R");
    assert_eq!(canonical_string(QuantityKind::Resistance, 1500.0), "1.5kR");

    // Inductance
    for (s, exp) in [
        ("0.82mH", 0.82e-3),
        ("820uH", 0.82e-3),
        ("820\u{00B5}H", 0.82e-3),
        ("820\u{03BC}H", 0.82e-3),
        ("0m82H", 0.82e-3),
        ("1.2H", 1.2),
        ("500nH", 500e-9),
    ] {
        let got = parse_inductance(s).unwrap_or_else(|e| panic!("failed on {s}: {e}"));
        assert!((got - exp).abs() < 1e-12, "{s} -> {got}, expected {exp}");
    }
    assert_eq!(
        canonical_string(QuantityKind::Inductance, 0.82e-3),
        "0.82mH"
    );

    // Capacitance
    for (s, exp) in [
        ("6.8uF", 6.8e-6),
        ("6u8", 6.8e-6),
        ("6.8\u{00B5}F", 6.8e-6),
        ("6.8\u{03BC}F", 6.8e-6),
        ("680nF", 680e-9),
        ("4n7", 4.7e-9),
        ("100pF", 100e-12),
    ] {
        let got = parse_capacitance(s).unwrap_or_else(|e| panic!("failed on {s}: {e}"));
        assert!((got - exp).abs() < 1e-15, "{s} -> {got}, expected {exp}");
    }
    assert_eq!(canonical_string(QuantityKind::Capacitance, 6.8e-6), "6.8uF");

    // Frequency, Power, Voltage, Tolerance
    assert!((parse_frequency("2200Hz").unwrap() - 2200.0).abs() < 1e-9);
    assert!((parse_frequency("2.2kHz").unwrap() - 2200.0).abs() < 1e-9);
    assert!((parse_frequency("2k2Hz").unwrap() - 2200.0).abs() < 1e-9);
    assert_eq!(canonical_string(QuantityKind::Frequency, 2200.0), "2200Hz");
    assert!((parse_power("10W").unwrap() - 10.0).abs() < 1e-9);
    assert_eq!(canonical_string(QuantityKind::Power, 10.0), "10W");
    assert!((parse_voltage("250V").unwrap() - 250.0).abs() < 1e-9);
    assert!((parse_tolerance("5%").unwrap() - 5.0).abs() < 1e-9);
    assert_eq!(canonical_string(QuantityKind::Tolerance, 5.0), "5%");

    // Rejections: bare numbers, wrong units, non-positive, non-finite
    assert!(matches!(
        parse_resistance("3.3"),
        Err(UnitError::BareNumber(_))
    ));
    assert!(matches!(
        parse_capacitance("6.8"),
        Err(UnitError::BareNumber(_))
    ));
    assert!(matches!(
        parse_capacitance("3.3R"),
        Err(UnitError::WrongUnit {
            expected: QuantityKind::Capacitance,
            got: QuantityKind::Resistance,
            ..
        })
    ));
    assert!(matches!(
        parse_inductance("6.8uF"),
        Err(UnitError::WrongUnit { .. })
    ));
    assert!(matches!(
        parse_resistance("0R"),
        Err(UnitError::NonPositive(_))
    ));
    assert!(matches!(
        parse_resistance("-3.3R"),
        Err(UnitError::NonPositive(_))
    ));
    assert!(matches!(
        parse_resistance("NaNR"),
        Err(UnitError::NonFinite(_))
    ));
    assert!(matches!(
        parse_resistance("infR"),
        Err(UnitError::NonFinite(_))
    ));
}

#[test]
fn four_reference_examples_parse_validate_cleanly_and_roundtrip_byte_stably() {
    let proj: XoProject = serde_yaml::from_str(REF_PROJECT_YAML).unwrap();
    let pr = validate_project(&proj);
    assert!(pr.valid, "project errors: {:?}", pr.errors);

    // Byte-stable YAML round-trip for project
    let y1 = serde_yaml::to_string(&proj).unwrap();
    let proj2: XoProject = serde_yaml::from_str(&y1).unwrap();
    let y2 = serde_yaml::to_string(&proj2).unwrap();
    assert_eq!(y1, y2, "project YAML serialization must be byte-stable");

    // Reference 2-way state (with project cross-check)
    let st2: XoState = serde_yaml::from_str(REF_2WAY_STATE_YAML).unwrap();
    let r2 = validate_state(&st2, Some(&proj));
    assert!(r2.valid, "2-way errors: {:?}", r2.errors);
    assert!(
        r2.warnings.is_empty(),
        "expected 0 warnings on complete 2-way: {:?}",
        r2.warnings
    );

    // Byte-stable YAML round-trip for 2-way state
    let s1 = serde_yaml::to_string(&st2).unwrap();
    let st2_rt: XoState = serde_yaml::from_str(&s1).unwrap();
    let s2 = serde_yaml::to_string(&st2_rt).unwrap();
    assert_eq!(s1, s2, "state YAML serialization must be byte-stable");

    // Reference 3-way state
    let st3: XoState = serde_yaml::from_str(REF_3WAY_STATE_YAML).unwrap();
    let r3 = validate_state(&st3, None);
    assert!(r3.valid, "3-way errors: {:?}", r3.errors);
    assert!(
        r3.warnings.is_empty(),
        "expected 0 warnings on complete 3-way: {:?}",
        r3.warnings
    );

    // Reference netlist escape-hatch state
    let st_nl: XoState = serde_yaml::from_str(REF_NETLIST_STATE_YAML).unwrap();
    let r_nl = validate_state(&st_nl, None);
    assert!(r_nl.valid, "netlist errors: {:?}", r_nl.errors);
    assert!(
        r_nl.warnings.is_empty(),
        "expected 0 warnings on complete netlist: {:?}",
        r_nl.warnings
    );
}

#[test]
fn validation_error_catalog_covers_every_rule_with_paths() {
    let proj: XoProject = serde_yaml::from_str(REF_PROJECT_YAML).unwrap();
    let base: XoState = serde_yaml::from_str(REF_2WAY_STATE_YAML).unwrap();

    // 1. Unknown schema
    let mut s = base.clone();
    s.schema = "roomfir.xo_state/99".into();
    assert!(has_err(&validate_state(&s, None), "unknown_schema"));

    // 2. Missing id
    let mut s = base.clone();
    s.id = " ".into();
    assert!(has_err(&validate_state(&s, None), "missing_id"));

    // 3. Missing side
    let mut s = base.clone();
    s.side = None;
    assert!(has_err(&validate_state(&s, None), "missing_side"));

    // 4. Parent not found, cross-side parent, and parent cycle
    let mut parent_right = base.clone();
    parent_right.id = "S0003".into();
    parent_right.side = Some(roomfir_core::xover::schema::Side::Right);
    parent_right.parent = None;
    let mut hist = BTreeMap::new();
    hist.insert("S0003".into(), parent_right);
    assert!(has_err(
        &validate_state_with_history(&base, None, &hist),
        "parent_side_mismatch"
    ));

    let mut missing_p = base.clone();
    missing_p.parent = Some("S9999".into());
    assert!(has_err(
        &validate_state_with_history(&missing_p, None, &hist),
        "parent_not_found"
    ));

    let mut cyc = base.clone();
    cyc.parent = Some(cyc.id.clone());
    assert!(has_err(
        &validate_state_with_history(&cyc, None, &hist),
        "parent_cycle"
    ));

    // 5. Too many ways (> 3) & duplicate driver & unknown driver
    let mut s = base.clone();
    let extra = s.ways["woofer"].clone();
    s.ways.insert("mid".into(), extra.clone());
    s.ways.insert("supertweeter".into(), extra);
    let r = validate_state(&s, Some(&proj));
    assert!(has_err(&r, "too_many_ways"));
    assert!(has_err(&r, "duplicate_driver"));

    let mut s = base.clone();
    s.ways.get_mut("woofer").unwrap().driver = "nonexistent".into();
    assert!(has_err(&validate_state(&s, Some(&proj)), "unknown_driver"));

    // 6. Bare number in YAML & wrong unit & non-positive & missing/unknown part & duplicate block id & bad order/topology
    let bad_yaml = r#"
schema: roomfir.xo_state/1
id: S0010
side: left
title: "bad parts"
created: "2026-12-11"
kind: passive
ways:
  tweeter:
    driver: tweeter
    network:
      - block: highpass
        id: HP
        order: 5
        parts: {}
      - block: highpass
        id: HP
        order: 2
        topology: "C L C"
        parts: {}
      - block: lpad
        id: LP1
        parts:
          series: { R: 3.3 }
          shunt: { R: -10R }
          extra: { R: 1R }
      - block: highpass
        id: HP2
        order: 1
        parts:
          C1: { C: 3.3R }
"#;
    let bad_state: XoState = serde_yaml::from_str(bad_yaml).unwrap();
    let br = validate_state(&bad_state, None);
    assert!(!br.valid);
    assert!(has_err(&br, "invalid_order"));
    assert!(has_err(&br, "duplicate_block_id"));
    assert!(has_err(&br, "topology_order_mismatch"));
    assert!(has_err(&br, "bare_number"));
    assert!(has_err(&br, "non_positive_value"));
    assert!(has_err(&br, "unknown_part_name"));
    assert!(has_err(&br, "wrong_unit"));
    // Check path formatting includes exact network index and part name
    assert!(
        br.errors
            .iter()
            .any(|e| e.code == "wrong_unit" && e.path == "ways.tweeter.network[3].parts.C1"),
        "expected exact path ways.tweeter.network[3].parts.C1, got: {:?}",
        br.errors
    );

    // 7. Netlist errors: missing gnd, unknown node, shorted part, floating node
    let bad_nl = r#"
schema: roomfir.xo_state/1
id: S0011
side: left
title: "bad netlist"
created: "2026-12-11"
kind: passive
ways:
  tweeter:
    driver: tweeter
    network:
      - netlist:
          id: NL1
          nodes: [in, out, n_float]
          parts:
            - { id: R1, between: [in, out], R: 8R, measured: 8R }
            - { id: R2, between: [in, in], R: 4R, measured: 4R }
            - { id: C1, between: [out, ghost], C: 4.7uF, measured: 4.7uF }
"#;
    let nl_state: XoState = serde_yaml::from_str(bad_nl).unwrap();
    let nlr = validate_state(&nl_state, None);
    assert!(has_err(&nlr, "netlist_missing_port"));
    assert!(has_err(&nlr, "netlist_shorted_part"));
    assert!(has_err(&nlr, "netlist_unknown_node"));
    assert!(has_err(&nlr, "netlist_floating_node"));
}

#[test]
fn validation_warnings_cover_d10_lcr_dcr_esr_power_multichange_intent_notch_and_implausible() {
    let warn_yaml = r#"
schema: roomfir.xo_state/1
id: S0020
parent: S0001
side: left
title: "warnings showcase"
created: "2026-12-11"
change:
  summary: "two changes without batch_reason"
  ops:
    - { op: set_polarity, way: tweeter, to: inverted }
    - { op: set_value, target: tweeter.RS.R, to: 2.2R }
kind: passive
ways:
  woofer:
    driver: woofer
    alignment_intent: LR4@2200Hz
    network:
      - block: lowpass
        id: LP
        order: 1
        parts:
          L1: { L: 15mH }
      - block: notch
        id: N1
        kind: series_shunt
        target_hz: 1000
        parts:
          R: { R: 2.2R }
          L: { L: 0.10mH, dcr: 0.15R }
          C: { C: 10uF }
      - block: zobel
        id: Z
        parts:
          R: { R: 1.0R }
          C: { C: 4.7uF }
  tweeter:
    driver: tweeter
    alignment_intent: BW2@3000Hz
    network:
      - block: series_resistor
        id: RS
        role: pre_filter
        parts:
          R: { R: 2.2R }
      - block: highpass
        id: HP
        order: 1
        parts:
          C1: { C: 150uF, type: electrolytic }
"#;
    let st: XoState = serde_yaml::from_str(warn_yaml).unwrap();
    let r = validate_state(&st, None);
    assert!(
        r.valid,
        "warnings should not invalidate state; errors: {:?}",
        r.errors
    );
    assert!(has_warn(&r, "missing_lcr_measured"));
    assert_eq!(
        r.warnings
            .iter()
            .filter(|w| w.code == "missing_lcr_measured")
            .count(),
        1,
        "D10 warning must be aggregated into exactly one warning per state"
    );
    assert!(has_warn(&r, "missing_inductor_dcr"));
    assert!(has_warn(&r, "missing_electrolytic_esr"));
    assert!(has_warn(&r, "missing_prefilter_resistor_power"));
    assert!(has_warn(&r, "multi_change_state"));
    assert!(has_warn(&r, "inconsistent_alignment_intent"));
    assert!(has_warn(&r, "notch_target_mismatch"));
    assert!(has_warn(&r, "implausible_value"));
}

#[test]
fn json_schema_emitters_produce_valid_draft_2020_12_documents() {
    let ps = xo_project_json_schema();
    let ss = xo_state_json_schema();
    assert_eq!(
        ps["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert_eq!(
        ss["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert_eq!(ps["properties"]["schema"]["const"], "roomfir.xo_project/1");
    assert_eq!(ss["properties"]["schema"]["const"], "roomfir.xo_state/1");
    assert!(ss["$defs"]["partSpec"]["properties"]["measured"].is_object());
}
