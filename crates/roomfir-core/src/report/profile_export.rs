// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Suite room-profile exporter (`ap.room_profile/1`: `profile.yaml`, `ir_352800.f64.wav`,
//! `ir_384000.f64.wav`, `curve.csv`, `peak_expansion.csv`, `report.md`) and REW-importable `.txt`
//! overlay exports.

use std::fmt::Write as _;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use audiophile_player_dsp::convolution::{
    WavOutputFormat, measure_stereo_ir_gains, write_stereo_wav,
};
use realfft::RealFftPlanner;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::analysis::resonance::{LfCornerSource, detect_room_resonances_with_geometry};
use crate::analysis::smoothing::smooth_fractional_octave;
use crate::analysis::{LogFreqGrid, mag_to_db};
use crate::config::RoomfirConfig;
use crate::design::DesignResult;
use crate::design::align::DelaySource;
use crate::design::synthesize::SynthesizedStereoFilter;
use crate::io::{Channel, MeasurementMeta};
use crate::report::advisor::{MoveBoundsConfig, RoomAdvice, build_room_advice};
use crate::report::criteria::{CriteriaReport, evaluate_criteria, realized_response_db_on_grid};
use crate::report::panel_experiment::PanelExperiment;
use crate::report::peak_expansion::{
    PeakExpansionTable, compute_peak_expansion, format_peak_expansion_csv,
};

static STAGING_NONCE: AtomicU64 = AtomicU64::new(0);

/// Legacy schema identifier still accepted on load for seamless `/1 -> /2` migration.
pub const ROOM_PROFILE_SCHEMA_V1: &str = "ap.room_profile/1";
/// Current suite room-profile manifest schema (`ap.room_profile/2`, Issue #8: adds measurement
/// coordinates, predicted position/treatment advice, and interactive panel experiment logs).
pub const ROOM_PROFILE_SCHEMA: &str = "ap.room_profile/2";

/// Per-rate filter metadata recorded inside `profile.yaml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileFilterSummary {
    pub file: String,
    pub sample_rate_hz: u32,
    pub taps: usize,
    pub max_boost_db: f64,
    pub l1_norm_db: f64,
    pub truncation_error_db: f64,
    pub ultrasonic_max_dev_db: f64,
    pub folded_delay_samples: [f64; 2],
    pub content_hash: String,
}

/// Per-channel diagnostic summary recorded inside `profile.yaml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileChannelSummary {
    pub primary_label: String,
    pub position_count: usize,
    pub lf_rolloff_hz: f64,
    #[serde(default)]
    pub lf_corner_source: LfCornerSource,
    pub primary_bass_resonance_hz: Option<f64>,
    pub primary_bass_prominence_db: Option<f64>,
    pub top_decay_peaks_hz: Vec<f64>,
    pub top_harmonic_peaks_hz: Vec<f64>,
    pub guarded_null_bins: usize,
}

/// Canonical path and SHA-256 content hash for a seed measurement file used to build a profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedFileProvenance {
    pub path: String,
    pub sha256: String,
}

/// Compute lowercase hex SHA-256 of an on-disk file (used for seed measurement provenance).
pub fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let mut f = fs::File::open(path)
        .map_err(|e| format!("failed to open '{}' for hashing: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("failed reading '{}' for hashing: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

/// Top-level `profile.yaml` manifest (`schema: ap.room_profile/1`, ULTIMATE §2 & §12.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomProfileManifest {
    pub schema: String,
    pub evidence_step: u8,
    pub input_source: String,
    /// Canonical paths + SHA-256 hashes of seed measurement files recorded at design/optimize time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seed_files: Vec<SeedFileProvenance>,
    pub parent_profile: Option<String>,
    pub config: RoomfirConfig,
    pub lr_level_mismatch_db: f64,
    pub headroom_shift_db: f64,
    pub left: ProfileChannelSummary,
    pub right: ProfileChannelSummary,
    pub filter_352800: ProfileFilterSummary,
    pub filter_384000: ProfileFilterSummary,
    pub peak_expansion_worst_db: f64,
    pub criteria: CriteriaReport,
    pub next_measurement_guidance: String,
    /// Per-measurement coordinates & metadata persisted in `ap.room_profile/2` (Issue #8 B1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub measurements: Vec<MeasurementMeta>,
    /// Optional physics-predicted movement & acoustic-treatment advice when geometry is provided (D4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice: Option<RoomAdvice>,
    /// Optional interactive panel placement experiments logged against this profile (Workstream E).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub panel_experiments: Vec<PanelExperiment>,
}

/// Paths of every file written by [`export_room_profile`].
#[derive(Debug, Clone)]
pub struct ExportedProfilePaths {
    pub dir: PathBuf,
    pub profile_yaml: PathBuf,
    pub wav_352800: PathBuf,
    pub wav_384000: PathBuf,
    pub curve_csv: PathBuf,
    pub peak_expansion_csv: PathBuf,
    pub report_md: PathBuf,
    pub overlay_dir: PathBuf,
    pub rew_dir: PathBuf,
}

/// Compute a deterministic 128-bit FNV-1a fingerprint matching `audiophile-player-dsp`'s canonical stereo IR hash.
pub fn stereo_ir_fingerprint(sample_rate_hz: u32, left: &[f64], right: &[f64]) -> String {
    const FNV_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const FNV_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut h = FNV_OFFSET;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u128::from(b);
            h = h.wrapping_mul(FNV_PRIME);
        }
    };
    feed(&sample_rate_hz.to_le_bytes());
    feed(&(left.len() as u64).to_le_bytes());
    for (&l, &r) in left.iter().zip(right.iter()) {
        let lb = if l == 0.0 {
            0.0_f64.to_bits()
        } else {
            l.to_bits()
        };
        let rb = if r == 0.0 {
            0.0_f64.to_bits()
        } else {
            r.to_bits()
        };
        feed(&lb.to_le_bytes());
        feed(&rb.to_le_bytes());
    }
    format!("fnv1a128:{h:032x}")
}

/// Load and parse an `ap.room_profile/1` or `ap.room_profile/2` manifest (`profile.yaml`) from `profile_dir`.
pub fn load_room_profile_manifest(profile_dir: &Path) -> Result<RoomProfileManifest, String> {
    let yaml_path = profile_dir.join("profile.yaml");
    let text = fs::read_to_string(&yaml_path)
        .map_err(|e| format!("failed to read '{}': {e}", yaml_path.display()))?;
    let manifest: RoomProfileManifest = serde_yaml::from_str(&text)
        .map_err(|e| format!("failed to parse '{}': {e}", yaml_path.display()))?;
    if manifest.schema != ROOM_PROFILE_SCHEMA && manifest.schema != ROOM_PROFILE_SCHEMA_V1 {
        return Err(format!(
            "unsupported profile schema '{}' in '{}' (expected '{}' or '{}')",
            manifest.schema,
            yaml_path.display(),
            ROOM_PROFILE_SCHEMA,
            ROOM_PROFILE_SCHEMA_V1
        ));
    }
    Ok(manifest)
}

/// Options controlling safe atomic profile publishing (RC1 / RC8 / RC9 / RC10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportOptions {
    /// When `false` (default), refuse to publish staged files over `out_dir` if `criteria.all_passed == false`.
    pub allow_fail: bool,
    /// When `true`, refuse to overwrite an existing `profile.yaml` or `report.md` that does not
    /// belong to a `roomfir` profile (`schema: ap.room_profile/1`) (RC10).
    pub guard_existing_dir: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            // RPT1: match doc contract — refuse to publish failing designs unless explicitly opted in.
            allow_fail: false,
            // RC10: protect unrelated directories from accidental profile.yaml / report.md clobbering by default.
            guard_existing_dir: true,
        }
    }
}

/// Export a complete versioned `ap.room_profile/1` directory atomically (stage -> verify -> atomic rename).
pub fn export_room_profile(
    out_dir: &Path,
    input_source: &str,
    design: &DesignResult,
    cfg: &RoomfirConfig,
    wav_format: WavOutputFormat,
) -> Result<
    (
        RoomProfileManifest,
        PeakExpansionTable,
        ExportedProfilePaths,
    ),
    String,
> {
    let (manifest, peak, paths, _published) = export_room_profile_with_options(
        out_dir,
        input_source,
        design,
        cfg,
        wav_format,
        ExportOptions::default(),
    )?;
    Ok((manifest, peak, paths))
}

/// Export a complete versioned `ap.room_profile/1` directory using atomic staging:
/// 1. Quantize taps first if `wav_format == Float32` so `content_hash`, `G_c`, criteria, and
///    `peak_expansion.csv` match the exact on-disk WAV bit-for-bit (RC7).
/// 2. Evaluate C1–C7 criteria BEFORE touching any live file in `out_dir` (RC1/RC8/RC9).
/// 3. Write all artifacts into a sibling staging dir, sync WAVs, and atomically rename into `out_dir`
///    ONLY when `criteria.all_passed || opts.allow_fail` (returns `published: bool`).
pub fn export_room_profile_with_options(
    out_dir: &Path,
    input_source: &str,
    design: &DesignResult,
    cfg: &RoomfirConfig,
    wav_format: WavOutputFormat,
    opts: ExportOptions,
) -> Result<
    (
        RoomProfileManifest,
        PeakExpansionTable,
        ExportedProfilePaths,
        bool,
    ),
    String,
> {
    export_room_profile_with_seeds(out_dir, input_source, &[], design, cfg, wav_format, opts)
}

/// Export a complete versioned `ap.room_profile/2` directory while persisting canonical seed file
/// paths and SHA-256 hashes in `profile.yaml` for verification provenance.
pub fn export_room_profile_with_seeds(
    out_dir: &Path,
    input_source: &str,
    seed_files: &[SeedFileProvenance],
    design: &DesignResult,
    cfg: &RoomfirConfig,
    wav_format: WavOutputFormat,
    opts: ExportOptions,
) -> Result<
    (
        RoomProfileManifest,
        PeakExpansionTable,
        ExportedProfilePaths,
        bool,
    ),
    String,
> {
    // RC10: optionally refuse to clobber a directory containing unrelated non-roomfir files.
    if opts.guard_existing_dir && out_dir.exists() {
        let existing_yaml = out_dir.join("profile.yaml");
        if existing_yaml.exists() {
            let content = fs::read_to_string(&existing_yaml).unwrap_or_default();
            if !content.contains(ROOM_PROFILE_SCHEMA) && !content.contains(ROOM_PROFILE_SCHEMA_V1) {
                return Err(format!(
                    "refusing to overwrite '{}' which is not an {} manifest",
                    existing_yaml.display(),
                    ROOM_PROFILE_SCHEMA
                ));
            }
        } else if out_dir.join("report.md").exists() {
            let content = fs::read_to_string(out_dir.join("report.md")).unwrap_or_default();
            if !content.contains("roomfir Room Profile Report") {
                return Err(format!(
                    "refusing to overwrite unrelated '{}' in '{}'",
                    out_dir.join("report.md").display(),
                    out_dir.display()
                ));
            }
        }
    }

    // RC7: quantize taps to exact on-disk precision before computing hash, G_c, criteria, and peak table.
    let mut effective_design = design.clone();
    if wav_format == WavOutputFormat::Float32 {
        quantize_filter_f32(&mut effective_design.filter_352800)?;
        quantize_filter_f32(&mut effective_design.filter_384000)?;
    }

    // 1. Evaluate C1-C7 on the exact taps that will hit disk, BEFORE touching live files (RC1/RC8/RC9).
    let criteria = evaluate_criteria(&effective_design, cfg)?;
    let peak_table = compute_peak_expansion(
        &effective_design.filter_384000.left,
        &effective_design.filter_384000.right,
        effective_design.filter_384000.sample_rate_hz,
    )?;

    let ext = match wav_format {
        WavOutputFormat::Float64 => "f64.wav",
        WavOutputFormat::Float32 => "f32.wav",
    };
    let name_352 = format!("ir_352800.{ext}");
    let name_384 = format!("ir_384000.{ext}");

    // RC17: derive evidence step accurately from actual positions, timing ref, and mic angles.
    let pos_count = effective_design
        .inspection
        .left
        .spatial
        .position_count
        .min(effective_design.inspection.right.spatial.position_count);
    let has_timing_ref =
        effective_design.inspection.alignment.delay_source == DelaySource::TimingReference;
    let has_dual_angle = effective_design.inspection.left.mic_angles_deg.len() >= 2
        && effective_design.inspection.right.mic_angles_deg.len() >= 2;
    let evidence_step: u8 = if pos_count >= 5 {
        3
    } else if pos_count >= 3 {
        2
    } else if has_timing_ref || has_dual_angle {
        1
    } else {
        0
    };
    let next_measurement_guidance = match evidence_step {
        0 => "Step 1: measure L and R at the main seat with the mic pointed vertically (90 deg cal) plus an L+R sum sweep, with REW acoustic timing reference enabled, to unlock top-octave trust and L/R delay alignment.".to_string(),
        1 => "Step 2: add left/right offset seats (+/-30 cm around the main seat, >= 3 positions total) with the same timing reference to separate speaker response from room nulls.".to_string(),
        2 => "Step 3: add front/back and +/-15 cm height positions (>= 5 positions total) to sharpen spatial variance trust and modal null guards.".to_string(),
        _ => "Run closed-loop acoustic verification (REW file-playback sweep through audiophile_player) to confirm C8.".to_string(),
    };

    let mut measurements: Vec<MeasurementMeta> =
        effective_design.inspection.left.measurement_metas.clone();
    measurements.extend(effective_design.inspection.right.measurement_metas.clone());

    let advice = cfg.geometry.as_ref().and_then(|geom| {
        let freqs = &effective_design.inspection.grid.freqs_hz;
        let left_res = detect_room_resonances_with_geometry(
            freqs,
            &effective_design.inspection.left.bass,
            effective_design.inspection.left.decay.as_ref(),
            effective_design.inspection.left.phase.as_ref(),
            effective_design.inspection.left.harmonics.as_ref(),
            Some(&effective_design.left_correction.correction_db),
            None,
            Some(geom),
            Some(Channel::Left),
            Some(&effective_design.inspection.left.geometry_reflection_matches),
        );
        let right_res = detect_room_resonances_with_geometry(
            freqs,
            &effective_design.inspection.right.bass,
            effective_design.inspection.right.decay.as_ref(),
            effective_design.inspection.right.phase.as_ref(),
            effective_design.inspection.right.harmonics.as_ref(),
            Some(&effective_design.right_correction.correction_db),
            None,
            Some(geom),
            Some(Channel::Right),
            Some(
                &effective_design
                    .inspection
                    .right
                    .geometry_reflection_matches,
            ),
        );
        let pos_labels: Vec<String> = measurements
            .iter()
            .filter_map(|m| m.position_label.clone())
            .collect();
        build_room_advice(
            geom,
            &left_res,
            &right_res,
            &effective_design.inspection.left.geometry_reflection_matches,
            &effective_design
                .inspection
                .right
                .geometry_reflection_matches,
            &pos_labels,
            &MoveBoundsConfig::default(),
        )
        .ok()
    });

    let manifest = RoomProfileManifest {
        schema: ROOM_PROFILE_SCHEMA.to_string(),
        evidence_step,
        input_source: input_source.to_string(),
        seed_files: seed_files.to_vec(),
        parent_profile: None,
        config: cfg.clone(),
        lr_level_mismatch_db: effective_design.inspection.alignment.lr_level_mismatch_db,
        headroom_shift_db: effective_design.inspection.alignment.headroom_shift_db,
        left: summarize_channel(&effective_design.inspection.left),
        right: summarize_channel(&effective_design.inspection.right),
        filter_352800: summarize_filter(&name_352, &effective_design.filter_352800),
        filter_384000: summarize_filter(&name_384, &effective_design.filter_384000),
        peak_expansion_worst_db: peak_table.overall_worst_db,
        criteria,
        next_measurement_guidance,
        measurements,
        advice,
        panel_experiments: Vec::new(),
    };

    let paths = ExportedProfilePaths {
        dir: out_dir.to_path_buf(),
        profile_yaml: out_dir.join("profile.yaml"),
        wav_352800: out_dir.join(&name_352),
        wav_384000: out_dir.join(&name_384),
        curve_csv: out_dir.join("curve.csv"),
        peak_expansion_csv: out_dir.join("peak_expansion.csv"),
        report_md: out_dir.join("report.md"),
        overlay_dir: out_dir.join("overlays"),
        rew_dir: out_dir.join("overlays"),
    };

    // RC9: refuse to publish failing design over live files unless allow_fail is set.
    if !manifest.criteria.all_passed && !opts.allow_fail {
        return Ok((manifest, peak_table, paths, false));
    }

    // 2. Stage entire bundle into a sibling temporary directory inside out_dir, then atomically rename (RC1/RC8).
    fs::create_dir_all(out_dir)
        .map_err(|e| format!("failed to create profile dir '{}': {e}", out_dir.display()))?;
    fs::create_dir_all(&paths.overlay_dir).map_err(|e| {
        format!(
            "failed to create overlay export dir '{}': {e}",
            paths.overlay_dir.display()
        )
    })?;

    let nonce = STAGING_NONCE.fetch_add(1, Ordering::Relaxed);
    let stage_dir = out_dir.join(format!(".roomfir_staging_{}_{}", std::process::id(), nonce));
    let stage_rew = stage_dir.join("overlays");
    fs::create_dir_all(&stage_rew).map_err(|e| {
        format!(
            "failed to create staging dir '{}': {e}",
            stage_dir.display()
        )
    })?;

    let stage_result: Result<(), String> = (|| {
        // Write WAVs into staging dir and fsync before publish.
        let st_352 = stage_dir.join(&name_352);
        let st_384 = stage_dir.join(&name_384);
        write_stereo_wav(
            &st_352,
            effective_design.filter_352800.sample_rate_hz,
            &effective_design.filter_352800.left,
            &effective_design.filter_352800.right,
            wav_format,
        )?;
        sync_file_path(&st_352)?;
        write_stereo_wav(
            &st_384,
            effective_design.filter_384000.sample_rate_hz,
            &effective_design.filter_384000.left,
            &effective_design.filter_384000.right,
            wav_format,
        )?;
        sync_file_path(&st_384)?;

        // Write curve.csv and peak_expansion.csv.
        let curve_csv_str = build_curve_csv(&effective_design.filter_384000)?;
        fs::write(stage_dir.join("curve.csv"), curve_csv_str)
            .map_err(|e| format!("failed to stage curve.csv: {e}"))?;
        fs::write(
            stage_dir.join("peak_expansion.csv"),
            format_peak_expansion_csv(&peak_table),
        )
        .map_err(|e| format!("failed to stage peak_expansion.csv: {e}"))?;

        // RC18: Export realized FIR ⊛ measurement predictions (matching report.md/C1) to REW .txt overlays.
        let freqs = &effective_design.inspection.grid.freqs_hz;
        let real_l = realized_response_db_on_grid(
            &effective_design.filter_384000.left,
            effective_design.filter_384000.sample_rate_hz,
            freqs,
        )?;
        let real_r = realized_response_db_on_grid(
            &effective_design.filter_384000.right,
            effective_design.filter_384000.sample_rate_hz,
            freqs,
        )?;
        let raw_pred_l: Vec<f64> = effective_design
            .inspection
            .left
            .spatial
            .power_avg_db
            .iter()
            .zip(real_l.iter())
            .map(|(&m, &c)| m + c)
            .collect();
        let raw_pred_r: Vec<f64> = effective_design
            .inspection
            .right
            .spatial
            .power_avg_db
            .iter()
            .zip(real_r.iter())
            .map(|(&m, &c)| m + c)
            .collect();
        let pred_l_oct6 = smooth_fractional_octave(freqs, &raw_pred_l, 1.0 / 6.0)?;
        let pred_r_oct6 = smooth_fractional_octave(freqs, &raw_pred_r, 1.0 / 6.0)?;

        write_rew_fr_txt(
            &stage_rew.join("L_target.txt"),
            "Left adaptive target",
            freqs,
            &effective_design.inspection.left_target.target_db,
        )?;
        write_rew_fr_txt(
            &stage_rew.join("R_target.txt"),
            "Right adaptive target",
            freqs,
            &effective_design.inspection.right_target.target_db,
        )?;
        write_rew_fr_txt(
            &stage_rew.join("L_predicted.txt"),
            "Left realized predicted response (1/6-oct)",
            freqs,
            &pred_l_oct6,
        )?;
        write_rew_fr_txt(
            &stage_rew.join("R_predicted.txt"),
            "Right realized predicted response (1/6-oct)",
            freqs,
            &pred_r_oct6,
        )?;
        write_rew_fr_txt(
            &stage_rew.join("L_correction.txt"),
            "Left realized correction curve",
            freqs,
            &real_l,
        )?;
        write_rew_fr_txt(
            &stage_rew.join("R_correction.txt"),
            "Right realized correction curve",
            freqs,
            &real_r,
        )?;

        let yaml_str = serde_yaml::to_string(&manifest)
            .map_err(|e| format!("failed to serialize profile.yaml: {e}"))?;
        fs::write(stage_dir.join("profile.yaml"), yaml_str)
            .map_err(|e| format!("failed to stage profile.yaml: {e}"))?;
        fs::write(
            stage_dir.join("report.md"),
            render_report_markdown(&manifest, &peak_table),
        )
        .map_err(|e| format!("failed to stage report.md: {e}"))?;

        // Atomically replace live files on the same filesystem (RC1/RC8).
        // Publish data artifacts first, then rename `profile.yaml` LAST so it acts as the atomic
        // bundle-completion commit marker (Export F3).
        for rname in [
            "L_target.txt",
            "R_target.txt",
            "L_predicted.txt",
            "R_predicted.txt",
            "L_correction.txt",
            "R_correction.txt",
        ] {
            fs::rename(stage_rew.join(rname), paths.rew_dir.join(rname)).map_err(|e| {
                format!(
                    "atomic publish rename failed for '{}': {e}",
                    paths.rew_dir.join(rname).display()
                )
            })?;
        }
        for fname in [
            name_352.as_str(),
            name_384.as_str(),
            "curve.csv",
            "peak_expansion.csv",
            "report.md",
            "profile.yaml",
        ] {
            fs::rename(stage_dir.join(fname), out_dir.join(fname)).map_err(|e| {
                format!(
                    "atomic publish rename failed for '{}': {e}",
                    out_dir.join(fname).display()
                )
            })?;
        }
        Ok(())
    })();

    let _ = fs::remove_dir_all(&stage_dir);
    stage_result?;

    Ok((manifest, peak_table, paths, true))
}

fn quantize_filter_f32(f: &mut SynthesizedStereoFilter) -> Result<(), String> {
    for v in &mut f.left {
        *v = f64::from(*v as f32);
    }
    for v in &mut f.right {
        *v = f64::from(*v as f32);
    }
    f.realized_gains = measure_stereo_ir_gains(&f.left, &f.right)?;
    Ok(())
}

fn sync_file_path(path: &Path) -> Result<(), String> {
    // On Windows, FlushFileBuffers (sync_all) requires GENERIC_WRITE access.
    let f = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| format!("failed to open '{}' for sync: {e}", path.display()))?;
    f.sync_all()
        .map_err(|e| format!("failed to sync '{}': {e}", path.display()))
}

/// Sanitize externally-sourced strings (paths, device/label names) before Markdown interpolation (RPT2).
pub(crate) fn sanitize_markdown_inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '`' => out.push('\''),
            '|' => out.push_str("\\|"),
            '\r' | '\n' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Render a human-readable Markdown design report (`report.md`, ULTIMATE §9).
pub fn render_report_markdown(m: &RoomProfileManifest, peak_table: &PeakExpansionTable) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "# roomfir Room Profile Report (`{}`)",
        sanitize_markdown_inline(&m.schema)
    );
    let _ = writeln!(s);
    let _ = writeln!(
        s,
        "- **Input:** `{}`",
        sanitize_markdown_inline(&m.input_source)
    );
    let _ = writeln!(s, "- **Evidence step:** Step {}", m.evidence_step);
    let _ = writeln!(
        s,
        "- **L/R level mismatch:** `{:+.2} dB` | **Headroom shift:** `{:+.2} dB`",
        m.lr_level_mismatch_db, m.headroom_shift_db
    );
    if m.config.target.asymmetric_sub100_target {
        let _ = writeln!(
            s,
            "- **Sub-{:.0} Hz omnidirectional bass targets:** independent per-channel capability targets (power-sum compensation `<= +{:.1} dB`, stereo targets matched `>= {:.0} Hz`)",
            m.config.target.omni_bass_max_hz,
            m.config.target.omni_bass_compensation_max_db,
            m.config.target.omni_bass_max_hz
        );
    }
    let _ = writeln!(
        s,
        "- **Overall criteria pass:** {}",
        if m.criteria.all_passed {
            "PASS"
        } else {
            "REVIEW NEEDED"
        }
    );
    let _ = writeln!(s);

    let _ = writeln!(s, "## Synthesized 8fS Filters");
    let _ = writeln!(
        s,
        "| Rate | File | Taps | Realized `G_c` | `L1` | Ultrasonic Dev (C7) | Truncation |"
    );
    let _ = writeln!(s, "|---:|---|---:|---:|---:|---:|---:|");
    for f in [&m.filter_352800, &m.filter_384000] {
        let _ = writeln!(
            s,
            "| {} Hz | `{}` | {} | {:.2} dB | {:.2} dB | {:.4} dB | {:.1} dB |",
            f.sample_rate_hz,
            sanitize_markdown_inline(&f.file),
            f.taps,
            f.max_boost_db,
            f.l1_norm_db,
            f.ultrasonic_max_dev_db,
            f.truncation_error_db
        );
    }
    let _ = writeln!(s);

    let _ = writeln!(s, "## Acceptance Criteria (C1–C7)");
    let _ = writeln!(s, "| Criterion | Status | Detail |");
    let _ = writeln!(s, "|---|---|---|");
    for c in &m.criteria.checks {
        let _ = writeln!(
            s,
            "| **{}** | {} | {} |",
            sanitize_markdown_inline(&c.id),
            if c.passed { "PASS" } else { "FAIL" },
            sanitize_markdown_inline(&c.summary)
        );
    }
    let _ = writeln!(s);

    if let Some(ref hr) = m.criteria.headroom {
        let _ = writeln!(s, "## Headroom & Distortion Budget (FIR-8)");
        let _ = writeln!(s, "| Metric | Value |");
        let _ = writeln!(s, "|---|---|");
        let _ = writeln!(
            s,
            "| Dynamic-range cost `max(G_c, 0)` (L / R / realized) | {:.2} dB / {:.2} dB / {:.2} dB |",
            hr.left_cost_db, hr.right_cost_db, hr.realized_cost_db
        );
        let lvl = hr
            .listening_level_db_spl
            .map_or_else(|| "sweep level".to_string(), |v| format!("{v:.1} dB SPL"));
        let ref_l = hr
            .left_sweep_ref_spl_db
            .map_or_else(|| "n/a".to_string(), |v| format!("{v:.1} dB SPL"));
        let ref_r = hr
            .right_sweep_ref_spl_db
            .map_or_else(|| "n/a".to_string(), |v| format!("{v:.1} dB SPL"));
        let _ = writeln!(
            s,
            "| Listening level / sweep ref (L / R) / scaling | {} / {} / {} / {} |",
            sanitize_markdown_inline(&lvl),
            sanitize_markdown_inline(&ref_l),
            sanitize_markdown_inline(&ref_r),
            if hr.level_scaling_applied {
                "on"
            } else {
                "off"
            }
        );
        let margin = hr
            .worst_predicted_margin_db
            .map_or_else(|| "n/a".to_string(), |v| format!("{v:+.1} dB"));
        let _ = writeln!(
            s,
            "| Distortion seats (L / R) / capped bins / excursion bins | {} / {} / {} / {} |",
            hr.distortion_seats_left,
            hr.distortion_seats_right,
            hr.distortion_capped_bins,
            hr.excursion_capped_bins
        );
        let _ = writeln!(
            s,
            "| Worst predicted `Hn_dBc' - L_n` margin | {} |",
            sanitize_markdown_inline(&margin)
        );
        let _ = writeln!(s);
    }

    if let Some(ref loo) = m.criteria.loo {
        let _ = writeln!(s, "## Held-Out Seat Generalization (LOO, FIR-13)");
        let _ = writeln!(
            s,
            "| Channel | Seats | In-sample 20–250 p95 | LOO 20–250 p95 | Gap | LOO 250–2k p95 | LOO 2–20k mean |"
        );
        let _ = writeln!(s, "|---|---:|---:|---:|---:|---:|---:|");
        for (side, ch_opt) in [("Left", &loo.left), ("Right", &loo.right)] {
            if let Some(ch) = ch_opt {
                let _ = writeln!(
                    s,
                    "| {side} | {} | {:.2} dB | {:.2} dB | {:+.2} dB | {:.2} dB | {:.2} dB |",
                    ch.seats,
                    ch.in_sample_p95_20_250_db,
                    ch.loo_p95_20_250_db,
                    ch.generalization_gap_20_250_db,
                    ch.loo_p95_250_2k_db,
                    ch.loo_mean_2k_20k_db
                );
            }
        }
        let _ = writeln!(s);
    }

    let _ = writeln!(s, "## Channel Diagnostics");
    for (side, ch) in [("Left", &m.left), ("Right", &m.right)] {
        let _ = writeln!(
            s,
            "- **{side} (`{}`):** {} pos, LF corner `{:.1} Hz` (`{}`), primary bass resonance `{:?} Hz` ({:?} dB), guarded null bins `{}`, top decay ridges `{:?}`, top harmonic peaks `{:?}`",
            sanitize_markdown_inline(&ch.primary_label),
            ch.position_count,
            ch.lf_rolloff_hz,
            ch.lf_corner_source.label(),
            ch.primary_bass_resonance_hz
                .map(|f| (f * 10.0).round() / 10.0),
            ch.primary_bass_prominence_db
                .map(|d| (d * 10.0).round() / 10.0),
            ch.guarded_null_bins,
            ch.top_decay_peaks_hz,
            ch.top_harmonic_peaks_hz
        );
    }
    let _ = writeln!(s);

    let _ = writeln!(
        s,
        "## Empirical Peak Expansion & Strict `L1` Bound (`peak_expansion.csv`)\n- Empirical worst 1/3-octave burst peak expansion: **`{:+.2} dB`** (`{:.3}x`) across {} bands.\n- Strict mathematical `L1` (`||h||_1`) absolute worst-case upper bound: **`{:+.2} dB`** (`{:.3}x`).",
        peak_table.overall_worst_db,
        peak_table.overall_worst_ratio,
        peak_table.rows.len(),
        peak_table.l1_upper_bound_db,
        peak_table.l1_upper_bound_ratio
    );
    let _ = writeln!(s);
    if let Some(ref adv) = m.advice {
        let _ = writeln!(s, "{}", format_advice_markdown(adv));
    }
    let _ = writeln!(
        s,
        "## Next Measurement Guidance\n{}",
        m.next_measurement_guidance
    );
    s
}

/// Format Outcome-B predicted position-change and acoustic-treatment tables (Workstream D4)
/// shared between `report.md` and `speakers_room_report.md`.
pub fn format_advice_markdown(adv: &RoomAdvice) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "## Suggested Position Changes (Predicted — Unverified)\n"
    );
    let _ = writeln!(
        s,
        "> _Note:_ {}\n",
        sanitize_markdown_inline(&adv.disclaimer)
    );
    if adv.move_suggestions.is_empty() {
        let _ = writeln!(
            s,
            "_No slight move within the configured bounds produced a meaningful predicted improvement._\n"
        );
    } else {
        let _ = writeln!(
            s,
            "| Target | Current `[x,y,z]` (m) | Suggested `[x,y,z]` (m) | Delta (cm) | Predicted Effect | Status |"
        );
        let _ = writeln!(s, "|---|---|---|---:|---|:---:|");
        for mv in &adv.move_suggestions {
            let eff = if mv.predicted_effect.is_empty() {
                "smoother LF coupling".to_string()
            } else {
                mv.predicted_effect
                    .iter()
                    .take(2)
                    .map(|e| {
                        format!(
                            "{} @{:.0}Hz ({:+.1} dB)",
                            e.problem_label, e.freq_hz, e.predicted_delta_db
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            let _ = writeln!(
                s,
                "| **{}** | `[{:.2}, {:.2}, {:.2}]` | `[{:.2}, {:.2}, {:.2}]` | `{:+.0}, {:+.0}, {:+.0}` ({:.0} cm) | {} | {} |",
                mv.which.label(),
                mv.current_m[0],
                mv.current_m[1],
                mv.current_m[2],
                mv.suggested_m[0],
                mv.suggested_m[1],
                mv.suggested_m[2],
                mv.delta_m[0] * 100.0,
                mv.delta_m[1] * 100.0,
                mv.delta_m[2] * 100.0,
                mv.displacement_m * 100.0,
                sanitize_markdown_inline(&eff),
                if mv.verified {
                    "Verified"
                } else {
                    "Predicted (unverified)"
                }
            );
        }
        let _ = writeln!(s);
    }

    let _ = writeln!(
        s,
        "## Suggested Acoustic Treatment (Predicted — Unverified)\n"
    );
    if adv.treatment_suggestions.is_empty() {
        let _ = writeln!(
            s,
            "_No high-confidence passive treatment recommendations triggered._\n"
        );
    } else {
        let _ = writeln!(
            s,
            "| Problem | Treatment | Placement Location | Predicted Δ (dB) | Status |"
        );
        let _ = writeln!(s, "|---|---|---|---:|:---:|");
        for tr in &adv.treatment_suggestions {
            let _ = writeln!(
                s,
                "| {} | **{}** | {} (`[{:.2}, {:.2}, {:.2}] m`) | `+{:.1}` | {} |",
                sanitize_markdown_inline(&tr.problem),
                tr.kind.label(),
                sanitize_markdown_inline(&tr.location_description),
                tr.location_m[0],
                tr.location_m[1],
                tr.location_m[2],
                tr.expected_improvement_db,
                if tr.verified {
                    "Verified"
                } else {
                    "Predicted (unverified)"
                }
            );
        }
        let _ = writeln!(s);
    }
    s
}

fn summarize_channel(ch: &crate::design::ChannelAnalysis) -> ProfileChannelSummary {
    let top_decay_peaks_hz = ch
        .decay
        .as_ref()
        .map(|d| {
            d.peaks
                .iter()
                .take(5)
                .map(|p| (p.freq_hz * 10.0).round() / 10.0)
                .collect()
        })
        .unwrap_or_default();
    let top_harmonic_peaks_hz = ch
        .harmonics
        .as_ref()
        .map(|h| {
            h.peaks
                .iter()
                .take(5)
                .map(|p| (p.freq_hz * 10.0).round() / 10.0)
                .collect()
        })
        .unwrap_or_default();
    let guarded_null_bins = ch
        .null_guard
        .is_non_min_phase_null
        .iter()
        .zip(ch.null_guard.is_position_null.iter())
        .filter(|(a, b)| **a || **b)
        .count();

    ProfileChannelSummary {
        primary_label: ch.primary_label.clone(),
        position_count: ch.spatial.position_count,
        lf_rolloff_hz: ch.bass.lf_rolloff_hz,
        lf_corner_source: ch.bass.lf_corner_source,
        primary_bass_resonance_hz: ch.bass.primary_resonance.map(|r| r.freq_hz),
        primary_bass_prominence_db: ch.bass.primary_resonance.map(|r| r.prominence_db),
        top_decay_peaks_hz,
        top_harmonic_peaks_hz,
        guarded_null_bins,
    }
}

fn summarize_filter(file: &str, f: &SynthesizedStereoFilter) -> ProfileFilterSummary {
    ProfileFilterSummary {
        file: file.to_string(),
        sample_rate_hz: f.sample_rate_hz,
        taps: f.taps,
        max_boost_db: f.realized_gains.max_boost_db,
        l1_norm_db: f.realized_gains.l1_norm_db,
        truncation_error_db: f.truncation_error_db,
        ultrasonic_max_dev_db: f.ultrasonic_max_dev_db,
        folded_delay_samples: [f.folded_delay_samples.0, f.folded_delay_samples.1],
        content_hash: stereo_ir_fingerprint(f.sample_rate_hz, &f.left, &f.right),
    }
}

fn write_rew_fr_txt(path: &Path, title: &str, freqs: &[f64], db: &[f64]) -> Result<(), String> {
    let mut s = format!("* roomfir export: {title}\n* Freq(Hz) SPL(dB)\n");
    for (&f, &v) in freqs.iter().zip(db.iter()) {
        let _ = writeln!(s, "{f:.4}\t{v:.4}");
    }
    fs::write(path, s).map_err(|e| format!("failed to write REW export '{}': {e}", path.display()))
}

/// Build `curve.csv` (`freq_hz,left_mag_db,right_mag_db,left_gd_ms,right_gd_ms`) from `0 Hz` up to
/// Nyquist using wrap-free group delay `tau(w) = Re(FFT(n * h[n]) / FFT(h[n])) / fs` (RC19).
fn build_curve_csv(filter: &SynthesizedStereoFilter) -> Result<String, String> {
    let fft_len = filter.left.len().next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let mut scratch = r2c.make_scratch_vec();
    let mut buf = vec![0.0_f64; fft_len];

    buf[..filter.left.len()].copy_from_slice(&filter.left);
    let mut spec_l = r2c.make_output_vec();
    r2c.process_with_scratch(&mut buf, &mut spec_l, &mut scratch)
        .map_err(|e| format!("curve.csv L FFT failed: {e}"))?;

    buf.fill(0.0);
    for (n, &h) in filter.left.iter().enumerate() {
        buf[n] = (n as f64) * h;
    }
    let mut nspec_l = r2c.make_output_vec();
    r2c.process_with_scratch(&mut buf, &mut nspec_l, &mut scratch)
        .map_err(|e| format!("curve.csv n*L FFT failed: {e}"))?;

    buf.fill(0.0);
    buf[..filter.right.len()].copy_from_slice(&filter.right);
    let mut spec_r = r2c.make_output_vec();
    r2c.process_with_scratch(&mut buf, &mut spec_r, &mut scratch)
        .map_err(|e| format!("curve.csv R FFT failed: {e}"))?;

    buf.fill(0.0);
    for (n, &h) in filter.right.iter().enumerate() {
        buf[n] = (n as f64) * h;
    }
    let mut nspec_r = r2c.make_output_vec();
    r2c.process_with_scratch(&mut buf, &mut nspec_r, &mut scratch)
        .map_err(|e| format!("curve.csv n*R FFT failed: {e}"))?;

    let fs = f64::from(filter.sample_rate_hz);
    let bin_hz = fs / (fft_len as f64);
    let max_bin = fft_len / 2;
    let nyq = fs * 0.5;
    let grid = LogFreqGrid::new(10.0, nyq, 24.0)?;

    let gd_ms =
        |h: realfft::num_complex::Complex<f64>, nh: realfft::num_complex::Complex<f64>| -> f64 {
            let denom = h.norm_sqr();
            if denom > 1e-30 {
                ((nh.re * h.re + nh.im * h.im) / denom) / fs * 1_000.0
            } else {
                0.0
            }
        };

    let mut out = String::from("freq_hz,left_mag_db,right_mag_db,left_gd_ms,right_gd_ms\n");
    let _ = writeln!(
        out,
        "0.0,{:.4},{:.4},{:.4},{:.4}",
        mag_to_db(spec_l[0].norm()),
        mag_to_db(spec_r[0].norm()),
        gd_ms(spec_l[0], nspec_l[0]),
        gd_ms(spec_r[0], nspec_r[0])
    );

    for &f in &grid.freqs_hz {
        let k = ((f / bin_hz).round() as usize).clamp(1, max_bin);
        let ml = mag_to_db(spec_l[k].norm());
        let mr = mag_to_db(spec_r[k].norm());
        let gdl = gd_ms(spec_l[k], nspec_l[k]);
        let gdr = gd_ms(spec_r[k], nspec_r[k]);
        let _ = writeln!(out, "{f:.2},{ml:.4},{mr:.4},{gdl:.4},{gdr:.4}");
    }
    Ok(out)
}

#[cfg(test)]
mod review_tests {
    use super::write_rew_fr_txt;
    use crate::io::fallback::parse_fr_txt;
    use crate::target::curves::parse_fr_target_txt;

    /// Review stage 3: the private REW `.txt` overlay writer must roundtrip through both
    /// readers roomfir ships (`parse_fr_txt` for measurements, `parse_fr_target_txt` for
    /// house curves), at the writer's 4-decimal precision, and decode->encode byte-equal.
    #[test]
    fn review_write_rew_fr_txt_roundtrip_through_both_parsers() {
        let dir =
            std::env::temp_dir().join(format!("roomfir_review_rewtxt_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut seed = 0x1234_5678_9abc_def1u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        for case in 0..40 {
            let n = 2 + (next() * 900.0) as usize;
            let f0 = 2.0 + next() * 18.0;
            let step = 2f64.powf(1.0 / 96.0);
            let freqs: Vec<f64> = (0..n).map(|i| f0 * step.powi(i as i32)).collect();
            let mut db: Vec<f64> = (0..n).map(|_| next() * 80.0 - 60.0).collect();
            db[0] = -0.0;
            db[n - 1] = 0.000_04; // rounds to -0.0000/0.0000 edge
            let p = dir.join(format!("c{case}.txt"));
            write_rew_fr_txt(&p, "Left \u{fc} target", &freqs, &db).unwrap();
            let text = std::fs::read_to_string(&p).unwrap();
            let q = |v: f64| format!("{v:.4}").parse::<f64>().unwrap();
            let fr = parse_fr_txt(&text, "review").unwrap_or_else(|e| panic!("case {case}: {e}"));
            let (tf, td) = parse_fr_target_txt(&text).unwrap();
            assert_eq!(fr.freqs_hz.len(), n, "case {case}");
            assert_eq!(tf.len(), n, "case {case}");
            for i in 0..n {
                assert_eq!(fr.freqs_hz[i], q(freqs[i]), "case {case} f[{i}]");
                assert_eq!(fr.spl_db[i], q(db[i]), "case {case} db[{i}]");
                assert_eq!(td[i], q(db[i]), "case {case} target db[{i}]");
            }
            let p2 = dir.join(format!("c{case}_re.txt"));
            write_rew_fr_txt(&p2, "Left \u{fc} target", &fr.freqs_hz, &fr.spl_db).unwrap();
            assert_eq!(
                std::fs::read_to_string(&p2).unwrap(),
                text,
                "case {case}: byte-stable"
            );
        }
    }
}
