// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

mod support;

use roomfir_core::analysis::fdw::{FdwConfig, compute_fdw_spectrum};
use roomfir_core::analysis::smoothing::{
    erb_hz, smooth_erb, smooth_fractional_octave, smooth_psychoacoustic,
};
use roomfir_core::analysis::spatial::{DEFAULT_SPATIAL_NULL_SPREAD_DB, spatial_power_average};
use roomfir_core::analysis::{LogFreqGrid, find_direct_arrival};
use roomfir_core::io::mdat::load_mdat;

#[test]
fn direct_arrival_detects_peak_onset_and_fractional_position() {
    let mut ir = vec![0.0_f64; 1024];
    ir[200] = 0.12; // >= 0.1 * peak -> onset
    ir[201] = 0.6;
    ir[202] = 1.0;
    ir[203] = 0.6; // symmetric -> fractional peak == 202.0

    let info = find_direct_arrival(&ir, None).unwrap();
    assert_eq!(info.peak_index, 202);
    assert_eq!(info.onset_index, 200);
    assert!((info.fractional_peak_index - 202.0).abs() < 1e-9);
    assert_eq!(info.peak_value, 1.0);
}

#[test]
fn fdw_unit_impulse_is_flat_zero_db_and_zero_phase() {
    let fs = 48_000u32;
    let mut ir = vec![0.0_f64; 32_768];
    let peak = 4_096usize;
    ir[peak] = 1.0;

    let grid = LogFreqGrid::standard_audio();
    let spec = compute_fdw_spectrum(&ir, fs, peak, &grid, &FdwConfig::default()).unwrap();

    assert_eq!(spec.mag_db.len(), grid.len());
    for (i, (&db, &c)) in spec.mag_db.iter().zip(spec.complex.iter()).enumerate() {
        assert!(
            db.abs() < 1e-6,
            "bin {i} ({} Hz): mag_db={db}",
            grid.freqs_hz[i]
        );
        assert!(
            c.im.abs() < 1e-6 && (c.re - 1.0).abs() < 1e-6,
            "bin {i}: expected 1+0j, got {c:?}"
        );
    }
}

#[test]
fn fdw_retains_room_reflection_in_bass_and_gates_it_at_high_frequencies() {
    let fs = 48_000u32;
    let mut ir = vec![0.0_f64; 65_536];
    let peak = 8_000usize;
    let refl_delay = (0.010 * fs as f64) as usize; // +10 ms reflection
    ir[peak] = 1.0;
    ir[peak + refl_delay] = 0.5; // creates +-4..6 dB comb filter (spacing 100 Hz)

    let grid = LogFreqGrid::standard_audio();
    let cfg = FdwConfig {
        cycles: 15.0,
        ..FdwConfig::default()
    };
    let spec = compute_fdw_spectrum(&ir, fs, peak, &grid, &cfg).unwrap();

    // Below 200 Hz: 15 cycles >= 75 ms >> 10 ms -> comb ripple MUST be retained (> 6 dB p-p).
    let bass_vals: Vec<f64> = grid
        .freqs_hz
        .iter()
        .zip(spec.mag_db.iter())
        .filter(|(f, _)| **f >= 40.0 && **f <= 200.0)
        .map(|(_, &db)| db)
        .collect();
    let bass_pp = bass_vals.iter().copied().fold(f64::NEG_INFINITY, f64::max)
        - bass_vals.iter().copied().fold(f64::INFINITY, f64::min);
    assert!(
        bass_pp > 6.0,
        "expected strong comb ripple in bass (room retained), got {bass_pp:.2} dB"
    );

    // 4 kHz - 10 kHz: 15 cycles <= 3.75 ms << 10 ms -> reflection gated out (< 0.15 dB ripple).
    let hf_vals: Vec<f64> = grid
        .freqs_hz
        .iter()
        .zip(spec.mag_db.iter())
        .filter(|(f, _)| **f >= 4_000.0 && **f <= 10_000.0)
        .map(|(_, &db)| db)
        .collect();
    let hf_pp = hf_vals.iter().copied().fold(f64::NEG_INFINITY, f64::max)
        - hf_vals.iter().copied().fold(f64::INFINITY, f64::min);
    assert!(
        hf_pp < 0.15,
        "expected reflection gated out at HF, got {hf_pp:.3} dB p-p"
    );
}

#[test]
fn spatial_power_average_computes_exact_power_mean_and_flags_null_spread() {
    let freqs = vec![60.0, 120.0, 200.0];
    let p1 = vec![0.0, -18.0, 0.1];
    let p2 = vec![0.0, 0.0, -0.1];
    let p3 = vec![0.0, 0.0, 0.0];

    let avg =
        spatial_power_average(&freqs, &[&p1, &p2, &p3], DEFAULT_SPATIAL_NULL_SPREAD_DB).unwrap();
    assert_eq!(avg.position_count, 3);
    assert!((avg.power_avg_db[0] - 0.0).abs() < 1e-12);
    // Exact power average at 120 Hz: 10*log10((10^-1.8 + 1 + 1) / 3)
    let expected_120 = 10.0 * ((10.0_f64.powf(-1.8) + 2.0) / 3.0).log10();
    assert!((avg.power_avg_db[1] - expected_120).abs() < 1e-9);
    assert!((avg.spread_db[1] - 18.0).abs() < 1e-9);
    assert!(!avg.position_dependent_mask[0]);
    assert!(avg.position_dependent_mask[1]); // spread 18 dB > 6 dB -> C4 null flag!
    assert!(!avg.position_dependent_mask[2]); // spread 0.2 dB <= 6 dB
}

#[test]
fn smoothing_preserves_flat_response_and_scales_resolution_psychoacoustically() {
    let grid = LogFreqGrid::standard_audio();
    let flat = vec![75.0_f64; grid.len()];
    let sm_flat = smooth_psychoacoustic(&grid.freqs_hz, &flat).unwrap();
    for &v in &sm_flat {
        assert!((v - 75.0).abs() < 1e-9);
    }

    // Two identical narrow peaks (width ~0.04 oct, +10 dB): one at 60 Hz, one at 6 kHz.
    let mut curve = vec![70.0_f64; grid.len()];
    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        let d_bass = (f / 60.0).log2().abs();
        let d_hf = (f / 6_000.0).log2().abs();
        if d_bass < 0.03 {
            curve[i] += 10.0;
        }
        if d_hf < 0.03 {
            curve[i] += 10.0;
        }
    }

    let psycho = smooth_psychoacoustic(&grid.freqs_hz, &curve).unwrap();
    let i_bass = grid.nearest_index(60.0);
    let i_hf = grid.nearest_index(6_000.0);
    // Psychoacoustic smoothing uses 1/12-oct at 60 Hz vs ~1/3-oct at 6 kHz,
    // so the narrow bass peak is preserved significantly higher than the identical HF peak.
    assert!(
        psycho[i_bass] > psycho[i_hf] + 2.0,
        "expected finer bass resolution: bass={:.2} dB vs hf={:.2} dB",
        psycho[i_bass],
        psycho[i_hf]
    );

    // 1/6-octave smoothing should preserve more peak than 1/3-octave smoothing.
    let oct6 = smooth_fractional_octave(&grid.freqs_hz, &curve, 1.0 / 6.0).unwrap();
    let oct3 = smooth_fractional_octave(&grid.freqs_hz, &curve, 1.0 / 3.0).unwrap();
    assert!(oct6[i_bass] > oct3[i_bass] + 1.0);

    // ERB sanity check at 1 kHz (~132.6 Hz).
    assert!((erb_hz(1_000.0) - 132.639).abs() < 0.5);
    let erb_sm = smooth_erb(&grid.freqs_hz, &curve, 1.0).unwrap();
    assert_eq!(erb_sm.len(), grid.len());
}

#[test]
#[ignore = "local real-data smoke test against rs225_2.mdat (requires ROOMFIR_TEST_CORPUS)"]
fn local_rs225_2_mdat_fdw_and_smoothing_smoke() {
    let Some(path) =
        support::corpus::find_named("local_rs225_2_mdat_fdw_and_smoothing_smoke", "rs225_2.mdat")
    else {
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
        let smoothed = smooth_psychoacoustic(&fdw.freqs_hz, &fdw.mag_db).unwrap();
        assert!(smoothed.iter().all(|v| v.is_finite()));
        // Midband (500-2000 Hz) should be meaningfully above the 20 Hz sub-bass rolloff.
        let i_20 = grid.nearest_index(20.0);
        let i_1k = grid.nearest_index(1_000.0);
        assert!(
            smoothed[i_1k] > smoothed[i_20] + 5.0,
            "{}: expected 1kHz ({:.1} dB) > 20Hz ({:.1} dB)",
            m.label,
            smoothed[i_1k],
            smoothed[i_20]
        );
    }
}
