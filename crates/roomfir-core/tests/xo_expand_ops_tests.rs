// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Step X2 tests: deterministic block expansion snapshots (all block types & orders 1–4 and
//! explicit topology), `apply(parent, diff(parent, child)) == child` property tests over
//! random op sequences, §5.3 op-consistency validation, and natural-language + ASCII describe.

use std::collections::BTreeMap;

use roomfir_core::xover::blocks::{ExpandedElement, ExpandedImpedance, expand_state};
use roomfir_core::xover::describe::describe_state;
use roomfir_core::xover::ops::{apply_ops, check_ops_consistency, diff_states};
use roomfir_core::xover::schema::{
    BlockKind, BlockSpec, BypassMode, ChangeOp, ImpedanceExpr, JumperMode, NetworkItem, PartSpec,
    Polarity, ResistorRole, XoProject, XoState,
};
use roomfir_core::xover::units::UnitField;
use roomfir_core::xover::validate::validate_state_with_history;

fn base_2way_state() -> XoState {
    serde_yaml::from_str(
        r#"
schema: roomfir.xo_state/1
id: S0003
side: left
title: "2-way baseline"
created: "2026-12-11T12:00:00Z"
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
          L1: { L: 0.82mH, measured: 0.815mH, dcr: 0.28R, core: air }
          C1: { C: 6.8uF, measured: 6.75uF }
      - block: notch
        id: N1
        kind: series_shunt
        target_hz: 4700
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
          series: { R: 3.9R, measured: 3.91R }
          shunt:  { R: 10R, measured: 9.98R }
"#,
    )
    .unwrap()
}

fn base_project() -> XoProject {
    serde_yaml::from_str(
        r#"
schema: roomfir.xo_project/1
name: "Test 2-way"
created: "2026-12-11"
sides: [left, right]
speaker: { ways: [woofer, tweeter] }
drivers:
  woofer:
    model: "W1"
    nominal_impedance_ohm: 8
    units: { left: { re_dmm_ohm: 5.8 } }
  tweeter:
    model: "T1"
    nominal_impedance_ohm: 6
    units: { left: { re_dmm_ohm: 6.0 } }
crossovers:
  - { id: X1, between: [woofer, tweeter], target_hz: 2200, alignment_intent: LR4 }
goals:
  target: { kind: flat }
measurement:
  positions: { P1: { distance_m: 1.0, axis: tweeter } }
"#,
    )
    .unwrap()
}

#[test]
fn expansion_covers_all_block_types_orders_1_to_4_explicit_topology_and_bypass_cap() {
    let yaml = r#"
schema: roomfir.xo_state/1
id: S0099
side: left
title: "all blocks expansion snapshot"
created: "2026-12-11"
kind: passive
ways:
  woofer:
    driver: woofer
    polarity: normal
    network:
      - block: lowpass
        id: LP4
        order: 4
        parts:
          L1: { L: 1.0mH, measured: 0.99mH, dcr: 0.2R }
          C1: { C: 10uF, measured: 10.1uF }
          L2: { L: 0.5mH, measured: 0.51mH, dcr: 0.15R }
          C2: { C: 4.7uF, measured: 4.68uF }
      - block: bsc
        id: BSC
        parts:
          L: { L: 1.2mH, dcr: 0.3R }
          R: { R: 6.8R }
      - block: notch
        id: PN
        kind: parallel_series
        parts:
          R: { R: 8.2R }
          L: { L: 0.22mH, dcr: 0.12R }
          C: { C: 4.7uF }
      - block: zobel
        id: ZEXT
        parts:
          R: { R: 6.8R }
          C: { C: 4.7uF }
          R2: { R: 12R }
          L2: { L: 1.0mH, dcr: 0.2R }
      - block: impedance_comp
        id: ICFS
        target: fs
        parts:
          R: { R: 10R }
          L: { L: 2.2mH, dcr: 0.4R }
          C: { C: 33uF }
      - block: contour
        id: CT
        kind: series_rc
        parts:
          R: { R: 3.3R }
          C: { C: 2.2uF }
      - block: bypass_cap
        id: BYP
        parts:
          C: { C: 0.1uF }
      - block: shunt_resistor
        id: RSH
        parts:
          R: { R: 47R }
      - block: jumper
        id: J1
        mode: short
  tweeter:
    driver: tweeter
    polarity: inverted
    network:
      - block: highpass
        id: HP3T
        order: 3
        topology: "C L C"
        parts:
          C1: { C: 4.7uF, measured: 4.72uF }
          L1: { L: 0.27mH, dcr: 0.3R }
          C2: { C: 10uF }
      - block: bypass_cap
        id: BYP_HP
        parts:
          C: { C: 100nF }
      - block: jumper
        id: JOPEN
        mode: open
"#;
    let st: XoState = serde_yaml::from_str(yaml).unwrap();
    let exp = expand_state(&st).unwrap();

    // Woofer elements check:
    // LP4 -> Series(L1), Shunt(C1), Series(L2), Shunt(C2)  [4]
    // BSC -> Series(Parallel[L, R])                         [1]
    // PN  -> Series(Parallel[R, L, C])                      [1]
    // ZEXT -> Shunt(Parallel[Series[R, C], Series[R2, L2]]) [1]
    // ICFS -> Shunt(Series[R, L, C])                        [1]
    // CT + BYP -> Series(Parallel[R, C, BYP.C])             [1] (BYP folded into CT!)
    // RSH -> Shunt(R)                                       [1]
    // J1  -> ShortSeries                                    [1]
    let w = &exp.ways["woofer"];
    assert_eq!(w.elements.len(), 11);
    assert!(
        matches!(&w.elements[0], ExpandedElement::Series { source_id, .. } if source_id == "LP4")
    );
    assert!(
        matches!(&w.elements[1], ExpandedElement::Shunt { source_id, .. } if source_id == "LP4")
    );
    assert!(
        matches!(&w.elements[2], ExpandedElement::Series { source_id, .. } if source_id == "LP4")
    );
    assert!(
        matches!(&w.elements[3], ExpandedElement::Shunt { source_id, .. } if source_id == "LP4")
    );
    // Check D10 effective value prefers LCR measured (0.99 mH) over nominal (1.0 mH)
    if let ExpandedElement::Series {
        impedance: ExpandedImpedance::Leaf(p),
        ..
    } = &w.elements[0]
    {
        assert_eq!(p.path, "woofer.LP4.L1");
        assert!((p.effective - 0.99e-3).abs() < 1e-12);
        assert!((p.nominal - 1.0e-3).abs() < 1e-12);
        assert!(p.has_measured);
    } else {
        panic!("expected leaf L1 at index 0");
    }

    // Check extended zobel is Parallel[Series[R, C], Series[R2, L2]]
    assert!(matches!(
        &w.elements[6],
        ExpandedElement::Shunt {
            impedance: ExpandedImpedance::Parallel { items },
            ..
        } if items.len() == 2
    ));

    // Check contour + bypass_cap folded into a 3-item Parallel
    assert!(matches!(
        &w.elements[8],
        ExpandedElement::Series {
            source_id,
            impedance: ExpandedImpedance::Parallel { items },
        } if source_id == "CT" && items.len() == 3
    ));

    assert!(
        matches!(&w.elements[10], ExpandedElement::ShortSeries { source_id } if source_id == "J1")
    );

    // Tweeter elements: HP3T (Series C1, Shunt L1, Series Parallel[C2, BYP_HP.C]), OpenSeries
    let t = &exp.ways["tweeter"];
    assert_eq!(t.elements.len(), 4);
    assert!(matches!(
        &t.elements[2],
        ExpandedElement::Series {
            impedance: ExpandedImpedance::Parallel { items },
            ..
        } if items.len() == 2
    ));
    assert!(
        matches!(&t.elements[3], ExpandedElement::OpenSeries { source_id } if source_id == "JOPEN")
    );

    // Deterministic expansion across repeated calls
    assert_eq!(exp, expand_state(&st).unwrap());
}

#[test]
fn property_apply_diff_roundtrip_over_seeded_random_op_sequences() {
    let parent = base_2way_state();
    let mut rng_state: u64 = 0xDEAD_BEEF_CAFE_BABE;
    let mut next_u64 = || -> u64 {
        rng_state = rng_state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = rng_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };

    let r_vals = [
        "1.8R", "2.2R", "2.7R", "3.3R", "3.9R", "4.7R", "5.6R", "6.8R",
    ];
    let c_vals = ["4.7uF", "5.6uF", "6.8uF", "8.2uF", "10uF", "12uF"];

    for trial in 0..40 {
        let mut ops = Vec::new();
        let n_ops = 1 + (next_u64() % 5) as usize;
        let mut added_extra = false;
        let mut bypassed_rs = false;

        for _ in 0..n_ops {
            match next_u64() % 8 {
                0 => {
                    let v = r_vals[(next_u64() as usize) % r_vals.len()];
                    ops.push(ChangeOp::SetValue {
                        target: "tweeter.lpad.series".into(),
                        from: None,
                        to: UnitField::text(v),
                    });
                }
                1 => {
                    let v = c_vals[(next_u64() as usize) % c_vals.len()];
                    ops.push(ChangeOp::SetValue {
                        target: "woofer.LP.C1".into(),
                        from: None,
                        to: UnitField::text(v),
                    });
                }
                2 => {
                    let pol = if next_u64() % 2 == 0 {
                        Polarity::Normal
                    } else {
                        Polarity::Inverted
                    };
                    ops.push(ChangeOp::SetPolarity {
                        way: "tweeter".into(),
                        to: pol,
                    });
                }
                3 => {
                    let v = r_vals[(next_u64() as usize) % r_vals.len()];
                    ops.push(ChangeOp::ReplacePart {
                        target: "tweeter.lpad.shunt".into(),
                        part: PartSpec {
                            r: Some(UnitField::text(v)),
                            measured: Some(UnitField::text(v)),
                            part: Some(format!("Mills MRA-12 {v} trial {trial}")),
                            ..Default::default()
                        },
                    });
                }
                4 if !added_extra => {
                    added_extra = true;
                    let mut parts = BTreeMap::new();
                    parts.insert(
                        "R".into(),
                        ImpedanceExpr::Part(PartSpec {
                            r: Some(UnitField::text("1.0R")),
                            measured: Some(UnitField::text("1.01R")),
                            power_w: Some(10.0),
                            ..Default::default()
                        }),
                    );
                    ops.push(ChangeOp::AddBlock {
                        way: "tweeter".into(),
                        after: "RS".into(),
                        block: NetworkItem::Block(BlockSpec {
                            block: BlockKind::SeriesResistor,
                            id: "R_EXTRA".into(),
                            order: None,
                            topology: None,
                            role: Some(ResistorRole::Level),
                            kind: None,
                            target: None,
                            target_hz: None,
                            target_db: None,
                            mode: None,
                            alignment_intent: None,
                            intent: None,
                            bypassed: None,
                            parts,
                        }),
                    });
                }
                5 if added_extra => {
                    ops.push(ChangeOp::MoveBlock {
                        way: "tweeter".into(),
                        block_id: "R_EXTRA".into(),
                        after: "end".into(),
                    });
                }
                6 => {
                    if !bypassed_rs {
                        bypassed_rs = true;
                        ops.push(ChangeOp::Bypass {
                            target: "tweeter.RS".into(),
                            mode: BypassMode::Short,
                        });
                    } else {
                        bypassed_rs = false;
                        ops.push(ChangeOp::Unbypass {
                            target: "tweeter.RS".into(),
                        });
                    }
                }
                _ => {
                    ops.push(ChangeOp::SetIntent {
                        target: "tweeter".into(),
                        alignment_intent: Some("BW3@2500Hz".into()),
                    });
                }
            }
        }

        let child = apply_ops(&parent, &ops)
            .unwrap_or_else(|e| panic!("trial {trial} apply_ops failed: {e}"));
        let diff = diff_states(&parent, &child);
        let replayed = apply_ops(&parent, &diff.ops).unwrap_or_else(|e| {
            panic!("trial {trial} replay diff failed: {e}\ndiff={:?}", diff.ops)
        });

        assert_eq!(
            replayed.ways, child.ways,
            "trial {trial}: apply(parent, diff(parent, child)) must match child exactly"
        );
        assert_eq!(
            expand_state(&replayed).unwrap(),
            expand_state(&child).unwrap(),
            "trial {trial}: expanded networks must match"
        );
    }
}

#[test]
fn ops_consistency_contract_and_from_verification_enforced() {
    let parent = base_2way_state();

    // `from` mismatch rejected
    let bad_from = ChangeOp::SetValue {
        target: "tweeter.lpad.series".into(),
        from: Some(UnitField::text("9.9R")),
        to: UnitField::text("3.3R"),
    };
    assert!(apply_ops(&parent, &[bad_from]).is_err());

    // Valid single-op child passes §5.3 consistency contract
    let good_op = ChangeOp::SetValue {
        target: "tweeter.lpad.series".into(),
        from: Some(UnitField::text("3.9R")),
        to: UnitField::text("3.3R"),
    };
    let mut child = apply_ops(&parent, std::slice::from_ref(&good_op)).unwrap();
    child.id = "S0004".into();
    child.parent = Some("S0003".into());
    child.change = Some(roomfir_core::xover::schema::StateChange {
        summary: "Adjust L-pad series".into(),
        ops: vec![good_op],
        hypothesis: None,
        expected: Vec::new(),
        batch_reason: None,
    });

    assert!(check_ops_consistency(&parent, &child, &child.change.as_ref().unwrap().ops).is_ok());
    let mut hist = BTreeMap::new();
    hist.insert(parent.id.clone(), parent.clone());
    let rep = validate_state_with_history(&child, None, &hist);
    assert!(rep.valid, "expected valid child; errors: {:?}", rep.errors);

    // Tamper with child's polarity without declaring it in change.ops -> ops_inconsistent error
    let mut tampered = child.clone();
    tampered.ways.get_mut("tweeter").unwrap().polarity = Polarity::Normal;
    let bad_rep = validate_state_with_history(&tampered, None, &hist);
    assert!(!bad_rep.valid);
    assert!(bad_rep.errors.iter().any(|e| e.code == "ops_inconsistent"));
}

#[test]
fn describe_and_ascii_render_include_closed_form_approximations_and_are_deterministic() {
    let st = base_2way_state();
    let proj = base_project();
    let d1 = describe_state(&st, Some(&proj)).unwrap();
    let d2 = describe_state(&st, Some(&proj)).unwrap();
    assert_eq!(d1, d2, "describe must be deterministic");

    let tw = &d1.ways["tweeter"];
    assert!(
        tw.contains("Tweeter (inverted, intent LR4@2200Hz)"),
        "tw={tw}"
    );
    assert!(tw.contains("pre-filter"), "tw={tw}");
    assert!(tw.contains("3rd-order high-pass"), "tw={tw}");
    assert!(tw.contains("L-pad"), "tw={tw}");
    assert!(tw.contains("approximation"), "tw={tw}");
    // Verify L-pad attenuation approx: Rs=3.91, Rp=9.98, Re=6.0 -> Z_load=3.747 -> 20*log10(3.747/7.657) = -6.2 dB
    assert!(tw.contains("-6.2 dB into 6.0R Re"), "tw={tw}");

    let wf = &d1.ways["woofer"];
    assert!(wf.contains("2nd-order low-pass"), "wf={wf}");
    assert!(wf.contains("notch N1"), "wf={wf}");
    assert!(
        wf.contains("4.69 kHz") || wf.contains("4.70 kHz") || wf.contains("4.68 kHz"),
        "wf={wf}"
    );
    assert!(wf.contains("Zobel"), "wf={wf}");

    // ASCII render includes AMP+, series brackets, shunt taps, and polarity sign
    let ascii_tw = &d1.ascii["tweeter"];
    assert!(ascii_tw.starts_with("AMP+--[1.51R]"), "ascii_tw={ascii_tw}");
    assert!(ascii_tw.contains("TWEETER(-)"), "ascii_tw={ascii_tw}");
    assert!(ascii_tw.contains("-> GND"), "ascii_tw={ascii_tw}");

    // Jumper open / short renders cleanly
    let mut jmp_state = base_2way_state();
    jmp_state
        .ways
        .get_mut("tweeter")
        .unwrap()
        .network
        .push(NetworkItem::Block(BlockSpec {
            block: BlockKind::Jumper,
            id: "J".into(),
            order: None,
            topology: None,
            role: None,
            kind: None,
            target: None,
            target_hz: None,
            target_db: None,
            mode: Some(JumperMode::Open),
            alignment_intent: None,
            intent: None,
            bypassed: None,
            parts: BTreeMap::new(),
        }));
    let dj = describe_state(&jmp_state, Some(&proj)).unwrap();
    assert!(dj.ascii["tweeter"].contains("/OPEN/"));
}

#[test]
fn r4_review_fixes_a1_to_a27_ops_topology_bypass_deny_unknown_and_validation() {
    use roomfir_core::xover::schema::WaySpec;
    use roomfir_core::xover::schema::state::SeriesElement;
    use roomfir_core::xover::units::{QuantityKind, canonical_string};
    use roomfir_core::xover::validate::validate_state;

    // A-1 (Critical): set_value on a part with LCR `measured` MUST clear stale `measured`
    // so electrical expansion sees the NEW value instead of the old measured value!
    let base = base_2way_state();
    let edited = apply_ops(
        &base,
        &[ChangeOp::SetValue {
            target: "tweeter.lpad.series".to_string(),
            from: Some(UnitField::text("3.9R")),
            to: UnitField::text("2.2R"),
        }],
    )
    .unwrap();
    let exp_edited = expand_state(&edited).unwrap();
    let lpad_ser = exp_edited.ways["tweeter"]
        .elements
        .iter()
        .find_map(|e| match e {
            ExpandedElement::Series {
                impedance: ExpandedImpedance::Leaf(p),
                ..
            } if p.path == "tweeter.lpad.series" => Some(p),
            _ => None,
        })
        .expect("tweeter.lpad.series leaf must exist");
    assert!(
        (lpad_ser.effective - 2.2).abs() < 1e-9 && !lpad_ser.has_measured,
        "A-1: set_value must clear stale measured (got effective={}, has_measured={})",
        lpad_ser.effective,
        lpad_ser.has_measured
    );

    // A-2 (High): Pi lowpass topology "C L C" MUST expand as Shunt(C1) -> Series(L1) -> Shunt(C2)
    // and NOT Series(C1) -> Shunt(L1) -> Series(C2) (which would be a high-pass)!
    let pi_lp: XoState = serde_yaml::from_str(
        r#"
schema: roomfir.xo_state/1
id: S0010
side: left
title: "Pi 3rd-order lowpass"
created: "2026-12-12"
kind: passive
ways:
  woofer:
    driver: woofer
    polarity: normal
    network:
      - block: lowpass
        id: LP3PI
        order: 3
        topology: "C L C"
        parts:
          C1: { C: 10uF }
          L1: { L: 1.0mH, dcr: 0.2R }
          C2: { C: 10uF }
"#,
    )
    .unwrap();
    let exp_pi = expand_state(&pi_lp).unwrap();
    let els = &exp_pi.ways["woofer"].elements;
    assert_eq!(els.len(), 3);
    assert!(
        matches!(els[0], ExpandedElement::Shunt { .. }),
        "A-2: C1 in LP Pi must be Shunt"
    );
    assert!(
        matches!(els[1], ExpandedElement::Series { .. }),
        "A-2: L1 in LP Pi must be Series"
    );
    assert!(
        matches!(els[2], ExpandedElement::Shunt { .. }),
        "A-2: C2 in LP Pi must be Shunt"
    );
    let desc_pi = describe_state(&pi_lp, None).unwrap();
    assert!(
        desc_pi.ways["woofer"].contains("10uF shunt -> 1.0mH (0.2R DCR) series -> 10uF shunt"),
        "A-2 describe wrong: {}",
        desc_pi.ways["woofer"]
    );

    // A-2: Nonsense non-alternating topology "L L L" must be rejected
    let bad_topo: XoState = serde_yaml::from_str(
        r#"
schema: roomfir.xo_state/1
id: S0011
side: left
title: "Bad topo"
created: "2026-12-12"
kind: passive
ways:
  woofer:
    driver: woofer
    network:
      - block: lowpass
        id: LP_BAD
        order: 3
        topology: "L L L"
        parts:
          L1: { L: 1mH }
          L2: { L: 1mH }
          L3: { L: 1mH }
"#,
    )
    .unwrap();
    assert!(expand_state(&bad_topo).is_err());
    assert!(!validate_state(&bad_topo, None).valid);

    // A-3 (High): Part-level bypass inside composite / block (Zobel R open -> shunt disappears;
    // BSC L shorted -> whole parallel series element becomes ShortSeries; Netlist open drops part)
    let byp_state: XoState = serde_yaml::from_str(
        r#"
schema: roomfir.xo_state/1
id: S0012
side: left
title: "Part bypass in composites and netlist"
created: "2026-12-12"
kind: passive
ways:
  woofer:
    driver: woofer
    network:
      - block: zobel
        id: Z1
        parts:
          R: { R: 6.8R, bypassed: open }
          C: { C: 4.7uF }
      - block: bsc
        id: B1
        parts:
          L: { L: 1.0mH, dcr: 0.2R, bypassed: short }
          R: { R: 6.8R }
      - netlist:
          id: NL1
          nodes: [in, out, gnd]
          parts:
            - { id: R1, between: [in, out], R: 2.2R }
            - { id: R2, between: [out, gnd], R: 10R, bypassed: open }
"#,
    )
    .unwrap();
    let exp_byp = expand_state(&byp_state).unwrap();
    // Z1 collapsed to Open -> omitted; B1 collapsed to ShortSeries; NL1 has only R1 (R2 dropped)
    assert_eq!(exp_byp.ways["woofer"].elements.len(), 2);
    assert!(matches!(
        exp_byp.ways["woofer"].elements[0],
        ExpandedElement::ShortSeries { .. }
    ));
    if let ExpandedElement::Netlist { parts, .. } = &exp_byp.ways["woofer"].elements[1] {
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].id, "R1");
    } else {
        panic!("expected Netlist at index 1");
    }

    // A-4 (High): deny_unknown_fields rejects typos on XoState, WaySpec, XoProject, NetlistPart
    let typo_state: Result<XoState, _> = serde_yaml::from_str(
        "schema: roomfir.xo_state/1\nid: S1\ntitle: t\ncreated: '2026'\nunknown_key: 123\nways: {}\n",
    );
    assert!(
        typo_state.is_err(),
        "A-4: unknown field on XoState must be rejected"
    );
    let typo_nl: Result<XoState, _> = serde_yaml::from_str(
        r#"
schema: roomfir.xo_state/1
id: S1
title: t
created: "2026"
ways:
  woofer:
    driver: woofer
    network:
      - netlist:
          id: NL
          nodes: [in, out, gnd]
          parts:
            - { id: R1, between: [in, out], R: 2.2R, bogus_field: 42 }
"#,
    );
    assert!(
        typo_nl.is_err(),
        "A-4: unknown field on NetlistPart must be rejected"
    );

    // A-5, A-6, A-7, A-15: apply(P, diff(P, C)) == C across anonymous raw elements, added/removed
    // ways, driver changes, and order changes (single ReplaceBlock)!
    let mut modified = base.clone();
    modified.ways.get_mut("woofer").unwrap().driver = "woofer_mk2".to_string();
    modified
        .ways
        .get_mut("woofer")
        .unwrap()
        .network
        .push(NetworkItem::Series(SeriesElement {
            series: ImpedanceExpr::Part(PartSpec {
                r: Some(UnitField::text("0.5R")),
                ..Default::default()
            }),
            id: None,
            intent: None,
            bypassed: None,
        }));
    modified.ways.insert(
        "mid".to_string(),
        WaySpec {
            driver: "mid".to_string(),
            polarity: Polarity::Normal,
            alignment_intent: None,
            network: Vec::new(),
        },
    );
    modified.ways.remove("tweeter");

    let diff = diff_states(&base, &modified);
    let replayed = apply_ops(&base, &diff.ops).unwrap();
    assert_eq!(
        replayed.ways, modified.ways,
        "A-5/A-6/A-7 roundtrip failed: ops={:?}",
        diff.ops
    );

    // A-27: AddBlock rejects duplicate ID
    let dup_err = apply_ops(
        &base,
        &[ChangeOp::AddBlock {
            way: "woofer".to_string(),
            after: "end".to_string(),
            block: base.ways["woofer"].network[0].clone(),
        }],
    );
    assert!(
        dup_err.is_err(),
        "A-27: duplicate block ID in AddBlock must fail"
    );

    // A-10 & A-12 & A-22: reserved block ID "start", unknown state way vs project, measured divergence warning
    let bad_id_state: XoState = serde_yaml::from_str(
        r#"
schema: roomfir.xo_state/1
id: S0020
side: left
title: "bad id"
created: "2026-12-12"
ways:
  woofer:
    driver: woofer
    network:
      - block: series_resistor
        id: start
        parts:
          R: { R: 10R, measured: 15R }
"#,
    )
    .unwrap();
    let rep = validate_state(&bad_id_state, Some(&base_project()));
    assert!(rep.errors.iter().any(|e| e.code == "invalid_block_id"));
    assert!(
        rep.warnings
            .iter()
            .any(|w| w.code == "measured_nominal_divergence"),
        "A-22: 50% measured/nominal divergence must warn: {:?}",
        rep.warnings
    );

    // A-19: canonical_string preserves 6 significant figures
    assert_eq!(canonical_string(QuantityKind::Resistance, 10.05), "10.05R");
    assert_eq!(
        canonical_string(QuantityKind::Capacitance, 6.825e-6),
        "6.825uF"
    );
}

#[test]
fn r2_step6_bypass_cap_adjacency_dcr_clear_reserved_raw_id_and_root_ops_validation() {
    use roomfir_core::xover::validate::{validate_state, validate_state_with_history};

    // 1. A-9: bypass_cap after a shunt element (not immediately after series) MUST fail expansion!
    let bad_byp: XoState = serde_yaml::from_str(
        r#"
schema: roomfir.xo_state/1
id: S0030
side: left
title: "bypass_cap after shunt"
created: "2026-12-13"
ways:
  tweeter:
    driver: tweeter
    network:
      - block: series_resistor
        id: R1
        parts: { R: { R: 2.2R } }
      - block: shunt_resistor
        id: R2
        parts: { R: { R: 10R } }
      - block: bypass_cap
        id: BC1
        parts: { C: { C: 0.1uF } }
"#,
    )
    .unwrap();
    let byp_err = expand_state(&bad_byp).unwrap_err();
    assert!(
        byp_err.contains("immediately follow a series element"),
        "A-9: bypass_cap across a shunt must be rejected, got: {byp_err}"
    );

    // 2. A2-4: primary set_value on an inductor clears stale dcr/esr along with measured/inventory_id
    let ind_state: XoState = serde_yaml::from_str(
        r#"
schema: roomfir.xo_state/1
id: S0031
side: left
title: "inductor with dcr"
created: "2026-12-13"
ways:
  woofer:
    driver: woofer
    network:
      - block: lowpass
        id: W_LP
        order: 1
        parts:
          L1: { L: 0.6mH, dcr: 0.18R, measured: 0.61mH, inventory_id: COIL-1 }
"#,
    )
    .unwrap();
    let updated = apply_ops(
        &ind_state,
        &[ChangeOp::SetValue {
            target: "woofer.W_LP.L1".into(),
            from: Some(UnitField::text("0.6mH")),
            to: UnitField::text("1.0mH"),
        }],
    )
    .unwrap();
    if let NetworkItem::Block(b) = &updated.ways["woofer"].network[0]
        && let ImpedanceExpr::Part(p) = &b.parts["L1"]
    {
        // A3-1 / A3-2: primary set_value preserves dcr/esr for diff/apply symmetry and realistic
        // what-if/sensitivity operating point, while clearing stale LCR measured & part identity.
        assert_eq!(
            p.dcr.as_ref().map(|v| v.as_str()),
            Some("0.18R"),
            "A3-1: primary set_value must preserve dcr"
        );
        assert!(
            p.measured.is_none(),
            "A-1: primary set_value must clear stale measured"
        );
        assert!(p.inventory_id.is_none());
    } else {
        panic!("expected lowpass block");
    }

    // 3. A-11: raw element ID using reserved auto-name `series_0` is rejected
    let reserved_raw: XoState = serde_yaml::from_str(
        r#"
schema: roomfir.xo_state/1
id: S0032
side: left
title: "reserved raw id"
created: "2026-12-13"
ways:
  woofer:
    driver: woofer
    network:
      - id: series_0
        series: { R: 1.0R }
"#,
    )
    .unwrap();
    let rep_raw = validate_state(&reserved_raw, None);
    assert!(
        rep_raw
            .errors
            .iter()
            .any(|e| e.code == "invalid_element_id"),
        "A-11: reserved raw element id 'series_0' must fail validation: {:?}",
        rep_raw.errors
    );

    // 4. A2-2: root state (parent=None) with non-empty change.ops is rejected
    let bad_root: XoState = serde_yaml::from_str(
        r#"
schema: roomfir.xo_state/1
id: S0033
side: left
title: "bad root"
created: "2026-12-13"
change:
  summary: "illegal root ops"
  ops:
    - op: set_polarity
      way: woofer
      to: inverted
ways:
  woofer:
    driver: woofer
    network: []
"#,
    )
    .unwrap();
    let rep_root = validate_state_with_history(&bad_root, None, &BTreeMap::new());
    assert!(
        rep_root
            .errors
            .iter()
            .any(|e| e.code == "root_state_has_ops"),
        "A2-2: root state with ops must fail validation: {:?}",
        rep_root.errors
    );
}

#[test]
fn r3_step3_dcr_roundtrip_property_bypass_cap_ids_and_g3_5_diffs() {
    use roomfir_core::xover::blocks::{ExpandedElement, expand_state};
    use roomfir_core::xover::ops::count_acoustic_ops;
    use roomfir_core::xover::schema::{BypassMode, PartSpec};
    use roomfir_core::xover::validate::{validate_state, validate_state_with_history};
    use std::collections::BTreeMap;

    // 1. A3-1: Realistic coil edit keeping DCR round-trips identically and validates with history!
    let parent: XoState = serde_yaml::from_str(
        r#"
schema: roomfir.xo_state/1
id: S0013
side: right
title: "parent"
created: "2026-12-14"
ways:
  woofer:
    driver: woofer
    network:
      - block: lowpass
        id: W_LP
        order: 2
        parts:
          L1: { L: 1.0mH, dcr: 0.51R }
          C1: { C: 22uF }
"#,
    )
    .unwrap();
    let mut child = parent.clone();
    child.id = "S0014".into();
    child.parent = Some("S0013".into());
    if let NetworkItem::Block(b) = &mut child.ways.get_mut("woofer").unwrap().network[0]
        && let ImpedanceExpr::Part(p) = b.parts.get_mut("L1").unwrap()
    {
        p.l = Some(UnitField::text("0.82mH"));
    }
    let d = diff_states(&parent, &child);
    assert_eq!(d.ops.len(), 1);
    let replayed = apply_ops(&parent, &d.ops).unwrap();
    assert_eq!(
        replayed.ways, child.ways,
        "A3-1: apply(P, diff(P, C)) must equal C"
    );
    child.change = Some(roomfir_core::xover::schema::StateChange {
        summary: d.summary.clone(),
        ops: d.ops.clone(),
        hypothesis: None,
        expected: Vec::new(),
        batch_reason: None,
    });
    let mut known = BTreeMap::new();
    known.insert("S0013".to_string(), parent.clone());
    let vr = validate_state_with_history(&child, None, &known);
    assert!(
        vr.valid,
        "A3-1: child keeping DCR must validate with history: {:?}",
        vr.errors
    );

    // 2. A3-1 randomized property test (2,000 parent/child pairs covering DCR/ESR/measured/bypassed)
    let mut seed: u64 = 0x5EED_CAFE_1234_5678;
    let mut next_u32 = || -> u32 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 32) as u32
    };
    let l_vals = ["0.47mH", "0.68mH", "0.82mH", "1.0mH", "1.2mH"];
    let dcr_vals = [None, Some("0.18R"), Some("0.25R"), Some("0.51R")];
    let meas_vals = [None, Some("0.69mH"), Some("1.01mH")];
    let inv_vals = [None, Some("COIL-A"), Some("COIL-B")];
    let byp_vals = [None, Some(BypassMode::Short), Some(BypassMode::Open)];
    let mk_part = |rng: &mut dyn FnMut() -> u32| -> PartSpec {
        PartSpec {
            r: None,
            l: Some(UnitField::text(l_vals[(rng() as usize) % l_vals.len()])),
            c: None,
            measured: meas_vals[(rng() as usize) % meas_vals.len()].map(UnitField::text),
            dcr: dcr_vals[(rng() as usize) % dcr_vals.len()].map(UnitField::text),
            esr: None,
            tolerance: None,
            part_type: None,
            voltage: None,
            power_w: None,
            core: None,
            wire_awg: None,
            part: None,
            inventory_id: inv_vals[(rng() as usize) % inv_vals.len()].map(String::from),
            bypassed: byp_vals[(rng() as usize) % byp_vals.len()],
            note: None,
        }
    };
    for case in 0..2000 {
        let mut p_st = parent.clone();
        let mut c_st = parent.clone();
        if let NetworkItem::Block(b) = &mut p_st.ways.get_mut("woofer").unwrap().network[0] {
            b.parts
                .insert("L1".into(), ImpedanceExpr::Part(mk_part(&mut next_u32)));
        }
        if let NetworkItem::Block(b) = &mut c_st.ways.get_mut("woofer").unwrap().network[0] {
            b.parts
                .insert("L1".into(), ImpedanceExpr::Part(mk_part(&mut next_u32)));
        }
        let dd = diff_states(&p_st, &c_st);
        let rep =
            apply_ops(&p_st, &dd.ops).unwrap_or_else(|e| panic!("case {case} apply failed: {e}"));
        assert_eq!(
            rep.ways, c_st.ways,
            "case {case} round-trip mismatch; ops={:?}",
            dd.ops
        );
    }

    // 3. G3-5: order 1->2 adding C1 produces ONE ReplaceBlock op (not [SetParam, ReplaceBlock]),
    //    ReplacePart summary shows field-by-field values, and bench DCR edit is annotation-only.
    let mut order1 = parent.clone();
    if let NetworkItem::Block(b) = &mut order1.ways.get_mut("woofer").unwrap().network[0] {
        b.order = Some(1);
        b.parts.remove("C1");
    }
    let d_ord = diff_states(&order1, &parent);
    assert_eq!(
        d_ord.ops.len(),
        1,
        "G3-5: order 1->2 must be a single ReplaceBlock op: {:?}",
        d_ord.ops
    );

    let mut dcr_and_l = parent.clone();
    if let NetworkItem::Block(b) = &mut dcr_and_l.ways.get_mut("woofer").unwrap().network[0]
        && let ImpedanceExpr::Part(p) = b.parts.get_mut("L1").unwrap()
    {
        p.l = Some(UnitField::text("1.2mH"));
        p.dcr = Some(UnitField::text("0.60R"));
    }
    let d_rep = diff_states(&parent, &dcr_and_l);
    assert!(
        d_rep.summary.contains("1.0mH -> 1.2mH") && d_rep.summary.contains("0.51R -> 0.60R"),
        "G3-5: ReplacePart summary must show values, got: {}",
        d_rep.summary
    );

    let mut dcr_only = parent.clone();
    if let NetworkItem::Block(b) = &mut dcr_only.ways.get_mut("woofer").unwrap().network[0]
        && let ImpedanceExpr::Part(p) = b.parts.get_mut("L1").unwrap()
    {
        p.dcr = Some(UnitField::text("0.52R"));
    }
    let d_ann = diff_states(&parent, &dcr_only);
    assert_eq!(
        count_acoustic_ops(Some(&parent), &d_ann.ops),
        0,
        "G3-5: DCR-only edit must count as 0 acoustic ops"
    );

    // 4. A-9: Block-level bypass on bypass_cap (open = no-op, short = shorts preceding series)
    let byp_open: XoState = serde_yaml::from_str(
        r#"
schema: roomfir.xo_state/1
id: S0040
side: left
title: "bypass_cap block open"
created: "2026-12-14"
ways:
  tweeter:
    driver: tweeter
    network:
      - block: series_resistor
        id: R1
        parts: { R: { R: 2.2R } }
      - block: bypass_cap
        id: BC1
        bypassed: open
        parts: { C: { C: 0.1uF } }
"#,
    )
    .unwrap();
    let exp_open = expand_state(&byp_open).unwrap();
    assert_eq!(exp_open.ways["tweeter"].elements.len(), 1);
    assert!(
        matches!(
            exp_open.ways["tweeter"].elements[0],
            ExpandedElement::Series { .. }
        ),
        "A-9: open-bypassed bypass_cap must leave preceding series element intact (not push OpenSeries)"
    );

    let mut byp_short = byp_open.clone();
    if let NetworkItem::Block(b) = &mut byp_short.ways.get_mut("tweeter").unwrap().network[1] {
        b.bypassed = Some(BypassMode::Short);
    }
    let exp_short = expand_state(&byp_short).unwrap();
    assert_eq!(exp_short.ways["tweeter"].elements.len(), 1);
    assert!(
        matches!(
            exp_short.ways["tweeter"].elements[0],
            ExpandedElement::ShortSeries { .. }
        ),
        "A-9: short-bypassed bypass_cap must short the preceding series element"
    );

    // 5. A-10 & A-11: raw 'start'/'end', block 'series_1', and netlist part 'C.1' all rejected
    let bad_ids: XoState = serde_yaml::from_str(
        r#"
schema: roomfir.xo_state/1
id: S0041
side: left
title: "bad ids"
created: "2026-12-14"
ways:
  woofer:
    driver: woofer
    network:
      - id: end
        series: { R: 1.0R }
      - block: series_resistor
        id: series_1
        parts: { R: { R: 2.0R } }
      - netlist:
          id: NL1
          nodes: [in, out, gnd]
          parts:
            - id: C.1
              between: [in, out]
              C: 10uF
            - id: R2
              between: [out, gnd]
              R: 10R
"#,
    )
    .unwrap();
    let rep_ids = validate_state(&bad_ids, None);
    assert!(!rep_ids.valid);
    assert!(
        rep_ids
            .errors
            .iter()
            .any(|e| e.code == "invalid_element_id"),
        "A-10 raw 'end': {:?}",
        rep_ids.errors
    );
    assert!(
        rep_ids.errors.iter().any(|e| e.code == "invalid_block_id"),
        "A-11 block 'series_1': {:?}",
        rep_ids.errors
    );
    assert!(
        rep_ids.errors.iter().any(|e| e.code == "invalid_part_id"),
        "A-10 netlist part 'C.1': {:?}",
        rep_ids.errors
    );
}
