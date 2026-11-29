// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Reusable command implementations shared by the `roomfir` CLI and the MCP stdio server.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use roomfir_core::config::{RoomfirConfig, TargetAnchorMode};
use roomfir_core::design::align::DelaySource;
use roomfir_core::design::{ChannelAnalysis, design_stereo_filters, inspect_measurement_set};
use roomfir_core::io::cal::{DualMicCalibration, MicCalibration};
use roomfir_core::io::{MeasurementSet, load_input_paths};
use roomfir_core::measure::session::{
    PlaybackTier, SessionConfig, SimulatedRoomTransceiver, WasapiHardwareTransceiver,
    run_verification_session,
};
use roomfir_core::report::acoustic_verify::{
    AcousticReference, AcousticVerificationReport, evaluate_acoustic_verification,
    export_acoustic_verification_report,
};
use roomfir_core::report::peak_expansion::PeakExpansionTable;
use roomfir_core::report::rew_export::{
    ExportOptions, RoomProfileManifest, export_room_profile_with_options,
    load_room_profile_manifest, stereo_ir_fingerprint,
};
use roomfir_core::report::{WavVerificationReport, verify_filter_wav};
use roomfir_core::{WavOutputFormat, load_stereo_wav};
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
    pub cal_direct_path: Option<PathBuf>,
    pub cal_vertical_path: Option<PathBuf>,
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

/// Parameters for closed-loop acoustic self-verification (`roomfir verify-acoustic`, SV Phase 5).
#[derive(Debug, Clone)]
pub struct VerifyAcousticArgs {
    pub profile_dir: PathBuf,
    pub seed_inputs: Vec<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub out_dir: Option<PathBuf>,
    pub dac_filter: Option<String>,
    pub mic_filter: Option<String>,
    pub cal_direct_path: Option<PathBuf>,
    pub cal_vertical_path: Option<PathBuf>,
    pub mic_angle_deg: Option<f64>,
    pub sweep_level_dbfs: Option<f64>,
    pub sweep_duration_s: Option<f64>,
    pub playback_gain_db: f64,
    pub simulate_seed: bool,
    pub confirm_playback: bool,
    pub through_player: bool,
    pub timing_ref: bool,
}

/// JSON-serializable output emitted by `roomfir verify-acoustic --json`.
#[derive(Debug, Clone, Serialize)]
pub struct VerifyAcousticOutput {
    pub profile_dir: String,
    pub report_json: String,
    pub report_md: String,
    pub rew_dir: String,
    pub simulated: bool,
    pub report: AcousticVerificationReport,
}

pub fn load_or_default_config(config_path: Option<&Path>) -> Result<RoomfirConfig, String> {
    match config_path {
        Some(p) => RoomfirConfig::load(p),
        None => Ok(RoomfirConfig::default()),
    }
}

/// Resolve dual 0°/90° microphone calibration files from CLI flags, `[calibration]` / `[verify]`
/// config paths, and legacy `--cal`.
pub fn resolve_dual_calibration(
    cal_direct: Option<&Path>,
    cal_vertical: Option<&Path>,
    cal_legacy: Option<&Path>,
    cfg: &RoomfirConfig,
) -> Result<DualMicCalibration, String> {
    let direct_path = cal_direct
        .map(PathBuf::from)
        .or_else(|| cfg.effective_cal_direct_path().map(PathBuf::from))
        .or_else(|| cal_legacy.map(PathBuf::from));
    let vertical_path = cal_vertical
        .map(PathBuf::from)
        .or_else(|| cfg.effective_cal_vertical_path().map(PathBuf::from))
        .or_else(|| cal_legacy.map(PathBuf::from));

    let direct_0deg = match direct_path {
        Some(p) => Some(MicCalibration::load(&p)?),
        None => None,
    };
    let vertical_90deg = match vertical_path {
        Some(p) => Some(MicCalibration::load(&p)?),
        None => None,
    };
    Ok(DualMicCalibration {
        direct_0deg,
        vertical_90deg,
    })
}

fn load_inputs_with_dual_cal(
    inputs: &[PathBuf],
    cal_legacy: Option<&Path>,
    cal_direct: Option<&Path>,
    cal_vertical: Option<&Path>,
    cfg: &RoomfirConfig,
    force_cal: bool,
    wav_used_timing_ref: bool,
) -> Result<MeasurementSet, String> {
    let has_dual_source = cal_direct.is_some()
        || cal_vertical.is_some()
        || cfg.effective_cal_direct_path().is_some()
        || cfg.effective_cal_vertical_path().is_some();
    if has_dual_source {
        let mut set = load_input_paths(inputs, None, false, wav_used_timing_ref)?;
        let dual = resolve_dual_calibration(cal_direct, cal_vertical, cal_legacy, cfg)?;
        let default_angle = cfg.effective_mic_angle_deg();
        for m in set
            .left
            .iter_mut()
            .chain(set.right.iter_mut())
            .chain(set.unassigned.iter_mut())
        {
            if m.mic_angle_deg.is_none() {
                m.mic_angle_deg = Some(default_angle);
            }
            let _ = m.apply_dual_calibration(&dual, force_cal)?;
        }
        Ok(set)
    } else {
        load_input_paths(inputs, cal_legacy, force_cal, wav_used_timing_ref)
    }
}

pub fn run_inspect(
    inputs: &[PathBuf],
    config_path: Option<&Path>,
    cal_path: Option<&Path>,
    cal_direct_path: Option<&Path>,
    cal_vertical_path: Option<&Path>,
    force_cal: bool,
    wav_used_timing_ref: bool,
) -> Result<InspectOutput, String> {
    let cfg = load_or_default_config(config_path)?;
    let set = load_inputs_with_dual_cal(
        inputs,
        cal_path,
        cal_direct_path,
        cal_vertical_path,
        &cfg,
        force_cal,
        wav_used_timing_ref,
    )?;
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

    let set = load_inputs_with_dual_cal(
        &args.inputs,
        args.cal_path.as_deref(),
        args.cal_direct_path.as_deref(),
        args.cal_vertical_path.as_deref(),
        &cfg,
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

/// Run closed-loop acoustic self-verification (`roomfir verify-acoustic`) against an exported
/// `ap.room_profile/1` directory, either through live WASAPI Exclusive DAC + UMIK-1 capture
/// (gated by `confirm_playback`) or deterministic offline seed-room simulation (`simulate_seed`).
pub fn run_verify_acoustic(args: &VerifyAcousticArgs) -> Result<VerifyAcousticOutput, String> {
    // Safety boundary (AGENTS rule 4 / SV §10): never seize the DAC in WASAPI Exclusive mode without confirmation.
    if !args.simulate_seed && !args.confirm_playback {
        return Err(
            "live acoustic verification seizes the DAC in WASAPI Exclusive mode and plays full-band sweeps; \
             re-run with --confirm-playback (or --simulate-seed for offline hardware-free simulation)"
                .to_string(),
        );
    }

    let manifest = load_room_profile_manifest(&args.profile_dir)?;
    let mut cfg = match args.config_path.as_deref() {
        Some(p) => RoomfirConfig::load(p)?,
        None => manifest.config.clone(),
    };
    if let Some(ang) = args.mic_angle_deg {
        cfg.calibration.default_mic_angle_deg = ang;
        cfg.verify.default_mic_angle_deg = ang;
    }
    if let Some(lvl) = args.sweep_level_dbfs {
        cfg.verify.sweep_level_dbfs = lvl;
    }
    if let Some(dur) = args.sweep_duration_s {
        cfg.verify.sweep_duration_s = dur;
    }
    cfg.validate()?;

    // Load actual on-disk 384 kHz (or fallback 352.8 kHz) stereo FIR WAV and confirm hash parity.
    let wav_384_path = args.profile_dir.join(&manifest.filter_384000.file);
    let wav_352_path = args.profile_dir.join(&manifest.filter_352800.file);
    let (wav_path, expected_hash) = if wav_384_path.is_file() {
        (wav_384_path, manifest.filter_384000.content_hash.clone())
    } else if wav_352_path.is_file() {
        (wav_352_path, manifest.filter_352800.content_hash.clone())
    } else {
        return Err(format!(
            "profile '{}' missing FIR WAV '{}' (and fallback '{}')",
            args.profile_dir.display(),
            manifest.filter_384000.file,
            manifest.filter_352800.file
        ));
    };
    let wav = load_stereo_wav(&wav_path)?;
    let actual_hash = stereo_ir_fingerprint(wav.sample_rate_hz, &wav.left, &wav.right);
    if actual_hash != expected_hash {
        return Err(format!(
            "FIR WAV '{}' hash mismatch vs profile.yaml (actual={}, manifest={})",
            wav_path.display(),
            actual_hash,
            expected_hash
        ));
    }

    // Resolve seed measurement inputs (explicit --seed or fallback to manifest.input_source).
    let seed_paths: Vec<PathBuf> = if !args.seed_inputs.is_empty() {
        args.seed_inputs.clone()
    } else {
        let parsed: Vec<PathBuf> = manifest
            .input_source
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();
        if parsed.is_empty() || !parsed.iter().all(|p| p.is_file()) {
            return Err(format!(
                "cannot resolve seed measurements from profile input_source '{}'; pass --seed <path>",
                manifest.input_source
            ));
        }
        parsed
    };
    let inferred_timing_ref =
        args.timing_ref || manifest.criteria.c6_delay_source == "timing_reference";
    let seed_set = load_input_paths(&seed_paths, None, false, inferred_timing_ref)?;
    let inspection = inspect_measurement_set(&seed_set, &cfg)?;

    let reference = AcousticReference::from_inspection_and_fir(
        &inspection,
        &wav.left,
        &wav.right,
        wav.sample_rate_hz,
        &cfg,
        Some(expected_hash),
    )?;

    let dual_cal = resolve_dual_calibration(
        args.cal_direct_path.as_deref(),
        args.cal_vertical_path.as_deref(),
        None,
        &cfg,
    )?;

    let sess_cfg = SessionConfig {
        verify: cfg.verify.clone(),
        mic_angle_deg: cfg.effective_mic_angle_deg(),
        position_label: "listening_position".to_string(),
        playback_gain_db: args.playback_gain_db,
        active_profile_hash: Some(actual_hash),
        tail_s: 0.75,
        playback_tier: if args.through_player {
            PlaybackTier::TierBFullPlayerPipeline
        } else {
            PlaybackTier::TierAFilterIsolation
        },
    };
    let stop = AtomicBool::new(false);

    let session = if args.simulate_seed {
        let l_meas = seed_set
            .left
            .first()
            .ok_or_else(|| "seed measurements contain no Left channel for --simulate-seed".to_string())?;
        let r_meas = seed_set
            .right
            .first()
            .ok_or_else(|| "seed measurements contain no Right channel for --simulate-seed".to_string())?;
        let ir_l = l_meas
            .ir
            .as_ref()
            .ok_or_else(|| "seed Left measurement lacks time-domain IR for --simulate-seed".to_string())?;
        let ir_r = r_meas
            .ir
            .as_ref()
            .ok_or_else(|| "seed Right measurement lacks time-domain IR for --simulate-seed".to_string())?;
        let cap_sr = l_meas
            .sample_rate_hz
            .or(r_meas.sample_rate_hz)
            .unwrap_or(48_000);
        // Preserve full FDW pre-window (>= 42 ms) + 0.75 s room decay tail for deterministic loopback simulation.
        let max_sim_len = ((0.75 * f64::from(cap_sr)).round() as usize).max(4_096);
        let sim_l = trim_ir_around_peak(ir_l, l_meas.ir_peak_index, max_sim_len);
        let sim_r = trim_ir_around_peak(ir_r, r_meas.ir_peak_index, max_sim_len);
        let mut sim = SimulatedRoomTransceiver::new(cap_sr, sim_l, sim_r);
        run_verification_session(
            &mut sim,
            &wav.left,
            &wav.right,
            wav.sample_rate_hz,
            &dual_cal,
            &sess_cfg,
            &stop,
        )?
    } else {
        let mut hw = WasapiHardwareTransceiver::open(
            args.dac_filter.as_deref(),
            args.mic_filter.as_deref(),
            wav.sample_rate_hz,
        )?;
        let render_rate = hw.render_rate_hz();
        if render_rate != wav.sample_rate_hz {
            return Err(format!(
                "negotiated DAC exclusive rate ({render_rate} Hz) does not match profile FIR rate ({} Hz)",
                wav.sample_rate_hz
            ));
        }
        run_verification_session(
            &mut hw,
            &wav.left,
            &wav.right,
            render_rate,
            &dual_cal,
            &sess_cfg,
            &stop,
        )?
    };

    let report = evaluate_acoustic_verification(&session, &reference, &cfg)?;
    let out_dir = args.out_dir.as_deref().unwrap_or(&args.profile_dir);
    let exported = export_acoustic_verification_report(out_dir, &report)?;
    let abs_prof = fs::canonicalize(&args.profile_dir).unwrap_or_else(|_| args.profile_dir.clone());

    Ok(VerifyAcousticOutput {
        profile_dir: abs_prof.display().to_string(),
        report_json: exported.report_json.display().to_string(),
        report_md: exported.report_md.display().to_string(),
        rew_dir: exported.rew_dir.display().to_string(),
        simulated: args.simulate_seed,
        report,
    })
}

fn trim_ir_around_peak(ir: &[f64], hint_peak: Option<usize>, max_len: usize) -> Vec<f64> {
    if ir.len() <= max_len {
        return ir.to_vec();
    }
    let peak = hint_peak.filter(|&p| p < ir.len()).unwrap_or_else(|| {
        ir.iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
            .map(|(i, _)| i)
            .unwrap_or(0)
    });
    let pre = peak.min(2_048);
    let start = peak - pre;
    let end = (start + max_len).min(ir.len());
    ir[start..end].to_vec()
}

pub fn format_verify_acoustic_human(out: &VerifyAcousticOutput) -> String {
    let r = &out.report;
    let mut s = String::new();
    let _ = writeln!(
        s,
        "roomfir verify-acoustic ({}) -> {}",
        if out.simulated { "simulated-seed" } else { "live-hardware" },
        out.profile_dir
    );
    let _ = writeln!(
        s,
        "  verdict: C9={} | C8={} | DAC='{}' ({} Hz) | Mic='{}' ({} Hz, {:.0} deg)",
        if r.c9_passed { "PASS" } else { "FAIL" },
        if r.c8_passed { "PASS" } else { "FAIL" },
        r.dac_name,
        r.render_rate_hz,
        r.mic_name,
        r.capture_rate_hz,
        r.mic_angle_deg
    );
    let _ = writeln!(
        s,
        "  report:  {} | {}",
        out.report_md, out.report_json
    );
    for c in &r.checks {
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
