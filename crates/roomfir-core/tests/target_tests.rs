// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

mod support;

use std::f64::consts::PI;

use roomfir_core::analysis::decay::{DecayAnalysis, DecayConfig, analyze_decay};
use roomfir_core::analysis::fdw::{FdwConfig, compute_fdw_spectrum};
use roomfir_core::analysis::harmonics::{HarmonicAnalysis, HarmonicConfig, analyze_harmonics};
use roomfir_core::analysis::resonance::{
    BassAnalysis, BassResonance, LfCornerSource, ResonanceConfig, analyze_bass,
};
use roomfir_core::analysis::{LogFreqGrid, db_to_power, find_direct_arrival, power_to_db};
use roomfir_core::config::{AdaptiveTargetConfig, PenaltyConfig, RoomfirConfig};
use roomfir_core::design::{design_stereo_filters, inspect_measurement_set};
use roomfir_core::io::mdat::load_mdat;
use roomfir_core::io::{CalibrationState, Channel, FrequencyResponse, Measurement, MeasurementSet};
use roomfir_core::report::criteria::evaluate_criteria;
use roomfir_core::report::room_report::{RoomReportInput, generate_room_report};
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
    assert!(
        RoomfirConfig::from_toml_str("[penalties]\nmax_total_annoyance_penalty_db = 25.0\n")
            .is_err()
    );
    assert!(RoomfirConfig::from_toml_str("[design]\nmax_boost = 12.0\n").is_err()); // typo rejected!
    assert!(RoomfirConfig::from_toml_str("[penalties]\nmax_bass_resonance_penalty_db = 5.0\nmax_total_annoyance_penalty_db = 3.0\n").is_err());
    assert!(
        RoomfirConfig::from_toml_str("[fdw]\nmin_window_ms = 50.0\nmax_window_ms = 10.0\n")
            .is_err()
    );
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
        lf_f0_hz: None,
        lf_q: std::f64::consts::FRAC_1_SQRT_2,
        lf_corner_source: LfCornerSource::InRoomMinus6DbFallback,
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

    // Synthetic decay ridges at 320 Hz (< 1 kHz, blocks boost) and 4.5 kHz (HF, FIR-17: does not block boost).
    let mut decay_score = vec![0.0_f64; n];
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        if (f / 320.0).log2().abs() < 0.15 || (f / 4_500.0).log2().abs() < 0.15 {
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

    // 320 Hz decay ridge penalized and boost blocked (< 1 kHz).
    let i_320 = grid.nearest_index(320.0);
    assert!(target.decay_penalty_db[i_320] < -1.0);
    assert_eq!(target.max_boost_cap_db[i_320], 0.0);

    // 4.5 kHz HF decay ridge stays penalized in Step 3, but does NOT block boost (FIR-17).
    let i_4k5 = grid.nearest_index(4_500.0);
    assert!(target.decay_penalty_db[i_4k5] < -1.0);
    assert!((target.max_boost_cap_db[i_4k5] - 6.0).abs() < 1e-9);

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
fn rew_custom_target_txt_parses_decimal_comma_european_locale() {
    let txt = "* European house curve\n20,0 6,5\n31,5 5,8\n1000,0 0,0\n20000,0 -2,5\n";
    let (freqs, offsets) = parse_rew_target_txt(txt).expect("decimal-comma target curve");
    assert_eq!(freqs, vec![20.0, 31.5, 1000.0, 20000.0]);
    assert_eq!(offsets, vec![6.5, 5.8, 0.0, -2.5]);

    // Semicolon-separated European decimal-comma format also works.
    let semi = "20,5;4,25\n1000,0;0,0\n10000,0;-1,75\n";
    let (fs, os) = parse_rew_target_txt(semi).expect("semicolon decimal-comma target curve");
    assert_eq!(fs, vec![20.5, 1000.0, 10000.0]);
    assert_eq!(os, vec![4.25, 0.0, -1.75]);
}

fn synthetic_hp2_ir(sr: u32, len: usize, peak_idx: usize, f_hp_hz: f64, gain_db: f64) -> Vec<f64> {
    let g = 10.0_f64.powf(gain_db / 20.0);
    let mut x = vec![0.0_f64; len];
    x[peak_idx] = g;
    // 2nd-order Butterworth high-pass biquad (Q = 1/sqrt(2)).
    let w0 = 2.0 * PI * f_hp_hz / f64::from(sr);
    let cos_w0 = w0.cos();
    let alpha = w0.sin() / 2.0_f64.sqrt();
    let a0 = 1.0 + alpha;
    let b0 = (1.0 + cos_w0) * 0.5 / a0;
    let b1 = -(1.0 + cos_w0) / a0;
    let b2 = (1.0 + cos_w0) * 0.5 / a0;
    let a1 = -2.0 * cos_w0 / a0;
    let a2 = (1.0 - alpha) / a0;
    let mut y = vec![0.0_f64; len];
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    for i in 0..len {
        let x0 = x[i];
        let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        y[i] = y0;
        x2 = x1;
        x1 = x0;
        y2 = y1;
        y1 = y0;
    }
    y
}

fn make_ir_meas(label: &str, ch: Channel, sr: u32, ir: Vec<f64>) -> Measurement {
    let arr = find_direct_arrival(&ir, None).expect("arrival");
    Measurement {
        label: label.to_string(),
        channel: Some(ch),
        sample_rate_hz: Some(sr),
        ir: Some(ir),
        ir_peak_index: Some(arr.peak_index),
        ir_start_time_s: 0.0,
        used_timing_ref: true,
        timing_offset_s: 0.0,
        uses_embedded_cal: true,
        cal_state: CalibrationState::Embedded,
        applied_cal: None,
        spl_offset_db: 75.0,
        output_name: None,
        input_source_name: None,
        active_profile_hash: None,
        mic_angle_deg: Some(90.0),
        position_label: Some("main".to_string()),
        position_m: None,
        fr: None,
        distortion: None,
    }
}

#[test]
fn asymmetric_sub100_targets_let_capable_speaker_play_40hz_and_compensate_omni_sum_while_matching_above_100hz()
 {
    let sr = 48_000_u32;
    let len = 16_384_usize;
    let peak = 256_usize;
    // Left plays deep (24 Hz HP) AND is +5 dB louder in midband; Right rolls off below 65 Hz.
    let ir_l = synthetic_hp2_ir(sr, len, peak, 24.0, 5.0);
    let ir_r = synthetic_hp2_ir(sr, len, peak, 65.0, 0.0);
    let set = MeasurementSet {
        left: vec![make_ir_meas("L_deep", Channel::Left, sr, ir_l)],
        right: vec![make_ir_meas("R_small", Channel::Right, sr, ir_r)],
        unassigned: vec![],
    };

    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 131_072;
    cfg.target.asymmetric_sub100_target = true;
    cfg.target.omni_bass_max_hz = 100.0;
    cfg.target.omni_bass_compensation_max_db = 3.0;

    let design = design_stereo_filters(&set, &cfg).expect("asymmetric sub-100 Hz design");
    let grid = &design.inspection.grid;

    // 1. Anchored LF rolloff must NOT be inflated by Left's +5 dB louder midband!
    assert!(
        design.inspection.left.bass.lf_rolloff_hz < 30.0,
        "Left deep speaker anchored LF rolloff should be < 30 Hz, got {:.1} Hz",
        design.inspection.left.bass.lf_rolloff_hz
    );
    assert!(
        design.inspection.right.bass.lf_rolloff_hz > 45.0,
        "Right small speaker anchored LF rolloff should be > 45 Hz, got {:.1} Hz",
        design.inspection.right.bass.lf_rolloff_hz
    );

    // 2. Strictly above 100 Hz: Left and Right targets MUST match for stereo imaging.
    for &f in &[125.0, 200.0, 500.0, 1_000.0, 5_000.0] {
        let i = grid.nearest_index(f);
        let diff = (design.inspection.left_target.target_db[i]
            - design.inspection.right_target.target_db[i])
            .abs();
        assert!(
            diff < 0.05,
            "targets must match above 100 Hz at {f} Hz (diff={diff:.3} dB)"
        );
        assert_eq!(
            design.inspection.left_target.omni_bass_compensation_db[i],
            0.0
        );
        assert_eq!(
            design.inspection.right_target.omni_bass_compensation_db[i],
            0.0
        );
    }

    // 3. At 40 Hz (< 100 Hz omnidirectional bass): Left stays >= 100 Hz target (+ omni compensation),
    //    while Right gracefully rolls off with 0 dB boost!
    let i40 = grid.nearest_index(40.0);
    let i100 = grid.nearest_index(100.0);
    let l_tgt_40 = design.inspection.left_target.target_db[i40];
    let l_tgt_100 = design.inspection.left_target.target_db[i100];
    let r_tgt_40 = design.inspection.right_target.target_db[i40];
    assert!(
        l_tgt_40 >= l_tgt_100 - 0.1,
        "Left capable speaker should play 40 Hz at least as loud as 100 Hz (40Hz={l_tgt_40:.2}, 100Hz={l_tgt_100:.2})"
    );
    assert!(
        l_tgt_40 - r_tgt_40 > 5.0,
        "Left & Right targets at 40 Hz should diverge clearly (L={l_tgt_40:.2}, R={r_tgt_40:.2})"
    );
    assert!(
        design.inspection.left_target.omni_bass_compensation_db[i40] > 1.5,
        "Left should receive omnidirectional bass-sum compensation at 40 Hz, got {:.2} dB",
        design.inspection.left_target.omni_bass_compensation_db[i40]
    );
    assert_eq!(
        design.inspection.right_target.omni_bass_compensation_db[i40],
        0.0
    );
    assert!(
        design.right_correction.correction_db[i40] <= 0.05,
        "Right must NOT boost below its rolloff at 40 Hz, got {:+.2} dB",
        design.right_correction.correction_db[i40]
    );

    // 4. Combined L+R acoustic power sum at 40 Hz matches 100 Hz within ~1.2 dB!
    let sum_40 = power_to_db(
        db_to_power(design.left_correction.predicted_db[i40])
            + db_to_power(design.right_correction.predicted_db[i40]),
    );
    let sum_100 = power_to_db(
        db_to_power(design.left_correction.predicted_db[i100])
            + db_to_power(design.right_correction.predicted_db[i100]),
    );
    assert!(
        (sum_40 - sum_100).abs() <= 1.2,
        "omnidirectional L+R acoustic sum at 40 Hz ({sum_40:.2}) should match 100 Hz ({sum_100:.2})"
    );

    // 5. All static acceptance criteria C1–C7 must PASS!
    let crit = evaluate_criteria(&design, &cfg).expect("criteria");
    assert!(
        crit.all_passed,
        "asymmetric sub-100 Hz design must pass all C1-C7 criteria: {:?}",
        crit.checks
    );

    // 6. Report & SVG must surface both Left and Right sub-100 Hz targets cleanly!
    let tmp = std::env::temp_dir().join("roomfir_test_asymmetric_sub100_report");
    let _ = std::fs::remove_dir_all(&tmp);
    let rep = generate_room_report(
        &tmp,
        &RoomReportInput {
            title: "Asymmetric Sub-100 Hz Test".to_string(),
            inspection: &design.inspection,
            fir_left_8fs: &design.filter_384000.left,
            fir_right_8fs: &design.filter_384000.right,
            fir_sample_rate_hz: design.filter_384000.sample_rate_hz,
            max_boost_cap_db: cfg.design.max_boost_db,
            session: None,
            seed_left: Some(&set.left[0]),
            seed_right: Some(&set.right[0]),
            verify_report: None,
            experiment_summary: None,
            geometry: None,
            mic_angle_deg: 90.0,
            cal_source_name: None,
        },
    )
    .expect("generate_room_report");
    assert!(!rep.sub100_target_profile.is_empty());
    let svg = std::fs::read_to_string(tmp.join("charts/speakers_response.svg")).expect("read svg");
    assert!(svg.contains("100 Hz Omni Bass Split"));
    assert!(svg.contains("Left Target"));
    assert!(svg.contains("Right Target (&lt;100Hz)"));
    assert!(
        !svg.contains("Right Target (<100Hz)"),
        "SVG XML must escape '<' in legend text"
    );
    let md = std::fs::read_to_string(tmp.join("speakers_room_report.md")).expect("read md");
    assert!(md.contains("Asymmetric Sub-100 Hz Omnidirectional Bass Targets"));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn asymmetric_sub100_never_lifts_room_resonance_and_symmetric_pair_has_zero_compensation() {
    let grid = LogFreqGrid::standard_audio();
    // 1. Symmetric pair -> zero omnidirectional compensation everywhere, identical targets.
    let make_fr_meas = |label: &str, ch: Channel, spl: Vec<f64>| Measurement {
        label: label.to_string(),
        channel: Some(ch),
        sample_rate_hz: Some(48_000),
        ir: None,
        ir_peak_index: None,
        ir_start_time_s: 0.0,
        used_timing_ref: false,
        timing_offset_s: 0.0,
        uses_embedded_cal: true,
        cal_state: CalibrationState::Embedded,
        applied_cal: None,
        spl_offset_db: 75.0,
        output_name: None,
        input_source_name: None,
        active_profile_hash: None,
        mic_angle_deg: Some(90.0),
        position_label: Some("main".to_string()),
        position_m: None,
        fr: Some(FrequencyResponse {
            freqs_hz: grid.freqs_hz.clone(),
            spl_db: spl,
            phase_deg: None,
        }),
        distortion: None,
    };

    let sym_spl: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| 75.0 - 10.0 * (1.0 + (45.0 / f).powi(4)).log10())
        .collect();
    let sym_set = MeasurementSet {
        left: vec![make_fr_meas("L_sym", Channel::Left, sym_spl.clone())],
        right: vec![make_fr_meas("R_sym", Channel::Right, sym_spl)],
        unassigned: vec![],
    };
    let cfg = RoomfirConfig::default();
    let sym_insp = inspect_measurement_set(&sym_set, &cfg).expect("sym inspect");
    for i in 0..grid.len() {
        assert_eq!(sym_insp.left_target.omni_bass_compensation_db[i], 0.0);
        assert_eq!(sym_insp.right_target.omni_bass_compensation_db[i], 0.0);
        assert!(
            (sym_insp.left_target.target_db[i] - sym_insp.right_target.target_db[i]).abs() < 1e-9
        );
    }

    // 2. Asymmetric pair where capable Left ALSO has a +10 dB boomy room mode at 52 Hz:
    //    omni compensation MUST be ~0 at 52 Hz (never lifting boom!) while 38-40 Hz stays strong!
    let l_spl: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| {
            let roll = -10.0 * (1.0 + (22.0 / f).powi(4)).log10();
            let oct = (f / 52.0).log2();
            let boom = 10.0 * (-0.5 * (oct / 0.08).powi(2)).exp();
            75.0 + roll + boom
        })
        .collect();
    let r_spl: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| 75.0 - 10.0 * (1.0 + (75.0 / f).powi(4)).log10())
        .collect();
    let asym_set = MeasurementSet {
        left: vec![make_fr_meas("L_boom", Channel::Left, l_spl)],
        right: vec![make_fr_meas("R_small", Channel::Right, r_spl)],
        unassigned: vec![],
    };
    let asym_insp = inspect_measurement_set(&asym_set, &cfg).expect("asym inspect");
    let i52 = grid.nearest_index(52.0);
    let i38 = grid.nearest_index(38.0);
    assert!(
        asym_insp.left_target.omni_bass_compensation_db[i52] < 0.2,
        "omni compensation must NOT lift a detected 52 Hz room resonance (got {:.2} dB)",
        asym_insp.left_target.omni_bass_compensation_db[i52]
    );
    assert!(
        asym_insp.left_target.omni_bass_compensation_db[i38] > 1.5,
        "clean 38 Hz below the 52 Hz mode should still receive omni compensation (got {:.2} dB)",
        asym_insp.left_target.omni_bass_compensation_db[i38]
    );
}

#[test]
#[ignore = "local real-data adaptive target smoke test on rs225_2.mdat (requires ROOMFIR_TEST_CORPUS)"]
fn local_rs225_2_mdat_builds_bounded_adaptive_targets() {
    let Some(path) = support::corpus::find_named(
        "local_rs225_2_mdat_builds_bounded_adaptive_targets",
        "rs225_2.mdat",
    ) else {
        return;
    };
    let set = load_mdat(&path).unwrap();
    let grid = LogFreqGrid::standard_audio();
    let cfg = RoomfirConfig::default();

    for m in [&set.left[0], &set.right[0]] {
        let ir = m.ir.as_ref().unwrap();
        let sr = m.sample_rate_hz.unwrap();
        let arr = find_direct_arrival(ir, m.ir_peak_index).unwrap();
        let fdw =
            compute_fdw_spectrum(ir, sr, arr.peak_index, &grid, &FdwConfig::default()).unwrap();
        let decay = analyze_decay(ir, sr, arr.peak_index, &grid, &DecayConfig::default()).unwrap();
        let bass = analyze_bass(
            &fdw.freqs_hz,
            &fdw.mag_db,
            Some(&decay),
            &ResonanceConfig::default(),
        )
        .unwrap();
        let harm = analyze_harmonics(
            m.distortion.as_ref().unwrap(),
            &grid,
            &HarmonicConfig::default(),
        )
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

        let min_pen = target
            .total_penalty_db
            .iter()
            .copied()
            .fold(0.0_f64, f64::min);
        assert!(min_pen < -1.0 && min_pen >= -cfg.penalties.max_total_annoyance_penalty_db - 1e-9);
        assert_eq!(target.max_boost_cap_db[grid.nearest_index(25.0)], 0.0);
        if let Some(res) = bass.primary_resonance {
            let idx = grid.nearest_index(res.freq_hz);
            assert!(target.bass_resonance_penalty_db[idx] < -0.5);
            assert_eq!(target.max_boost_cap_db[idx], 0.0);
        }
    }
}

#[test]
fn rew_target_txt_lenient_skips_zero_and_trailing_comments() {
    use roomfir_core::target::curves::parse_rew_target_txt;

    let txt = "\
* house curve
0 6.0
20 6.0 ; bass shelf
50 3.0 # inline note
200 0.0 extra_col
";
    let (freqs, db) = parse_rew_target_txt(txt).expect("lenient house curve");
    assert_eq!(freqs, vec![20.0, 50.0, 200.0]);
    assert_eq!(db, vec![6.0, 3.0, 0.0]);

    let eu_txt = "\
0,0 6,0
20,0 6,5
100,0 0,0
";
    let (eu_f, eu_db) = parse_rew_target_txt(eu_txt).expect("european decimal comma");
    assert_eq!(eu_f, vec![20.0, 100.0]);
    assert_eq!(eu_db, vec![6.5, 0.0]);
}
