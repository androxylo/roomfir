// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

use std::path::PathBuf;

use roomfir_core::analysis::decay::{DecayAnalysis, DecayConfig, analyze_decay};
use roomfir_core::analysis::fdw::{FdwConfig, compute_fdw_spectrum};
use roomfir_core::analysis::harmonics::{HarmonicAnalysis, HarmonicConfig, analyze_harmonics};
use roomfir_core::analysis::resonance::{
    BassAnalysis, BassResonance, ResonanceConfig, analyze_bass,
};
use roomfir_core::analysis::{LogFreqGrid, find_direct_arrival};
use roomfir_core::config::{AdaptiveTargetConfig, PenaltyConfig, RoomfirConfig};
use roomfir_core::io::mdat::load_mdat;
use roomfir_core::target::build_adaptive_target;
use roomfir_core::target::curves::{base_psychoacoustic_curve, parse_rew_target_txt};

#[test]
fn config_toml_roundtrip_and_validation() {
    let default_cfg = RoomfirConfig::default();
    default_cfg.validate().unwrap();
    let toml_str = default_cfg.to_toml_string().unwrap();
    let parsed = RoomfirConfig::from_toml_str(&toml_str).unwrap();
    assert_eq!(parsed, default_cfg);

    // Reject invalid bounds and unknown TOML keys (M5).
    assert!(RoomfirConfig::from_toml_str("[design]\nmax_boost_db = -1.0\n").is_err());
    assert!(RoomfirConfig::from_toml_str("[design]\ntaps = 12345\n").is_err());
    assert!(RoomfirConfig::from_toml_str("[penalties]\nmax_total_annoyance_penalty_db = 25.0\n").is_err());
    assert!(RoomfirConfig::from_toml_str("[design]\nmax_boost = 12.0\n").is_err()); // typo rejected!
    assert!(RoomfirConfig::from_toml_str("[penalties]\nmax_bass_resonance_penalty_db = 5.0\nmax_total_annoyance_penalty_db = 3.0\n").is_err());
    assert!(RoomfirConfig::from_toml_str("[fdw]\nmin_window_ms = 50.0\nmax_window_ms = 10.0\n").is_err());
}

#[test]
fn review1_d3_base_curve_exact_minus_6db_at_lf_rolloff() {
    let grid = LogFreqGrid::standard_audio();
    // With bass_bump_db = 0.0, target(f_-6) must equal midband_ref - 6.02 dB exactly (D3).
    let cfg = AdaptiveTargetConfig {
        bass_bump_db: 0.0,
        respect_lf_rolloff: true,
        ..AdaptiveTargetConfig::default()
    };
    let curve = base_psychoacoustic_curve(&grid.freqs_hz, 75.0, 40.0, &cfg);
    let i_40 = grid.nearest_index(40.0);
    assert!(
        (curve[i_40] - (75.0 - 6.02)).abs() < 0.2,
        "expected 68.98 dB at f_-6=40 Hz, got {:.2} dB",
        curve[i_40]
    );
}

#[test]
fn base_psychoacoustic_curve_is_flat_in_mid_treble_with_3db_bass_bump_and_lf_rolloff() {
    let grid = LogFreqGrid::standard_audio();
    let cfg = AdaptiveTargetConfig::default();
    let curve = base_psychoacoustic_curve(&grid.freqs_hz, 75.0, 35.0, &cfg);

    // Mids & treble flat at 75.0 dB.
    for &f in &[500.0, 1_000.0, 5_000.0, 15_000.0] {
        let i = grid.nearest_index(f);
        assert!(
            (curve[i] - 75.0).abs() < 0.05,
            "expected flat 75.0 dB at {f} Hz, got {:.2}",
            curve[i]
        );
    }

    // Bass around 75 Hz should be boosted ~+2.5..+3.0 dB above 75.0 dB.
    let i_75 = grid.nearest_index(75.0);
    assert!(
        curve[i_75] > 77.2 && curve[i_75] <= 78.05,
        "expected ~+3 dB psychoacoustic bass bump at 75 Hz, got {:.2} dB",
        curve[i_75]
    );

    // Below natural LF rolloff (20 Hz < 35 Hz), target rolls off gracefully below midband_ref.
    let i_20 = grid.nearest_index(20.0);
    assert!(
        curve[i_20] < 70.0,
        "expected natural LF rolloff at 20 Hz, got {:.2} dB",
        curve[i_20]
    );
}

#[test]
fn adaptive_target_penalizes_bass_resonance_decay_and_harmonics_and_blocks_boost() {
    let grid = LogFreqGrid::standard_audio();
    let n = grid.len();

    let bass = BassAnalysis {
        midband_ref_db: 75.0,
        lf_rolloff_hz: 38.0,
        primary_resonance: Some(BassResonance {
            freq_hz: 58.0,
            prominence_db: 9.0,
            decay_excess_db: 8.0,
            bandwidth_oct: 0.2,
            q_factor: 7.0,
            severity_01: 0.9,
        }),
        resonances: vec![BassResonance {
            freq_hz: 58.0,
            prominence_db: 9.0,
            decay_excess_db: 8.0,
            bandwidth_oct: 0.2,
            q_factor: 7.0,
            severity_01: 0.9,
        }],
        sub_100_resonances: Vec::new(),
        sub_50_resonance: None,
        sub_100_pair: None,
    };

    // Synthetic decay ridge at 4.5 kHz.
    let mut decay_score = vec![0.0_f64; n];
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        if (f / 4_500.0).log2().abs() < 0.15 {
            decay_score[i] = 0.85;
        }
    }
    let decay = DecayAnalysis {
        freqs_hz: grid.freqs_hz.clone(),
        residual_db: vec![-25.0; n],
        baseline_db: vec![-25.0; n],
        excess_db: decay_score.iter().map(|s| s * 14.0).collect(),
        anomaly_score_01: decay_score,
        peaks: Vec::new(),
    };

    // Synthetic harmonic ridge at 2.5 kHz.
    let mut harm_score = vec![0.0_f64; n];
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        if (f / 2_500.0).log2().abs() < 0.15 {
            harm_score[i] = 0.9;
        }
    }
    let harmonics = HarmonicAnalysis {
        freqs_hz: grid.freqs_hz.clone(),
        thd_dbc: vec![-60.0; n],
        h2_dbc: vec![-60.0; n],
        h3_dbc: vec![-60.0; n],
        weighted_dbc: vec![-60.0; n],
        local_excess_db: vec![0.0; n],
        annoyance_score_01: harm_score,
        peaks: Vec::new(),
    };

    let penalty_cfg = PenaltyConfig::default();
    let target = build_adaptive_target(
        &grid.freqs_hz,
        &bass,
        Some(&decay),
        Some(&harmonics),
        &AdaptiveTargetConfig::default(),
        &penalty_cfg,
        6.0,
    )
    .unwrap();

    // Every penalty must stay bounded within [-max_total_annoyance_penalty_db, 0.0].
    for &p in &target.total_penalty_db {
        assert!(p <= 1e-12 && p >= -penalty_cfg.max_total_annoyance_penalty_db - 1e-9);
    }

    // 58 Hz bass resonance penalized and boost blocked.
    let i_58 = grid.nearest_index(58.0);
    assert!(target.bass_resonance_penalty_db[i_58] < -1.2);
    assert_eq!(target.max_boost_cap_db[i_58], 0.0);

    // 2.5 kHz harmonic peak penalized and boost blocked.
    let i_2k5 = grid.nearest_index(2_500.0);
    assert!(target.harmonic_penalty_db[i_2k5] < -1.0);
    assert_eq!(target.max_boost_cap_db[i_2k5], 0.0);

    // 4.5 kHz decay ridge penalized and boost blocked.
    let i_4k5 = grid.nearest_index(4_500.0);
    assert!(target.decay_penalty_db[i_4k5] < -1.0);
    assert_eq!(target.max_boost_cap_db[i_4k5], 0.0);

    // Below LF rolloff (25 Hz < 38 Hz): boost strictly blocked (C3).
    let i_25 = grid.nearest_index(25.0);
    assert_eq!(target.max_boost_cap_db[i_25], 0.0);

    // Clean 1 kHz midrange untouched, full +6 dB boost cap allowed.
    let i_1k = grid.nearest_index(1_000.0);
    assert!((target.total_penalty_db[i_1k]).abs() < 1e-9);
    assert!((target.max_boost_cap_db[i_1k] - 6.0).abs() < 1e-9);
}

#[test]
fn rew_custom_target_txt_parser_handles_comments_and_sorts() {
    let txt = "* Custom house curve\n# freq offset_db\n20000 -1.5\n20 3.0\n1000 0.0\n";
    let (freqs, offsets) = parse_rew_target_txt(txt).unwrap();
    assert_eq!(freqs, vec![20.0, 1000.0, 20000.0]);
    assert_eq!(offsets, vec![3.0, 0.0, -1.5]);
}

#[test]
#[ignore = "local real-data adaptive target smoke test on rs225_2.mdat"]
fn local_rs225_2_mdat_builds_bounded_adaptive_targets() {
    let path = PathBuf::from(
        r"C:\Users\andro\OneDrive\Documents\CalibratedMicophoneiMM6\Oct26rs225\rs225_2.mdat",
    );
    let set = load_mdat(&path).unwrap();
    let grid = LogFreqGrid::standard_audio();
    let cfg = RoomfirConfig::default();

    for m in [&set.left[0], &set.right[0]] {
        let ir = m.ir.as_ref().unwrap();
        let sr = m.sample_rate_hz.unwrap();
        let arr = find_direct_arrival(ir, m.ir_peak_index).unwrap();
        let fdw = compute_fdw_spectrum(ir, sr, arr.peak_index, &grid, &FdwConfig::default())
            .unwrap();
        let decay = analyze_decay(ir, sr, arr.peak_index, &grid, &DecayConfig::default())
            .unwrap();
        let bass = analyze_bass(&fdw.freqs_hz, &fdw.mag_db, Some(&decay), &ResonanceConfig::default())
            .unwrap();
        let harm = analyze_harmonics(m.distortion.as_ref().unwrap(), &grid, &HarmonicConfig::default())
            .unwrap();
        let target = build_adaptive_target(
            &grid.freqs_hz,
            &bass,
            Some(&decay),
            Some(&harm),
            &cfg.target,
            &cfg.penalties,
            cfg.design.max_boost_db,
        )
        .unwrap();

        let min_pen = target.total_penalty_db.iter().copied().fold(0.0_f64, f64::min);
        assert!(min_pen < -1.0 && min_pen >= -cfg.penalties.max_total_annoyance_penalty_db - 1e-9);
        assert_eq!(target.max_boost_cap_db[grid.nearest_index(25.0)], 0.0);
        if let Some(res) = bass.primary_resonance {
            let idx = grid.nearest_index(res.freq_hz);
            assert!(target.bass_resonance_penalty_db[idx] < -0.5);
            assert_eq!(target.max_boost_cap_db[idx], 0.0);
        }
    }
}
