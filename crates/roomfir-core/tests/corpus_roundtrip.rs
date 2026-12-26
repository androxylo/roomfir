// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Opt-in real-file corpus invariant & round-trip tests (`ROOMFIR_TEST_CORPUS`).
//!
//! When `ROOMFIR_TEST_CORPUS` is unset, every test in this binary prints a skip
//! notice to stderr and returns `ok` in milliseconds. When set to one or more
//! `;`- (Windows) or `:`- (Unix) separated roots, each test deterministically
//! samples real files and checks format, determinism, round-trip, and DSP
//! invariants without asserting golden values.

mod support;

use std::fmt::Write as _;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use audiophile_player_verify::reference::fft_convolve_oneshot;
use roomfir_core::analysis::smoothing::smooth_fractional_octave;
use roomfir_core::analysis::{LogFreqGrid, argmax_abs};
use roomfir_core::config::RoomfirConfig;
use roomfir_core::design::{design_stereo_filters, inspect_measurement_set};
use roomfir_core::io::fallback::{load_fr_txt, load_ir_wav, parse_fr_txt, parse_frd, parse_zma};
use roomfir_core::io::java_ser::JavaStream;
use roomfir_core::io::load_input_paths;
use roomfir_core::io::mdat::{load_mdat, parse_mdat_bytes, parse_mdat_entries_bytes};
use roomfir_core::measure::deconv::deconvolve_sweep;
use roomfir_core::measure::sweep::{SweepConfig, generate_exponential_sweep};
use roomfir_core::report::criteria::{
    DEFAULT_SCHROEDER_HZ, evaluate_criteria, realized_response_db_on_grid,
};
use roomfir_core::report::profile_export::{load_room_profile_manifest, stereo_ir_fingerprint};
use roomfir_core::report::verify_filter_wav;
use roomfir_core::target::curves::parse_fr_target_txt;
use roomfir_core::xover::capture::encode_mono_f32_wav_bytes;
use roomfir_core::xover::digest::load_digest;
use roomfir_core::xover::ingest::list_measurements;
use roomfir_core::xover::problems::load_problems_ledger;
use roomfir_core::xover::provenance::sha256_bytes;
use roomfir_core::xover::schema::digest::CurvesTable;
use roomfir_core::xover::simulate::simulate_state;
use roomfir_core::xover::store::{XoProjectStore, parse_project_yaml, parse_state_yaml};
use roomfir_core::xover::validate::validate_state;
use roomfir_core::{WavOutputFormat, load_mono_wav, load_stereo_wav, write_stereo_wav};
use support::corpus::{self, Kind, Verdict, splitmix};

static TMP_NONCE: AtomicU64 = AtomicU64::new(0);

fn fresh_tmp_dir(tag: &str) -> PathBuf {
    let n = TMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("roomfir_corpus_{tag}_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn norm_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0_f64.to_bits()
    } else {
        v.to_bits()
    }
}

fn check_measurement_invariants(
    idx: usize,
    m: &roomfir_core::io::Measurement,
) -> Result<(), String> {
    if let Some(sr) = m.sample_rate_hz
        && !(8_000..=768_000).contains(&sr)
    {
        return Err(format!(
            "entry {idx}: sample_rate_hz={sr} out of [8k, 768k]"
        ));
    }
    if let Some(ref ir) = m.ir {
        if ir.is_empty() || ir.iter().any(|v| !v.is_finite()) {
            return Err(format!("entry {idx}: empty or non-finite IR"));
        }
        if let Some(pk) = m.ir_peak_index
            && pk >= ir.len()
        {
            return Err(format!(
                "entry {idx}: ir_peak_index {pk} >= ir.len() {}",
                ir.len()
            ));
        }
    }
    if let Some(ref fr) = m.fr {
        if fr.freqs_hz.len() != fr.spl_db.len() {
            return Err(format!("entry {idx}: FR freqs/spl length mismatch"));
        }
        if let Some(ref ph) = fr.phase_deg
            && ph.len() != fr.freqs_hz.len()
        {
            return Err(format!("entry {idx}: FR phase length mismatch"));
        }
        let mut prev_f = 0.0_f64;
        for (k, (&f, &s)) in fr.freqs_hz.iter().zip(fr.spl_db.iter()).enumerate() {
            if !f.is_finite() || f <= prev_f {
                return Err(format!(
                    "entry {idx}: FR freq[{k}]={f} not strictly increasing after {prev_f}"
                ));
            }
            if !s.is_finite() {
                return Err(format!("entry {idx}: FR spl[{k}]={s} not finite"));
            }
            prev_f = f;
        }
        if let Some(ref ph) = fr.phase_deg
            && ph.iter().any(|v| !v.is_finite())
        {
            return Err(format!("entry {idx}: FR phase has non-finite sample"));
        }
    }
    if let Some(ref dist) = m.distortion {
        let n = dist.freqs_hz.len();
        if dist.fundamental_spl_db.len() != n || dist.noise_floor_spl_db.len() != n {
            return Err(format!("entry {idx}: distortion array length mismatch"));
        }
        if dist.freqs_hz.iter().any(|v| !v.is_finite())
            || dist.fundamental_spl_db.iter().any(|v| v.is_infinite())
            || dist.noise_floor_spl_db.iter().any(|v| v.is_infinite())
        {
            return Err(format!("entry {idx}: distortion contains +/-inf"));
        }
        for (h_idx, h) in dist.harmonics_spl_db.iter().enumerate() {
            if h.len() != n {
                return Err(format!(
                    "entry {idx}: distortion harmonic[{h_idx}] length {} != {n}",
                    h.len()
                ));
            }
            if h.iter().any(|v| v.is_infinite()) {
                return Err(format!(
                    "entry {idx}: distortion harmonic[{h_idx}] has +/-inf"
                ));
            }
        }
    }
    if !m.spl_offset_db.is_finite() {
        return Err(format!(
            "entry {idx}: spl_offset_db={} not finite",
            m.spl_offset_db
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------- P2 (real)

#[test]
fn corpus_text_measurements_roundtrip() {
    let Some(c) = corpus::sample(
        "text_measurements",
        Kind::Files(&["txt", "frd", "zma"]),
        32,
        20,
    ) else {
        return;
    };
    c.run(|_, s| {
        let text = fs::read_to_string(&s.path).map_err(|e| Verdict::Rejected(e.to_string()))?;
        let ext = s
            .path
            .extension()
            .and_then(|x| x.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        if ext == "zma" {
            let zma = parse_zma(&text, &s.rel).map_err(Verdict::Rejected)?;
            if zma.freqs_hz.len() < 2 {
                return Err(Verdict::Broken("ZMA < 2 points".into()));
            }
            let mut prev_f = 0.0_f64;
            for (i, (&f, &z)) in zma.freqs_hz.iter().zip(zma.mag_ohm.iter()).enumerate() {
                if !f.is_finite() || f <= prev_f || !z.is_finite() || z <= 0.0 {
                    return Err(Verdict::Broken(format!("ZMA invalid row {i}: f={f} z={z}")));
                }
                prev_f = f;
            }
            if let Some(ref ph) = zma.phase_deg
                && (ph.len() != zma.freqs_hz.len() || ph.iter().any(|v| !v.is_finite()))
            {
                return Err(Verdict::Broken("ZMA phase invalid".into()));
            }

            let mut canon = String::new();
            for i in 0..zma.freqs_hz.len() {
                if let Some(ref ph) = zma.phase_deg {
                    let _ = writeln!(canon, "{}\t{}\t{}", zma.freqs_hz[i], zma.mag_ohm[i], ph[i]);
                } else {
                    let _ = writeln!(canon, "{}\t{}", zma.freqs_hz[i], zma.mag_ohm[i]);
                }
            }
            let re = parse_zma(&canon, "canon").map_err(Verdict::Broken)?;
            let comma = canon.replace('.', ",");
            let re_comma = parse_zma(&comma, "comma").map_err(Verdict::Broken)?;
            let crlf = canon.replace('\n', "\r\n");
            let re_crlf = parse_zma(&crlf, "crlf").map_err(Verdict::Broken)?;
            for (tag, other) in [("canon", &re), ("comma", &re_comma), ("crlf", &re_crlf)] {
                if other.freqs_hz.len() != zma.freqs_hz.len() {
                    return Err(Verdict::Broken(format!("ZMA {tag}: len mismatch")));
                }
                for i in 0..zma.freqs_hz.len() {
                    if norm_bits(other.freqs_hz[i]) != norm_bits(zma.freqs_hz[i])
                        || norm_bits(other.mag_ohm[i]) != norm_bits(zma.mag_ohm[i])
                    {
                        return Err(Verdict::Broken(format!("ZMA {tag}: mismatch at row {i}")));
                    }
                }
            }
            return Ok(());
        }

        // .txt or .frd
        let fr = if ext == "frd" {
            parse_frd(&text, &s.rel)
        } else {
            parse_fr_txt(&text, &s.rel)
        }
        .map_err(Verdict::Rejected)?;

        if fr.freqs_hz.len() < 2 || fr.freqs_hz.len() != fr.spl_db.len() {
            return Err(Verdict::Broken("FR < 2 points or len mismatch".into()));
        }
        let mut prev_f = 0.0_f64;
        for (i, (&f, &v)) in fr.freqs_hz.iter().zip(fr.spl_db.iter()).enumerate() {
            if !f.is_finite() || f <= prev_f || !v.is_finite() {
                return Err(Verdict::Broken(format!(
                    "FR invalid row {i}: f={f} spl={v}"
                )));
            }
            prev_f = f;
        }
        if let Some(ref ph) = fr.phase_deg
            && (ph.len() != fr.freqs_hz.len() || ph.iter().any(|v| !v.is_finite()))
        {
            return Err(Verdict::Broken("FR phase invalid".into()));
        }

        // Disk loader parity with in-memory parser.
        let from_disk = load_fr_txt(&s.path, None).map_err(Verdict::Broken)?;
        if from_disk.fr.as_ref() != Some(&fr) {
            return Err(Verdict::Broken("load_fr_txt != parse_fr_txt".into()));
        }

        // Cross-check with parse_fr_target_txt when both accept (P1 real-file add-on).
        if let Ok((tf, td)) = parse_fr_target_txt(&text) {
            if tf.len() != fr.freqs_hz.len() {
                return Err(Verdict::Broken(format!(
                    "target parser len {} != FR parser len {}",
                    tf.len(),
                    fr.freqs_hz.len()
                )));
            }
            for i in 0..tf.len() {
                if norm_bits(tf[i]) != norm_bits(fr.freqs_hz[i])
                    || norm_bits(td[i]) != norm_bits(fr.spl_db[i])
                {
                    return Err(Verdict::Broken(format!(
                        "target parser diverged from FR parser at row {i}"
                    )));
                }
            }
        }

        // Canonical render -> parse bit-exact + comma-locale + CRLF transforms.
        let mut canon = String::new();
        for i in 0..fr.freqs_hz.len() {
            if let Some(ref ph) = fr.phase_deg {
                let _ = writeln!(canon, "{}\t{}\t{}", fr.freqs_hz[i], fr.spl_db[i], ph[i]);
            } else {
                let _ = writeln!(canon, "{}\t{}", fr.freqs_hz[i], fr.spl_db[i]);
            }
        }
        let re = parse_fr_txt(&canon, "canon").map_err(Verdict::Broken)?;
        let re_comma = parse_fr_txt(&canon.replace('.', ","), "comma").map_err(Verdict::Broken)?;
        let re_crlf =
            parse_fr_txt(&canon.replace('\n', "\r\n"), "crlf").map_err(Verdict::Broken)?;
        for (tag, other) in [("canon", &re), ("comma", &re_comma), ("crlf", &re_crlf)] {
            if other.freqs_hz.len() != fr.freqs_hz.len() {
                return Err(Verdict::Broken(format!("FR {tag}: len mismatch")));
            }
            for i in 0..fr.freqs_hz.len() {
                if norm_bits(other.freqs_hz[i]) != norm_bits(fr.freqs_hz[i])
                    || norm_bits(other.spl_db[i]) != norm_bits(fr.spl_db[i])
                {
                    return Err(Verdict::Broken(format!("FR {tag}: mismatch at row {i}")));
                }
            }
        }
        Ok(())
    });
}

// ---------------------------------------------------------------- P3

#[test]
fn corpus_mdat_parse_invariants_determinism_and_wav_reexport() {
    let Some(c) = corpus::sample("mdat_invariants", Kind::Files(&["mdat"]), 8, 20) else {
        return;
    };
    c.run(|_, s| {
        let bytes = fs::read(&s.path).map_err(|e| Verdict::Rejected(e.to_string()))?;
        let entries = parse_mdat_entries_bytes(&bytes).map_err(Verdict::Rejected)?;
        if entries.is_empty() {
            return Err(Verdict::Broken(
                "parse_mdat_entries_bytes returned 0 entries".into(),
            ));
        }

        let tmp = fresh_tmp_dir("mdat_reexport");
        for (i, e) in entries.iter().enumerate() {
            if e.rew_index != i {
                let _ = fs::remove_dir_all(&tmp);
                return Err(Verdict::Broken(format!(
                    "entry {i}: rew_index {} != {i}",
                    e.rew_index
                )));
            }
            if e.name.trim().is_empty() {
                let _ = fs::remove_dir_all(&tmp);
                return Err(Verdict::Broken(format!("entry {i}: blank name")));
            }
            if let Err(msg) = check_measurement_invariants(i, &e.measurement) {
                let _ = fs::remove_dir_all(&tmp);
                return Err(Verdict::Broken(msg));
            }
            // IR re-export round-trip via encode_mono_f32_wav_bytes -> load_ir_wav.
            if let (Some(sr), Some(ir)) = (e.measurement.sample_rate_hz, e.measurement.ir.as_ref())
            {
                let wav_bytes = encode_mono_f32_wav_bytes(sr, ir).map_err(Verdict::Broken)?;
                let wav_path = tmp.join(format!("e{i}.wav"));
                fs::write(&wav_path, &wav_bytes).map_err(|err| Verdict::Broken(err.to_string()))?;
                let back = load_ir_wav(&wav_path, None, false).map_err(Verdict::Broken)?;
                let back_ir = back
                    .ir
                    .as_ref()
                    .ok_or_else(|| Verdict::Broken("load_ir_wav returned None IR".into()))?;
                if back.sample_rate_hz != Some(sr) || back_ir.len() != ir.len() {
                    let _ = fs::remove_dir_all(&tmp);
                    return Err(Verdict::Broken(format!(
                        "entry {i}: WAV re-export sr/len mismatch"
                    )));
                }
                for (k, (&a, &b)) in ir.iter().zip(back_ir.iter()).enumerate() {
                    let exp = (a as f32) as f64;
                    if exp.to_bits() != b.to_bits() {
                        let _ = fs::remove_dir_all(&tmp);
                        return Err(Verdict::Broken(format!(
                            "entry {i}: WAV sample[{k}] mismatch {exp} vs {b}"
                        )));
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(&tmp);

        // Determinism: parsing twice yields identical Debug representation.
        let entries2 = parse_mdat_entries_bytes(&bytes).map_err(Verdict::Broken)?;
        if format!("{entries:?}") != format!("{entries2:?}") {
            return Err(Verdict::Broken(
                "non-deterministic parse_mdat_entries_bytes".into(),
            ));
        }

        // load_mdat(path) parity with parse_mdat_bytes(&bytes).
        let set_bytes = parse_mdat_bytes(&bytes).map_err(Verdict::Broken)?;
        let set_disk = load_mdat(&s.path).map_err(Verdict::Broken)?;
        let labels = |set: &roomfir_core::io::MeasurementSet| -> Vec<String> {
            set.left
                .iter()
                .chain(set.right.iter())
                .chain(set.unassigned.iter())
                .map(|m| m.label.clone())
                .collect()
        };
        if labels(&set_bytes) != labels(&set_disk) {
            return Err(Verdict::Broken(
                "load_mdat != parse_mdat_bytes labels".into(),
            ));
        }
        Ok(())
    });
}

// ---------------------------------------------------------------- P4

#[test]
fn corpus_mdat_mutations_never_panic_or_hang() {
    let Some(c) = corpus::sample("mdat_mutations", Kind::Files(&["mdat"]), 4, 20) else {
        return;
    };
    c.run(|corpus, s| {
        let orig = fs::read(&s.path).map_err(|e| Verdict::Rejected(e.to_string()))?;
        if orig.is_empty() {
            return Err(Verdict::Rejected("empty file".into()));
        }
        let mut st = corpus.file_seed(s);
        let max_call = Duration::from_secs(2);

        for m_idx in 0..24usize {
            let mut mutated = orig.clone();
            match m_idx {
                0 => mutated.clear(),
                1 => mutated.truncate(1.min(orig.len())),
                2 => mutated.truncate(4.min(orig.len())),
                3 => mutated.truncate(orig.len().saturating_sub(1)),
                4..=7 => {
                    let cut = (splitmix(&mut st) as usize) % orig.len();
                    mutated.truncate(cut);
                }
                8..=13 => {
                    // Flip one byte in the first 64 bytes (stream header & class descriptors).
                    let pos = (splitmix(&mut st) as usize) % orig.len().min(64);
                    let bit = 1u8 << ((splitmix(&mut st) % 8) as u8);
                    mutated[pos] ^= bit;
                }
                14..=17 => {
                    // Flip one random byte anywhere.
                    let pos = (splitmix(&mut st) as usize) % orig.len();
                    let bit = 1u8 << ((splitmix(&mut st) % 8) as u8);
                    mutated[pos] ^= bit;
                }
                18..=20 => {
                    // Duplicate a random 1..4 KiB span.
                    let span = (1024 + (splitmix(&mut st) as usize % 3072)).min(orig.len());
                    let start = (splitmix(&mut st) as usize) % (orig.len() - span + 1);
                    let chunk = orig[start..start + span].to_vec();
                    let ins = (splitmix(&mut st) as usize) % (mutated.len() + 1);
                    mutated.splice(ins..ins, chunk);
                }
                _ => {
                    // Zero a random 64-byte span.
                    let span = 64.min(orig.len());
                    let start = (splitmix(&mut st) as usize) % (orig.len() - span + 1);
                    for b in &mut mutated[start..start + span] {
                        *b = 0;
                    }
                }
            }

            let t0 = Instant::now();
            let js_res = catch_unwind(AssertUnwindSafe(|| JavaStream::parse(&mutated)));
            if js_res.is_err() {
                return Err(Verdict::Broken(format!(
                    "mutation {m_idx}: JavaStream::parse panicked"
                )));
            }
            if t0.elapsed() > max_call {
                return Err(Verdict::Broken(format!(
                    "mutation {m_idx}: JavaStream::parse took {:?} (> 2s)",
                    t0.elapsed()
                )));
            }

            let t1 = Instant::now();
            let md_res = catch_unwind(AssertUnwindSafe(|| parse_mdat_entries_bytes(&mutated)));
            let entries_res = match md_res {
                Ok(r) => r,
                Err(_) => {
                    return Err(Verdict::Broken(format!(
                        "mutation {m_idx}: parse_mdat_entries_bytes panicked"
                    )));
                }
            };
            if t1.elapsed() > max_call {
                return Err(Verdict::Broken(format!(
                    "mutation {m_idx}: parse_mdat_entries_bytes took {:?} (> 2s)",
                    t1.elapsed()
                )));
            }
            if let Ok(entries) = entries_res {
                for (i, e) in entries.iter().enumerate() {
                    if let Err(msg) = check_measurement_invariants(i, &e.measurement) {
                        return Err(Verdict::Broken(format!("mutation {m_idx}: {msg}")));
                    }
                }
            }
        }
        Ok(())
    });
}

// ---------------------------------------------------------------- P5

#[test]
fn corpus_xoproj_readonly_invariants() {
    let Some(c) = corpus::sample("xoproj_invariants", Kind::DirsWithSuffix(".xoproj"), 4, 20)
    else {
        return;
    };
    c.run(|_, s| {
        let copy_root = fresh_tmp_dir("xoproj");
        let dst = copy_root.join(
            s.path
                .file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new("proj.xoproj")),
        );
        corpus::copy_tree_readonly_source(&s.path, &dst)
            .map_err(|e| Verdict::Broken(format!("copy_tree failed: {e}")))?;

        let result = check_xoproj_copy(&dst);
        let _ = fs::remove_dir_all(&copy_root);
        result
    });
}

fn check_xoproj_copy(dst: &Path) -> corpus::Outcome {
    // 1. Content addressing under raw/ (both real files and git-LFS pointers).
    let raw_dir = dst.join("raw");
    if raw_dir.is_dir() {
        for e in fs::read_dir(&raw_dir)
            .map_err(|e| Verdict::Broken(e.to_string()))?
            .flatten()
        {
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            let stem = p
                .file_stem()
                .and_then(|x| x.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let actual = if let Some(oid) = corpus::parse_lfs_pointer_sha256(&p) {
                oid
            } else {
                let bytes = fs::read(&p).map_err(|err| Verdict::Broken(err.to_string()))?;
                sha256_bytes(&bytes)
            };
            if actual != stem {
                return Err(Verdict::Broken(format!(
                    "raw/{} sha256 {actual} != stem {stem}",
                    e.file_name().to_string_lossy()
                )));
            }
        }
    }

    // 2. Open copied store.
    let store = XoProjectStore::open(dst).map_err(Verdict::Rejected)?;

    // 3. project.yaml round-trip & idempotency.
    let proj_yaml =
        fs::read_to_string(dst.join("project.yaml")).map_err(|e| Verdict::Broken(e.to_string()))?;
    let project = parse_project_yaml(&proj_yaml).map_err(Verdict::Rejected)?;
    let y1 = serde_yaml::to_string(&project).map_err(|e| Verdict::Broken(e.to_string()))?;
    let p1 = parse_project_yaml(&y1).map_err(Verdict::Broken)?;
    if p1 != project {
        return Err(Verdict::Broken(
            "project.yaml round-trip != original".into(),
        ));
    }
    let y2 = serde_yaml::to_string(&p1).map_err(|e| Verdict::Broken(e.to_string()))?;
    if y2 != y1 {
        return Err(Verdict::Broken(
            "project.yaml re-serialize not idempotent".into(),
        ));
    }

    // 4. measurements/*/meta.yaml & list_measurements parity & curves.csv / digest checks.
    let listed = list_measurements(&store).map_err(Verdict::Broken)?;
    let meas_dir = dst.join("measurements");
    let mut disk_m_count = 0usize;
    if meas_dir.is_dir() {
        for e in fs::read_dir(&meas_dir)
            .map_err(|e| Verdict::Broken(e.to_string()))?
            .flatten()
        {
            let mp = e.path();
            if mp.is_dir() && mp.join("meta.yaml").is_file() {
                disk_m_count += 1;
            }
        }
    }
    if listed.len() != disk_m_count {
        return Err(Verdict::Broken(format!(
            "list_measurements len {} != disk meta.yaml count {disk_m_count}",
            listed.len()
        )));
    }
    for m in &listed {
        let expected_prefix = format!("raw/{}.", m.source.sha256);
        if !m.source.file.starts_with(&expected_prefix) {
            return Err(Verdict::Broken(format!(
                "{}: source.file '{}' does not match '{expected_prefix}<ext>'",
                m.id, m.source.file
            )));
        }
        if !dst.join(&m.source.file).is_file() {
            return Err(Verdict::Broken(format!(
                "{}: missing referenced raw file '{}'",
                m.id, m.source.file
            )));
        }
        let m_dir = meas_dir.join(&m.id);
        let curves_path = m_dir.join("curves.csv");
        if curves_path.is_file() {
            let text =
                fs::read_to_string(&curves_path).map_err(|e| Verdict::Broken(e.to_string()))?;
            let t = CurvesTable::from_csv(&text).map_err(Verdict::Broken)?;
            let c1 = t.to_csv();
            let t2 = CurvesTable::from_csv(&c1).map_err(Verdict::Broken)?;
            if t2.to_csv() != c1 {
                return Err(Verdict::Broken(format!(
                    "{}: curves.csv not idempotent",
                    m.id
                )));
            }
            if t2.rows.len() != t.rows.len() {
                return Err(Verdict::Broken(format!(
                    "{}: curves.csv row count changed",
                    m.id
                )));
            }
            for (r_idx, (a, b)) in t.rows.iter().zip(t2.rows.iter()).enumerate() {
                if (a.freq_hz - b.freq_hz).abs() > 0.0051
                    || (a.spl_db - b.spl_db).abs() > 0.0051
                    || (a.spl_db_s6 - b.spl_db_s6).abs() > 0.0051
                    || (a.phase_deg - b.phase_deg).abs() > 0.051
                    || (a.minphase_deg - b.minphase_deg).abs() > 0.051
                    || (a.phase_unwrapped_deg - b.phase_unwrapped_deg).abs() > 0.051
                    || (a.excess_gd_ms - b.excess_gd_ms).abs() > 0.00051
                {
                    return Err(Verdict::Broken(format!(
                        "{}: curves.csv row {r_idx} drifted beyond rounding quantum",
                        m.id
                    )));
                }
            }
        }
        if m_dir.join("digest.yaml").is_file() {
            load_digest(&store, &m.id).map_err(Verdict::Broken)?;
        }
    }

    // 5. states/S*.yaml round-trip, idempotency, and validation.
    let states_dir = dst.join("states");
    if states_dir.is_dir() {
        for e in fs::read_dir(&states_dir)
            .map_err(|e| Verdict::Broken(e.to_string()))?
            .flatten()
        {
            let sp = e.path();
            if sp.extension().and_then(|x| x.to_str()) != Some("yaml") {
                continue;
            }
            let st_yaml =
                fs::read_to_string(&sp).map_err(|err| Verdict::Broken(err.to_string()))?;
            let state = parse_state_yaml(&st_yaml).map_err(Verdict::Rejected)?;
            let sy1 =
                serde_yaml::to_string(&state).map_err(|err| Verdict::Broken(err.to_string()))?;
            let s1 = parse_state_yaml(&sy1).map_err(Verdict::Broken)?;
            if s1 != state {
                return Err(Verdict::Broken(format!(
                    "{}: state YAML round-trip != original",
                    state.id
                )));
            }
            let sy2 = serde_yaml::to_string(&s1).map_err(|err| Verdict::Broken(err.to_string()))?;
            if sy2 != sy1 {
                return Err(Verdict::Broken(format!(
                    "{}: state YAML re-serialize not idempotent",
                    state.id
                )));
            }
            let vrep = validate_state(&state, Some(&project));
            if !vrep.errors.is_empty() {
                return Err(Verdict::Rejected(format!(
                    "{}: validate_state reported {} error(s): {}",
                    state.id,
                    vrep.errors.len(),
                    vrep.errors[0].message
                )));
            }
        }
    }

    // 6. Journal integrity: skipped_tail == 0 and non-decreasing timestamps.
    let (events, skipped_tail) = store.read_journal_tolerant().map_err(Verdict::Broken)?;
    if skipped_tail != 0 {
        return Err(Verdict::Broken(format!(
            "journal had {skipped_tail} torn tail entries"
        )));
    }
    for win in events.windows(2) {
        if win[1].timestamp < win[0].timestamp {
            return Err(Verdict::Broken(format!(
                "journal timestamps decreased: {} -> {}",
                win[0].timestamp, win[1].timestamp
            )));
        }
    }

    // 7. Problems ledger loads cleanly.
    load_problems_ledger(&store).map_err(Verdict::Broken)?;

    // 8. Simulate each side's active state and verify passive input-impedance invariants.
    for state_id in project.active_state.values().flatten() {
        let sim = simulate_state(&store, state_id, None).map_err(Verdict::Rejected)?;
        let z = &sim.input_impedance;
        if !z.z_min_ohm.is_finite() || z.z_min_ohm <= 0.0 {
            return Err(Verdict::Broken(format!(
                "{state_id}: z_min_ohm={} invalid",
                z.z_min_ohm
            )));
        }
        if z.worst_capacitive_phase_deg < -90.0 - 1e-6 || z.worst_inductive_phase_deg > 90.0 + 1e-6
        {
            return Err(Verdict::Broken(format!(
                "{state_id}: non-passive phase extremes ({}, {})",
                z.worst_capacitive_phase_deg, z.worst_inductive_phase_deg
            )));
        }
        for &[f, zm] in &z.z_mag_sample {
            if !f.is_finite() || !zm.is_finite() || zm <= 0.0 {
                return Err(Verdict::Broken(format!(
                    "{state_id}: invalid z_mag_sample [{f}, {zm}]"
                )));
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------- P7

#[test]
fn corpus_profile_dir_verify_and_hash_parity() {
    let Some(c) = corpus::sample("profile_dir", Kind::DirsContaining("profile.yaml"), 4, 20) else {
        return;
    };
    c.run(|_, s| {
        let manifest = load_room_profile_manifest(&s.path).map_err(Verdict::Rejected)?;
        let tmp = fresh_tmp_dir("profile_rew");

        for summary in [&manifest.filter_352800, &manifest.filter_384000] {
            let wav_path = s.path.join(&summary.file);
            let rep = verify_filter_wav(&wav_path).map_err(Verdict::Broken)?;
            if !rep.upols_impulse_ok {
                let _ = fs::remove_dir_all(&tmp);
                return Err(Verdict::Broken(format!(
                    "{}: upols_impulse_ok=false",
                    summary.file
                )));
            }
            if rep.profile_parity_ok != Some(true) {
                let _ = fs::remove_dir_all(&tmp);
                return Err(Verdict::Broken(format!(
                    "{}: profile_parity_ok={:?}",
                    summary.file, rep.profile_parity_ok
                )));
            }
            if rep.gc_parity_err_db >= 1e-9 {
                let _ = fs::remove_dir_all(&tmp);
                return Err(Verdict::Broken(format!(
                    "{}: gc_parity_err_db={}",
                    summary.file, rep.gc_parity_err_db
                )));
            }
            if !rep.rate_supported_8fs {
                let _ = fs::remove_dir_all(&tmp);
                return Err(Verdict::Broken(format!(
                    "{}: rate {} not 8fS",
                    summary.file, rep.sample_rate_hz
                )));
            }

            let loaded = load_stereo_wav(&wav_path).map_err(Verdict::Broken)?;
            if loaded.left.len() != summary.taps || loaded.right.len() != summary.taps {
                let _ = fs::remove_dir_all(&tmp);
                return Err(Verdict::Broken(format!(
                    "{}: taps {} != manifest {}",
                    summary.file,
                    loaded.left.len(),
                    summary.taps
                )));
            }
            let fp = stereo_ir_fingerprint(loaded.sample_rate_hz, &loaded.left, &loaded.right);
            if fp != summary.content_hash {
                let _ = fs::remove_dir_all(&tmp);
                return Err(Verdict::Broken(format!(
                    "{}: fingerprint {fp} != manifest {}",
                    summary.file, summary.content_hash
                )));
            }

            let fmt = if summary.file.contains(".f32.") {
                WavOutputFormat::Float32
            } else {
                WavOutputFormat::Float64
            };
            let re_path = tmp.join(&summary.file);
            write_stereo_wav(
                &re_path,
                loaded.sample_rate_hz,
                &loaded.left,
                &loaded.right,
                fmt,
            )
            .map_err(Verdict::Broken)?;
            let reloaded = load_stereo_wav(&re_path).map_err(Verdict::Broken)?;
            if loaded.left.len() != reloaded.left.len()
                || loaded
                    .left
                    .iter()
                    .zip(reloaded.left.iter())
                    .any(|(a, b)| a.to_bits() != b.to_bits())
                || loaded
                    .right
                    .iter()
                    .zip(reloaded.right.iter())
                    .any(|(a, b)| a.to_bits() != b.to_bits())
            {
                let _ = fs::remove_dir_all(&tmp);
                return Err(Verdict::Broken(format!(
                    "{}: WAV rewrite/reload not bit-exact",
                    summary.file
                )));
            }
        }

        let _ = fs::remove_dir_all(&tmp);
        Ok(())
    });
}

// ---------------------------------------------------------------- P8

fn verify_ir_ess_roundtrip(sr: u32, raw_ir: &[f64], seed: u64) -> Result<(), Verdict> {
    if !(8_000..=384_000).contains(&sr) || raw_ir.len() < 64 {
        return Err(Verdict::Rejected(format!(
            "unsupported IR sr={sr} len={}",
            raw_ir.len()
        )));
    }
    let peak_idx = argmax_abs(raw_ir).ok_or_else(|| Verdict::Rejected("empty IR".into()))?;
    let peak_val = raw_ir[peak_idx].abs();
    if !peak_val.is_finite() || peak_val < 1e-12 {
        return Err(Verdict::Rejected("silent/non-finite IR".into()));
    }

    let pre = ((0.010 * f64::from(sr)).round() as usize).min(peak_idx);
    let start = peak_idx - pre;
    let post = ((0.300 * f64::from(sr)).round() as usize).min(raw_ir.len() - peak_idx);
    let end = (peak_idx + post).min(raw_ir.len());
    let cropped: Vec<f64> = raw_ir[start..end].iter().map(|v| v / peak_val).collect();
    let crop_peak = argmax_abs(&cropped).unwrap_or(0);

    let end_hz = (0.45 * f64::from(sr)).min(20_000.0);
    if end_hz <= 60.0 {
        return Err(Verdict::Rejected("sample rate too low for ESS".into()));
    }
    let sweep = generate_exponential_sweep(SweepConfig {
        sample_rate_hz: sr,
        start_hz: 10.0,
        end_hz,
        duration_s: 3.0,
        level_dbfs: -12.0,
    })
    .map_err(Verdict::Broken)?;

    let mut st = seed;
    let lag = (splitmix(&mut st) % 2_000) as usize;
    let conv = fft_convolve_oneshot(&sweep.samples, &cropped);
    let mut rec = vec![0.0_f64; lag + conv.len() + 1_024];
    rec[lag..lag + conv.len()].copy_from_slice(&conv);

    let dec = deconvolve_sweep(&rec, &sweep, 0.35).map_err(Verdict::Broken)?;
    let expected_lag = (lag + crop_peak) as isize;
    if (dec.lag_samples - expected_lag).abs() > 1 {
        return Err(Verdict::Broken(format!(
            "ESS lag_samples={} vs expected {expected_lag} (lag={lag}, crop_peak={crop_peak})",
            dec.lag_samples
        )));
    }
    if dec.distortion.broadband_thd_percent >= 0.1 {
        return Err(Verdict::Broken(format!(
            "ESS linear loopback THD={:.4}% >= 0.1%",
            dec.distortion.broadband_thd_percent
        )));
    }

    let grid = LogFreqGrid::standard_audio();
    let true_db =
        realized_response_db_on_grid(&cropped, sr, &grid.freqs_hz).map_err(Verdict::Broken)?;
    let rec_db =
        realized_response_db_on_grid(&dec.ir, sr, &grid.freqs_hz).map_err(Verdict::Broken)?;
    let f_hi = (0.30 * f64::from(sr)).min(15_000.0);
    let max_db = grid
        .freqs_hz
        .iter()
        .zip(true_db.iter())
        .filter(|&(&f, _)| (60.0..=f_hi).contains(&f))
        .map(|(_, &d)| d)
        .fold(f64::NEG_INFINITY, f64::max);

    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        if (60.0..=f_hi).contains(&f) && true_db[i] > max_db - 40.0 {
            let err = (rec_db[i] - true_db[i]).abs();
            if err >= 0.1 {
                return Err(Verdict::Broken(format!(
                    "ESS mag error at {f:.1} Hz = {err:.4} dB (true={:.2}, rec={:.2})",
                    true_db[i], rec_db[i]
                )));
            }
        }
    }
    Ok(())
}

#[test]
fn corpus_real_ir_ess_roundtrip_recovers_ir() {
    let Some(c) = corpus::sample("real_ir_ess", Kind::Files(&["wav", "mdat"]), 8, 20) else {
        return;
    };
    c.run(|corpus, s| {
        let ext = s
            .path
            .extension()
            .and_then(|x| x.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let fseed = corpus.file_seed(s);
        if ext == "wav" {
            let m = load_ir_wav(&s.path, None, false).map_err(Verdict::Rejected)?;
            let sr = m
                .sample_rate_hz
                .ok_or_else(|| Verdict::Rejected("missing sample rate".into()))?;
            let ir =
                m.ir.as_ref()
                    .ok_or_else(|| Verdict::Rejected("missing IR".into()))?;
            return verify_ir_ess_roundtrip(sr, ir, fseed);
        }
        // .mdat: test first 2 IR-bearing measurements.
        let bytes = fs::read(&s.path).map_err(|e| Verdict::Rejected(e.to_string()))?;
        let entries = parse_mdat_entries_bytes(&bytes).map_err(Verdict::Rejected)?;
        let mut tested = 0usize;
        for (idx, e) in entries.iter().enumerate() {
            if let (Some(sr), Some(ir)) = (e.measurement.sample_rate_hz, e.measurement.ir.as_ref())
            {
                verify_ir_ess_roundtrip(sr, ir, fseed ^ (idx as u64))?;
                tested += 1;
                if tested >= 2 {
                    break;
                }
            }
        }
        if tested == 0 {
            return Err(Verdict::Rejected(
                "mdat contained no IR measurements".into(),
            ));
        }
        Ok(())
    });
}

// ---------------------------------------------------------------- P11

#[test]
fn corpus_wav_load_reencode_bit_exact() {
    let Some(c) = corpus::sample("wav_reencode", Kind::Files(&["wav"]), 16, 20) else {
        return;
    };
    c.run(|_, s| {
        let tmp = fresh_tmp_dir("wav_reenc");
        let (sr, left, right) = if let Ok(st) = load_stereo_wav(&s.path) {
            (st.sample_rate_hz, st.left, st.right)
        } else if let Ok(mo) = load_mono_wav(&s.path) {
            (mo.sample_rate_hz, mo.samples.clone(), mo.samples)
        } else {
            let _ = fs::remove_dir_all(&tmp);
            return Err(Verdict::Rejected(
                "neither mono nor stereo WAV loaded".into(),
            ));
        };

        if left.iter().any(|v| !v.is_finite()) || right.iter().any(|v| !v.is_finite()) {
            let _ = fs::remove_dir_all(&tmp);
            return Err(Verdict::Broken(
                "loaded WAV contains non-finite samples".into(),
            ));
        }

        // Float64 rewrite -> reload must be bit-exact (f64 represents PCM16/24/32 and f32 exactly).
        let p64 = tmp.join("re_f64.wav");
        write_stereo_wav(&p64, sr, &left, &right, WavOutputFormat::Float64)
            .map_err(Verdict::Broken)?;
        let b64 = load_stereo_wav(&p64).map_err(Verdict::Broken)?;
        if b64.sample_rate_hz != sr
            || b64.left.len() != left.len()
            || b64
                .left
                .iter()
                .zip(left.iter())
                .any(|(a, b)| a.to_bits() != b.to_bits())
            || b64
                .right
                .iter()
                .zip(right.iter())
                .any(|(a, b)| a.to_bits() != b.to_bits())
        {
            let _ = fs::remove_dir_all(&tmp);
            return Err(Verdict::Broken(
                "Float64 WAV re-encode not bit-exact".into(),
            ));
        }

        // Float32 rewrite: either succeeds with exact `x as f32 as f64`, or rejects out-of-range.
        let p32 = tmp.join("re_f32.wav");
        match write_stereo_wav(&p32, sr, &left, &right, WavOutputFormat::Float32) {
            Ok(()) => {
                let b32 = load_stereo_wav(&p32).map_err(Verdict::Broken)?;
                if b32
                    .left
                    .iter()
                    .zip(left.iter())
                    .any(|(&got, &orig)| got.to_bits() != ((orig as f32) as f64).to_bits())
                    || b32
                        .right
                        .iter()
                        .zip(right.iter())
                        .any(|(&got, &orig)| got.to_bits() != ((orig as f32) as f64).to_bits())
                {
                    let _ = fs::remove_dir_all(&tmp);
                    return Err(Verdict::Broken("Float32 WAV re-encode mismatch".into()));
                }
            }
            Err(_) => {
                let has_oor = left
                    .iter()
                    .chain(right.iter())
                    .any(|&v| !((v as f32).is_finite()));
                if !has_oor {
                    let _ = fs::remove_dir_all(&tmp);
                    return Err(Verdict::Broken(
                        "Float32 WAV write failed on in-range samples".into(),
                    ));
                }
            }
        }

        let _ = fs::remove_dir_all(&tmp);
        Ok(())
    });
}

// ---------------------------------------------------------------- P12

fn is_design_input_candidate(p: &Path) -> bool {
    let ext = p
        .extension()
        .and_then(|x| x.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "mdat" {
        return true;
    }
    if ext == "wav" {
        let name = p.file_name().and_then(|x| x.to_str()).unwrap_or("");
        if let Some(rest) = name.strip_prefix("L_").or_else(|| name.strip_prefix("l_")) {
            let parent = p.parent().unwrap_or_else(|| Path::new("."));
            return parent.join(format!("R_{rest}")).is_file()
                || parent.join(format!("r_{rest}")).is_file();
        }
    }
    false
}

#[test]
#[ignore = "expensive: full 8fS design per real file; run with --include-ignored and ROOMFIR_TEST_CORPUS"]
fn corpus_design_end_to_end_invariants() {
    let Some(c) = corpus::sample(
        "design_e2e",
        Kind::FilesMatching(is_design_input_candidate),
        2,
        300,
    ) else {
        return;
    };
    c.run(|_, s| {
        let paths: Vec<PathBuf> = if s
            .path
            .extension()
            .and_then(|x| x.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("mdat"))
        {
            vec![s.path.clone()]
        } else {
            let name = s
                .path
                .file_name()
                .and_then(|x| x.to_str())
                .unwrap_or("");
            let rest = name
                .strip_prefix("L_")
                .or_else(|| name.strip_prefix("l_"))
                .ok_or_else(|| Verdict::Rejected("not an L_ stereo pair".into()))?;
            let parent = s.path.parent().unwrap_or_else(|| Path::new("."));
            let right = if parent.join(format!("R_{rest}")).is_file() {
                parent.join(format!("R_{rest}"))
            } else {
                parent.join(format!("r_{rest}"))
            };
            vec![s.path.clone(), right]
        };

        let set = load_input_paths(&paths, None, false, false).map_err(Verdict::Rejected)?;
        let cfg = RoomfirConfig::default();
        let _insp = inspect_measurement_set(&set, &cfg).map_err(Verdict::Rejected)?;
        let design = design_stereo_filters(&set, &cfg).map_err(Verdict::Rejected)?;
        let criteria = evaluate_criteria(&design, &cfg).map_err(Verdict::Broken)?;

        for f in [&design.filter_352800, &design.filter_384000] {
            if f.left.iter().any(|v| !v.is_finite()) || f.right.iter().any(|v| !v.is_finite()) {
                return Err(Verdict::Broken(format!(
                    "{} Hz: non-finite FIR taps",
                    f.sample_rate_hz
                )));
            }
            if f.realized_gains.max_boost_db > cfg.design.max_boost_db + 0.05 {
                return Err(Verdict::Broken(format!(
                    "{} Hz: realized max_boost_db {:.3} > cap {:.3} + 0.05",
                    f.sample_rate_hz, f.realized_gains.max_boost_db, cfg.design.max_boost_db
                )));
            }
        }

        // Independent C1 recomputation on 384 kHz FIR outside criteria.rs:
        // 1/6-oct smoothed (measured_db + realized_db(fir)) vs target_db across unguarded bins.
        let freqs = &design.inspection.grid.freqs_hz;
        let real_l = realized_response_db_on_grid(
            &design.filter_384000.left,
            design.filter_384000.sample_rate_hz,
            freqs,
        )
        .map_err(Verdict::Broken)?;
        let real_r = realized_response_db_on_grid(
            &design.filter_384000.right,
            design.filter_384000.sample_rate_hz,
            freqs,
        )
        .map_err(Verdict::Broken)?;

        let check_ch = |ch: &str,
                        meas_db: &[f64],
                        real_db: &[f64],
                        target_db: &[f64],
                        corr_db: &[f64],
                        cap_db: &[f64]|
         -> Result<(), Verdict> {
            let sum: Vec<f64> = meas_db
                .iter()
                .zip(real_db.iter())
                .map(|(&m, &r)| m + r)
                .collect();
            let sm = smooth_fractional_octave(freqs, &sum, 1.0 / 6.0).map_err(Verdict::Broken)?;
            let mut max_lo = 0.0_f64;
            let mut max_hi = 0.0_f64;
            for (i, &f) in freqs.iter().enumerate() {
                // Skip bins where boost/cut caps or null guards intentionally limited correction.
                if (corr_db[i] - cap_db[i]).abs() < 0.05 || corr_db[i] <= -11.95 {
                    continue;
                }
                let err = (sm[i] - target_db[i]).abs();
                if (50.0..DEFAULT_SCHROEDER_HZ).contains(&f) && err > max_lo {
                    max_lo = err;
                } else if (DEFAULT_SCHROEDER_HZ..=10_000.0).contains(&f) && err > max_hi {
                    max_hi = err;
                }
            }
            // Note: criteria.rs already evaluates both channels & rates; our unguarded 384k check
            // must stay finite and bounded.
            if !max_lo.is_finite() || !max_hi.is_finite() {
                return Err(Verdict::Broken(format!("{ch}: non-finite independent C1 error")));
            }
            if max_hi > criteria.c1_above_schroeder_max_err_db + 0.25
                && criteria.c1_limited_or_guarded_bins == 0
            {
                return Err(Verdict::Broken(format!(
                    "{ch}: independent C1 above Schroeder {max_hi:.3} dB > criteria {:.3} dB + 0.25",
                    criteria.c1_above_schroeder_max_err_db
                )));
            }
            Ok(())
        };

        check_ch(
            "L",
            &design.inspection.left.spatial.power_avg_db,
            &real_l,
            &design.inspection.left_target.target_db,
            &design.left_correction.correction_db,
            &design.left_correction.effective_boost_cap_db,
        )?;
        check_ch(
            "R",
            &design.inspection.right.spatial.power_avg_db,
            &real_r,
            &design.inspection.right_target.target_db,
            &design.right_correction.correction_db,
            &design.right_correction.effective_boost_cap_db,
        )?;

        Ok(())
    });
}

// ---------------------------------------------------------------- P14

fn is_roomfir_toml(p: &Path) -> bool {
    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        let lo = n.to_ascii_lowercase();
        lo.starts_with("roomfir") && lo.ends_with(".toml")
    })
}

#[test]
fn corpus_roomfir_toml_load_save_load() {
    let Some(c) = corpus::sample("roomfir_toml", Kind::FilesMatching(is_roomfir_toml), 16, 20)
    else {
        return;
    };
    c.run(|_, s| {
        let cfg = RoomfirConfig::load(&s.path).map_err(Verdict::Rejected)?;
        cfg.validate().map_err(Verdict::Rejected)?;
        let saved = cfg.to_toml_string().map_err(Verdict::Broken)?;
        let back = RoomfirConfig::from_toml_str(&saved).map_err(Verdict::Broken)?;
        if back != cfg {
            return Err(Verdict::Broken(
                "roomfir.toml load->save->load != original".into(),
            ));
        }
        Ok(())
    });
}
