// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Tests for Issue #18 Step 1 (`FIR-3`): speaker-based LF corner protection, HP2 rolloff-model
//! fallback when room gain masks the in-room `-6 dB` drop, raised-cosine `0..+0.5 oct` boost ramp,
//! explicit config corner override over open-baffle lowering, and optional 4th-order Butterworth
//! subsonic high-pass filter.

mod common;

use std::f64::consts::PI;

use common::{Scenario, synth_room_set};
use roomfir_core::analysis::resonance::{BassAnalysis, LfCornerSource};
use roomfir_core::analysis::{LogFreqGrid, find_direct_arrival};
use roomfir_core::config::{AdaptiveTargetConfig, PenaltyConfig, RoomfirConfig, TargetAnchorMode};
use roomfir_core::design::design_stereo_filters;
use roomfir_core::design::kirkeby::subsonic_hpf4_db;
use roomfir_core::io::{CalibrationState, Channel, Measurement, MeasurementSet};
use roomfir_core::report::criteria::{evaluate_criteria, realized_response_db_on_grid};
use roomfir_core::target::build_adaptive_target;

fn apply_lr4_allpass(sr: u32, fc_hz: f64, input: &[f64]) -> Vec<f64> {
    let apply_ap1 = |x: &[f64], fc: f64| -> Vec<f64> {
        let w = (PI * fc / f64::from(sr)).tan();
        let a = (w - 1.0) / (w + 1.0);
        let mut y = vec![0.0_f64; x.len()];
        let mut x1 = 0.0_f64;
        let mut y1 = 0.0_f64;
        for (i, &x0) in x.iter().enumerate() {
            let y0 = a * x0 + x1 - a * y1;
            y[i] = y0;
            x1 = x0;
            y1 = y0;
        }
        y
    };
    let s1 = apply_ap1(input, fc_hz);
    let s2 = apply_ap1(&s1, fc_hz);
    // 2nd-order all-pass with Q = 1/sqrt(2) gives classic LR4 phase rotation (360 deg).
    let w0 = 2.0 * PI * fc_hz / f64::from(sr);
    let cos_w0 = w0.cos();
    let alpha = w0.sin() / std::f64::consts::SQRT_2;
    let a0 = 1.0 + alpha;
    let b0 = (1.0 - alpha) / a0;
    let b1 = (-2.0 * cos_w0) / a0;
    let b2 = 1.0;
    let a1 = b1;
    let a2 = b0;
    let mut y = vec![0.0_f64; input.len()];
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    for (i, &x0) in s2.iter().enumerate() {
        let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        y[i] = y0;
        x2 = x1;
        x1 = x0;
        y2 = y1;
        y1 = y0;
    }
    y
}

fn synth_hp2_ir(sr: u32, len: usize, peak_idx: usize, fc_hz: f64) -> Vec<f64> {
    let mut x = vec![0.0_f64; len];
    x[peak_idx] = 1.0;
    let w0 = 2.0 * PI * fc_hz / f64::from(sr);
    let cos_w0 = w0.cos();
    let alpha = w0.sin() / std::f64::consts::SQRT_2;
    let a0 = 1.0 + alpha;
    let b0 = ((1.0 + cos_w0) * 0.5) / a0;
    let b1 = -(1.0 + cos_w0) / a0;
    let b2 = b0;
    let a1 = (-2.0 * cos_w0) / a0;
    let a2 = (1.0 - alpha) / a0;
    let mut y = vec![0.0_f64; len];
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    for (i, &x0) in x.iter().enumerate() {
        let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        y[i] = y0;
        x2 = x1;
        x1 = x0;
        y2 = y1;
        y1 = y0;
    }
    y
}

fn synth_dip_ir(
    sr: u32,
    len: usize,
    peak_idx: usize,
    f_hp_hz: f64,
    dip_hz: f64,
    dip_db: f64,
) -> Vec<f64> {
    let hp = synth_hp2_ir(sr, len, peak_idx, f_hp_hz);
    let a_lin = 10.0_f64.powf(dip_db / 40.0);
    let w0 = 2.0 * PI * dip_hz / f64::from(sr);
    let alpha = w0.sin() / (2.0 * 2.0);
    let c = w0.cos();
    let a0 = 1.0 + alpha / a_lin;
    let b0 = (1.0 + alpha * a_lin) / a0;
    let b1 = -2.0 * c / a0;
    let b2 = (1.0 - alpha * a_lin) / a0;
    let a1 = b1;
    let a2 = (1.0 - alpha / a_lin) / a0;
    let mut y = vec![0.0_f64; len];
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    for (i, &x0) in hp.iter().enumerate() {
        let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        y[i] = y0;
        x2 = x1;
        x1 = x0;
        y2 = y1;
        y1 = y0;
    }
    y
}

fn make_meas(label: &str, ch: Channel, sr: u32, ir: Vec<f64>) -> Measurement {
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
fn lf_room_gain_no_subcorner_boost_with_config_corner() {
    let set = synth_room_set(5, Scenario::Modes);
    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 1 << 17;
    cfg.target.speaker_lf_corner_hz = Some(42.0);

    let design = design_stereo_filters(&set, &cfg).expect("design with config corner");
    assert_eq!(
        design.inspection.left_target.lf_corner_source,
        LfCornerSource::Config
    );
    assert_eq!(
        design.inspection.right_target.lf_corner_source,
        LfCornerSource::Config
    );
    assert!((design.inspection.left_target.lf_rolloff_hz - 42.0).abs() < 1e-9);
    assert!((design.inspection.right_target.lf_rolloff_hz - 42.0).abs() < 1e-9);

    let grid = &design.inspection.grid;
    for (side, corr) in [
        ("L", &design.left_correction),
        ("R", &design.right_correction),
    ] {
        for (&f, &g) in grid.freqs_hz.iter().zip(corr.correction_db.iter()) {
            if f <= 42.0 {
                assert!(
                    g <= 1e-9,
                    "{side} expected <= 0 dB correction at {f:.1} Hz (<= 42 Hz corner), got {g:+.3} dB"
                );
            }
        }
    }

    let real_l = realized_response_db_on_grid(
        &design.filter_352800.left,
        design.filter_352800.sample_rate_hz,
        &grid.freqs_hz,
    )
    .expect("realized L");
    let real_r = realized_response_db_on_grid(
        &design.filter_352800.right,
        design.filter_352800.sample_rate_hz,
        &grid.freqs_hz,
    )
    .expect("realized R");
    for (side, real) in [("L", &real_l), ("R", &real_r)] {
        for (&f, &g) in grid.freqs_hz.iter().zip(real.iter()) {
            if f <= 42.0 {
                assert!(
                    g <= 0.1,
                    "{side} realized 352.8 kHz FIR boost at {f:.1} Hz = {g:+.3} dB (> 0.1 dB)"
                );
            }
        }
    }

    let crit = evaluate_criteria(&design, &cfg).expect("criteria");
    assert!(
        crit.checks.iter().find(|c| c.id == "C3").unwrap().passed,
        "C3 should pass with speaker_lf_corner_hz=42: {:?}",
        crit.checks
    );
}

#[test]
fn lf_room_gain_hp_fit_fallback_blocks_23hz_boost_without_config() {
    let set = synth_room_set(5, Scenario::Modes);
    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 1 << 17;

    let design = design_stereo_filters(&set, &cfg).expect("design with default HP-fit fallback");
    for (side, target, corr) in [
        ("L", &design.inspection.left_target, &design.left_correction),
        (
            "R",
            &design.inspection.right_target,
            &design.right_correction,
        ),
    ] {
        assert_eq!(
            target.lf_corner_source,
            LfCornerSource::FittedHpModel,
            "{side} expected FittedHpModel when room gain hides -6 dB crossing"
        );
        assert!(
            target.lf_rolloff_hz > 25.0 && target.lf_rolloff_hz < 35.0,
            "{side} expected fitted -6 dB corner in (25, 35) Hz, got {:.1} Hz",
            target.lf_rolloff_hz
        );
        for (&f, &g) in design
            .inspection
            .grid
            .freqs_hz
            .iter()
            .zip(corr.correction_db.iter())
        {
            if f <= 25.0 {
                assert!(
                    g <= 1e-9,
                    "{side} unexpected sub-25 Hz boost at {f:.1} Hz: {g:+.3} dB"
                );
            }
        }
    }
}

#[test]
fn lf_config_corner_overrides_open_baffle_lowering() {
    let sr = 48_000u32;
    let mut imp = vec![0.0_f64; 16_384];
    imp[512] = 1.0;
    let base_l = apply_lr4_allpass(sr, 190.0, &apply_lr4_allpass(sr, 2_400.0, &imp));
    let base_r = apply_lr4_allpass(sr, 2_400.0, &imp);

    // 1st-order dipole high-pass on Left (85 Hz) + 2nd-order 55 Hz HP on Right.
    let rc = 1.0 / (2.0 * PI * 85.0);
    let dt = 1.0 / f64::from(sr);
    let alpha = rc / (rc + dt);
    let mut ir_l = vec![0.0_f64; base_l.len()];
    let (mut x_prev, mut y_prev) = (0.0, 0.0);
    for (i, &x) in base_l.iter().enumerate() {
        let y = alpha * (y_prev + x - x_prev);
        ir_l[i] = y;
        x_prev = x;
        y_prev = y;
    }
    let ir_r = synth_hp2_ir(sr, 16_384, 512, 55.0);
    let _ = base_r;

    let set = MeasurementSet {
        left: vec![make_meas("L_ob_3way", Channel::Left, sr, ir_l)],
        right: vec![make_meas("R_2way", Channel::Right, sr, ir_r)],
        unassigned: vec![],
    };
    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 1 << 17;
    cfg.target.open_baffle_3way_eq = true;
    cfg.target.open_baffle_lf_floor_hz = 30.0;
    cfg.target.speaker_lf_corner_hz = Some(45.0);

    let design = design_stereo_filters(&set, &cfg).expect("design");
    assert_eq!(
        design.inspection.left_target.lf_corner_source,
        LfCornerSource::Config
    );
    assert!((design.inspection.left_target.lf_rolloff_hz - 45.0).abs() < 1e-9);
    assert_eq!(
        design.inspection.right_target.lf_corner_source,
        LfCornerSource::Config
    );
    assert!((design.inspection.right_target.lf_rolloff_hz - 45.0).abs() < 1e-9);
}

#[test]
fn lf_boost_ramp_is_raised_cosine_0_to_half_oct() {
    let corner_hz = 40.0;
    let freqs = vec![
        20.0,
        40.0,
        40.0 * 2.0_f64.powf(0.25),
        40.0 * 2.0_f64.powf(0.5),
        80.0,
    ];
    let bass = BassAnalysis {
        midband_ref_db: 75.0,
        lf_rolloff_hz: corner_hz,
        lf_f0_hz: None,
        lf_q: std::f64::consts::FRAC_1_SQRT_2,
        lf_corner_source: LfCornerSource::Config,
        primary_resonance: None,
        resonances: Vec::new(),
        sub_100_resonances: Vec::new(),
        sub_50_resonance: None,
        sub_100_pair: None,
    };
    let target = build_adaptive_target(
        &freqs,
        &bass,
        None,
        None,
        &AdaptiveTargetConfig::default(),
        &PenaltyConfig::default(),
        6.0,
    )
    .expect("target");

    assert_eq!(target.max_boost_cap_db[0], 0.0);
    assert_eq!(target.max_boost_cap_db[1], 0.0);
    assert!((target.max_boost_cap_db[2] - 3.0).abs() < 1e-9);
    assert!((target.max_boost_cap_db[3] - 6.0).abs() < 1e-9);
    assert!((target.max_boost_cap_db[4] - 6.0).abs() < 1e-9);
}

#[test]
fn subsonic_hpf_4th_order_protects_subcorner_and_preserves_ultrasonic_unity() {
    let sr = 48_000u32;
    let ir_l = synth_dip_ir(sr, 16_384, 512, 35.0, 60.0, -5.0);
    let ir_r = synth_dip_ir(sr, 16_384, 512, 35.0, 60.0, -5.0);
    let set = MeasurementSet {
        left: vec![make_meas("L_dip", Channel::Left, sr, ir_l)],
        right: vec![make_meas("R_dip", Channel::Right, sr, ir_r)],
        unassigned: vec![],
    };

    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 1 << 17;
    cfg.target.anchor_mode = TargetAnchorMode::Midband;
    cfg.target.speaker_lf_corner_hz = Some(42.0);
    cfg.target.subsonic_hpf_enabled = true;

    let design = design_stereo_filters(&set, &cfg).expect("subsonic HPF design");
    let f_sub = design
        .left_correction
        .subsonic_hpf_hz
        .expect("subsonic HPF active");
    assert!(
        (f_sub - 29.4).abs() < 1e-9,
        "expected 0.7 * 42.0 = 29.4 Hz, got {f_sub}"
    );
    assert!(
        (subsonic_hpf4_db(29.4, 29.4) - (-3.0103)).abs() < 0.01,
        "expected -3.01 dB at HP4 corner"
    );

    // Realized FIR response must roll off smoothly below 20 Hz without bouncing back to 0 dB at DC.
    let sub_freqs = [10.0, 15.0, 20.0, 29.4];
    let real_sub = realized_response_db_on_grid(
        &design.filter_352800.left,
        design.filter_352800.sample_rate_hz,
        &sub_freqs,
    )
    .expect("realized subsonic response");
    assert!(
        real_sub[0] < real_sub[1] && real_sub[1] < real_sub[2] && real_sub[2] < real_sub[3],
        "expected monotonic sub-20 Hz rolloff in synthesized FIR, got {real_sub:?}"
    );
    assert!(
        real_sub[0] < -20.0,
        "expected strong subsonic attenuation at 10 Hz, got {:.2} dB",
        real_sub[0]
    );

    let crit = evaluate_criteria(&design, &cfg).expect("criteria");
    assert!(
        crit.checks.iter().find(|c| c.id == "C7").unwrap().passed,
        "C7 ultrasonic unity & truncation must pass with subsonic HPF: {:?}",
        crit.checks
    );

    // Vented enclosure port_tuning_hz floors subsonic HPF cutoff to >= port_tuning_hz.
    cfg.target.port_tuning_hz = Some(35.0);
    let vented_design = design_stereo_filters(&set, &cfg).expect("vented subsonic HPF design");
    assert_eq!(vented_design.left_correction.subsonic_hpf_hz, Some(35.0));
}

#[test]
fn config_validates_lf_corner_and_subsonic_bounds() {
    let mut cfg = RoomfirConfig::default();
    cfg.target.speaker_lf_corner_hz = Some(42.0);
    cfg.target.port_tuning_hz = Some(32.0);
    cfg.target.subsonic_hpf_enabled = true;
    cfg.target.subsonic_hpf_hz = Some(28.0);
    let toml_str = cfg.to_toml_string().expect("serialize");
    let parsed = RoomfirConfig::from_toml_str(&toml_str).expect("roundtrip");
    assert_eq!(parsed, cfg);

    assert!(RoomfirConfig::from_toml_str("[target]\nspeaker_lf_corner_hz = 10.0\n").is_err());
    assert!(RoomfirConfig::from_toml_str("[target]\nspeaker_lf_corner_hz = 250.0\n").is_err());
    assert!(RoomfirConfig::from_toml_str("[target]\nport_tuning_hz = 10.0\n").is_err());
    assert!(RoomfirConfig::from_toml_str("[target]\nport_tuning_hz = 150.0\n").is_err());
    assert!(RoomfirConfig::from_toml_str("[target]\nsubsonic_hpf_hz = 5.0\n").is_err());
    assert!(RoomfirConfig::from_toml_str("[target]\nsubsonic_hpf_hz = 120.0\n").is_err());

    let mut nan_cfg = RoomfirConfig::default();
    nan_cfg.target.speaker_lf_corner_hz = Some(f64::NAN);
    assert!(nan_cfg.validate().is_err());
    nan_cfg.target.speaker_lf_corner_hz = None;
    nan_cfg.target.port_tuning_hz = Some(f64::INFINITY);
    assert!(nan_cfg.validate().is_err());
    nan_cfg.target.port_tuning_hz = None;
    nan_cfg.target.subsonic_hpf_hz = Some(f64::NEG_INFINITY);
    assert!(nan_cfg.validate().is_err());

    // Ensure Grid helper stays linked/used cleanly.
    let _ = LogFreqGrid::standard_audio();
}

#[test]
fn lf_hp2_fit_returns_minus6_db_corner_not_minus3_db() {
    use roomfir_core::analysis::resonance::{
        ResonanceConfig, estimate_lf_corner_with_f0_and_source,
    };
    use roomfir_core::target::curves::base_psychoacoustic_curve;

    let grid = LogFreqGrid::standard_audio();
    let midband_ref_db = 80.0_f64;
    let room_gain_db = 3.5_f64;
    let true_fc_hz = 45.0_f64; // 2nd-order Butterworth -3.01 dB point
    let expected_f6_hz = true_fc_hz / 3.0_f64.powf(0.25); // ~34.19 Hz (-6.02 dB point)

    // Synthesize exact HP2(fc=45 Hz) + smooth +3.5 dB room gain below 180 Hz so `room_gain_masked`
    // activates `LfCornerSource::FittedHpModel` and the bottom edge follows `ref - 10*log10(1+(fc/f)^4)`.
    let mag_db: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| {
            let hp2_db = -10.0 * (1.0 + (true_fc_hz / f).powi(4)).log10();
            let shelf_u = ((f.log2() - 180.0_f64.log2()) / (260.0_f64.log2() - 180.0_f64.log2()))
                .clamp(0.0, 1.0);
            let gain = room_gain_db * 0.5 * (1.0 + (PI * shelf_u).cos());
            midband_ref_db + gain + hp2_db
        })
        .collect();

    let (lf_rolloff_hz, lf_f0_hz, source) = estimate_lf_corner_with_f0_and_source(
        &grid.freqs_hz,
        &mag_db,
        midband_ref_db,
        &ResonanceConfig::default(),
    )
    .expect("estimate_lf_corner_with_f0_and_source");

    assert_eq!(
        source,
        LfCornerSource::FittedHpModel,
        "expected FittedHpModel under +3.5 dB room gain"
    );
    assert!(
        (lf_rolloff_hz - expected_f6_hz).abs() <= 1.5,
        "FittedHpModel must return -6 dB corner (~{expected_f6_hz:.2} Hz), not -3 dB fc ({true_fc_hz:.1} Hz); got {lf_rolloff_hz:.2} Hz"
    );
    assert!(
        lf_f0_hz.is_some_and(|f0| (f0 - true_fc_hz).abs() <= 1.5),
        "FittedHpModel must also return f0 ≈ {true_fc_hz:.1} Hz for excursion capping, got {lf_f0_hz:?}"
    );

    // Downstream target curve multiplies `lf_rolloff_hz` by 3^(1/4), so at `true_fc_hz`
    // (with bass_bump_db = 0) the target must sit near -3.01 dB, NOT -6.02 dB.
    let target_cfg = AdaptiveTargetConfig {
        bass_bump_db: 0.0,
        respect_lf_rolloff: true,
        ..AdaptiveTargetConfig::default()
    };
    let target =
        base_psychoacoustic_curve(&grid.freqs_hz, midband_ref_db, lf_rolloff_hz, &target_cfg);
    let idx_fc = grid
        .freqs_hz
        .partition_point(|&f| f < true_fc_hz)
        .min(grid.freqs_hz.len() - 1);
    let drop_at_fc = target[idx_fc] - midband_ref_db;
    assert!(
        (drop_at_fc - (-3.01)).abs() <= 0.6,
        "target drop at true F3 ({true_fc_hz:.1} Hz) should be ~-3.0 dB, got {drop_at_fc:+.2} dB"
    );
}
