// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

mod support;

use std::f64::consts::PI;

use roomfir_core::analysis::decay::{DecayConfig, analyze_decay};
use roomfir_core::analysis::fdw::{FdwConfig, compute_fdw_spectrum};
use roomfir_core::analysis::harmonics::{HarmonicConfig, analyze_harmonics};
use roomfir_core::analysis::resonance::{ResonanceConfig, analyze_bass};
use roomfir_core::analysis::{LogFreqGrid, find_direct_arrival};
use roomfir_core::config::{AdaptiveTargetConfig, PenaltyConfig};
use roomfir_core::io::HarmonicDistortion;
use roomfir_core::io::mdat::load_mdat;
use roomfir_core::target::build_adaptive_target;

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
    let top = analysis
        .peaks
        .first()
        .expect("expected at least 1 harmonic peak");
    assert!(
        (top.freq_hz - 2_500.0).abs() < 250.0,
        "unexpected top peak: {top:?}"
    );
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
    let primary = bass
        .primary_resonance
        .expect("expected 58 Hz bass resonance");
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
    assert!(
        analyze_bass(
            &small_grid.freqs_hz,
            &flat,
            Some(&decay),
            &ResonanceConfig::default()
        )
        .is_err()
    );

    // Review 2 (Decay): slice_window_s < 0.004 must never panic in f64::clamp!
    let short_win_cfg = DecayConfig {
        slice_window_s: 0.002,
        ..DecayConfig::default()
    };
    let short_dec = analyze_decay(&medium_ir, 48_000, 80, &grid, &short_win_cfg).unwrap();
    assert!(short_dec.residual_db.iter().all(|v| v.is_finite()));
}

#[test]
fn review2_m6_missing_or_short_noise_floor_skips_annoyance_without_fabricating_thd() {
    let grid = LogFreqGrid::standard_audio();
    let freqs = grid.freqs_hz.clone();
    let n = freqs.len();

    // Strong "harmonic" level (50 dB SPL vs 80 dB fund = -30 dBc), but noise floor is MISSING!
    let dist_missing = HarmonicDistortion {
        freqs_hz: freqs.clone(),
        fundamental_spl_db: vec![80.0; n],
        harmonics_spl_db: vec![vec![50.0; n], vec![50.0; n]],
        noise_floor_spl_db: vec![],
    };
    let a_missing = analyze_harmonics(&dist_missing, &grid, &HarmonicConfig::default()).unwrap();
    assert!(
        a_missing.annoyance_score_01.iter().all(|&s| s == 0.0) && a_missing.peaks.is_empty(),
        "M6: missing noise floor must skip annoyance scoring (peaks={:?})",
        a_missing.peaks
    );

    // Short noise-floor vector covering only the first half of bins: upper bins must be untrusted (0.0).
    let half = n / 2;
    let dist_short = HarmonicDistortion {
        freqs_hz: freqs.clone(),
        fundamental_spl_db: vec![80.0; n],
        harmonics_spl_db: vec![vec![20.0; n], vec![50.0; n]],
        noise_floor_spl_db: vec![20.0; half],
    };
    let a_short = analyze_harmonics(&dist_short, &grid, &HarmonicConfig::default()).unwrap();
    let i_hi = (n * 3) / 4;
    assert_eq!(
        a_short.annoyance_score_01[i_hi], 0.0,
        "M6: bins past end of short noise_floor_spl_db must be untrusted (0.0)"
    );
}

#[test]
fn dual_sub100_resonances_penalize_50hz_find_sub50_and_bump_valley_between_them() {
    let grid = LogFreqGrid::standard_audio();

    // Case A: 3-way speaker rolling off around 42 Hz with:
    //   - boomy 52 Hz peak (+6.5 dB)
    //   - upper 76 Hz peak (+7.0 dB) with a deep ~63 Hz valley between them
    //   - secondary sub-50 Hz resonance at 30 Hz (+4.5 dB on the LF rolloff slope!)
    let mag_a: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| {
            let ratio = 44.0 / f;
            let hpf_db = -10.0 * (1.0 + ratio.powi(4)).log10();
            let m30 = 4.5 * (-0.5 * ((f / 30.0).log2() / 0.08).powi(2)).exp();
            let m52 = 6.5 * (-0.5 * ((f / 52.0).log2() / 0.09).powi(2)).exp();
            let m76 = 7.0 * (-0.5 * ((f / 76.0).log2() / 0.09).powi(2)).exp();
            75.0 + hpf_db + m30 + m52 + m76
        })
        .collect();

    let bass_a = analyze_bass(&grid.freqs_hz, &mag_a, None, &ResonanceConfig::default()).unwrap();
    let sub50 = bass_a
        .sub_50_resonance
        .expect("should keep searching below 50 Hz and find the 30 Hz resonance");
    assert!(
        (sub50.freq_hz - 30.0).abs() < 4.0,
        "expected sub-50 Hz resonance near 30 Hz, got {:.1} Hz",
        sub50.freq_hz
    );
    let pair_a = bass_a
        .sub_100_pair
        .expect("should identify a dual < 100 Hz resonance pair + valley");
    assert!(
        pair_a.valley_hz > pair_a.low_res.freq_hz && pair_a.valley_hz < pair_a.high_res.freq_hz,
        "valley {:.1} Hz must lie strictly between {:.1} and {:.1} Hz",
        pair_a.valley_hz,
        pair_a.low_res.freq_hz,
        pair_a.high_res.freq_hz
    );

    // Build adaptive target with inter-resonance bump: 52 Hz peak MUST be penalized (< 0),
    // while the valley between the two resonances MUST be lifted UP (> 0) and taper to 0 at both peaks!
    let tcfg = AdaptiveTargetConfig {
        inter_resonance_bump_db: 2.5,
        ..AdaptiveTargetConfig::default()
    };
    let target = build_adaptive_target(
        &grid.freqs_hz,
        &bass_a,
        None,
        None,
        &tcfg,
        &PenaltyConfig::default(),
        5.0,
    )
    .unwrap();

    let i52 = grid.nearest_index(52.0);
    let i_lo = grid.nearest_index(pair_a.low_res.freq_hz);
    let i_hi = grid.nearest_index(pair_a.high_res.freq_hz);
    let i_val = grid.nearest_index(pair_a.valley_hz);

    assert!(
        target.bass_resonance_penalty_db[i52] < -0.5,
        "52 Hz boominess must still be penalized, got {:.2} dB",
        target.bass_resonance_penalty_db[i52]
    );
    assert!(
        target.inter_resonance_lift_db[i_val] > 1.0,
        "inter-resonance valley at {:.1} Hz should be bumped up, got {:.2} dB",
        pair_a.valley_hz,
        target.inter_resonance_lift_db[i_val]
    );
    assert!(
        target.inter_resonance_lift_db[i_lo].abs() < 0.05
            && target.inter_resonance_lift_db[i_hi].abs() < 0.05,
        "inter-resonance lift must taper to 0 at both resonance peaks (lo={:.3}, hi={:.3})",
        target.inter_resonance_lift_db[i_lo],
        target.inter_resonance_lift_db[i_hi]
    );

    // Case B: dual resonances strictly at 32 Hz (sub-50) + 54 Hz -> pair MUST span 32..54 Hz with valley ~42 Hz!
    let mag_b: Vec<f64> = grid
        .freqs_hz
        .iter()
        .map(|&f| {
            let ratio = 36.0 / f;
            let hpf_db = -10.0 * (1.0 + ratio.powi(4)).log10();
            let m32 = 5.5 * (-0.5 * ((f / 32.0).log2() / 0.08).powi(2)).exp();
            let m54 = 7.0 * (-0.5 * ((f / 54.0).log2() / 0.09).powi(2)).exp();
            75.0 + hpf_db + m32 + m54
        })
        .collect();
    let bass_b = analyze_bass(&grid.freqs_hz, &mag_b, None, &ResonanceConfig::default()).unwrap();
    let pair_b = bass_b
        .sub_100_pair
        .expect("should pair sub-50 Hz (32 Hz) with 54 Hz resonance");
    assert!(
        (pair_b.low_res.freq_hz - 32.0).abs() < 4.5 && (pair_b.high_res.freq_hz - 54.0).abs() < 4.5,
        "expected ~32 Hz & ~54 Hz pair, got {:.1} Hz & {:.1} Hz",
        pair_b.low_res.freq_hz,
        pair_b.high_res.freq_hz
    );
    assert!(
        pair_b.valley_hz > 36.0 && pair_b.valley_hz < 48.0,
        "expected inter-resonance valley near ~42 Hz, got {:.1} Hz",
        pair_b.valley_hz
    );
}

#[test]
#[ignore = "local real-data diagnostic test against rs225_2.mdat (requires ROOMFIR_TEST_CORPUS)"]
fn local_rs225_2_mdat_detects_bass_resonance_decays_and_harmonics() {
    let Some(path) = support::corpus::find_named(
        "local_rs225_2_mdat_detects_bass_resonance_decays_and_harmonics",
        "rs225_2.mdat",
    ) else {
        return;
    };
    let set = load_mdat(&path).unwrap();
    let grid = LogFreqGrid::standard_audio();

    for m in [&set.left[0], &set.right[0]] {
        let ir = m.ir.as_ref().unwrap();
        let sr = m.sample_rate_hz.unwrap();
        let arr = find_direct_arrival(ir, m.ir_peak_index).unwrap();
        let fdw =
            compute_fdw_spectrum(ir, sr, arr.peak_index, &grid, &FdwConfig::default()).unwrap();
        let decay = analyze_decay(ir, sr, arr.peak_index, &grid, &DecayConfig::default()).unwrap();
        let bass = analyze_bass(
            &fdw.freqs_hz,
            &fdw.mag_db,
            Some(&decay),
            &ResonanceConfig::default(),
        )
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
