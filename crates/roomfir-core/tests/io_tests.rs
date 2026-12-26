// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

mod support;

use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;

use roomfir_core::analysis::fdw::{FdwConfig, compute_fdw_spectrum};
use roomfir_core::analysis::{LogFreqGrid, find_direct_arrival};
use roomfir_core::config::{RoomGeometryConfig, RoomfirConfig};
use roomfir_core::io::cal::{DualMicCalibration, MicCalibration, should_apply_external_cal};
use roomfir_core::io::fallback::{load_fr_txt, load_ir_wav, parse_fr_txt};
use roomfir_core::io::mdat::{load_mdat, parse_mdat_bytes};
use roomfir_core::io::{
    CalibrationState, Channel, FrequencyResponse, Measurement, classify_channel,
};

/// Synthetic Java ObjectOutputStream builder for testing `.mdat` extraction without private files.
struct MockMdatBuilder {
    buf: Vec<u8>,
}

impl MockMdatBuilder {
    fn new() -> Self {
        Self {
            buf: vec![0xAC, 0xED, 0x00, 0x05],
        }
    }

    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn utf(&mut self, s: &str) {
        self.u16(s.len() as u16);
        self.buf.extend_from_slice(s.as_bytes());
    }
    fn tc_string(&mut self, s: &str) {
        self.u8(0x74);
        self.utf(s);
    }
    fn tc_classdesc(&mut self, name: &str, flags: u8, fields: &[(u8, &str, Option<&str>)]) {
        self.u8(0x72);
        self.utf(name);
        self.i64(1);
        self.u8(flags);
        self.u16(fields.len() as u16);
        for &(tc, fname, ftype) in fields {
            self.u8(tc);
            self.utf(fname);
            if let Some(ft) = ftype {
                self.tc_string(ft);
            }
        }
        self.u8(0x78);
        self.u8(0x70);
    }
    fn boxed_bool(&mut self, val: bool) {
        self.u8(0x73);
        self.tc_classdesc("java.lang.Boolean", 0x02, &[(b'Z', "value", None)]);
        self.u8(u8::from(val));
    }
    fn boxed_double(&mut self, val: f64) {
        self.u8(0x73);
        self.tc_classdesc("java.lang.Double", 0x02, &[(b'D', "value", None)]);
        self.f64(val);
    }
    fn f32_array(&mut self, vals: &[f32]) {
        self.u8(0x75);
        self.tc_classdesc("[F", 0x02, &[]);
        self.i32(vals.len() as i32);
        for &v in vals {
            self.f32(v);
        }
    }

    fn push_meas_with_rate(
        &mut self,
        desc: &str,
        output: &str,
        sample_rate_hz: i32,
        used_timing_ref: bool,
        embedded_cal: bool,
    ) {
        self.push_meas_full(
            desc,
            output,
            sample_rate_hz,
            used_timing_ref,
            embedded_cal,
            true,
        );
    }

    fn push_meas_full(
        &mut self,
        desc: &str,
        output: &str,
        sample_rate_hz: i32,
        used_timing_ref: bool,
        embedded_cal: bool,
        include_noise_floor: bool,
    ) {
        self.u8(0x73); // TC_OBJECT
        self.tc_classdesc(
            "roomeqwizard.MeasData",
            0x02,
            &[
                (b'I', "sampleRate", None),
                (b'F', "startFreq", None),
                (b'Z', "isLogSpaced", None),
                (b'D', "logStep", None),
                (b'L', "shortDesc", Some("Ljava/lang/String;")),
                (b'L', "outputName", Some("Ljava/lang/String;")),
                (b'L', "usesEmbeddedCalData", Some("Ljava/lang/Boolean;")),
                (b'L', "splCalOffset", Some("Ljava/lang/Double;")),
                (b'[', "splValues", Some("[F")),
                (b'L', "irData", Some("Lroomeqwizard/IRData;")),
                (
                    b'L',
                    "distortionData",
                    Some("Lroomeqwizard/DistortionData;"),
                ),
            ],
        );
        self.i32(sample_rate_hz);
        self.f32(100.0);
        self.u8(1); // log spaced
        self.f64(2.0_f64); // 1 octave step
        self.tc_string(desc);
        self.tc_string(output);
        self.boxed_bool(embedded_cal);
        self.boxed_double(103.0);
        self.f32_array(&[70.0, 72.0, 71.0]);

        // IRData
        self.u8(0x73);
        self.tc_classdesc(
            "roomeqwizard.IRData",
            0x02,
            &[
                (b'D', "timingOffset", None),
                (b'L', "usedTimingRef", Some("Ljava/lang/Boolean;")),
                (b'L', "ir", Some("Lroomeqwizard/SampledData;")),
            ],
        );
        self.f64(0.0005);
        self.boxed_bool(used_timing_ref);
        // SampledData
        self.u8(0x73);
        self.tc_classdesc(
            "roomeqwizard.SampledData",
            0x02,
            &[
                (b'I', "absMaxIndex", None),
                (b'D', "startTime", None),
                (b'[', "data", Some("[F")),
            ],
        );
        self.i32(2);
        self.f64(-0.5);
        self.f32_array(&[0.0, 0.1, 1.0, -0.25]);

        // DistortionData
        self.u8(0x73);
        self.tc_classdesc(
            "roomeqwizard.DistortionData",
            0x02,
            &[
                (b'[', "freqs", Some("[F")),
                (b'[', "noiseFloorSPL", Some("[F")),
                (b'[', "harmData", Some("[[F")),
            ],
        );
        self.f32_array(&[100.0, 1000.0]);
        if include_noise_floor {
            self.f32_array(&[10.0, 5.0]);
        } else {
            self.u8(0x70); // TC_NULL
        }
        // harmData = float[4][2] -> [0]=residual, [1]=H1 fundamental, [2]=H2, [3]=H3
        self.u8(0x75);
        self.tc_classdesc("[[F", 0x02, &[]);
        self.i32(4);
        self.f32_array(&[15.0, 8.0]); // slot 0 (ignored for H2+)
        self.f32_array(&[70.0, 80.0]); // H1 fundamental
        self.f32_array(&[30.0, 20.0]); // H2 (-40 dBc, -60 dBc)
        self.f32_array(&[24.0, 40.0]); // H3 (-46 dBc, -40 dBc)
    }

    fn finish(self) -> Vec<u8> {
        self.buf
    }
}

#[test]
fn channel_classifier_handles_labels_boundaries_and_output_fallback() {
    assert_eq!(classify_channel("L", None), Some(Channel::Left));
    assert_eq!(classify_channel("R", None), Some(Channel::Right));
    assert_eq!(classify_channel("L pos1", None), Some(Channel::Left));
    assert_eq!(classify_channel("R_24", None), Some(Channel::Right));
    assert_eq!(classify_channel("Left main", None), Some(Channel::Left));
    assert_eq!(classify_channel("Right_ear", None), Some(Channel::Right));
    // Boundary safety: do NOT misclassify words starting with L/R.
    assert_eq!(classify_channel("Lowpass", None), None);
    assert_eq!(classify_channel("Room avg", None), None);
    // Fallback to REW outputName channel token.
    assert_eq!(
        classify_channel("pos1", Some("EXCL: DAC, no output, L, Volume: 1.0")),
        Some(Channel::Left)
    );
    assert_eq!(
        classify_channel("pos2", Some("EXCL: DAC, no output, R, Volume: 1.0")),
        Some(Channel::Right)
    );
}

#[test]
fn mic_calibration_parses_imm6_and_umik_formats_and_interpolates_log_freq() {
    let imm6 = "*1000Hz\t-39.0\n\n20.00\t-2.0\n200.00\t0.0\n2000.00\t2.0\n";
    let cal = MicCalibration::parse(imm6, "99-58112.txt").unwrap();
    assert_eq!(cal.sensitivity_db, Some(-39.0));
    assert!((cal.gain_db_at(20.0) - (-2.0)).abs() < 1e-9);
    // Log-midpoint between 20 Hz and 200 Hz is sqrt(4000) ~= 63.24555 Hz -> -1.0 dB
    assert!((cal.gain_db_at((20.0_f64 * 200.0).sqrt()) - (-1.0)).abs() < 1e-9);
    // Clamps safely outside range
    assert_eq!(cal.gain_db_at(10.0), -2.0);
    assert_eq!(cal.gain_db_at(20_000.0), 2.0);

    // IO-F2: mismatched freqs/vals lengths must never panic in gain_db_at.
    let mut bad_cal = cal.clone();
    bad_cal.gain_db.truncate(1);
    assert!(bad_cal.gain_db_at(500.0).is_finite());
    bad_cal.gain_db.clear();
    assert_eq!(bad_cal.gain_db_at(500.0), 0.0);

    let mut meas = Measurement {
        label: "L".to_string(),
        channel: Some(Channel::Left),
        sample_rate_hz: None,
        ir: None,
        ir_peak_index: None,
        ir_start_time_s: 0.0,
        used_timing_ref: false,
        timing_offset_s: 0.0,
        uses_embedded_cal: false,
        cal_state: CalibrationState::Uncalibrated,
        applied_cal: None,
        spl_offset_db: 0.0,
        output_name: None,
        input_source_name: None,
        active_profile_hash: None,
        mic_angle_deg: None,
        position_label: None,
        position_m: None,
        fr: Some(FrequencyResponse {
            freqs_hz: vec![20.0, 200.0, 2000.0],
            spl_db: vec![60.0, 70.0, 72.0],
            phase_deg: None,
        }),
        distortion: None,
    };
    assert!(meas.apply_calibration(&cal, false).unwrap());
    assert_eq!(meas.cal_state, CalibrationState::ExternalApplied);
    // Second call must be idempotent (never double-apply even with force=true, M3)!
    assert!(!meas.apply_calibration(&cal, true).unwrap());
    let fr = meas.fr.as_ref().unwrap();
    assert!((fr.spl_db[0] - 62.0).abs() < 1e-9);
    assert!((fr.spl_db[1] - 70.0).abs() < 1e-9);
    assert!((fr.spl_db[2] - 70.0).abs() < 1e-9);

    // L5: serial number line must NOT be parsed as sensitivity_db.
    let umik = "\"Sens Factor =-0.45dB, SERNO: 7211809\"\n* iMM-6 S/N 1234567\n10.0 -3.5 0.0\n1000.0 0.0 0.0\n";
    let umik_cal = MicCalibration::parse(umik, "7211809.txt").unwrap();
    assert_eq!(umik_cal.sensitivity_db, Some(-0.45));
    assert!(umik_cal.phase_deg.is_some());
    assert!(umik_cal.content_hash().starts_with("fnv1a128:"));

    // Phase 0 (SV §6): IR-domain calibration recovers flat FR to < 0.1 dB and preserves idempotence.
    let cal_hf = MicCalibration::parse(
        "20.0 0.0\n1000.0 0.0\n5000.0 3.0\n10000.0 6.0\n20000.0 6.0\n",
        "umik_90deg.txt",
    )
    .unwrap();
    // Create an IR with the mic error baked in (so applying cal must flatten it back to 0.0 dB!).
    let mut delta = vec![0.0_f64; 8_192];
    delta[1_024] = 1.0;
    let inv_cal = MicCalibration::parse(
        "20.0 0.0\n1000.0 0.0\n5000.0 -3.0\n10000.0 -6.0\n20000.0 -6.0\n",
        "mic_sim.txt",
    )
    .unwrap();
    let mic_colored_ir = inv_cal.apply_to_ir(&delta, 48_000).unwrap();
    let mut ir_meas = Measurement {
        label: "L_capture".to_string(),
        channel: Some(Channel::Left),
        sample_rate_hz: Some(48_000),
        ir: Some(mic_colored_ir),
        ir_peak_index: Some(1_024),
        ir_start_time_s: 0.0,
        used_timing_ref: false,
        timing_offset_s: 0.0,
        uses_embedded_cal: false,
        cal_state: CalibrationState::Uncalibrated,
        applied_cal: None,
        spl_offset_db: 0.0,
        output_name: None,
        input_source_name: None,
        active_profile_hash: Some("fnv1a128:test".to_string()),
        mic_angle_deg: Some(90.0),
        position_label: Some("main_seat".to_string()),
        position_m: None,
        fr: None,
        distortion: None,
    };
    let dual = DualMicCalibration {
        direct_0deg: Some(umik_cal.clone()),
        vertical_90deg: Some(cal_hf.clone()),
    };
    assert!(ir_meas.apply_dual_calibration(&dual, false).unwrap());
    assert_eq!(ir_meas.cal_state, CalibrationState::ExternalApplied);
    assert_eq!(
        ir_meas.applied_cal.as_ref().unwrap().source_name,
        "umik_90deg.txt"
    );
    // Double-apply must be strictly blocked even with force=true.
    assert!(!ir_meas.apply_dual_calibration(&dual, true).unwrap());

    let grid = LogFreqGrid::standard_audio();
    let cal_ir = ir_meas.ir.as_deref().unwrap();
    let arr = find_direct_arrival(cal_ir, ir_meas.ir_peak_index).unwrap();
    let fdw =
        compute_fdw_spectrum(cal_ir, 48_000, arr.peak_index, &grid, &FdwConfig::default()).unwrap();
    for &f_check in &[100.0, 1_000.0, 5_000.0, 10_000.0, 15_000.0] {
        let idx = grid.nearest_index(f_check);
        assert!(
            fdw.mag_db[idx].abs() < 0.1,
            "Phase 0 IR-domain cal residual at {f_check} Hz = {:+.3} dB (expected < 0.1 dB)",
            fdw.mag_db[idx]
        );
    }

    // Verify [verify] and [geometry] config round-trip and bounds validation.
    let cfg = RoomfirConfig {
        geometry: Some(RoomGeometryConfig {
            dims_m: [4.2, 5.5, 2.7],
            speaker_l_m: [1.1, 0.8, 1.0],
            speaker_r_m: [3.1, 0.8, 1.0],
            listener_m: [2.1, 3.2, 1.0],
            surface_absorption: 0.18,
        }),
        ..RoomfirConfig::default()
    };
    let toml_str = cfg.to_toml_string().unwrap();
    let parsed = RoomfirConfig::from_toml_str(&toml_str).unwrap();
    assert_eq!(parsed, cfg);
    // Out-of-room speaker coordinate must fail validation.
    let mut bad_cfg = cfg;
    bad_cfg.geometry.as_mut().unwrap().speaker_l_m[0] = 9.0;
    assert!(bad_cfg.validate().is_err());
}

#[test]
fn samples_umik1_calibration_files_parse_and_load_via_example_config() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir.parent().unwrap().parent().unwrap();
    let example_toml = repo_root.join("roomfir.example.toml");

    let cfg = RoomfirConfig::load(&example_toml).expect("load roomfir.example.toml");
    // BUG-4: example config keeps sample calibration paths commented out so users never
    // silently apply someone else's UMIK-1 serial calibration.
    assert!(
        cfg.effective_cal_direct_path().is_none(),
        "example config must not enable sample calibration.direct_path by default"
    );
    assert!(
        cfg.effective_cal_vertical_path().is_none(),
        "example config must not enable sample calibration.vertical_path by default"
    );
    assert_eq!(cfg.effective_mic_angle_deg(), 90.0);

    let direct_path = repo_root.join("samples/calibration/usb-mic-example/7211809.txt");
    let vertical_path = repo_root.join("samples/calibration/usb-mic-example/7211809_90deg.txt");
    assert!(direct_path.is_file(), "missing {}", direct_path.display());
    assert!(
        vertical_path.is_file(),
        "missing {}",
        vertical_path.display()
    );

    let cal_0 = MicCalibration::load(&direct_path).expect("parse 7211809.txt");
    let cal_90 = MicCalibration::load(&vertical_path).expect("parse 7211809_90deg.txt");
    assert_eq!(cal_0.sensitivity_db, Some(-1.077));
    assert_eq!(cal_90.sensitivity_db, Some(-1.077));
    assert!(cal_0.freqs_hz.len() > 200);
    assert!(cal_90.freqs_hz.len() > 200);
    assert!(cal_0.freqs_hz[0] <= 15.0 && *cal_0.freqs_hz.last().unwrap() >= 19_000.0);
    assert!(
        (cal_0.gain_db_at(10_000.0) - cal_90.gain_db_at(10_000.0)).abs() > 1.0,
        "UMIK-1 0-deg vs 90-deg curves should diverge at 10 kHz"
    );

    let dual = DualMicCalibration {
        direct_0deg: Some(cal_0),
        vertical_90deg: Some(cal_90),
    };
    assert_eq!(
        dual.select_for_angle(Some(0.0)).unwrap().source_name,
        "7211809.txt"
    );
    assert_eq!(
        dual.select_for_angle(Some(90.0)).unwrap().source_name,
        "7211809_90deg.txt"
    );
}

#[test]
fn synthetic_mdat_extracts_lr_ir_fr_harmonics_and_guards() {
    let mut b = MockMdatBuilder::new();
    // Use 96 kHz (not 48 kHz!) to verify M2 sampleRate extraction is never a silent default.
    b.push_meas_with_rate("L main", "DAC, L, Vol", 96_000, false, true);
    b.push_meas_with_rate("R main", "DAC, R, Vol", 96_000, true, false);
    let set = parse_mdat_bytes(&b.finish()).unwrap();

    assert_eq!(set.left.len(), 1);
    assert_eq!(set.right.len(), 1);
    assert!(set.unassigned.is_empty());

    let l = &set.left[0];
    assert_eq!(l.label, "L main");
    assert_eq!(l.sample_rate_hz, Some(96_000));
    assert!(!l.used_timing_ref);
    assert!(l.uses_embedded_cal);
    assert_eq!(l.cal_state, CalibrationState::Embedded);
    assert!(!should_apply_external_cal(l, false));
    assert!(should_apply_external_cal(l, true));
    assert_eq!(
        l.ir.as_deref(),
        Some(&[0.0, 0.1_f32 as f64, 1.0, -0.25][..])
    );
    assert_eq!(l.ir_peak_index, Some(2));
    assert!((l.ir_start_time_s - (-0.5)).abs() < 1e-12);

    let fr = l.fr.as_ref().unwrap();
    assert_eq!(fr.freqs_hz, vec![100.0, 200.0, 400.0]);
    assert_eq!(fr.spl_db, vec![70.0, 72.0, 71.0]);

    let dist = l.distortion.as_ref().unwrap();
    assert_eq!(dist.freqs_hz, vec![100.0, 1000.0]);
    assert!((dist.harmonic_dbc(2, 0).unwrap() - (-40.0)).abs() < 1e-6);
    assert!((dist.harmonic_dbc(3, 1).unwrap() - (-40.0)).abs() < 1e-6);
    // At 1 kHz: H2=-60 dBc, H3=-40 dBc -> THD ~= -39.956 dBc (~1.005%)
    let thd_1k = dist.thd_percent(1).unwrap();
    assert!((thd_1k - 1.005).abs() < 0.02, "got thd_1k={thd_1k}");

    let r = &set.right[0];
    assert!(r.used_timing_ref);
    assert!(!r.uses_embedded_cal);
    // IO5: usesEmbeddedCalData == false maps to Unknown so external cal cannot be silently double-applied.
    assert_eq!(r.cal_state, CalibrationState::Unknown);
    assert!(!should_apply_external_cal(r, false));
    assert!(should_apply_external_cal(r, true));

    // M2: missing/zero sampleRate with an IR present must return Err (no silent 48 kHz fallback).
    let mut bad = MockMdatBuilder::new();
    bad.push_meas_with_rate("L bad", "DAC, L", 0, false, false);
    assert!(parse_mdat_bytes(&bad.finish()).is_err());
}

#[test]
fn review1_m4_comma_decimal_and_unknown_cal_state_on_txt_fallback() {
    // European comma-decimal export: must NOT split on comma into freq=20, spl=5!
    let eu_txt = "* REW Export\n20,5\t85,3\n100,25\t88,75\n";
    let fr = parse_fr_txt(eu_txt, "eu.txt").unwrap();
    assert!((fr.freqs_hz[0] - 20.5).abs() < 1e-9);
    assert!((fr.spl_db[0] - 85.3).abs() < 1e-9);
    assert!((fr.freqs_hz[1] - 100.25).abs() < 1e-9);
    assert!((fr.spl_db[1] - 88.75).abs() < 1e-9);

    // Non-increasing frequencies must be rejected.
    assert!(parse_fr_txt("100.0 70.0\n50.0 70.0\n", "unsorted.txt").is_err());

    // IO4: ", "-delimited CSV with integer first row must NOT misclassify as comma-decimal!
    let csv_3col = "100, 85.31, -45.2\n200.5, 86.10, -30.5\n1000, 87.25, 0.0\n";
    let fr_csv = parse_fr_txt(csv_3col, "csv3.txt").unwrap();
    assert_eq!(fr_csv.freqs_hz.len(), 3);
    assert!((fr_csv.freqs_hz[1] - 200.5).abs() < 1e-9);
    assert!((fr_csv.spl_db[0] - 85.31).abs() < 1e-9);
    assert_eq!(fr_csv.phase_deg.as_ref().unwrap().len(), 3);

    // IO12: "* Vertical: none" must NOT be mistaken for a mic calibration header!
    let mut tmp = std::env::temp_dir();
    tmp.push(format!("R_vertical_note_{}.txt", std::process::id()));
    fs::write(&tmp, "* Vertical: none\n20.0 70.0\n1000.0 75.0\n").unwrap();
    let m_vert = load_fr_txt(&tmp, None).unwrap();
    assert_eq!(m_vert.cal_state, CalibrationState::Unknown);
    fs::write(&tmp, "* Calibration: none\n20.0 70.0\n1000.0 75.0\n").unwrap();
    let m_none = load_fr_txt(&tmp, None).unwrap();
    assert_eq!(m_none.cal_state, CalibrationState::Uncalibrated);
    let _ = fs::remove_file(&tmp);
}

#[test]
fn fallback_mono_wav_and_fr_txt_loaders_work() {
    let mut wav_path = std::env::temp_dir();
    wav_path.push(format!("L_pos1_fallback_{}.wav", std::process::id()));
    let samples = [0.0_f32, 0.25, 1.0, -0.5];
    let data_bytes = (samples.len() * 4) as u32;
    let riff_size = 4 + 24 + 8 + data_bytes;
    {
        let mut f = File::create(&wav_path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&riff_size.to_le_bytes()).unwrap();
        f.write_all(b"WAVE").unwrap();
        f.write_all(b"fmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&3u16.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap();
        f.write_all(&48_000u32.to_le_bytes()).unwrap();
        f.write_all(&(48_000u32 * 4).to_le_bytes()).unwrap();
        f.write_all(&4u16.to_le_bytes()).unwrap();
        f.write_all(&32u16.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_bytes.to_le_bytes()).unwrap();
        for s in samples {
            f.write_all(&s.to_le_bytes()).unwrap();
        }
    }

    let meas = load_ir_wav(&wav_path, None, false).unwrap();
    let _ = fs::remove_file(&wav_path);
    assert_eq!(meas.channel, Some(Channel::Left));
    assert_eq!(meas.sample_rate_hz, Some(48_000));
    assert_eq!(meas.cal_state, CalibrationState::Unknown);
    assert!(!should_apply_external_cal(&meas, false));
    assert_eq!(meas.ir_peak_index, Some(2));
    assert_eq!(meas.ir.as_ref().unwrap().len(), 4);

    let txt = "* REW export\n# Freq(Hz) SPL(dB) Phase(deg)\n20.0 65.5 12.0\n1000.0 75.0 -5.0\n";
    let fr = parse_fr_txt(txt, "R_export.txt").unwrap();
    assert_eq!(fr.freqs_hz, vec![20.0, 1000.0]);
    assert_eq!(fr.spl_db, vec![65.5, 75.0]);
    assert_eq!(fr.phase_deg, Some(vec![12.0, -5.0]));

    let mut txt_path = std::env::temp_dir();
    txt_path.push(format!("R_fallback_{}.txt", std::process::id()));
    fs::write(&txt_path, txt).unwrap();
    let txt_meas = load_fr_txt(&txt_path, None).unwrap();
    let _ = fs::remove_file(&txt_path);
    assert_eq!(txt_meas.channel, Some(Channel::Right));
    assert_eq!(txt_meas.sample_rate_hz, None);
    assert_eq!(txt_meas.cal_state, CalibrationState::Unknown);
    assert!(txt_meas.fr.is_some());
}

#[test]
#[ignore = "local real-data smoke test against rs225_2.mdat (requires ROOMFIR_TEST_CORPUS)"]
fn local_rs225_2_mdat_extracts_lr_ir_and_harmonics() {
    let Some(path) = support::corpus::find_named(
        "local_rs225_2_mdat_extracts_lr_ir_and_harmonics",
        "rs225_2.mdat",
    ) else {
        return;
    };
    let set = load_mdat(&path).expect("load rs225_2.mdat");
    assert_eq!(set.left.len(), 1);
    assert_eq!(set.right.len(), 1);
    assert!(set.unassigned.is_empty());

    for (expected_label, m) in [("L", &set.left[0]), ("R", &set.right[0])] {
        assert_eq!(m.label, expected_label);
        assert_eq!(m.sample_rate_hz, Some(48_000));
        assert!(!m.used_timing_ref);
        assert!(m.uses_embedded_cal);
        assert!(!should_apply_external_cal(m, false));
        assert_eq!(m.ir.as_ref().unwrap().len(), 131_072);
        assert_eq!(m.ir_peak_index, Some(48_000));
        let dist = m.distortion.as_ref().unwrap();
        assert_eq!(dist.freqs_hz.len(), 956);
        assert_eq!(dist.harmonics_spl_db.len(), 8); // H2..H9
        // Sanity check around 1 kHz: THD should be finite and reasonable (< 5%).
        let idx_1k = dist
            .freqs_hz
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| (*a - 1000.0).abs().total_cmp(&(*b - 1000.0).abs()))
            .map(|(i, _)| i)
            .unwrap();
        let thd = dist.thd_percent(idx_1k).unwrap();
        assert!(thd > 0.0 && thd < 5.0, "{expected_label} 1kHz THD={thd}%");
    }
}

#[test]
fn mdat_missing_noise_floor_yields_nan_and_zero_harmonic_annoyance() {
    use roomfir_core::analysis::harmonics::{HarmonicConfig, analyze_harmonics};

    let mut b = MockMdatBuilder::new();
    b.push_meas_full("L no_nf", "DAC, L, Vol", 48_000, false, true, false);
    b.push_meas_full("R no_nf", "DAC, R, Vol", 48_000, false, true, false);
    let set = parse_mdat_bytes(&b.finish()).expect("parse mdat without noiseFloorSPL");

    let dist = set.left[0].distortion.as_ref().expect("distortion present");
    assert!(
        dist.noise_floor_spl_db.iter().all(|v| v.is_nan()),
        "M6: missing noiseFloorSPL must produce NaN, not finite -200 dB, got {:?}",
        dist.noise_floor_spl_db
    );

    let grid = LogFreqGrid::standard_audio();
    let ha = analyze_harmonics(dist, &grid, &HarmonicConfig::default()).expect("analyze_harmonics");
    assert!(
        ha.annoyance_score_01.iter().all(|&s| s == 0.0),
        "M6: missing noiseFloorSPL must yield 0.0 harmonic annoyance everywhere, got max={:.3}",
        ha.annoyance_score_01
            .iter()
            .copied()
            .fold(0.0_f64, f64::max)
    );
}
