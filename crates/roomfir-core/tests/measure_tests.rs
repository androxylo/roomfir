// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

use std::f64::consts::PI;

use ap_verify::reference::fft_convolve_oneshot;
use roomfir_core::analysis::fdw::{FdwConfig, compute_fdw_spectrum};
use roomfir_core::analysis::LogFreqGrid;
use roomfir_core::measure::deconv::deconvolve_sweep;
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
}
