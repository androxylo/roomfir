// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Tests for Step 4 (`FIR-1, FIR-2, FIR-5, FIR-6`, Issue #18): frequency-dependent soft boost/cut
//! envelopes `B(f)` / `C(f)`, smooth C1 cap combination without boolean cliffs, and exact `O(n)`
//! two-pass Lipschitz slope limiting `S(f)`.

mod common;

use roomfir_core::analysis::LogFreqGrid;
use roomfir_core::analysis::resonance::{BassAnalysis, LfCornerSource};
use roomfir_core::config::{AdaptiveTargetConfig, PenaltyConfig, RoomfirConfig};
use roomfir_core::design::design_stereo_filters;
use roomfir_core::design::kirkeby::{
    KirkebyConfig, SOFT_LIMIT_POWER, broadband_cut_offset_db, design_kirkeby_magnitude,
    lipschitz_limit_signed, max_boost_envelope_db, max_cut_envelope_db, slope_limit_db_per_oct,
    soft_limit, soft_min_nonneg,
};
use roomfir_core::design::null_guard::{NullGuardConfig, build_null_guard};
use roomfir_core::target::build_adaptive_target;

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn uniform(&mut self, lo: f64, hi: f64) -> f64 {
        let u = ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
        lo + (hi - lo) * u
    }
}

fn flat_target(
    grid: &LogFreqGrid,
    base_db: f64,
    lf_corner_hz: f64,
    respect_lf: bool,
) -> roomfir_core::target::AdaptiveTarget {
    let bass = BassAnalysis {
        midband_ref_db: base_db,
        lf_rolloff_hz: lf_corner_hz,
        lf_f0_hz: None,
        lf_q: std::f64::consts::FRAC_1_SQRT_2,
        lf_corner_source: LfCornerSource::Config,
        primary_resonance: None,
        resonances: Vec::new(),
        sub_100_resonances: Vec::new(),
        sub_50_resonance: None,
        sub_100_pair: None,
    };
    build_adaptive_target(
        &grid.freqs_hz,
        &bass,
        None,
        None,
        &AdaptiveTargetConfig {
            bass_bump_db: 0.0,
            respect_lf_rolloff: respect_lf,
            ..AdaptiveTargetConfig::default()
        },
        &PenaltyConfig::default(),
        6.0,
    )
    .expect("target")
}

fn assert_lipschitz_bounded(freqs_hz: &[f64], curve: &[f64], label: &str) {
    let log2_f: Vec<f64> = freqs_hz.iter().map(|&f| f.max(1e-6).log2()).collect();
    let slope: Vec<f64> = freqs_hz
        .iter()
        .map(|&f| slope_limit_db_per_oct(f))
        .collect();
    for k in 0..(freqs_hz.len() - 1) {
        let dlf = log2_f[k + 1] - log2_f[k];
        if dlf <= 1e-12 {
            continue;
        }
        let s = (curve[k + 1] - curve[k]).abs() / dlf;
        let lim = slope[k].min(slope[k + 1]);
        assert!(
            s <= lim + 1e-9,
            "{label}: slope {s:.6} dB/oct exceeded limit {lim:.6} at {:.1}->{:.1} Hz",
            freqs_hz[k],
            freqs_hz[k + 1]
        );
    }
}

fn max_second_diff(vals: &[f64]) -> f64 {
    vals.windows(3)
        .map(|w| (w[2] - 2.0 * w[1] + w[0]).abs())
        .fold(0.0_f64, f64::max)
}

#[test]
fn slope_limit_bound() {
    let grid = LogFreqGrid::standard_audio();
    let n = grid.len();
    let log2_f: Vec<f64> = grid.freqs_hz.iter().map(|&f| f.max(1e-6).log2()).collect();
    let slope: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| slope_limit_db_per_oct(f))
        .collect();
    let mut rng = XorShift64(0x1357_9BDF_2468_ACE0u64);

    // 1. Random signed curves and alternating +/-15 dB spikes through lipschitz_limit_signed.
    let random_raw: Vec<f64> = (0..n)
        .map(|i| {
            if i % 47 == 0 {
                0.0
            } else {
                rng.uniform(-20.0, 20.0)
            }
        })
        .collect();
    let alt_raw: Vec<f64> = (0..n)
        .map(|i| if i % 2 == 0 { 15.0 } else { -15.0 })
        .collect();

    for (label, raw) in [("random", &random_raw), ("alternating", &alt_raw)] {
        let boost_in: Vec<f64> = raw.iter().map(|&v| v.max(0.0)).collect();
        let cut_in: Vec<f64> = raw.iter().map(|&v| (-v).max(0.0)).collect();
        let (b, c) = lipschitz_limit_signed(&boost_in, &cut_in, &log2_f, &slope);
        let resid: Vec<f64> = b.iter().zip(c.iter()).map(|(&bi, &ci)| bi - ci).collect();

        assert_lipschitz_bounded(&grid.freqs_hz, &resid, label);
        for i in 0..n {
            assert!(
                resid[i].abs() <= raw[i].abs() + 1e-12,
                "{label}: magnitude increased at bin {i}: {} vs {}",
                resid[i],
                raw[i]
            );
            if raw[i] > 0.0 {
                assert!(
                    resid[i] >= -1e-12,
                    "{label}: positive flipped negative at bin {i}"
                );
            } else if raw[i] < 0.0 {
                assert!(
                    resid[i] <= 1e-12,
                    "{label}: negative flipped positive at bin {i}"
                );
            } else {
                assert_eq!(resid[i], 0.0, "{label}: exact zero lifted at bin {i}");
            }
        }
    }

    // 2. Full design_kirkeby_magnitude on noisy random spectrum.
    let noisy_meas: Vec<f64> = (0..n).map(|_| rng.uniform(55.0, 95.0)).collect();
    let target = flat_target(&grid, 75.0, 20.0, false);
    let ng = build_null_guard(
        &grid.freqs_hz,
        &noisy_meas,
        Some(&vec![0.0; n]),
        None,
        &NullGuardConfig::default(),
    )
    .unwrap();
    let k_cfg = KirkebyConfig::default();
    let corr = design_kirkeby_magnitude(&grid.freqs_hz, &noisy_meas, &target, &ng, 48_000, &k_cfg)
        .unwrap();
    let pass_lo = grid.freqs_hz.partition_point(|&f| f < 22.5);
    let pass_hi = grid.freqs_hz.partition_point(|&f| f <= 17_800.0);
    assert_lipschitz_bounded(
        &grid.freqs_hz[pass_lo..pass_hi],
        &corr.correction_db[pass_lo..pass_hi],
        "noisy_kirkeby",
    );
    let bb_noisy = broadband_cut_offset_db(
        &grid.freqs_hz,
        &target.target_db,
        &noisy_meas,
        k_cfg.max_cut_db,
    );
    for (i, (&f, &g)) in grid
        .freqs_hz
        .iter()
        .zip(corr.correction_db.iter())
        .enumerate()
    {
        let cut_lim = (bb_noisy + max_cut_envelope_db(f, k_cfg.max_cut_db)).min(k_cfg.max_cut_db);
        assert!(
            g <= max_boost_envelope_db(f, k_cfg.max_boost_db) + 1e-9 && g >= -cut_lim - 1e-9,
            "noisy_kirkeby bin {i} ({f:.1} Hz): g={g:.3} outside [-{cut_lim:.3}, B]"
        );
    }

    // 3. Full end-to-end design_stereo_filters on synthetic Modes and Dips rooms.
    for scenario in [common::Scenario::Modes, common::Scenario::Dips] {
        let set = common::synth_room_set(5, scenario);
        let mut cfg = RoomfirConfig::default();
        cfg.design.taps = 32_768;
        cfg.target.speaker_lf_corner_hz = Some(42.0);
        let design = design_stereo_filters(&set, &cfg).expect("design");
        let f_grid = &design.inspection.grid.freqs_hz;
        let p_lo = f_grid.partition_point(|&f| f < 22.5);
        let p_hi = f_grid.partition_point(|&f| f <= 17_800.0);
        for (side, c, tgt, meas_env) in [
            (
                "L",
                &design.left_correction,
                &design.inspection.left_target,
                &design.inspection.left.envelope_mag_db,
            ),
            (
                "R",
                &design.right_correction,
                &design.inspection.right_target,
                &design.inspection.right.envelope_mag_db,
            ),
        ] {
            let freeform = c.freeform_correction_db();
            assert_lipschitz_bounded(
                &f_grid[p_lo..p_hi],
                &freeform[p_lo..p_hi],
                &format!("{scenario:?}_{side}"),
            );
            let gt_24 = f_grid[p_lo..p_hi]
                .windows(2)
                .zip(freeform[p_lo..p_hi].windows(2))
                .filter(|(fw, gw)| {
                    let dlf = (fw[1] / fw[0]).log2();
                    (gw[1] - gw[0]).abs() / dlf > 24.0 + 1e-9
                })
                .count();
            assert_eq!(
                gt_24, 0,
                "{scenario:?}_{side}: expected 0 free-form bins > 24 dB/oct, got {gt_24}"
            );
            let bb =
                broadband_cut_offset_db(f_grid, &tgt.target_db, meas_env, cfg.design.max_cut_db);
            for (&f, &g) in f_grid.iter().zip(freeform.iter()) {
                let cut_lim =
                    (bb + max_cut_envelope_db(f, cfg.design.max_cut_db)).min(cfg.design.max_cut_db);
                assert!(
                    g <= max_boost_envelope_db(f, cfg.design.max_boost_db) + 1e-9
                        && g >= -cut_lim - 1e-9,
                    "{scenario:?}_{side} ({f:.1} Hz): free-form g={g:.3} outside [-{cut_lim:.3}, B]"
                );
            }
        }
    }
}

#[test]
fn soft_limit_c1_continuity() {
    // 1. Unit checks on soft_limit and soft_min_nonneg.
    for &g in &[0.0, 0.1, 1.0, 6.0, 100.0, 1e6, -0.5, -12.0, -1e6] {
        let y = soft_limit(g, 6.0, SOFT_LIMIT_POWER);
        assert!(y.is_finite(), "soft_limit non-finite for g={g}");
        if g == 0.0 {
            assert_eq!(y, 0.0);
        } else {
            assert!(y.abs() <= 6.0, "soft_limit must stay <= lim: {y}");
            if g.abs() <= 100.0 {
                assert!(
                    y.abs() < 6.0,
                    "soft_limit must stay strictly < lim for |g|<=100: {y}"
                );
            }
            assert!(
                y.abs() <= g.abs() + 1e-12,
                "soft_limit exceeded |g|: {y} vs {g}"
            );
            assert!(
                (y + soft_limit(-g, 6.0, SOFT_LIMIT_POWER)).abs() < 1e-12,
                "soft_limit must be odd"
            );
        }
    }
    assert!((soft_limit(1e-6, 6.0, SOFT_LIMIT_POWER) - 1e-6).abs() < 1e-15);
    assert_eq!(soft_limit(5.0, 0.0, SOFT_LIMIT_POWER), 0.0);
    assert_eq!(soft_limit(5.0, -1.0, SOFT_LIMIT_POWER), 0.0);

    for &(a, b) in &[(0.0, 5.0), (5.0, 0.0), (1.5, 4.0), (6.0, 6.0), (1e-6, 1e6)] {
        let m = soft_min_nonneg(a, b, 8.0);
        assert!(m.is_finite() && m >= 0.0 && m <= a.min(b) + 1e-12);
        assert!(
            (m - soft_min_nonneg(b, a, 8.0)).abs() < 1e-12,
            "soft_min_nonneg must be symmetric"
        );
    }

    // 2. Multi-feature response crossing B(f), C(f), flagged NMP null, position null, LF corner, edges.
    let grid = LogFreqGrid::standard_audio();
    let n = grid.len();
    let mut meas = vec![75.0_f64; n];
    let mut egd = vec![0.0_f64; n];
    let mut pos_mask = vec![false; n];
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        // -14 dB dip at 250 Hz (crosses B(f))
        meas[i] -= 14.0 * (-0.5 * ((f / 250.0).log2() / 0.16).powi(2)).exp();
        // +22 dB peak at 90 Hz (crosses C(f))
        meas[i] += 22.0 * (-0.5 * ((f / 90.0).log2() / 0.12).powi(2)).exp();
        // Flagged NMP null at 800 Hz (egd = 0.40, just above threshold)
        let o800 = (f / 800.0).log2();
        if o800.abs() < 0.10 {
            meas[i] -= 12.0 * (-0.5 * (o800 / 0.05).powi(2)).exp();
            egd[i] = 0.40;
        }
        // Flagged position-dependent null at 1800 Hz
        let o1800 = (f / 1_800.0).log2();
        if o1800.abs() < 0.10 {
            meas[i] -= 12.0 * (-0.5 * (o1800 / 0.05).powi(2)).exp();
            pos_mask[i] = true;
        }
    }
    let ng = build_null_guard(
        &grid.freqs_hz,
        &meas,
        Some(&egd),
        Some(&pos_mask),
        &NullGuardConfig::default(),
    )
    .unwrap();
    let target = flat_target(&grid, 75.0, 42.0, true);
    let corr = design_kirkeby_magnitude(
        &grid.freqs_hz,
        &meas,
        &target,
        &ng,
        48_000,
        &KirkebyConfig::default(),
    )
    .unwrap();

    let i_800 = grid.nearest_index(800.0);
    let i_1800 = grid.nearest_index(1_800.0);
    assert!(ng.is_non_min_phase_null[i_800]);
    assert!(ng.is_position_null[i_1800]);
    assert_eq!(corr.correction_db[i_800], 0.0);
    assert_eq!(corr.correction_db[i_1800], 0.0);
    assert_eq!(corr.correction_db[0], 0.0);
    assert_eq!(corr.correction_db[n - 1], 0.0);
    for (&f, &g) in grid.freqs_hz.iter().zip(corr.correction_db.iter()) {
        if f <= 42.0 {
            assert!(g <= 1e-12, "sub-corner boost at {f:.1} Hz: {g}");
        }
    }

    let d2_full = max_second_diff(&corr.correction_db);
    assert!(
        d2_full < 0.35,
        "expected bounded C1 second diff < 0.35 dB across multi-feature curve, got {d2_full:.4} dB"
    );
    let lo_800 = grid.nearest_index(700.0);
    let hi_800 = grid.nearest_index(920.0);
    let d2_null = max_second_diff(&corr.correction_db[lo_800..=hi_800]);
    assert!(
        d2_null < 0.25,
        "expected no boolean cliff near 800 Hz NMP null (d2 < 0.25 dB), got {d2_null:.4} dB"
    );
    assert_lipschitz_bounded(
        &grid.freqs_hz[lo_800..=hi_800],
        &corr.correction_db[lo_800..=hi_800],
        "800_hz_null",
    );

    // 3. Synthetic Modes and Dips rooms stay bounded by the exact per-bin analytic Lipschitz cone
    //    curvature bound across the active passband (22.5 Hz..=17.8 kHz), <= 0.50 dB full-band,
    //    and <= 0.25 dB above 2 kHz (where S(f) <= 12 dB/oct).
    for scenario in [common::Scenario::Modes, common::Scenario::Dips] {
        let set = common::synth_room_set(5, scenario);
        let mut cfg = RoomfirConfig::default();
        cfg.design.taps = 32_768;
        cfg.target.speaker_lf_corner_hz = Some(42.0);
        let design = design_stereo_filters(&set, &cfg).expect("design");
        let freqs = &design.inspection.grid.freqs_hz;
        let p_lo = freqs.partition_point(|&f| f < 22.5);
        let p_hi = freqs.partition_point(|&f| f <= 17_800.0);
        let hf_lo = freqs.partition_point(|&f| f < 2_000.0);
        for (side, c) in [
            ("L", &design.left_correction),
            ("R", &design.right_correction),
        ] {
            let g_free = c.freeform_correction_db();
            let d2_all = max_second_diff(&g_free);
            assert!(
                d2_all <= 0.50 + 1e-3,
                "{scenario:?}_{side}: expected full-band free-form max 2nd diff <= 0.501 dB, got {d2_all:.4} dB"
            );
            for k in (p_lo + 1)..(p_hi - 1) {
                let dlf_lo = (freqs[k] / freqs[k - 1]).log2();
                let dlf_hi = (freqs[k + 1] / freqs[k]).log2();
                let s_lo =
                    slope_limit_db_per_oct(freqs[k - 1]).min(slope_limit_db_per_oct(freqs[k]));
                let s_hi =
                    slope_limit_db_per_oct(freqs[k]).min(slope_limit_db_per_oct(freqs[k + 1]));
                let d2 = (g_free[k + 1] - 2.0 * g_free[k] + g_free[k - 1]).abs();
                let bound = s_lo * dlf_lo + s_hi * dlf_hi + 1e-6;
                assert!(
                    d2 <= bound,
                    "{scenario:?}_{side} ({:.1} Hz): free-form 2nd diff {d2:.6} > analytic bound {bound:.6}",
                    freqs[k]
                );
            }
            let d2_hf = max_second_diff(&c.correction_db[hf_lo..p_hi]);
            assert!(
                d2_hf <= 0.25 + 1e-3,
                "{scenario:?}_{side}: expected 2-17.8 kHz max 2nd diff <= 0.251 dB, got {d2_hf:.4} dB"
            );
        }
    }
}

#[test]
fn frequency_dependent_limits_and_smooth_sbir() {
    // Exact knot values for C(f), B(f), and S(f).
    assert!((max_cut_envelope_db(20.0, 20.0) - 15.0).abs() < 1e-12);
    assert!((max_cut_envelope_db(150.0, 20.0) - 15.0).abs() < 1e-12);
    assert!((max_cut_envelope_db(400.0, 20.0) - 8.0).abs() < 1e-12);
    assert!((max_cut_envelope_db(2_000.0, 20.0) - 5.0).abs() < 1e-12);
    assert!((max_cut_envelope_db(8_000.0, 20.0) - 3.0).abs() < 1e-12);
    assert!((max_cut_envelope_db(20_000.0, 20.0) - 3.0).abs() < 1e-12);
    assert!((max_cut_envelope_db(100.0, 8.0) - 8.0).abs() < 1e-12);
    assert_eq!(max_cut_envelope_db(100.0, 0.0), 0.0);

    assert!((max_boost_envelope_db(20.0, 6.0) - 6.0).abs() < 1e-12);
    assert!((max_boost_envelope_db(200.0, 6.0) - 6.0).abs() < 1e-12);
    assert!((max_boost_envelope_db(1_000.0, 6.0) - 3.0).abs() < 1e-12);
    assert!((max_boost_envelope_db(5_000.0, 6.0) - 2.0).abs() < 1e-12);
    assert!((max_boost_envelope_db(20_000.0, 6.0) - 1.5).abs() < 1e-12);
    assert!((max_boost_envelope_db(1_000.0, 8.0) - 4.0).abs() < 1e-12);
    assert_eq!(max_boost_envelope_db(1_000.0, 0.0), 0.0);

    assert!((slope_limit_db_per_oct(20.0) - 24.0).abs() < 1e-12);
    assert!((slope_limit_db_per_oct(200.0) - 24.0).abs() < 1e-12);
    assert!((slope_limit_db_per_oct(2_000.0) - 12.0).abs() < 1e-12);
    assert!((slope_limit_db_per_oct(20_000.0) - 6.0).abs() < 1e-12);

    // Peaks at 4 kHz & 10 kHz and dips at 2 kHz & 10 kHz obey C(f) and B(f).
    let grid = LogFreqGrid::standard_audio();
    let n = grid.len();
    let mut meas = vec![75.0_f64; n];
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        meas[i] += 12.0 * (-0.5 * ((f / 4_000.0).log2() / 0.14).powi(2)).exp();
        meas[i] += 12.0 * (-0.5 * ((f / 10_000.0).log2() / 0.14).powi(2)).exp();
        meas[i] -= 12.0 * (-0.5 * ((f / 2_000.0).log2() / 0.16).powi(2)).exp();
    }
    let ng = build_null_guard(
        &grid.freqs_hz,
        &meas,
        Some(&vec![0.0; n]),
        None,
        &NullGuardConfig::default(),
    )
    .unwrap();
    let target = flat_target(&grid, 75.0, 20.0, false);
    let corr_pk = design_kirkeby_magnitude(
        &grid.freqs_hz,
        &meas,
        &target,
        &ng,
        48_000,
        &KirkebyConfig::default(),
    )
    .unwrap();
    let i_4k = grid.nearest_index(4_000.0);
    let i_10k = grid.nearest_index(10_000.0);
    let i_2k = grid.nearest_index(2_000.0);
    assert!(
        corr_pk.correction_db[i_4k] > -4.0 && corr_pk.correction_db[i_4k] < -2.0,
        "expected 4 kHz cut inside (-4, -2), got {:.3} dB",
        corr_pk.correction_db[i_4k]
    );
    assert!(
        corr_pk.correction_db[i_10k] > -3.0 && corr_pk.correction_db[i_10k] < -1.5,
        "expected 10 kHz cut inside (-3, -1.5), got {:.3} dB",
        corr_pk.correction_db[i_10k]
    );
    assert!(
        corr_pk.correction_db[i_2k] > 0.5
            && corr_pk.correction_db[i_2k] < max_boost_envelope_db(2_000.0, 6.0),
        "expected 2 kHz boost strictly < B(2 kHz)={:.3}, got {:.3} dB",
        max_boost_envelope_db(2_000.0, 6.0),
        corr_pk.correction_db[i_2k]
    );

    let mut meas_dip_10k = vec![75.0_f64; n];
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        meas_dip_10k[i] -= 12.0 * (-0.5 * ((f / 10_000.0).log2() / 0.16).powi(2)).exp();
    }
    let ng2 = build_null_guard(
        &grid.freqs_hz,
        &meas_dip_10k,
        Some(&vec![0.0; n]),
        None,
        &NullGuardConfig::default(),
    )
    .unwrap();
    let corr_dip = design_kirkeby_magnitude(
        &grid.freqs_hz,
        &meas_dip_10k,
        &target,
        &ng2,
        48_000,
        &KirkebyConfig::default(),
    )
    .unwrap();
    assert!(
        corr_dip.correction_db[i_10k] > 0.5
            && corr_dip.correction_db[i_10k] < max_boost_envelope_db(10_000.0, 6.0),
        "expected 10 kHz boost strictly < B(10 kHz)={:.3}, got {:.3} dB",
        max_boost_envelope_db(10_000.0, 6.0),
        corr_dip.correction_db[i_10k]
    );
}
