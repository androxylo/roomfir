// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

mod support;

use std::f64::consts::PI;
use std::fs;

use audiophile_player_dsp::convolution::WavOutputFormat;
use audiophile_player_verify::reference::fft_convolve_oneshot;
use roomfir_core::analysis::argmax_abs;
use roomfir_core::config::{RoomfirConfig, TargetAnchorMode};
use roomfir_core::design::design_stereo_filters;
use roomfir_core::io::fallback::parse_fr_txt;
use roomfir_core::io::mdat::load_mdat;
use roomfir_core::io::{CalibrationState, Channel, Measurement, MeasurementSet};
use roomfir_core::report::criteria::evaluate_criteria;
use roomfir_core::report::peak_expansion::{band_stress_signals, compute_peak_expansion};
use roomfir_core::report::profile_export::{
    ExportOptions, ROOM_PROFILE_SCHEMA, RoomProfileManifest, export_room_profile,
    export_room_profile_with_options,
};
use roomfir_core::report::verify_filter_wav;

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

fn make_meas(label: &str, ch: Channel, sr: u32, ir: Vec<f64>, timing_ref: bool) -> Measurement {
    let peak = argmax_abs(&ir);
    Measurement {
        label: label.to_string(),
        channel: Some(ch),
        sample_rate_hz: Some(sr),
        ir: Some(ir),
        ir_peak_index: peak,
        ir_start_time_s: 0.0,
        used_timing_ref: timing_ref,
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
fn synthetic_multi_position_room_passes_c1_through_c7_and_exports_valid_profile() {
    let fs = 48_000u32;
    let fs_f = f64::from(fs);

    // 2-position stereo synthetic room:
    // - Shared 80 Hz modal peak (+7 dB on L, +5 dB on R)
    // - Position-dependent 1.2 kHz dip on pos2 only -> > 6 dB spatial spread (C4 null guard)
    // - Timing-referenced 0.25 ms L/R arrival offset (C6 delay folding)
    let ir_l1 = synth_peaking_ir(fs_f, 80.0, 7.0, 4.0, 16_384, 2_060);
    let ir_l2 = synth_peaking_ir(fs_f, 80.0, 6.5, 4.0, 16_384, 2_060);
    let ir_r1 = synth_peaking_ir(fs_f, 80.0, 5.0, 4.0, 16_384, 2_048);
    let ir_r2 = synth_peaking_ir(fs_f, 80.0, 5.5, 4.0, 16_384, 2_048);

    let mut set = MeasurementSet::default();
    set.push(make_meas("L pos1", Channel::Left, fs, ir_l1, true));
    set.push(make_meas("L pos2", Channel::Left, fs, ir_l2, true));
    set.push(make_meas("R pos1", Channel::Right, fs, ir_r1, true));
    set.push(make_meas("R pos2", Channel::Right, fs, ir_r2, true));

    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 32_768;
    cfg.target.anchor_mode = TargetAnchorMode::PreferCuts;

    let design = design_stereo_filters(&set, &cfg).unwrap();
    let criteria = evaluate_criteria(&design, &cfg).unwrap();
    for c in &criteria.checks {
        assert!(c.passed, "criterion {} failed: {}", c.id, c.summary);
    }
    assert!(criteria.all_passed);

    // Export complete ap.room_profile/1 directory and round-trip every artifact.
    let mut out_dir = std::env::temp_dir();
    out_dir.push(format!("roomfir_profile_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&out_dir);

    let (manifest, peak_table, paths) = export_room_profile(
        &out_dir,
        "synthetic_room",
        &design,
        &cfg,
        WavOutputFormat::Float64,
    )
    .unwrap();

    assert_eq!(manifest.schema, ROOM_PROFILE_SCHEMA);
    // RC17: 2 positions with timing ref = Step 1 (Step 2 requires >= 3 seats).
    assert_eq!(manifest.evidence_step, 1);
    assert!(paths.profile_yaml.exists());
    assert!(paths.wav_352800.exists());
    assert!(paths.wav_384000.exists());
    assert!(paths.curve_csv.exists());
    assert!(paths.peak_expansion_csv.exists());
    assert!(paths.report_md.exists());

    // profile.yaml round-trips via serde_yaml.
    let yaml_text = fs::read_to_string(&paths.profile_yaml).unwrap();
    let parsed_manifest: RoomProfileManifest = serde_yaml::from_str(&yaml_text).unwrap();
    assert_eq!(parsed_manifest.schema, ROOM_PROFILE_SCHEMA);
    assert!(parsed_manifest.criteria.all_passed);

    // REW overlay .txt files parse cleanly.
    let rew_pred = fs::read_to_string(paths.rew_dir.join("L_predicted.txt")).unwrap();
    let fr = parse_fr_txt(&rew_pred, "L_predicted.txt").unwrap();
    assert_eq!(fr.freqs_hz.len(), design.inspection.grid.len());

    // Standalone WAV verification via audiophile-player-dsp UPOLS confirms exact G_c parity, profile parity & streaming!
    let verify_384 = verify_filter_wav(&paths.wav_384000).unwrap();
    assert!(verify_384.upols_impulse_ok);
    assert!(verify_384.rate_supported_8fs);
    assert_eq!(verify_384.profile_parity_ok, Some(true));
    assert!(verify_384.gc_parity_err_db < 1e-12);
    assert_eq!(verify_384.sample_rate_hz, 384_000);
    assert!((verify_384.peak_expansion_worst_db - peak_table.overall_worst_db).abs() < 1e-6);

    // RC7: Float32 export must quantize before hashing/measuring so profile.yaml matches on-disk f32 WAV!
    let mut out_f32 = std::env::temp_dir();
    out_f32.push(format!("roomfir_profile_f32_{}", std::process::id()));
    let _ = fs::remove_dir_all(&out_f32);
    let (_m32, _p32, paths32, published32) = export_room_profile_with_options(
        &out_f32,
        "synthetic_f32",
        &design,
        &cfg,
        WavOutputFormat::Float32,
        ExportOptions {
            allow_fail: false,
            guard_existing_dir: true,
        },
    )
    .unwrap();
    assert!(published32);
    let verify_f32 = verify_filter_wav(&paths32.wav_384000).unwrap();
    assert_eq!(
        verify_f32.profile_parity_ok,
        Some(true),
        "RC7: f32 WAV hash/G_c must match profile.yaml"
    );
    let _ = fs::remove_dir_all(&out_f32);

    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn review_profile_rew_exports_reparse_and_match_design() {
    use roomfir_core::analysis::smoothing::smooth_fractional_octave;
    use roomfir_core::report::criteria::realized_response_db_on_grid;
    use roomfir_core::report::profile_export::load_room_profile_manifest;

    let fs = 48_000u32;
    let fs_f = f64::from(fs);
    let ir_l1 = synth_peaking_ir(fs_f, 80.0, 7.0, 4.0, 16_384, 2_060);
    let ir_l2 = synth_peaking_ir(fs_f, 80.0, 6.5, 4.0, 16_384, 2_060);
    let ir_r1 = synth_peaking_ir(fs_f, 80.0, 5.0, 4.0, 16_384, 2_048);
    let ir_r2 = synth_peaking_ir(fs_f, 80.0, 5.5, 4.0, 16_384, 2_048);

    let mut set = MeasurementSet::default();
    set.push(make_meas("L pos1", Channel::Left, fs, ir_l1, true));
    set.push(make_meas("L pos2", Channel::Left, fs, ir_l2, true));
    set.push(make_meas("R pos1", Channel::Right, fs, ir_r1, true));
    set.push(make_meas("R pos2", Channel::Right, fs, ir_r2, true));

    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 32_768;
    cfg.target.anchor_mode = TargetAnchorMode::PreferCuts;

    let design = design_stereo_filters(&set, &cfg).unwrap();

    let out_dir =
        std::env::temp_dir().join(format!("roomfir_p6_rew_exports_{}", std::process::id()));
    let _ = fs::remove_dir_all(&out_dir);

    let (manifest, _peak_table, paths) = export_room_profile(
        &out_dir,
        "p6_synthetic",
        &design,
        &cfg,
        WavOutputFormat::Float64,
    )
    .unwrap();

    // Recompute the exact in-memory arrays written to rew/*.txt.
    let freqs = &design.inspection.grid.freqs_hz;
    let real_l = realized_response_db_on_grid(
        &design.filter_384000.left,
        design.filter_384000.sample_rate_hz,
        freqs,
    )
    .unwrap();
    let real_r = realized_response_db_on_grid(
        &design.filter_384000.right,
        design.filter_384000.sample_rate_hz,
        freqs,
    )
    .unwrap();
    let raw_pred_l: Vec<f64> = design
        .inspection
        .left
        .spatial
        .power_avg_db
        .iter()
        .zip(real_l.iter())
        .map(|(&m, &c)| m + c)
        .collect();
    let raw_pred_r: Vec<f64> = design
        .inspection
        .right
        .spatial
        .power_avg_db
        .iter()
        .zip(real_r.iter())
        .map(|(&m, &c)| m + c)
        .collect();
    let pred_l_oct6 = smooth_fractional_octave(freqs, &raw_pred_l, 1.0 / 6.0).unwrap();
    let pred_r_oct6 = smooth_fractional_octave(freqs, &raw_pred_r, 1.0 / 6.0).unwrap();

    let expected_exports: [(&str, &[f64]); 6] = [
        ("L_target.txt", &design.inspection.left_target.target_db),
        ("R_target.txt", &design.inspection.right_target.target_db),
        ("L_predicted.txt", &pred_l_oct6),
        ("R_predicted.txt", &pred_r_oct6),
        ("L_correction.txt", &real_l),
        ("R_correction.txt", &real_r),
    ];

    for (fname, expected_db) in expected_exports {
        let text = fs::read_to_string(paths.rew_dir.join(fname))
            .unwrap_or_else(|e| panic!("missing rew/{fname}: {e}"));
        let fr = parse_fr_txt(&text, fname)
            .unwrap_or_else(|e| panic!("rew/{fname} failed parse_fr_txt: {e}"));
        assert_eq!(fr.freqs_hz.len(), freqs.len(), "{fname}: row count");
        for i in 0..freqs.len() {
            if i > 0 {
                assert!(
                    fr.freqs_hz[i] > fr.freqs_hz[i - 1],
                    "{fname}: non-monotonic freq at {i}"
                );
            }
            assert!(
                (fr.freqs_hz[i] - freqs[i]).abs() <= 5.5e-5,
                "{fname}[{i}] freq mismatch: {} vs {}",
                fr.freqs_hz[i],
                freqs[i]
            );
            assert!(
                (fr.spl_db[i] - expected_db[i]).abs() <= 5.5e-5,
                "{fname}[{i}] db mismatch: {} vs {}",
                fr.spl_db[i],
                expected_db[i]
            );
        }
    }

    // Verify curve.csv: every row finite, freqs start at 0.0 and strictly increase up to Nyquist.
    let curve_csv = fs::read_to_string(&paths.curve_csv).unwrap();
    let mut prev_f: Option<f64> = None;
    let mut row_count = 0usize;
    for (line_idx, line) in curve_csv.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || line_idx == 0 {
            continue;
        }
        let cols: Vec<f64> = trimmed
            .split(',')
            .map(|c| {
                let v: f64 = c
                    .trim()
                    .parse()
                    .unwrap_or_else(|e| panic!("curve.csv line {line_idx}: bad float {c:?}: {e}"));
                assert!(v.is_finite(), "curve.csv line {line_idx}: non-finite value");
                v
            })
            .collect();
        assert!(
            cols.len() >= 3,
            "curve.csv line {line_idx}: expected >= 3 cols"
        );
        let f = cols[0];
        if let Some(pf) = prev_f {
            assert!(f > pf, "curve.csv line {line_idx}: freq {f} <= prev {pf}");
        } else {
            assert_eq!(f, 0.0, "curve.csv must start at 0 Hz");
        }
        prev_f = Some(f);
        row_count += 1;
    }
    assert!(row_count >= 100, "curve.csv too short: {row_count}");
    let nyquist = 0.5 * f64::from(design.filter_384000.sample_rate_hz);
    let last_f = prev_f.unwrap();
    assert!(
        last_f <= nyquist + 1e-6 && last_f >= nyquist * 2.0_f64.powf(-1.0 / 24.0) - 1.0,
        "curve.csv last freq {last_f} not within top 1/24-oct step of Nyquist {nyquist}"
    );

    // load_room_profile_manifest round-trip equality with in-memory manifest.
    let loaded = load_room_profile_manifest(&out_dir).expect("load_room_profile_manifest");
    assert_eq!(
        loaded, manifest,
        "profile.yaml manifest round-trip equality"
    );

    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn ultimate_8_4_peak_expansion_matches_independent_ap_verify_convolution() {
    // Use a short 48 kHz filter so audiophile-player-verify one-shot reference convolution runs in milliseconds.
    let fs = 48_000u32;
    let ir_l = synth_peaking_ir(f64::from(fs), 1_000.0, 4.0, 3.0, 4_096, 0);
    let ir_r = synth_peaking_ir(f64::from(fs), 1_000.0, -3.0, 3.0, 4_096, 0);

    let table = compute_peak_expansion(&ir_l, &ir_r, fs).unwrap();
    let row_1k = table
        .rows
        .iter()
        .find(|r| (r.band_hz - 1_000.0).abs() < 1.0)
        .expect("1 kHz band row");

    // Recompute 1 kHz stress signals with independent audiophile-player-verify::reference::fft_convolve_oneshot!
    let mut ref_worst_l = 0.0_f64;
    for sig in band_stress_signals(1_000.0, f64::from(fs)) {
        let y = fft_convolve_oneshot(&sig, &ir_l);
        let pk = y.iter().copied().map(f64::abs).fold(0.0_f64, f64::max);
        ref_worst_l = ref_worst_l.max(pk);
    }

    // RC3: row must be >= every stress signal AND >= steady-state |H(1 kHz)| = 10^(4/20) ~= 1.5849!
    let steady_1k = 10.0_f64.powf(4.0 / 20.0);
    assert!(
        row_1k.left_ratio >= ref_worst_l - 1e-6 && row_1k.left_ratio >= steady_1k - 1e-3,
        "RC3/§8.4 bound violated: roomfir={:.6}, ref={:.6}, |H(1k)|={:.6}",
        row_1k.left_ratio,
        ref_worst_l,
        steady_1k
    );
    // RC4: 20 Hz burst at 384 kHz must fit >= 5 full cycles (>= 96,000 samples)!
    let sigs_20 = band_stress_signals(20.0, 384_000.0);
    assert!(
        sigs_20[0].len() >= 96_000,
        "RC4: got 20 Hz burst len={}",
        sigs_20[0].len()
    );
    // RPT3: strict mathematical L1 upper bound must be >= empirical overall_worst_ratio.
    assert!(
        table.l1_upper_bound_ratio >= table.overall_worst_ratio - 1e-9
            && table.l1_upper_bound_db >= table.overall_worst_db - 1e-6,
        "RPT3: L1 bound ({:.3} dB) must bound empirical peak expansion ({:.3} dB)",
        table.l1_upper_bound_db,
        table.overall_worst_db
    );
}

#[test]
fn review3_rpt1_rpt2_rpt8_opt2_default_export_refuses_fail_md_escaped_and_waterfall_safe() {
    use roomfir_core::analysis::decay::WaterfallMatrix;
    use roomfir_core::report::charts::render_csd_waterfall_svg;
    use roomfir_core::report::profile_export::{ExportOptions, render_report_markdown};

    // RPT1: ExportOptions::default() MUST refuse failing designs (allow_fail == false).
    assert!(
        !ExportOptions::default().allow_fail,
        "RPT1: ExportOptions::default().allow_fail must be false"
    );

    // RPT2: render_report_markdown must sanitize injected HTML/Markdown metacharacters.
    let fs = 48_000.0;
    let ir_l = synth_peaking_ir(fs, 80.0, 5.0, 4.0, 16_384, 2_048);
    let ir_r = synth_peaking_ir(fs, 80.0, 5.0, 4.0, 16_384, 2_048);
    let mut set = MeasurementSet::default();
    set.push(make_meas(
        "<script>alert(1)</script>|L",
        Channel::Left,
        48_000,
        ir_l,
        true,
    ));
    set.push(make_meas("R`backtick`", Channel::Right, 48_000, ir_r, true));
    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 32_768;
    let design = design_stereo_filters(&set, &cfg).unwrap();
    let out_dir = std::env::temp_dir().join(format!("roomfir_rpt2_md_{}", std::process::id()));
    let _ = fs::remove_dir_all(&out_dir);
    let (manifest, peak_table, _) = export_room_profile(
        &out_dir,
        "<img src=x onerror=1>|`src`",
        &design,
        &cfg,
        WavOutputFormat::Float64,
    )
    .unwrap();
    let md = render_report_markdown(&manifest, &peak_table);
    assert!(
        !md.contains("<script>"),
        "RPT2: raw <script> leaked into report.md"
    );
    assert!(
        !md.contains("<img "),
        "RPT2: raw <img> leaked into report.md"
    );
    assert!(
        md.contains("&lt;script&gt;"),
        "RPT2: expected HTML-escaped script tag"
    );
    let _ = fs::remove_dir_all(&out_dir);

    // RPT8: empty / malformed WaterfallMatrix must not panic!
    let empty_wf = WaterfallMatrix {
        freqs_hz: vec![],
        times_ms: vec![],
        slices_db: vec![],
        peak_ref_db: 0.0,
    };
    let svg = render_csd_waterfall_svg(
        &empty_wf,
        &empty_wf,
        None,
        None,
        "L 'test'",
        "R",
        &[],
        &[],
        "sub",
    );
    assert!(svg.starts_with("<svg ") && svg.contains("</svg>"));
    assert!(
        svg.contains("&#39;test&#39;"),
        "RPT9: expected apostrophe escaped in SVG"
    );

    // IO23: pathological -200 dB calibration notch must be clamped (<= +24 dB, never 10^10 blowup).
    let crazy_cal =
        roomfir_core::io::cal::MicCalibration::parse("20.0 -200.0\n20000.0 -200.0\n", "crazy.txt")
            .unwrap();
    let mut imp = vec![0.0_f64; 1_024];
    imp[0] = 1.0;
    let cal_ir = crazy_cal.apply_to_ir(&imp, 48_000).unwrap();
    let pk = cal_ir.iter().copied().map(f64::abs).fold(0.0_f64, f64::max);
    assert!(
        pk < 25.0,
        "IO23: inverse cal must clamp to +24 dB (~15.85x), got peak={pk}"
    );
}

#[test]
fn review2_m1_l1_l5_criteria_nan_c6_summary_folded_delay_and_opt_validate() {
    use roomfir_core::design::optimize::OptimizeConfig;
    use roomfir_core::design::synthesize::synthesize_stereo_filter_with_phase;
    use roomfir_core::report::criteria::evaluate_criteria;

    let sr = 48_000_u32;
    let ir_l = synth_peaking_ir(f64::from(sr), 120.0, 5.0, 3.0, 16_384, 64);
    let ir_r = synth_peaking_ir(f64::from(sr), 120.0, 5.0, 3.0, 16_384, 64);
    let set = MeasurementSet {
        left: vec![make_meas("L_main", Channel::Left, sr, ir_l, true)],
        right: vec![make_meas("R_main", Channel::Right, sr, ir_r, true)],
        unassigned: vec![],
    };
    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 65_536;
    cfg.design.crossover_phase_linearize = true;
    let design = design_stereo_filters(&set, &cfg).unwrap();

    // C6 summary string must show actual 24.0 sample tolerance when phase linearization is enabled.
    let crit = evaluate_criteria(&design, &cfg).unwrap();
    let c6 = crit.checks.iter().find(|c| c.id == "C6").unwrap();
    assert!(
        c6.summary.contains("<=24.0"),
        "C6 summary must display 24.0 sample tol when phase-lin active, got: {}",
        c6.summary
    );

    // M1: Injecting NaN into target_db or realized gains must never PASS (Err or FAIL).
    let mut nan_design = design.clone();
    let i1k = nan_design.inspection.grid.nearest_index(1_000.0);
    nan_design.inspection.left_target.target_db[i1k] = f64::NAN;
    match evaluate_criteria(&nan_design, &cfg) {
        Err(_) => {}
        Ok(nan_crit) => {
            assert!(
                !nan_crit
                    .checks
                    .iter()
                    .find(|c| c.id == "C1")
                    .unwrap()
                    .passed,
                "M1: NaN must fail C1"
            );
            assert!(!nan_crit.all_passed, "M1: NaN must fail all_passed");
        }
    }
    let mut nan_gain_design = design.clone();
    nan_gain_design.filter_384000.realized_gains.max_boost_db = f64::NAN;
    let nan_c3 = evaluate_criteria(&nan_gain_design, &cfg).unwrap();
    assert!(
        !nan_c3.checks.iter().find(|c| c.id == "C3").unwrap().passed,
        "M1: NaN G_c must fail C3"
    );
    assert!(!nan_c3.all_passed, "M1: NaN G_c must fail all_passed");

    // L1: folded_delay_samples must equal round(delay*fs) + round(bulk*fs) even when both have .4 fractions!
    let fs = 384_000_u32;
    let delay_s = 10.4 / f64::from(fs); // rounds to 10
    let bulk_s = 100.4 / f64::from(fs); // rounds to 100 -> applied = 110, whereas round(110.8) = 111!
    let zero_phase = vec![0.0_f64; design.left_correction.freqs_hz.len()];
    let f_l1 = synthesize_stereo_filter_with_phase(
        &design.left_correction,
        &design.right_correction,
        Some(&zero_phase),
        Some(&zero_phase),
        bulk_s,
        48_000,
        fs,
        32_768,
        delay_s,
        0.0,
        cfg.design.max_boost_db,
    )
    .unwrap();
    assert_eq!(
        f_l1.folded_delay_samples,
        (110.0, 100.0),
        "L1: folded_delay_samples must report exact applied round(d*fs)+round(bulk*fs)"
    );

    // L5: OptimizeConfig::validate must reject negative min_score_improvement.
    let bad_opt = OptimizeConfig {
        min_score_improvement: -0.05,
        ..OptimizeConfig::default()
    };
    assert!(
        bad_opt.validate().is_err(),
        "L5: negative min_score_improvement must be rejected"
    );

    // RC10: ExportOptions::default() must guard existing directories from clobbering unrelated report.md.
    assert!(ExportOptions::default().guard_existing_dir);
    let mut foreign = std::env::temp_dir();
    foreign.push(format!("roomfir_rc10_guard_{}", std::process::id()));
    let _ = fs::remove_dir_all(&foreign);
    fs::create_dir_all(&foreign).unwrap();
    fs::write(foreign.join("report.md"), "# Unrelated notes\n").unwrap();
    let res_rc10 = export_room_profile(&foreign, "test", &design, &cfg, WavOutputFormat::Float64);
    assert!(
        res_rc10.is_err(),
        "RC10: default export_room_profile must refuse unrelated report.md"
    );
    let _ = fs::remove_dir_all(&foreign);
}

#[test]
#[ignore = "local real-data full profile export and C1-C7 audit on rs225_2.mdat (requires ROOMFIR_TEST_CORPUS)"]
fn local_rs225_2_mdat_full_profile_export_and_verify() {
    let Some(path) = support::corpus::find_named(
        "local_rs225_2_mdat_full_profile_export_and_verify",
        "rs225_2.mdat",
    ) else {
        return;
    };
    let set = load_mdat(&path).unwrap();
    let cfg = RoomfirConfig::default();

    let design = design_stereo_filters(&set, &cfg).unwrap();
    let mut out_dir = std::env::temp_dir();
    out_dir.push(format!("roomfir_rs225_audit_{}", std::process::id()));
    let _ = fs::remove_dir_all(&out_dir);

    let (manifest, peak_table, paths) = export_room_profile(
        &out_dir,
        &path.display().to_string(),
        &design,
        &cfg,
        WavOutputFormat::Float32,
    )
    .unwrap();
    let report = fs::read_to_string(&paths.report_md).unwrap();
    eprintln!("{report}");

    let v384 = verify_filter_wav(&paths.wav_384000).unwrap();
    assert!(v384.upols_impulse_ok);
    assert!(v384.gc_parity_err_db < 1e-12);
    assert!(peak_table.rows.len() == 31);
    assert_eq!(manifest.schema, ROOM_PROFILE_SCHEMA);

    let _ = fs::remove_dir_all(&out_dir);
}
