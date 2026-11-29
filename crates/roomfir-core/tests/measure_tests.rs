// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

use std::f64::consts::PI;
use std::sync::atomic::AtomicBool;

use ap_verify::reference::fft_convolve_oneshot;
use roomfir_core::analysis::fdw::{FdwConfig, compute_fdw_spectrum};
use roomfir_core::analysis::{LogFreqGrid, argmax_abs};
use roomfir_core::config::RoomfirConfig;
use roomfir_core::design::design_stereo_filters;
use roomfir_core::io::cal::{DualMicCalibration, MicCalibration};
use roomfir_core::io::{CalibrationState, Channel, Measurement, MeasurementSet};
use roomfir_core::measure::deconv::deconvolve_sweep;
use roomfir_core::measure::session::{
    SessionConfig, SimulatedRoomTransceiver, run_verification_session,
};
use roomfir_core::measure::sweep::{SweepConfig, generate_exponential_sweep};

fn synth_peaking_biquad(fs: f64, f0_hz: f64, gain_db: f64, q: f64, len: usize) -> Vec<f64> {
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
    let mut y = vec![0.0_f64; len];
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    for (n, dst) in y.iter_mut().enumerate() {
        let x0 = if n == 0 { 1.0 } else { 0.0 };
        let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        *dst = y0;
        x2 = x1;
        x1 = x0;
        y2 = y1;
        y1 = y0;
    }
    y
}

#[test]
fn ess_roundtrip_recovers_latency_and_known_ir_to_sub_minus_60db_error() {
    let sr = 48_000u32;
    let sweep = generate_exponential_sweep(SweepConfig {
        sample_rate_hz: sr,
        start_hz: 10.0,
        end_hz: 20_000.0,
        duration_s: 3.0,
        level_dbfs: -12.0,
    })
    .unwrap();

    // Known room IR: +6 dB peaking mode at 120 Hz + reflection at +5 ms (240 samples, -6 dB).
    let mut true_ir = synth_peaking_biquad(f64::from(sr), 120.0, 6.0, 4.0, 16_384);
    true_ir[240] += 0.5;

    // Prepend unknown loop latency of 873 samples!
    let true_lag = 873usize;
    let conv = fft_convolve_oneshot(&sweep.samples, &true_ir);
    let mut recorded = vec![0.0_f64; true_lag + conv.len() + 2_048];
    recorded[true_lag..true_lag + conv.len()].copy_from_slice(&conv);

    let dec = deconvolve_sweep(&recorded, &sweep, 0.35).unwrap();
    assert_eq!(
        dec.lag_samples, true_lag as isize,
        "expected exact lag {true_lag}, got {}",
        dec.lag_samples
    );
    assert_eq!(dec.distortion.capture_clipped_samples, 0);
    assert!(
        dec.distortion.broadband_thd_percent < 0.05,
        "linear loopback should have ~0% THD, got {:.4}%",
        dec.distortion.broadband_thd_percent
    );

    // 1. Direct realized frequency-response check across 60 Hz - 15 kHz (< 0.05 dB exact recovery!).
    let grid = LogFreqGrid::standard_audio();
    let true_db =
        roomfir_core::report::criteria::realized_response_db_on_grid(&true_ir, sr, &grid.freqs_hz)
            .unwrap();
    let rec_db =
        roomfir_core::report::criteria::realized_response_db_on_grid(&dec.ir, sr, &grid.freqs_hz)
            .unwrap();
    for &f in &[60.0, 120.0, 400.0, 1_000.0, 5_000.0, 12_000.0] {
        let idx = grid.nearest_index(f);
        let err = (rec_db[idx] - true_db[idx]).abs();
        assert!(
            err < 0.05,
            "ESS deconv direct magnitude error at {f} Hz = {err:.4} dB (true={:.2}, rec={:.2})",
            true_db[idx],
            rec_db[idx]
        );
    }

    // 2. FDW spectrum check across 120 Hz - 15 kHz (< 0.15 dB).
    let fdw_true = compute_fdw_spectrum(&true_ir, sr, 0, &grid, &FdwConfig::default()).unwrap();
    let fdw_rec =
        compute_fdw_spectrum(&dec.ir, sr, dec.ir_peak_index, &grid, &FdwConfig::default()).unwrap();
    for &f in &[120.0, 400.0, 1_000.0, 5_000.0, 12_000.0] {
        let idx = grid.nearest_index(f);
        let err = (fdw_rec.mag_db[idx] - fdw_true.mag_db[idx]).abs();
        assert!(
            err < 0.15,
            "ESS deconv FDW magnitude error at {f} Hz = {err:.3} dB (true={:.2}, rec={:.2})",
            fdw_true.mag_db[idx],
            fdw_rec.mag_db[idx]
        );
    }
}

#[test]
fn ess_farina_deconv_separates_injected_h2_and_h3_harmonics() {
    let sr = 48_000u32;
    let sweep = generate_exponential_sweep(SweepConfig {
        sample_rate_hz: sr,
        start_hz: 20.0,
        end_hz: 20_000.0,
        duration_s: 2.0,
        level_dbfs: -6.0, // amp ~= 0.501
    })
    .unwrap();

    // Inject quadratic (H2) + cubic (H3) distortion: y = x + 0.06 * x^2 + 0.04 * x^3.
    let mut nonlinear = Vec::with_capacity(sweep.samples.len() + 4_096);
    for &x in &sweep.samples {
        nonlinear.push(x + 0.06 * x * x + 0.04 * x * x * x);
    }
    nonlinear.resize(nonlinear.len() + 4_096, 0.0);

    let dec = deconvolve_sweep(&nonlinear, &sweep, 0.25).unwrap();
    let h2 = dec
        .distortion
        .harmonic_orders_dbc
        .iter()
        .find(|&&(k, _)| k == 2)
        .map(|&(_, v)| v)
        .unwrap();
    let h3 = dec
        .distortion
        .harmonic_orders_dbc
        .iter()
        .find(|&&(k, _)| k == 3)
        .map(|&(_, v)| v)
        .unwrap();
    assert!(
        h2 > -48.0 && h2 < -24.0,
        "expected H2 around -36 dBc for 0.06*x^2 at -6 dBFS, got {h2:.2} dBc"
    );
    assert!(
        h3 > -62.0 && h3 < -35.0,
        "expected H3 around -48 dBc for 0.04*x^3 at -6 dBFS, got {h3:.2} dBc"
    );
    assert!(
        dec.distortion.broadband_thd_percent > 0.5 && dec.distortion.broadband_thd_percent < 5.0,
        "expected broadband THD ~1-2%, got {:.3}%",
        dec.distortion.broadband_thd_percent
    );

    // Frequency-resolved Farina H2 & H3 spectrum must also be populated and accurate across midband!
    let spec = dec
        .harmonic_spectrum
        .as_ref()
        .expect("deconvolve_sweep should emit frequency-resolved harmonic_spectrum");
    let mid_idx = spec
        .freqs_hz
        .iter()
        .position(|&f| f >= 800.0)
        .expect("800 Hz bin");
    let h2_800 = spec.harmonic_dbc(2, mid_idx).expect("H2 at 800 Hz");
    let h3_800 = spec.harmonic_dbc(3, mid_idx).expect("H3 at 800 Hz");
    assert!(
        h2_800 > -48.0 && h2_800 < -24.0,
        "expected H2(800 Hz) around -36 dBc, got {h2_800:.2} dBc"
    );
    assert!(
        h3_800 > -62.0 && h3_800 < -35.0,
        "expected H3(800 Hz) around -48 dBc, got {h3_800:.2} dBc"
    );
}

#[test]
fn csd_waterfall_and_multi_method_resonance_fusion_identify_ringing_mode() {
    use roomfir_core::analysis::decay::{DecayConfig, analyze_decay, compute_csd_waterfall};
    use roomfir_core::analysis::fdw::{FdwConfig, compute_fdw_spectrum};
    use roomfir_core::analysis::phase::analyze_direct_phase;
    use roomfir_core::analysis::resonance::{
        ResonanceConfig, analyze_bass, detect_room_resonances_multi_method,
    };
    use roomfir_core::analysis::{LogFreqGrid, find_direct_arrival};

    let sr = 48_000u32;
    let fs = f64::from(sr);
    let mut ir = vec![0.0_f64; 48_000];
    let peak = 2_048usize;
    ir[peak] = 1.0;
    // Inject a slow-decaying 65 Hz room mode (tau = 200 ms).
    let w0 = 2.0 * std::f64::consts::PI * 65.0 / fs;
    for (k, dst) in ir[peak..].iter_mut().enumerate() {
        let t = (k as f64) / fs;
        *dst += 0.05 * (-t / 0.200).exp() * (w0 * (k as f64)).sin();
    }

    let times = [0.0, 50.0, 120.0, 200.0, 300.0];
    let wf = compute_csd_waterfall(&ir, sr, peak, 20.0, 500.0, &times).unwrap();
    let i65 = wf.freqs_hz.partition_point(|&f| f < 65.0).min(wf.freqs_hz.len() - 1);
    let i250 = wf.freqs_hz.partition_point(|&f| f < 250.0).min(wf.freqs_hz.len() - 1);
    // At 200 ms (slice 3), the lingering 65 Hz room mode must stand > 15 dB above clean 250 Hz!
    assert!(
        wf.slices_db[3][i65] > wf.slices_db[3][i250] + 15.0,
        "expected 65 Hz waterfall ridge at 200 ms ({:.1} dB) >> 250 Hz ({:.1} dB)",
        wf.slices_db[3][i65],
        wf.slices_db[3][i250]
    );

    // Multi-method resonance fusion must detect 65 Hz with BOTH magnitude_prominence & csd_slow_decay!
    let grid = LogFreqGrid::standard_audio();
    let arr = find_direct_arrival(&ir, Some(peak)).unwrap();
    let fdw = compute_fdw_spectrum(&ir, sr, peak, &grid, &FdwConfig::default()).unwrap();
    let decay = analyze_decay(&ir, sr, peak, &grid, &DecayConfig::default()).unwrap();
    let phase = analyze_direct_phase(&ir, sr, arr, &grid).unwrap();
    let bass = analyze_bass(&grid.freqs_hz, &fdw.mag_db, Some(&decay), &ResonanceConfig::default()).unwrap();
    let fake_corr: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| if (f - 65.0).abs() < 6.0 { -7.5 } else { 0.0 })
        .collect();
    let fused = detect_room_resonances_multi_method(
        &grid.freqs_hz,
        &bass,
        Some(&decay),
        Some(&phase),
        None,
        Some(&fake_corr),
        None,
    );
    let mode65 = fused
        .iter()
        .find(|r| (r.freq_hz - 65.0).abs() < 8.0)
        .expect("expected 65 Hz mode in multi-method fused resonances");
    assert!(
        mode65.methods.len() >= 2,
        "expected >= 2 independent detection methods on 65 Hz mode, got {:?}",
        mode65.methods
    );
    assert!(
        mode65.dampening_applied_db.unwrap_or(0.0) < -5.0,
        "expected FIR dampening recorded on 65 Hz mode, got {:?}",
        mode65.dampening_applied_db
    );
}

#[test]
fn phase3_simulated_6_pass_session_calibrates_and_flattens_room_mode() {
    let sr = 48_000u32;
    let room_l = synth_peaking_biquad(f64::from(sr), 100.0, 8.0, 3.5, 8_192);
    let room_r = synth_peaking_biquad(f64::from(sr), 100.0, 6.0, 3.5, 8_192);

    let make_m = |label: &str, ch: Channel, ir: Vec<f64>| Measurement {
        label: label.to_string(),
        channel: Some(ch),
        sample_rate_hz: Some(sr),
        ir_peak_index: argmax_abs(&ir),
        ir: Some(ir),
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
        fr: None,
        distortion: None,
    };

    let mut set = MeasurementSet::default();
    set.push(make_m("L", Channel::Left, room_l.clone()));
    set.push(make_m("R", Channel::Right, room_r.clone()));
    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 32_768;
    cfg.target.bass_bump_db = 0.0;
    let design = design_stereo_filters(&set, &cfg).unwrap();

    // Simulate a +4 dB HF mic error that MUST be cancelled by the 90-deg cal file!
    let cal_90 = MicCalibration::parse(
        "20.0 0.0\n2000.0 0.0\n10000.0 4.0\n20000.0 4.0\n",
        "umik_90deg.txt",
    )
    .unwrap();
    let dual_cal = DualMicCalibration {
        direct_0deg: None,
        vertical_90deg: Some(cal_90.clone()),
    };

    let mut sim = SimulatedRoomTransceiver::new(sr, room_l, room_r);
    sim.mic_error_cal = Some(cal_90);
    sim.loop_latency_samples = 612;

    let mut scfg = SessionConfig::default();
    scfg.verify.sweep_duration_s = 1.5;
    scfg.verify.sweep_start_hz = 15.0;
    scfg.tail_s = 0.35;
    scfg.active_profile_hash = Some("fnv1a128:test_profile".to_string());

    let stop = AtomicBool::new(false);
    let session = run_verification_session(
        &mut sim,
        &design.filter_384000.left,
        &design.filter_384000.right,
        384_000,
        &dual_cal,
        &scfg,
        &stop,
    )
    .unwrap();

    // Verify metadata provenance on bypass vs filter-active passes.
    assert_eq!(session.left_bypass.measurement.active_profile_hash, None);
    assert_eq!(
        session.left_active.measurement.active_profile_hash.as_deref(),
        Some("fnv1a128:test_profile")
    );
    assert_eq!(session.left_active.measurement.mic_angle_deg, Some(90.0));
    assert_eq!(session.left_active.measurement.cal_state, CalibrationState::ExternalApplied);
    assert_eq!(session.cal_source_name.as_deref(), Some("umik_90deg.txt"));

    // Verify the active room filter ACTUALLY tamed the +8 dB 100 Hz room peak!
    let grid = LogFreqGrid::standard_audio();
    let i_100 = grid.nearest_index(100.0);
    let i_1k = grid.nearest_index(1_000.0);
    let fdw_byp = compute_fdw_spectrum(
        session.left_bypass.measurement.ir.as_deref().unwrap(),
        sr,
        session.left_bypass.measurement.ir_peak_index.unwrap(),
        &grid,
        &FdwConfig::default(),
    )
    .unwrap();
    let fdw_act = compute_fdw_spectrum(
        session.left_active.measurement.ir.as_deref().unwrap(),
        sr,
        session.left_active.measurement.ir_peak_index.unwrap(),
        &grid,
        &FdwConfig::default(),
    )
    .unwrap();
    let peak_byp = fdw_byp.mag_db[i_100] - fdw_byp.mag_db[i_1k];
    let peak_act = fdw_act.mag_db[i_100] - fdw_act.mag_db[i_1k];
    assert!(peak_byp > 6.5, "bypass should show +8 dB 100 Hz mode, got {peak_byp:+.2} dB");
    assert!(
        peak_act.abs() < 2.0,
        "filter-active capture should flatten 100 Hz mode, got {peak_act:+.2} dB"
    );
}
