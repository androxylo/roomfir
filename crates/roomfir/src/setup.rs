// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Standalone single-executable helpers for `roomfir`:
//! - `roomfir init [DIR] [--demo] [--force]`
//! - `roomfir doctor [--json]`
//! - `roomfir docs [TOPIC]`
//! - `roomfir licenses`

use std::f64::consts::PI;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::commands::{run_config_init, run_devices};
use roomfir_core::xover::repo::{find_git_exe, resolve_xo_root, run_git_with_timeout};

const THIRD_PARTY_LICENSES: &str = include_str!("../THIRD-PARTY-LICENSES.txt");

const EMBEDDED_DOCS: &[(&str, &str)] = &[
    (
        "getting-started",
        include_str!("../../../docs/getting-started.md"),
    ),
    (
        "room-correction",
        include_str!("../../../docs/room-correction.md"),
    ),
    (
        "cli-reference",
        include_str!("../../../docs/cli-reference.md"),
    ),
    (
        "configuration",
        include_str!("../../../docs/configuration.md"),
    ),
    (
        "mcp-reference",
        include_str!("../../../docs/mcp-reference.md"),
    ),
    (
        "architecture",
        include_str!("../../../docs/architecture.md"),
    ),
    (
        "crossover",
        include_str!("../../../docs/crossover/user-guide.md"),
    ),
];

#[derive(Debug, Clone, Serialize)]
pub struct RoomfirDoctorCheck {
    pub id: &'static str,
    pub ok: bool,
    pub severity: &'static str,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomfirDoctorReport {
    pub schema: &'static str,
    pub ok: bool,
    pub version: &'static str,
    pub os: &'static str,
    pub live_audio_supported: bool,
    pub checks: Vec<RoomfirDoctorCheck>,
}

pub fn run_licenses() {
    print!("{THIRD_PARTY_LICENSES}");
}

pub fn run_docs(topic: Option<&str>) -> Result<(), String> {
    let Some(raw) = topic.map(str::trim).filter(|s| !s.is_empty()) else {
        println!("Available embedded docs topics (`roomfir docs <topic>`):");
        for (name, _) in EMBEDDED_DOCS {
            println!("  - {name}");
        }
        println!("\nOnline docs: https://github.com/androxylo/roomfir/tree/main/docs");
        return Ok(());
    };
    let needle = raw.to_ascii_lowercase().replace('_', "-");
    if let Some((_, text)) = EMBEDDED_DOCS.iter().find(|(k, _)| *k == needle) {
        print!("{text}");
        Ok(())
    } else {
        let names: Vec<&str> = EMBEDDED_DOCS.iter().map(|(k, _)| *k).collect();
        Err(format!(
            "unknown docs topic '{raw}'; available topics: {}",
            names.join(", ")
        ))
    }
}

/// Write a tiny 32-bit IEEE float mono WAV (48 kHz) for zero-hardware `roomfir init --demo`.
fn write_demo_mono_ir_wav(path: &Path, sample_rate_hz: u32, samples: &[f32]) -> Result<(), String> {
    let data_bytes = (samples.len() * 4) as u32;
    let riff_size = 36u32 + data_bytes;
    let byte_rate = sample_rate_hz * 4;
    let mut buf = Vec::with_capacity(44 + data_bytes as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&riff_size.to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
    buf.extend_from_slice(&1u16.to_le_bytes()); // mono
    buf.extend_from_slice(&sample_rate_hz.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&4u16.to_le_bytes()); // block align
    buf.extend_from_slice(&32u16.to_le_bytes()); // bits
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    fs::write(path, buf).map_err(|e| format!("failed to write {}: {e}", path.display()))
}

fn synth_demo_room_ir(sr_hz: u32, len: usize, mode_hz: f64, mode_amp: f64) -> Vec<f32> {
    let sr = f64::from(sr_hz);
    let delay = 24usize;
    let mut ir = vec![0.0_f32; len];
    if delay < len {
        ir[delay] = 0.5;
    }
    let tau_s = 0.14;
    for (i, slot) in ir.iter_mut().enumerate().skip(delay + 1) {
        let t = ((i - delay) as f64) / sr;
        let mode = mode_amp * (-t / tau_s).exp() * (2.0 * PI * mode_hz * t).sin();
        *slot += mode as f32;
    }
    ir
}

pub fn run_init(dir: Option<&Path>, demo: bool, force: bool) -> Result<(), String> {
    let root = dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    for sub in ["measurements", "captures", "filters"] {
        fs::create_dir_all(root.join(sub))
            .map_err(|e| format!("failed to create {}: {e}", root.join(sub).display()))?;
    }
    let cfg_path = root.join("roomfir.toml");
    if force || !cfg_path.exists() {
        let _ = run_config_init(Some(&cfg_path), force)?;
        println!("wrote {}", cfg_path.display());
    } else {
        println!(
            "kept existing {} (pass --force to overwrite)",
            cfg_path.display()
        );
    }
    if demo {
        let demo_l = root.join("measurements").join("demo_L.wav");
        let demo_r = root.join("measurements").join("demo_R.wav");
        let ir_l = synth_demo_room_ir(48_000, 16_384, 62.0, 0.08);
        let ir_r = synth_demo_room_ir(48_000, 16_384, 71.0, 0.07);
        write_demo_mono_ir_wav(&demo_l, 48_000, &ir_l)?;
        write_demo_mono_ir_wav(&demo_r, 48_000, &ir_r)?;
        println!(
            "wrote synthetic demo IRs: {} and {}",
            demo_l.display(),
            demo_r.display()
        );
        println!("\nNext steps (no hardware required):");
        println!(
            "  roomfir inspect \"{}\" \"{}\"",
            demo_l.display(),
            demo_r.display()
        );
        println!(
            "  roomfir design \"{}\" \"{}\" --config \"{}\" --out \"{}\"",
            demo_l.display(),
            demo_r.display(),
            cfg_path.display(),
            root.join("filters").display()
        );
    } else if cfg!(windows) {
        println!("\nNext steps:");
        println!("  roomfir doctor");
        println!("  roomfir devices");
        println!(
            "  roomfir capture --out \"{}\" --confirm-playback",
            root.join("captures").join("latest").display()
        );
    } else {
        println!("\nNext steps (offline mode; live capture is Windows-only):");
        println!("  roomfir doctor");
        println!("  roomfir init --demo");
    }
    Ok(())
}

pub fn run_doctor() -> RoomfirDoctorReport {
    let mut checks = Vec::new();
    let live_audio_supported = cfg!(windows);
    checks.push(RoomfirDoctorCheck {
        id: "platform",
        ok: true,
        severity: if live_audio_supported { "info" } else { "warn" },
        detail: if live_audio_supported {
            "Windows (live WASAPI capture/playback + offline DSP + MCP supported)".to_string()
        } else {
            format!(
                "{} (offline analysis/design/crossover/MCP supported; live WASAPI capture is Windows-only)",
                std::env::consts::OS
            )
        },
        fix: None,
    });

    if let Ok(dev) = run_devices() {
        let ok = if live_audio_supported {
            dev.render_error.is_none() && dev.capture_error.is_none()
        } else {
            true
        };
        let detail = if live_audio_supported {
            format!(
                "DACs: {} (err: {:?}), mics: {} (err: {:?})",
                dev.render_dacs.len(),
                dev.render_error,
                dev.capture_mics.len(),
                dev.capture_error
            )
        } else {
            "skipped live WASAPI enumeration on non-Windows".to_string()
        };
        checks.push(RoomfirDoctorCheck {
            id: "audio_devices",
            ok,
            severity: if ok { "info" } else { "error" },
            detail,
            fix: if ok {
                None
            } else {
                Some(
                    "Check DAC/microphone USB connection and Windows exclusive-mode permissions"
                        .to_string(),
                )
            },
        });
        checks.push(RoomfirDoctorCheck {
            id: "player_config",
            ok: true,
            severity: "info",
            detail: dev.player_config_path.unwrap_or_else(|| {
                "audiophile-player config.toml not found (optional)".to_string()
            }),
            fix: None,
        });
    }

    match find_git_exe() {
        Some(git_path) => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let name_ok = run_git_with_timeout(&cwd, &["config", "--get", "user.name"], 5)
                .map(|(ok, s, _)| ok && !s.trim().is_empty())
                .unwrap_or(false);
            let email_ok = run_git_with_timeout(&cwd, &["config", "--get", "user.email"], 5)
                .map(|(ok, s, _)| ok && !s.trim().is_empty())
                .unwrap_or(false);
            let id_ok = name_ok && email_ok;
            checks.push(RoomfirDoctorCheck {
                id: "git",
                ok: id_ok,
                severity: if id_ok { "info" } else { "warn" },
                detail: if id_ok {
                    format!("git available ({}), user.name/email configured", git_path.display())
                } else {
                    format!("git available ({}), user.name or user.email missing (needed for `xo` auto-commits)", git_path.display())
                },
                fix: if id_ok {
                    None
                } else {
                    Some("Run `git config --global user.name \"Your Name\"` and `git config --global user.email \"you@example.com\"`".to_string())
                },
            });
        }
        None => checks.push(RoomfirDoctorCheck {
            id: "git",
            ok: false,
            severity: "warn",
            detail: "git not found (optional; required only for `roomfir xo` project versioning)"
                .to_string(),
            fix: Some("Install Git to use `roomfir xo` commands".to_string()),
        }),
    }

    match resolve_xo_root(None, None, None) {
        Ok(r) => checks.push(RoomfirDoctorCheck {
            id: "xo_root",
            ok: r.synced_folder_warning.is_none(),
            severity: if r.synced_folder_warning.is_none() {
                "info"
            } else {
                "warn"
            },
            detail: r
                .synced_folder_warning
                .unwrap_or_else(|| format!("{} ({:?})", r.path.display(), r.source)),
            fix: None,
        }),
        Err(e) => checks.push(RoomfirDoctorCheck {
            id: "xo_root",
            ok: false,
            severity: "warn",
            detail: e,
            fix: Some("Pass --xo-root or set ROOMFIR_XO_ROOT".to_string()),
        }),
    }

    let ok = !checks.iter().any(|c| !c.ok && c.severity == "error");
    RoomfirDoctorReport {
        schema: "roomfir.doctor/1",
        ok,
        version: env!("CARGO_PKG_VERSION"),
        os: std::env::consts::OS,
        live_audio_supported,
        checks,
    }
}

pub fn format_doctor_human(rep: &RoomfirDoctorReport) -> String {
    let mut out = format!("roomfir doctor v{} ({})\n", rep.version, rep.os);
    for c in &rep.checks {
        let tag = if c.ok {
            "OK  "
        } else if c.severity == "warn" {
            "WARN"
        } else {
            "FAIL"
        };
        out.push_str(&format!("  [{tag}] {:<14} {}\n", c.id, c.detail));
        if let Some(ref f) = c.fix {
            out.push_str(&format!("         fix: {f}\n"));
        }
    }
    out
}
