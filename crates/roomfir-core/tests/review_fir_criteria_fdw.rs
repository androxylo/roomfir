// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Integration tests for Step 9 (`FIR-13, FIR-15`, Issue #18):
//! - FDW cycle blending from 15 below Schroeder to 7 above Schroeder (`FIR-15`)
//! - Perceptually weighted C1 tolerances with 1/3-oct smoothing above Schroeder (`FIR-13`)
//! - New `SLOPE`, `DECAY`, `RING`, and tightened `C3` sub-corner gates (`FIR-13`)
//! - Held-out seat leave-one-seat-out (`LOO`) generalization scoring (`FIR-13`)

mod common;

use std::f64::consts::PI;

use roomfir_core::analysis::fdw::{FdwConfig, compute_fdw_spectrum};
use roomfir_core::analysis::{LogFreqGrid, find_direct_arrival};
use roomfir_core::config::RoomfirConfig;
use roomfir_core::design::design_stereo_filters;
use roomfir_core::io::{CalibrationState, Channel, Measurement, MeasurementSet};
use roomfir_core::report::criteria::{
    DEFAULT_LOO_MAX_GAP_DB, DEFAULT_MAX_SELF_RING_CYCLES, c1_tolerance_db, evaluate_criteria,
    evaluate_filter_self_ringing, evaluate_loo_generalization,
};

fn make_flat_meas(label: &str, ch: Channel, sr: u32, len: usize, peak: usize) -> Measurement {
    let mut ir = vec![0.0_f64; len];
    ir[peak] = 1.0;
    let arr = find_direct_arrival(&ir, Some(peak)).expect("arrival");
    Measurement {
        label: label.to_string(),
        channel: Some(ch),
        sample_rate_hz: Some(sr),
        ir: Some(ir),
        ir_peak_index: Some(arr.peak_index),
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
        position_label: Some(label.to_string()),
        position_m: None,
        fr: None,
        distortion: None,
    }
}

fn band_pp_db(freqs_hz: &[f64], mag_db: &[f64], lo: f64, hi: f64) -> f64 {
    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    for (&f, &v) in freqs_hz.iter().zip(mag_db.iter()) {
        if f >= lo && f <= hi {
            min_v = min_v.min(v);
            max_v = max_v.max(v);
        }
    }
    max_v - min_v
}

#[test]
fn fdw_cycles_blend_retains_bass_modes_and_tightens_hf_reflection_gate() {
    let dcfg = FdwConfig::default();
    assert!((dcfg.effective_cycles_at(100.0) - 15.0).abs() < 1e-12);
    assert!((dcfg.effective_cycles_at(200.0) - 15.0).abs() < 1e-12);
    let mid_hz = (200.0_f64 * 500.0_f64).sqrt();
    assert!((dcfg.effective_cycles_at(mid_hz) - 11.0).abs() < 1e-9);
    assert!((dcfg.effective_cycles_at(500.0) - 7.0).abs() < 1e-12);
    assert!((dcfg.effective_cycles_at(2_000.0) - 7.0).abs() < 1e-12);

    let fs = 48_000u32;
    let mut ir = vec![0.0_f64; 65_536];
    let peak = 8_000usize;
    let refl_delay = (0.009 * f64::from(fs)).round() as usize; // +9 ms early reflection
    ir[peak] = 1.0;
    ir[peak + refl_delay] = 0.5;

    let grid = LogFreqGrid::standard_audio();
    let blended = compute_fdw_spectrum(&ir, fs, peak, &grid, &dcfg).expect("blended FDW");
    let flat_15 = compute_fdw_spectrum(
        &ir,
        fs,
        peak,
        &grid,
        &FdwConfig {
            cycles_hf: 15.0,
            ..dcfg
        },
    )
    .expect("flat-15 FDW");

    let bass_pp_blended = band_pp_db(&grid.freqs_hz, &blended.mag_db, 40.0, 200.0);
    let bass_pp_flat = band_pp_db(&grid.freqs_hz, &flat_15.mag_db, 40.0, 200.0);
    assert!(
        bass_pp_blended > 6.0 && (bass_pp_blended - bass_pp_flat).abs() < 1e-6,
        "expected bass ripple retained & identical: blended={bass_pp_blended:.2} dB, flat={bass_pp_flat:.2} dB"
    );

    // At 1-2 kHz, 15 cycles spans 7.5-15 ms (keeps the +9 ms comb), while 7 cycles spans 3.5-7 ms.
    let mid_pp_blended = band_pp_db(&grid.freqs_hz, &blended.mag_db, 1_000.0, 2_000.0);
    let mid_pp_flat = band_pp_db(&grid.freqs_hz, &flat_15.mag_db, 1_000.0, 2_000.0);
    assert!(
        mid_pp_blended < 0.5 && mid_pp_flat > 4.0,
        "expected tighter HF gating with 15->7 blend: blended={mid_pp_blended:.2} dB, flat15={mid_pp_flat:.2} dB"
    );

    // TOML round-trip & validation of new FdwSettings fields.
    let mut cfg = RoomfirConfig::default();
    cfg.fdw.cycles_hf = 6.5;
    cfg.fdw.transition_lo_hz = 180.0;
    cfg.fdw.transition_hi_hz = 450.0;
    let toml = cfg.to_toml_string().expect("serialize");
    let parsed = RoomfirConfig::from_toml_str(&toml).expect("roundtrip parse");
    assert_eq!(parsed.fdw, cfg.fdw);

    let mut bad_cycles = cfg.clone();
    bad_cycles.fdw.cycles_hf = 0.0;
    assert!(bad_cycles.validate().is_err());

    let mut bad_order = cfg.clone();
    bad_order.fdw.transition_lo_hz = 600.0;
    bad_order.fdw.transition_hi_hz = 400.0;
    assert!(bad_order.validate().is_err());

    let mut bad_lo = cfg.clone();
    bad_lo.fdw.transition_lo_hz = 20.0;
    assert!(bad_lo.validate().is_err());
}

#[test]
fn c1_perceptually_weighted_tolerances_and_third_oct_above_schroeder() {
    assert_eq!(c1_tolerance_db(30.0), 3.0);
    assert_eq!(c1_tolerance_db(60.0), 2.0);
    assert_eq!(c1_tolerance_db(100.0), 2.0);
    assert_eq!(c1_tolerance_db(250.0), 1.5);
    assert_eq!(c1_tolerance_db(1_000.0), 1.5);
    assert_eq!(c1_tolerance_db(5_000.0), 2.0);
    assert_eq!(c1_tolerance_db(12_000.0), 2.0);

    let sr = 48_000u32;
    let set = MeasurementSet {
        left: vec![make_flat_meas("L_flat", Channel::Left, sr, 16_384, 2_048)],
        right: vec![make_flat_meas("R_flat", Channel::Right, sr, 16_384, 2_048)],
        unassigned: vec![],
    };
    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 32_768;
    cfg.target.bass_bump_db = 0.0;
    cfg.target.respect_lf_rolloff = false;

    let design = design_stereo_filters(&set, &cfg).expect("flat design");
    let base_crit = evaluate_criteria(&design, &cfg).expect("base criteria");
    let c1_base = base_crit.c1_weighted.as_ref().expect("c1_weighted");
    assert!(
        base_crit
            .checks
            .iter()
            .find(|c| c.id == "C1")
            .unwrap()
            .passed,
        "flat design C1 should pass: {:?}",
        c1_base
    );
    assert!(c1_base.band_20_60_max_err_db < 0.1);
    assert!(c1_base.band_60_250_max_err_db < 0.1);
    assert!(c1_base.band_250_5k_max_err_db < 0.1);
    assert!(c1_base.band_5k_20k_max_err_db < 0.1);

    // Inject a broad +2.5 dB bump at 40 Hz into power_avg_db only (leaves envelope/C1 gate unguarded):
    // passes because 20-60 Hz tolerance is ±3.0 dB.
    let mut bass_err_design = design.clone();
    for (i, &f) in bass_err_design.inspection.grid.freqs_hz.iter().enumerate() {
        let oct = (f / 40.0).log2() / 0.35;
        let bump = 2.5 * (-0.5 * oct * oct).exp();
        bass_err_design.inspection.left.spatial.power_avg_db[i] += bump;
    }
    let bass_crit = evaluate_criteria(&bass_err_design, &cfg).expect("bass err criteria");
    let c1_bass = bass_crit.c1_weighted.as_ref().expect("c1_weighted");
    assert!(
        c1_bass.band_20_60_max_err_db > 2.0 && c1_bass.band_20_60_max_err_db <= 3.0,
        "expected 20-60 Hz error in (2.0, 3.0], got {:.2}",
        c1_bass.band_20_60_max_err_db
    );
    assert!(
        bass_crit
            .checks
            .iter()
            .find(|c| c.id == "C1")
            .unwrap()
            .passed,
        "2.5 dB error at 40 Hz must pass <= 3.0 dB band: {:?}",
        c1_bass
    );

    // Same broad +2.5 dB bump at 1 kHz must FAIL because 250-5k tolerance is ±1.5 dB.
    let mut mid_err_design = design.clone();
    for (i, &f) in mid_err_design.inspection.grid.freqs_hz.iter().enumerate() {
        let oct = (f / 1_000.0).log2() / 0.35;
        let bump = 2.5 * (-0.5 * oct * oct).exp();
        mid_err_design.inspection.left.spatial.power_avg_db[i] += bump;
    }
    let mid_crit = evaluate_criteria(&mid_err_design, &cfg).expect("mid err criteria");
    let c1_mid = mid_crit.c1_weighted.as_ref().expect("c1_weighted");
    assert!(
        c1_mid.band_250_5k_max_err_db > 1.5,
        "expected 250-5k Hz error > 1.5 dB, got {:.2}",
        c1_mid.band_250_5k_max_err_db
    );
    assert!(
        !mid_crit
            .checks
            .iter()
            .find(|c| c.id == "C1")
            .unwrap()
            .passed,
        "2.5 dB error at 1 kHz must fail <= 1.5 dB band: {:?}",
        c1_mid
    );
    assert!(!mid_crit.all_passed);
}

#[test]
fn new_gates_slope_decay_self_ringing_and_lf_corner() {
    let set = common::synth_room_set(5, common::Scenario::Modes);
    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 1 << 18;
    cfg.target.speaker_lf_corner_hz = Some(42.0);

    let design = design_stereo_filters(&set, &cfg).expect("modes design");
    let crit = evaluate_criteria(&design, &cfg).expect("modes criteria");

    for id in ["C3", "SLOPE", "DECAY", "RING"] {
        let chk = crit
            .checks
            .iter()
            .find(|c| c.id == id)
            .unwrap_or_else(|| panic!("missing check {id}"));
        assert!(
            chk.passed,
            "gate {id} should pass on Scenario::Modes: {} | decay={:?}",
            chk.summary, crit.modal_decay_gate
        );
    }
    assert!(
        crit.modal_decay_gate
            .as_ref()
            .expect("modal_decay_gate")
            .modes_evaluated
            >= 2,
        "expected >= 2 modes evaluated on Scenario::Modes"
    );
    let sg = crit.slope_gate.as_ref().expect("slope_gate");
    assert!(sg.passed && sg.bins_above_limit == 0);
    let rg = crit.self_ringing_gate.as_ref().expect("self_ringing_gate");
    assert!(rg.passed && rg.worst_ring_cycles <= DEFAULT_MAX_SELF_RING_CYCLES);

    // Fault 1: inject a steep 60 dB/oct free-form step around 1 kHz -> SLOPE fails.
    let mut bad_slope = design.clone();
    for (i, &f) in bad_slope.inspection.grid.freqs_hz.iter().enumerate() {
        if (1_000.0..=1_060.0).contains(&f) {
            let t = (f / 1_000.0).log2() / (1_060.0_f64 / 1_000.0).log2();
            bad_slope.left_correction.correction_db[i] -= 5.0 * t;
        }
    }
    let bad_slope_crit = evaluate_criteria(&bad_slope, &cfg).expect("bad slope criteria");
    assert!(
        !bad_slope_crit
            .checks
            .iter()
            .find(|c| c.id == "SLOPE")
            .unwrap()
            .passed,
        "60 dB/oct step must fail SLOPE gate"
    );
    assert!(!bad_slope_crit.all_passed);

    // Fault 2: inject a high-Q (Q=80) 1 kHz ringing tail into filter_384000.left -> RING fails.
    let mut bad_ring = design.clone();
    let fs = f64::from(bad_ring.filter_384000.sample_rate_hz);
    let onset = bad_ring.filter_384000.folded_delay_samples.0.round() as usize;
    let f0 = 1_000.0;
    let q = 80.0;
    let tau = q / (PI * f0);
    for (k, dst) in bad_ring.filter_384000.left[onset..].iter_mut().enumerate() {
        let t = (k as f64) / fs;
        *dst += 0.25 * (2.0 * PI * f0 * t).sin() * (-t / tau).exp();
    }
    let direct_ring = evaluate_filter_self_ringing(
        &bad_ring.filter_384000.left,
        bad_ring.filter_384000.sample_rate_hz,
        onset,
        DEFAULT_MAX_SELF_RING_CYCLES,
    );
    assert!(
        !direct_ring.passed && direct_ring.worst_ring_cycles > DEFAULT_MAX_SELF_RING_CYCLES,
        "expected direct Q=80 ring failure, got {:?}",
        direct_ring
    );
    let bad_ring_crit = evaluate_criteria(&bad_ring, &cfg).expect("bad ring criteria");
    assert!(
        !bad_ring_crit
            .checks
            .iter()
            .find(|c| c.id == "RING")
            .unwrap()
            .passed,
        "Q=80 ringing tail must fail RING gate"
    );
    assert!(!bad_ring_crit.all_passed);

    // Fault 3: inject +0.5 dB designed boost below 42 Hz corner -> C3 fails.
    let mut bad_lf = design.clone();
    let i_30 = bad_lf.inspection.grid.nearest_index(30.0);
    bad_lf.left_correction.correction_db[i_30] = 0.5;
    let bad_lf_crit = evaluate_criteria(&bad_lf, &cfg).expect("bad lf criteria");
    assert!(
        !bad_lf_crit
            .checks
            .iter()
            .find(|c| c.id == "C3")
            .unwrap()
            .passed,
        "+0.5 dB sub-corner designed boost must fail C3"
    );
    assert!(!bad_lf_crit.all_passed);
}

#[test]
fn loo_generalization() {
    for scenario in [common::Scenario::Modes, common::Scenario::Dips] {
        let set = common::synth_room_set(5, scenario);
        let mut cfg = RoomfirConfig::default();
        cfg.design.taps = 1 << 16;
        cfg.target.speaker_lf_corner_hz = Some(42.0);

        let design = design_stereo_filters(&set, &cfg).expect("scenario design");
        let loo = evaluate_loo_generalization(&design, &cfg)
            .expect("loo eval")
            .expect("multi-seat loo report");
        assert!(
            loo.passed && loo.worst_gap_20_250_db <= DEFAULT_LOO_MAX_GAP_DB,
            "{scenario:?} LOO failed: {:?}",
            loo
        );
        for (side, m) in [
            ("L", loo.left.as_ref().expect("left loo")),
            ("R", loo.right.as_ref().expect("right loo")),
        ] {
            assert_eq!(m.seats, 5);
            assert!(
                m.loo_p95_20_250_db <= m.in_sample_p95_20_250_db + 1.5,
                "{scenario:?} {side}: LOO p95 ({:.2}) > in-sample p95 ({:.2}) + 1.5 dB",
                m.loo_p95_20_250_db,
                m.in_sample_p95_20_250_db
            );
        }

        let crit = evaluate_criteria(&design, &cfg).expect("criteria with LOO");
        let loo_chk = crit
            .checks
            .iter()
            .find(|c| c.id == "LOO")
            .expect("LOO check");
        assert!(
            loo_chk.passed,
            "{scenario:?} LOO check failed: {}",
            loo_chk.summary
        );
    }

    // Identical seats must yield an exact 0.0 dB generalization gap.
    let mut base = common::synth_room_set(1, common::Scenario::Modes);
    let l0 = base.left[0].clone();
    let r0 = base.right[0].clone();
    for k in 1..3 {
        let mut lk = l0.clone();
        lk.label = format!("L_dup{k}");
        base.left.push(lk);
        let mut rk = r0.clone();
        rk.label = format!("R_dup{k}");
        base.right.push(rk);
    }
    let mut cfg = RoomfirConfig::default();
    cfg.design.taps = 1 << 16;
    cfg.target.speaker_lf_corner_hz = Some(42.0);
    let dup_design = design_stereo_filters(&base, &cfg).expect("dup design");
    let dup_loo = evaluate_loo_generalization(&dup_design, &cfg)
        .expect("dup loo")
        .expect("dup loo report");
    assert!(
        dup_loo
            .left
            .as_ref()
            .unwrap()
            .generalization_gap_20_250_db
            .abs()
            < 1e-6,
        "expected ~0 gap for identical L seats, got {:?}",
        dup_loo.left
    );
    assert!(
        dup_loo
            .right
            .as_ref()
            .unwrap()
            .generalization_gap_20_250_db
            .abs()
            < 1e-6,
        "expected ~0 gap for identical R seats, got {:?}",
        dup_loo.right
    );
}
