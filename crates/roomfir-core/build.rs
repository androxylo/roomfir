// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Embeds the short build git SHA into `ROOMFIR_GIT_SHA` for crossover provenance (§3.3).

use std::path::Path;
use std::process::Command;

fn main() {
    let git_dir = Path::new("../../.git");
    let head_path = git_dir.join("HEAD");
    if head_path.exists() {
        println!("cargo:rerun-if-changed={}", head_path.display());
    }
    println!("cargo:rerun-if-env-changed=ROOMFIR_GIT_SHA");

    // Track the concrete branch ref and packed-refs so ROOMFIR_GIT_SHA updates on every commit (B-11).
    if let Ok(head_text) = std::fs::read_to_string(&head_path) {
        if let Some(ref_rel) = head_text.trim().strip_prefix("ref: ") {
            let ref_path = git_dir.join(ref_rel.trim());
            if ref_path.exists() {
                println!("cargo:rerun-if-changed={}", ref_path.display());
            }
            let packed = git_dir.join("packed-refs");
            if packed.exists() {
                println!("cargo:rerun-if-changed={}", packed.display());
            }
        }
    }

    let sha = std::env::var("ROOMFIR_GIT_SHA")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            let out = Command::new("git")
                .args(["rev-parse", "--short=12", "HEAD"])
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let mut s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if s.is_empty() {
                return None;
            }
            let dirty = Command::new("git")
                .args(["status", "--porcelain", "--untracked-files=no"])
                .output()
                .ok()
                .map(|o| o.status.success() && !o.stdout.is_empty())
                .unwrap_or(false);
            if dirty {
                s.push_str("-dirty");
            }
            Some(s)
        })
        .unwrap_or_else(|| "unknown".to_string());

    println!("cargo:rustc-env=ROOMFIR_GIT_SHA={sha}");
}
