// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

use std::f64::consts::PI;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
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

#[test]
fn cli_config_init_outputs_valid_toml() {
    let out = Command::new(bin_path())
        .arg("config-init")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let parsed = RoomfirConfig::from_toml_str(&text).unwrap();
    assert_eq!(parsed, RoomfirConfig::default());
}

#[test]
fn cli_inspect_design_and_verify_end_to_end_json() {
    let mut tmp = std::env::temp_dir();
    tmp.push(format!("roomfir_cli_e2e_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let l_wav = tmp.join("L_main.wav");
    let r_wav = tmp.join("R_main.wav");
    write_mono_f32_wav(
        &l_wav,
        48_000,
        &synth_peaking_ir(48_000.0, 80.0, 7.0, 4.0, 16_384, 2_054),
    );
    write_mono_f32_wav(
        &r_wav,
        48_000,
        &synth_peaking_ir(48_000.0, 80.0, 5.0, 4.0, 16_384, 2_048),
    );

    // 1. `roomfir inspect --json` (including CLI room-geometry flags!)
    let insp = Command::new(bin_path())
        .args([
            "inspect",
            "--timing-ref",
            "--room-dims",
            "4.0,5.0,2.5",
            "--speaker-l",
            "1.0,0.8,1.0",
            "--speaker-r",
            "3.0,0.8,1.0",
            "--listener",
            "2.0,3.0,1.0",
            "--json",
        ])
        .arg(&l_wav)
        .arg(&r_wav)
        .output()
        .unwrap();
    assert!(
        insp.status.success(),
        "inspect stderr={}",
        String::from_utf8_lossy(&insp.stderr)
    );
    let insp_json: Value = serde_json::from_slice(&insp.stdout).unwrap();
    assert_eq!(insp_json["delay_source"], "timing_reference");
    assert_eq!(insp_json["left"]["sample_rate_hz"], 48_000);
    assert_eq!(insp_json["right"]["sample_rate_hz"], 48_000);

    // RC10: CLI `design --out` must refuse to overwrite a directory containing an unrelated report.md!
    let foreign_dir = tmp.join("unrelated_dir");
    fs::create_dir_all(&foreign_dir).unwrap();
    fs::write(
        foreign_dir.join("report.md"),
        "# User Notes\nDo not overwrite me.\n",
    )
    .unwrap();
    let clobber = Command::new(bin_path())
        .args(["design", "--timing-ref", "--taps", "32768", "--out"])
        .arg(&foreign_dir)
        .arg(&l_wav)
        .arg(&r_wav)
        .output()
        .unwrap();
    assert!(
        !clobber.status.success(),
        "RC10: CLI design must refuse to overwrite unrelated report.md"
    );
    assert!(
        fs::read_to_string(foreign_dir.join("report.md"))
            .unwrap()
            .contains("Do not overwrite me")
    );

    // 2. `roomfir design --out <dir> --taps 32768 --format f64 --json`
    let prof_dir = tmp.join("profile");
    let des = Command::new(bin_path())
        .args([
            "design",
            "--timing-ref",
            "--taps",
            "32768",
            "--format",
            "f64",
            "--json",
            "--out",
        ])
        .arg(&prof_dir)
        .arg(&l_wav)
        .arg(&r_wav)
        .output()
        .unwrap();
    assert!(
        des.status.success(),
        "design stderr={}",
        String::from_utf8_lossy(&des.stderr)
    );
    let des_json: Value = serde_json::from_slice(&des.stdout).unwrap();
    assert_eq!(des_json["manifest"]["schema"], "ap.room_profile/2");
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
    assert!(
        ver.status.success(),
        "verify stderr={}",
        String::from_utf8_lossy(&ver.stderr)
    );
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
    assert!(
        prof_dir
            .join("overlays")
            .join("verified_left_active.txt")
            .is_file()
    );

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
fn cli_config_calibration_paths_resolve_and_apply_in_inspect_and_design() {
    let mut tmp = std::env::temp_dir();
    tmp.push(format!("roomfir_cli_cal_cfg_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let l_wav = tmp.join("L_main.wav");
    let r_wav = tmp.join("R_main.wav");
    write_mono_f32_wav(
        &l_wav,
        48_000,
        &synth_peaking_ir(48_000.0, 100.0, 4.0, 3.0, 8_192, 512),
    );
    write_mono_f32_wav(
        &r_wav,
        48_000,
        &synth_peaking_ir(48_000.0, 100.0, 4.0, 3.0, 8_192, 512),
    );

    // Write a relative calibration file with a +6 dB midband mic offset so applying it lowers SPL by 6 dB.
    let cal_90 = tmp.join("mic_90.txt");
    fs::write(
        &cal_90,
        "\"Sens Factor = -1.0dB\"\n20.0 6.0\n1000.0 6.0\n20000.0 6.0\n",
    )
    .unwrap();
    let cfg_path = tmp.join("roomfir.toml");
    fs::write(
        &cfg_path,
        "[calibration]\nvertical_path = \"mic_90.txt\"\ndefault_mic_angle_deg = 90.0\n",
    )
    .unwrap();

    let base_out = Command::new(bin_path())
        .args(["inspect", "--json"])
        .arg(&l_wav)
        .arg(&r_wav)
        .output()
        .unwrap();
    assert!(base_out.status.success());
    let base_json: Value = serde_json::from_slice(&base_out.stdout).unwrap();

    // 1. Raw mono WAV has CalibrationState::Unknown (double-cal guard): needs --force-cal to apply.
    let cal_guarded_out = Command::new(bin_path())
        .args(["inspect", "--json", "--config"])
        .arg(&cfg_path)
        .arg(&l_wav)
        .arg(&r_wav)
        .output()
        .unwrap();
    assert!(cal_guarded_out.status.success());
    let cal_guarded_json: Value = serde_json::from_slice(&cal_guarded_out.stdout).unwrap();
    let base_mid = base_json["left"]["midband_ref_db"].as_f64().unwrap();
    assert!(
        (cal_guarded_json["left"]["midband_ref_db"].as_f64().unwrap() - base_mid).abs() < 0.05,
        "Unknown-state WAV must remain protected by double-cal guard without --force-cal"
    );

    let cal_forced_out = Command::new(bin_path())
        .args(["inspect", "--json", "--force-cal", "--config"])
        .arg(&cfg_path)
        .arg(&l_wav)
        .arg(&r_wav)
        .output()
        .unwrap();
    assert!(
        cal_forced_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&cal_forced_out.stderr)
    );
    let cal_forced_json: Value = serde_json::from_slice(&cal_forced_out.stdout).unwrap();
    let cal_mid = cal_forced_json["left"]["midband_ref_db"].as_f64().unwrap();
    assert!(
        ((base_mid - cal_mid) - 6.0).abs() < 0.25,
        "expected config [calibration] with --force-cal to shift midband by -6.0 dB (base={base_mid:.2}, cal={cal_mid:.2})"
    );

    // 2. Explicitly uncalibrated FR .txt (* Calibration: none) applies config [calibration] automatically!
    let l_txt = tmp.join("L_uncal.txt");
    let r_txt = tmp.join("R_uncal.txt");
    let flat_fr =
        "* Calibration: none\n20.0 80.0\n200.0 80.0\n1000.0 80.0\n4000.0 80.0\n20000.0 80.0\n";
    fs::write(&l_txt, flat_fr).unwrap();
    fs::write(&r_txt, flat_fr).unwrap();
    let txt_out = Command::new(bin_path())
        .args(["inspect", "--json", "--config"])
        .arg(&cfg_path)
        .arg(&l_txt)
        .arg(&r_txt)
        .output()
        .unwrap();
    assert!(
        txt_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&txt_out.stderr)
    );
    let txt_json: Value = serde_json::from_slice(&txt_out.stdout).unwrap();
    let txt_mid = txt_json["left"]["midband_ref_db"].as_f64().unwrap();
    assert!(
        (txt_mid - 74.0).abs() < 0.25,
        "expected uncalibrated FR .txt to auto-apply config [calibration] (80 - 6 = 74 dB, got {txt_mid:.2})"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
#[ignore = "local real-data CLI smoke test on rs225_2.mdat (requires ROOMFIR_TEST_CORPUS)"]
fn local_cli_inspect_rs225_2_mdat_json() {
    fn find_corpus_file(file_name: &str) -> Option<std::path::PathBuf> {
        let raw = std::env::var_os("ROOMFIR_TEST_CORPUS").filter(|v| !v.is_empty())?;
        let ws_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let target_lower = file_name.to_ascii_lowercase();
        fn walk(dir: &Path, target: &str, out: &mut Vec<std::path::PathBuf>) {
            let Ok(rd) = fs::read_dir(dir) else {
                return;
            };
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let Ok(ft) = e.file_type() else {
                    continue;
                };
                if ft.is_symlink() || name.starts_with('.') || name == "target" {
                    continue;
                }
                let p = e.path();
                if ft.is_dir() {
                    walk(&p, target, out);
                } else if ft.is_file() && name.to_ascii_lowercase() == target {
                    out.push(p);
                }
            }
        }
        let mut found = Vec::new();
        for p in std::env::split_paths(&raw) {
            let root = if p.is_dir() {
                p
            } else if p.is_relative() && ws_root.join(&p).is_dir() {
                ws_root.join(&p)
            } else {
                continue;
            };
            walk(&root, &target_lower, &mut found);
        }
        found.sort();
        found.into_iter().next()
    }

    let Some(path) = find_corpus_file("rs225_2.mdat") else {
        eprintln!(
            "skipped: local_cli_inspect_rs225_2_mdat_json: rs225_2.mdat not found under ROOMFIR_TEST_CORPUS"
        );
        return;
    };

    let out = Command::new(bin_path())
        .args(["inspect", "--json", &path.to_string_lossy()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["left"]["primary_label"], "L");
    assert_eq!(v["right"]["primary_label"], "R");
    assert_eq!(v["delay_source"], "unreferenced_skipped");
}

#[test]
fn cli_panel_experiment_plan_round2_carries_over_placed_panels_and_guards_overwrite() {
    let tmp = std::env::temp_dir().join(format!("roomfir_cli_panel_round2_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    // Synthesize baseline L/R IRs with a strong ~63 Hz mode + early side-wall reflection (~4.5 ms).
    let sr = 48_000u32;
    let mut base_l = synth_peaking_ir(f64::from(sr), 63.0, 9.0, 6.0, 16_384, 512);
    let mut base_r = synth_peaking_ir(f64::from(sr), 63.0, 8.5, 6.0, 16_384, 512);
    // Inject strong early reflection around 4.5 ms (~216 samples after direct arrival at 512)
    base_l[512 + 216] += 0.45;
    base_r[512 + 216] += 0.45;
    let base_l_path = tmp.join("L_base.wav");
    let base_r_path = tmp.join("R_base.wav");
    write_mono_f32_wav(&base_l_path, sr, &base_l);
    write_mono_f32_wav(&base_r_path, sr, &base_r);

    // Synthesize improved candidate IRs (reflection attenuated + modal peak reduced).
    let cand_l = synth_peaking_ir(f64::from(sr), 63.0, 3.0, 6.0, 16_384, 512);
    let cand_r = synth_peaking_ir(f64::from(sr), 63.0, 3.0, 6.0, 16_384, 512);
    let cand_l_path = tmp.join("L_cand.wav");
    let cand_r_path = tmp.join("R_cand.wav");
    write_mono_f32_wav(&cand_l_path, sr, &cand_l);
    write_mono_f32_wav(&cand_r_path, sr, &cand_r);

    let state_path = tmp.join("panel_experiment.json");
    let geom_args = [
        "--room-dims",
        "4.2,5.0,2.6",
        "--speaker-l",
        "0.9,1.0,1.0",
        "--speaker-r",
        "3.3,1.0,1.0",
        "--listener",
        "2.1,3.2,1.0",
    ];

    // 1. Round 1 plan
    let r1_out = Command::new(bin_path())
        .args(["panel-experiment-plan", "--seed"])
        .arg(&base_l_path)
        .arg(&base_r_path)
        .args(geom_args)
        .args(["--state"])
        .arg(&state_path)
        .args(["--round", "1", "--max-candidates", "4", "--json"])
        .output()
        .unwrap();
    assert!(
        r1_out.status.success(),
        "round 1 plan failed: {}",
        String::from_utf8_lossy(&r1_out.stderr)
    );
    let r1_json: Value = serde_json::from_slice(&r1_out.stdout).unwrap();
    assert_eq!(r1_json["panel_round"], 1);
    let r1_cands = r1_json["candidates"].as_array().unwrap();
    assert!(
        r1_cands.len() >= 2,
        "expected >= 2 candidates in round 1, got {}",
        r1_cands.len()
    );
    let winner_id = r1_cands[0]["candidate_id"].as_str().unwrap().to_string();
    let winner_loc: [f64; 3] = [
        r1_cands[0]["location_m"][0].as_f64().unwrap(),
        r1_cands[0]["location_m"][1].as_f64().unwrap(),
        r1_cands[0]["location_m"][2].as_f64().unwrap(),
    ];

    // 2. Record improved candidate in round 1 so winner_candidate_id is set.
    let rec_out = Command::new(bin_path())
        .args(["panel-experiment-record", "--state"])
        .arg(&state_path)
        .args(["--candidate-id", &winner_id, "--baseline"])
        .arg(&base_l_path)
        .arg(&base_r_path)
        .args(["--candidate"])
        .arg(&cand_l_path)
        .arg(&cand_r_path)
        .args(geom_args)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        rec_out.status.success(),
        "round 1 record failed: {}",
        String::from_utf8_lossy(&rec_out.stderr)
    );
    let rec_json: Value = serde_json::from_slice(&rec_out.stdout).unwrap();
    assert_eq!(rec_json["winner_candidate_id"], winner_id);

    // 3. Re-running --round 1 or skipping to --round 3 without --force must fail and leave state intact.
    for bad_round in ["1", "3"] {
        let bad_out = Command::new(bin_path())
            .args(["panel-experiment-plan", "--seed"])
            .arg(&base_l_path)
            .arg(&base_r_path)
            .args(geom_args)
            .args(["--state"])
            .arg(&state_path)
            .args(["--round", bad_round, "--json"])
            .output()
            .unwrap();
        assert!(
            !bad_out.status.success(),
            "expected --round {bad_round} without --force to fail"
        );
    }

    // 4. Advancing to --round 2 carries over winner into placed_panels, archives round 1 results,
    //    and excludes spots within 0.40 m of the placed panel.
    let r2_out = Command::new(bin_path())
        .args(["panel-experiment-plan", "--seed"])
        .arg(&base_l_path)
        .arg(&base_r_path)
        .args(geom_args)
        .args(["--state"])
        .arg(&state_path)
        .args(["--round", "2", "--max-candidates", "4", "--json"])
        .output()
        .unwrap();
    assert!(
        r2_out.status.success(),
        "round 2 plan failed: {}",
        String::from_utf8_lossy(&r2_out.stderr)
    );
    let r2_json: Value = serde_json::from_slice(&r2_out.stdout).unwrap();
    assert_eq!(r2_json["panel_round"], 2);
    let placed = r2_json["placed_panels"].as_array().unwrap();
    assert_eq!(
        placed.len(),
        1,
        "expected round 1 winner carried into placed_panels"
    );
    assert_eq!(placed[0]["candidate_id"], winner_id);

    let completed = r2_json["completed_rounds"].as_array().unwrap();
    assert_eq!(
        completed.len(),
        1,
        "expected round 1 archived in completed_rounds"
    );
    assert_eq!(completed[0]["panel_round"], 1);
    assert_eq!(completed[0]["winner_candidate_id"], winner_id);
    assert_eq!(completed[0]["results"].as_array().unwrap().len(), 1);

    for cand in r2_json["candidates"].as_array().unwrap() {
        let dx = cand["location_m"][0].as_f64().unwrap() - winner_loc[0];
        let dy = cand["location_m"][1].as_f64().unwrap() - winner_loc[1];
        let dz = cand["location_m"][2].as_f64().unwrap() - winner_loc[2];
        let dist = (dx * dx + dy * dy + dz * dz).sqrt();
        assert!(
            dist >= 0.40 - 1e-9,
            "round 2 candidate {} is only {dist:.3} m from placed panel {winner_id}",
            cand["candidate_id"]
        );
    }

    // 5. Passing --force allows explicitly resetting back to round 1.
    let force_out = Command::new(bin_path())
        .args(["panel-experiment-plan", "--seed"])
        .arg(&base_l_path)
        .arg(&base_r_path)
        .args(geom_args)
        .args(["--state"])
        .arg(&state_path)
        .args(["--round", "1", "--force", "--json"])
        .output()
        .unwrap();
    assert!(
        force_out.status.success(),
        "--force reset failed: {}",
        String::from_utf8_lossy(&force_out.stderr)
    );
    let force_json: Value = serde_json::from_slice(&force_out.stdout).unwrap();
    assert_eq!(force_json["panel_round"], 1);
    assert!(force_json["placed_panels"].as_array().unwrap().is_empty());

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn cli_seed_provenance_cal_parity_and_capture_overwrite_guard() {
    let tmp =
        std::env::temp_dir().join(format!("roomfir_cli_seed_prov_cap_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    // 1. Write a mic cal file (+8 dB below 45 Hz, 0 dB above 60 Hz) and config referencing it.
    //    Applying cal subtracts +8 dB below 45 Hz from a flat 80 dB uncalibrated FR, shifting
    //    `lf_rolloff_hz` from ~20 Hz (uncalibrated) up to ~50 Hz (calibrated).
    let cal_path = tmp.join("mic_90deg.txt");
    fs::write(
        &cal_path,
        "* LF-boosted test mic cal\n20.0 8.0\n45.0 8.0\n60.0 0.0\n1000.0 0.0\n20000.0 0.0\n",
    )
    .unwrap();
    let cfg_path = tmp.join("roomfir.toml");
    fs::write(
        &cfg_path,
        "[calibration]\nvertical_path = \"mic_90deg.txt\"\ndefault_mic_angle_deg = 90.0\n",
    )
    .unwrap();

    // 2. Write uncalibrated FR .txt files (* Calibration: none) so design applies the mic cal.
    let l_txt = tmp.join("L_uncal.txt");
    let r_txt = tmp.join("R_uncal.txt");
    let fr_body = "* Calibration: none\n20.0 80.0\n35.0 80.0\n50.0 80.0\n100.0 80.0\n500.0 80.0\n1000.0 80.0\n4000.0 80.0\n20000.0 80.0\n";
    fs::write(&l_txt, fr_body).unwrap();
    fs::write(&r_txt, fr_body).unwrap();

    let prof_dir = tmp.join("profile");
    let design_out = Command::new(bin_path())
        .args(["design", "--config"])
        .arg(&cfg_path)
        .args(["--out"])
        .arg(&prof_dir)
        .args(["--taps", "65536", "--allow-fail", "--json"])
        .arg(&l_txt)
        .arg(&r_txt)
        .output()
        .unwrap();
    assert!(
        design_out.status.success(),
        "design failed: {}",
        String::from_utf8_lossy(&design_out.stderr)
    );
    let design_json: Value = serde_json::from_slice(&design_out.stdout).unwrap();
    let seed_files = design_json["manifest"]["seed_files"]
        .as_array()
        .expect("seed_files provenance array in manifest");
    assert_eq!(seed_files.len(), 2);
    for sf in seed_files {
        let sha = sf["sha256"].as_str().unwrap();
        assert_eq!(sha.len(), 64, "expected 64-hex SHA-256, got {sha}");
    }
    let design_lf = design_json["manifest"]["left"]["lf_rolloff_hz"]
        .as_f64()
        .unwrap();
    assert!(
        design_lf > 40.0,
        "design should apply LF mic cal to uncalibrated seed (expected lf_rolloff_hz > 40 Hz, got {design_lf:.2})"
    );

    // 3. `room-report --offline` (without --seed) resolves seed_files AND applies the config cal!
    let rep_dir = tmp.join("report_ok");
    let rep_out = Command::new(bin_path())
        .args(["room-report", "--profile"])
        .arg(&prof_dir)
        .args(["--out"])
        .arg(&rep_dir)
        .args(["--offline", "--json"])
        .output()
        .unwrap();
    assert!(
        rep_out.status.success(),
        "room-report offline failed: {}",
        String::from_utf8_lossy(&rep_out.stderr)
    );
    let rep_json: Value = serde_json::from_slice(&rep_out.stdout).unwrap();
    let rep_lf = rep_json["left_lf_rolloff_hz"].as_f64().unwrap();
    assert!(
        (rep_lf - design_lf).abs() < 1.0 && rep_lf > 40.0,
        "room-report must reload seeds with config cal (design_lf={design_lf:.2}, report_lf={rep_lf:.2})"
    );

    // 4. Modifying L_uncal.txt on disk causes default-seed `room-report` to fail SHA-256 check!
    fs::write(
        &l_txt,
        "* Calibration: none\n20.0 82.0\n100.0 82.0\n500.0 82.0\n1000.0 82.0\n4000.0 82.0\n20000.0 82.0\n",
    )
    .unwrap();
    let rep_bad = Command::new(bin_path())
        .args(["room-report", "--profile"])
        .arg(&prof_dir)
        .args(["--out"])
        .arg(tmp.join("report_bad"))
        .args(["--offline", "--json"])
        .output()
        .unwrap();
    assert!(
        !rep_bad.status.success(),
        "room-report must fail when default seed file changed since profile design"
    );
    let stderr = String::from_utf8_lossy(&rep_bad.stderr);
    assert!(
        stderr.contains("modified since profile design") && stderr.contains("sha256"),
        "expected sha256 mismatch message, got: {stderr}"
    );

    // 5. `capture` refuses to overwrite existing L_mic.wav without --force (before opening DAC).
    let cap_dir = tmp.join("existing_cap");
    fs::create_dir_all(&cap_dir).unwrap();
    fs::write(cap_dir.join("L_mic.wav"), b"existing").unwrap();
    let cap_out = Command::new(bin_path())
        .args(["capture", "--out"])
        .arg(&cap_dir)
        .args(["--confirm-playback", "--json"])
        .output()
        .unwrap();
    assert!(
        !cap_out.status.success(),
        "capture must refuse overwriting existing L_mic.wav without --force"
    );
    let cap_err = String::from_utf8_lossy(&cap_out.stderr);
    assert!(
        cap_err.contains("already contains L_mic.wav/R_mic.wav") && cap_err.contains("--force"),
        "unexpected capture overwrite error: {cap_err}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn cli_xo_init_safety_roles_and_human_plan_checklist() {
    let tmp = std::env::temp_dir().join(format!("roomfir_xo_safety_cli_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let xo_root = tmp.join("xo-projects");

    // 1. repo-init defaults to preferred LFS and succeeds cleanly
    let repo_out = Command::new(bin_path())
        .args(["xo", "repo-init"])
        .arg(&xo_root)
        .args(["--json"])
        .output()
        .unwrap();
    assert!(
        repo_out.status.success(),
        "xo repo-init failed: {}",
        String::from_utf8_lossy(&repo_out.stderr)
    );

    // 2. woofer,horn,ribbon must NOT auto-assign role: midrange to 'horn'
    let out_3way = Command::new(bin_path())
        .args(["xo", "init", "horn3", "--xo-root"])
        .arg(&xo_root)
        .args(["--ways", "woofer,horn,ribbon", "--json"])
        .output()
        .unwrap();
    assert!(
        out_3way.status.success(),
        "xo init horn3 failed: {}",
        String::from_utf8_lossy(&out_3way.stderr)
    );
    let proj_3way = fs::read_to_string(xo_root.join("horn3.xoproj/project.yaml")).unwrap();
    assert!(
        !proj_3way.contains("role: midrange"),
        "horn must not be auto-labelled midrange:\n{proj_3way}"
    );
    assert!(
        String::from_utf8_lossy(&out_3way.stdout).contains("tweeter-like"),
        "expected warning explaining unset role for middle tweeter-like way"
    );

    // 3. woofer,compression with explicit --roles succeeds
    let out_roles = Command::new(bin_path())
        .args(["xo", "init", "comp-roles", "--xo-root"])
        .arg(&xo_root)
        .args(["--ways", "woofer,compression", "--roles", "woofer,tweeter"])
        .output()
        .unwrap();
    assert!(
        out_roles.status.success(),
        "xo init with --roles failed: {}",
        String::from_utf8_lossy(&out_roles.stderr)
    );

    // 4. woofer,compression without --roles defaults trailing way to tweeter (fail-safe) with warning
    let out_auto = Command::new(bin_path())
        .args(["xo", "init", "comp-auto", "--xo-root"])
        .arg(&xo_root)
        .args(["--ways", "woofer,compression", "--json"])
        .output()
        .unwrap();
    assert!(
        out_auto.status.success(),
        "xo init comp-auto failed: {}",
        String::from_utf8_lossy(&out_auto.stderr)
    );
    let proj_auto = fs::read_to_string(xo_root.join("comp-auto.xoproj/project.yaml")).unwrap();
    assert!(
        proj_auto.contains("role: tweeter"),
        "trailing unclassified way must fail-safe to tweeter:\n{proj_auto}"
    );

    // 5. Human-readable `xo plan` prints numbered checklist, wiring instructions, and D11 800 Hz note
    let plan_out = Command::new(bin_path())
        .args(["xo", "plan", "--project", "comp-auto", "--xo-root"])
        .arg(&xo_root)
        .args(["--side", "left"])
        .output()
        .unwrap();
    assert!(
        plan_out.status.success(),
        "xo plan failed: {}",
        String::from_utf8_lossy(&plan_out.stderr)
    );
    let plan_txt = String::from_utf8_lossy(&plan_out.stdout);
    assert!(
        plan_txt.contains("1. [ ]") && plan_txt.contains("wire") && plan_txt.contains("800 Hz"),
        "human xo plan missing checklist/wiring/D11 safety note:\n{plan_txt}"
    );

    // 6. Human `roomfir --help` leads with FIRST TIME? quick start
    let help_out = Command::new(bin_path()).arg("--help").output().unwrap();
    let help_txt = String::from_utf8_lossy(&help_out.stdout);
    assert!(
        help_txt.contains("FIRST TIME?") && help_txt.contains("AI agents:"),
        "help missing human quick start:\n{help_txt}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn bare_invocation_prints_help_and_exits_zero() {
    let out = Command::new(bin_path()).output().expect("spawn");
    assert!(out.status.success(), "exit status {:?}", out.status);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Usage:"),
        "expected Usage: in stdout, got:\n{stdout}"
    );
}
