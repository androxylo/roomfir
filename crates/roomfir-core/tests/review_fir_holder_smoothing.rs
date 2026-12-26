// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Tests for Step 2 (`FIR-14`, Issue #18): log-domain Hölder-mean envelope smoothing and
//! optional `dip_fill` boost scaling.

mod common;

use std::f64::consts::PI;

use roomfir_core::analysis::resonance::{BassAnalysis, LfCornerSource};
use roomfir_core::analysis::smoothing::{
    psychoacoustic_oct_width, smooth_holder_fractional_octave, smooth_holder_variable_octave,
    smooth_psychoacoustic, smooth_psychoacoustic_holder,
};
use roomfir_core::analysis::{LogFreqGrid, db_to_power, power_to_db};
use roomfir_core::config::{AdaptiveTargetConfig, PenaltyConfig, RoomfirConfig};
use roomfir_core::design::design_stereo_filters;
use roomfir_core::design::kirkeby::{
    KirkebyConfig, design_kirkeby_magnitude, max_boost_envelope_db,
};
use roomfir_core::design::null_guard::{NullGuardConfig, build_null_guard};
use roomfir_core::target::build_adaptive_target;

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn uniform(&mut self, lo: f64, hi: f64) -> f64 {
        let u = ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
        lo + (hi - lo) * u
    }
}

/// Independent direct reference smoother using linear power (`p = 2.0`) or weighted dB (`p = 0.0`)
/// with identical Hann weights, `bin_df` spacing, and edge mirror reflection.
fn ref_smooth<F>(freqs_hz: &[f64], mag_db: &[f64], width_oct_fn: F, power_mode: bool) -> Vec<f64>
where
    F: Fn(f64) -> f64,
{
    let n = freqs_hz.len();
    let log2_f: Vec<f64> = freqs_hz.iter().map(|f| f.log2()).collect();
    let first_lf = log2_f[0];
    let last_lf = log2_f[n - 1];
    let bin_df = |idx: usize| -> f64 {
        if n == 1 {
            1.0
        } else if idx == 0 {
            (log2_f[1] - log2_f[0]).abs().max(1e-9)
        } else if idx + 1 == n {
            (log2_f[n - 1] - log2_f[n - 2]).abs().max(1e-9)
        } else {
            0.5 * (log2_f[idx + 1] - log2_f[idx - 1]).abs().max(1e-9)
        }
    };
    let val = |db: f64| if power_mode { db_to_power(db) } else { db };

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let c = log2_f[i];
        let hw = width_oct_fn(freqs_hz[i]).max(1e-6);
        let lo = log2_f.partition_point(|&lf| lf < c - hw);
        let hi = log2_f.partition_point(|&lf| lf <= c + hw);
        let mut num = 0.0_f64;
        let mut den = 0.0_f64;
        for j in lo..hi {
            let d = ((log2_f[j] - c) / hw).clamp(-1.0, 1.0);
            let wt = 0.5 * (1.0 + (PI * d).cos()) * bin_df(j);
            num += wt * val(mag_db[j]);
            den += wt;
        }
        if n > 1 && c - hw < first_lf {
            let mut j = 1usize;
            while j < n {
                let lf_ref = 2.0 * first_lf - log2_f[j];
                if lf_ref < c - hw {
                    break;
                }
                let d = ((lf_ref - c) / hw).clamp(-1.0, 1.0);
                let wt = 0.5 * (1.0 + (PI * d).cos()) * bin_df(j);
                num += wt * val(mag_db[j]);
                den += wt;
                j += 1;
            }
        }
        if n > 1 && c + hw > last_lf {
            let mut j = n - 2;
            loop {
                let lf_ref = 2.0 * last_lf - log2_f[j];
                if lf_ref > c + hw {
                    break;
                }
                let d = ((lf_ref - c) / hw).clamp(-1.0, 1.0);
                let wt = 0.5 * (1.0 + (PI * d).cos()) * bin_df(j);
                num += wt * val(mag_db[j]);
                den += wt;
                if j == 0 {
                    break;
                }
                j -= 1;
            }
        }
        let avg = num / den;
        out.push(if power_mode { power_to_db(avg) } else { avg });
    }
    out
}

fn gaussian_feature(
    freqs_hz: &[f64],
    base_db: f64,
    center_hz: f64,
    gain_db: f64,
    fwhm_oct: f64,
) -> Vec<f64> {
    let sig = fwhm_oct / 2.354_820_045;
    freqs_hz
        .iter()
        .map(|&f| {
            let d = (f / center_hz).log2() / sig;
            base_db + gain_db * (-0.5 * d * d).exp()
        })
        .collect()
}

fn flat_target(grid: &LogFreqGrid, base_db: f64) -> roomfir_core::target::AdaptiveTarget {
    let bass = BassAnalysis {
        midband_ref_db: base_db,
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
    .expect("flat target")
}

#[test]
fn holder_monotone_in_p() {
    let grid = LogFreqGrid::standard_audio();
    let mut rng = XorShift64(0xDEAD_BEEF_CAFE_BABEu64);
    let mut spec: Vec<f64> = (0..grid.len()).map(|_| rng.uniform(55.0, 95.0)).collect();
    // Inject sharp dips and peaks across bands to stress monotonicity and edge reflection.
    let i_22 = grid.nearest_index(22.0);
    let i_120 = grid.nearest_index(120.0);
    let i_3k = grid.nearest_index(3_000.0);
    let i_18k = grid.nearest_index(18_000.0);
    spec[i_22] = 35.0;
    spec[i_120] = 30.0;
    spec[i_3k] = 110.0;
    spec[i_18k] = 32.0;

    let ps = [0.0, 0.5, 1.0, 2.0, 4.0, 6.0, 8.0];
    let curves: Vec<Vec<f64>> = ps
        .iter()
        .map(|&p| smooth_psychoacoustic_holder(&grid.freqs_hz, &spec, p).expect("holder curve"))
        .collect();

    for pair in curves.windows(2) {
        for (i, (&lo, &hi)) in pair[0].iter().zip(pair[1].iter()).enumerate() {
            assert!(
                lo <= hi + 1e-11,
                "monotonicity violated at bin {i} ({:.1} Hz): {lo:.12} > {hi:.12}",
                grid.freqs_hz[i]
            );
        }
    }

    // p = 2.0 must match both smooth_psychoacoustic and the direct linear-power reference within 1e-9 dB.
    let sm_p2 = smooth_psychoacoustic(&grid.freqs_hz, &spec).expect("smooth_psychoacoustic");
    let ref_p2 = ref_smooth(&grid.freqs_hz, &spec, psychoacoustic_oct_width, true);
    let ref_p0 = ref_smooth(&grid.freqs_hz, &spec, psychoacoustic_oct_width, false);
    for i in 0..grid.len() {
        assert!(
            (curves[3][i] - sm_p2[i]).abs() < 1e-9,
            "p=2 diverged from smooth_psychoacoustic at bin {i}: {:.12} vs {:.12}",
            curves[3][i],
            sm_p2[i]
        );
        assert!(
            (curves[3][i] - ref_p2[i]).abs() < 1e-9,
            "p=2 diverged from direct power ref at bin {i}: {:.12} vs {:.12}",
            curves[3][i],
            ref_p2[i]
        );
        assert!(
            (curves[0][i] - ref_p0[i]).abs() < 1e-9,
            "p=0 diverged from direct dB ref at bin {i}: {:.12} vs {:.12}",
            curves[0][i],
            ref_p0[i]
        );
    }

    // Flat spectra remain invariant for every p.
    let flat = vec![75.0_f64; grid.len()];
    for &p in &ps {
        let out = smooth_psychoacoustic_holder(&grid.freqs_hz, &flat, p).expect("flat holder");
        for &v in &out {
            assert!((v - 75.0).abs() < 1e-9, "flat shifted at p={p}: {v}");
        }
    }
}

#[test]
fn holder_dip_tolerance() {
    let grid = LogFreqGrid::standard_audio();
    let base_db = 75.0;
    let target = flat_target(&grid, base_db);
    let zero_egd = vec![0.0_f64; grid.len()];
    let k_cfg = KirkebyConfig::default();

    // 1. Narrow deep dip: -20 dB, FWHM = 1/24 oct at 1/6-oct smoothing.
    let narrow_dip = gaussian_feature(&grid.freqs_hz, base_db, 1_000.0, -20.0, 1.0 / 24.0);
    let narrow_p0 =
        smooth_holder_fractional_octave(&grid.freqs_hz, &narrow_dip, 1.0 / 6.0, 0.0).unwrap();
    let narrow_p2 =
        smooth_holder_fractional_octave(&grid.freqs_hz, &narrow_dip, 1.0 / 6.0, 2.0).unwrap();
    let narrow_p4 =
        smooth_holder_fractional_octave(&grid.freqs_hz, &narrow_dip, 1.0 / 6.0, 4.0).unwrap();
    let rem_narrow_p0 = base_db - narrow_p0.iter().copied().fold(f64::INFINITY, f64::min);
    let rem_narrow_p2 = base_db - narrow_p2.iter().copied().fold(f64::INFINITY, f64::min);
    let rem_narrow_p4 = base_db - narrow_p4.iter().copied().fold(f64::INFINITY, f64::min);
    assert!(
        rem_narrow_p4 <= 1.5,
        "expected <= 1.5 dB remaining narrow dip at p=4, got {rem_narrow_p4:.3} dB"
    );
    assert!(
        rem_narrow_p4 < rem_narrow_p2 && rem_narrow_p2 < rem_narrow_p0,
        "expected p=4 ({rem_narrow_p4:.2}) < p=2 ({rem_narrow_p2:.2}) < p=0 ({rem_narrow_p0:.2})"
    );
    let ng_narrow = build_null_guard(
        &grid.freqs_hz,
        &narrow_p4,
        Some(&zero_egd),
        None,
        &NullGuardConfig::default(),
    )
    .unwrap();
    let corr_narrow = design_kirkeby_magnitude(
        &grid.freqs_hz,
        &narrow_p4,
        &target,
        &ng_narrow,
        48_000,
        &k_cfg,
    )
    .unwrap();
    assert!(
        corr_narrow.max_boost_db <= 1.5,
        "expected <= 1.5 dB boost on narrow -20 dB dip, got {:.3} dB",
        corr_narrow.max_boost_db
    );

    // 2. Broad dip: -6 dB, FWHM = 1.0 oct at 1/6-oct smoothing.
    let broad_dip = gaussian_feature(&grid.freqs_hz, base_db, 1_000.0, -6.0, 1.0);
    let broad_p4 =
        smooth_holder_fractional_octave(&grid.freqs_hz, &broad_dip, 1.0 / 6.0, 4.0).unwrap();
    let rem_broad_p4 = base_db - broad_p4.iter().copied().fold(f64::INFINITY, f64::min);
    assert!(
        rem_broad_p4 >= 5.5,
        "expected >= 5.5 dB remaining broad dip at p=4, got {rem_broad_p4:.3} dB"
    );
    let ng_broad = build_null_guard(
        &grid.freqs_hz,
        &broad_p4,
        Some(&zero_egd),
        None,
        &NullGuardConfig::default(),
    )
    .unwrap();
    let corr_broad = design_kirkeby_magnitude(
        &grid.freqs_hz,
        &broad_p4,
        &target,
        &ng_broad,
        48_000,
        &k_cfg,
    )
    .unwrap();
    let i_1k = grid.nearest_index(1_000.0);
    let b_1k = max_boost_envelope_db(1_000.0, 6.0);
    assert!(
        corr_broad.correction_db[i_1k] >= 2.5 && corr_broad.correction_db[i_1k] <= b_1k + 1e-9,
        "expected broad -6 dB dip at 1 kHz boosted up to B(1 kHz)={b_1k:.2} dB, got {:.3} dB",
        corr_broad.correction_db[i_1k]
    );

    // Also verify a broad -6 dB, 1.0-oct dip at 150 Hz (where B(150 Hz) = 6.0 dB) is corrected in full.
    let broad_dip_lf = gaussian_feature(&grid.freqs_hz, base_db, 150.0, -6.0, 1.0);
    let broad_lf_p4 =
        smooth_holder_fractional_octave(&grid.freqs_hz, &broad_dip_lf, 1.0 / 6.0, 4.0).unwrap();
    let ng_broad_lf = build_null_guard(
        &grid.freqs_hz,
        &broad_lf_p4,
        Some(&zero_egd),
        None,
        &NullGuardConfig::default(),
    )
    .unwrap();
    let corr_broad_lf = design_kirkeby_magnitude(
        &grid.freqs_hz,
        &broad_lf_p4,
        &target,
        &ng_broad_lf,
        48_000,
        &k_cfg,
    )
    .unwrap();
    let i_150 = grid.nearest_index(150.0);
    assert!(
        corr_broad_lf.correction_db[i_150] >= 4.5
            && corr_broad_lf.correction_db[i_150] <= 6.0 + 1e-9,
        "expected broad -6 dB dip at 150 Hz boosted >= 4.5 dB, got {:.3} dB",
        corr_broad_lf.correction_db[i_150]
    );

    // 3. Narrow peak: +10 dB, FWHM = 1/12 oct -> p = 4 preserves a taller peak than p = 2.
    let narrow_peak = gaussian_feature(&grid.freqs_hz, base_db, 1_000.0, 10.0, 1.0 / 12.0);
    let pk_p2 =
        smooth_holder_fractional_octave(&grid.freqs_hz, &narrow_peak, 1.0 / 6.0, 2.0).unwrap();
    let pk_p4 =
        smooth_holder_fractional_octave(&grid.freqs_hz, &narrow_peak, 1.0 / 6.0, 4.0).unwrap();
    let rem_pk_p2 = pk_p2.iter().copied().fold(f64::NEG_INFINITY, f64::max) - base_db;
    let rem_pk_p4 = pk_p4.iter().copied().fold(f64::NEG_INFINITY, f64::max) - base_db;
    assert!(
        rem_pk_p4 > rem_pk_p2 + 0.5,
        "expected Bücklein peak preservation p=4 ({rem_pk_p4:.2}) > p=2 ({rem_pk_p2:.2})"
    );
}

#[test]
fn holder_log_domain_stable() {
    let grid = LogFreqGrid::standard_audio();
    let mut deep_nulls = vec![75.0_f64; grid.len()];
    deep_nulls[grid.nearest_index(150.0)] = -200.0;
    deep_nulls[grid.nearest_index(2_500.0)] = -300.0;
    for &p in &[8.0, 12.0] {
        let out = smooth_psychoacoustic_holder(&grid.freqs_hz, &deep_nulls, p).expect("deep nulls");
        assert!(
            out.iter().all(|v| v.is_finite()),
            "non-finite output at p={p} with deep nulls"
        );
    }

    let const_neg200 = vec![-200.0_f64; grid.len()];
    let out_neg =
        smooth_psychoacoustic_holder(&grid.freqs_hz, &const_neg200, 8.0).expect("-200 dB");
    for &v in &out_neg {
        assert!(
            v.is_finite() && (v - (-200.0)).abs() < 1e-9,
            "unexpected -200 dB output: {v}"
        );
    }

    let mut huge_peaks = vec![0.0_f64; grid.len()];
    huge_peaks[grid.nearest_index(1_000.0)] = 200.0;
    let out_pos = smooth_psychoacoustic_holder(&grid.freqs_hz, &huge_peaks, 12.0).expect("+200 dB");
    assert!(
        out_pos.iter().all(|v| v.is_finite()),
        "non-finite output with +200 dB peak at p=12"
    );

    for bad_p in [-1.0, f64::NAN, f64::INFINITY] {
        assert!(
            smooth_holder_variable_octave(&grid.freqs_hz, &deep_nulls, |_| 1.0 / 6.0, bad_p)
                .is_err(),
            "expected Err for invalid p={bad_p}"
        );
    }
}

#[test]
fn holder_envelope_pipeline_and_dip_fill_config() {
    let default_cfg = RoomfirConfig::default();
    assert_eq!(default_cfg.design.envelope_power, 4.0);
    assert_eq!(default_cfg.design.dip_fill, 1.0);
    let toml = default_cfg.to_toml_string().expect("serialize");
    let parsed = RoomfirConfig::from_toml_str(&toml).expect("roundtrip parse");
    assert_eq!(parsed.design.envelope_power, 4.0);
    assert_eq!(parsed.design.dip_fill, 1.0);

    for bad_p in [-0.1, 12.1, f64::NAN, f64::INFINITY] {
        let mut c = RoomfirConfig::default();
        c.design.envelope_power = bad_p;
        assert!(
            c.validate().is_err(),
            "expected validation error for envelope_power={bad_p}"
        );
    }
    for bad_df in [-0.1, 1.1, f64::NAN, f64::INFINITY] {
        let mut c = RoomfirConfig::default();
        c.design.dip_fill = bad_df;
        assert!(
            c.validate().is_err(),
            "expected validation error for dip_fill={bad_df}"
        );
    }

    let set = common::synth_room_set(5, common::Scenario::Dips);
    let run = |envelope_power: f64, dip_fill: f64| {
        let mut cfg = RoomfirConfig::default();
        cfg.design.taps = 32_768;
        cfg.design.envelope_power = envelope_power;
        cfg.design.dip_fill = dip_fill;
        cfg.target.speaker_lf_corner_hz = Some(42.0);
        design_stereo_filters(&set, &cfg).expect("design")
    };

    let d_p4 = run(4.0, 1.0);
    let d_p2 = run(2.0, 1.0);
    let d_half = run(4.0, 0.5);
    let d_zero = run(4.0, 0.0);

    // envelope_mag_db >= smoothed_mag_db at all bins for p=4, while smoothed_mag_db stays p=2.
    for (ch4, ch2) in [
        (&d_p4.inspection.left, &d_p2.inspection.left),
        (&d_p4.inspection.right, &d_p2.inspection.right),
    ] {
        for i in 0..d_p4.inspection.grid.len() {
            assert!(
                ch4.envelope_mag_db[i] >= ch4.smoothed_mag_db[i] - 1e-9,
                "envelope < smoothed at bin {i}: {:.4} < {:.4}",
                ch4.envelope_mag_db[i],
                ch4.smoothed_mag_db[i]
            );
            assert!(
                (ch4.smoothed_mag_db[i] - ch2.smoothed_mag_db[i]).abs() < 1e-12,
                "smoothed_mag_db must stay invariant to envelope_power at bin {i}"
            );
        }
    }

    // p=4 yields less positive boost into the narrow HF comb dips than p=2 while still boosting the
    // broad -6 dB Q=1 speaker dip around 3 kHz.
    let grid = &d_p4.inspection.grid;
    let boost_sum = |corr: &[f64], lo_hz: f64, hi_hz: f64| -> f64 {
        grid.freqs_hz
            .iter()
            .zip(corr.iter())
            .filter(|&(&f, &g)| f >= lo_hz && f <= hi_hz && g > 0.0)
            .map(|(_, &g)| g)
            .sum()
    };
    let comb_boost_p4 = boost_sum(&d_p4.left_correction.correction_db, 500.0, 20_000.0)
        + boost_sum(&d_p4.right_correction.correction_db, 500.0, 20_000.0);
    let comb_boost_p2 = boost_sum(&d_p2.left_correction.correction_db, 500.0, 20_000.0)
        + boost_sum(&d_p2.right_correction.correction_db, 500.0, 20_000.0);
    assert!(
        comb_boost_p4 < comb_boost_p2,
        "expected p=4 HF boost sum ({comb_boost_p4:.2}) < p=2 ({comb_boost_p2:.2})"
    );

    let i_3k = grid.nearest_index(3_000.0);
    let max_boost_3k_band = |corr: &[f64]| -> (usize, f64) {
        grid.freqs_hz
            .iter()
            .zip(corr.iter())
            .enumerate()
            .filter(|&(_, (&f, _))| (2_400.0..=3_800.0).contains(&f))
            .map(|(i, (_, &g))| (i, g))
            .fold((i_3k, f64::NEG_INFINITY), |best, cur| {
                if cur.1 > best.1 { cur } else { best }
            })
    };
    let (i_peak_boost, peak_boost_p4) = max_boost_3k_band(&d_p4.left_correction.correction_db);
    assert!(
        peak_boost_p4 > 1.0,
        "expected broad 2.4-3.8 kHz speaker dip to still be boosted at p=4, got max={peak_boost_p4:.2} dB (at 3kHz: corr={:.2}, env={:.2}, sm={:.2}, tgt={:.2}, cap={:.2}, ng_sev={:.2})",
        d_p4.left_correction.correction_db[i_3k],
        d_p4.inspection.left.envelope_mag_db[i_3k],
        d_p4.inspection.left.smoothed_mag_db[i_3k],
        d_p4.inspection.left_target.target_db[i_3k],
        d_p4.left_correction.effective_boost_cap_db[i_3k],
        d_p4.inspection.left.null_guard.null_severity_01[i_3k],
    );

    // dip_fill = 0.0 is cut-only; dip_fill = 0.5 applies strictly less boost than dip_fill = 1.0.
    assert!(
        d_zero.left_correction.max_boost_db <= 1e-9 && d_zero.right_correction.max_boost_db <= 1e-9,
        "expected cut-only with dip_fill=0.0, got L={:.4} R={:.4}",
        d_zero.left_correction.max_boost_db,
        d_zero.right_correction.max_boost_db
    );
    let hf_boost_half = boost_sum(&d_half.left_correction.correction_db, 500.0, 20_000.0);
    let hf_boost_full = boost_sum(&d_p4.left_correction.correction_db, 500.0, 20_000.0);
    assert!(
        d_half.left_correction.correction_db[i_peak_boost] < peak_boost_p4 - 0.25
            && hf_boost_half < 0.80 * hf_boost_full,
        "expected dip_fill=0.5 ({:.2} dB, sum={hf_boost_half:.2}) < dip_fill=1.0 ({peak_boost_p4:.2} dB, sum={hf_boost_full:.2}) at {:.1} Hz",
        d_half.left_correction.correction_db[i_peak_boost],
        grid.freqs_hz[i_peak_boost]
    );
}
