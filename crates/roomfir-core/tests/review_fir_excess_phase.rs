// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Tests for `FIR-10` (§7.2): seat-averaged, coherence-weighted, audibility-gated,
//! frequency-dependently windowed excess-phase correction and realized-magnitude feedback.

use std::f64::consts::PI;

use roomfir_core::analysis::phase::{
    CrossoverPhaseConfig, aggregate_seat_phase_analyses, analyze_direct_phase,
    build_crossover_phase_correction, excess_gd_audibility_threshold_ms, excess_phase_pre_window_s,
    phase_to_group_delay_ms,
};
use roomfir_core::analysis::{LogFreqGrid, find_direct_arrival};
use roomfir_core::config::{RoomfirConfig, TargetAnchorMode};
use roomfir_core::design::design_stereo_filters;
use roomfir_core::design::kirkeby::CorrectionCurve;
use roomfir_core::design::synthesize::synthesize_channel_with_phase_cycles;
use roomfir_core::io::{CalibrationState, Channel, Measurement, MeasurementSet};
use roomfir_core::report::criteria::{
    evaluate_criteria, evaluate_prering_gate_min_pre_ms, realized_response_db_on_grid,
};

fn apply_allpass_biquad(sr: u32, f0_hz: f64, q: f64, input: &[f64]) -> Vec<f64> {
    let w0 = 2.0 * PI * f0_hz / f64::from(sr);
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

fn synth_cascaded_lr4_ir(
    sr: u32,
    f_xo_hz: f64,
    stages: usize,
    len: usize,
    lead: usize,
) -> Vec<f64> {
    let mut ir = vec![0.0_f64; len];
    ir[lead] = 1.0;
    let q = std::f64::consts::FRAC_1_SQRT_2;
    for _ in 0..stages {
        ir = apply_allpass_biquad(sr, f_xo_hz, q, &ir);
    }
    ir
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
        spl_offset_db: 0.0,
        output_name: None,
        input_source_name: None,
        active_profile_hash: None,
        mic_angle_deg: Some(90.0),
        position_label: Some(label.to_string()),
        position_m: None,
        fr: None,
        distortion: None,
    }
}

#[test]
fn seat_averaged_excess_phase_and_coherence_gating() {
    let sr = 48_000_u32;
    let grid = LogFreqGrid::standard_audio();
    let base_ir = synth_cascaded_lr4_ir(sr, 1_800.0, 12, 16_384, 512);

    // Add high-Q seat-varying excess phase around 6 kHz so seats stay coherent at 1.8 kHz
    // (rho > 0.85) while strongly incoherent around 6 kHz (rho < 0.70).
    let stage_counts = [0usize, 1, 2, 1, 0];
    let mut seat_phases = Vec::with_capacity(stage_counts.len());
    for &k in &stage_counts {
        let mut ir = base_ir.clone();
        for _ in 0..k {
            ir = apply_allpass_biquad(sr, 6_000.0, 6.0, &ir);
        }
        let arr = find_direct_arrival(&ir, None).expect("seat arrival");
        seat_phases.push(analyze_direct_phase(&ir, sr, arr, &grid).expect("seat phase"));
    }

    let agg = aggregate_seat_phase_analyses(&seat_phases).expect("aggregate");
    assert_eq!(agg.seat_count, 5);
    assert_eq!(agg.seat_coherence.len(), grid.len());

    let i_1800 = grid.nearest_index(1_800.0);
    let i_6000 = grid.nearest_index(6_000.0);
    assert!(
        agg.seat_coherence[i_1800] > 0.85,
        "shared 1.8 kHz crossover must stay coherent across seats, got rho={:.3}",
        agg.seat_coherence[i_1800]
    );
    assert!(
        agg.seat_coherence[i_6000] < 0.70,
        "seat-varying 6 kHz excess phase must drop coherence < 0.70, got rho={:.3}",
        agg.seat_coherence[i_6000]
    );

    // Verify coherence gating applies correction where rho > 0.8 and suppresses where rho <= 0.8.
    let mut synth_ph = agg.clone();
    synth_ph.excess_gd_ms = vec![3.5; grid.len()];
    synth_ph.seat_coherence = grid
        .freqs_hz
        .iter()
        .map(|&f| {
            if (1_200.0..=2_400.0).contains(&f) {
                0.95
            } else {
                0.50
            }
        })
        .collect();
    let cfg = CrossoverPhaseConfig {
        crossover_hz: 1_800.0,
        window_oct: 4.0,
        strength: 1.0,
        bulk_delay_s: 0.012,
        max_corr_hz: 18_000.0,
        min_coherence: 0.8,
        audibility_gate: false,
        window_cycles: 5.0,
    };
    let corr = build_crossover_phase_correction(&synth_ph, &cfg).expect("phase corr");
    let corr_gd = phase_to_group_delay_ms(&grid.freqs_hz, &corr);
    let i_3500 = grid.nearest_index(3_500.0);
    assert!(
        corr_gd[i_1800].abs() > 1.0,
        "coherent 1.8 kHz band must receive excess-GD correction, got {:.3} ms",
        corr_gd[i_1800]
    );
    assert!(
        corr_gd[i_3500].abs() < 0.05,
        "incoherent 3.5 kHz band (rho=0.50 <= 0.8) must receive zero excess-GD correction, got {:.3} ms",
        corr_gd[i_3500]
    );
}

#[test]
fn excess_gd_audibility_threshold_skips_subthreshold_and_corrects_audible() {
    assert!((excess_gd_audibility_threshold_ms(100.0) - 10.0).abs() < 1e-9);
    assert!((excess_gd_audibility_threshold_ms(300.0) - 5.0).abs() < 1e-9);
    assert!((excess_gd_audibility_threshold_ms(1_000.0) - 1.5).abs() < 1e-9);
    assert!((excess_gd_audibility_threshold_ms(4_000.0) - 1.5).abs() < 1e-9);
    assert!((excess_gd_audibility_threshold_ms(8_000.0) - 2.0).abs() < 1e-9);
    assert!((excess_gd_audibility_threshold_ms(16_000.0) - 3.0).abs() < 1e-9);

    let sr = 48_000_u32;
    let grid = LogFreqGrid::standard_audio();

    // 1. Sub-threshold single 2.5 kHz LR4 (~0.18 ms < 1.5 ms): default gate skips correction.
    let ir_small = synth_cascaded_lr4_ir(sr, 2_500.0, 1, 8_192, 512);
    let set_small = MeasurementSet {
        left: vec![make_meas("L", Channel::Left, sr, ir_small.clone())],
        right: vec![make_meas("R", Channel::Right, sr, ir_small)],
        unassigned: vec![],
    };
    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 65_536;
    cfg.design.corr_min_hz = 40.0;
    cfg.design.crossover_phase_linearize = true;
    cfg.design.crossover_phase_bulk_delay_ms = 12.0;
    cfg.target.bass_bump_db = 0.0;
    cfg.target.respect_lf_rolloff = false;
    cfg.target.anchor_mode = TargetAnchorMode::Midband;
    assert!(cfg.design.crossover_phase_audibility_gate);

    let d_small = design_stereo_filters(&set_small, &cfg).expect("small design");
    let ph_small = d_small.inspection.left.phase.as_ref().unwrap();
    let corr_small = build_crossover_phase_correction(
        ph_small,
        &CrossoverPhaseConfig {
            crossover_hz: 2_500.0,
            window_oct: 2.5,
            strength: 0.85,
            bulk_delay_s: 0.012,
            max_corr_hz: 18_000.0,
            min_coherence: 0.8,
            audibility_gate: true,
            window_cycles: 5.0,
        },
    )
    .expect("small corr");
    assert!(
        corr_small.iter().all(|p| p.abs() < 1e-9),
        "sub-threshold single LR4 excess GD must be skipped when audibility gate is enabled"
    );

    // 2. Audible 6-stage cascaded 1.0 kHz LR4 (~2.7 ms > 1.5 ms): gate allows correction & passes C1-C7.
    let ir_big = synth_cascaded_lr4_ir(sr, 1_000.0, 6, 16_384, 512);
    let set_big = MeasurementSet {
        left: vec![make_meas("L", Channel::Left, sr, ir_big.clone())],
        right: vec![make_meas("R", Channel::Right, sr, ir_big.clone())],
        unassigned: vec![],
    };
    let d_big = design_stereo_filters(&set_big, &cfg).expect("big design");
    let crit = evaluate_criteria(&d_big, &cfg).expect("criteria");
    assert!(
        crit.all_passed,
        "audible cascaded crossover design must pass C1-C7: {:?}",
        crit.checks
    );

    let fir_48k =
        roomfir_core::measure::session::resample_fft_exact(&d_big.filter_384000.left, 384_000, sr)
            .expect("resample fir");
    let f_len = fir_48k.len().min(4_096);
    let mut conv = vec![0.0_f64; ir_big.len() + f_len];
    for (i, &a) in ir_big.iter().enumerate() {
        if a == 0.0 {
            continue;
        }
        for j in 0..f_len {
            conv[i + j] += a * fir_48k[j];
        }
    }
    let arr_after = find_direct_arrival(&conv, None).expect("after arrival");
    let ph_before = d_big.inspection.left.phase.as_ref().unwrap();
    let ph_after = analyze_direct_phase(&conv, sr, arr_after, &grid).expect("after phase");
    let i_1000 = grid.nearest_index(1_000.0);
    assert!(
        ph_before.excess_gd_ms[i_1000] > 2.0,
        "precondition: cascaded LR4 should exceed 2.0 ms at 1.0 kHz, got {:.3} ms",
        ph_before.excess_gd_ms[i_1000]
    );
    assert!(
        ph_after.excess_gd_ms[i_1000].abs() < ph_before.excess_gd_ms[i_1000].abs() * 0.65,
        "audible excess GD should drop significantly (before={:.3} ms, after={:.3} ms)",
        ph_before.excess_gd_ms[i_1000],
        ph_after.excess_gd_ms[i_1000]
    );
}

#[test]
fn fdw_excess_phase_window_bounds_preresponse_by_frequency() {
    assert!((excess_phase_pre_window_s(200.0, 5.0) - 0.005).abs() < 1e-9);
    assert!((excess_phase_pre_window_s(500.0, 5.0) - 0.005).abs() < 1e-9);
    assert!((excess_phase_pre_window_s(2_000.0, 5.0) - 0.002).abs() < 1e-9);
    assert!((excess_phase_pre_window_s(5_000.0, 5.0) - 0.001).abs() < 1e-9);
    assert!((excess_phase_pre_window_s(10_000.0, 5.0) - 0.0005).abs() < 1e-9);

    let grid = LogFreqGrid::standard_audio();
    let n = grid.len();
    let corr = CorrectionCurve {
        freqs_hz: grid.freqs_hz.clone(),
        correction_db: vec![0.0; n],
        correction_linear: vec![1.0; n],
        predicted_db: vec![0.0; n],
        effective_boost_cap_db: vec![6.0; n],
        max_boost_db: 0.0,
        max_cut_db: 0.0,
        subsonic_hpf_hz: None,
        modal_notches: Vec::new(),
        modal_notches_db: Vec::new(),
    };

    // Build aggressive -3.5 ms excess group delay bump centered at 3.5 kHz (spanning 1 oct),
    // integrated backward from 20 kHz so ultrasonic phase stays 0 rad.
    let mut gd_ms = vec![0.0_f64; n];
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        let d_oct = (f / 3_500.0).log2().abs();
        if d_oct < 0.5 {
            gd_ms[i] = -3.5 * 0.5 * (1.0 + (PI * d_oct / 0.5).cos());
        }
    }
    let mut phase_corr = vec![0.0_f64; n];
    for i in (0..(n - 1)).rev() {
        let d_omega = 2.0 * PI * (grid.freqs_hz[i + 1] - grid.freqs_hz[i]);
        let avg_gd_s = 0.5 * (gd_ms[i] + gd_ms[i + 1]) * 1e-3;
        phase_corr[i] = phase_corr[i + 1] + avg_gd_s * d_omega;
    }
    let target_2pi = (phase_corr[0] / (2.0 * PI)).round() * 2.0 * PI;
    if phase_corr[0].abs() > 1e-9 && target_2pi.abs() > 1e-9 {
        let scale = target_2pi / phase_corr[0];
        for p in &mut phase_corr {
            *p *= scale;
        }
    }

    let target_sr = 384_000_u32;
    let bulk_delay_s = 0.012;
    let (ir, _trunc, ultra_dev) = synthesize_channel_with_phase_cycles(
        &corr,
        Some(&phase_corr),
        bulk_delay_s,
        48_000,
        target_sr,
        65_536,
        0.0,
        0.0,
        5.0,
    )
    .expect("synthesize");
    assert!(
        ultra_dev < 0.01,
        "FDW excess-phase synthesis must preserve C7 ultrasonic flatness, got {ultra_dev:.4} dB"
    );

    // Evaluate realized 384 kHz FIR with causal 1/3-oct resonators for pre-response earlier than -2.5 ms.
    let onset = (bulk_delay_s * f64::from(target_sr)).round() as usize;
    let early_gate = evaluate_prering_gate_min_pre_ms(&ir, target_sr, onset, 2.5);
    assert!(
        early_gate.passed && early_gate.worst_rel_db <= -35.0,
        "pre-response before -2.5 ms across all 1/3-oct bands must pass and stay <= -35 dB: {early_gate:?}"
    );
}

#[test]
fn realized_magnitude_fed_back_into_predicted_db_and_gc() {
    let sr = 48_000_u32;
    let ir = synth_cascaded_lr4_ir(sr, 1_800.0, 12, 16_384, 512);
    let set = MeasurementSet {
        left: vec![make_meas("L", Channel::Left, sr, ir.clone())],
        right: vec![make_meas("R", Channel::Right, sr, ir)],
        unassigned: vec![],
    };

    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 65_536;
    cfg.design.corr_min_hz = 40.0;
    cfg.design.crossover_phase_linearize = true;
    cfg.design.crossover_phase_bulk_delay_ms = 12.0;
    cfg.target.bass_bump_db = 0.0;
    cfg.target.respect_lf_rolloff = false;
    cfg.target.anchor_mode = TargetAnchorMode::Midband;

    let design = design_stereo_filters(&set, &cfg).expect("design");
    let freqs = &design.inspection.grid.freqs_hz;
    let real_l =
        realized_response_db_on_grid(&design.filter_384000.left, 384_000, freqs).expect("real_l");
    let real_r =
        realized_response_db_on_grid(&design.filter_384000.right, 384_000, freqs).expect("real_r");

    for i in 0..freqs.len() {
        let exp_l = design.inspection.left.envelope_mag_db[i] + real_l[i];
        let exp_r = design.inspection.right.envelope_mag_db[i] + real_r[i];
        assert!(
            (design.left_correction.predicted_db[i] - exp_l).abs() < 1e-6,
            "left predicted_db[{i}] mismatch: got {}, expected {exp_l}",
            design.left_correction.predicted_db[i]
        );
        assert!(
            (design.right_correction.predicted_db[i] - exp_r).abs() < 1e-6,
            "right predicted_db[{i}] mismatch: got {}, expected {exp_r}",
            design.right_correction.predicted_db[i]
        );
    }

    assert!(
        design.filter_384000.realized_gains.max_boost_db <= cfg.design.max_boost_db + 1e-3,
        "realized G_c {} exceeded cap {}",
        design.filter_384000.realized_gains.max_boost_db,
        cfg.design.max_boost_db
    );
    let crit = evaluate_criteria(&design, &cfg).expect("criteria");
    assert!(
        crit.c7_ultrasonic_max_dev_384000_db < 0.01 && crit.c7_ultrasonic_max_dev_352800_db < 0.01,
        "C7 ultrasonic dev must stay < 0.01 dB: 384k={}, 352.8k={}",
        crit.c7_ultrasonic_max_dev_384000_db,
        crit.c7_ultrasonic_max_dev_352800_db
    );
}
