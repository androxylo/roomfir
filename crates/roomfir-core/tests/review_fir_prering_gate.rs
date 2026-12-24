// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Tests for `FIR-9`: full-window per-1/3-octave pre-ringing gate replacing truncated broadband C5.

mod common;

use std::f64::consts::PI;

use common::{Scenario, synth_room_set};
use roomfir_core::analysis::find_direct_arrival;
use roomfir_core::config::{RoomfirConfig, TargetAnchorMode};
use roomfir_core::design::design_stereo_filters;
use roomfir_core::io::{CalibrationState, Channel, Measurement, MeasurementSet};
use roomfir_core::report::criteria::{evaluate_criteria, evaluate_prering_gate, prering_mask_db};

fn synth_lr4_allpass_ir(sr: u32, f_xo_hz: f64, len: usize, lead: usize) -> Vec<f64> {
    let w0 = 2.0 * PI * f_xo_hz / f64::from(sr);
    let q = std::f64::consts::FRAC_1_SQRT_2;
    let alpha = w0.sin() / (2.0 * q);
    let cos_w0 = w0.cos();

    let a0 = 1.0 + alpha;
    let b0 = (1.0 - alpha) / a0;
    let b1 = (-2.0 * cos_w0) / a0;
    let b2 = (1.0 + alpha) / a0;
    let a1 = (-2.0 * cos_w0) / a0;
    let a2 = (1.0 - alpha) / a0;

    let mut ir = vec![0.0_f64; len];
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    for (n, slot) in ir[lead..].iter_mut().enumerate() {
        let x0 = if n == 0 { 1.0 } else { 0.0 };
        let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        *slot = y0;
        x2 = x1;
        x1 = x0;
        y2 = y1;
        y1 = y0;
    }
    ir
}

fn make_lr4_set(sr: u32, f_xo_hz: f64) -> MeasurementSet {
    let ir = synth_lr4_allpass_ir(sr, f_xo_hz, 8_192, 512);
    let arr = find_direct_arrival(&ir, None).expect("arrival");
    let make_m = |label: &str, ch: Channel| Measurement {
        label: label.to_string(),
        channel: Some(ch),
        sample_rate_hz: Some(sr),
        ir: Some(ir.clone()),
        ir_peak_index: Some(arr.peak_index),
        ir_start_time_s: 0.0,
        used_timing_ref: true,
        timing_offset_s: 0.0,
        uses_embedded_cal: true,
        cal_state: CalibrationState::Embedded,
        applied_cal: None,
        spl_offset_db: 0.0,
        output_name: None,
        input_source_name: None,
        active_profile_hash: None,
        mic_angle_deg: Some(90.0),
        position_label: Some("main".to_string()),
        position_m: None,
        fr: None,
        distortion: None,
    };
    MeasurementSet {
        left: vec![make_m("L", Channel::Left)],
        right: vec![make_m("R", Channel::Right)],
        unassigned: vec![],
    }
}

#[test]
fn prering_gate_full_window() {
    // 1. Verify backward-masking limit anchors: 20 dB @ -1 ms, 40 dB @ -5 ms.
    assert!((prering_mask_db(0.0) - 0.0).abs() < 1e-12);
    assert!((prering_mask_db(0.25) - 0.0).abs() < 1e-12);
    assert!((prering_mask_db(1.0) - 20.0).abs() < 1e-12);
    assert!((prering_mask_db(5.0) - 40.0).abs() < 1e-12);
    assert!((prering_mask_db(10.0) - 40.0).abs() < 1e-12);

    // 2. Direct mask boundary checks on evaluate_prering_gate.
    let sr = 48_000u32;
    let onset = (0.008 * f64::from(sr)).round() as usize;
    let mut pure = vec![0.0_f64; 8_192];
    pure[onset] = 1.0;
    let r_pure = evaluate_prering_gate(&pure, sr, onset);
    assert!(r_pure.passed, "pure causal impulse must pass: {r_pure:?}");
    assert!(
        r_pure.worst_rel_db <= -250.0,
        "pure causal impulse should have <= -250 dB pre-energy, got {r_pure:?}"
    );

    let check_echo = |pre_ms: f64, level_db: f64| {
        let mut ir = pure.clone();
        let off = (pre_ms * 1e-3 * f64::from(sr)).round() as usize;
        ir[onset - off] = 10.0_f64.powf(level_db / 20.0);
        evaluate_prering_gate(&ir, sr, onset)
    };
    let r_1ms_pass = check_echo(1.0, -26.0);
    assert!(
        r_1ms_pass.passed && r_1ms_pass.worst_excess_db < -4.0,
        "-26 dB @ -1 ms should pass cleanly: {r_1ms_pass:?}"
    );
    let r_1ms_fail = check_echo(1.0, -15.0);
    assert!(
        !r_1ms_fail.passed && r_1ms_fail.worst_excess_db > 4.0,
        "-15 dB @ -1 ms should fail cleanly: {r_1ms_fail:?}"
    );
    let r_5ms_fail = check_echo(5.0, -34.0);
    assert!(
        !r_5ms_fail.passed && r_5ms_fail.worst_excess_db > 4.0,
        "-34 dB @ -5 ms should fail cleanly: {r_5ms_fail:?}"
    );
    let r_5ms_pass = check_echo(5.0, -46.0);
    assert!(
        r_5ms_pass.passed && r_5ms_pass.worst_excess_db < -4.0,
        "-46 dB @ -5 ms should pass cleanly: {r_5ms_pass:?}"
    );

    // 3. Crossover-phase-linearized design with 8 ms bulk delay (where legacy C5 skipped the last
    //    2 ms right before onset!).
    let set = make_lr4_set(sr, 2_500.0);
    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 65_536;
    cfg.design.corr_min_hz = 40.0;
    cfg.design.crossover_phase_linearize = true;
    cfg.design.crossover_phase_strength = 0.9;
    cfg.design.crossover_phase_bulk_delay_ms = 8.0;
    cfg.target.bass_bump_db = 0.0;
    cfg.target.respect_lf_rolloff = false;
    cfg.target.anchor_mode = TargetAnchorMode::Midband;

    let design = design_stereo_filters(&set, &cfg).expect("design");
    let clean = evaluate_criteria(&design, &cfg).expect("clean criteria");
    let clean_c5 = clean.checks.iter().find(|c| c.id == "C5").expect("C5");
    let clean_gate = clean.c5_prering_gate.as_ref().expect("c5_prering_gate");
    assert!(
        clean.all_passed && clean_c5.passed,
        "clean LR4 design must pass C5: {clean_c5:?}"
    );
    assert_eq!(clean_gate.seats_evaluated, 2);
    assert!(
        clean_gate.worst_excess_db <= 0.0,
        "clean gate: {clean_gate:?}"
    );

    // Inject a -14.9 dB (+0.18) pre-echo 1.0 ms before onset into 384 kHz Left (inside the old
    // excluded 2 ms tail of the 8 ms bulk window).
    let mut mutated_384 = design.clone();
    let onset_384_l = mutated_384.filter_384000.folded_delay_samples.0.round() as usize;
    let pre_1ms_384 = (0.001 * 384_000.0_f64).round() as usize;
    mutated_384.filter_384000.left[onset_384_l - pre_1ms_384] += 0.18;

    let direct_r = evaluate_prering_gate(&mutated_384.filter_384000.left, 384_000, onset_384_l);
    assert!(
        !direct_r.passed
            && direct_r.worst_excess_db > 3.0
            && (direct_r.worst_time_ms - (-1.0)).abs() < 0.25,
        "direct FIR pre-ringing gate must catch -1 ms pre-echo: {direct_r:?}"
    );

    let crit_384 = evaluate_criteria(&mutated_384, &cfg).expect("mutated 384 criteria");
    let c5_384 = crit_384.checks.iter().find(|c| c.id == "C5").expect("C5");
    let gate_384 = crit_384.c5_prering_gate.as_ref().expect("gate");
    assert!(
        !c5_384.passed && !crit_384.all_passed,
        "C5 must fail on 384 kHz -1 ms pre-echo: {c5_384:?}"
    );
    assert!(
        gate_384.seat_conv_worst_excess_db.unwrap_or(-1.0) > 0.0,
        "seat convolution must also catch 384 kHz -1 ms pre-echo: {gate_384:?}"
    );

    // Inject -14.9 dB (+0.18) pre-echo ONLY into 352.8 kHz Right (leaving 384 kHz clean).
    let mut mutated_352 = design;
    let onset_352_r = mutated_352.filter_352800.folded_delay_samples.1.round() as usize;
    let pre_1ms_352 = (0.001 * 352_800.0_f64).round() as usize;
    mutated_352.filter_352800.right[onset_352_r - pre_1ms_352] += 0.18;

    let crit_352 = evaluate_criteria(&mutated_352, &cfg).expect("mutated 352 criteria");
    let c5_352 = crit_352.checks.iter().find(|c| c.id == "C5").expect("C5");
    assert!(
        !c5_352.passed && !crit_352.all_passed,
        "C5 must fail when ONLY 352.8 kHz Right carries a -1 ms pre-echo: {c5_352:?}"
    );
}

#[test]
fn prering_gate_narrowband_burst_and_multi_seat_rooms() {
    // 1. Narrowband 2.5 kHz burst at -1.0 ms with low broadband energy fails per-band gate.
    let sr = 48_000u32;
    let fs = f64::from(sr);
    let len = 8_192usize;
    let onset = (0.008 * fs).round() as usize;
    let center = onset - (0.001 * fs).round() as usize;
    let fc_burst = 2_500.0;
    let half_dur_s = 1.5 / fc_burst;

    let mut burst = vec![0.0_f64; len];
    let mut spec_re = 0.0_f64;
    let mut spec_im = 0.0_f64;
    for (n, slot) in burst.iter_mut().enumerate() {
        let dt = ((n as isize) - (center as isize)) as f64 / fs;
        if dt.abs() < half_dur_s {
            let w = 0.5 * (1.0 + (PI * dt / half_dur_s).cos());
            let s = w * (2.0 * PI * fc_burst * dt).cos();
            *slot = s;
            let ang = -2.0 * PI * fc_burst * (n as f64) / fs;
            spec_re += s * ang.cos();
            spec_im += s * ang.sin();
        }
    }
    let spec_mag = (spec_re * spec_re + spec_im * spec_im).sqrt().max(1e-12);
    let target_scale = 10.0_f64.powf(-8.0 / 20.0) / spec_mag;
    let mut ir = vec![0.0_f64; len];
    ir[onset] = 1.0;
    for i in 0..len {
        ir[i] += burst[i] * target_scale;
    }

    let r_burst = evaluate_prering_gate(&ir, sr, onset);
    assert!(
        !r_burst.passed,
        "narrowband 2.5 kHz pre-echo burst must fail per-band gate: {r_burst:?}"
    );
    assert!(
        (1_600.0..=4_000.0).contains(&r_burst.worst_band_hz),
        "expected worst band near 2.5 kHz, got {r_burst:?}"
    );

    // 2. Multi-seat synthetic rooms (Modes and Dips, 5 L + 5 R = 10 seats) pass C5 cleanly.
    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 65_536;
    for scenario in [Scenario::Modes, Scenario::Dips] {
        let set = synth_room_set(5, scenario);
        let design = design_stereo_filters(&set, &cfg).expect("synthetic room design");
        let crit = evaluate_criteria(&design, &cfg).expect("criteria");
        let c5 = crit.checks.iter().find(|c| c.id == "C5").expect("C5");
        let gate = crit.c5_prering_gate.as_ref().expect("c5_prering_gate");
        assert!(c5.passed, "{scenario:?} must pass C5: {c5:?}");
        assert_eq!(
            gate.seats_evaluated, 10,
            "{scenario:?} must evaluate all 10 seats"
        );
        assert!(
            gate.fir_worst_excess_db < -100.0,
            "{scenario:?} min-phase FIR should have < -100 dB excess: {gate:?}"
        );
        assert!(
            gate.seat_conv_worst_excess_db.unwrap_or(1.0) <= 0.0,
            "{scenario:?} seat conv must pass: {gate:?}"
        );

        // NaN injected into a FIR tap must fail C5.
        if scenario == Scenario::Modes {
            let mut nan_design = design;
            nan_design.filter_384000.left[100] = f64::NAN;
            let nan_crit = evaluate_criteria(&nan_design, &cfg).expect("nan criteria");
            let nan_c5 = nan_crit.checks.iter().find(|c| c.id == "C5").expect("C5");
            assert!(
                !nan_c5.passed && !nan_crit.all_passed,
                "NaN FIR tap must fail C5: {nan_c5:?}"
            );
        }
    }
}
