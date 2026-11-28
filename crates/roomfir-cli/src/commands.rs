// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Reusable command implementations shared by the `roomfir` CLI and (in Step 11) the MCP server.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use roomfir_core::WavOutputFormat;
use roomfir_core::config::{RoomfirConfig, TargetAnchorMode};
use roomfir_core::design::align::DelaySource;
use roomfir_core::design::{ChannelAnalysis, design_stereo_filters, inspect_measurement_set};
use roomfir_core::io::load_input_paths;
use roomfir_core::report::peak_expansion::PeakExpansionTable;
use roomfir_core::report::rew_export::{
    ExportOptions, RoomProfileManifest, export_room_profile_with_options,
};
use roomfir_core::report::{WavVerificationReport, verify_filter_wav};
use serde::Serialize;

/// JSON-serializable summary emitted by `roomfir inspect --json`.
#[derive(Debug, Clone, Serialize)]
pub struct InspectOutput {
    pub inputs: Vec<String>,
    pub lr_level_mismatch_db: f64,
    pub headroom_shift_db: f64,
    pub delay_source: String,
    pub left_delay_us: f64,
    pub right_delay_us: f64,
    pub left: ChannelInspectSummary,
    pub right: ChannelInspectSummary,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChannelInspectSummary {
    pub primary_label: String,
    pub sample_rate_hz: Option<u32>,
    pub position_count: usize,
    pub midband_ref_db: f64,
    pub lf_rolloff_hz: f64,
    pub primary_bass_resonance_hz: Option<f64>,
    pub primary_bass_prominence_db: Option<f64>,
    pub primary_bass_q: Option<f64>,
    pub top_decay_peaks_hz: Vec<f64>,
    pub top_harmonic_peaks_hz: Vec<f64>,
    pub guarded_null_bins: usize,
}

/// JSON-serializable summary emitted by `roomfir design --json`.
#[derive(Debug, Clone, Serialize)]
pub struct DesignOutput {
    pub published: bool,
    pub profile_dir: String,
    pub profile_yaml: String,
    pub wav_352800: String,
    pub wav_384000: String,
    pub curve_csv: String,
    pub peak_expansion_csv: String,
    pub report_md: String,
    pub manifest: RoomProfileManifest,
    pub peak_expansion: PeakExpansionTable,
}

/// Parameters for executing a filter design run.
#[derive(Debug, Clone)]
pub struct DesignArgs {
    pub inputs: Vec<PathBuf>,
    pub out_dir: PathBuf,
    pub config_path: Option<PathBuf>,
    pub cal_path: Option<PathBuf>,
    pub force_cal: bool,
    pub wav_used_timing_ref: bool,
    pub wav_format: WavOutputFormat,
    pub taps: Option<usize>,
    pub max_boost_db: Option<f64>,
    pub bass_bump_db: Option<f64>,
    pub anchor_mode: Option<TargetAnchorMode>,
    pub override_lr_delay_us: Option<f64>,
    /// Publish live files even when C1–C7 criteria fail (RC9).
    pub allow_fail: bool,
    /// Refuse to overwrite non-roomfir files in `out_dir` (RC10, enabled in MCP).
    pub guard_existing_dir: bool,
}

pub fn load_or_default_config(config_path: Option<&Path>) -> Result<RoomfirConfig, String> {
    match config_path {
        Some(p) => RoomfirConfig::load(p),
        None => Ok(RoomfirConfig::default()),
    }
}

pub fn run_inspect(
    inputs: &[PathBuf],
    config_path: Option<&Path>,
    cal_path: Option<&Path>,
    force_cal: bool,
    wav_used_timing_ref: bool,
) -> Result<InspectOutput, String> {
    let cfg = load_or_default_config(config_path)?;
    let set = load_input_paths(inputs, cal_path, force_cal, wav_used_timing_ref)?;
    let insp = inspect_measurement_set(&set, &cfg)?;

    let delay_source = match insp.alignment.delay_source {
        DelaySource::TimingReference => "timing_reference",
        DelaySource::UserOverride => "user_override",
        DelaySource::UnreferencedSkipped => "unreferenced_skipped",
    }
    .to_string();

    Ok(InspectOutput {
        inputs: inputs.iter().map(|p| p.display().to_string()).collect(),
        lr_level_mismatch_db: insp.alignment.lr_level_mismatch_db,
        headroom_shift_db: insp.alignment.headroom_shift_db,
        delay_source,
        left_delay_us: insp.alignment.left_delay_s * 1e6,
        right_delay_us: insp.alignment.right_delay_s * 1e6,
        left: summarize_channel(&insp.left),
        right: summarize_channel(&insp.right),
    })
}

pub fn format_inspect_human(out: &InspectOutput) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "roomfir inspection summary");
    let _ = writeln!(s, "  inputs:               {}", out.inputs.join(", "));
    let _ = writeln!(
        s,
        "  L/R level mismatch:   {:+.2} dB (headroom shift {:+.2} dB)",
        out.lr_level_mismatch_db, out.headroom_shift_db
    );
    let _ = writeln!(
        s,
        "  delay alignment:      {} (L={:.1} us, R={:.1} us)",
        out.delay_source, out.left_delay_us, out.right_delay_us
    );
    for (name, ch) in [("Left", &out.left), ("Right", &out.right)] {
        let sr_str = ch
            .sample_rate_hz
            .map(|r| format!("{r} Hz"))
            .unwrap_or_else(|| "FR-only".to_string());
        let _ = writeln!(
            s,
            "  {name} ('{}', {}, {} pos):",
            ch.primary_label, sr_str, ch.position_count
        );
        let _ = writeln!(s, "    LF -6 dB rolloff:   {:.1} Hz", ch.lf_rolloff_hz);
        if let Some(f) = ch.primary_bass_resonance_hz {
            let _ = writeln!(
                s,
                "    bass resonance:     {:.1} Hz (+{:.1} dB, Q={:.1})",
                f,
                ch.primary_bass_prominence_db.unwrap_or(0.0),
                ch.primary_bass_q.unwrap_or(0.0)
            );
        } else {
            let _ = writeln!(s, "    bass resonance:     none detected");
        }
        let _ = writeln!(s, "    guarded null bins:  {}", ch.guarded_null_bins);
        let _ = writeln!(s, "    top decay ridges:   {:?}", ch.top_decay_peaks_hz);
        let _ = writeln!(s, "    top harmonic peaks: {:?}", ch.top_harmonic_peaks_hz);
    }
    s
}

pub fn run_design(args: &DesignArgs) -> Result<DesignOutput, String> {
    let mut cfg = load_or_default_config(args.config_path.as_deref())?;
    if let Some(t) = args.taps {
        cfg.design.taps = t;
    }
    if let Some(b) = args.max_boost_db {
        cfg.design.max_boost_db = b;
    }
    if let Some(bb) = args.bass_bump_db {
        cfg.target.bass_bump_db = bb;
    }
    if let Some(am) = args.anchor_mode {
        cfg.target.anchor_mode = am;
    }
    if let Some(d) = args.override_lr_delay_us {
        cfg.design.override_lr_delay_us = Some(d);
    }
    cfg.validate()?;

    let set = load_input_paths(
        &args.inputs,
        args.cal_path.as_deref(),
        args.force_cal,
        args.wav_used_timing_ref,
    )?;
    let design = design_stereo_filters(&set, &cfg)?;
    let source_label = args
        .inputs
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let (manifest, peak_expansion, paths, published) = export_room_profile_with_options(
        &args.out_dir,
        &source_label,
        &design,
        &cfg,
        args.wav_format,
        ExportOptions {
            allow_fail: args.allow_fail,
            guard_existing_dir: args.guard_existing_dir,
        },
    )?;

    let abs_dir = fs::canonicalize(&paths.dir).unwrap_or_else(|_| paths.dir.clone());
    Ok(DesignOutput {
        published,
        profile_dir: abs_dir.display().to_string(),
        profile_yaml: paths.profile_yaml.display().to_string(),
        wav_352800: paths.wav_352800.display().to_string(),
        wav_384000: paths.wav_384000.display().to_string(),
        curve_csv: paths.curve_csv.display().to_string(),
        peak_expansion_csv: paths.peak_expansion_csv.display().to_string(),
        report_md: paths.report_md.display().to_string(),
        manifest,
        peak_expansion,
    })
}

pub fn format_design_human(out: &DesignOutput) -> String {
    let mut s = String::new();
    if out.published {
        let _ = writeln!(s, "roomfir design published -> {}", out.profile_dir);
    } else {
        let _ = writeln!(
            s,
            "roomfir design NOT published (criteria failed; pass --allow-fail to publish anyway) -> {}",
            out.profile_dir
        );
    }
    let _ = writeln!(
        s,
        "  352,800 Hz WAV: {} (G_c={:.2} dB, L1={:.2} dB, ultra_dev={:.4} dB)",
        out.wav_352800,
        out.manifest.filter_352800.max_boost_db,
        out.manifest.filter_352800.l1_norm_db,
        out.manifest.filter_352800.ultrasonic_max_dev_db
    );
    let _ = writeln!(
        s,
        "  384,000 Hz WAV: {} (G_c={:.2} dB, L1={:.2} dB, ultra_dev={:.4} dB)",
        out.wav_384000,
        out.manifest.filter_384000.max_boost_db,
        out.manifest.filter_384000.l1_norm_db,
        out.manifest.filter_384000.ultrasonic_max_dev_db
    );
    let _ = writeln!(
        s,
        "  peak expansion: {:+.2} dB worst-case across {} bands",
        out.peak_expansion.overall_worst_db,
        out.peak_expansion.rows.len()
    );
    let _ = writeln!(s, "  criteria:");
    for c in &out.manifest.criteria.checks {
        let _ = writeln!(
            s,
            "    [{}] {} - {}",
            if c.passed { "PASS" } else { "FAIL" },
            c.id,
            c.summary
        );
    }
    s
}

pub fn run_verify(wav_path: &Path) -> Result<WavVerificationReport, String> {
    verify_filter_wav(wav_path)
}

pub fn format_verify_human(v: &WavVerificationReport) -> String {
    let profile_str = match v.profile_parity_ok {
        Some(true) => "OK",
        Some(false) => "MISMATCH",
        None => "none",
    };
    format!(
        "roomfir verify: {}\n  rate: {} Hz (8fS: {}) | taps: {} (active: {})\n  G_c: {:.3} dB (ap-dsp parity err: {:.2e} dB) | L1: {:.2} dB\n  worst 1/3-oct peak expansion: {:+.2} dB\n  UPOLS streaming: {} (max err: {:.2e}) | profile parity: {} | hash: {}\n",
        v.path,
        v.sample_rate_hz,
        if v.rate_supported_8fs { "OK" } else { "UNSUPPORTED" },
        v.taps,
        v.active_taps,
        v.max_boost_db,
        v.gc_parity_err_db,
        v.l1_norm_db,
        v.peak_expansion_worst_db,
        if v.upols_impulse_ok { "OK" } else { "FAIL" },
        v.upols_max_err,
        profile_str,
        v.content_hash
    )
}

pub fn run_config_init(out_path: Option<&Path>, force: bool) -> Result<String, String> {
    let toml_text = RoomfirConfig::default().to_toml_string()?;
    if let Some(p) = out_path {
        if p.exists() && !force {
            return Err(format!(
                "refusing to overwrite existing config '{}' (pass --force to overwrite)",
                p.display()
            ));
        }
        fs::write(p, &toml_text)
            .map_err(|e| format!("failed to write config '{}': {e}", p.display()))?;
    }
    Ok(toml_text)
}

fn summarize_channel(ch: &ChannelAnalysis) -> ChannelInspectSummary {
    let guarded_null_bins = ch
        .null_guard
        .is_non_min_phase_null
        .iter()
        .zip(ch.null_guard.is_position_null.iter())
        .filter(|(a, b)| **a || **b)
        .count();

    ChannelInspectSummary {
        primary_label: ch.primary_label.clone(),
        sample_rate_hz: ch.sample_rate_hz,
        position_count: ch.spatial.position_count,
        midband_ref_db: ch.bass.midband_ref_db,
        lf_rolloff_hz: ch.bass.lf_rolloff_hz,
        primary_bass_resonance_hz: ch.bass.primary_resonance.map(|r| r.freq_hz),
        primary_bass_prominence_db: ch.bass.primary_resonance.map(|r| r.prominence_db),
        primary_bass_q: ch.bass.primary_resonance.map(|r| r.q_factor),
        top_decay_peaks_hz: ch
            .decay
            .as_ref()
            .map(|d| d.peaks.iter().take(5).map(|p| (p.freq_hz * 10.0).round() / 10.0).collect())
            .unwrap_or_default(),
        top_harmonic_peaks_hz: ch
            .harmonics
            .as_ref()
            .map(|h| h.peaks.iter().take(5).map(|p| (p.freq_hz * 10.0).round() / 10.0).collect())
            .unwrap_or_default(),
        guarded_null_bins,
    }
}
