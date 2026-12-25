// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

mod support;

use std::f64::consts::PI;
use std::sync::Arc;

use audiophile_player_core::buffer::StereoF64Buffer;
use audiophile_player_dsp::convolution::{
    PartitionedStereoConvolver, PreparedStereoIr, StereoConvolver,
};
use audiophile_player_verify::reference::fft_convolve_oneshot;
use roomfir_core::analysis::argmax_abs;
use roomfir_core::config::{RoomfirConfig, TargetAnchorMode};
use roomfir_core::design::align::DelaySource;
use roomfir_core::design::design_stereo_filters;
use roomfir_core::io::cal::MicCalibration;
use roomfir_core::io::mdat::load_mdat;
use roomfir_core::io::{CalibrationState, Channel, Measurement, MeasurementSet};

/// Build a synthetic 2nd-order peaking EQ biquad IR at `fs` (minimum-phase).
fn synth_peaking_ir(
    fs: f64,
    f0_hz: f64,
    gain_db: f64,
    q: f64,
    len: usize,
    lead: usize,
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
    for (n, dst) in ir[lead..].iter_mut().enumerate() {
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

fn make_meas(
    label: &str,
    ch: Channel,
    sr: u32,
    ir: Vec<f64>,
    used_timing_ref: bool,
) -> Measurement {
    let peak = argmax_abs(&ir);
    Measurement {
        label: label.to_string(),
        channel: Some(ch),
        sample_rate_hz: Some(sr),
        ir: Some(ir),
        ir_peak_index: peak,
        ir_start_time_s: 0.0,
        used_timing_ref,
        timing_offset_s: 0.0,
        uses_embedded_cal: true,
        cal_state: CalibrationState::Embedded,
        applied_cal: None,
        spl_offset_db: 75.0,
        output_name: None,
        input_source_name: None,
        active_profile_hash: None,
        mic_angle_deg: None,
        position_label: None,
        position_m: None,
        fr: None,
        distortion: None,
    }
}

#[test]
fn review1_d6_prefer_cuts_prevents_broadband_bass_boost_on_flat_speakers() {
    let fs = 48_000u32;
    let mut ir_l = vec![0.0_f64; 16_384];
    ir_l[2_048] = 1.0;
    let ir_r = ir_l.clone();

    let mut set = MeasurementSet::default();
    set.push(make_meas("L", Channel::Left, fs, ir_l, false));
    set.push(make_meas("R", Channel::Right, fs, ir_r, false));

    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 32_768; // fast test tap count
    cfg.target.anchor_mode = TargetAnchorMode::PreferCuts;
    cfg.target.bass_bump_db = 3.0;

    let res = design_stereo_filters(&set, &cfg).unwrap();
    // D6 + DS1: realized G_c on flat speakers with +3 dB bass shelf stays near 0 dB AND
    // ultrasonic band sits strictly at 0.000 dB unity (NOT -3 dB global attenuation)!
    assert_eq!(res.filter_384000.ultrasonic_ref_db, 0.0);
    assert_eq!(res.filter_352800.ultrasonic_ref_db, 0.0);
    assert!(
        res.filter_384000.realized_gains.max_boost_db < 0.50,
        "D6: expected near-zero realized boost in PreferCuts mode (vs +3 dB shelf), got {:.3} dB",
        res.filter_384000.realized_gains.max_boost_db
    );
    // Ultrasonic band must be flat to < 0.05 dB vs 0.0 dB unity (C7 / DS1).
    assert!(
        res.filter_384000.ultrasonic_max_dev_db < 0.05,
        "C7 ultrasonic dev={:.4} dB",
        res.filter_384000.ultrasonic_max_dev_db
    );
    assert!(
        res.filter_352800.ultrasonic_max_dev_db < 0.05,
        "C7 352.8k ultrasonic dev={:.4} dB",
        res.filter_352800.ultrasonic_max_dev_db
    );

    // IO1 / AN2: External mic calibration MUST affect IR-only measurements (not be silently ignored)!
    let cal = MicCalibration::parse("20.0 0.0\n2000.0 0.0\n10000.0 4.0\n20000.0 4.0\n", "hf.txt")
        .unwrap();
    let mut set_cal = set.clone();
    for m in set_cal.left.iter_mut().chain(set_cal.right.iter_mut()) {
        assert!(m.apply_calibration(&cal, true).unwrap());
    }
    let res_cal = design_stereo_filters(&set_cal, &cfg).unwrap();
    let i_10k = res.inspection.grid.nearest_index(10_000.0);
    let delta_10k =
        res_cal.left_correction.correction_db[i_10k] - res.left_correction.correction_db[i_10k];
    assert!(
        (delta_10k - 4.0).abs() < 0.5,
        "IO1/AN2: +4 dB mic cal at 10 kHz must shift IR correction by ~+4 dB, got {delta_10k:+.2} dB"
    );
    // At 32,768 taps (85 ms @ 384 kHz = 1.7 cycles of 20 Hz), truncation + taper energy is ~-69 dB
    // (full 2^19-tap production filters reach <= -100 to -120 dB).
    assert!(
        res.filter_384000.truncation_error_db <= -65.0,
        "truncation_error_db={:.1}",
        res.filter_384000.truncation_error_db
    );
    // Unreferenced sweeps must skip delay folding.
    assert_eq!(
        res.inspection.alignment.delay_source,
        DelaySource::UnreferencedSkipped
    );
    assert_eq!(res.filter_384000.folded_delay_samples, (0.0, 0.0));
}

#[test]
fn c6_lr_level_matching_and_conditional_8fs_delay_folding_and_ap_verify_cross_check() {
    let fs = 48_000u32;
    let fs_f = f64::from(fs);

    // L arrives 12 samples (0.25 ms = 96.0 samples @ 384 kHz) LATER than R,
    // and L is +3.5 dB louder than R with a +8 dB bass mode at 80 Hz!
    let mut ir_l = synth_peaking_ir(fs_f, 80.0, 8.0, 4.0, 16_384, 2_060);
    let scale_l = 10.0_f64.powf(3.5 / 20.0);
    for v in &mut ir_l {
        *v *= scale_l;
    }
    let ir_r = synth_peaking_ir(fs_f, 80.0, 5.0, 4.0, 16_384, 2_048);

    let mut set = MeasurementSet::default();
    set.push(make_meas("L", Channel::Left, fs, ir_l, true));
    set.push(make_meas("R", Channel::Right, fs, ir_r, true));

    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 32_768;
    cfg.target.anchor_mode = TargetAnchorMode::Midband;
    cfg.target.bass_bump_db = 0.0;

    let res = design_stereo_filters(&set, &cfg).unwrap();
    assert_eq!(
        res.inspection.alignment.delay_source,
        DelaySource::TimingReference
    );
    // L arrived 0.25 ms later -> R must be delayed by ~96.0 samples @ 384 kHz (within 1 sample, C6).
    let (dl, dr) = res.filter_384000.folded_delay_samples;
    assert_eq!(dl, 0.0);
    assert!(
        (dr - 96.0).abs() < 1.0,
        "expected ~96 samples R delay @ 384k, got {dr:.2}"
    );

    // Confirm realized impulse peak positions reflect the folded delay within 1 sample!
    let peak_l = argmax_abs(&res.filter_384000.left).unwrap();
    let peak_r = argmax_abs(&res.filter_384000.right).unwrap();
    let diff = (peak_r as isize) - (peak_l as isize);
    assert!(
        (diff - 96).abs() <= 1,
        "C6 impulse peak delay mismatch: peak_l={peak_l}, peak_r={peak_r}, diff={diff}"
    );

    // L/R predicted responses in 200 Hz - 10 kHz must match within +-0.5 dB (C6).
    let mut max_lr_diff = 0.0_f64;
    for (i, &f) in res.inspection.grid.freqs_hz.iter().enumerate() {
        if (200.0..=10_000.0).contains(&f) {
            let d =
                (res.left_correction.predicted_db[i] - res.right_correction.predicted_db[i]).abs();
            if d > max_lr_diff {
                max_lr_diff = d;
            }
        }
    }
    assert!(
        max_lr_diff < 0.5,
        "C6 L/R predicted mismatch {max_lr_diff:.3} dB exceeds 0.5 dB"
    );

    // Realized FIR must load into audiophile-player-dsp UPOLS, agree on G_c to < 1e-12 dB, and match audiophile-player-verify!
    let f384 = &res.filter_384000;
    let prepared =
        PreparedStereoIr::from_stereo_ir("synth-384k", 384_000, &f384.left, &f384.right).unwrap();
    assert!((f384.realized_gains.max_boost_db - prepared.max_boost_db).abs() < 1e-12);

    let mut conv = PartitionedStereoConvolver::new(Arc::new(prepared));
    let mut probe = vec![0.0_f64; 512];
    probe[0] = 1.0;
    let mut out = conv
        .process_block(StereoF64Buffer {
            sample_rate_hz: 384_000,
            left: probe.clone(),
            right: probe.clone(),
        })
        .unwrap();
    let tail = conv.flush().unwrap();
    out.left.extend_from_slice(&tail.left);

    let ref_l = fft_convolve_oneshot(&probe, &f384.left);
    let check_len = out.left.len().min(ref_l.len());
    assert!(check_len >= 512);
    let max_err = out.left[..check_len]
        .iter()
        .zip(ref_l[..check_len].iter())
        .map(|(a, b)| (a - b).abs())
        .fold(0.0_f64, f64::max);
    assert!(
        max_err < 1e-12,
        "UPOLS vs audiophile-player-verify residual={max_err}"
    );
}

#[test]
#[ignore = "local real-data end-to-end 352.8k/384k synthesis test on rs225_2.mdat (requires ROOMFIR_TEST_CORPUS)"]
fn local_rs225_2_mdat_full_8fs_synthesis() {
    let Some(path) =
        support::corpus::find_named("local_rs225_2_mdat_full_8fs_synthesis", "rs225_2.mdat")
    else {
        return;
    };
    let set = load_mdat(&path).unwrap();
    let cfg = RoomfirConfig::default(); // default 2^19 = 524,288 taps (~1.36-1.49 s at 8fS)

    let res = design_stereo_filters(&set, &cfg).unwrap();
    for f in [&res.filter_352800, &res.filter_384000] {
        eprintln!(
            "[{} Hz] taps={} | realized G_c={:.2} dB | L1={:.2} dB | ultra_dev={:.4} dB | trunc={:.1} dB",
            f.sample_rate_hz,
            f.taps,
            f.realized_gains.max_boost_db,
            f.realized_gains.l1_norm_db,
            f.ultrasonic_max_dev_db,
            f.truncation_error_db
        );
        assert!(f.realized_gains.max_boost_db <= cfg.design.max_boost_db + 0.25);
        assert!(f.ultrasonic_max_dev_db < 0.05);
        assert!(f.truncation_error_db < -95.0);
    }
}

#[test]
fn mixed_ir_and_fr_with_crossover_phase_linearize_keeps_lr_peaks_aligned() {
    use roomfir_core::analysis::argmax_abs;
    use roomfir_core::io::FrequencyResponse;

    let sr = 48_000u32;
    let len = 16_384usize;
    let peak = 512usize;
    // Left has a real time-domain IR with an LR4 crossover all-pass at 2.4 kHz (so phase analysis runs).
    let mut imp = vec![0.0_f64; len];
    imp[peak] = 1.0;
    let w0 = 2.0 * std::f64::consts::PI * 2_400.0 / f64::from(sr);
    let alpha = w0.sin() / std::f64::consts::SQRT_2;
    let a0 = 1.0 + alpha;
    let b0 = (1.0 - alpha) / a0;
    let b1 = (-2.0 * w0.cos()) / a0;
    let b2 = 1.0;
    let mut ir_l = vec![0.0_f64; len];
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    for (i, &x0) in imp.iter().enumerate() {
        let y0 = b0 * x0 + b1 * x1 + b2 * x2 - b1 * y1 - b0 * y2;
        ir_l[i] = y0;
        x2 = x1;
        x1 = x0;
        y2 = y1;
        y1 = y0;
    }

    let left_meas = Measurement {
        label: "L_ir".into(),
        channel: Some(Channel::Left),
        sample_rate_hz: Some(sr),
        ir: Some(ir_l),
        ir_peak_index: Some(peak),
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
        position_label: Some("main".into()),
        position_m: None,
        fr: None,
        distortion: None,
    };

    // Right is an FR-only text measurement (no IR -> `inspection.right.phase` is `None`).
    let right_meas = Measurement {
        label: "R_fr_only".into(),
        channel: Some(Channel::Right),
        sample_rate_hz: None,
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
        position_label: Some("main".into()),
        position_m: None,
        fr: Some(FrequencyResponse {
            freqs_hz: vec![20.0, 100.0, 500.0, 1000.0, 5000.0, 20000.0],
            spl_db: vec![75.0; 6],
            phase_deg: None,
        }),
        distortion: None,
    };

    let set = MeasurementSet {
        left: vec![left_meas],
        right: vec![right_meas],
        unassigned: vec![],
    };

    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 65_536;
    cfg.design.crossover_phase_linearize = true;
    cfg.design.crossover_hz_override = Some(2_400.0);
    cfg.design.crossover_phase_bulk_delay_ms = 8.0;

    let design = design_stereo_filters(&set, &cfg).expect("mixed IR/FR design");
    assert!(design.inspection.left.phase.is_some());
    assert!(design.inspection.right.phase.is_none());

    for f in [&design.filter_352800, &design.filter_384000] {
        let expected_bulk = (0.008 * f64::from(f.sample_rate_hz)).round();
        assert!(
            (f.folded_delay_samples.0 - expected_bulk).abs() <= 1.0,
            "{} Hz: left folded_delay={} expected ~{expected_bulk}",
            f.sample_rate_hz,
            f.folded_delay_samples.0
        );
        assert!(
            (f.folded_delay_samples.1 - expected_bulk).abs() <= 1.0,
            "{} Hz: right folded_delay={} expected ~{expected_bulk} (must NOT be 0!)",
            f.sample_rate_hz,
            f.folded_delay_samples.1
        );
        let pk_l = argmax_abs(&f.left).expect("left peak");
        let pk_r = argmax_abs(&f.right).expect("right peak");
        let diff_ms = ((pk_l as isize - pk_r as isize).unsigned_abs() as f64) * 1000.0
            / f64::from(f.sample_rate_hz);
        assert!(
            diff_ms < 0.5,
            "{} Hz: mixed IR/FR L/R peak mismatch = {diff_ms:.3} ms (pk_l={pk_l}, pk_r={pk_r})",
            f.sample_rate_hz
        );
    }
}

#[test]
fn review_min_phase_synthesis_realizes_magnitude_and_causal_cepstrum() {
    use audiophile_player_dsp::phase::min_phase_spectrum_from_mag;
    use realfft::RealFftPlanner;
    use realfft::num_complex::Complex;
    use roomfir_core::analysis::LogFreqGrid;
    use roomfir_core::design::kirkeby::CorrectionCurve;
    use roomfir_core::design::synthesize::synthesize_channel_min_phase;
    use roomfir_core::report::criteria::realized_response_db_on_grid;

    let grid = LogFreqGrid::standard_audio();
    let freqs = &grid.freqs_hz;
    let taps = 32_768usize;
    let target_sr = 384_000u32;
    let meas_sr = 48_000u32;

    // Deterministic SplitMix64 generator for seeded smooth correction curves.
    let mut rng_state = 0x51A7_C3E5_0001u64;
    let next_u64 = |state: &mut u64| -> u64 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let next_range = |state: &mut u64, lo: f64, hi: f64| -> f64 {
        let u = ((next_u64(state) >> 11) as f64) / ((1u64 << 53) as f64);
        lo + (hi - lo) * u
    };

    let n_fft = taps * 4;
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(n_fft);
    let c2r = planner.plan_fft_inverse(n_fft);
    let mut fwd_scratch = r2c.make_scratch_vec();
    let mut inv_scratch = c2r.make_scratch_vec();

    for case in 0..4 {
        let n_bumps = 1 + (next_u64(&mut rng_state) % 6) as usize;
        let mut corr_db = vec![0.0_f64; freqs.len()];
        for _ in 0..n_bumps {
            let f0 = (60.0_f64.ln()
                + next_range(&mut rng_state, 0.0, 1.0) * (12_000.0_f64 / 60.0).ln())
            .exp();
            let sigma_oct = next_range(&mut rng_state, 0.25, 0.8);
            let gain = next_range(&mut rng_state, -10.0, 3.0);
            for (i, &f) in freqs.iter().enumerate() {
                let d = (f / f0).log2() / sigma_oct;
                corr_db[i] += gain * (-0.5 * d * d).exp();
            }
        }
        // Taper smoothly to 0 dB at the band edges (matching Kirkeby's C7 envelope).
        for (i, &f) in freqs.iter().enumerate() {
            let edge_hi = if f > 16_000.0 {
                let t = ((f - 16_000.0) / 4_000.0).clamp(0.0, 1.0);
                0.5 * (1.0 + (PI * t).cos())
            } else {
                1.0
            };
            let edge_lo = if f < 30.0 {
                let t = ((30.0 - f) / 10.0).clamp(0.0, 1.0);
                0.5 * (1.0 + (PI * t).cos())
            } else {
                1.0
            };
            corr_db[i] = (corr_db[i] * edge_hi * edge_lo).clamp(-15.0, 4.0);
        }
        let corr_lin: Vec<f64> = corr_db.iter().map(|&d| 10.0_f64.powf(d / 20.0)).collect();
        let max_boost = corr_db.iter().copied().fold(0.0_f64, f64::max);
        let max_cut = corr_db.iter().copied().fold(0.0_f64, f64::min);
        let corr = CorrectionCurve {
            freqs_hz: freqs.clone(),
            correction_db: corr_db.clone(),
            correction_linear: corr_lin,
            predicted_db: vec![75.0; freqs.len()],
            effective_boost_cap_db: vec![4.0; freqs.len()],
            max_boost_db: max_boost,
            max_cut_db: max_cut,
            subsonic_hpf_hz: None,
            modal_notches: Vec::new(),
            modal_notches_db: vec![0.0; freqs.len()],
        };

        let (fir, trunc_err_db, _ultra_dev_db) =
            synthesize_channel_min_phase(&corr, meas_sr, target_sr, taps, 0.0, 0.0).unwrap();

        // 1. Realized magnitude on 20 Hz..20 kHz matches requested CorrectionCurve.
        let realized = realized_response_db_on_grid(&fir, target_sr, freqs).unwrap();
        let trunc_ripple_db = 20.0 * (1.0 + 10.0_f64.powf(trunc_err_db / 20.0)).log10();
        let mag_tol = 0.10_f64.max(trunc_ripple_db + 0.02);
        let mut max_err = 0.0_f64;
        for (i, &f) in freqs.iter().enumerate() {
            if (20.0..=20_000.0).contains(&f) {
                let err = (realized[i] - corr_db[i]).abs();
                if err > max_err {
                    max_err = err;
                }
            }
        }
        assert!(
            max_err <= mag_tol,
            "case {case}: realized mag err {max_err:.4} dB > tol {mag_tol:.4} dB (trunc={trunc_err_db:.1} dB)"
        );

        // 2. Minimum-phase verification: reconstructing the causal minimum-phase impulse from
        //    |FFT(fir)| via Hilbert cepstrum matches `fir` directly (anti-causal / excess-phase
        //    energy ratio < 1e-6).
        let mut padded = vec![0.0_f64; n_fft];
        padded[..taps].copy_from_slice(&fir);
        let mut spec = r2c.make_output_vec();
        r2c.process_with_scratch(&mut padded, &mut spec, &mut fwd_scratch)
            .unwrap();
        let mags: Vec<f64> = spec.iter().map(|c| c.norm().max(1e-15)).collect();
        let mut mp_spec = min_phase_spectrum_from_mag(&mags).unwrap();
        let mut mp_time = vec![0.0_f64; n_fft];
        c2r.process_with_scratch(&mut mp_spec, &mut mp_time, &mut inv_scratch)
            .unwrap();
        let inv_n = 1.0 / (n_fft as f64);
        for v in &mut mp_time {
            *v *= inv_n;
        }
        let total_e: f64 = fir.iter().map(|v| v * v).sum();
        let diff_e: f64 = fir
            .iter()
            .zip(mp_time[..taps].iter())
            .map(|(a, b)| (a - b) * (a - b))
            .sum();
        let excess_ratio = diff_e / total_e.max(1e-30);
        assert!(
            excess_ratio < 1e-6,
            "case {case}: synthesized FIR deviates from causal minimum-phase (excess_ratio={excess_ratio:.3e})"
        );

        // 3. Partial-energy dominance: cumulative energy within the first 1 ms of the min-phase
        //    FIR is >= that of a linear-phase FIR with the identical magnitude spectrum.
        let mut lin_spec: Vec<Complex<f64>> = mags
            .iter()
            .enumerate()
            .map(|(k, &m)| {
                let half_shift = -PI * (k as f64) * ((taps as f64) / (n_fft as f64));
                Complex::new(m * half_shift.cos(), m * half_shift.sin())
            })
            .collect();
        lin_spec[0].im = 0.0;
        let last = lin_spec.len() - 1;
        lin_spec[last].im = 0.0;
        let mut lin_time = vec![0.0_f64; n_fft];
        c2r.process_with_scratch(&mut lin_spec, &mut lin_time, &mut inv_scratch)
            .unwrap();
        for v in &mut lin_time {
            *v *= inv_n;
        }
        let lin_fir = &lin_time[..taps];
        let one_ms = ((0.001 * f64::from(target_sr)).round() as usize).min(taps);
        let mp_1ms: f64 = fir[..one_ms].iter().map(|v| v * v).sum::<f64>() / total_e.max(1e-30);
        let lin_total: f64 = lin_fir.iter().map(|v| v * v).sum();
        let lin_1ms: f64 =
            lin_fir[..one_ms].iter().map(|v| v * v).sum::<f64>() / lin_total.max(1e-30);
        assert!(
            mp_1ms >= lin_1ms,
            "case {case}: min-phase 1 ms energy ({mp_1ms:.6}) < linear-phase 1 ms energy ({lin_1ms:.6})"
        );
        assert!(
            mp_1ms > 0.5,
            "case {case}: min-phase FIR should concentrate most energy within 1 ms, got {mp_1ms:.4}"
        );
    }
}
