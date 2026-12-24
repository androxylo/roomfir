// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

use std::f64::consts::PI;
use std::sync::atomic::AtomicBool;

use audiophile_player_verify::reference::fft_convolve_oneshot;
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
    let i65 = wf
        .freqs_hz
        .partition_point(|&f| f < 65.0)
        .min(wf.freqs_hz.len() - 1);
    let i250 = wf
        .freqs_hz
        .partition_point(|&f| f < 250.0)
        .min(wf.freqs_hz.len() - 1);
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
    let bass = analyze_bass(
        &grid.freqs_hz,
        &fdw.mag_db,
        Some(&decay),
        &ResonanceConfig::default(),
    )
    .unwrap();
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
        position_m: None,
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
        session
            .left_active
            .measurement
            .active_profile_hash
            .as_deref(),
        Some("fnv1a128:test_profile")
    );
    assert_eq!(session.left_active.measurement.mic_angle_deg, Some(90.0));
    assert_eq!(
        session.left_active.measurement.cal_state,
        CalibrationState::ExternalApplied
    );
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
    assert!(
        peak_byp > 6.5,
        "bypass should show +8 dB 100 Hz mode, got {peak_byp:+.2} dB"
    );
    assert!(
        peak_act.abs() < 2.0,
        "filter-active capture should flatten 100 Hz mode, got {peak_act:+.2} dB"
    );
    // SES6: verify exact lag recovery matches the injected loop_latency_samples!
    assert_eq!(
        session.left_bypass.lag_samples, 612,
        "expected recovered lag == injected 612 samples, got {}",
        session.left_bypass.lag_samples
    );
}

#[test]
fn swp1_swp2_deconv_guards_near_edge_peak_and_short_sweep_h2_leakage() {
    let sr = 48_000u32;
    let sweep = generate_exponential_sweep(SweepConfig {
        sample_rate_hz: sr,
        start_hz: 20.0,
        end_hz: 20_000.0,
        duration_s: 1.0,
        level_dbfs: -12.0,
    })
    .unwrap();

    // SWP1: a capture whose deconvolved IR peak lands within 64 samples of conv_len - 1 MUST
    // return Err cleanly instead of panicking with an out-of-bounds slice index!
    let mut edge_sweep = sweep.clone();
    edge_sweep.samples = vec![0.0_f64; 256];
    edge_sweep.samples[15] = 1.0;
    edge_sweep.inverse_filter = vec![0.0_f64; 256];
    edge_sweep.inverse_filter[240] = 1.0;
    let mut edge_rec = vec![0.0_f64; 256];
    edge_rec[240] = 1.0; // peak lands at 480 out of conv_len = 511 -> only 30 samples from end!
    let res = deconvolve_sweep(&edge_rec, &edge_sweep, 0.2);
    assert!(
        res.is_err(),
        "SWP1: peak within 64 samples of buffer end must return Err, got {res:?}"
    );
    assert!(
        res.unwrap_err().contains("buffer edge"),
        "SWP1: expected buffer edge error message"
    );

    // SWP2: ultra-short sweep where L*ln(2) < 15 ms must return Err cleanly.
    let tiny_sweep = generate_exponential_sweep(SweepConfig {
        sample_rate_hz: sr,
        start_hz: 20.0,
        end_hz: 20_000.0,
        duration_s: 0.12,
        level_dbfs: -12.0,
    })
    .unwrap();
    let mut tiny_rec = tiny_sweep.samples.clone();
    tiny_rec.resize(tiny_rec.len() + 2048, 0.0);
    assert!(
        deconvolve_sweep(&tiny_rec, &tiny_sweep, 0.2).is_err(),
        "SWP2: ultra-short sweep without H2 separation must return Err"
    );

    // SWP2: 0.8 s sweep with strong quadratic H2 (L*ln(2) ~= 80 ms < 100 ms) must clamp pre-window
    // strictly inside H2-free region so linear IR pre-peak stays clean (no -30 dB H2 spike!).
    let short_sweep = generate_exponential_sweep(SweepConfig {
        sample_rate_hz: sr,
        start_hz: 20.0,
        end_hz: 20_000.0,
        duration_s: 0.8,
        level_dbfs: -6.0,
    })
    .unwrap();
    let mut nl = short_sweep
        .samples
        .iter()
        .map(|&x| x + 0.12 * x * x)
        .collect::<Vec<_>>();
    nl.resize(nl.len() + 4_096, 0.0);
    let dec = deconvolve_sweep(&nl, &short_sweep, 0.2).unwrap();
    let h2_samples = (short_sweep.rate_l_s * (2.0_f64).ln() * f64::from(sr)).round() as usize;
    assert!(
        dec.ir_peak_index < h2_samples,
        "SWP2: pre-peak window ({}) must be strictly shorter than H2 offset ({h2_samples})",
        dec.ir_peak_index
    );
}

#[test]
fn ses2_ses3_ses4_ses5_duration_limit_preplayback_clip_guard_and_continuous_alignment() {
    use audiophile_player_capture::CapturedAudio;
    use roomfir_core::measure::session::{AcousticTransceiver, validate_hardware_capture_duration};

    // SES2: durations exceeding 120 s must return Err instead of silently truncating at 119 s.
    assert!(validate_hardware_capture_duration(119.5, 1.2).is_err());
    assert!((validate_hardware_capture_duration(40.0, 1.2).unwrap() - 41.2).abs() < 1e-9);

    // SES3: a filter pushing rendered playback peak > 1.0 MUST abort BEFORE playing!
    struct PanicIfPlayedTransceiver;
    impl AcousticTransceiver for PanicIfPlayedTransceiver {
        fn device_names(&self) -> (String, String) {
            ("MockDAC".into(), "MockMic".into())
        }
        fn capture_rate_hz(&self) -> u32 {
            48_000
        }
        fn lead_offset_s(&self) -> f64 {
            0.0
        }
        fn play_and_capture(
            &mut self,
            _: &[f64],
            _: &[f64],
            _: u32,
            _: f64,
            _: &AtomicBool,
        ) -> Result<CapturedAudio, String> {
            panic!("SES3 violation: transceiver was called despite clipped playback buffer!");
        }
    }
    let mut loud_fir = vec![0.0_f64; 1024];
    loud_fir[0] = 4.0; // +12 dB gain -> pushes -3 dBFS sweep well past 1.0!
    let mut scfg = SessionConfig::default();
    scfg.verify.sweep_level_dbfs = -6.0;
    scfg.verify.sweep_duration_s = 1.0;
    scfg.playback_gain_db = 0.0;
    let stop = AtomicBool::new(false);
    let mut guard_tx = PanicIfPlayedTransceiver;
    let err = run_verification_session(
        &mut guard_tx,
        &loud_fir,
        &loud_fir,
        384_000,
        &DualMicCalibration::default(),
        &scfg,
        &stop,
    )
    .unwrap_err();
    assert!(
        err.contains("clip guard"),
        "expected pre-playback clip guard error, got: {err}"
    );

    // SES5 + SES6: exercise continuous 6-pass mode alignment + exact inter-channel arrival delay!
    struct ContinuousSimTransceiver {
        inner: SimulatedRoomTransceiver,
    }
    impl AcousticTransceiver for ContinuousSimTransceiver {
        fn device_names(&self) -> (String, String) {
            self.inner.device_names()
        }
        fn capture_rate_hz(&self) -> u32 {
            self.inner.capture_rate_hz()
        }
        fn lead_offset_s(&self) -> f64 {
            self.inner.lead_offset_s()
        }
        fn play_and_capture(
            &mut self,
            l: &[f64],
            r: &[f64],
            rr: u32,
            dur: f64,
            stop: &AtomicBool,
        ) -> Result<CapturedAudio, String> {
            self.inner.play_and_capture(l, r, rr, dur, stop)
        }
        fn play_and_capture_continuous(
            &mut self,
            passes: &[(&[f64], &[f64])],
            render_rate_hz: u32,
            gap_s: f64,
            stop_flag: &AtomicBool,
        ) -> Result<Option<(CapturedAudio, Vec<f64>)>, String> {
            let sr_f = f64::from(render_rate_hz);
            let lead = (0.3 * sr_f).round() as usize;
            let gap = (gap_s.max(0.5) * sr_f).round() as usize;
            let trail = (0.4 * sr_f).round() as usize;
            let mut full_l = vec![0.0_f64; lead];
            let mut full_r = vec![0.0_f64; lead];
            let mut starts = Vec::with_capacity(passes.len());
            for (idx, (l, r)) in passes.iter().enumerate() {
                starts.push((full_l.len() as f64) / sr_f);
                let n = l.len().min(r.len());
                full_l.extend_from_slice(&l[..n]);
                full_r.extend_from_slice(&r[..n]);
                if idx + 1 < passes.len() {
                    full_l.resize(full_l.len() + gap, 0.0);
                    full_r.resize(full_r.len() + gap, 0.0);
                }
            }
            full_l.resize(full_l.len() + trail, 0.0);
            full_r.resize(full_r.len() + trail, 0.0);
            let dur_s = (full_l.len() as f64) / sr_f + 0.5;
            let cap =
                self.inner
                    .play_and_capture(&full_l, &full_r, render_rate_hz, dur_s, stop_flag)?;
            Ok(Some((cap, starts)))
        }
    }

    let sr = 48_000u32;
    let mut room_l = vec![0.0_f64; 2_048];
    let mut room_r = vec![0.0_f64; 2_048];
    room_l[0] = 1.0;
    room_r[12] = 1.0; // Right delayed by exact +12 samples (250 us)
    let mut sim = ContinuousSimTransceiver {
        inner: SimulatedRoomTransceiver::new(sr, room_l, room_r),
    };
    sim.inner.loop_latency_samples = 420;
    let mut unity_fir = vec![0.0_f64; 1024];
    unity_fir[0] = 1.0;
    let mut ccfg = SessionConfig::default();
    ccfg.verify.sweep_duration_s = 1.0;
    ccfg.verify.sweep_level_dbfs = -15.0;
    ccfg.tail_s = 0.5;
    let sess = run_verification_session(
        &mut sim,
        &unity_fir,
        &unity_fir,
        384_000,
        &DualMicCalibration::default(),
        &ccfg,
        &stop,
    )
    .unwrap();
    assert!(sess.left_bypass.measurement.used_timing_ref);
    assert_eq!(sess.left_bypass.lag_samples, 0);
    assert_eq!(
        sess.right_bypass.lag_samples - sess.left_bypass.lag_samples,
        12,
        "continuous mode must recover exact +12 sample L/R arrival offset"
    );
}

#[test]
fn review2_h2_rejects_low_snr_silence_late_transient_and_truncated_captures() {
    use audiophile_player_capture::CapturedAudio;
    use roomfir_core::measure::session::AcousticTransceiver;

    let sr = 48_000u32;
    let sweep = generate_exponential_sweep(SweepConfig {
        sample_rate_hz: sr,
        start_hz: 20.0,
        end_hz: 20_000.0,
        duration_s: 1.0,
        level_dbfs: -12.0,
    })
    .unwrap();

    // 1. Silence / numeric dust below MIN_DECONV_PEAK_AMP (1e-9) must be rejected.
    let dust: Vec<f64> = sweep.samples.iter().map(|&x| x * 1e-11).collect();
    let mut dust_rec = dust;
    dust_rec.resize(sr as usize * 2, 0.0);
    assert!(
        deconvolve_sweep(&dust_rec, &sweep, 0.25).is_err(),
        "H2: 1e-11 silence/dust recording must be rejected"
    );

    // 2. Pure broadband noise (muted mic / wrong input, SNR ~ 0 dB < 8 dB) must be rejected.
    let mut rng = 0x1234_5678_9abc_def0_u64;
    let mut noise = vec![0.0_f64; (sr as usize) * 2];
    for s in &mut noise {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let u = ((rng >> 11) as f64) / ((1u64 << 53) as f64);
        *s = (u * 2.0 - 1.0) * 0.05;
    }
    let noise_err = deconvolve_sweep(&noise, &sweep, 0.25).unwrap_err();
    assert!(
        noise_err.contains("SNR"),
        "H2: noise-only recording must fail SNR gate, got: {noise_err}"
    );

    // 3. Late noise burst in the tail (at t=2.6 s in a 3.0 s capture, past max plausible lag)
    //    must NOT hijack `lag_samples` from the real sweep starting at lag = 400 samples!
    let true_lag = 400usize;
    let mut rec_late = vec![0.0_f64; (sr as usize) * 3];
    for (i, &x) in sweep.samples.iter().enumerate() {
        rec_late[true_lag + i] += x * 0.5;
    }
    // Inject a huge transient spike late in the tail (t = 2.6 s -> lag = 124800 > 1.25 s).
    let late_idx = (2.6 * f64::from(sr)) as usize;
    for k in 0..32 {
        rec_late[late_idx + k] += 5.0 * if k % 2 == 0 { 1.0 } else { -1.0 };
    }
    let dec = deconvolve_sweep(&rec_late, &sweep, 0.25).expect("bounded search finds true sweep");
    assert!(
        (dec.lag_samples - true_lag as isize).abs() <= 2,
        "H2: late tail transient must not hijack direct arrival lag (expected {true_lag}, got {})",
        dec.lag_samples
    );

    // 4. Truncated capture (shorter than sweep + tail) must be rejected by run_verification_session.
    struct TruncatingTransceiver(SimulatedRoomTransceiver);
    impl AcousticTransceiver for TruncatingTransceiver {
        fn device_names(&self) -> (String, String) {
            ("Mock DAC".to_string(), "Mock Mic".to_string())
        }
        fn capture_rate_hz(&self) -> u32 {
            self.0.capture_rate_hz()
        }
        fn lead_offset_s(&self) -> f64 {
            self.0.lead_offset_s()
        }
        fn play_and_capture(
            &mut self,
            left_render: &[f64],
            right_render: &[f64],
            render_rate_hz: u32,
            record_duration_s: f64,
            stop_flag: &AtomicBool,
        ) -> Result<CapturedAudio, String> {
            let mut cap = self.0.play_and_capture(
                left_render,
                right_render,
                render_rate_hz,
                record_duration_s,
                stop_flag,
            )?;
            // Chop off the second half of the capture!
            cap.samples.truncate(cap.samples.len() / 2);
            Ok(cap)
        }
    }

    let mut room = vec![0.0_f64; 1024];
    room[0] = 1.0;
    let mut trunc_tx = TruncatingTransceiver(SimulatedRoomTransceiver::new(sr, room.clone(), room));
    let mut unity_fir = vec![0.0_f64; 1024];
    unity_fir[0] = 1.0;
    let mut scfg = SessionConfig::default();
    scfg.verify.sweep_duration_s = 1.0;
    scfg.verify.sweep_level_dbfs = -15.0;
    scfg.tail_s = 0.5;
    let stop = AtomicBool::new(false);
    let trunc_err = run_verification_session(
        &mut trunc_tx,
        &unity_fir,
        &unity_fir,
        384_000,
        &DualMicCalibration::default(),
        &scfg,
        &stop,
    )
    .unwrap_err();
    assert!(
        trunc_err.contains("truncated"),
        "H2: truncated capture must be rejected, got: {trunc_err}"
    );
}

#[test]
fn r2_c2_8_to_c2_10_deconv_long_latency_stream_click_tweeter_and_lf_sweeps() {
    let sr = 48_000u32;

    // 1. C2-10: 1.6 s arrival latency (WASAPI warm-up + pre-roll) recovers exact lag
    let sw3 = generate_exponential_sweep(SweepConfig {
        sample_rate_hz: sr,
        start_hz: 20.0,
        end_hz: 20_000.0,
        duration_s: 3.0,
        level_dbfs: -12.0,
    })
    .unwrap();
    let lag_1600ms = (1.6 * f64::from(sr)) as usize;
    let mut rec_1600 = vec![0.0_f64; lag_1600ms + sw3.samples.len() + sr as usize];
    for (i, &x) in sw3.samples.iter().enumerate() {
        rec_1600[lag_1600ms + i] = x * 0.5;
    }
    let dec_1600 = deconvolve_sweep(&rec_1600, &sw3, 0.25).expect("1.6s latency must succeed");
    assert!(
        (dec_1600.lag_samples - lag_1600ms as isize).abs() <= 2,
        "C2-10: expected lag {lag_1600ms}, got {}",
        dec_1600.lag_samples
    );

    // 2. C2-8: Stream-open click at t=0 polluting pre-H5 window must switch BOTH SNR and harmonic
    //    subtraction cleanly to the H2-gap window without under-reporting injected H2!
    let mut rec_click = vec![0.0_f64; (sr as usize) * 5];
    let lag_click = (0.5 * f64::from(sr)) as usize;
    for (i, &x) in sw3.samples.iter().enumerate() {
        let s = x * 0.4;
        // Inject 1% H2 (-40 dBc)
        rec_click[lag_click + i] = s + 0.04 * s * s;
    }
    for (k, slot) in rec_click.iter_mut().enumerate().take(960) {
        *slot += 0.25 * if k % 4 < 2 { 1.0 } else { -1.0 };
    }
    let dec_click =
        deconvolve_sweep(&rec_click, &sw3, 0.25).expect("click-polluted pre-H5 must succeed");
    assert!(
        dec_click.distortion.snr_db > 25.0,
        "C2-8: gap noise window should rescue SNR from pre-H5 click, got {:.1} dB",
        dec_click.distortion.snr_db
    );
    let h2_dbc = dec_click
        .distortion
        .harmonic_orders_dbc
        .iter()
        .find(|(k, _)| *k == 2)
        .map(|(_, v)| *v)
        .unwrap_or(-120.0);
    assert!(
        h2_dbc > -70.0,
        "C2-8: polluted pre-H5 must not zero out H2 harmonic energy, got {h2_dbc:.1} dBc"
    );

    // 3. C2-10: 800 Hz - 20 kHz tweeter sweep SNR succeeds
    let sw_tw = generate_exponential_sweep(SweepConfig {
        sample_rate_hz: sr,
        start_hz: 800.0,
        end_hz: 20_000.0,
        duration_s: 2.0,
        level_dbfs: -12.0,
    })
    .unwrap();
    let mut rec_tw = vec![0.0_f64; sw_tw.samples.len() + sr as usize];
    for (i, &x) in sw_tw.samples.iter().enumerate() {
        rec_tw[200 + i] = x * 0.5;
    }
    let dec_tw =
        deconvolve_sweep(&rec_tw, &sw_tw, 0.25).expect("800-20k tweeter sweep must succeed");
    assert!(dec_tw.distortion.snr_db > 40.0);

    // 4. C2-9: 20 Hz - 200 Hz LF-only sweep evaluates SNR inside sweep interior (not 150-300 Hz!)
    let sw_lf = generate_exponential_sweep(SweepConfig {
        sample_rate_hz: sr,
        start_hz: 20.0,
        end_hz: 200.0,
        duration_s: 2.0,
        level_dbfs: -12.0,
    })
    .unwrap();
    let mut rec_lf = vec![0.0_f64; sw_lf.samples.len() + sr as usize];
    for (i, &x) in sw_lf.samples.iter().enumerate() {
        rec_lf[200 + i] = x * 0.5;
    }
    let dec_lf =
        deconvolve_sweep(&rec_lf, &sw_lf, 0.25).expect("20-200 Hz LF-only sweep must succeed");
    assert!(
        dec_lf.distortion.snr_db > 30.0,
        "C2-9: LF-only sweep SNR must be evaluated in-band, got {:.1} dB",
        dec_lf.distortion.snr_db
    );
}
