// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Tests for Step 3 (`FIR-17`, Issue #18): smoothed decay/harmonic boost-block scoring,
//! C1 raised-cosine boost-block mapping, and removal of HF decay-based boost dropouts.

mod common;

use roomfir_core::analysis::LogFreqGrid;
use roomfir_core::analysis::decay::DecayAnalysis;
use roomfir_core::analysis::harmonics::HarmonicAnalysis;
use roomfir_core::analysis::resonance::{BassAnalysis, LfCornerSource};
use roomfir_core::config::{AdaptiveTargetConfig, PenaltyConfig, RoomfirConfig};
use roomfir_core::design::design_stereo_filters;
use roomfir_core::design::kirkeby::max_boost_envelope_db;
use roomfir_core::target::build_adaptive_target;

fn flat_bass(base_db: f64) -> BassAnalysis {
    BassAnalysis {
        midband_ref_db: base_db,
        lf_rolloff_hz: 20.0,
        lf_f0_hz: None,
        lf_q: std::f64::consts::FRAC_1_SQRT_2,
        lf_corner_source: LfCornerSource::Config,
        primary_resonance: None,
        resonances: Vec::new(),
        sub_100_resonances: Vec::new(),
        sub_50_resonance: None,
        sub_100_pair: None,
    }
}

fn make_decay(grid: &LogFreqGrid, score: Vec<f64>) -> DecayAnalysis {
    let n = grid.len();
    DecayAnalysis {
        freqs_hz: grid.freqs_hz.clone(),
        residual_db: vec![-25.0; n],
        baseline_db: vec![-25.0; n],
        excess_db: score.iter().map(|s| s * 14.0).collect(),
        anomaly_score_01: score,
        peaks: Vec::new(),
    }
}

fn make_harmonics(grid: &LogFreqGrid, score: Vec<f64>) -> HarmonicAnalysis {
    let n = grid.len();
    HarmonicAnalysis {
        freqs_hz: grid.freqs_hz.clone(),
        thd_dbc: vec![-60.0; n],
        h2_dbc: vec![-60.0; n],
        h3_dbc: vec![-60.0; n],
        weighted_dbc: vec![-60.0; n],
        local_excess_db: vec![0.0; n],
        annoyance_score_01: score,
        peaks: Vec::new(),
    }
}

fn max_step(vals: &[f64], stride: usize) -> f64 {
    vals.windows(stride + 1)
        .map(|w| (w[stride] - w[0]).abs())
        .fold(0.0_f64, f64::max)
}

fn max_second_diff(vals: &[f64]) -> f64 {
    vals.windows(3)
        .map(|w| (w[2] - 2.0 * w[1] + w[0]).abs())
        .fold(0.0_f64, f64::max)
}

#[test]
fn boost_block_smooth_isolated_and_broadband_scores() {
    let grid = LogFreqGrid::standard_audio();
    let n = grid.len();
    let bass = flat_bass(75.0);
    let target_cfg = AdaptiveTargetConfig {
        bass_bump_db: 0.0,
        respect_lf_rolloff: false,
        ..AdaptiveTargetConfig::default()
    };
    let penalty_cfg = PenaltyConfig::default();
    let max_boost = 6.0;

    // 1. Isolated single-bin decay spikes: zero blocking at/above 1 kHz, no 0-cap dropouts below 1 kHz.
    let mut iso_decay = vec![0.0_f64; n];
    for &f in &[150.0, 500.0, 2_000.0, 6_000.0, 14_000.0] {
        iso_decay[grid.nearest_index(f)] = 1.0;
    }
    let t_iso_decay = build_adaptive_target(
        &grid.freqs_hz,
        &bass,
        Some(&make_decay(&grid, iso_decay)),
        None,
        &target_cfg,
        &penalty_cfg,
        max_boost,
    )
    .expect("isolated decay target");
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        if f >= 1_000.0 {
            assert!(
                (t_iso_decay.max_boost_cap_db[i] - max_boost).abs() < 1e-12,
                "expected no HF decay blocking at {f:.1} Hz, got {:.6}",
                t_iso_decay.max_boost_cap_db[i]
            );
        }
    }
    let min_iso_decay = t_iso_decay
        .max_boost_cap_db
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min);
    assert!(
        min_iso_decay > 5.0,
        "isolated decay spikes must not cause 0-cap dropouts, got min={min_iso_decay:.3} dB"
    );

    // 2. Isolated single-bin harmonic spikes: smoothed over >= 1/3 oct, no 0-cap dropouts.
    let mut iso_harm = vec![0.0_f64; n];
    for &f in &[250.0, 3_000.0, 10_000.0] {
        iso_harm[grid.nearest_index(f)] = 1.0;
    }
    let t_iso_harm = build_adaptive_target(
        &grid.freqs_hz,
        &bass,
        None,
        Some(&make_harmonics(&grid, iso_harm)),
        &target_cfg,
        &penalty_cfg,
        max_boost,
    )
    .expect("isolated harmonic target");
    let min_iso_harm = t_iso_harm
        .max_boost_cap_db
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min);
    assert!(
        min_iso_harm > 5.0,
        "isolated harmonic spikes must not cause 0-cap dropouts, got min={min_iso_harm:.3} dB"
    );

    // 3. Broadband ridges at 250 Hz (decay) and 3 kHz (harmonics): full blocking at centers,
    //    clean 1 kHz untouched, and C1-smooth transitions with no corners.
    let mut broad_decay = vec![0.0_f64; n];
    let mut broad_harm = vec![0.0_f64; n];
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        if (f / 250.0).log2().abs() <= 0.20 {
            broad_decay[i] = 0.9;
        }
        if (f / 3_000.0).log2().abs() <= 0.20 {
            broad_harm[i] = 0.9;
        }
    }
    let t_broad = build_adaptive_target(
        &grid.freqs_hz,
        &bass,
        Some(&make_decay(&grid, broad_decay)),
        Some(&make_harmonics(&grid, broad_harm)),
        &target_cfg,
        &penalty_cfg,
        max_boost,
    )
    .expect("broadband ridges target");
    assert_eq!(t_broad.max_boost_cap_db[grid.nearest_index(250.0)], 0.0);
    assert_eq!(t_broad.max_boost_cap_db[grid.nearest_index(3_000.0)], 0.0);
    assert!((t_broad.max_boost_cap_db[grid.nearest_index(1_000.0)] - max_boost).abs() < 1e-12);

    let step_1_24 = max_step(&t_broad.max_boost_cap_db, 4);
    let step_1_96 = max_step(&t_broad.max_boost_cap_db, 1);
    let d2_max = max_second_diff(&t_broad.max_boost_cap_db);
    assert!(
        step_1_24 <= 3.0,
        "expected max 1/24-oct cap step <= 3.0 dB, got {step_1_24:.3} dB"
    );
    assert!(
        step_1_96 <= 0.85,
        "expected max adjacent-bin cap step <= 0.85 dB, got {step_1_96:.3} dB"
    );
    assert!(
        d2_max < 0.30,
        "expected C1-smooth cap with max 2nd diff < 0.30 dB, got {d2_max:.4} dB"
    );

    // 4. Decay frequency rolloff: full block <= 700 Hz, zero block >= 1 kHz, monotone in between.
    let t_rolloff = build_adaptive_target(
        &grid.freqs_hz,
        &bass,
        Some(&make_decay(&grid, vec![1.0; n])),
        None,
        &target_cfg,
        &penalty_cfg,
        max_boost,
    )
    .expect("decay rolloff target");
    let mut prev_mid = 0.0_f64;
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        let cap = t_rolloff.max_boost_cap_db[i];
        if f <= 700.0 {
            assert_eq!(
                cap, 0.0,
                "expected 0 dB cap at {f:.1} Hz <= 700 Hz, got {cap}"
            );
        } else if f >= 1_000.0 {
            assert!(
                (cap - max_boost).abs() < 1e-12,
                "expected full {max_boost} dB cap at {f:.1} Hz >= 1 kHz, got {cap}"
            );
        } else {
            assert!(
                cap + 1e-12 >= prev_mid,
                "expected monotone rolloff at {f:.1} Hz: {cap:.4} < {prev_mid:.4}"
            );
            prev_mid = cap;
        }
    }
    let roll_step_1_96 = max_step(&t_rolloff.max_boost_cap_db, 1);
    assert!(
        roll_step_1_96 <= 1.0,
        "expected smooth decay rolloff 1/96-oct step <= 1.0 dB, got {roll_step_1_96:.3} dB"
    );
    let roll_step_1_24 = max_step(&t_rolloff.max_boost_cap_db, 4);
    assert!(
        roll_step_1_24 <= 3.5,
        "expected smooth decay rolloff 1/24-oct step <= 3.5 dB, got {roll_step_1_24:.3} dB"
    );
}

#[test]
fn boost_block_no_hf_dropouts_on_synth_dips_and_modes() {
    for scenario in [common::Scenario::Dips, common::Scenario::Modes] {
        let set = common::synth_room_set(5, scenario);
        let mut cfg = RoomfirConfig::default();
        cfg.design.taps = 32_768;
        cfg.target.speaker_lf_corner_hz = Some(42.0);

        let design = design_stereo_filters(&set, &cfg).expect("design");
        let grid = &design.inspection.grid;

        for (label, ch, target, corr) in [
            (
                "L",
                &design.inspection.left,
                &design.inspection.left_target,
                &design.left_correction,
            ),
            (
                "R",
                &design.inspection.right,
                &design.inspection.right_target,
                &design.right_correction,
            ),
        ] {
            let step_1_24 = max_step(&target.max_boost_cap_db, 4);
            assert!(
                step_1_24 <= 3.5,
                "{scenario:?} {label}: expected max 1/24-oct cap step <= 3.5 dB, got {step_1_24:.3} dB"
            );
            let hf_start = grid.freqs_hz.partition_point(|&f| f < 250.0);
            let hf_step_1_24 = max_step(&target.max_boost_cap_db[hf_start..], 4);
            assert!(
                hf_step_1_24 <= 2.5,
                "{scenario:?} {label}: expected max 1/24-oct cap step >= 250 Hz <= 2.5 dB, got {hf_step_1_24:.3} dB"
            );

            if scenario == common::Scenario::Dips {
                // Non-vacuity check: confirm raw HF decay anomalies actually exceed threshold.
                let raw_hf_spikes = grid
                    .freqs_hz
                    .iter()
                    .zip(ch.decay.as_ref().expect("decay").anomaly_score_01.iter())
                    .filter(|&(&f, &s)| f >= 1_000.0 && s >= cfg.penalties.block_boost_above_score)
                    .count();
                assert!(
                    raw_hf_spikes > 0,
                    "{scenario:?} {label}: expected raw HF decay anomaly spikes >= 1 kHz for non-vacuity"
                );

                // Zero HF decay blocking across all bins >= 1 kHz.
                let hf_blocked = grid
                    .freqs_hz
                    .iter()
                    .zip(target.max_boost_cap_db.iter())
                    .filter(|&(&f, &cap)| {
                        f >= 1_000.0 && (cap - cfg.design.max_boost_db).abs() > 1e-9
                    })
                    .count();
                assert_eq!(
                    hf_blocked, 0,
                    "{scenario:?} {label}: expected zero HF (<max_boost) boost-cap bins >= 1 kHz, got {hf_blocked}"
                );

                // Broad 3 kHz dip retains strong positive boost.
                let peak_3k_band = grid
                    .freqs_hz
                    .iter()
                    .zip(corr.correction_db.iter())
                    .filter(|&(&f, _)| (2_400.0..=3_800.0).contains(&f))
                    .map(|(_, &g)| g)
                    .fold(f64::NEG_INFINITY, f64::max);
                assert!(
                    peak_3k_band > 1.0,
                    "{scenario:?} {label}: expected peak boost in 2.4-3.8 kHz > 1.0 dB, got {peak_3k_band:.3} dB"
                );

                // No unguarded HF boost dropouts where null_guard is inactive across ±1/12 oct
                // (±8 bins) and deficit > 1 dB (excludes Lipschitz ramps climbing out of guarded nulls).
                let unguarded_dropouts: Vec<(f64, f64, f64)> = (0..grid.len())
                    .filter(|&i| {
                        let f = grid.freqs_hz[i];
                        let lo = i.saturating_sub(8);
                        let hi = (i + 8).min(grid.len() - 1);
                        let ng_inactive = (lo..=hi).all(|j| {
                            !ch.null_guard.is_non_min_phase_null[j]
                                && !ch.null_guard.is_position_null[j]
                                && ch.null_guard.null_severity_01[j] < 0.05
                        });
                        let deficit = target.target_db[i] - ch.envelope_mag_db[i];
                        (1_000.0..=18_000.0).contains(&f)
                            && ng_inactive
                            && deficit > 1.0
                            && (corr.effective_boost_cap_db[i]
                                < 0.85 * max_boost_envelope_db(f, cfg.design.max_boost_db)
                                || corr.correction_db[i] <= 0.5)
                    })
                    .map(|i| {
                        (
                            grid.freqs_hz[i],
                            corr.effective_boost_cap_db[i],
                            corr.correction_db[i],
                        )
                    })
                    .collect();
                assert!(
                    unguarded_dropouts.is_empty(),
                    "{scenario:?} {label}: unexpected unguarded HF dropouts (freq, eff_cap, corr): {unguarded_dropouts:?}"
                );
            }
        }
    }
}
