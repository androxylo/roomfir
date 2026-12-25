// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Opt-in real-file corpus harness for invariant and round-trip tests.
//!
//! Never fails when `ROOMFIR_TEST_CORPUS` is unset or empty. Supports multiple
//! roots separated by the platform path separator (`;` on Windows, `:` on Unix),
//! deterministic seeded sampling, per-file derived seeds, git-LFS pointer
//! detection, wall-clock budgets, and strict mode (`ROOMFIR_TEST_CORPUS_STRICT=1`).
#![allow(dead_code)]

use std::io::Read as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const ENV_DIR: &str = "ROOMFIR_TEST_CORPUS";
pub const ENV_SEED: &str = "ROOMFIR_TEST_CORPUS_SEED";
pub const ENV_MAX: &str = "ROOMFIR_TEST_CORPUS_MAX";
pub const ENV_BUDGET: &str = "ROOMFIR_TEST_CORPUS_BUDGET_S";
pub const ENV_STRICT: &str = "ROOMFIR_TEST_CORPUS_STRICT";

const DEFAULT_SEED: u64 = 0x524F_4F4D_4649_5231; // "ROOMFIR1"
const MAX_FILE_BYTES: u64 = 256 << 20;
const LFS_MAGIC: &[u8] = b"version https://git-lfs.github.com/spec/";

pub enum Kind {
    Files(&'static [&'static str]),
    FilesMatching(fn(&Path) -> bool),
    DirsWithSuffix(&'static str),
    DirsContaining(&'static str),
}

#[derive(Debug, Clone)]
pub struct Sample {
    pub path: PathBuf,
    pub rel: String,
}

#[derive(Debug, Clone)]
pub enum Verdict {
    Rejected(String),
    Broken(String),
}

pub type Outcome = Result<(), Verdict>;

pub struct Corpus {
    test: &'static str,
    pub seed: u64,
    pub picked: Vec<Sample>,
    total: usize,
    budget: Duration,
    strict: bool,
}

pub fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

pub fn is_lfs_pointer(p: &Path) -> bool {
    let mut head = [0u8; 40];
    std::fs::File::open(p)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok()
        && head.starts_with(LFS_MAGIC)
}

/// Parse `oid sha256:<hex>` from a git-LFS pointer file, if present.
pub fn parse_lfs_pointer_sha256(p: &Path) -> Option<String> {
    if !is_lfs_pointer(p) {
        return None;
    }
    let text = std::fs::read_to_string(p).ok()?;
    for line in text.lines() {
        if let Some(hex) = line.trim().strip_prefix("oid sha256:") {
            let h = hex.trim();
            if h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(h.to_ascii_lowercase());
            }
        }
    }
    None
}

fn env_flag(k: &str) -> bool {
    std::env::var(k).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn env_u64(k: &str) -> Option<u64> {
    std::env::var(k).ok()?.trim().parse().ok()
}

fn seed() -> u64 {
    match std::env::var(ENV_SEED).ok().as_deref().map(str::trim) {
        None | Some("") => DEFAULT_SEED,
        Some("auto") => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(DEFAULT_SEED, |d| d.as_nanos() as u64),
        Some(s) => s
            .strip_prefix("0x")
            .or_else(|| s.strip_prefix("0X"))
            .map_or_else(|| s.parse().ok(), |h| u64::from_str_radix(h, 16).ok())
            .unwrap_or_else(|| panic!("{ENV_SEED}={s:?} is not a u64 / 0x-hex / auto")),
    }
}

fn is_unc_path(p: &Path) -> bool {
    let s = p.to_string_lossy();
    s.starts_with(r"\\") || s.starts_with("//")
}

/// Resolve corpus roots from `ROOMFIR_TEST_CORPUS`, falling back to the workspace root
/// (`CARGO_MANIFEST_DIR/../..`) for relative paths (since `cargo test` runs with CWD set
/// to each crate directory). Blocks UNC network roots.
pub fn configured_roots(test: &'static str) -> Option<(Vec<PathBuf>, Vec<PathBuf>, bool)> {
    let strict = env_flag(ENV_STRICT);
    let Some(raw) = std::env::var_os(ENV_DIR).filter(|v| !v.is_empty()) else {
        eprintln!("skipped: {test}: {ENV_DIR} not set (real-file corpus tests are opt-in)");
        return None;
    };
    let ws_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut roots = Vec::new();
    let mut missing = Vec::new();
    for p in std::env::split_paths(&raw) {
        if p.as_os_str().is_empty() {
            continue;
        }
        assert!(
            !is_unc_path(&p),
            "{test}: refusing UNC/network corpus root '{}'",
            p.display()
        );
        if p.is_dir() {
            roots.push(p);
        } else if p.is_relative() {
            let ws_cand = ws_root.join(&p);
            if ws_cand.is_dir() {
                roots.push(ws_cand);
            } else {
                missing.push(p);
            }
        } else {
            missing.push(p);
        }
    }
    assert!(
        !(strict && !missing.is_empty()),
        "{test}: {ENV_DIR} roots missing: {missing:?}"
    );
    Some((roots, missing, strict))
}

fn walk(root: &Path, dir: &Path, kind: &Kind, out: &mut Vec<Sample>, lfs_skipped: &mut usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(ft) = e.file_type() else {
            continue; // file_type() does not follow symlinks
        };
        if ft.is_symlink() || name.starts_with('.') || name == "target" {
            continue;
        }
        let p = e.path();
        let rel = p
            .strip_prefix(root)
            .unwrap_or(&p)
            .to_string_lossy()
            .replace('\\', "/");
        if ft.is_dir() {
            let hit = match kind {
                Kind::DirsWithSuffix(s) => name.ends_with(s),
                Kind::DirsContaining(f) => p.join(f).is_file(),
                Kind::Files(_) | Kind::FilesMatching(_) => false,
            };
            if hit {
                out.push(Sample { path: p, rel });
            } else {
                walk(root, &p, kind, out, lfs_skipped);
            }
        } else {
            let matched = match kind {
                Kind::Files(exts) => p
                    .extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| exts.iter().any(|w| x.eq_ignore_ascii_case(w))),
                Kind::FilesMatching(pred) => pred(&p),
                Kind::DirsWithSuffix(_) | Kind::DirsContaining(_) => false,
            };
            if matched {
                let size_ok = e.metadata().is_ok_and(|m| m.len() <= MAX_FILE_BYTES);
                if size_ok {
                    if is_lfs_pointer(&p) {
                        *lfs_skipped += 1;
                    } else {
                        out.push(Sample { path: p, rel });
                    }
                }
            }
        }
    }
}

/// Returns `None` (after printing `skipped: ...`) when no corpus is configured or nothing matches.
pub fn sample(
    test: &'static str,
    kind: Kind,
    default_max: usize,
    default_budget_s: u64,
) -> Option<Corpus> {
    let (roots, _missing, strict) = configured_roots(test)?;
    let (mut all, mut lfs) = (Vec::new(), 0usize);
    for r in &roots {
        walk(r, r, &kind, &mut all, &mut lfs);
    }
    all.sort_by(|a, b| a.path.cmp(&b.path)); // walk order is OS-dependent; sort first
    all.dedup_by(|a, b| a.path == b.path); // overlapping roots
    if all.is_empty() {
        eprintln!(
            "skipped: {test}: no matching inputs under {ENV_DIR} ({lfs} git-LFS pointers ignored)"
        );
        return None;
    }
    let seed = seed();
    let mut st = seed;
    for i in (1..all.len()).rev() {
        all.swap(i, (splitmix(&mut st) % (i as u64 + 1)) as usize);
    }
    let total = all.len();
    all.truncate(env_u64(ENV_MAX).map_or(default_max, |v| v as usize).max(1));
    eprintln!(
        "corpus: {test}: seed={seed:#x} picked {}/{total} ({lfs} LFS pointers ignored); reproduce with {ENV_SEED}={seed:#x}",
        all.len()
    );
    Some(Corpus {
        test,
        seed,
        picked: all,
        total,
        budget: Duration::from_secs(env_u64(ENV_BUDGET).unwrap_or(default_budget_s)),
        strict,
    })
}

impl Corpus {
    /// Per-file derived seed so mutations are reproducible independent of sampling order.
    pub fn file_seed(&self, s: &Sample) -> u64 {
        let mut h = self.seed;
        for b in s.rel.bytes() {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01B3);
        }
        h
    }

    pub fn run(self, mut check: impl FnMut(&Corpus, &Sample) -> Outcome) {
        let start = Instant::now();
        let (mut ok, mut rejected, mut broken, mut done) = (0usize, Vec::new(), Vec::new(), 0usize);
        for s in &self.picked {
            if start.elapsed() > self.budget {
                eprintln!(
                    "corpus: {}: budget {:?} exhausted after {done}/{} files",
                    self.test,
                    self.budget,
                    self.picked.len()
                );
                break;
            }
            let t = Instant::now();
            match catch_unwind(AssertUnwindSafe(|| check(&self, s))) {
                Ok(Ok(())) => ok += 1,
                Ok(Err(Verdict::Rejected(r))) => rejected.push(format!("{}: {r}", s.rel)),
                Ok(Err(Verdict::Broken(r))) => broken.push(format!("{}: {r}", s.rel)),
                Err(p) => broken.push(format!(
                    "{}: PANIC {:?}",
                    s.rel,
                    p.downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| p.downcast_ref::<&str>().copied())
                )),
            }
            done += 1;
            eprintln!("corpus: {}: {} in {:?}", self.test, s.rel, t.elapsed());
        }
        for r in &rejected {
            eprintln!(
                "corpus: {}: rejected (not a failure unless STRICT): {r}",
                self.test
            );
        }
        eprintln!(
            "corpus: {}: ok={ok} rejected={} broken={} of {done} run, {} available, seed={:#x}",
            self.test,
            rejected.len(),
            broken.len(),
            self.total,
            self.seed
        );
        let mut fails = broken;
        if self.strict {
            fails.extend(rejected);
        }
        assert!(
            fails.is_empty(),
            "{}: {} file(s) violated invariants (seed={:#x}, {ENV_SEED} to reproduce):\n{}",
            self.test,
            fails.len(),
            self.seed,
            fails.join("\n")
        );
    }
}

/// Copy a directory tree (skipping `.git`, `.lock`, `*.tmp`, symlinks) so stores can be
/// opened without mutating the original corpus directory.
pub fn copy_tree_readonly_source(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".git" || name_str == ".lock" || name_str.ends_with(".tmp") {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let dst_path = dst.join(&name);
        if ft.is_dir() {
            copy_tree_readonly_source(&entry.path(), &dst_path)?;
        } else if ft.is_file() {
            std::fs::copy(entry.path(), dst_path)?;
        }
    }
    Ok(())
}

fn find_named_walk(dir: &Path, target_lower: &str, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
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
            find_named_walk(&p, target_lower, out);
        } else if ft.is_file() && name.to_ascii_lowercase() == target_lower && !is_lfs_pointer(&p) {
            out.push(p);
        }
    }
}

/// Look up one well-known file by name under `ROOMFIR_TEST_CORPUS` (replacement for
/// hardcoded-path `#[ignore]` tests). Prints a skip message and returns `None` when
/// `ROOMFIR_TEST_CORPUS` is unset or the file is absent.
pub fn find_named(test: &'static str, file_name: &str) -> Option<PathBuf> {
    let (roots, _, _) = configured_roots(test)?;
    let target_lower = file_name.to_ascii_lowercase();
    let mut matches = Vec::new();
    for r in &roots {
        find_named_walk(r, &target_lower, &mut matches);
    }
    matches.sort();
    if let Some(p) = matches.into_iter().next() {
        Some(p)
    } else {
        eprintln!("skipped: {test}: '{file_name}' not found under {ENV_DIR}");
        None
    }
}

/// Look up a named directory containing two required files (e.g., `baseline_18hz` with
/// `L_umik.wav` and `R_umik.wav`) under `ROOMFIR_TEST_CORPUS`.
pub fn find_named_dir_with_files(
    test: &'static str,
    dir_name: &str,
    required_files: &[&str],
) -> Option<PathBuf> {
    let (roots, _, _) = configured_roots(test)?;
    let target_lower = dir_name.to_ascii_lowercase();
    let mut matches = Vec::new();
    fn walk_dir(dir: &Path, target_lower: &str, required: &[&str], out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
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
                if name.to_ascii_lowercase() == target_lower
                    && required.iter().all(|f| {
                        let fp = p.join(f);
                        fp.is_file() && !is_lfs_pointer(&fp)
                    })
                {
                    out.push(p);
                } else {
                    walk_dir(&p, target_lower, required, out);
                }
            }
        }
    }
    for r in &roots {
        walk_dir(r, &target_lower, required_files, &mut matches);
    }
    matches.sort();
    if let Some(p) = matches.into_iter().next() {
        Some(p)
    } else {
        eprintln!("skipped: {test}: directory '{dir_name}' not found under {ENV_DIR}");
        None
    }
}
