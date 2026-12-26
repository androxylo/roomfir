// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! TDD tests for direct-sound acoustic phase analysis, crossover frequency detection, and smooth
//! bandwidth-limited crossover all-pass phase linearization.

mod support;

use std::f64::consts::PI;

use roomfir_core::analysis::phase::{
    CrossoverPhaseConfig, SpeakerTopology, analyze_direct_phase, build_crossover_phase_correction,
};
use roomfir_core::analysis::{LogFreqGrid, find_direct_arrival};
use roomfir_core::config::{RoomfirConfig, TargetAnchorMode};
use roomfir_core::design::design_stereo_filters;
use roomfir_core::io::{CalibrationState, Channel, Measurement, MeasurementSet};
use roomfir_core::report::criteria::evaluate_criteria;

/// Synthesize a classic 2-way Linkwitz-Riley 4th-order (LR4) all-pass crossover impulse response:
/// exact unity magnitude everywhere, smooth 360° phase rotation centered at `f_xo`, and a crisp
/// positive excess group delay peak right at `f_xo` (`tau_peak = sqrt(2) / (pi * f_xo)`).
fn synth_lr4_allpass_ir(sr: u32, f_xo_hz: f64, len: usize, lead: usize) -> Vec<f64> {
    // 2nd-order digital all-pass with Q = 1/sqrt(2) (exact LR4 sum = LP4 + HP4!).
    let w0 = 2.0 * PI * f_xo_hz / f64::from(sr);
    let q = std::f64::consts::FRAC_1_SQRT_2;
    let alpha = w0.sin() / (2.0 * q);
    let cos_w0 = w0.cos();

    let b0 = 1.0 - alpha;
    let b1 = -2.0 * cos_w0;
    let b2 = 1.0 + alpha;
    let a0 = 1.0 + alpha;
    let a1 = -2.0 * cos_w0;
    let a2 = 1.0 - alpha;
    let (b0, b1, b2, a1, a2) = (b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0);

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

#[test]
fn detects_2500hz_lr4_crossover_and_linearizes_excess_group_delay_smoothly() {
    let sr = 48_000u32;
    let f_xo_true = 2_500.0;
    let ir = synth_lr4_allpass_ir(sr, f_xo_true, 8_192, 512);
    let grid = LogFreqGrid::standard_audio();
    let arr = find_direct_arrival(&ir, None).expect("arrival");

    let phase = analyze_direct_phase(&ir, sr, arr, &grid).expect("phase analysis");
    let detected = phase
        .detected_crossover_hz
        .expect("should detect LR4 crossover frequency");
    assert!(
        (detected - f_xo_true).abs() / f_xo_true < 0.20,
        "detected crossover {detected:.1} Hz too far from true {f_xo_true:.1} Hz (gd={:?})",
        phase.crossover_excess_gd_ms
    );
    let peak_gd = phase.crossover_excess_gd_ms.unwrap();
    // Theoretical LR4 peak excess GD at 2500 Hz is sqrt(2)/(pi*2500) = 0.180 ms (smoothed ~0.14-0.20 ms).
    assert!(
        peak_gd > 0.10 && peak_gd < 0.35,
        "unexpected LR4 peak excess GD {peak_gd:.3} ms"
    );

    // Build smooth crossover phase correction and verify it keeps ultrasonic phase strictly 0.
    let xo_cfg = CrossoverPhaseConfig {
        crossover_hz: detected,
        window_oct: 2.5,
        strength: 0.9,
        bulk_delay_s: 0.004,
        max_corr_hz: 18_000.0,
        min_coherence: 0.8,
        audibility_gate: false,
        window_cycles: 5.0,
    };
    let pc = build_crossover_phase_correction(&phase, &xo_cfg).expect("phase corr");
    assert!(
        pc.last().unwrap().abs() < 1e-9,
        "ultrasonic phase corr must be 0"
    );

    // End-to-end design with crossover_phase_linearize = true: must pass C1-C7 and reduce excess GD!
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
    let set = MeasurementSet {
        left: vec![make_m("L", Channel::Left)],
        right: vec![make_m("R", Channel::Right)],
        unassigned: vec![],
    };

    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 65_536;
    cfg.design.corr_min_hz = 40.0;
    cfg.design.crossover_phase_linearize = true;
    cfg.design.crossover_phase_strength = 0.9;
    cfg.design.crossover_phase_audibility_gate = false;
    cfg.target.bass_bump_db = 0.0;
    cfg.target.respect_lf_rolloff = false;
    cfg.target.anchor_mode = TargetAnchorMode::Midband;

    let design = design_stereo_filters(&set, &cfg).expect("design with crossover phase");
    assert!(design.inspection.detected_crossover_hz.is_some());
    let criteria = evaluate_criteria(&design, &cfg).expect("criteria");
    assert!(
        criteria.all_passed,
        "crossover-phase-linearized FIR must pass C1-C7: {:?}",
        criteria.checks
    );
    assert!(
        criteria.c7_ultrasonic_max_dev_384000_db < 0.01,
        "C7 ultrasonic dev={:.4} dB",
        criteria.c7_ultrasonic_max_dev_384000_db
    );

    // Convolve synthetic LR4 speaker IR with downsampled 384k->48k FIR and confirm excess GD drops > 60%!
    let fir_48k =
        roomfir_core::measure::session::resample_fft_exact(&design.filter_384000.left, 384_000, sr)
            .expect("resample fir");
    // Direct linear convolution (truncated to 4096 around peak).
    let mut conv = vec![0.0_f64; ir.len() + 2048];
    let f_len = fir_48k.len().min(2048);
    for i in 0..ir.len() {
        let a = ir[i];
        if a == 0.0 {
            continue;
        }
        for j in 0..f_len {
            conv[i + j] += a * fir_48k[j];
        }
    }
    let arr_after = find_direct_arrival(&conv, None).expect("after arrival");
    let phase_after = analyze_direct_phase(&conv, sr, arr_after, &grid).expect("after phase");
    let idx_xo = grid.nearest_index(f_xo_true);
    let gd_before = phase.excess_gd_ms[idx_xo].abs();
    let gd_after = phase_after.excess_gd_ms[idx_xo].abs();
    assert!(
        gd_after < gd_before * 0.40,
        "expected > 60% excess GD reduction at 2500 Hz (before={gd_before:.3} ms, after={gd_after:.3} ms)"
    );
}

/// Apply an LR4 all-pass biquad at `f_xo_hz` in-place to an existing IR (cascades cleanly for 3-way!).
fn apply_lr4_allpass(sr: u32, f_xo_hz: f64, input: &[f64]) -> Vec<f64> {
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

    let mut out = vec![0.0_f64; input.len()];
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    for (i, &x0) in input.iter().enumerate() {
        let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        out[i] = y0;
        x2 = x1;
        x1 = x0;
        y2 = y1;
        y1 = y0;
    }
    out
}

#[test]
fn asymmetric_three_way_left_and_two_way_right_topology_detected_and_linearized() {
    let sr = 48_000u32;
    // Right = 2-way (2,400 Hz LR4 crossover).
    // Left  = 3-way (500 Hz LR4 low/mid crossover + 2,400 Hz LR4 mid/high crossover).
    let ir_r = synth_lr4_allpass_ir(sr, 2_400.0, 16_384, 512);
    let ir_l = apply_lr4_allpass(sr, 500.0, &ir_r);

    let make_m = |label: &str, ch: Channel, ir: Vec<f64>| {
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
            spl_offset_db: 0.0,
            output_name: None,
            input_source_name: None,
            active_profile_hash: None,
            mic_angle_deg: Some(90.0),
            position_label: Some("main".to_string()),
            position_m: None,
            fr: None,
            distortion: None,
        }
    };
    let set = MeasurementSet {
        left: vec![make_m("L_3way", Channel::Left, ir_l.clone())],
        right: vec![make_m("R_2way", Channel::Right, ir_r.clone())],
        unassigned: vec![],
    };

    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 65_536;
    cfg.design.corr_min_hz = 40.0;
    cfg.design.crossover_phase_linearize = true;
    cfg.design.crossover_phase_strength = 0.85;
    cfg.design.crossover_phase_bulk_delay_ms = 8.0;
    cfg.design.crossover_phase_audibility_gate = false;
    cfg.target.bass_bump_db = 0.0;
    cfg.target.respect_lf_rolloff = false;
    cfg.target.anchor_mode = TargetAnchorMode::Midband;

    let design = design_stereo_filters(&set, &cfg).expect("asymmetric 3-way/2-way design");
    let topo_l = &design.inspection.left.phase.as_ref().unwrap().topology;
    let topo_r = &design.inspection.right.phase.as_ref().unwrap().topology;

    match topo_l {
        SpeakerTopology::ThreeWay {
            low_mid_crossover_hz,
            mid_high_crossover_hz,
            ..
        } => {
            assert!(
                (*low_mid_crossover_hz - 500.0).abs() / 500.0 < 0.25,
                "expected Left low/mid XO ~500 Hz, got {low_mid_crossover_hz:.1} Hz"
            );
            assert!(
                (*mid_high_crossover_hz - 2_400.0).abs() / 2_400.0 < 0.25,
                "expected Left mid/high XO ~2400 Hz, got {mid_high_crossover_hz:.1} Hz"
            );
        }
        other => panic!("expected Left speaker to classify as ThreeWay, got {other:?}"),
    }
    match topo_r {
        SpeakerTopology::TwoWay { crossover_hz, .. } => {
            assert!(
                (*crossover_hz - 2_400.0).abs() / 2_400.0 < 0.25,
                "expected Right 2-way XO ~2400 Hz, got {crossover_hz:.1} Hz"
            );
        }
        other => panic!("expected Right speaker to classify as TwoWay, got {other:?}"),
    }

    let criteria = evaluate_criteria(&design, &cfg).expect("criteria");
    assert!(
        criteria.all_passed,
        "asymmetric 3-way/2-way filter must pass C1-C7: {:?}",
        criteria.checks
    );

    // Convolve Left 3-way IR with its FIR and verify BOTH 500 Hz AND 2,400 Hz excess GD drop!
    let grid = LogFreqGrid::standard_audio();
    let fir_l_48k =
        roomfir_core::measure::session::resample_fft_exact(&design.filter_384000.left, 384_000, sr)
            .expect("resample L fir");
    let f_len = fir_l_48k.len().min(4_096);
    let mut conv_l = vec![0.0_f64; ir_l.len() + f_len];
    for (i, &a) in ir_l.iter().enumerate() {
        if a == 0.0 {
            continue;
        }
        for j in 0..f_len {
            conv_l[i + j] += a * fir_l_48k[j];
        }
    }
    let arr_after = find_direct_arrival(&conv_l, None).expect("after L arrival");
    let ph_before = design.inspection.left.phase.as_ref().unwrap();
    let ph_after = analyze_direct_phase(&conv_l, sr, arr_after, &grid).expect("after L phase");

    let i500 = grid.nearest_index(500.0);
    let i2400 = grid.nearest_index(2_400.0);
    assert!(
        ph_after.low_mid_excess_gd_ms[i500].abs()
            < ph_before.low_mid_excess_gd_ms[i500].abs() * 0.65,
        "expected Left 500 Hz low/mid excess GD to drop cleanly (before={:.3} ms, after={:.3} ms)",
        ph_before.low_mid_excess_gd_ms[i500],
        ph_after.low_mid_excess_gd_ms[i500]
    );
    assert!(
        ph_after.excess_gd_ms[i2400].abs() < ph_before.excess_gd_ms[i2400].abs() * 0.50,
        "expected Left 2400 Hz mid/high excess GD to drop cleanly (before={:.3} ms, after={:.3} ms)",
        ph_before.excess_gd_ms[i2400],
        ph_after.excess_gd_ms[i2400]
    );
}

#[test]
fn recursive_self_improving_experiment_reduces_error_on_perturbed_room() {
    use roomfir_core::design::optimize::{OptimizeConfig, run_recursive_optimization};
    use roomfir_core::io::cal::DualMicCalibration;
    use roomfir_core::measure::session::{PlaybackTier, SessionConfig, SimulatedRoomTransceiver};
    use std::sync::atomic::AtomicBool;

    let sr = 48_000u32;
    // Seed IR: Left = 3-way (500 Hz + 2,400 Hz LR4), Right = 2-way (2,400 Hz LR4),
    // with a smooth 65 Hz bass peak (+5 dB) + 500 Hz gentle bump on seed.
    let base_r = synth_lr4_allpass_ir(sr, 2_400.0, 8_192, 512);
    let base_l = apply_lr4_allpass(sr, 500.0, &base_r);

    // Perturbed "real live room" differs slightly from seed: has an extra +3.5 dB resonant peak at
    // 180 Hz on Left and -2.5 dB dip at 260 Hz on Right -> Iteration 0 (open-loop from seed) leaves
    // residual error, while recursive closed-loop Iteration 1-2 measures & eliminates it!
    let add_biquad_peak = |input: &[f64], f0: f64, q: f64, gain_db: f64| -> Vec<f64> {
        let a_lin = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * f0 / f64::from(sr);
        let alpha = w0.sin() / (2.0 * q);
        let cos_w0 = w0.cos();
        let a0 = 1.0 + alpha / a_lin;
        let b0 = (1.0 + alpha * a_lin) / a0;
        let b1 = (-2.0 * cos_w0) / a0;
        let b2 = (1.0 - alpha * a_lin) / a0;
        let a1 = (-2.0 * cos_w0) / a0;
        let a2 = (1.0 - alpha / a_lin) / a0;
        let mut out = vec![0.0_f64; input.len()];
        let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
        for (i, &x0) in input.iter().enumerate() {
            let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
            out[i] = y0;
            x2 = x1;
            x1 = x0;
            y2 = y1;
            y1 = y0;
        }
        out
    };
    let live_room_l = add_biquad_peak(&base_l, 180.0, 2.5, 4.0);
    let live_room_r = add_biquad_peak(&base_r, 260.0, 2.5, -3.5);

    let make_m = |label: &str, ch: Channel, ir: Vec<f64>| {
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
            spl_offset_db: 0.0,
            output_name: None,
            input_source_name: None,
            active_profile_hash: None,
            mic_angle_deg: Some(90.0),
            position_label: Some("main".to_string()),
            position_m: None,
            fr: None,
            distortion: None,
        }
    };
    let seed_set = MeasurementSet {
        left: vec![make_m("L_seed", Channel::Left, base_l)],
        right: vec![make_m("R_seed", Channel::Right, base_r)],
        unassigned: vec![],
    };

    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 32_768;
    cfg.design.corr_min_hz = 40.0;
    cfg.design.max_boost_db = 5.0;
    cfg.design.crossover_phase_linearize = true;
    cfg.design.crossover_phase_strength = 0.85;
    cfg.design.crossover_phase_bulk_delay_ms = 8.0;
    cfg.design.crossover_phase_audibility_gate = false;
    cfg.target.bass_bump_db = 0.0;
    cfg.target.respect_lf_rolloff = false;
    cfg.target.anchor_mode = TargetAnchorMode::Midband;
    cfg.verify.sweep_duration_s = 1.0;
    cfg.verify.sweep_start_hz = 40.0;

    let opt_cfg = OptimizeConfig {
        max_iterations: 3,
        mag_damping: 0.60,
        phase_damping: 0.45,
        max_residual_trim_db: 3.5,
        min_score_improvement: 0.01,
    };
    let sess_cfg = SessionConfig {
        verify: cfg.verify.clone(),
        mic_angle_deg: 90.0,
        position_label: "sim".to_string(),
        position_m: None,
        campaign_pass_offset: 0,
        campaign_total_passes: None,
        active_profile_hash: None,
        playback_gain_db: -3.0,
        tail_s: 0.25,
        playback_tier: PlaybackTier::TierAFilterIsolation,
        reject_clipped_capture: true,
    };
    let mut sim = SimulatedRoomTransceiver::new(sr, live_room_l, live_room_r);
    let stop = AtomicBool::new(false);

    let res = run_recursive_optimization(
        &seed_set,
        &mut sim,
        384_000,
        &DualMicCalibration::default(),
        &cfg,
        &opt_cfg,
        &sess_cfg,
        &stop,
    )
    .expect("recursive optimization");

    assert!(
        matches!(res.left_topology, Some(SpeakerTopology::ThreeWay { .. })),
        "expected Left detected as 3-way, got {:?}",
        res.left_topology
    );
    assert!(
        matches!(res.right_topology, Some(SpeakerTopology::TwoWay { .. })),
        "expected Right detected as 2-way, got {:?}",
        res.right_topology
    );
    assert!(
        res.iterations.len() >= 2,
        "expected >= 2 iterations, got {}",
        res.iterations.len()
    );
    let iter0 = &res.iterations[0];
    let best = &res.iterations[res.best_iteration];
    assert!(
        res.best_iteration > 0 && best.score < iter0.score * 0.70,
        "recursive self-improvement must strictly reduce score (iter0={:.3} [mag L={:.2}, R={:.2}], best[{}]={:.3} [mag L={:.2}, R={:.2}])",
        iter0.score,
        iter0.mag_rms_err_l_db,
        iter0.mag_rms_err_r_db,
        res.best_iteration,
        best.score,
        best.mag_rms_err_l_db,
        best.mag_rms_err_r_db
    );
    assert!(
        res.best_design.filter_384000.ultrasonic_max_dev_db < 0.01,
        "refined filter must preserve C7 ultrasonic unity, got {:.4} dB",
        res.best_design.filter_384000.ultrasonic_max_dev_db
    );
}

#[test]
fn open_baffle_three_way_left_detected_and_40hz_dipole_boost_unlocked_while_right_2way_protected() {
    let sr = 48_000u32;
    // Construct realistic asymmetric DIY pair matching RS225-8 OB + W6-2313 (L) vs W6-2313 2-way (R):
    // - Both share a 2,400 Hz LR4 mid/high coaxial crossover.
    // - Left adds a deep 190 Hz LR4 woofer/mid crossover + gentle 1st-order open-baffle dipole
    //   rolloff (high-pass corner at 95 Hz -> -6 dB around 48 Hz, gentle ~6 dB/oct dipole slope!).
    // - Right has a steeper 2nd-order 55 Hz sealed/coaxial cutoff (W6-2313 f_s ~ 50 Hz).
    let base_r = synth_lr4_allpass_ir(sr, 2_400.0, 16_384, 512);
    let base_l = apply_lr4_allpass(sr, 190.0, &base_r);

    // 1st-order dipole high-pass on Left (gentle ~6 dB/oct open-baffle slope starting ~80 Hz)
    let apply_hp1 = |input: &[f64], fc: f64| -> Vec<f64> {
        let rc = 1.0 / (2.0 * PI * fc);
        let dt = 1.0 / f64::from(sr);
        let alpha = rc / (rc + dt);
        let mut out = vec![0.0_f64; input.len()];
        let (mut x_prev, mut y_prev) = (0.0, 0.0);
        for (i, &x) in input.iter().enumerate() {
            let y = alpha * (y_prev + x - x_prev);
            out[i] = y;
            x_prev = x;
            y_prev = y;
        }
        out
    };
    // 2nd-order Butterworth high-pass on Right (steeper 12 dB/oct coaxial cutoff at 55 Hz)
    let apply_hp2 = |input: &[f64], fc: f64| -> Vec<f64> {
        let w0 = 2.0 * PI * fc / f64::from(sr);
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / std::f64::consts::SQRT_2;
        let a0 = 1.0 + alpha;
        let b0 = ((1.0 + cos_w0) * 0.5) / a0;
        let b1 = (-(1.0 + cos_w0)) / a0;
        let b2 = b0;
        let a1 = (-2.0 * cos_w0) / a0;
        let a2 = (1.0 - alpha) / a0;
        let mut out = vec![0.0_f64; input.len()];
        let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
        for (i, &x0) in input.iter().enumerate() {
            let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
            out[i] = y0;
            x2 = x1;
            x1 = x0;
            y2 = y1;
            y1 = y0;
        }
        out
    };

    let ir_l = apply_hp1(&base_l, 85.0);
    let ir_r = apply_hp2(&base_r, 55.0);

    let make_m = |label: &str, ch: Channel, ir: Vec<f64>| {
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
    };
    let set = MeasurementSet {
        left: vec![make_m("L_ob_3way", Channel::Left, ir_l)],
        right: vec![make_m("R_coax_2way", Channel::Right, ir_r)],
        unassigned: vec![],
    };

    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 131_072;
    cfg.design.corr_min_hz = 28.0;
    cfg.design.max_boost_db = 8.0;
    cfg.target.open_baffle_3way_eq = true;
    cfg.target.open_baffle_lf_floor_hz = 30.0;
    cfg.target.anchor_mode = TargetAnchorMode::Midband;

    let design = design_stereo_filters(&set, &cfg).expect("OB 3-way design");
    assert!(
        matches!(
            design.inspection.left.phase.as_ref().unwrap().topology,
            SpeakerTopology::ThreeWay { .. }
        ),
        "Left OB 3-way (190 Hz + 2400 Hz) must classify as ThreeWay, got {:?}",
        design.inspection.left.phase.as_ref().unwrap().topology
    );
    assert!(
        matches!(
            design.inspection.right.phase.as_ref().unwrap().topology,
            SpeakerTopology::TwoWay { .. }
        ),
        "Right 2-way (2400 Hz) must classify as TwoWay, got {:?}",
        design.inspection.right.phase.as_ref().unwrap().topology
    );

    // Open-baffle 3-way Left must unlock dipole LF floor down to ~30 Hz, while Right 2-way keeps
    // its natural higher LF rolloff protection!
    assert!(
        design.inspection.left_target.lf_rolloff_hz <= 31.0,
        "Left 3-way OB effective EQ floor should drop to ~30 Hz, got {:.1} Hz (raw {:.1} Hz)",
        design.inspection.left_target.lf_rolloff_hz,
        design.inspection.left.bass.lf_rolloff_hz
    );
    assert!(
        design.inspection.right_target.lf_rolloff_hz > 40.0,
        "Right 2-way coaxial should keep natural LF rolloff (> 40 Hz), got {:.1} Hz",
        design.inspection.right_target.lf_rolloff_hz
    );

    // At 40 Hz (f0 = 30 Hz), the Q=0.707 f0-criterion excursion ceiling is ~3.18 dB, so realized
    // smoothed dipole boost lands around +2.65 dB (still well above the protected Right 2-way near 0 dB),
    // while C3 still passes!
    let i40 = design.inspection.grid.nearest_index(40.0);
    assert!(
        design.left_correction.correction_db[i40] > 2.0,
        "expected Left OB 40 Hz boost > +2 dB, got {:+.2} dB",
        design.left_correction.correction_db[i40]
    );
    let crit = evaluate_criteria(&design, &cfg).expect("criteria");
    assert!(
        crit.checks.iter().find(|c| c.id == "C3").unwrap().passed,
        "C3 must pass using effective OB EQ floor: {:?}",
        crit.checks
    );
}

#[test]
fn review2_m7_monotonic_excess_gd_returns_no_spurious_band_edge_crossover() {
    use roomfir_core::analysis::phase::{PhaseAnalysis, detect_shared_crossover_hz};

    // Pure minimum-phase / flat unit impulse has no crossover -> must return None (never a band edge).
    let sr = 48_000u32;
    let mut delta = vec![0.0_f64; 16_384];
    delta[512] = 1.0;
    let grid = LogFreqGrid::standard_audio();
    let arr = find_direct_arrival(&delta, None).expect("arrival");
    let ph = analyze_direct_phase(&delta, sr, arr, &grid).expect("phase");
    assert!(
        ph.detected_crossover_hz.is_none(),
        "M7: flat unit impulse must not report a spurious crossover, got {:?}",
        ph.detected_crossover_hz
    );
    assert!(
        ph.detected_low_mid_crossover_hz.is_none(),
        "M7: flat unit impulse must not report a spurious low-mid crossover, got {:?}",
        ph.detected_low_mid_crossover_hz
    );

    // Strictly monotonic increasing excess GD across [400..6000 Hz] (e.g. fractional delay slope
    // with no crossover peak!) must NOT trigger a band-edge false positive at 6000 Hz!
    let mono_gd: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| 0.05 + 0.15 * (f / 6_000.0).clamp(0.0, 2.0))
        .collect();
    let mono_ph = PhaseAnalysis {
        excess_gd_ms: mono_gd,
        excess_phase_rad: vec![0.0; grid.len()],
        ..ph.clone()
    };
    let shared = detect_shared_crossover_hz(Some(&mono_ph), Some(&mono_ph));
    assert!(
        shared.is_none(),
        "M7: monotonic GD slope must return None instead of band-edge false positive, got {shared:?}"
    );
}

#[test]
#[ignore = "local real-data diagnostic on captures/baseline_18hz (requires ROOMFIR_TEST_CORPUS)"]
fn local_baseline_18hz_topology_diagnostic() {
    let Some(dir) = support::corpus::find_named_dir_with_files(
        "local_baseline_18hz_topology_diagnostic",
        "baseline_18hz",
        &["L_umik.wav", "R_umik.wav"],
    ) else {
        return;
    };
    let paths = [dir.join("L_umik.wav"), dir.join("R_umik.wav")];
    let set = roomfir_core::io::load_input_paths(&paths, None, false, true).unwrap();
    let grid = LogFreqGrid::standard_audio();
    let cfg = RoomfirConfig::default();
    let insp = roomfir_core::design::inspect_measurement_set(&set, &cfg).unwrap();
    let pl = insp.left.phase.as_ref().unwrap();
    let pr = insp.right.phase.as_ref().unwrap();
    eprintln!("L topology: {:?}", pl.topology);
    eprintln!("R topology: {:?}", pr.topology);
    eprintln!("  freq_hz | L_dir_gd | R_dir_gd | L_lm_gd  | R_lm_gd");
    for &f in &[
        40.0, 50.0, 60.0, 80.0, 100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0, 500.0, 630.0,
        700.0, 800.0, 900.0, 1000.0, 1250.0, 1600.0, 2000.0, 2200.0, 2400.0, 2800.0, 3500.0,
    ] {
        let i = grid.nearest_index(f);
        eprintln!(
            "  {:7.1} | {:+8.3} | {:+8.3} | {:+8.3} | {:+8.3}",
            grid.freqs_hz[i],
            pl.excess_gd_ms[i],
            pr.excess_gd_ms[i],
            pl.low_mid_excess_gd_ms[i],
            pr.low_mid_excess_gd_ms[i]
        );
    }
}
