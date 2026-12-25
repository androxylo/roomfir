// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Step X10 tests (§8.1 & §8.2):
//! 1. Closed-form electrical verification (1st/2nd-order LP, L-pad, series-shunt notch)
//! 2. ABCD ladder vs MNA `Netlist` exact equivalence (< 1e-9 error)
//! 3. Parametric LM impedance estimation with 0.2 dB measurement noise:
//!    - Naked + 2 probes + 3 states: |Z| within 5% over 100 Hz - 10 kHz, fs within 3%
//!    - States only: |Z| within 10% in sensitive bands + probe suggestions
//! 4. What-if prediction (< 0.3 dB vs actual synthetic measurement), sensitivity ranking,
//!    and `model_mismatch` detection.

mod support;

use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use realfft::num_complex::Complex64;
use roomfir_core::xover::XO_PROJECT_SCHEMA;
use roomfir_core::xover::blocks::{expand_state, expand_way};
use roomfir_core::xover::digest::compute_and_store_digest;
use roomfir_core::xover::impedance_fit::{DriverImpedanceModel, estimate_driver_impedance};
use roomfir_core::xover::ingest::{ImportMappingItem, import_measurements};
use roomfir_core::xover::provenance::now_utc_iso8601;
use roomfir_core::xover::schema::state::NetlistWrapper;
use roomfir_core::xover::schema::{
    AuthorKind, BandPlanSpec, BlockKind, BlockSpec, ChangeOp, CrossoverPoint, DriverDatasheet,
    DriverMounting, DriverSpec, DriverUnit, ImpedanceExpr, MeasurementDefaults, MeasurementKind,
    MicPosition, NetlistPart, NetlistSpec, NetworkItem, PartSpec, Polarity, ProbeSpec,
    ProjectGoals, Side, SpeakerSpec, TargetGoal, TargetGoalKind, TimingBasis, VerdictPriority,
    WaySpec, XoProject,
};
use roomfir_core::xover::simulate::{
    check_model_mismatch, compute_sensitivity, eval_expanded_way_at_freq, predict_what_if,
    simulate_state,
};
use roomfir_core::xover::store::XoProjectStore;
use roomfir_core::xover::units::UnitField;
use support::xo_synth::DriverModel;

fn part_r(v: &str) -> ImpedanceExpr {
    ImpedanceExpr::Part(PartSpec {
        r: Some(UnitField::text(v)),
        ..PartSpec::default()
    })
}
fn part_l(v: &str) -> ImpedanceExpr {
    ImpedanceExpr::Part(PartSpec {
        l: Some(UnitField::text(v)),
        ..PartSpec::default()
    })
}
fn part_c(v: &str) -> ImpedanceExpr {
    ImpedanceExpr::Part(PartSpec {
        c: Some(UnitField::text(v)),
        ..PartSpec::default()
    })
}

fn block(
    kind: BlockKind,
    id: &str,
    order: Option<u8>,
    parts: &[(&str, ImpedanceExpr)],
) -> NetworkItem {
    let mut map = BTreeMap::new();
    for (k, v) in parts {
        map.insert((*k).to_string(), v.clone());
    }
    NetworkItem::Block(BlockSpec {
        block: kind,
        id: id.to_string(),
        order,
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
        parts: map,
    })
}

#[test]
fn x10_closed_form_checks_and_ladder_vs_mna_netlist_equivalence() {
    let r_load = Complex64::new(8.0, 0.0);

    // 1. 1st-order LP (L = 1.0 mH into 8 Ohm): T(f) = R / (R + j*w*L)
    let lp1 = WaySpec {
        driver: "woofer".into(),
        polarity: Polarity::Normal,
        alignment_intent: None,
        network: vec![block(
            BlockKind::Lowpass,
            "LP1",
            Some(1),
            &[("L1", part_l("1mH"))],
        )],
    };
    let exp_lp1 = expand_way("woofer", &lp1).unwrap();
    for f in [100.0, 500.0, 1273.24, 5000.0] {
        let (t, z_in) = eval_expanded_way_at_freq(&exp_lp1, f, r_load).unwrap();
        let zl = Complex64::new(0.0, 2.0 * PI * f * 1e-3);
        let t_exact = r_load / (r_load + zl);
        let z_exact = r_load + zl;
        assert!((t - t_exact).norm() < 1e-9, "LP1 T mismatch at {f} Hz");
        assert!(
            (z_in - z_exact).norm() < 1e-9,
            "LP1 Z_in mismatch at {f} Hz"
        );
    }

    // 2. 6 dB L-pad into 8 Ohm (R_ser = 4.0R, R_shunt = 8.0R): Z_in = 8.0 Ohm, |T| = 0.5 (-6.02 dB)
    let lpad = WaySpec {
        driver: "tweeter".into(),
        polarity: Polarity::Normal,
        alignment_intent: None,
        network: vec![block(
            BlockKind::Lpad,
            "PAD1",
            None,
            &[("series", part_r("4R")), ("shunt", part_r("8R"))],
        )],
    };
    let exp_lpad = expand_way("tweeter", &lpad).unwrap();
    let (t_pad, z_pad) = eval_expanded_way_at_freq(&exp_lpad, 2000.0, r_load).unwrap();
    assert!(
        (t_pad.norm() - 0.5).abs() < 1e-9,
        "L-pad gain: {}",
        t_pad.norm()
    );
    assert!(
        (z_pad.re - 8.0).abs() < 1e-9 && z_pad.im.abs() < 1e-9,
        "L-pad Z_in: {z_pad}"
    );

    // 3. Series-shunt notch (R=4.7R, L=0.4mH, C=2.86uF into 8 Ohm) at f0 = 1/(2*pi*sqrt(LC))
    let f0 = 1.0 / (2.0 * PI * (0.4e-3 * 2.86e-6_f64).sqrt());
    let mut notch_b = BlockSpec {
        block: BlockKind::Notch,
        id: "N1".into(),
        order: None,
        topology: None,
        role: None,
        kind: Some("series_shunt".into()),
        target: None,
        target_hz: None,
        target_db: None,
        mode: None,
        alignment_intent: None,
        intent: None,
        bypassed: None,
        parts: BTreeMap::new(),
    };
    notch_b.parts.insert("R".into(), part_r("4.7R"));
    notch_b.parts.insert("L".into(), part_l("0.4mH"));
    notch_b.parts.insert("C".into(), part_c("2.86uF"));
    let notch_way = WaySpec {
        driver: "woofer".into(),
        polarity: Polarity::Normal,
        alignment_intent: None,
        network: vec![
            block(
                BlockKind::SeriesResistor,
                "RS",
                None,
                &[("R", part_r("8R"))],
            ),
            NetworkItem::Block(notch_b),
        ],
    };
    let exp_notch = expand_way("woofer", &notch_way).unwrap();
    // At f0, LC reactance cancels -> shunt branch = 4.7R in parallel with 8R load = 2.961R
    // Divider with 8R series = 2.961 / (8 + 2.961) = 0.2701
    let (t_n, _) = eval_expanded_way_at_freq(&exp_notch, f0, r_load).unwrap();
    let z_par = (4.7 * 8.0) / (4.7 + 8.0);
    let t_n_exact = z_par / (8.0 + z_par);
    assert!(
        (t_n.norm() - t_n_exact).abs() < 1e-6,
        "notch at f0={f0:.1} Hz: got {}, expected {}",
        t_n.norm(),
        t_n_exact
    );

    // 4. Ladder vs MNA Netlist EXACT equivalence on 2nd-order HP + L-pad
    let ladder_way = WaySpec {
        driver: "tweeter".into(),
        polarity: Polarity::Normal,
        alignment_intent: None,
        network: vec![
            block(
                BlockKind::Highpass,
                "T_HP",
                Some(2),
                &[("C1", part_c("6.8uF")), ("L1", part_l("0.47mH"))],
            ),
            block(
                BlockKind::Lpad,
                "T_PAD",
                None,
                &[("series", part_r("2.2R")), ("shunt", part_r("15R"))],
            ),
        ],
    };
    let mna_way = WaySpec {
        driver: "tweeter".into(),
        polarity: Polarity::Normal,
        alignment_intent: None,
        network: vec![NetworkItem::Netlist(NetlistWrapper {
            netlist: NetlistSpec {
                id: "MNA_EQUIV".into(),
                nodes: vec!["in".into(), "n1".into(), "out".into(), "gnd".into()],
                parts: vec![
                    NetlistPart {
                        id: "C1".into(),
                        between: ["in".into(), "n1".into()],
                        spec: PartSpec {
                            c: Some(UnitField::text("6.8uF")),
                            ..PartSpec::default()
                        },
                    },
                    NetlistPart {
                        id: "L1".into(),
                        between: ["n1".into(), "gnd".into()],
                        spec: PartSpec {
                            l: Some(UnitField::text("0.47mH")),
                            ..PartSpec::default()
                        },
                    },
                    NetlistPart {
                        id: "R_ser".into(),
                        between: ["n1".into(), "out".into()],
                        spec: PartSpec {
                            r: Some(UnitField::text("2.2R")),
                            ..PartSpec::default()
                        },
                    },
                    NetlistPart {
                        id: "R_shunt".into(),
                        between: ["out".into(), "gnd".into()],
                        spec: PartSpec {
                            r: Some(UnitField::text("15R")),
                            ..PartSpec::default()
                        },
                    },
                ],
                intent: None,
                bypassed: None,
            },
        })],
    };
    let exp_lad = expand_way("tweeter", &ladder_way).unwrap();
    let exp_mna = expand_way("tweeter", &mna_way).unwrap();
    let z_complex = Complex64::new(6.8, 1.4);
    for f in [100.0, 500.0, 1500.0, 2200.0, 5000.0, 15_000.0] {
        let (tl, zl) = eval_expanded_way_at_freq(&exp_lad, f, z_complex).unwrap();
        let (tm, zm) = eval_expanded_way_at_freq(&exp_mna, f, z_complex).unwrap();
        assert!(
            (tl - tm).norm() < 1e-8,
            "ladder vs MNA T mismatch at {f} Hz: {tl} vs {tm}"
        );
        assert!(
            (zl - zm).norm() < 1e-7,
            "ladder vs MNA Z_in mismatch at {f} Hz: {zl} vs {zm}"
        );
    }
}

fn write_synth_fr_txt(
    path: &Path,
    freqs: &[f64],
    resp: &[Complex64],
    noise_seed: u64,
    noise_sigma_db: f64,
) {
    let mut f = File::create(path).unwrap();
    writeln!(f, "* Synthetic X10 FR").unwrap();
    let mut rng = noise_seed;
    let mut next_gauss = || -> f64 {
        // Box-Muller deterministic LCG
        let mut u = || {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (((rng >> 33) as f64) + 1.0) / ((u32::MAX as f64) + 2.0)
        };
        let u1 = u();
        let u2 = u();
        (-2.0 * u1.ln()).sqrt() * (2.0 * PI * u2).cos()
    };
    for (&freq, &c) in freqs.iter().zip(resp.iter()) {
        let spl = 85.0 + 20.0 * c.norm().max(1e-9).log10() + noise_sigma_db * next_gauss();
        let ph = c.arg().to_degrees();
        writeln!(f, "{freq:.3} {spl:.4} {ph:.3}").unwrap();
    }
}

fn make_x10_project(tag: &str, woofer_true: &DriverModel) -> (PathBuf, XoProjectStore) {
    let mut root = std::env::temp_dir();
    root.push(format!("roomfir_xo_x10_{tag}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    // Perturbed loose datasheet priors (~15-25% off truth), accurate DMM Re (+0.02 Ohm)
    let mut w_units = BTreeMap::new();
    w_units.insert(
        Side::Left,
        DriverUnit {
            serial: Some("W-L1".into()),
            re_dmm_ohm: Some(woofer_true.re_ohm + 0.02),
            notes: None,
        },
    );
    let mut drivers = BTreeMap::new();
    drivers.insert(
        "woofer".into(),
        DriverSpec {
            model: "Synth 6.5in Woofer".into(),
            role: None,
            library: None,
            nominal_impedance_ohm: Some(8.0),
            datasheet: Some(DriverDatasheet {
                re_ohm: Some(woofer_true.re_ohm * 1.08),
                le_mh: Some(woofer_true.le_mh * 0.75),
                fs_hz: Some(woofer_true.fs_hz * 1.18),
                qms: Some(woofer_true.qms * 0.80),
                qes: Some(woofer_true.qes * 1.15),
                qts: None,
                sensitivity_db: Some(87.0),
            }),
            baffle_position_mm: None,
            acoustic_depth_mm: None,
            units: w_units,
        },
    );
    drivers.insert(
        "tweeter".into(),
        DriverSpec {
            model: "Synth 1in Dome".into(),
            role: None,
            library: None,
            nominal_impedance_ohm: Some(8.0),
            datasheet: Some(DriverDatasheet {
                re_ohm: Some(6.0),
                le_mh: Some(0.05),
                fs_hz: Some(750.0),
                qms: Some(2.0),
                qes: Some(1.1),
                qts: None,
                sensitivity_db: Some(90.0),
            }),
            baffle_position_mm: None,
            acoustic_depth_mm: None,
            units: BTreeMap::new(),
        },
    );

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
        name: "X10 Sim Test".into(),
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
    let store = XoProjectStore::init(&root, "x10-sim", proj, None, None, AuthorKind::Cli)
        .unwrap()
        .value;
    (root, store)
}

#[test]
fn x10_impedance_estimation_hits_5pct_z_and_3pct_fs_targets_and_what_if_within_0_3_db() {
    let woofer_true = DriverModel::default_woofer();
    let tweeter_true = DriverModel::default_tweeter();
    let (root, store) = make_x10_project("zest_whatif", &woofer_true);
    let data_dir = root.join("synth_fr");
    fs::create_dir_all(&data_dir).unwrap();

    // Create 3 distinct woofer/tweeter passive states (S0003, S0004, S0005)
    let s3 = store
        .create_state_from_ops(
            "S0001",
            vec![
                ChangeOp::AddBlock {
                    way: "woofer".into(),
                    after: "end".into(),
                    block: block(
                        BlockKind::Lowpass,
                        "W_LP",
                        Some(2),
                        &[("L1", part_l("1.2mH")), ("C1", part_c("10uF"))],
                    ),
                },
                ChangeOp::AddBlock {
                    way: "tweeter".into(),
                    after: "end".into(),
                    block: block(
                        BlockKind::Highpass,
                        "T_HP",
                        Some(2),
                        &[("C1", part_c("6.8uF")), ("L1", part_l("0.47mH"))],
                    ),
                },
                ChangeOp::AddBlock {
                    way: "tweeter".into(),
                    after: "end".into(),
                    block: block(
                        BlockKind::SeriesResistor,
                        "T_R",
                        None,
                        &[("R", part_r("1.0R"))],
                    ),
                },
            ],
            "2nd-order baseline".into(),
            None,
            None,
            Vec::new(),
            Some("initial network".into()),
            true,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;

    let s4 = store
        .create_state_from_ops(
            &s3.id,
            vec![ChangeOp::SetValue {
                target: "woofer.W_LP.L1".into(),
                from: None,
                to: UnitField::text("2.2mH"),
            }],
            "Larger woofer L1".into(),
            None,
            None,
            Vec::new(),
            None,
            false,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;

    let s5 = store
        .create_state_from_ops(
            &s3.id,
            vec![ChangeOp::SetValue {
                target: "woofer.W_LP.C1".into(),
                from: None,
                to: UnitField::text("22uF"),
            }],
            "Larger woofer C1".into(),
            None,
            None,
            Vec::new(),
            None,
            false,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;

    // Synthesize FR grid (480 log bins, 20 Hz .. 20 kHz) with 0.2 dB Gaussian noise
    let freqs: Vec<f64> = (0..480)
        .map(|i| 20.0 * (20_000.0 / 20.0_f64).powf(i as f64 / 479.0))
        .collect();
    let naked_w: Vec<Complex64> = freqs
        .iter()
        .map(|&f| woofer_true.acoustic_response(f))
        .collect();
    let naked_t: Vec<Complex64> = freqs
        .iter()
        .map(|&f| tweeter_true.acoustic_response(f))
        .collect();

    let import_fr = |fname: &str,
                     resp: &[Complex64],
                     seed: u64,
                     noise: f64,
                     mapping: ImportMappingItem|
     -> String {
        let p = data_dir.join(fname);
        write_synth_fr_txt(&p, &freqs, resp, seed, noise);
        let m = import_measurements(&store, &p, &[mapping], AuthorKind::Cli)
            .unwrap()
            .value;
        compute_and_store_digest(&store, &m[0].id, false, AuthorKind::Cli).unwrap();
        m[0].id.clone()
    };

    // Import naked woofer + 2 probes (6.8R and 22R) + 3 solo states (0.2 dB measurement noise)
    let _m_wn = import_fr(
        "w_naked.txt",
        &naked_w,
        101,
        0.15,
        ImportMappingItem {
            rew_index: 0,
            side: Side::Left,
            state: None,
            session: Some("SE0001".into()),
            kind: MeasurementKind::DriverNaked,
            active_ways: vec!["woofer".into()],
            inactive_handling: Default::default(),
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
        },
    );
    let _m_tn = import_fr(
        "t_naked.txt",
        &naked_t,
        102,
        0.0,
        ImportMappingItem {
            rew_index: 0,
            side: Side::Left,
            state: None,
            session: Some("SE0001".into()),
            kind: MeasurementKind::DriverNaked,
            active_ways: vec!["tweeter".into()],
            inactive_handling: Default::default(),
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
        },
    );

    for (idx, (r_val, r_str)) in [(6.8_f64, "6.8R"), (22.0_f64, "22R")].iter().enumerate() {
        let probe_resp: Vec<Complex64> = freqs
            .iter()
            .zip(naked_w.iter())
            .map(|(&f, &d)| {
                let z = woofer_true.impedance(f);
                d * (z / (z + Complex64::new(*r_val, 0.0)))
            })
            .collect();
        let _ = import_fr(
            &format!("w_probe_{idx}.txt"),
            &probe_resp,
            200 + idx as u64,
            0.15,
            ImportMappingItem {
                rew_index: 0,
                side: Side::Left,
                state: None,
                session: Some("SE0001".into()),
                kind: MeasurementKind::NakedProbe,
                active_ways: vec!["woofer".into()],
                inactive_handling: Default::default(),
                polarity_override: BTreeMap::new(),
                crossover: None,
                position: "P1".into(),
                angle: None,
                drive: None,
                timing: None,
                gating: None,
                mounting: Some(DriverMounting::InCabinet),
                probe: Some(ProbeSpec {
                    r: UnitField::text(*r_str),
                    measured: Some(UnitField::text(*r_str)),
                }),
                fir: None,
                conditions: None,
                repeat_of: None,
            },
        );
    }

    for (idx, st) in [&s3, &s4, &s5].iter().enumerate() {
        let exp = expand_state(st).unwrap();
        let w_exp = &exp.ways["woofer"];
        let solo_resp: Vec<Complex64> = freqs
            .iter()
            .zip(naked_w.iter())
            .map(|(&f, &d)| {
                let (t, _) = eval_expanded_way_at_freq(w_exp, f, woofer_true.impedance(f)).unwrap();
                d * t
            })
            .collect();
        let _ = import_fr(
            &format!("w_solo_{}.txt", st.id),
            &solo_resp,
            300 + idx as u64,
            0.15,
            ImportMappingItem {
                rew_index: 0,
                side: Side::Left,
                state: Some(st.id.clone()),
                session: Some("SE0001".into()),
                kind: MeasurementKind::DriverSolo,
                active_ways: vec!["woofer".into()],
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
            },
        );
    }

    // Run §8.2 impedance fit!
    let est = estimate_driver_impedance(&store, Side::Left, "woofer", Some("P1"), AuthorKind::Cli)
        .expect("estimate_driver_impedance should succeed")
        .value;

    // Check fs within 3%
    let fs_err_pct = ((est.model.fs_hz - woofer_true.fs_hz).abs() / woofer_true.fs_hz) * 100.0;
    assert!(
        fs_err_pct < 3.0,
        "X10 target failed: fs_fit={:.2} Hz vs true={:.2} Hz (err={:.2}%, must be < 3%)",
        est.model.fs_hz,
        woofer_true.fs_hz,
        fs_err_pct
    );

    // Check |Z| within 5% across 100 Hz - 10 kHz
    let mut max_z_err_pct = 0.0_f64;
    for k in 0..40 {
        let f = 100.0 * (10_000.0 / 100.0_f64).powf(k as f64 / 39.0);
        let z_true = woofer_true.impedance(f).norm();
        let z_est = est.model.eval(f).norm();
        let err_pct = ((z_est - z_true).abs() / z_true) * 100.0;
        if err_pct > max_z_err_pct {
            max_z_err_pct = err_pct;
        }
    }
    assert!(
        max_z_err_pct < 5.0,
        "X10 target failed: max |Z| error over 100 Hz - 10 kHz = {:.2}% (must be < 5%)",
        max_z_err_pct
    );
    assert!(!est.probe_suggestions.is_empty());

    // Check `simulate_state` runs cleanly and uses persisted zest
    let sim = simulate_state(&store, &s3.id, None).unwrap();
    assert!(sim.ways["woofer"].impedance_source.starts_with("zest("));
    assert!(sim.input_impedance.z_min_ohm > 3.0);

    // Check `predict_what_if` for changing tweeter series R from 1.0R -> 4.7R matches analytic delta < 0.3 dB!
    let wif = predict_what_if(
        &store,
        &s3.id,
        &[ChangeOp::SetValue {
            target: "tweeter.T_R.R".into(),
            from: None,
            to: UnitField::text("4.7R"),
        }],
        Some("P1"),
    )
    .unwrap();
    let treble_band = wif
        .predicted_bands
        .iter()
        .find(|b| b.range_hz[0] >= 4000.0)
        .expect("expected treble band in what-if");
    // Analytic attenuation of changing tweeter R_ser from 1.0R to 4.7R into ~6 Ohm tweeter:
    // 20 * log10((6 + 1.0) / (6 + 4.7)) ≈ -3.68 dB
    let exp_cand = expand_state(
        &roomfir_core::xover::ops::apply_ops(
            &s3,
            &[ChangeOp::SetValue {
                target: "tweeter.T_R.R".into(),
                from: None,
                to: UnitField::text("4.7R"),
            }],
        )
        .unwrap(),
    )
    .unwrap();
    let exp_base = expand_state(&s3).unwrap();
    let z_tw = DriverImpedanceModel::from_driver_spec(
        &store.load_project().unwrap().drivers["tweeter"],
        Side::Left,
    );
    let f_mid_treble = (treble_band.range_hz[0] * treble_band.range_hz[1]).sqrt();
    let (tb, _) = eval_expanded_way_at_freq(
        &exp_base.ways["tweeter"],
        f_mid_treble,
        z_tw.eval(f_mid_treble),
    )
    .unwrap();
    let (tc, _) = eval_expanded_way_at_freq(
        &exp_cand.ways["tweeter"],
        f_mid_treble,
        z_tw.eval(f_mid_treble),
    )
    .unwrap();
    let exact_delta_db = 20.0 * (tc.norm() / tb.norm()).log10();
    assert!(
        (treble_band.delta_mean_db - exact_delta_db).abs() < 0.3,
        "what-if treble delta {:.2} dB vs exact {:.2} dB (must be < 0.3 dB)",
        treble_band.delta_mean_db,
        exact_delta_db
    );

    // Check `compute_sensitivity` reports negative treble sensitivity for T_R.R and ranks top levers
    let sens = compute_sensitivity(
        &store,
        &s3.id,
        "band_mean_db",
        Some(&treble_band.id),
        Some("P1"),
    )
    .unwrap();
    let tr_entry = sens
        .ranked
        .iter()
        .find(|e| e.block_id == "T_R")
        .expect("expected T_R in sensitivity ranking");
    assert!(tr_entry.delta_for_plus_10pct < 0.0);
    assert!(sens.ranked[0].sensitivity_per_ln.abs() >= tr_entry.sensitivity_per_ln.abs());

    // Check `check_model_mismatch`: accurate S0003 agrees (< 1.0 dB), wrong-part S0006 triggers mismatch!
    let mm_ok = check_model_mismatch(&store, &s3.id, "woofer", "P1")
        .unwrap()
        .expect("expected mismatch check result");
    assert!(
        !mm_ok.mismatch_detected,
        "accurate state should not flag mismatch: {}",
        mm_ok.message
    );

    // Create S0006 claiming L1=0.33mH while importing measurement from L1=2.2mH -> big model mismatch!
    let s6 = store
        .create_state_from_ops(
            &s3.id,
            vec![ChangeOp::SetValue {
                target: "woofer.W_LP.L1".into(),
                from: None,
                to: UnitField::text("0.33mH"),
            }],
            "Wrong part declared".into(),
            None,
            None,
            Vec::new(),
            None,
            false,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;
    let exp_s4 = expand_state(&s4).unwrap();
    let wrong_solo: Vec<Complex64> = freqs
        .iter()
        .zip(naked_w.iter())
        .map(|(&f, &d)| {
            let (t, _) =
                eval_expanded_way_at_freq(&exp_s4.ways["woofer"], f, woofer_true.impedance(f))
                    .unwrap();
            d * t
        })
        .collect();
    let _ = import_fr(
        "w_solo_wrong.txt",
        &wrong_solo,
        401,
        0.1,
        ImportMappingItem {
            rew_index: 0,
            side: Side::Left,
            state: Some(s6.id.clone()),
            session: Some("SE0001".into()),
            kind: MeasurementKind::DriverSolo,
            active_ways: vec!["woofer".into()],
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
        },
    );
    let mm_bad = check_model_mismatch(&store, &s6.id, "woofer", "P1")
        .unwrap()
        .expect("expected mismatch check result");
    assert!(
        mm_bad.mismatch_detected,
        "wrong part must trigger model_mismatch: {}",
        mm_bad.message
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn r7_epdr_open_series_per_leaf_power_lr2_impedance_cross_session_and_tweeter_prior() {
    use roomfir_core::xover::impedance_fit::load_impedance_estimate;
    use roomfir_core::xover::schema::BypassMode;
    use roomfir_core::xover::schema::state::{SeriesElement, ShuntElement};
    use roomfir_core::xover::simulate::benjamin_epdr_ohm;

    // 1. E-21: Exact Benjamin (1994) EPDR ratios at 0, 30, 45, 60 deg
    let z = 8.0_f64;
    assert!((benjamin_epdr_ohm(z, 0.0_f64.to_radians()) / z - 1.000).abs() < 0.002);
    assert!((benjamin_epdr_ohm(z, 30.0_f64.to_radians()) / z - 0.471).abs() < 0.003);
    assert!((benjamin_epdr_ohm(z, 45.0_f64.to_radians()) / z - 0.354).abs() < 0.003);
    assert!((benjamin_epdr_ohm(z, 60.0_f64.to_radians()) / z - 0.278).abs() < 0.003);

    // 2. E-22: Shunt 10R followed by OpenSeries must report Z_in = 10R (NOT 1e12R!)
    let open_after_shunt = WaySpec {
        driver: "woofer".into(),
        polarity: Polarity::Normal,
        alignment_intent: None,
        network: vec![
            NetworkItem::Shunt(ShuntElement {
                id: Some("SH1".into()),
                shunt: part_r("10R"),
                intent: None,
                bypassed: None,
            }),
            NetworkItem::Series(SeriesElement {
                id: Some("SER_OPEN".into()),
                series: part_r("3R"),
                intent: None,
                bypassed: Some(BypassMode::Open),
            }),
        ],
    };
    let exp_open = expand_way("woofer", &open_after_shunt).unwrap();
    let (t_open, zin_open) =
        eval_expanded_way_at_freq(&exp_open, 1000.0, Complex64::new(8.0, 0.0)).unwrap();
    assert!(t_open.norm() < 1e-9);
    assert!(
        (zin_open.re - 10.0).abs() < 1e-6 && zin_open.im.abs() < 1e-6,
        "E-22: OpenSeries after 10R shunt must see Z_in=10 Ohm, got {zin_open}"
    );

    // 3. E-33: Unknown netlist node must return Err instead of silently grounding
    let bad_netlist = WaySpec {
        driver: "tweeter".into(),
        polarity: Polarity::Normal,
        alignment_intent: None,
        network: vec![NetworkItem::Netlist(NetlistWrapper {
            netlist: NetlistSpec {
                id: "BAD_NL".into(),
                nodes: vec!["in".into(), "out".into(), "gnd".into()],
                parts: vec![NetlistPart {
                    id: "R1".into(),
                    between: ["in".into(), "typo_node".into()],
                    spec: PartSpec {
                        r: Some(UnitField::text("8R")),
                        ..PartSpec::default()
                    },
                }],
                intent: None,
                bypassed: None,
            },
        })],
    };
    let exp_bad_nl = expand_way("tweeter", &bad_netlist).unwrap();
    let nl_err =
        eval_expanded_way_at_freq(&exp_bad_nl, 1000.0, Complex64::new(8.0, 0.0)).unwrap_err();
    assert!(
        nl_err.contains("typo_node"),
        "E-33: expected undeclared node error, got: {nl_err}"
    );

    // 4. E-23: Per-leaf resistor power rating (L-pad series=2W, shunt=10W -> series MUST flag over_rating!)
    let woofer_true = DriverModel::default_woofer();
    let (root, store) = make_x10_project("r7_sim", &woofer_true);
    let lpad_rated = BlockSpec {
        block: BlockKind::Lpad,
        id: "PAD".into(),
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
        parts: BTreeMap::from([
            (
                "series".into(),
                ImpedanceExpr::Part(PartSpec {
                    r: Some(UnitField::text("4R")),
                    power_w: Some(2.0),
                    ..PartSpec::default()
                }),
            ),
            (
                "shunt".into(),
                ImpedanceExpr::Part(PartSpec {
                    r: Some(UnitField::text("8R")),
                    power_w: Some(10.0),
                    ..PartSpec::default()
                }),
            ),
        ]),
    };
    let st_pad = store
        .create_state_from_ops(
            "S0001",
            vec![ChangeOp::AddBlock {
                way: "tweeter".into(),
                after: "start".into(),
                block: NetworkItem::Block(lpad_rated),
            }],
            "Add L-pad with 2W series / 10W shunt".into(),
            None,
            None,
            Vec::new(),
            None,
            true,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;
    // At 12 Vrms into ~8 Ohm, series 4R drops ~6 Vrms -> P = 36 / 4 = 9 W (> 2 W rating!)
    let sim_pad = simulate_state(&store, &st_pad.id, Some(12.0)).unwrap();
    let ser_stress = sim_pad
        .part_stress
        .iter()
        .find(|s| s.way == "tweeter" && s.source_id.contains("series"))
        .expect("expected per-leaf PAD.series stress entry");
    assert_eq!(
        ser_stress.rated_power_w,
        Some(2.0),
        "E-23: series must keep its own 2W rating"
    );
    assert!(
        ser_stress.over_rating,
        "E-23: 9W on 2W series resistor must flag over_rating=true"
    );

    // 5. E-17: 0 observations must NOT persist a fake zest.yaml to disk
    let empty_est =
        estimate_driver_impedance(&store, Side::Left, "woofer", Some("P1"), AuthorKind::Cli)
            .unwrap()
            .value;
    assert_eq!(empty_est.observations_count, 0);
    assert!(
        load_impedance_estimate(&store, Side::Left, "woofer")
            .unwrap()
            .is_none(),
        "E-17: 0-observation prior-only estimate must NOT persist zest.yaml"
    );

    // 6. E-13 (LR-2 lossy semi-inductance) & E-14 (cross-session +0.8 dB probe offset) & E-15 (tweeter fs prior_dominated)
    let lr2_truth = DriverImpedanceModel {
        re_ohm: 5.80,
        le_mh: 0.25,
        r2_ohm: 6.0,
        l2_mh: 0.90,
        res_ohm: 47.6,
        fs_hz: 42.0,
        qms: 3.5,
    };
    let freqs: Vec<f64> = (0..260)
        .map(|i| 20.0 * (20_000.0 / 20.0_f64).powf(i as f64 / 259.0))
        .collect();
    let naked_w: Vec<Complex64> = freqs
        .iter()
        .map(|&f| woofer_true.acoustic_response(f))
        .collect();

    let import_fr_local = |name: &str, resp: &[Complex64], seed: u64, item: ImportMappingItem| {
        let p = root.join(name);
        write_synth_fr_txt(&p, &freqs, resp, seed, 0.12);
        import_measurements(&store, &p, &[item], AuthorKind::Cli).unwrap()
    };

    // Session SE0001 naked woofer
    import_fr_local(
        "lr2_w_naked.txt",
        &naked_w,
        11,
        ImportMappingItem {
            rew_index: 0,
            side: Side::Left,
            state: None,
            session: Some("SE0001".into()),
            kind: MeasurementKind::DriverNaked,
            active_ways: vec!["woofer".into()],
            inactive_handling: Default::default(),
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
        },
    );

    // Session SE0002 cross-session probes (+0.8 dB session level offset!) against LR-2 truth
    let gain_off = 10.0_f64.powf(0.8 / 20.0);
    for (idx, (r_val, label)) in [(4.7_f64, "4.7R"), (10.0, "10R"), (22.0, "22R")]
        .iter()
        .enumerate()
    {
        let probe_resp: Vec<Complex64> = freqs
            .iter()
            .zip(naked_w.iter())
            .map(|(&f, &d)| {
                let z = lr2_truth.eval(f);
                let r = Complex64::new(*r_val, 0.0);
                d * (z / (z + r)) * gain_off
            })
            .collect();
        import_fr_local(
            &format!("lr2_w_probe_{idx}.txt"),
            &probe_resp,
            21 + idx as u64,
            ImportMappingItem {
                rew_index: 0,
                side: Side::Left,
                state: None,
                session: Some("SE0002".into()),
                kind: MeasurementKind::NakedProbe,
                active_ways: vec!["woofer".into()],
                inactive_handling: Default::default(),
                polarity_override: BTreeMap::new(),
                crossover: None,
                position: "P1".into(),
                angle: None,
                drive: None,
                timing: None,
                gating: None,
                mounting: Some(DriverMounting::InCabinet),
                probe: Some(ProbeSpec {
                    r: UnitField::text(*label),
                    measured: None,
                }),
                fir: None,
                conditions: None,
                repeat_of: None,
            },
        );
    }

    let est_lr2 =
        estimate_driver_impedance(&store, Side::Left, "woofer", Some("P1"), AuthorKind::Cli)
            .unwrap()
            .value;
    let re_err_pct = ((est_lr2.model.re_ohm - lr2_truth.re_ohm) / lr2_truth.re_ohm).abs() * 100.0;
    let mut max_z_err_pct = 0.0_f64;
    for &f in &[100.0, 236.0, 500.0, 1000.0, 2200.0, 5000.0, 10_000.0] {
        let z_true = lr2_truth.eval(f).norm();
        let z_est = est_lr2.model.eval(f).norm();
        let pct = ((z_est - z_true) / z_true).abs() * 100.0;
        if pct > max_z_err_pct {
            max_z_err_pct = pct;
        }
    }
    assert!(
        re_err_pct < 8.0 && max_z_err_pct < 10.0,
        "E-13/E-14: LR-2 + cross-session +0.8 dB offset must stay accurate: Re={:.2} (err {:.1}%), max|Z|err={:.1}% (model={:?})",
        est_lr2.model.re_ohm,
        re_err_pct,
        max_z_err_pct,
        est_lr2.model
    );

    // E-15: Tweeter swept >= 800 Hz (D11) with fs=680 Hz must flag fs_hz as prior_dominated!
    let tw_true = DriverModel::default_tweeter();
    let naked_t: Vec<Complex64> = freqs
        .iter()
        .map(|&f| tw_true.acoustic_response(f))
        .collect();
    let probe_t: Vec<Complex64> = freqs
        .iter()
        .zip(naked_t.iter())
        .map(|(&f, &d)| {
            let z = tw_true.impedance(f);
            d * (z / (z + Complex64::new(10.0, 0.0)))
        })
        .collect();
    import_fr_local(
        "tw_naked.txt",
        &naked_t,
        51,
        ImportMappingItem {
            rew_index: 0,
            side: Side::Left,
            state: None,
            session: Some("SE0001".into()),
            kind: MeasurementKind::DriverNaked,
            active_ways: vec!["tweeter".into()],
            inactive_handling: Default::default(),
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
        },
    );
    import_fr_local(
        "tw_probe.txt",
        &probe_t,
        52,
        ImportMappingItem {
            rew_index: 0,
            side: Side::Left,
            state: None,
            session: Some("SE0001".into()),
            kind: MeasurementKind::NakedProbe,
            active_ways: vec!["tweeter".into()],
            inactive_handling: Default::default(),
            polarity_override: BTreeMap::new(),
            crossover: None,
            position: "P1".into(),
            angle: None,
            drive: None,
            timing: None,
            gating: None,
            mounting: Some(DriverMounting::InCabinet),
            probe: Some(ProbeSpec {
                r: UnitField::text("10R"),
                measured: None,
            }),
            fir: None,
            conditions: None,
            repeat_of: None,
        },
    );
    let est_tw =
        estimate_driver_impedance(&store, Side::Left, "tweeter", Some("P1"), AuthorKind::Cli)
            .unwrap()
            .value;
    let fs_param = est_tw
        .params
        .iter()
        .find(|p| p.name == "fs_hz")
        .expect("expected fs_hz param");
    assert!(
        fs_param.prior_dominated,
        "E-15: tweeter fs ({:.1} Hz) unobserved below 800 Hz floor MUST be prior_dominated=true: {fs_param:?}",
        fs_param.value
    );

    // A3-2: compute_sensitivity must preserve coil DCR (and LCR measured) during ±5% perturbation!
    let dcr_state_0 = store
        .create_state_from_ops(
            "S0001",
            vec![ChangeOp::AddBlock {
                way: "woofer".into(),
                after: "start".into(),
                block: NetworkItem::Block(BlockSpec {
                    block: BlockKind::Lowpass,
                    id: "W_LP_DCR".into(),
                    order: Some(2),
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
                    parts: BTreeMap::from([
                        (
                            "L1".into(),
                            ImpedanceExpr::Part(PartSpec {
                                l: Some(UnitField::text("1.0mH")),
                                dcr: Some(UnitField::text("0.51R")),
                                ..PartSpec::default()
                            }),
                        ),
                        ("C1".into(), part_c("18uF")),
                    ]),
                }),
            }],
            "Woofer LP with 0.51R DCR".into(),
            None,
            None,
            Vec::new(),
            None,
            false,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;
    let dcr_state_nodcr = store
        .create_state_from_ops(
            &dcr_state_0.id,
            vec![ChangeOp::ReplacePart {
                target: "woofer.W_LP_DCR.L1".into(),
                part: PartSpec {
                    l: Some(UnitField::text("1.0mH")),
                    dcr: None,
                    ..PartSpec::default()
                },
            }],
            "Woofer LP without DCR".into(),
            None,
            None,
            Vec::new(),
            None,
            false,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;
    let sens_with_dcr = compute_sensitivity(
        &store,
        &dcr_state_0.id,
        "band_mean_db",
        Some("B3"),
        Some("P1"),
    )
    .unwrap();
    let sens_no_dcr = compute_sensitivity(
        &store,
        &dcr_state_nodcr.id,
        "band_mean_db",
        Some("B3"),
        Some("P1"),
    )
    .unwrap();
    let l1_with = sens_with_dcr
        .ranked
        .iter()
        .find(|e| e.block_id == "W_LP_DCR" && e.part_name == "L1")
        .expect("expected W_LP_DCR.L1 sensitivity");
    let l1_no = sens_no_dcr
        .ranked
        .iter()
        .find(|e| e.block_id == "W_LP_DCR" && e.part_name == "L1")
        .expect("expected W_LP_DCR.L1 sensitivity");
    assert!(
        (l1_with.sensitivity_per_ln - l1_no.sensitivity_per_ln).abs() > 0.01,
        "A3-2: coil sensitivity must reflect its 0.51R DCR instead of stripping DCR to 0R (with={:.4}, without={:.4})",
        l1_with.sensitivity_per_ln,
        l1_no.sensitivity_per_ln
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn compute_sensitivity_visits_raw_series_shunt_netlist_and_composite_block_parts() {
    use roomfir_core::xover::schema::state::{
        NetlistPart, NetlistSpec, NetlistWrapper, ParallelComposite, SeriesElement, ShuntElement,
    };

    let woofer_true = DriverModel::default_woofer();
    let (root, store) = make_x10_project("sens_all_items", &woofer_true);
    let mut parts_block = BTreeMap::new();
    parts_block.insert(
        "C1".into(),
        ImpedanceExpr::Parallel(ParallelComposite {
            parallel: vec![
                ImpedanceExpr::Part(PartSpec {
                    c: Some(UnitField::text("6.8uF")),
                    ..PartSpec::default()
                }),
                ImpedanceExpr::Part(PartSpec {
                    c: Some(UnitField::text("0.47uF")),
                    ..PartSpec::default()
                }),
            ],
        }),
    );

    let s = store
        .create_state_from_ops(
            "S0001",
            vec![
                // 1. Raw series coil on woofer
                ChangeOp::AddBlock {
                    way: "woofer".into(),
                    after: "end".into(),
                    block: NetworkItem::Series(SeriesElement {
                        id: Some("RAW_L".into()),
                        series: ImpedanceExpr::Part(PartSpec {
                            l: Some(UnitField::text("1.5mH")),
                            ..PartSpec::default()
                        }),
                        intent: None,
                        bypassed: None,
                    }),
                },
                // 2. Raw shunt cap on woofer
                ChangeOp::AddBlock {
                    way: "woofer".into(),
                    after: "end".into(),
                    block: NetworkItem::Shunt(ShuntElement {
                        id: Some("RAW_C".into()),
                        shunt: ImpedanceExpr::Part(PartSpec {
                            c: Some(UnitField::text("12uF")),
                            ..PartSpec::default()
                        }),
                        intent: None,
                        bypassed: None,
                    }),
                },
                // 3. Composite block part (parallel cap pair) on tweeter
                ChangeOp::AddBlock {
                    way: "tweeter".into(),
                    after: "end".into(),
                    block: NetworkItem::Block(BlockSpec {
                        block: BlockKind::Highpass,
                        id: "T_HP_COMP".into(),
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
                        parts: parts_block,
                    }),
                },
                // 4. Netlist part on tweeter
                ChangeOp::AddBlock {
                    way: "tweeter".into(),
                    after: "end".into(),
                    block: NetworkItem::Netlist(NetlistWrapper {
                        netlist: NetlistSpec {
                            id: "T_NL".into(),
                            nodes: vec!["in".into(), "out".into(), "gnd".into()],
                            parts: vec![
                                NetlistPart {
                                    id: "R_SER".into(),
                                    between: ["in".into(), "out".into()],
                                    spec: PartSpec {
                                        r: Some(UnitField::text("3.3R")),
                                        ..PartSpec::default()
                                    },
                                },
                                NetlistPart {
                                    id: "R_SHUNT".into(),
                                    between: ["out".into(), "gnd".into()],
                                    spec: PartSpec {
                                        r: Some(UnitField::text("15R")),
                                        ..PartSpec::default()
                                    },
                                },
                            ],
                            intent: None,
                            bypassed: None,
                        },
                    }),
                },
            ],
            "Mixed raw series/shunt, composite block, and netlist".into(),
            None,
            None,
            Vec::new(),
            None,
            false,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;

    let sens = compute_sensitivity(&store, &s.id, "band_mean_db", Some("B3"), Some("P1"))
        .expect("compute_sensitivity across all network item kinds");

    let keys: Vec<(String, String, String)> = sens
        .ranked
        .iter()
        .map(|e| (e.way.clone(), e.block_id.clone(), e.part_name.clone()))
        .collect();
    assert!(
        keys.iter()
            .any(|(w, b, p)| w == "woofer" && b == "RAW_L" && p == "series"),
        "missing raw series part in sensitivity: {keys:?}"
    );
    assert!(
        keys.iter()
            .any(|(w, b, p)| w == "woofer" && b == "RAW_C" && p == "shunt"),
        "missing raw shunt part in sensitivity: {keys:?}"
    );
    assert!(
        keys.iter()
            .any(|(w, b, p)| w == "tweeter" && b == "T_HP_COMP" && p == "C1.parallel[0]"),
        "missing composite block leaf 0 in sensitivity: {keys:?}"
    );
    assert!(
        keys.iter()
            .any(|(w, b, p)| w == "tweeter" && b == "T_HP_COMP" && p == "C1.parallel[1]"),
        "missing composite block leaf 1 in sensitivity: {keys:?}"
    );
    assert!(
        keys.iter()
            .any(|(w, b, p)| w == "tweeter" && b == "T_NL" && p == "R_SER"),
        "missing netlist R_SER in sensitivity: {keys:?}"
    );
    assert!(
        keys.iter()
            .any(|(w, b, p)| w == "tweeter" && b == "T_NL" && p == "R_SHUNT"),
        "missing netlist R_SHUNT in sensitivity: {keys:?}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn review_crossover_textbook_lr2_lr4_constant_r_and_passivity() {
    let r = 8.0_f64;
    let r_load = Complex64::new(r, 0.0);
    let fc = 2_000.0_f64;
    let wc = 2.0 * PI * fc;
    let freqs: Vec<f64> = (0..200)
        .map(|i| 20.0 * (20_000.0 / 20.0_f64).powf(i as f64 / 199.0))
        .collect();

    let part_l_h = |henries: f64| {
        ImpedanceExpr::Part(PartSpec {
            l: Some(UnitField::text(format!("{:.9}mH", henries * 1e3))),
            ..PartSpec::default()
        })
    };
    let part_c_f = |farads: f64| {
        ImpedanceExpr::Part(PartSpec {
            c: Some(UnitField::text(format!("{:.9}uF", farads * 1e6))),
            ..PartSpec::default()
        })
    };
    let part_r_o = |ohms: f64| {
        ImpedanceExpr::Part(PartSpec {
            r: Some(UnitField::text(format!("{ohms:.9}R"))),
            ..PartSpec::default()
        })
    };

    // 1. LR2 (L = R / (pi*fc), C = 1 / (4*pi*fc*R))
    let l_lr2 = r / (PI * fc);
    let c_lr2 = 1.0 / (4.0 * PI * fc * r);
    let lr2_lp = expand_way(
        "woofer",
        &WaySpec {
            driver: "woofer".into(),
            polarity: Polarity::Normal,
            alignment_intent: None,
            network: vec![block(
                BlockKind::Lowpass,
                "LR2_LP",
                Some(2),
                &[("L1", part_l_h(l_lr2)), ("C1", part_c_f(c_lr2))],
            )],
        },
    )
    .unwrap();
    let lr2_hp = expand_way(
        "tweeter",
        &WaySpec {
            driver: "tweeter".into(),
            polarity: Polarity::Normal,
            alignment_intent: None,
            network: vec![block(
                BlockKind::Highpass,
                "LR2_HP",
                Some(2),
                &[("C1", part_c_f(c_lr2)), ("L1", part_l_h(l_lr2))],
            )],
        },
    )
    .unwrap();

    // 2. LR4 singly-terminated ladder (g1 = 4*sqrt(2)/3, g2 = 9*sqrt(2)/8, g3 = 2*sqrt(2)/3, g4 = sqrt(2)/4)
    let sq2 = std::f64::consts::SQRT_2;
    let (g1, g2, g3, g4) = (4.0 * sq2 / 3.0, 9.0 * sq2 / 8.0, 2.0 * sq2 / 3.0, sq2 / 4.0);
    let lr4_lp = expand_way(
        "woofer",
        &WaySpec {
            driver: "woofer".into(),
            polarity: Polarity::Normal,
            alignment_intent: None,
            network: vec![block(
                BlockKind::Lowpass,
                "LR4_LP",
                Some(4),
                &[
                    ("L1", part_l_h(g1 * r / wc)),
                    ("C1", part_c_f(g2 / (wc * r))),
                    ("L2", part_l_h(g3 * r / wc)),
                    ("C2", part_c_f(g4 / (wc * r))),
                ],
            )],
        },
    )
    .unwrap();
    let lr4_hp = expand_way(
        "tweeter",
        &WaySpec {
            driver: "tweeter".into(),
            polarity: Polarity::Normal,
            alignment_intent: None,
            network: vec![block(
                BlockKind::Highpass,
                "LR4_HP",
                Some(4),
                &[
                    ("C1", part_c_f(1.0 / (g1 * wc * r))),
                    ("L1", part_l_h(r / (g2 * wc))),
                    ("C2", part_c_f(1.0 / (g3 * wc * r))),
                    ("L2", part_l_h(r / (g4 * wc))),
                ],
            )],
        },
    )
    .unwrap();

    // 3. First-order constant-resistance pair (L = R / (2*pi*fc), C = 1 / (2*pi*fc*R))
    let l_1 = r / wc;
    let c_1 = 1.0 / (wc * r);
    let cr_lp = expand_way(
        "woofer",
        &WaySpec {
            driver: "woofer".into(),
            polarity: Polarity::Normal,
            alignment_intent: None,
            network: vec![block(
                BlockKind::Lowpass,
                "CR_LP",
                Some(1),
                &[("L1", part_l_h(l_1))],
            )],
        },
    )
    .unwrap();
    let cr_hp = expand_way(
        "tweeter",
        &WaySpec {
            driver: "tweeter".into(),
            polarity: Polarity::Normal,
            alignment_intent: None,
            network: vec![block(
                BlockKind::Highpass,
                "CR_HP",
                Some(1),
                &[("C1", part_c_f(c_1))],
            )],
        },
    )
    .unwrap();

    // Check exact crossover point fc for LR4 (-6.02 dB each, all-pass sum = 1.0).
    let (t4_lp_fc, _) = eval_expanded_way_at_freq(&lr4_lp, fc, r_load).unwrap();
    let (t4_hp_fc, _) = eval_expanded_way_at_freq(&lr4_hp, fc, r_load).unwrap();
    assert!(
        (t4_lp_fc.norm() - 0.5).abs() < 1e-6 && (t4_hp_fc.norm() - 0.5).abs() < 1e-6,
        "LR4 at fc: |T_lp|={} |T_hp|={} (expected 0.5)",
        t4_lp_fc.norm(),
        t4_hp_fc.norm()
    );

    for &f in &freqs {
        let (t2_lp, z2_lp) = eval_expanded_way_at_freq(&lr2_lp, f, r_load).unwrap();
        let (t2_hp, z2_hp) = eval_expanded_way_at_freq(&lr2_hp, f, r_load).unwrap();
        assert!(
            ((t2_lp - t2_hp).norm() - 1.0).abs() < 1e-6,
            "LR2 inverted sum at {f:.1} Hz: |T_lp - T_hp| = {}",
            (t2_lp - t2_hp).norm()
        );
        assert!(
            z2_lp.re >= -1e-12 && z2_hp.re >= -1e-12,
            "LR2 passivity at {f} Hz"
        );

        let (t4_lp, z4_lp) = eval_expanded_way_at_freq(&lr4_lp, f, r_load).unwrap();
        let (t4_hp, z4_hp) = eval_expanded_way_at_freq(&lr4_hp, f, r_load).unwrap();
        assert!(
            ((t4_lp + t4_hp).norm() - 1.0).abs() < 1e-6,
            "LR4 all-pass sum at {f:.1} Hz: |T_lp + T_hp| = {}",
            (t4_lp + t4_hp).norm()
        );
        assert!(
            z4_lp.re >= -1e-12 && z4_hp.re >= -1e-12,
            "LR4 passivity at {f} Hz"
        );

        let (_, z1_lp) = eval_expanded_way_at_freq(&cr_lp, f, r_load).unwrap();
        let (_, z1_hp) = eval_expanded_way_at_freq(&cr_hp, f, r_load).unwrap();
        let z_par = Complex64::new(1.0, 0.0)
            / (Complex64::new(1.0, 0.0) / z1_lp + Complex64::new(1.0, 0.0) / z1_hp);
        assert!(
            (z_par - r_load).norm() < 1e-8,
            "1st-order constant-resistance at {f:.1} Hz: Z_par = {z_par} (expected {r})"
        );
        assert!(
            z1_lp.re >= -1e-12 && z1_hp.re >= -1e-12,
            "CR1 passivity at {f} Hz"
        );
    }

    // 4. Passivity property over seeded random passive ladder networks spanning 3 decades.
    let mut rng_state = 0x9A55_1717_0001u64;
    let mut next_decade = |lo_exp: f64, hi_exp: f64| -> f64 {
        rng_state = rng_state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = rng_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let u = (((z ^ (z >> 31)) >> 11) as f64) / ((1u64 << 53) as f64);
        10.0_f64.powf(lo_exp + u * (hi_exp - lo_exp))
    };

    for trial in 0..16 {
        let way = WaySpec {
            driver: "woofer".into(),
            polarity: Polarity::Normal,
            alignment_intent: None,
            network: vec![
                block(
                    BlockKind::SeriesResistor,
                    "R_SER",
                    None,
                    &[("R", part_r_o(next_decade(-0.5, 2.5)))],
                ),
                block(
                    BlockKind::Lowpass,
                    "LP_RAND",
                    Some(3),
                    &[
                        ("L1", part_l_h(next_decade(-4.5, -1.5))),
                        ("C1", part_c_f(next_decade(-7.0, -4.0))),
                        ("L2", part_l_h(next_decade(-4.5, -1.5))),
                    ],
                ),
                block(
                    BlockKind::Lpad,
                    "PAD_RAND",
                    None,
                    &[
                        ("series", part_r_o(next_decade(-0.5, 2.0))),
                        ("shunt", part_r_o(next_decade(0.0, 2.5))),
                    ],
                ),
            ],
        };
        let exp = expand_way("woofer", &way).unwrap();
        let z_drv = Complex64::new(next_decade(0.5, 1.5), next_decade(-1.0, 1.0));
        for &f in freqs.iter().step_by(5) {
            let (_, zin) = eval_expanded_way_at_freq(&exp, f, z_drv).unwrap();
            assert!(
                zin.re >= -1e-9 && zin.re.is_finite() && zin.im.is_finite(),
                "random ladder trial {trial} violated passivity at {f:.1} Hz: Z_in={zin}"
            );
        }
    }
}

#[test]
#[ignore = "expensive: 6-tuple seeded impedance fit parameter sweep across woofer and tweeter ranges"]
fn review_impedance_fit_seeded_parameter_sweep() {
    // 6 (name, Re, Le_mH, fs_Hz, Qms, Qes) tuples spanning woofer & tweeter parameter space.
    let tuples: [(&str, f64, f64, f64, f64, f64, bool); 6] = [
        ("woofer_4ohm", 3.4, 0.45, 38.0, 4.2, 0.42, false),
        ("woofer_8ohm", 6.2, 0.72, 46.0, 5.1, 0.55, false),
        ("midwoofer_6ohm", 4.9, 0.35, 62.0, 3.8, 0.48, false),
        ("midrange_8ohm", 6.5, 0.18, 145.0, 3.2, 0.65, false),
        ("tweeter_soft_dome", 5.8, 0.06, 780.0, 2.4, 1.05, true),
        ("tweeter_low_fs", 6.4, 0.08, 620.0, 2.9, 0.90, true),
    ];

    let freqs: Vec<f64> = (0..480)
        .map(|i| 20.0 * (20_000.0 / 20.0_f64).powf(i as f64 / 479.0))
        .collect();

    for (idx, (tag, re_ohm, le_mh, fs_hz, qms, qes, is_tweeter)) in tuples.iter().enumerate() {
        let qts = (qms * qes) / (qms + qes);
        let drv = DriverModel {
            name: (*tag).to_string(),
            fs_hz: *fs_hz,
            qts,
            qms: *qms,
            qes: *qes,
            re_ohm: *re_ohm,
            le_mh: *le_mh,
            sensitivity_db: 88.0,
            lp_corner_hz: if *is_tweeter { None } else { Some(4_500.0) },
            breakup: None,
            hf_rise: None,
            is_tweeter: false,
        };

        let (root, store) = make_x10_project(&format!("sweep_{idx}_{tag}"), &drv);
        let data_dir = root.join("synth_fr");
        fs::create_dir_all(&data_dir).unwrap();

        let s3 = store
            .create_state_from_ops(
                "S0001",
                vec![ChangeOp::AddBlock {
                    way: "woofer".into(),
                    after: "end".into(),
                    block: block(
                        BlockKind::Lowpass,
                        "W_LP",
                        Some(2),
                        &[("L1", part_l("1.2mH")), ("C1", part_c("10uF"))],
                    ),
                }],
                "baseline".into(),
                None,
                None,
                Vec::new(),
                None,
                true,
                AuthorKind::Cli,
            )
            .unwrap()
            .value;

        let s4 = store
            .create_state_from_ops(
                &s3.id,
                vec![ChangeOp::SetValue {
                    target: "woofer.W_LP.L1".into(),
                    from: None,
                    to: UnitField::text("2.2mH"),
                }],
                "larger L1".into(),
                None,
                None,
                Vec::new(),
                None,
                false,
                AuthorKind::Cli,
            )
            .unwrap()
            .value;

        let naked: Vec<Complex64> = freqs.iter().map(|&f| drv.acoustic_response(f)).collect();
        let import_one = |fname: &str, resp: &[Complex64], seed: u64, map: ImportMappingItem| {
            let p = data_dir.join(fname);
            write_synth_fr_txt(&p, &freqs, resp, seed, 0.10);
            let m = import_measurements(&store, &p, &[map], AuthorKind::Cli)
                .unwrap()
                .value;
            compute_and_store_digest(&store, &m[0].id, false, AuthorKind::Cli).unwrap();
        };

        import_one(
            "naked.txt",
            &naked,
            1000 + idx as u64,
            ImportMappingItem {
                rew_index: 0,
                side: Side::Left,
                state: None,
                session: Some("SE0001".into()),
                kind: MeasurementKind::DriverNaked,
                active_ways: vec!["woofer".into()],
                inactive_handling: Default::default(),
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
            },
        );

        for (p_idx, (r_val, r_str)) in [(6.8_f64, "6.8R"), (22.0_f64, "22R")].iter().enumerate() {
            let probe_resp: Vec<Complex64> = freqs
                .iter()
                .zip(naked.iter())
                .map(|(&f, &d)| {
                    let z = drv.impedance(f);
                    d * (z / (z + Complex64::new(*r_val, 0.0)))
                })
                .collect();
            import_one(
                &format!("probe_{p_idx}.txt"),
                &probe_resp,
                2000 + (idx * 10 + p_idx) as u64,
                ImportMappingItem {
                    rew_index: 0,
                    side: Side::Left,
                    state: None,
                    session: Some("SE0001".into()),
                    kind: MeasurementKind::NakedProbe,
                    active_ways: vec!["woofer".into()],
                    inactive_handling: Default::default(),
                    polarity_override: BTreeMap::new(),
                    crossover: None,
                    position: "P1".into(),
                    angle: None,
                    drive: None,
                    timing: None,
                    gating: None,
                    mounting: Some(DriverMounting::InCabinet),
                    probe: Some(ProbeSpec {
                        r: UnitField::text(*r_str),
                        measured: Some(UnitField::text(*r_str)),
                    }),
                    fir: None,
                    conditions: None,
                    repeat_of: None,
                },
            );
        }

        for (s_idx, st) in [&s3, &s4].iter().enumerate() {
            let exp = expand_state(st).unwrap();
            let w_exp = &exp.ways["woofer"];
            let solo_resp: Vec<Complex64> = freqs
                .iter()
                .zip(naked.iter())
                .map(|(&f, &d)| {
                    let (t, _) = eval_expanded_way_at_freq(w_exp, f, drv.impedance(f)).unwrap();
                    d * t
                })
                .collect();
            import_one(
                &format!("solo_{s_idx}.txt"),
                &solo_resp,
                3000 + (idx * 10 + s_idx) as u64,
                ImportMappingItem {
                    rew_index: 0,
                    side: Side::Left,
                    state: Some(st.id.clone()),
                    session: Some("SE0001".into()),
                    kind: MeasurementKind::DriverSolo,
                    active_ways: vec!["woofer".into()],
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
                },
            );
        }

        let est =
            estimate_driver_impedance(&store, Side::Left, "woofer", Some("P1"), AuthorKind::Cli)
                .unwrap_or_else(|e| panic!("{tag}: estimate_driver_impedance failed: {e}"))
                .value;

        let fs_err_pct = ((est.model.fs_hz - drv.fs_hz).abs() / drv.fs_hz) * 100.0;
        assert!(
            fs_err_pct < 3.0,
            "{tag}: fs_fit={:.2} Hz vs true={:.2} Hz (err={fs_err_pct:.2}% >= 3%)",
            est.model.fs_hz,
            drv.fs_hz
        );
        let mut max_z_err_pct = 0.0_f64;
        for k in 0..40 {
            let f = 100.0 * (10_000.0 / 100.0_f64).powf(k as f64 / 39.0);
            let z_true = drv.impedance(f).norm();
            let z_est = est.model.eval(f).norm();
            let err_pct = ((z_est - z_true).abs() / z_true) * 100.0;
            if err_pct > max_z_err_pct {
                max_z_err_pct = err_pct;
            }
        }
        assert!(
            max_z_err_pct < 5.0,
            "{tag}: max |Z| error {max_z_err_pct:.2}% >= 5%"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
