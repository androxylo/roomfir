// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Self-checks for the X0 synthetic crossover fixture generator (`tests/support/xo_synth.rs`).

mod support;

use realfft::RealFftPlanner;
use roomfir_core::analysis::argmax_abs;
use roomfir_core::io::fallback::{load_ir_wav, parse_fr_txt};
use support::xo_synth::{
    DriverModel, FilterAlignment, FilterSpec, GoldenScenarios, TWEETER_MIN_SWEEP_HZ,
    format_rew_fr_txt, log_freq_grid, sample_frequency_response, synthesize_ir,
    theoretical_null_depth_db, write_mono_f32_wav,
};

fn fft_mag_db_at(ir: &[f64], sample_rate_hz: u32, target_hz: f64) -> f64 {
    let n = ir.len();
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(n);
    let mut input = ir.to_vec();
    let mut spec = r2c.make_output_vec();
    r2c.process(&mut input, &mut spec).unwrap();
    let df = sample_rate_hz as f64 / n as f64;
    let k = (target_hz / df).round() as usize;
    20.0 * spec[k].norm().max(1e-15).log10()
}

#[test]
fn golden_scenarios_match_analytic_null_depth_within_0_1_db() {
    // (a) LR4 aligned (~3.6° residual -> ~ -30.05 dB at 2.2 kHz)
    let s_a = GoldenScenarios::lr4_aligned();
    let expected_a = theoretical_null_depth_db(1.0, 3.6);
    let actual_a = s_a.null_depth_db(&["woofer", "tweeter"], "tweeter", 2200.0);
    assert!(
        (actual_a - expected_a).abs() < 0.01 && (actual_a - (-30.05)).abs() < 0.1,
        "lr4_aligned null={actual_a:.3} dB, expected={expected_a:.3} dB"
    );

    // (b) 15° phase error at equal level: 20*log10(tan(7.5°)) = -17.611 dB
    let s_b = GoldenScenarios::phase_error_15deg();
    let expected_b = 20.0 * (7.5_f64.to_radians().tan()).log10();
    let actual_b = s_b.null_depth_db(&["woofer", "tweeter"], "tweeter", 2200.0);
    assert!(
        (actual_b - expected_b).abs() < 0.01,
        "phase_error_15deg null={actual_b:.3} dB, expected={expected_b:.3} dB"
    );
    assert!((actual_b - (-17.61)).abs() < 0.05);

    // (c) Wrong polarity: normal sum has deep null, reverse sum is flat (inverted ratio)
    let s_c = GoldenScenarios::wrong_polarity();
    let actual_c = s_c.null_depth_db(&["woofer", "tweeter"], "tweeter", 2200.0);
    assert!(
        (actual_c - (-expected_a)).abs() < 0.01,
        "wrong_polarity ratio={actual_c:.3} dB, expected={:.3} dB",
        -expected_a
    );

    // (d) 3-way: 400 Hz pair aligned (~ -30 dB), 3000 Hz pair misaligned by 30° (~ -11.44 dB)
    let s_d = GoldenScenarios::three_way_misaligned();
    let low_null = s_d.null_depth_db(&["woofer", "mid"], "mid", 400.0);
    let high_null = s_d.null_depth_db(&["mid", "tweeter"], "tweeter", 3000.0);
    assert!(
        (low_null - theoretical_null_depth_db(1.0, 3.6)).abs() < 0.1,
        "3-way low pair null={low_null:.3} dB"
    );
    assert!(
        (high_null - theoretical_null_depth_db(1.0, 30.0)).abs() < 0.1,
        "3-way high pair null={high_null:.3} dB"
    );

    // (e) Level mismatch -2 dB at 0° phase error
    let s_e = GoldenScenarios::level_mismatch_neg2db();
    let r = 10.0_f64.powf(-2.0 / 20.0);
    let expected_e = theoretical_null_depth_db(r, 0.0);
    let actual_e = s_e.null_depth_db(&["woofer", "tweeter"], "tweeter", 2200.0);
    assert!(
        (actual_e - expected_e).abs() < 0.01,
        "level_mismatch_neg2db null={actual_e:.3} dB, expected={expected_e:.3} dB"
    );
}

#[test]
fn synthesized_ir_wav_and_rew_txt_match_analytic_null_within_0_1_db() {
    let spk = GoldenScenarios::phase_error_15deg();
    let fs = 48_000u32;
    let fft_len = 16_384usize;
    let pre_delay = 512usize;

    // Synthesize sum and reverse-null IRs with no-timing-ref peak alignment (D1)
    let ir_sum = synthesize_ir(fs, fft_len, pre_delay, true, |f| {
        spk.eval_sum(&["woofer", "tweeter"], None, f)
    });
    let ir_null = synthesize_ir(fs, fft_len, pre_delay, true, |f| {
        spk.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
    });

    // Peak alignment puts each IR peak exactly at `pre_delay`
    assert_eq!(argmax_abs(&ir_sum), Some(pre_delay));
    assert_eq!(argmax_abs(&ir_null), Some(pre_delay));

    // Verify IR-derived null depth at 2200 Hz matches formula within 0.1 dB
    let sum_db = fft_mag_db_at(&ir_sum, fs, 2200.0);
    let null_db = fft_mag_db_at(&ir_null, fs, 2200.0);
    let expected = theoretical_null_depth_db(1.0, 15.0);
    assert!(
        ((null_db - sum_db) - expected).abs() < 0.1,
        "IR null depth = {:.3} dB, expected = {:.3} dB",
        null_db - sum_db,
        expected
    );

    // Round-trip WAV write & load via roomfir-core's fallback WAV loader
    let tmp_dir = std::env::temp_dir().join("roomfir_xo_synth_test");
    let wav_path = tmp_dir.join("phase_err_sum.wav");
    write_mono_f32_wav(&wav_path, fs, &ir_sum).unwrap();
    let loaded = load_ir_wav(&wav_path, None, false).unwrap();
    assert_eq!(loaded.sample_rate_hz, Some(fs));
    assert_eq!(loaded.ir.as_ref().unwrap().len(), fft_len);
    let loaded_sum_db = fft_mag_db_at(loaded.ir.as_ref().unwrap(), fs, 2200.0);
    assert!((loaded_sum_db - sum_db).abs() < 0.01);
    let _ = std::fs::remove_dir_all(&tmp_dir);

    // Round-trip REW .txt export & parse
    let grid = log_freq_grid(20.0, 20_000.0, 96);
    let fr = sample_frequency_response(&grid, |f| {
        spk.eval_sum(&["woofer", "tweeter"], Some("tweeter"), f)
    });
    let txt = format_rew_fr_txt("phase_err_null", &fr);
    let parsed = parse_fr_txt(&txt, "phase_err_null.txt").unwrap();
    assert_eq!(parsed.freqs_hz.len(), grid.len());
    assert!(parsed.phase_deg.is_some());
}

#[test]
fn driver_impedance_probe_harmonics_and_seed_reproducibility() {
    let w = DriverModel::default_woofer();
    // DC impedance approaches Re
    let z_dc = w.impedance(0.1);
    assert!((z_dc.re - w.re_ohm).abs() < 0.05);
    // Motional peak at fs is strictly higher than Re and nearly real
    let z_fs = w.impedance(w.fs_hz);
    let expected_peak_re = w.re_ohm * (1.0 + w.qms / w.qes);
    assert!((z_fs.re - expected_peak_re).abs() < 0.1);

    // Probe response ratio equals exact voltage divider |Z / (R_probe + Z)|
    let r_probe = 10.0;
    for &f in &[42.0, 200.0, 1000.0, 5000.0] {
        let naked = w.acoustic_response(f);
        let probe = w.probe_response(f, r_probe);
        let z = w.impedance(f);
        let expected_ratio = (z / (z + r_probe)).norm();
        let actual_ratio = probe.norm() / naked.norm();
        assert!((actual_ratio - expected_ratio).abs() < 1e-12);
    }

    // Harmonic distortion: woofer has H3 spike near breakup/3 (~1567 Hz)
    let grid = log_freq_grid(20.0, 20_000.0, 96);
    let hd = w.harmonic_distortion(&grid);
    let idx_sub = grid
        .iter()
        .enumerate()
        .min_by(|a, b| {
            (a.1 - 4700.0 / 3.0)
                .abs()
                .total_cmp(&(b.1 - 4700.0 / 3.0).abs())
        })
        .unwrap()
        .0;
    let idx_clean = grid
        .iter()
        .enumerate()
        .min_by(|a, b| (a.1 - 500.0).abs().total_cmp(&(b.1 - 500.0).abs()))
        .unwrap()
        .0;
    assert!(
        hd.harmonic_dbc(3, idx_sub).unwrap() > hd.harmonic_dbc(3, idx_clean).unwrap() + 8.0,
        "expected H3 breakup subharmonic bump near 1567 Hz"
    );

    // Tweeter-only sweep grid respects D11 800 Hz floor
    let tw_grid = log_freq_grid(TWEETER_MIN_SWEEP_HZ, 20_000.0, 96);
    assert!((tw_grid[0] - 800.0).abs() < 1e-9);

    // Seed reproducibility and realistic L/R spread bounds
    let (l1, r1) = GoldenScenarios::realistic_pair(42);
    let (l2, r2) = GoldenScenarios::realistic_pair(42);
    assert_eq!(
        l1.ways[0].driver.sensitivity_db,
        l2.ways[0].driver.sensitivity_db
    );
    assert_eq!(r1.ways[1].driver.fs_hz, r2.ways[1].driver.fs_hz);
    assert_ne!(
        l1.ways[0].driver.sensitivity_db,
        r1.ways[0].driver.sensitivity_db
    );
    assert!(
        (l1.ways[0].driver.sensitivity_db - DriverModel::default_woofer().sensitivity_db).abs()
            <= 0.5001
    );

    // BW3 quadrature check: |LP + HP| == 1 and |LP - HP| == 1 at crossover (Δφ = 90°)
    let lp3 = FilterSpec::LowPass {
        alignment: FilterAlignment::Bw3,
        fc_hz: 2000.0,
    };
    let hp3 = FilterSpec::HighPass {
        alignment: FilterAlignment::Bw3,
        fc_hz: 2000.0,
    };
    let sum3 = (lp3.eval(2000.0) + hp3.eval(2000.0)).norm();
    let diff3 = (lp3.eval(2000.0) - hp3.eval(2000.0)).norm();
    assert!((sum3 - 1.0).abs() < 1e-9 && (diff3 - 1.0).abs() < 1e-9);
}
