// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

use std::f64::consts::PI;
use std::path::PathBuf;

use roomfir_core::analysis::decay::{DecayConfig, analyze_decay};
use roomfir_core::analysis::fdw::{FdwConfig, compute_fdw_spectrum};
use roomfir_core::analysis::harmonics::{HarmonicConfig, analyze_harmonics};
use roomfir_core::analysis::resonance::{ResonanceConfig, analyze_bass};
use roomfir_core::analysis::{LogFreqGrid, find_direct_arrival};
use roomfir_core::io::HarmonicDistortion;
use roomfir_core::io::mdat::load_mdat;

/// Synthesize a direct delta plus a decaying damped sinusoid (resonator mode) at `f0_hz` with
/// amplitude `amp` and exponential time constant `tau_s`.
fn add_damped_mode(ir: &mut [f64], peak: usize, fs: f64, f0_hz: f64, amp: f64, tau_s: f64) {
    let w0 = 2.0 * PI * f0_hz / fs;
    for (k, sample) in ir[peak..].iter_mut().enumerate() {
        let t = (k as f64) / fs;
        *sample += amp * (-t / tau_s).exp() * (w0 * (k as f64)).sin();
    }
}

#[test]
fn decay_analyzer_detects_lingering_bass_mode_and_tweeter_breakup_ridge() {
    let fs = 48_000u32;
    let fs_f = f64::from(fs);
    let mut ir = vec![0.0_f64; 48_000]; // 1.0 s
    let peak = 2_048usize;
    ir[peak] = 1.0;

    // 1) Long-ringing bass mode at 65 Hz (tau = 180 ms -> rings strongly past 8 cycles = 123 ms).
    add_damped_mode(&mut ir, peak, fs_f, 65.0, 0.04, 0.180);
    // 2) Sharp cone/tweeter breakup resonance at 4500 Hz (tau = 6 ms -> rings strongly past 8 cycles = 2 ms).
    add_damped_mode(&mut ir, peak, fs_f, 4_500.0, 0.08, 0.006);

    let grid = LogFreqGrid::standard_audio();
    let decay = analyze_decay(&ir, fs, peak, &grid, &DecayConfig::default()).unwrap();

    let found_bass = decay
        .peaks
        .iter()
        .any(|p| (p.freq_hz - 65.0).abs() < 6.0 && p.excess_db > 6.0);
    let found_breakup = decay
        .peaks
        .iter()
        .any(|p| (p.freq_hz - 4_500.0).abs() < 350.0 && p.excess_db > 6.0);
    assert!(
        found_bass,
        "expected 65 Hz lingering bass mode in decay peaks: {:?}",
        decay.peaks
    );
    assert!(
        found_breakup,
        "expected 4.5 kHz breakup ridge in decay peaks: {:?}",
        decay.peaks
    );

    // Clean 1 kHz region should have zero annoyance score.
    let i_1k = grid.nearest_index(1_000.0);
    assert_eq!(
        decay.anomaly_score_01[i_1k], 0.0,
        "expected clean 1 kHz decay, got excess={:.2} dB",
        decay.excess_db[i_1k]
    );
}

#[test]
fn harmonics_analyzer_weights_odd_h3_higher_than_h2_and_guards_noise_floor() {
    let grid = LogFreqGrid::standard_audio();
    let freqs = grid.freqs_hz.clone();
    let n = freqs.len();

    let fundamental = vec![80.0_f64; n];
    let noise_floor = vec![20.0_f64; n];
    let mut h2 = vec![15.0_f64; n]; // below noise floor -> ignored
    let mut h3 = vec![15.0_f64; n];

    // Inject an identical -40 dBc (40 dB SPL) distortion bump:
    // - pure H2 at 500 Hz (benign)
    // - pure H3 at 2500 Hz (annoying odd harmonic in presence band!)
    for (i, &f) in freqs.iter().enumerate() {
        if (f / 500.0).log2().abs() < 0.12 {
            h2[i] = 40.0; // -40 dBc
        }
        if (f / 2_500.0).log2().abs() < 0.12 {
            h3[i] = 40.0; // -40 dBc
        }
        // Noise-floor buried harmonic at 1000 Hz (22 dB SPL vs 20 dB noise floor, < 6 dB SNR) -> MUST be ignored!
        if (f / 1_000.0).log2().abs() < 0.10 {
            h3[i] = 22.0;
        }
    }

    let dist = HarmonicDistortion {
        freqs_hz: freqs,
        fundamental_spl_db: fundamental,
        harmonics_spl_db: vec![h2, h3],
        noise_floor_spl_db: noise_floor,
    };

    let analysis = analyze_harmonics(&dist, &grid, &HarmonicConfig::default()).unwrap();
    let i_500 = grid.nearest_index(500.0);
    let i_1k = grid.nearest_index(1_000.0);
    let i_2k5 = grid.nearest_index(2_500.0);

    // 2.5 kHz H3 must score substantially higher than identical-level 500 Hz H2.
    assert!(
        analysis.weighted_dbc[i_2k5] > analysis.weighted_dbc[i_500] + 8.0,
        "expected H3@2.5kHz ({:.1} dBc) >> H2@500Hz ({:.1} dBc)",
        analysis.weighted_dbc[i_2k5],
        analysis.weighted_dbc[i_500]
    );
    assert!(
        analysis.annoyance_score_01[i_2k5] > 0.3,
        "expected strong annoyance score at 2.5 kHz, got {}",
        analysis.annoyance_score_01[i_2k5]
    );
    // Noise-floor-buried 1 kHz bin must be completely ignored.
    assert_eq!(analysis.annoyance_score_01[i_1k], 0.0);
    // Top peak should be around 2.5 kHz.
    let top = analysis.peaks.first().expect("expected at least 1 harmonic peak");
    assert!((top.freq_hz - 2_500.0).abs() < 250.0, "unexpected top peak: {top:?}");
}

#[test]
fn bass_analyzer_detects_natural_lf_rolloff_and_primary_bass_resonance() {
    let grid = LogFreqGrid::standard_audio();
    // Synthetic sealed speaker: 2nd-order high-pass at 42 Hz (f_-6dB ~= 35 Hz) + strong +9 dB room mode at 58 Hz.
    let mag_db: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| {
            // 2nd-order Butterworth HPF at 45 Hz -> -3 dB at 45 Hz, -6 dB at ~38 Hz.
            let ratio = 45.0 / f;
            let hpf_db = -10.0 * (1.0 + ratio.powi(4)).log10();
            // Boomy room mode at 58 Hz (+9 dB, Q ~ 6).
            let oct = (f / 58.0).log2();
            let mode_db = 9.0 * (-0.5 * (oct / 0.12).powi(2)).exp();
            75.0 + hpf_db + mode_db
        })
        .collect();

    let bass = analyze_bass(&grid.freqs_hz, &mag_db, None, &ResonanceConfig::default()).unwrap();
    assert!((bass.midband_ref_db - 75.0).abs() < 0.3);
    assert!(
        (bass.lf_rolloff_hz - 38.0).abs() < 5.0,
        "expected LF -6 dB rolloff ~38 Hz, got {:.1} Hz",
        bass.lf_rolloff_hz
    );
    let primary = bass.primary_resonance.expect("expected 58 Hz bass resonance");
    assert!(
        (primary.freq_hz - 58.0).abs() < 3.0,
        "expected resonance ~58 Hz, got {:.1} Hz",
        primary.freq_hz
    );
    assert!(primary.prominence_db > 6.0);
    assert!(primary.severity_01 > 0.5);
}

#[test]
fn review1_d4_d8_short_ir_decay_returns_err_and_mismatched_decay_grid_rejected() {
    let grid = LogFreqGrid::standard_audio();
    // D4: cropped IR with only 30 post-peak samples must return Err, never panic in Ord::clamp.
    let mut short_ir = vec![0.0_f64; 100];
    short_ir[70] = 1.0;
    assert!(analyze_decay(&short_ir, 48_000, 70, &grid, &DecayConfig::default()).is_err());

    // 100 post-peak samples (< 256, previously panicked in clamp(256, 100)!) must succeed cleanly!
    let mut medium_ir = vec![0.0_f64; 200];
    medium_ir[80] = 1.0;
    let decay = analyze_decay(&medium_ir, 48_000, 80, &grid, &DecayConfig::default()).unwrap();

    // D8: mismatched decay grid must return Err instead of silently mispairing bins.
    let small_grid = LogFreqGrid::new(20.0, 20_000.0, 12.0).unwrap();
    let flat = vec![75.0; small_grid.len()];
    assert!(analyze_bass(&small_grid.freqs_hz, &flat, Some(&decay), &ResonanceConfig::default()).is_err());
}

#[test]
#[ignore = "local real-data diagnostic test against rs225_2.mdat"]
fn local_rs225_2_mdat_detects_bass_resonance_decays_and_harmonics() {
    let path = PathBuf::from(
        r"C:\Users\andro\OneDrive\Documents\CalibratedMicophoneiMM6\Oct26rs225\rs225_2.mdat",
    );
    let set = load_mdat(&path).unwrap();
    let grid = LogFreqGrid::standard_audio();

    for m in [&set.left[0], &set.right[0]] {
        let ir = m.ir.as_ref().unwrap();
        let sr = m.sample_rate_hz.unwrap();
        let arr = find_direct_arrival(ir, m.ir_peak_index).unwrap();
        let fdw = compute_fdw_spectrum(ir, sr, arr.peak_index, &grid, &FdwConfig::default())
            .unwrap();
        let decay = analyze_decay(ir, sr, arr.peak_index, &grid, &DecayConfig::default())
            .unwrap();
        let bass = analyze_bass(&fdw.freqs_hz, &fdw.mag_db, Some(&decay), &ResonanceConfig::default())
            .unwrap();
        let harm = analyze_harmonics(
            m.distortion.as_ref().unwrap(),
            &grid,
            &HarmonicConfig::default(),
        )
        .unwrap();

        eprintln!(
            "[{}] midband_ref={:.1} dB | lf_rolloff={:.1} Hz | primary_bass={:?} | decay_peaks={} (top3={:?}) | harm_peaks={} (top3={:?})",
            m.label,
            bass.midband_ref_db,
            bass.lf_rolloff_hz,
            bass.primary_resonance,
            decay.peaks.len(),
            &decay.peaks[..decay.peaks.len().min(3)],
            harm.peaks.len(),
            &harm.peaks[..harm.peaks.len().min(3)],
        );

        assert!(bass.lf_rolloff_hz >= 20.0 && bass.lf_rolloff_hz <= 120.0);
        assert!(
            bass.primary_resonance.is_some(),
            "{}: expected rs225_2.mdat to exhibit a clear bass resonance",
            m.label
        );
    }
}
