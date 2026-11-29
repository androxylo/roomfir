// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! TDD tests for direct-sound acoustic phase analysis, crossover frequency detection, and smooth
//! bandwidth-limited crossover all-pass phase linearization.

use std::f64::consts::PI;

use roomfir_core::analysis::phase::{
    CrossoverPhaseConfig, analyze_direct_phase, build_crossover_phase_correction,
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
    };
    let pc = build_crossover_phase_correction(&phase, &xo_cfg).expect("phase corr");
    assert!(pc.last().unwrap().abs() < 1e-9, "ultrasonic phase corr must be 0");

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
    let fir_48k = roomfir_core::measure::session::resample_fft_exact(
        &design.filter_384000.left,
        384_000,
        sr,
    )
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
