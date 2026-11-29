// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

use std::f64::consts::PI;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use roomfir_core::config::RoomfirConfig;
use serde_json::Value;

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_roomfir")
}

fn write_mono_f32_wav(path: &Path, sample_rate_hz: u32, samples: &[f64]) {
    let data_bytes = (samples.len() * 4) as u32;
    let riff_size = 4 + 24 + 8 + data_bytes;
    let mut f = File::create(path).unwrap();
    f.write_all(b"RIFF").unwrap();
    f.write_all(&riff_size.to_le_bytes()).unwrap();
    f.write_all(b"WAVE").unwrap();
    f.write_all(b"fmt ").unwrap();
    f.write_all(&16u32.to_le_bytes()).unwrap();
    f.write_all(&3u16.to_le_bytes()).unwrap(); // IEEE float
    f.write_all(&1u16.to_le_bytes()).unwrap(); // mono
    f.write_all(&sample_rate_hz.to_le_bytes()).unwrap();
    f.write_all(&(sample_rate_hz * 4).to_le_bytes()).unwrap();
    f.write_all(&4u16.to_le_bytes()).unwrap();
    f.write_all(&32u16.to_le_bytes()).unwrap();
    f.write_all(b"data").unwrap();
    f.write_all(&data_bytes.to_le_bytes()).unwrap();
    for &s in samples {
        f.write_all(&(s as f32).to_le_bytes()).unwrap();
    }
}

fn synth_peaking_ir(fs: f64, f0_hz: f64, gain_db: f64, q: f64, len: usize, lead: usize) -> Vec<f64> {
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

#[test]
fn cli_config_init_outputs_valid_toml() {
    let out = Command::new(bin_path()).arg("config-init").output().unwrap();
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    let parsed = RoomfirConfig::from_toml_str(&text).unwrap();
    assert_eq!(parsed, RoomfirConfig::default());
}

#[test]
fn cli_inspect_design_and_verify_end_to_end_json() {
    let mut tmp = PathBuf::from(std::env::temp_dir());
    tmp.push(format!("roomfir_cli_e2e_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let l_wav = tmp.join("L_main.wav");
    let r_wav = tmp.join("R_main.wav");
    write_mono_f32_wav(&l_wav, 48_000, &synth_peaking_ir(48_000.0, 80.0, 7.0, 4.0, 16_384, 2_054));
    write_mono_f32_wav(&r_wav, 48_000, &synth_peaking_ir(48_000.0, 80.0, 5.0, 4.0, 16_384, 2_048));

    // 1. `roomfir inspect --json`
    let insp = Command::new(bin_path())
        .args(["inspect", "--timing-ref", "--json"])
        .arg(&l_wav)
        .arg(&r_wav)
        .output()
        .unwrap();
    assert!(insp.status.success(), "inspect stderr={}", String::from_utf8_lossy(&insp.stderr));
    let insp_json: Value = serde_json::from_slice(&insp.stdout).unwrap();
    assert_eq!(insp_json["delay_source"], "timing_reference");
    assert_eq!(insp_json["left"]["sample_rate_hz"], 48_000);
    assert_eq!(insp_json["right"]["sample_rate_hz"], 48_000);

    // 2. `roomfir design --out <dir> --taps 32768 --format f64 --json`
    let prof_dir = tmp.join("profile");
    let des = Command::new(bin_path())
        .args(["design", "--timing-ref", "--taps", "32768", "--format", "f64", "--json", "--out"])
        .arg(&prof_dir)
        .arg(&l_wav)
        .arg(&r_wav)
        .output()
        .unwrap();
    assert!(des.status.success(), "design stderr={}", String::from_utf8_lossy(&des.stderr));
    let des_json: Value = serde_json::from_slice(&des.stdout).unwrap();
    assert_eq!(des_json["manifest"]["schema"], "ap.room_profile/1");
    assert!(prof_dir.join("profile.yaml").exists());
    assert!(prof_dir.join("ir_352800.f64.wav").exists());
    assert!(prof_dir.join("ir_384000.f64.wav").exists());
    assert!(prof_dir.join("curve.csv").exists());
    assert!(prof_dir.join("peak_expansion.csv").exists());
    assert!(prof_dir.join("report.md").exists());

    // 3. `roomfir verify <wav> --json`
    let ver = Command::new(bin_path())
        .args(["verify", "--json"])
        .arg(prof_dir.join("ir_384000.f64.wav"))
        .output()
        .unwrap();
    assert!(ver.status.success(), "verify stderr={}", String::from_utf8_lossy(&ver.stderr));
    let ver_json: Value = serde_json::from_slice(&ver.stdout).unwrap();
    assert_eq!(ver_json["sample_rate_hz"], 384_000);
    assert_eq!(ver_json["upols_impulse_ok"], true);
    assert!(ver_json["gc_parity_err_db"].as_f64().unwrap() < 1e-9);

    // 4. `roomfir verify-acoustic` live mode MUST refuse without --confirm-playback (AGENTS rule 4).
    let unconfirmed = Command::new(bin_path())
        .args(["verify-acoustic", "--profile"])
        .arg(&prof_dir)
        .output()
        .unwrap();
    assert!(
        !unconfirmed.status.success(),
        "live verify-acoustic without --confirm-playback MUST fail safely"
    );
    assert!(
        String::from_utf8_lossy(&unconfirmed.stderr).contains("--confirm-playback"),
        "stderr={}",
        String::from_utf8_lossy(&unconfirmed.stderr)
    );

    // 5. `roomfir verify-acoustic --simulate-seed --duration 1.0 --json` runs end-to-end & exports atomically.
    let va = Command::new(bin_path())
        .args([
            "verify-acoustic",
            "--simulate-seed",
            "--duration",
            "1.0",
            "--json",
            "--profile",
        ])
        .arg(&prof_dir)
        .output()
        .unwrap();
    assert!(
        va.status.success(),
        "verify-acoustic stderr={} stdout={}",
        String::from_utf8_lossy(&va.stderr),
        String::from_utf8_lossy(&va.stdout)
    );
    let va_json: Value = serde_json::from_slice(&va.stdout).unwrap();
    assert_eq!(va_json["simulated"], true);
    assert_eq!(va_json["report"]["c8_passed"], true);
    assert_eq!(va_json["report"]["c9_passed"], true);
    assert!(prof_dir.join("verify_report.json").is_file());
    assert!(prof_dir.join("verify_report.md").is_file());
    assert!(prof_dir.join("rew").join("verified_left_active.txt").is_file());

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn cli_rejects_missing_files_cleanly() {
    let bad = Command::new(bin_path())
        .args(["inspect", "does_not_exist_12345.mdat"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
}

#[test]
#[ignore = "local real-data CLI smoke test on rs225_2.mdat"]
fn local_cli_inspect_rs225_2_mdat_json() {
    let out = Command::new(bin_path())
        .args([
            "inspect",
            "--json",
            r"C:\Users\andro\OneDrive\Documents\CalibratedMicophoneiMM6\Oct26rs225\rs225_2.mdat",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["left"]["primary_label"], "L");
    assert_eq!(v["right"]["primary_label"], "R");
    assert_eq!(v["delay_source"], "unreferenced_skipped");
}
