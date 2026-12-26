// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

mod support;

use std::f64::consts::PI;

use roomfir_core::analysis::decay::{DecayConfig, analyze_decay};
use roomfir_core::analysis::fdw::{FdwConfig, compute_fdw_spectrum};
use roomfir_core::analysis::harmonics::{HarmonicConfig, analyze_harmonics};
use roomfir_core::analysis::resonance::{
    BassAnalysis, LfCornerSource, ResonanceConfig, analyze_bass,
};
use roomfir_core::analysis::smoothing::smooth_psychoacoustic;
use roomfir_core::analysis::{LogFreqGrid, find_direct_arrival};
use roomfir_core::config::{AdaptiveTargetConfig, PenaltyConfig, RoomfirConfig};
use roomfir_core::design::kirkeby::{
    KirkebyConfig, design_kirkeby_magnitude, max_boost_envelope_db,
};
use roomfir_core::design::null_guard::{
    NullGuardConfig, build_null_guard, compute_excess_group_delay_cycles,
};
use roomfir_core::io::mdat::load_mdat;
use roomfir_core::target::build_adaptive_target;

/// Synthesize a 2nd-order minimum-phase biquad peaking dip IR (zeros strictly inside unit circle).
fn synth_min_phase_dip_ir(fs: f64, f0_hz: f64, gain_db: f64, q: f64, len: usize) -> Vec<f64> {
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

/// Synthesize a non-minimum-phase notch IR by convolving a minimum-phase filter with a
/// maximum-phase zero pair outside the unit circle (`r > 1` at `f0_hz`), producing a deep dip
/// with large excess group delay.
fn synth_non_min_phase_dip_ir(fs: f64, f0_hz: f64, len: usize) -> Vec<f64> {
    // 2-tap + reflected maximum-phase FIR: zeros at r = 1.025 * e^{±j w0} (outside unit circle!),
    // preceded by a small pre-echo / delayed main peak, or simply a 2nd-order max-phase resonator
    // `h(z) = (z^-1 - r e^{jw0})(z^-1 - r e^{-jw0})` normalized by r^2:
    // H(z) = 1 - (2/r)*cos(w0)*z^-1 + (1/r^2)*z^-2 has zeros inside unit circle;
    // reversing it gives `1/r^2 - (2/r)*cos(w0)*z^-1 + z^-2` whose zeros are at `r > 1`!
    // Cascade with a damped all-pass or place zeros at r = 1.015 along a 12-sample boundary delay:
    // H(z) = 0.45 - 0.52 * z^-D (zeros on circle |z| = (0.52/0.45)^(1/D) > 1 -> strictly non-min-phase!).
    // Pick delay D such that a destructive cancellation null lands right at `f0_hz` (D = round(fs / f0_hz)).
    let d = (fs / f0_hz).round() as usize; // destructive null at f = f0_hz (phase = 2*pi -> 0.45 - 0.52)
    let mut ir = vec![0.0_f64; len];
    let peak = 2_048usize;
    ir[peak - d] = 0.45; // leading arrival
    ir[peak] = -0.52; // stronger delayed arrival -> zeros outside unit circle (non-minimum-phase)!
    ir
}

#[test]
fn null_guard_distinguishes_min_phase_dip_from_non_min_phase_null() {
    let fs = 48_000u32;
    let fs_f = f64::from(fs);
    let grid = LogFreqGrid::standard_audio();

    // 1. Minimum-phase -10 dB dip at 400 Hz -> excess group delay must be near 0 cycles!
    let mp_ir = synth_min_phase_dip_ir(fs_f, 400.0, -10.0, 4.0, 16_384);
    let mp_arr = find_direct_arrival(&mp_ir, None).unwrap();
    let mp_fdw =
        compute_fdw_spectrum(&mp_ir, fs, mp_arr.peak_index, &grid, &FdwConfig::default()).unwrap();
    let mp_egd = compute_excess_group_delay_cycles(&mp_ir, fs, mp_arr.peak_index, &grid).unwrap();
    let mp_guard = build_null_guard(
        &grid.freqs_hz,
        &mp_fdw.mag_db,
        Some(&mp_egd),
        None,
        &NullGuardConfig::default(),
    )
    .unwrap();
    let i_400 = grid.nearest_index(400.0);
    assert!(
        mp_guard.excess_gd_cycles[i_400] < 0.15,
        "expected ~0 excess GD for min-phase dip, got {:.3} cycles",
        mp_guard.excess_gd_cycles[i_400]
    );
    assert!(!mp_guard.is_non_min_phase_null[i_400]);

    // 2. Non-minimum-phase boundary cancellation null at 400 Hz -> large excess GD -> guarded (C4)!
    let nmp_ir = synth_non_min_phase_dip_ir(fs_f, 400.0, 16_384);
    let nmp_arr = find_direct_arrival(&nmp_ir, None).unwrap();
    let nmp_fdw = compute_fdw_spectrum(
        &nmp_ir,
        fs,
        nmp_arr.peak_index,
        &grid,
        &FdwConfig::default(),
    )
    .unwrap();
    let nmp_egd =
        compute_excess_group_delay_cycles(&nmp_ir, fs, nmp_arr.peak_index, &grid).unwrap();
    let nmp_guard = build_null_guard(
        &grid.freqs_hz,
        &nmp_fdw.mag_db,
        Some(&nmp_egd),
        None,
        &NullGuardConfig::default(),
    )
    .unwrap();
    assert!(
        nmp_guard.excess_gd_cycles[i_400] > 0.5,
        "expected strong excess GD at non-min-phase null, got {:.3} cycles (dip={:.1} dB)",
        nmp_guard.excess_gd_cycles[i_400],
        nmp_guard.dip_depth_db[i_400]
    );
    assert!(nmp_guard.is_non_min_phase_null[i_400]);
    assert!(nmp_guard.null_severity_01[i_400] >= 0.75);
}

#[test]
fn kirkeby_enforces_c3_boost_caps_lf_rolloff_and_c4_null_guard() {
    let grid = LogFreqGrid::standard_audio();
    let n = grid.len();

    // Synthetic room response:
    // - 75 dB flat midband
    // - natural LF rolloff below 40 Hz
    // - +10 dB boomy room peak at 70 Hz (should be cleanly cut!)
    // - -12 dB minimum-phase dip at 400 Hz (boost capped at +6 dB per C3!)
    // - -14 dB position-dependent null at 1200 Hz (boost strictly 0.0 dB per C4!)
    let mut meas_db = Vec::with_capacity(n);
    let mut pos_null_mask = vec![false; n];
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        let ratio = 45.0 / f;
        let hpf = -10.0 * (1.0 + ratio.powi(4)).log10();
        let peak_70 = 10.0 * (-0.5 * ((f / 70.0).log2() / 0.14).powi(2)).exp();
        let dip_400 = -12.0 * (-0.5 * ((f / 400.0).log2() / 0.12).powi(2)).exp();
        let dip_1200 = -14.0 * (-0.5 * ((f / 1_200.0).log2() / 0.10).powi(2)).exp();
        if (f / 1_200.0).log2().abs() < 0.12 {
            pos_null_mask[i] = true;
        }
        meas_db.push(75.0 + hpf + peak_70 + dip_400 + dip_1200);
    }

    let bass = BassAnalysis {
        midband_ref_db: 75.0,
        lf_rolloff_hz: 40.0,
        lf_f0_hz: None,
        lf_q: std::f64::consts::FRAC_1_SQRT_2,
        lf_corner_source: LfCornerSource::InRoomMinus6DbFallback,
        primary_resonance: None,
        resonances: Vec::new(),
        sub_100_resonances: Vec::new(),
        sub_50_resonance: None,
        sub_100_pair: None,
    };
    let target = build_adaptive_target(
        &grid.freqs_hz,
        &bass,
        None,
        None,
        &AdaptiveTargetConfig::default(),
        &PenaltyConfig::default(),
        6.0,
    )
    .unwrap();

    // Pass explicit zero EGD (known minimum-phase dip at 400 Hz) + position null mask at 1200 Hz.
    let zero_egd = vec![0.0_f64; n];
    let null_guard = build_null_guard(
        &grid.freqs_hz,
        &meas_db,
        Some(&zero_egd),
        Some(&pos_null_mask),
        &NullGuardConfig::default(),
    )
    .unwrap();

    let cfg = KirkebyConfig::default();
    let corr =
        design_kirkeby_magnitude(&grid.freqs_hz, &meas_db, &target, &null_guard, 48_000, &cfg)
            .unwrap();

    // C3: global boost cap strictly <= +6.0 dB.
    assert!(
        corr.max_boost_db <= 6.0 + 1e-9,
        "max_boost_db={}",
        corr.max_boost_db
    );

    // 70 Hz +10 dB peak (sigma=0.14 oct -> 43.3 dB/oct flank > S(70)=24 dB/oct) is strongly cut
    // while obeying the free-form Lipschitz slope limit (FIR-2).
    let i_70 = grid.nearest_index(70.0);
    assert!(
        corr.correction_db[i_70] < -5.0
            && (corr.predicted_db[i_70] - target.target_db[i_70]).abs() < 2.5,
        "70 Hz corr={:.2}, predicted={:.2} vs target={:.2}",
        corr.correction_db[i_70],
        corr.predicted_db[i_70],
        target.target_db[i_70]
    );

    // 400 Hz minimum-phase dip should receive positive boost, soft-limited to <= B(400 Hz).
    let i_400 = grid.nearest_index(400.0);
    let b_400 = max_boost_envelope_db(400.0, 6.0);
    assert!(
        corr.correction_db[i_400] > 4.0 && corr.correction_db[i_400] <= b_400 + 1e-9,
        "400 Hz corr={:.2} dB (B={b_400:.2})",
        corr.correction_db[i_400]
    );

    // 1200 Hz position-dependent null must be left strictly at unity (|corr| < 0.5 dB, NOT cut deeper! D1/D2).
    let i_1200 = grid.nearest_index(1_200.0);
    assert!(
        corr.correction_db[i_1200].abs() < 0.5,
        "D1/C4 violated: 1200 Hz guarded null received {:.2} dB (expected ~0 dB unity)",
        corr.correction_db[i_1200]
    );
    assert!(
        corr.correction_db[i_1200] <= 1e-9,
        "C4 violated: 1200 Hz null received positive {:.2} dB boost",
        corr.correction_db[i_1200]
    );

    // D1 invariant across ALL guarded bins: never cut deeper than min(desired, 0) - 0.5 dB!
    for i in 0..n {
        if null_guard.null_severity_01[i] > 0.0 {
            let desired = target.target_db[i] - meas_db[i];
            assert!(
                corr.correction_db[i] >= desired.min(0.0) - 0.5,
                "D1 violated at {:.1} Hz: corr={:.2} dB < min(desired={:.2}, 0)",
                grid.freqs_hz[i],
                corr.correction_db[i],
                desired
            );
        }
    }

    // Below LF rolloff (25 Hz < 40 Hz): strictly 0.0 dB boost (C3).
    let i_25 = grid.nearest_index(25.0);
    assert!(
        corr.correction_db[i_25] <= 1e-9,
        "C3 LF rolloff violated at 25 Hz: {:.2} dB",
        corr.correction_db[i_25]
    );

    // Band edges (20 Hz and 20 kHz): smooth taper to 0.0 dB (unity).
    assert!(corr.correction_db[0].abs() < 1e-9);
    assert!(corr.correction_db[n - 1].abs() < 1e-9);
}

#[test]
fn review1_d2_d7_deep_min_phase_notch_not_guarded_and_nmp_null_strictly_zero_boost() {
    let fs = 48_000u32;
    let fs_f = f64::from(fs);
    let grid = LogFreqGrid::standard_audio();

    // D7 / DS6: deep -40 dB Q=30 minimum-phase notch at 500 Hz (zeros at r ~= 0.99989, fully
    // decayed over 8192 samples = ~9 time constants) must NOT cepstrally alias into a false NMP flag.
    let deep_mp_ir = synth_min_phase_dip_ir(fs_f, 500.0, -40.0, 30.0, 8_192);
    let arr = find_direct_arrival(&deep_mp_ir, None).unwrap();
    let fdw = compute_fdw_spectrum(
        &deep_mp_ir,
        fs,
        arr.peak_index,
        &grid,
        &FdwConfig::default(),
    )
    .unwrap();
    let egd = compute_excess_group_delay_cycles(&deep_mp_ir, fs, arr.peak_index, &grid).unwrap();
    let guard = build_null_guard(
        &grid.freqs_hz,
        &fdw.mag_db,
        Some(&egd),
        None,
        &NullGuardConfig::default(),
    )
    .unwrap();
    let i_500 = grid.nearest_index(500.0);
    assert!(
        !guard.is_non_min_phase_null[i_500],
        "DS6/D7: deep -40 dB Q=30 min-phase notch falsely flagged (egd={:.3} cycles)",
        guard.excess_gd_cycles[i_500]
    );

    // DS2: reverberant IR with a min-phase -8 dB dip at 2 kHz + late 0.4 s RT60 tail must NOT
    // false-flag 100% of bins above 1 kHz!
    let mut rev_ir = synth_min_phase_dip_ir(fs_f, 2_000.0, -8.0, 4.0, 24_000);
    let mut lcg = 0x1234_5678_u64;
    for (k, slot) in rev_ir.iter_mut().enumerate().skip(600) {
        // Late diffuse tail starting at 12.5 ms (~0.35 s RT60 decay)
        lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1);
        let noise = ((lcg >> 33) as f64) / (u32::MAX as f64) * 2.0 - 1.0;
        let t_s = (k as f64) / fs_f;
        *slot += 0.04 * (-t_s / 0.06).exp() * noise;
    }
    let rev_arr = find_direct_arrival(&rev_ir, None).unwrap();
    let rev_fdw = compute_fdw_spectrum(
        &rev_ir,
        fs,
        rev_arr.peak_index,
        &grid,
        &FdwConfig::default(),
    )
    .unwrap();
    let rev_egd =
        compute_excess_group_delay_cycles(&rev_ir, fs, rev_arr.peak_index, &grid).unwrap();
    let rev_guard = build_null_guard(
        &grid.freqs_hz,
        &rev_fdw.mag_db,
        Some(&rev_egd),
        None,
        &NullGuardConfig::default(),
    )
    .unwrap();
    let i_2k = grid.nearest_index(2_000.0);
    assert!(
        !rev_guard.is_non_min_phase_null[i_2k],
        "DS2: min-phase 2 kHz dip in reverberant IR was falsely flagged (egd={:.3} cycles)",
        rev_guard.excess_gd_cycles[i_2k]
    );

    // DS4: FR-only (excess_gd_cycles = None) conservatively guards deep dips >= 3.5 dB by default.
    let mut fr_only_mag = vec![75.0_f64; grid.len()];
    let i_600 = grid.nearest_index(600.0);
    fr_only_mag[i_600] = 65.0; // -10 dB unverified dip
    let fr_guard = build_null_guard(
        &grid.freqs_hz,
        &fr_only_mag,
        None,
        None,
        &NullGuardConfig::default(),
    )
    .unwrap();
    assert!(
        fr_guard.is_non_min_phase_null[i_600],
        "DS4: FR-only deep dip must be conservatively guarded"
    );

    // D2: a non-min-phase null right at threshold (egd = 0.40 -> severity 0.76) must still get
    // strictly 0.0 dB boost (NOT +1.5 dB!) AND must NOT be cut deeper (D1).
    let n = grid.len();
    let mut meas = vec![75.0_f64; n];
    let mut egd_synth = vec![0.0_f64; n];
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        let oct = (f / 800.0).log2();
        if oct.abs() < 0.10 {
            meas[i] -= 10.0 * (-0.5 * (oct / 0.05).powi(2)).exp();
            egd_synth[i] = 0.40; // just above 0.35 threshold -> severity ~0.76
        }
    }
    let guard2 = build_null_guard(
        &grid.freqs_hz,
        &meas,
        Some(&egd_synth),
        None,
        &NullGuardConfig::default(),
    )
    .unwrap();
    let bass = BassAnalysis {
        midband_ref_db: 75.0,
        lf_rolloff_hz: 30.0,
        lf_f0_hz: None,
        lf_q: std::f64::consts::FRAC_1_SQRT_2,
        lf_corner_source: LfCornerSource::InRoomMinus6DbFallback,
        primary_resonance: None,
        resonances: Vec::new(),
        sub_100_resonances: Vec::new(),
        sub_50_resonance: None,
        sub_100_pair: None,
    };
    let target = build_adaptive_target(
        &grid.freqs_hz,
        &bass,
        None,
        None,
        &AdaptiveTargetConfig {
            bass_bump_db: 0.0,
            ..AdaptiveTargetConfig::default()
        },
        &PenaltyConfig::default(),
        6.0,
    )
    .unwrap();
    let corr = design_kirkeby_magnitude(
        &grid.freqs_hz,
        &meas,
        &target,
        &guard2,
        48_000,
        &KirkebyConfig::default(),
    )
    .unwrap();
    let i_800 = grid.nearest_index(800.0);
    assert!(guard2.is_non_min_phase_null[i_800]);
    assert!(
        corr.correction_db[i_800].abs() < 1e-6,
        "D1/D2 violated at 800 Hz NMP null: corr={:.3} dB (expected 0.0 dB)",
        corr.correction_db[i_800]
    );
}

#[test]
#[ignore = "local real-data Kirkeby + null-guard test on rs225_2.mdat (requires ROOMFIR_TEST_CORPUS)"]
fn local_rs225_2_mdat_kirkeby_respects_c3_and_c4() {
    let Some(path) = support::corpus::find_named(
        "local_rs225_2_mdat_kirkeby_respects_c3_and_c4",
        "rs225_2.mdat",
    ) else {
        return;
    };
    let set = load_mdat(&path).unwrap();
    let grid = LogFreqGrid::standard_audio();
    let cfg = RoomfirConfig::default();

    for m in [&set.left[0], &set.right[0]] {
        let ir = m.ir.as_ref().unwrap();
        let sr = m.sample_rate_hz.unwrap();
        let arr = find_direct_arrival(ir, m.ir_peak_index).unwrap();
        let fdw = compute_fdw_spectrum(ir, sr, arr.peak_index, &grid, &cfg.fdw_config()).unwrap();
        let smoothed = smooth_psychoacoustic(&fdw.freqs_hz, &fdw.mag_db).unwrap();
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
        let target = build_adaptive_target(
            &grid.freqs_hz,
            &bass,
            Some(&decay),
            Some(&harm),
            &cfg.target,
            &cfg.penalties,
            cfg.design.max_boost_db,
        )
        .unwrap();
        let egd = compute_excess_group_delay_cycles(ir, sr, arr.peak_index, &grid).unwrap();
        let null_guard = build_null_guard(
            &grid.freqs_hz,
            &fdw.mag_db,
            Some(&egd),
            None,
            &NullGuardConfig::default(),
        )
        .unwrap();
        let k_cfg = KirkebyConfig::from(&cfg.design);
        let corr =
            design_kirkeby_magnitude(&grid.freqs_hz, &smoothed, &target, &null_guard, sr, &k_cfg)
                .unwrap();

        let guarded_count = null_guard
            .is_non_min_phase_null
            .iter()
            .filter(|&&b| b)
            .count();
        eprintln!(
            "[{}] max_boost={:+.2} dB, max_cut={:+.2} dB, non_min_phase_null_bins={guarded_count}",
            m.label, corr.max_boost_db, corr.max_cut_db
        );
        assert!(corr.max_boost_db <= cfg.design.max_boost_db + 1e-9);
        assert!(corr.correction_db[grid.nearest_index(25.0)] <= 1e-9);
    }
}
