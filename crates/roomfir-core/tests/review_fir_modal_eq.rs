// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Tests for Step 5 (`FIR-1, FIR-7`, Issue #18): decay-driven, Q-matched, seat-P25 parametric
//! modal equalization below Schroeder, unclamped notch preservation, and target over-cut removal.

mod common;

use std::f64::consts::PI;

use realfft::RealFftPlanner;
use roomfir_core::analysis::decay::{estimate_narrowband_t20_s, median_narrowband_t20_s};
use roomfir_core::analysis::resonance::{BassAnalysis, LfCornerSource};
use roomfir_core::analysis::{LogFreqGrid, db_to_mag, find_direct_arrival};
use roomfir_core::config::{AdaptiveTargetConfig, PenaltyConfig, RoomfirConfig};
use roomfir_core::design::design_stereo_filters;
use roomfir_core::design::kirkeby::{
    CorrectionCurve, KirkebyConfig, design_kirkeby_magnitude_with_modal, slope_limit_db_per_oct,
};
use roomfir_core::design::modal::{
    ModalCandidate, ModalEqConfig, design_modal_eq, modal_notch_truncation_error_db,
    peaking_eq_mag_db,
};
use roomfir_core::design::null_guard::{NullGuardConfig, build_null_guard};
use roomfir_core::design::synthesize::synthesize_channel_min_phase;
use roomfir_core::io::{CalibrationState, Channel, Measurement, MeasurementSet};
use roomfir_core::target::build_adaptive_target;

const LN_1000: f64 = 3.0 * std::f64::consts::LN_10;

fn synth_peaking_ir(
    fs: f64,
    f0_hz: f64,
    gain_db: f64,
    q: f64,
    len: usize,
    peak_idx: usize,
) -> Vec<f64> {
    let a = 10.0_f64.powf(gain_db / 40.0);
    let w0 = 2.0 * PI * f0_hz / fs;
    let alpha = w0.sin() / (2.0 * q);
    let b0 = 1.0 + alpha * a;
    let b1 = -2.0 * w0.cos();
    let b2 = 1.0 - alpha * a;
    let a0 = 1.0 + alpha / a;
    let a1 = -2.0 * w0.cos();
    let a2 = 1.0 - alpha / a;
    let (b0, b1, b2, a1, a2) = (b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0);

    let mut ir = vec![0.0_f64; len];
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    for (n, dst) in ir[peak_idx..].iter_mut().enumerate() {
        let x0 = if n == 0 { 1.0 } else { 0.0 };
        let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        *dst = y0;
        x2 = x1;
        x1 = x0;
        y2 = y1;
        y1 = y0;
    }
    ir
}

fn fft_convolve(a: &[f64], b: &[f64]) -> Vec<f64> {
    let out_len = a.len() + b.len() - 1;
    let k = out_len.next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(k);
    let c2r = planner.plan_fft_inverse(k);
    let mut fa = vec![0.0_f64; k];
    let mut fb = vec![0.0_f64; k];
    fa[..a.len()].copy_from_slice(a);
    fb[..b.len()].copy_from_slice(b);
    let mut sa = r2c.make_output_vec();
    let mut sb = r2c.make_output_vec();
    let mut scratch = r2c.make_scratch_vec();
    r2c.process_with_scratch(&mut fa, &mut sa, &mut scratch)
        .unwrap();
    r2c.process_with_scratch(&mut fb, &mut sb, &mut scratch)
        .unwrap();
    for (xa, xb) in sa.iter_mut().zip(sb.iter()) {
        *xa *= *xb;
    }
    let nyq = sa.len() - 1;
    sa[0].im = 0.0;
    sa[nyq].im = 0.0;
    let mut out = vec![0.0_f64; k];
    let mut scratch_inv = c2r.make_scratch_vec();
    c2r.process_with_scratch(&mut sa, &mut out, &mut scratch_inv)
        .unwrap();
    let inv_k = 1.0 / (k as f64);
    out.truncate(out_len);
    for v in &mut out {
        *v *= inv_k;
    }
    out
}

fn late_ratio_db(ir: &[f64], sr: u32, f0_hz: f64, t_late_s: f64, rel_bw: f64) -> f64 {
    let fs = f64::from(sr);
    let k = ir.len().next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(k);
    let c2r = planner.plan_fft_inverse(k);
    let mut buf = vec![0.0_f64; k];
    buf[..ir.len()].copy_from_slice(ir);
    let mut spec = r2c.make_output_vec();
    let mut scratch = r2c.make_scratch_vec();
    r2c.process_with_scratch(&mut buf, &mut spec, &mut scratch)
        .unwrap();
    let bin_hz = fs / (k as f64);
    let sigma = rel_bw * f0_hz;
    for (j, bin) in spec.iter_mut().enumerate() {
        let z = ((j as f64) * bin_hz - f0_hz) / sigma;
        let g = (-0.5 * z * z).exp();
        bin.re *= g;
        bin.im *= g;
    }
    spec[0].im = 0.0;
    let nyq = spec.len() - 1;
    spec[nyq].im = 0.0;
    let mut scratch_inv = c2r.make_scratch_vec();
    c2r.process_with_scratch(&mut spec, &mut buf, &mut scratch_inv)
        .unwrap();
    let inv_k = 1.0 / (k as f64);
    let y: Vec<f64> = buf[..ir.len()].iter().map(|v| v * inv_k).collect();
    let pk = ir
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
        .map(|(i, _)| i)
        .unwrap_or(0);
    let k0 = (pk + (t_late_s * fs).round() as usize).min(y.len());
    let total: f64 = y.iter().map(|v| v * v).sum();
    let late: f64 = y[k0..].iter().map(|v| v * v).sum();
    10.0 * (late / total.max(1e-30) + 1e-30).log10()
}

fn median(vals: &mut [f64]) -> f64 {
    vals.sort_by(f64::total_cmp);
    let mid = vals.len() / 2;
    if vals.len() % 2 == 1 {
        vals[mid]
    } else {
        0.5 * (vals[mid - 1] + vals[mid])
    }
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
        position_label: Some(label.to_string()),
        position_m: None,
        fr: None,
        distortion: None,
    }
}

fn flat_target(grid: &LogFreqGrid, ref_db: f64) -> roomfir_core::target::AdaptiveTarget {
    let bass = BassAnalysis {
        midband_ref_db: ref_db,
        lf_rolloff_hz: 20.0,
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
            respect_lf_rolloff: false,
            ..AdaptiveTargetConfig::default()
        },
        &PenaltyConfig::default(),
        6.0,
    )
    .expect("target")
}

#[test]
fn modal_notch_unclamped() {
    let grid = LogFreqGrid::standard_audio();
    let n = grid.len();
    let target = flat_target(&grid, 75.0);
    let modal_cfg = ModalEqConfig::default();

    // Case A: +22 dB, Q = 25 mode at 60 Hz produces a notch deeper than C(60)=15 dB and steeper
    // than S(60)=24 dB/oct; with zero residual input it must pass through completely unclamped.
    let seat_curve: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| 75.0 + peaking_eq_mag_db(f, 60.0, 12.0, 22.0))
        .collect();
    let seats = vec![seat_curve; 5];
    let cand_deep = [ModalCandidate {
        freq_hz: 60.0,
        prominence_db: 22.0,
        t60_s: Some(1.2),
        q_mode: Some(30.0),
        fallback_q: 25.0,
    }];
    let modal_deep = design_modal_eq(
        &grid.freqs_hz,
        &seats,
        &target.target_db,
        &cand_deep,
        &modal_cfg,
    )
    .unwrap();
    assert_eq!(modal_deep.notches.len(), 1);
    let notch = modal_deep.notches[0];
    assert!(
        notch.depth_db > 15.0,
        "expected modal notch depth > C(60)=15 dB, got {:.2} dB",
        notch.depth_db
    );
    let max_notch_slope = grid
        .freqs_hz
        .windows(2)
        .zip(modal_deep.notches_db.windows(2))
        .map(|(fw, mw)| (mw[1] - mw[0]).abs() / (fw[1] / fw[0]).log2())
        .fold(0.0_f64, f64::max);
    assert!(
        max_notch_slope > 24.0,
        "expected parametric modal notch slope > 24 dB/oct, got {max_notch_slope:.1} dB/oct"
    );

    let meas_exact_notch: Vec<f64> = (0..n)
        .map(|i| target.target_db[i] - modal_deep.notches_db[i])
        .collect();
    let ng_a = build_null_guard(
        &grid.freqs_hz,
        &meas_exact_notch,
        Some(&vec![0.0; n]),
        None,
        &NullGuardConfig::default(),
    )
    .unwrap();
    let corr_a = design_kirkeby_magnitude_with_modal(
        &grid.freqs_hz,
        &meas_exact_notch,
        &target,
        &ng_a,
        48_000,
        &KirkebyConfig::default(),
        Some(&modal_deep),
        None,
    )
    .unwrap();
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        if modal_deep.notches_db[i] <= -2.0 {
            let err = (corr_a.correction_db[i] - modal_deep.notches_db[i]).abs();
            assert!(
                err <= 0.01,
                "modal notch clamped/altered at {f:.1} Hz: corr={:.4} vs notch={:.4}",
                corr_a.correction_db[i],
                modal_deep.notches_db[i]
            );
        }
    }
    let i_60 = grid.nearest_index(60.0);
    assert!(
        corr_a.correction_db[i_60] < -15.0,
        "60 Hz notch center must stay deeper than -15 dB, got {:.2} dB",
        corr_a.correction_db[i_60]
    );

    // Case B: decay-driven notch (decay_need > seat_excess) where residual inside the notch core
    // is positive; modal_notch_boost_factor keeps the notch core equal to modal_notches_db
    // within 0.01 dB, while the free-form residual strictly obeys S(f) everywhere.
    let q_pk_decay = 18.0 / 10.0_f64.powf(10.0 / 40.0);
    let seat_decay: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| 75.0 + peaking_eq_mag_db(f, 60.0, q_pk_decay, 10.0))
        .collect();
    let seats_b = vec![seat_decay.clone(); 5];
    let cand_decay = [ModalCandidate {
        freq_hz: 60.0,
        prominence_db: 10.0,
        t60_s: Some(1.5),
        q_mode: Some(18.0),
        fallback_q: 20.0,
    }];
    let modal_b = design_modal_eq(
        &grid.freqs_hz,
        &seats_b,
        &target.target_db,
        &cand_decay,
        &modal_cfg,
    )
    .unwrap();
    assert_eq!(modal_b.notches.len(), 1);
    assert!(
        modal_b.notches[0].depth_db > modal_b.notches[0].seat_excess_p25_db,
        "expected decay-driven depth ({:.2}) > seat excess ({:.2})",
        modal_b.notches[0].depth_db,
        modal_b.notches[0].seat_excess_p25_db
    );
    let ng_b = build_null_guard(
        &grid.freqs_hz,
        &seat_decay,
        Some(&vec![0.0; n]),
        None,
        &NullGuardConfig::default(),
    )
    .unwrap();
    let corr_b = design_kirkeby_magnitude_with_modal(
        &grid.freqs_hz,
        &seat_decay,
        &target,
        &ng_b,
        48_000,
        &KirkebyConfig::default(),
        Some(&modal_b),
        None,
    )
    .unwrap();
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        if modal_b.notches_db[i] <= -4.0 {
            let err = (corr_b.correction_db[i] - corr_b.modal_notches_db[i]).abs();
            assert!(
                err <= 0.01,
                "decay-driven notch altered at {f:.1} Hz: corr={:.4} vs modal={:.4}",
                corr_b.correction_db[i],
                corr_b.modal_notches_db[i]
            );
        }
    }
    let free_b = corr_b.freeform_correction_db();
    let p_lo = grid.freqs_hz.partition_point(|&f| f < 22.5);
    let p_hi = grid.freqs_hz.partition_point(|&f| f <= 17_800.0);
    for k in p_lo..(p_hi - 1) {
        let dlf = (grid.freqs_hz[k + 1] / grid.freqs_hz[k]).log2();
        let s = (free_b[k + 1] - free_b[k]).abs() / dlf;
        let lim = slope_limit_db_per_oct(grid.freqs_hz[k])
            .min(slope_limit_db_per_oct(grid.freqs_hz[k + 1]));
        assert!(
            s <= lim + 1e-9,
            "free-form slope {s:.4} > {lim:.4} at {:.1} Hz",
            grid.freqs_hz[k]
        );
    }
}

#[test]
fn q_matched_zero_cancels_pole() {
    let sr = 48_000u32;
    let fs = f64::from(sr);
    let f0 = 60.0;
    let t60 = 1.1;
    let q_mode = PI * f0 * t60 / LN_1000; // ~30.0 < 40.0
    // Pure 2nd-order modal resonator so the broadband direct spike does not swamp the pole decay.
    let r = (-LN_1000 / (t60 * fs)).exp();
    let w0 = 2.0 * PI * f0 / fs;
    let mut room_ir = vec![0.0_f64; 96_000];
    let (mut y1, mut y2) = (0.0_f64, 0.0_f64);
    for (n, dst) in room_ir[2_048..].iter_mut().enumerate() {
        let x0 = if n == 0 { 1.0 } else { 0.0 };
        let y0 = x0 + 2.0 * r * w0.cos() * y1 - r * r * y2;
        *dst = y0;
        y2 = y1;
        y1 = y0;
    }

    let g_notch = -10.0;
    let q_biquad = q_mode * 10.0_f64.powf(g_notch / 40.0);
    let grid = LogFreqGrid::standard_audio();
    let notch_db: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| peaking_eq_mag_db(f, f0, q_biquad, g_notch))
        .collect();
    let curve = CorrectionCurve {
        freqs_hz: grid.freqs_hz.clone(),
        correction_db: notch_db.clone(),
        correction_linear: notch_db.iter().map(|&d| db_to_mag(d)).collect(),
        predicted_db: vec![0.0; grid.len()],
        effective_boost_cap_db: vec![0.0; grid.len()],
        max_boost_db: 0.0,
        max_cut_db: g_notch,
        subsonic_hpf_hz: None,
        modal_notches: Vec::new(),
        modal_notches_db: notch_db,
    };
    let (fir, _, _) =
        synthesize_channel_min_phase(&curve, sr, sr, 65_536, 0.0, 0.0).expect("48k FIR");
    let after_ir = fft_convolve(&room_ir, &fir);
    let after_slice = &after_ir[..room_ir.len()];

    let t60_before = estimate_narrowband_t20_s(&room_ir, sr, f0, 0.15).expect("before T20");
    let t60_after = estimate_narrowband_t20_s(after_slice, sr, f0, 0.15).expect("after T20");
    let expected = t60_before * 10.0_f64.powf(g_notch / 20.0);
    let rel_err = (t60_after - expected).abs() / expected;
    assert!(
        rel_err < 0.05,
        "pole-zero relation failed: before={t60_before:.3}s, after={t60_after:.3}s, expected={expected:.3}s (rel_err={:.2}%)",
        rel_err * 100.0
    );
}

#[test]
fn modal_decay_shortened() {
    let sr = 48_000u32;
    let fs = f64::from(sr);

    // Part A: isolated 60 Hz, T60 = 1.1 s, +14 dB mode through full design_stereo_filters.
    let f0 = 60.0;
    let t60 = 1.1;
    let q_mode = PI * f0 * t60 / LN_1000;
    let q_pk = q_mode / 10.0_f64.powf(14.0 / 40.0);
    let ir_mode = synth_peaking_ir(fs, f0, 14.0, q_pk, 96_000, 2_048);
    let mut single_set = MeasurementSet::default();
    single_set.push(make_meas("L_mode", Channel::Left, sr, ir_mode.clone()));
    single_set.push(make_meas("R_mode", Channel::Right, sr, ir_mode.clone()));

    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 32_768;
    cfg.design.modal_t60_target_s = 0.35;
    cfg.target.bass_bump_db = 0.0;
    cfg.target.respect_lf_rolloff = false;
    cfg.target.speaker_lf_corner_hz = Some(20.0);
    let single_design = design_stereo_filters(&single_set, &cfg).expect("single mode design");

    assert!(
        single_design
            .inspection
            .left_target
            .bass_resonance_penalty_db
            .iter()
            .all(|&v| v == 0.0)
            && single_design
                .inspection
                .left_target
                .decay_penalty_db
                .iter()
                .all(|&v| v == 0.0),
        "FIR-7: steady-state bass resonance and decay target penalties must be 0 when modal EQ is active"
    );
    assert!(
        !single_design.left_correction.modal_notches.is_empty(),
        "expected a modal notch on 60 Hz isolated mode"
    );
    let (fir_single, _, _) =
        synthesize_channel_min_phase(&single_design.left_correction, sr, sr, 65_536, 0.0, 0.0)
            .expect("single 48k FIR");
    let after_single = fft_convolve(&ir_mode, &fir_single);
    let t20_before = estimate_narrowband_t20_s(&ir_mode, sr, f0, 0.08).expect("single before T20");
    let t20_after = estimate_narrowband_t20_s(&after_single[..ir_mode.len()], sr, f0, 0.08)
        .expect("single after T20");
    assert!(
        t20_after <= 1.3 * cfg.design.modal_t60_target_s,
        "expected corrected T20 <= {:.3} s (before={t20_before:.3} s), got {t20_after:.3} s",
        1.3 * cfg.design.modal_t60_target_s
    );

    // Part B: 5-seat synthetic Scenario::Modes room.
    let modes_set = common::synth_room_set(5, common::Scenario::Modes);
    let mut modes_cfg = RoomfirConfig::default();
    modes_cfg.design.taps = 32_768;
    modes_cfg.target.speaker_lf_corner_hz = Some(42.0);
    let modes_design = design_stereo_filters(&modes_set, &modes_cfg).expect("modes design");

    for (side, tgt, corr, meas_list) in [
        (
            "L",
            &modes_design.inspection.left_target,
            &modes_design.left_correction,
            &modes_set.left,
        ),
        (
            "R",
            &modes_design.inspection.right_target,
            &modes_design.right_correction,
            &modes_set.right,
        ),
    ] {
        assert!(
            tgt.bass_resonance_penalty_db.iter().all(|&v| v == 0.0)
                && tgt.decay_penalty_db.iter().all(|&v| v == 0.0),
            "{side}: FIR-7 steady-state penalties must be 0 when modal EQ is enabled"
        );
        for target_f in [47.0, 87.0] {
            assert!(
                corr.modal_notches
                    .iter()
                    .any(|n| (n.freq_hz - target_f).abs() / target_f <= 0.10),
                "{side}: expected modal notch within +-10% of {target_f} Hz, got {:?}",
                corr.modal_notches
            );
        }

        let (fir_48, _, _) =
            synthesize_channel_min_phase(corr, sr, sr, 65_536, 0.0, 0.0).expect("48k modes FIR");
        let seat_irs: Vec<(&[f64], u32)> = meas_list
            .iter()
            .map(|m| (m.ir.as_deref().unwrap(), m.sample_rate_hz.unwrap()))
            .collect();
        let after_irs: Vec<Vec<f64>> = seat_irs
            .iter()
            .map(|&(ir, _)| {
                let mut c = fft_convolve(ir, &fir_48);
                c.truncate(ir.len() + fir_48.len() / 2);
                c
            })
            .collect();
        let after_refs: Vec<(&[f64], u32)> = after_irs.iter().map(|v| (v.as_slice(), sr)).collect();

        for target_f in [47.0, 87.0] {
            let t_before = median_narrowband_t20_s(&seat_irs, target_f, 0.02).expect("t_before");
            let t_after = median_narrowband_t20_s(&after_refs, target_f, 0.02).expect("t_after");
            assert!(
                t_after < t_before - 0.05,
                "{side} {target_f} Hz: expected T20 drop (before={t_before:.3}s, after={t_after:.3}s)"
            );
            let mut late_b: Vec<f64> = seat_irs
                .iter()
                .map(|&(ir, _)| late_ratio_db(ir, sr, target_f, 0.150, 0.04))
                .collect();
            let mut late_a: Vec<f64> = after_refs
                .iter()
                .map(|&(ir, _)| late_ratio_db(ir, sr, target_f, 0.150, 0.04))
                .collect();
            let lb = median(&mut late_b);
            let la = median(&mut late_a);
            assert!(
                la < lb - 2.0,
                "{side} {target_f} Hz: expected late energy (>150 ms) drop > 2 dB (before={lb:.1}, after={la:.1})"
            );
        }

        let prod_dur_s = (1u32 << 19) as f64 / 384_000.0;
        for notch in &corr.modal_notches {
            if let Some(t60_new) = notch.predicted_t60_new_s
                && t60_new <= 0.65
            {
                let trunc_db = modal_notch_truncation_error_db(notch, prod_dur_s);
                assert!(
                    trunc_db < -120.0,
                    "{side} {:.1} Hz notch trunc={trunc_db:.1} dB >= -120 dB (t60_new={t60_new:.3}s)",
                    notch.freq_hz
                );
            }
        }
    }

    // Part C: seat-P25 robustness (1 hot +12 dB seat + 4 flat seats -> 0 notches).
    let grid = LogFreqGrid::standard_audio();
    let flat = vec![75.0_f64; grid.len()];
    let hot: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| 75.0 + peaking_eq_mag_db(f, 60.0, 12.0, 12.0))
        .collect();
    let mixed_seats = vec![hot, flat.clone(), flat.clone(), flat.clone(), flat.clone()];
    let cand = [ModalCandidate {
        freq_hz: 60.0,
        prominence_db: 12.0,
        t60_s: Some(1.1),
        q_mode: Some(30.0),
        fallback_q: 20.0,
    }];
    let res_p25 = design_modal_eq(
        &grid.freqs_hz,
        &mixed_seats,
        &flat,
        &cand,
        &ModalEqConfig::default(),
    )
    .unwrap();
    assert!(
        res_p25.notches.is_empty(),
        "expected 0 modal notches when only 1 of 5 seats is hot (P25 < 2 dB), got {:?}",
        res_p25.notches
    );
}
