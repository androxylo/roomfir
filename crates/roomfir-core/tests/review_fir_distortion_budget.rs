// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Tests for Step 7 (`FIR-8`, Issue #18): worst-seat, level-aware distortion boost budget,
//! LF excursion proxy, monotonicity, and headroom reporting.

mod common;

use common::{Scenario, synth_room_set};
use roomfir_core::analysis::LogFreqGrid;
use roomfir_core::analysis::harmonics::HarmonicConfig;
use roomfir_core::analysis::resonance::{BassAnalysis, LfCornerSource};
use roomfir_core::config::{AdaptiveTargetConfig, PenaltyConfig, RoomfirConfig};
use roomfir_core::design::design_stereo_filters;
use roomfir_core::design::distortion_budget::{
    DIST_CAP_CEIL_DB, apply_distortion_boost_cap, apply_excursion_boost_cap,
    distortion_boost_cap_curve, distortion_boost_cap_db, excursion_boost_cap_db,
    smooth_distortion_cap, worst_seat_distortion,
};
use roomfir_core::io::HarmonicDistortion;
use roomfir_core::report::criteria::evaluate_criteria;
use roomfir_core::target::{AdaptiveTarget, build_adaptive_target};

fn make_dist(
    grid: &LogFreqGrid,
    fund_db: f64,
    h2_dbc: f64,
    h3_dbc_fn: impl Fn(f64) -> f64,
    noise_db: f64,
) -> HarmonicDistortion {
    let freqs_hz = grid.freqs_hz.clone();
    let fundamental_spl_db = vec![fund_db; freqs_hz.len()];
    let h2: Vec<f64> = freqs_hz.iter().map(|_| fund_db + h2_dbc).collect();
    let h3: Vec<f64> = freqs_hz.iter().map(|&f| fund_db + h3_dbc_fn(f)).collect();
    let noise_floor_spl_db = vec![noise_db; freqs_hz.len()];
    HarmonicDistortion {
        freqs_hz,
        fundamental_spl_db,
        harmonics_spl_db: vec![h2, h3],
        noise_floor_spl_db,
    }
}

fn flat_target(grid: &LogFreqGrid, lf_rolloff_hz: f64, max_boost_db: f64) -> AdaptiveTarget {
    let bass = BassAnalysis {
        midband_ref_db: 75.0,
        lf_rolloff_hz,
        lf_f0_hz: None,
        lf_q: std::f64::consts::FRAC_1_SQRT_2,
        lf_corner_source: LfCornerSource::Config,
        primary_resonance: None,
        resonances: Vec::new(),
        sub_100_resonances: Vec::new(),
        sub_50_resonance: None,
        sub_100_pair: None,
    };
    let target_cfg = AdaptiveTargetConfig {
        bass_bump_db: 0.0,
        respect_lf_rolloff: false,
        ..AdaptiveTargetConfig::default()
    };
    build_adaptive_target(
        &grid.freqs_hz,
        &bass,
        None,
        None,
        &target_cfg,
        &PenaltyConfig::default(),
        max_boost_db,
    )
    .expect("flat target")
}

#[test]
fn distortion_cap_monotone() {
    // Exact scalar spot checks.
    let cap_60 = distortion_boost_cap_db(&[(2, -60.0), (3, -60.0)]);
    assert!(
        (cap_60 - 10.0).abs() < 1e-12,
        "expected 10.0 dB, got {cap_60}"
    );
    let cap_h3_at_lim = distortion_boost_cap_db(&[(2, -60.0), (3, -40.0)]);
    assert!(
        cap_h3_at_lim.abs() < 1e-12,
        "expected 0.0 dB, got {cap_h3_at_lim}"
    );

    // Scalar monotonicity: rising H3 (or H2) never increases allowed boost; adding an order never increases it.
    let mut prev_h3 = f64::INFINITY;
    let mut prev_h2 = f64::INFINITY;
    for lvl_int in -80..=-20 {
        let lvl = lvl_int as f64;
        let c_h3 = distortion_boost_cap_db(&[(2, -70.0), (3, lvl)]);
        assert!(
            c_h3 <= prev_h3 + 1e-12,
            "H3={lvl}: cap rose from {prev_h3} to {c_h3}"
        );
        prev_h3 = c_h3;

        let c_h2 = distortion_boost_cap_db(&[(2, lvl), (3, -70.0)]);
        assert!(
            c_h2 <= prev_h2 + 1e-12,
            "H2={lvl}: cap rose from {prev_h2} to {c_h2}"
        );
        prev_h2 = c_h2;

        let c_plus_h4 = distortion_boost_cap_db(&[(2, -70.0), (3, lvl), (4, -55.0)]);
        assert!(
            c_plus_h4 <= c_h3 + 1e-12,
            "adding H4 must not increase cap: {c_plus_h4} > {c_h3}"
        );
    }

    // Curve and applied-target monotonicity across H3 sweep.
    let grid = LogFreqGrid::standard_audio();
    let cfg = HarmonicConfig::default();
    let levels = [-70.0, -60.0, -50.0, -45.0, -42.0, -40.0, -35.0];
    let mut prev_raw: Option<Vec<f64>> = None;
    let mut prev_applied: Option<Vec<f64>> = None;

    for &h3_dbc in &levels {
        let dist = make_dist(&grid, 80.0, -70.0, |_| h3_dbc, 0.0);
        let ws = worst_seat_distortion(&[&dist], &grid, &cfg, None)
            .expect("ws")
            .expect("some ws");
        let raw = distortion_boost_cap_curve(&ws);
        let mut tgt = flat_target(&grid, 20.0, 6.0);
        apply_distortion_boost_cap(&grid.freqs_hz, &ws, &mut tgt);

        if let (Some(pr), Some(pa)) = (&prev_raw, &prev_applied) {
            for (i, &f) in grid.freqs_hz.iter().enumerate() {
                if (30.0..=5_000.0).contains(&f) {
                    assert!(
                        raw[i] <= pr[i] + 1e-9,
                        "H3={h3_dbc} at {f:.1} Hz: raw cap rose {} -> {}",
                        pr[i],
                        raw[i]
                    );
                    assert!(
                        tgt.max_boost_cap_db[i] <= pa[i] + 1e-9,
                        "H3={h3_dbc} at {f:.1} Hz: applied cap rose {} -> {}",
                        pa[i],
                        tgt.max_boost_cap_db[i]
                    );
                }
            }
        }
        if (h3_dbc - (-40.0)).abs() < 1e-12 {
            for (i, &f) in grid.freqs_hz.iter().enumerate() {
                if (30.0..=5_000.0).contains(&f) {
                    assert!(
                        tgt.max_boost_cap_db[i] <= 0.05,
                        "H3=-40 at {f:.1} Hz: expected cap <= 0.05, got {}",
                        tgt.max_boost_cap_db[i]
                    );
                }
            }
        }
        prev_raw = Some(raw);
        prev_applied = Some(tgt.max_boost_cap_db);
    }
}

#[test]
fn distortion_worst_seat_and_level_scaling() {
    let grid = LogFreqGrid::standard_audio();
    let cfg = HarmonicConfig::default();
    let i_1k = grid.nearest_index(1_000.0);

    // 1. Worst seat independent of order.
    let quiet = make_dist(&grid, 80.0, -70.0, |_| -70.0, 0.0);
    let loud = make_dist(&grid, 80.0, -70.0, |_| -50.0, 0.0);
    let ws_ab = worst_seat_distortion(&[&quiet, &loud], &grid, &cfg, None)
        .expect("ab")
        .expect("some ab");
    let ws_ba = worst_seat_distortion(&[&loud, &quiet], &grid, &cfg, None)
        .expect("ba")
        .expect("some ba");
    assert_eq!(ws_ab.seats, 2);
    assert_eq!(ws_ba.seats, 2);
    assert!((ws_ab.orders_dbc[1][i_1k] - (-50.0)).abs() < 0.05);
    assert!((ws_ba.orders_dbc[1][i_1k] - (-50.0)).abs() < 0.05);

    // 2. Calibrated SPL scaling: 75 -> 85 dB SPL (+10 dB) shifts H2 +10, H3 +20.
    let cal = make_dist(&grid, 75.0, -60.0, |_| -50.0, 0.0);
    let ws_scaled = worst_seat_distortion(&[&cal], &grid, &cfg, Some(85.0))
        .expect("scaled")
        .expect("some scaled");
    assert!(ws_scaled.level_scaling_applied);
    assert!((ws_scaled.orders_dbc[0][i_1k] - (-50.0)).abs() < 0.05);
    assert!((ws_scaled.orders_dbc[1][i_1k] - (-30.0)).abs() < 0.05);

    // 3. dBFS-like uncalibrated capture: no sweep reference SPL, no scaling.
    let dbfs = make_dist(&grid, -30.0, -60.0, |_| -50.0, -100.0);
    let ws_dbfs = worst_seat_distortion(&[&dbfs], &grid, &cfg, Some(85.0))
        .expect("dbfs")
        .expect("some dbfs");
    assert!(ws_dbfs.sweep_ref_spl_db.is_none());
    assert!(!ws_dbfs.level_scaling_applied);
    assert!((ws_dbfs.orders_dbc[1][i_1k] - (-50.0)).abs() < 0.05);

    // 4. Missing noise floor: untrusted everywhere, no fabricated distortion, target bit-identical.
    let mut no_nf = make_dist(&grid, 80.0, -40.0, |_| -35.0, 0.0);
    no_nf.noise_floor_spl_db.clear();
    let ws_no_nf = worst_seat_distortion(&[&no_nf], &grid, &cfg, None)
        .expect("no nf")
        .expect("some no nf");
    let raw_no_nf = distortion_boost_cap_curve(&ws_no_nf);
    assert!(
        raw_no_nf
            .iter()
            .all(|&v| (v - DIST_CAP_CEIL_DB).abs() < 1e-12),
        "expected unconstrained ceiling everywhere without noise floor"
    );
    let mut tgt = flat_target(&grid, 20.0, 6.0);
    let before = tgt.max_boost_cap_db.clone();
    let capped = apply_distortion_boost_cap(&grid.freqs_hz, &ws_no_nf, &mut tgt);
    assert_eq!(capped, 0);
    assert_eq!(tgt.max_boost_cap_db, before);

    // 5. Narrow distortion spike property: smoothed cap <= raw cap + 0.05 dB.
    let spike = make_dist(
        &grid,
        80.0,
        -75.0,
        |f| {
            let oct = (f / 1_000.0).log2().abs();
            if oct < 0.02 { -44.0 } else { -75.0 }
        },
        0.0,
    );
    let ws_spike = worst_seat_distortion(&[&spike], &grid, &cfg, None)
        .expect("spike")
        .expect("some spike");
    let raw_spike = distortion_boost_cap_curve(&ws_spike);
    let sm_spike = smooth_distortion_cap(&grid.freqs_hz, &raw_spike);
    assert!(
        sm_spike[i_1k] <= raw_spike[i_1k] + 0.05,
        "spike smoothed {} > raw {} + 0.05",
        sm_spike[i_1k],
        raw_spike[i_1k]
    );
}

#[test]
fn excursion_proxy_sealed_and_vented() {
    use roomfir_core::design::distortion_budget::{
        LfAlignment, excursion_boost_cap_db_for_alignment, f6_from_f3,
    };

    let q_bw = std::f64::consts::FRAC_1_SQRT_2;
    let sealed_40 = LfAlignment::Sealed {
        f0_hz: 40.0,
        q: q_bw,
    };
    let assert_close = |got: f64, want: f64, label: &str| {
        assert!(
            (got - want).abs() <= 0.05,
            "{label}: got {got:.4}, expected {want:.4}"
        );
    };

    // Roomfir-9 numeric table (sealed Q=0.707, f0=40 Hz).
    assert_close(
        excursion_boost_cap_db_for_alignment(20.0, &sealed_40),
        0.0,
        "sealed Q=.707 @20",
    );
    assert_close(
        excursion_boost_cap_db_for_alignment(28.0, &sealed_40),
        0.0,
        "sealed Q=.707 @28",
    );
    assert_close(
        excursion_boost_cap_db_for_alignment(40.0, &sealed_40),
        0.0,
        "sealed Q=.707 @40",
    );
    assert_close(
        excursion_boost_cap_db_for_alignment(52.0, &sealed_40),
        2.85,
        "sealed Q=.707 @52",
    );
    assert_close(
        excursion_boost_cap_db_for_alignment(80.0, &sealed_40),
        9.29,
        "sealed Q=.707 @80",
    );

    // Q-awareness (Q=1.0 and Q=0.5).
    let sealed_q1 = LfAlignment::Sealed {
        f0_hz: 40.0,
        q: 1.0,
    };
    let sealed_q05 = LfAlignment::Sealed {
        f0_hz: 40.0,
        q: 0.5,
    };
    assert_close(
        excursion_boost_cap_db_for_alignment(52.0, &sealed_q1),
        3.36,
        "sealed Q=1.0 @52",
    );
    assert_close(
        excursion_boost_cap_db_for_alignment(80.0, &sealed_q1),
        11.14,
        "sealed Q=1.0 @80",
    );
    assert_close(
        excursion_boost_cap_db_for_alignment(52.0, &sealed_q05),
        2.57,
        "sealed Q=0.5 @52",
    );
    assert_close(
        excursion_boost_cap_db_for_alignment(80.0, &sealed_q05),
        7.96,
        "sealed Q=0.5 @80",
    );

    // Compatibility wrapper delegates with f0 (not F6).
    assert_eq!(excursion_boost_cap_db(20.0, 40.0, None), 0.0);
    assert_eq!(excursion_boost_cap_db(40.0, 40.0, None), 0.0);
    assert_close(
        excursion_boost_cap_db(40.0 * std::f64::consts::SQRT_2, 40.0, None),
        10.0 * (2.5_f64).log10(),
        "sealed Q=.707 @40*sqrt(2)",
    );

    // Vented port at 35 Hz, f3=35 Hz -> zero boost for f <= 1.5 * 35 = 52.5 Hz.
    let vented = LfAlignment::Vented {
        fb_hz: 35.0,
        f3_hz: 35.0,
    };
    assert_eq!(excursion_boost_cap_db(30.0, 35.0, Some(35.0)), 0.0);
    assert_eq!(excursion_boost_cap_db(52.5, 35.0, Some(35.0)), 0.0);
    assert_close(
        excursion_boost_cap_db_for_alignment(70.0, &vented),
        1.98,
        "vented @70",
    );
    assert_close(
        excursion_boost_cap_db_for_alignment(105.0, &vented),
        9.04,
        "vented @105",
    );
    assert!(excursion_boost_cap_db_for_alignment(30.0, &vented) < 0.05);

    // Alignment-dependent F3 -> F6 conversions.
    assert_close(
        f6_from_f3(40.0, &sealed_40),
        30.39,
        "f6_from_f3 sealed Q=.707",
    );
    assert_close(
        f6_from_f3(40.0, &sealed_q05),
        25.74,
        "f6_from_f3 sealed Q=0.5",
    );
    assert_close(f6_from_f3(40.0, &vented), 34.90, "f6_from_f3 vented");

    // Invariant: for Q=0.707, cap(f) <= max(0, 40*log10(f/f0)), and monotonic above f0.
    let grid = LogFreqGrid::standard_audio();
    let mut prev_cap = 0.0_f64;
    for &f in &grid.freqs_hz {
        let cap = excursion_boost_cap_db_for_alignment(f, &sealed_40);
        let old_asym = if f > 40.0 {
            (40.0 * (f / 40.0).log10()).max(0.0)
        } else {
            0.0
        };
        assert!(
            cap <= old_asym + 1e-9,
            "at {f:.1} Hz: new cap {cap} > old asymptote {old_asym}"
        );
        if f >= 40.0 {
            assert!(cap + 1e-9 >= prev_cap, "non-monotonic at {f:.1} Hz");
            prev_cap = cap;
        }
    }

    // apply_excursion_boost_cap converts F6 -> f0 cleanly when lf_f0_hz is None.
    let f6_40 = 40.0 / 3.0_f64.powf(0.25);
    let mut tgt = flat_target(&grid, f6_40, 6.0);
    let capped = apply_excursion_boost_cap(&grid.freqs_hz, &mut tgt, None);
    assert!(capped > 0);
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        let b_exc = excursion_boost_cap_db(f, 40.0, None);
        if f <= 40.0 {
            assert_eq!(tgt.max_boost_cap_db[i], 0.0, "expected 0 cap at {f:.1} Hz");
        }
        assert!(
            tgt.max_boost_cap_db[i] <= b_exc + 1e-9,
            "at {f:.1} Hz: cap {} > b_exc {}",
            tgt.max_boost_cap_db[i],
            b_exc
        );
    }
}

#[test]
fn distortion_budget_end_to_end_design() {
    let grid = LogFreqGrid::standard_audio();
    let dist = make_dist(
        &grid,
        80.0,
        -70.0,
        |f| {
            if (80.0..=400.0).contains(&f) {
                -44.0
            } else {
                -80.0
            }
        },
        10.0,
    );

    let mut set = synth_room_set(3, Scenario::Dips);
    // Attach distortion ONLY to the second seat of each channel to verify worst-seat pickup.
    set.left[1].distortion = Some(dist.clone());
    set.right[1].distortion = Some(dist);

    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 1 << 16;
    cfg.design.distortion_boost_budget = true;

    let design = design_stereo_filters(&set, &cfg).expect("design");
    let crit = evaluate_criteria(&design, &cfg).expect("criteria");

    let ld = design
        .inspection
        .left
        .distortion
        .as_ref()
        .expect("left dist");
    assert_eq!(ld.seats, 1);
    assert!(
        design.inspection.left.distortion_capped_bins > 0,
        "expected left distortion_capped_bins > 0"
    );
    for (i, &f) in design.inspection.grid.freqs_hz.iter().enumerate() {
        if (120.0..=300.0).contains(&f) {
            assert!(
                design.inspection.left_target.max_boost_cap_db[i] <= 2.05,
                "at {f:.1} Hz: target cap {} > 2.05",
                design.inspection.left_target.max_boost_cap_db[i]
            );
            assert!(
                design.left_correction.correction_db[i] <= 2.1,
                "at {f:.1} Hz: correction {} > 2.1",
                design.left_correction.correction_db[i]
            );
        }
    }

    let hr = crit.headroom.as_ref().expect("headroom report");
    assert!(
        (hr.left_cost_db - design.left_correction.max_boost_db.max(0.0)).abs() < 1e-12,
        "headroom left_cost_db mismatch"
    );
    assert_eq!(hr.distortion_seats_left, 1);
    assert_eq!(hr.distortion_seats_right, 1);
    assert!(hr.worst_predicted_margin_db.is_some());

    // Disabling distortion_boost_budget zeros both capped-bin counters.
    let mut cfg_off = cfg;
    cfg_off.design.distortion_boost_budget = false;
    let design_off = design_stereo_filters(&set, &cfg_off).expect("design off");
    assert_eq!(design_off.inspection.left.distortion_capped_bins, 0);
    assert_eq!(design_off.inspection.left.excursion_capped_bins, 0);
    assert_eq!(design_off.inspection.right.distortion_capped_bins, 0);
    assert_eq!(design_off.inspection.right.excursion_capped_bins, 0);
}

#[test]
fn hp2_fit_feeds_f0_to_excursion_cap_zero_at_f0() {
    use roomfir_core::analysis::resonance::{
        ResonanceConfig, estimate_lf_corner_with_f0_and_source,
    };
    use std::f64::consts::PI;

    let grid = LogFreqGrid::standard_audio();
    let midband_ref_db = 80.0_f64;
    let true_f0_hz = 40.0_f64;
    let expected_f6_hz = true_f0_hz / 3.0_f64.powf(0.25); // ~30.39 Hz
    let mag_db: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| {
            let hp2_db = -10.0 * (1.0 + (true_f0_hz / f).powi(4)).log10();
            let u = ((f.log2() - 180.0_f64.log2()) / (260.0_f64.log2() - 180.0_f64.log2()))
                .clamp(0.0, 1.0);
            midband_ref_db + 3.5 * 0.5 * (1.0 + (PI * u).cos()) + hp2_db
        })
        .collect();

    let (lf_f6, lf_f0, _src) = estimate_lf_corner_with_f0_and_source(
        &grid.freqs_hz,
        &mag_db,
        midband_ref_db,
        &ResonanceConfig::default(),
    )
    .expect("hp2 fit");
    assert!(
        (lf_f6 - expected_f6_hz).abs() <= 1.5,
        "expected f6 ~{expected_f6_hz:.2}, got {lf_f6:.2}"
    );
    let f0 = lf_f0.expect("hp2 fit must return f0");
    assert!(
        (f0 - true_f0_hz).abs() <= 1.5,
        "expected f0 ~{true_f0_hz:.2}, got {f0:.2}"
    );

    let mut tgt = flat_target(&grid, lf_f6, 12.0);
    tgt.lf_f0_hz = Some(f0);
    let _ = apply_excursion_boost_cap(&grid.freqs_hz, &mut tgt, None);
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        if f <= f0 {
            assert_eq!(
                tgt.max_boost_cap_db[i], 0.0,
                "expected 0 dB excursion cap at {f:.2} Hz <= f0 {f0:.2} Hz"
            );
        }
    }
}
