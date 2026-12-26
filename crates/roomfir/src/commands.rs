// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Reusable command implementations shared by the `roomfir` CLI and the MCP stdio server.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use roomfir_core::analysis::db_to_mag;
use roomfir_core::analysis::modes::{DEFAULT_MODAL_FMAX_HZ, predict_modes};
use roomfir_core::analysis::phase::SpeakerTopology;
use roomfir_core::analysis::resonance::{
    BassResonance, LfCornerSource, Sub100ResonancePair, detect_room_resonances_with_geometry,
};
use roomfir_core::config::{RoomGeometryConfig, RoomfirConfig, TargetAnchorMode};
use roomfir_core::design::align::DelaySource;
use roomfir_core::design::optimize::{
    ExperimentLogSummary, OptimizeConfig, export_experiment_report, run_recursive_optimization,
};
use roomfir_core::design::{ChannelAnalysis, design_stereo_filters, inspect_measurement_set};
use roomfir_core::io::cal::{DualMicCalibration, MicCalibration};
use roomfir_core::io::{CalibrationState, Channel, Measurement, MeasurementSet, load_input_paths};
use roomfir_core::measure::deconv::deconvolve_sweep;
use roomfir_core::measure::plan::{MeasurementPlan, MeasurementPlanGoal, build_measurement_plan};
use roomfir_core::measure::session::{
    AcousticTransceiver, PlaybackTier, SessionConfig, SimulatedRoomTransceiver,
    WasapiHardwareTransceiver, ensure_render_rate_is_8fs, ensure_render_rate_matches_fir,
    list_capture_devices, list_render_devices, resample_fft_exact, run_verification_session,
};
use roomfir_core::measure::sweep::{SweepConfig, generate_exponential_sweep};
use roomfir_core::report::acoustic_verify::{
    AcousticReference, AcousticVerificationReport, evaluate_acoustic_verification,
    export_acoustic_verification_report,
};
use roomfir_core::report::advisor::{MoveBoundsConfig, build_room_advice};
use roomfir_core::report::panel_experiment::{
    CompletedPanelRound, PanelCandidate, PanelExperiment, evaluate_panel_candidate_from_irs,
    load_panel_experiment, plan_panel_experiment, record_panel_candidate_result,
    save_panel_experiment,
};
use roomfir_core::report::peak_expansion::PeakExpansionTable;
use roomfir_core::report::profile_export::{
    ExportOptions, RoomProfileManifest, SeedFileProvenance, export_room_profile_with_seeds,
    load_room_profile_manifest, sha256_file_hex, stereo_ir_fingerprint,
};
use roomfir_core::report::room_report::{
    RoomReportData, RoomReportInput, default_report_dir, generate_room_report,
};
use roomfir_core::report::{WavVerificationReport, verify_filter_wav};
use roomfir_core::{WavOutputFormat, load_stereo_wav};
use serde::Serialize;

/// Parse a comma-separated 3D vector `"x,y,z"` (meters) for CLI geometry/position flags.
pub fn parse_vec3_csv(raw: &str, flag_name: &str) -> Result<[f64; 3], String> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.len() != 3 {
        return Err(format!(
            "invalid {flag_name} '{raw}' (expected 3 comma-separated numbers in meters, e.g. '4.2,5.0,2.6')"
        ));
    }
    let mut out = [0.0_f64; 3];
    for (i, p) in parts.iter().enumerate() {
        let v: f64 = p
            .parse()
            .map_err(|_| format!("invalid number '{p}' in {flag_name} '{raw}'"))?;
        if !v.is_finite() {
            return Err(format!("non-finite number in {flag_name} '{raw}'"));
        }
        out[i] = v;
    }
    Ok(out)
}

/// Optional CLI / MCP room-geometry overrides merged onto TOML `[geometry]` (CLI/MCP wins over TOML).
#[derive(Debug, Clone, Default)]
pub struct GeometryOverride {
    pub dims_m: Option<[f64; 3]>,
    pub speaker_l_m: Option<[f64; 3]>,
    pub speaker_r_m: Option<[f64; 3]>,
    pub listener_m: Option<[f64; 3]>,
    pub surface_absorption: Option<f64>,
}

impl GeometryOverride {
    pub fn is_empty(&self) -> bool {
        self.dims_m.is_none()
            && self.speaker_l_m.is_none()
            && self.speaker_r_m.is_none()
            && self.listener_m.is_none()
            && self.surface_absorption.is_none()
    }

    /// Merge CLI/MCP geometry fields over `cfg.geometry` (precedence: CLI/MCP > TOML config) and
    /// validate via the single [`RoomGeometryConfig::validate`] validator.
    pub fn apply_to_config(&self, cfg: &mut RoomfirConfig) -> Result<(), String> {
        if self.is_empty() {
            return Ok(());
        }
        let geom = if let Some(mut g) = cfg.geometry.clone() {
            if let Some(d) = self.dims_m {
                g.dims_m = d;
            }
            if let Some(sl) = self.speaker_l_m {
                g.speaker_l_m = sl;
            }
            if let Some(sr) = self.speaker_r_m {
                g.speaker_r_m = sr;
            }
            if let Some(l) = self.listener_m {
                g.listener_m = l;
            }
            if let Some(a) = self.surface_absorption {
                g.surface_absorption = a;
            }
            g
        } else {
            let dims_m = self.dims_m.ok_or_else(|| {
                "geometry override requires --room-dims W,D,H when [geometry] is not set in config"
                    .to_string()
            })?;
            let speaker_l_m = self.speaker_l_m.ok_or_else(|| {
                "geometry override requires --speaker-l X,Y,Z when [geometry] is not set in config"
                    .to_string()
            })?;
            let speaker_r_m = self.speaker_r_m.ok_or_else(|| {
                "geometry override requires --speaker-r X,Y,Z when [geometry] is not set in config"
                    .to_string()
            })?;
            let listener_m = self.listener_m.ok_or_else(|| {
                "geometry override requires --listener X,Y,Z when [geometry] is not set in config"
                    .to_string()
            })?;
            RoomGeometryConfig {
                dims_m,
                speaker_l_m,
                speaker_r_m,
                listener_m,
                surface_absorption: self.surface_absorption.unwrap_or(0.15),
            }
        };
        geom.validate()?;
        cfg.geometry = Some(geom);
        Ok(())
    }
}

/// JSON-serializable summary emitted by `roomfir inspect --json`.
#[derive(Debug, Clone, Serialize)]
pub struct InspectOutput {
    pub inputs: Vec<String>,
    pub lr_level_mismatch_db: f64,
    pub headroom_shift_db: f64,
    pub delay_source: String,
    pub left_delay_us: f64,
    pub right_delay_us: f64,
    pub detected_crossover_hz: Option<f64>,
    pub detected_crossover_gd_ms: Option<f64>,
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
    #[serde(default)]
    pub lf_corner_source: LfCornerSource,
    pub primary_bass_resonance_hz: Option<f64>,
    pub primary_bass_prominence_db: Option<f64>,
    pub primary_bass_q: Option<f64>,
    pub sub_100_resonances: Vec<BassResonance>,
    pub sub_50_resonance: Option<BassResonance>,
    pub sub_100_pair: Option<Sub100ResonancePair>,
    pub topology: Option<SpeakerTopology>,
    pub detected_crossover_hz: Option<f64>,
    pub crossover_excess_gd_ms: Option<f64>,
    pub crossover_phase_span_deg: Option<f64>,
    pub detected_low_mid_crossover_hz: Option<f64>,
    pub low_mid_crossover_gd_ms: Option<f64>,
    pub bass_excess_gd_peak_ms: Option<f64>,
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
    pub inter_resonance_bump_db: Option<f64>,
    pub anchor_mode: Option<TargetAnchorMode>,
    pub override_lr_delay_us: Option<f64>,
    pub corr_min_hz: Option<f64>,
    pub crossover_phase_linearize: Option<bool>,
    pub crossover_hz_override: Option<f64>,
    pub geometry: GeometryOverride,
    /// Publish live files even when C1–C7 criteria fail (RC9).
    pub allow_fail: bool,
    /// Refuse to overwrite non-roomfir files in `out_dir` (RC10, enabled in MCP).
    pub guard_existing_dir: bool,
}

/// Shared default sweep parameters for `roomfir capture` (CLI) and `capture_room` (MCP) (M9).
pub const DEFAULT_CAPTURE_START_HZ: f64 = 20.0;
pub const DEFAULT_CAPTURE_END_HZ: f64 = 20_000.0;
pub const DEFAULT_CAPTURE_LEVEL_DBFS: f64 = -18.0;
pub const DEFAULT_CAPTURE_DURATION_S: f64 = 3.5;
pub const DEFAULT_CAPTURE_PLAYBACK_GAIN_DB: f64 = -3.0;

/// Parameters for capturing fresh calibrated L/R room IRs from live WASAPI DAC + UMIK-1.
#[derive(Debug, Clone)]
pub struct CaptureArgs {
    pub out_dir: PathBuf,
    pub config_path: Option<PathBuf>,
    pub dac_filter: Option<String>,
    pub mic_filter: Option<String>,
    pub cal_direct_path: Option<PathBuf>,
    pub cal_vertical_path: Option<PathBuf>,
    pub mic_angle_deg: Option<f64>,
    pub position_label: Option<String>,
    pub position_m: Option<[f64; 3]>,
    pub geometry: GeometryOverride,
    pub start_hz: Option<f64>,
    pub end_hz: Option<f64>,
    pub level_dbfs: Option<f64>,
    pub duration_s: Option<f64>,
    pub playback_gain_db: f64,
    pub confirm_playback: bool,
    /// Overwrite existing `L_mic.wav`/`R_mic.wav` (or legacy `L_umik.wav`/`R_umik.wav`) in `out_dir`.
    pub force: bool,
}

/// JSON-serializable output emitted by `roomfir capture --json`.
#[derive(Debug, Clone, Serialize)]
pub struct CaptureOutput {
    pub out_dir: String,
    pub left_wav: String,
    pub right_wav: String,
    pub dac_name: String,
    pub mic_name: String,
    pub render_rate_hz: u32,
    pub capture_rate_hz: u32,
    pub mic_angle_deg: f64,
    pub position_label: String,
    pub position_m: Option<[f64; 3]>,
    pub cal_source_name: Option<String>,
    pub cal_content_hash: Option<String>,
    pub sweep_start_hz: f64,
    pub sweep_end_hz: f64,
    pub sweep_level_dbfs: f64,
    pub capture_peak_dbfs_left: f64,
    pub capture_peak_dbfs_right: f64,
    pub capture_clipped_samples: usize,
    pub snr_db_left: f64,
    pub snr_db_right: f64,
    pub lr_arrival_diff_us: f64,
    pub inspect: InspectOutput,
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
    pub position_label: Option<String>,
    pub position_m: Option<[f64; 3]>,
    pub geometry: GeometryOverride,
    pub sweep_start_hz: Option<f64>,
    pub sweep_level_dbfs: Option<f64>,
    pub sweep_duration_s: Option<f64>,
    pub playback_gain_db: f64,
    pub simulate_seed: bool,
    pub confirm_playback: bool,
    pub through_player: bool,
    pub timing_ref: bool,
    /// Refuse to overwrite non-roomfir files in `out_dir` (CLI1 / RC10, enabled in MCP).
    pub guard_existing_dir: bool,
}

/// JSON-serializable output emitted by `roomfir verify-acoustic --json`.
#[derive(Debug, Clone, Serialize)]
pub struct VerifyAcousticOutput {
    pub profile_dir: String,
    pub report_json: String,
    pub report_md: String,
    pub overlay_dir: String,
    pub rew_dir: String,
    pub simulated: bool,
    pub report: AcousticVerificationReport,
}

/// Parameters for running the recursive self-improving closed-loop experiment (`roomfir optimize`).
#[derive(Debug, Clone)]
pub struct OptimizeArgs {
    pub seed_inputs: Vec<PathBuf>,
    pub out_dir: PathBuf,
    pub config_path: Option<PathBuf>,
    pub dac_filter: Option<String>,
    pub mic_filter: Option<String>,
    pub cal_direct_path: Option<PathBuf>,
    pub cal_vertical_path: Option<PathBuf>,
    pub mic_angle_deg: Option<f64>,
    pub corr_min_hz: Option<f64>,
    pub max_boost_db: Option<f64>,
    pub bass_bump_db: Option<f64>,
    pub inter_resonance_bump_db: Option<f64>,
    pub crossover_phase_linearize: Option<bool>,
    pub crossover_hz_override: Option<f64>,
    pub geometry: GeometryOverride,
    pub taps: Option<usize>,
    pub sweep_start_hz: Option<f64>,
    pub sweep_level_dbfs: Option<f64>,
    pub sweep_duration_s: Option<f64>,
    pub playback_gain_db: f64,
    pub max_iterations: usize,
    pub mag_damping: f64,
    pub phase_damping: f64,
    pub simulate_seed: bool,
    pub confirm_playback: bool,
    pub through_player: bool,
    pub timing_ref: bool,
    pub allow_fail: bool,
    pub wav_format: WavOutputFormat,
    /// Refuse to overwrite non-roomfir files in `out_dir` (CLI1 / RC10, enabled in MCP).
    pub guard_existing_dir: bool,
}

/// JSON-serializable output emitted by `roomfir optimize --json`.
#[derive(Debug, Clone, Serialize)]
pub struct OptimizeOutput {
    pub published: bool,
    pub profile_dir: String,
    pub wav_352800: String,
    pub wav_384000: String,
    pub experiment_report_md: String,
    pub experiment_log_json: String,
    pub verify_report_md: String,
    pub simulated: bool,
    pub experiment: ExperimentLogSummary,
    pub best_verify_report: AcousticVerificationReport,
}

/// JSON-serializable summary of available WASAPI playback DACs, capture microphones, and player config.
#[derive(Debug, Clone, Serialize)]
pub struct DevicesOutput {
    pub live_audio_supported: bool,
    pub render_dacs: Vec<String>,
    pub render_error: Option<String>,
    pub capture_mics: Vec<String>,
    pub capture_error: Option<String>,
    pub player_config_path: Option<String>,
    pub player_config_toml: Option<String>,
}

/// Parameters for generating a complete AI-driven Markdown Speakers & Room Report with SVG charts.
#[derive(Debug, Clone)]
pub struct RoomReportArgs {
    pub profile_dir: PathBuf,
    pub seed_inputs: Vec<PathBuf>,
    pub out_dir: Option<PathBuf>,
    pub title: Option<String>,
    pub config_path: Option<PathBuf>,
    pub dac_filter: Option<String>,
    pub mic_filter: Option<String>,
    pub cal_direct_path: Option<PathBuf>,
    pub cal_vertical_path: Option<PathBuf>,
    pub mic_angle_deg: Option<f64>,
    pub position_label: Option<String>,
    pub position_m: Option<[f64; 3]>,
    pub geometry: GeometryOverride,
    pub sweep_start_hz: Option<f64>,
    pub sweep_level_dbfs: Option<f64>,
    pub sweep_duration_s: Option<f64>,
    pub playback_gain_db: f64,
    pub offline: bool,
    pub simulate_seed: bool,
    pub confirm_playback: bool,
    pub through_player: bool,
    pub timing_ref: bool,
    /// Refuse to overwrite non-roomfir files in `out_dir` (CLI1 / RC10, enabled in MCP).
    pub guard_existing_dir: bool,
}

fn guard_non_roomfir_file(
    out_dir: &Path,
    filename: &str,
    expected_marker: &str,
) -> Result<(), String> {
    let target = out_dir.join(filename);
    if target.exists() {
        let content = fs::read_to_string(&target).unwrap_or_default();
        if !content.contains(expected_marker) {
            return Err(format!(
                "refusing to overwrite unrelated '{}' (missing roomfir marker '{}')",
                target.display(),
                expected_marker
            ));
        }
    }
    Ok(())
}

/// JSON-serializable AI-agent integration playbook & command/MCP catalog (`roomfir agent-guide`).
#[derive(Debug, Clone, Serialize)]
pub struct AgentGuideOutput {
    pub version: String,
    pub mcp_command: String,
    pub markdown_guide: String,
    pub cli_commands: Vec<String>,
    pub mcp_tools: Vec<String>,
}

/// Resolve the OS per-user config file path (`%APPDATA%\roomfir\roomfir.toml` on Windows,
/// `~/Library/Application Support/roomfir/roomfir.toml` on macOS, or
/// `$XDG_CONFIG_HOME/roomfir/roomfir.toml` / `~/.config/roomfir/roomfir.toml` on Unix).
pub fn default_user_config_path() -> Option<PathBuf> {
    default_user_config_path_with_env(
        cfg!(windows),
        cfg!(target_os = "macos"),
        std::env::var_os("APPDATA").as_deref(),
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

pub fn default_user_config_path_with_env(
    is_windows: bool,
    is_macos: bool,
    appdata: Option<&std::ffi::OsStr>,
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if is_windows {
        return appdata
            .filter(|v| !v.is_empty())
            .map(|v| PathBuf::from(v).join("roomfir").join("roomfir.toml"));
    }
    if is_macos {
        return home
            .filter(|v| !v.is_empty())
            .map(|v| PathBuf::from(v).join("Library/Application Support/roomfir/roomfir.toml"));
    }
    if let Some(xdg) = xdg_config_home.filter(|v| !v.is_empty()) {
        let p = PathBuf::from(xdg);
        if p.is_absolute() || p.to_string_lossy().starts_with('/') {
            return Some(p.join("roomfir").join("roomfir.toml"));
        }
    }
    home.filter(|v| !v.is_empty())
        .map(|v| PathBuf::from(v).join(".config/roomfir/roomfir.toml"))
}

/// Resolve config precedence: `--config` > `ROOMFIR_CONFIG` > OS user config (if it exists).
pub fn resolve_effective_config_path(
    explicit: Option<&Path>,
) -> Result<Option<(PathBuf, &'static str)>, String> {
    if let Some(p) = explicit {
        return Ok(Some((p.to_path_buf(), "--config")));
    }
    if let Some(raw) = std::env::var_os("ROOMFIR_CONFIG").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(raw);
        if !p.is_file() {
            return Err(format!(
                "ROOMFIR_CONFIG points to missing file '{}'",
                p.display()
            ));
        }
        return Ok(Some((p, "ROOMFIR_CONFIG")));
    }
    if let Some(user) = default_user_config_path()
        && user.is_file()
    {
        return Ok(Some((user, "user-config")));
    }
    Ok(None)
}

pub fn load_or_default_config(config_path: Option<&Path>) -> Result<RoomfirConfig, String> {
    match resolve_effective_config_path(config_path)? {
        Some((p, source)) => {
            if source != "--config" {
                eprintln!("using config: {} ({source})", p.display());
            }
            RoomfirConfig::load(&p)
        }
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

fn compute_seed_provenance(paths: &[PathBuf]) -> Result<Vec<SeedFileProvenance>, String> {
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        let canonical = fs::canonicalize(p).unwrap_or_else(|_| {
            if p.is_absolute() {
                p.clone()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(p))
                    .unwrap_or_else(|_| p.clone())
            }
        });
        let sha256 = sha256_file_hex(p)?;
        out.push(SeedFileProvenance {
            path: canonical.display().to_string(),
            sha256,
        });
    }
    Ok(out)
}

fn resolve_verified_seed_paths(
    explicit_seeds: &[PathBuf],
    manifest: &RoomProfileManifest,
) -> Result<Vec<PathBuf>, String> {
    if !explicit_seeds.is_empty() {
        return Ok(explicit_seeds.to_vec());
    }
    if !manifest.seed_files.is_empty() {
        let mut paths = Vec::with_capacity(manifest.seed_files.len());
        for sf in &manifest.seed_files {
            let p = PathBuf::from(&sf.path);
            if !p.is_file() {
                return Err(format!(
                    "recorded seed measurement '{}' no longer exists; pass --seed <path> explicitly",
                    p.display()
                ));
            }
            let actual_sha = sha256_file_hex(&p)?;
            if actual_sha != sf.sha256 {
                return Err(format!(
                    "seed measurement '{}' was modified since profile design (expected sha256 {}, found {}); \
                     pass --seed <path> explicitly if you intend to compare against a different seed",
                    p.display(),
                    sf.sha256,
                    actual_sha
                ));
            }
            paths.push(p);
        }
        return Ok(paths);
    }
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
    Ok(parsed)
}

#[allow(clippy::too_many_arguments)]
pub fn run_inspect(
    inputs: &[PathBuf],
    config_path: Option<&Path>,
    cal_path: Option<&Path>,
    cal_direct_path: Option<&Path>,
    cal_vertical_path: Option<&Path>,
    force_cal: bool,
    wav_used_timing_ref: bool,
    geometry: &GeometryOverride,
) -> Result<InspectOutput, String> {
    let mut cfg = load_or_default_config(config_path)?;
    geometry.apply_to_config(&mut cfg)?;
    cfg.validate()?;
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
        detected_crossover_hz: insp.detected_crossover_hz,
        detected_crossover_gd_ms: insp.detected_crossover_gd_ms,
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
    if let Some(f_xo) = out.detected_crossover_hz {
        let _ = writeln!(
            s,
            "  detected crossover:   {:.0} Hz (shared excess GD = {:.3} ms)",
            f_xo,
            out.detected_crossover_gd_ms.unwrap_or(0.0)
        );
    }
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
        let _ = writeln!(
            s,
            "    LF corner:          {:.1} Hz ({})",
            ch.lf_rolloff_hz,
            ch.lf_corner_source.label()
        );
        if let Some(ref topo) = ch.topology {
            match topo {
                SpeakerTopology::ThreeWay {
                    low_mid_crossover_hz,
                    mid_high_crossover_hz,
                    low_mid_excess_gd_ms,
                    mid_high_excess_gd_ms,
                } => {
                    let _ = writeln!(
                        s,
                        "    speaker topology:   3-WAY (low/mid {:.0} Hz [{:.2} ms], mid/high {:.0} Hz [{:.2} ms], bass GD {:.2} ms)",
                        low_mid_crossover_hz,
                        low_mid_excess_gd_ms,
                        mid_high_crossover_hz,
                        mid_high_excess_gd_ms,
                        ch.bass_excess_gd_peak_ms.unwrap_or(0.0)
                    );
                }
                SpeakerTopology::TwoWay {
                    crossover_hz,
                    excess_gd_ms,
                } => {
                    let _ = writeln!(
                        s,
                        "    speaker topology:   2-WAY (mid/high {:.0} Hz [{:.2} ms], bass GD {:.2} ms)",
                        crossover_hz,
                        excess_gd_ms,
                        ch.bass_excess_gd_peak_ms.unwrap_or(0.0)
                    );
                }
                SpeakerTopology::FullRangeOrUnknown => {
                    let _ = writeln!(s, "    speaker topology:   full-range / unknown");
                }
            }
        }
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
        if let Some(pair) = ch.sub_100_pair {
            let _ = writeln!(
                s,
                "    sub-100 Hz pair:    {:.1} Hz (+{:.1} dB) & {:.1} Hz (+{:.1} dB) | valley {:.1} Hz (depth {:.1} dB)",
                pair.low_res.freq_hz,
                pair.low_res.prominence_db,
                pair.high_res.freq_hz,
                pair.high_res.prominence_db,
                pair.valley_hz,
                pair.valley_depth_db
            );
        }
        if let Some(s50) = ch.sub_50_resonance {
            let _ = writeln!(
                s,
                "    sub-50 Hz mode:     {:.1} Hz (+{:.1} dB, Q={:.1})",
                s50.freq_hz, s50.prominence_db, s50.q_factor
            );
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
    if let Some(irb) = args.inter_resonance_bump_db {
        cfg.target.inter_resonance_bump_db = irb;
    }
    if let Some(am) = args.anchor_mode {
        cfg.target.anchor_mode = am;
    }
    if let Some(d) = args.override_lr_delay_us {
        cfg.design.override_lr_delay_us = Some(d);
    }
    if let Some(cmin) = args.corr_min_hz {
        cfg.design.corr_min_hz = cmin;
    }
    if let Some(xo_en) = args.crossover_phase_linearize {
        cfg.design.crossover_phase_linearize = xo_en;
    }
    if let Some(xo_hz) = args.crossover_hz_override {
        cfg.design.crossover_hz_override = Some(xo_hz);
    }
    args.geometry.apply_to_config(&mut cfg)?;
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
    let seed_files = compute_seed_provenance(&args.inputs)?;
    let (manifest, peak_expansion, paths, published) = export_room_profile_with_seeds(
        &args.out_dir,
        &source_label,
        &seed_files,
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
    if let Some(ref hr) = out.manifest.criteria.headroom {
        let margin_txt = hr
            .worst_predicted_margin_db
            .map_or_else(|| "n/a".to_string(), |m| format!("{m:+.1} dB"));
        let lvl_txt = hr
            .listening_level_db_spl
            .map_or_else(|| "sweep".to_string(), |l| format!("{l:.1} dB SPL"));
        let _ = writeln!(
            s,
            "  headroom cost max(G_c,0): L={:.2} dB, R={:.2} dB, realized={:.2} dB; distortion budget: {} capped bins (+{} excursion), seats {}/{}, worst predicted Hn margin {}; level scaling {} (listening {})",
            hr.left_cost_db,
            hr.right_cost_db,
            hr.realized_cost_db,
            hr.distortion_capped_bins,
            hr.excursion_capped_bins,
            hr.distortion_seats_left,
            hr.distortion_seats_right,
            margin_txt,
            if hr.level_scaling_applied {
                "on"
            } else {
                "off"
            },
            lvl_txt
        );
    }
    if let Some(ref loo) = out.manifest.criteria.loo {
        let _ = writeln!(
            s,
            "  LOO generalization (20-250 Hz p95 gap): {:+.2} dB ({})",
            loo.worst_gap_20_250_db,
            if loo.passed { "PASS" } else { "FAIL" }
        );
    }
    if let Some(fb) = out.manifest.config.target.port_tuning_hz {
        let _ = writeln!(
            s,
            "  vented box recommendation: consider a subsonic high-pass filter at ~{:.1} Hz (0.75 * fb, >= 2nd-order Butterworth) to protect the woofer below port tuning",
            0.75 * fb
        );
    }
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
        "roomfir verify: {}\n  rate: {} Hz (8fS: {}) | taps: {} (active: {})\n  G_c: {:.3} dB (audiophile-player-dsp parity err: {:.2e} dB) | L1: {:.2} dB\n  worst 1/3-oct peak expansion: {:+.2} dB\n  UPOLS streaming: {} (max err: {:.2e}) | profile parity: {} | hash: {}\n",
        v.path,
        v.sample_rate_hz,
        if v.rate_supported_8fs {
            "OK"
        } else {
            "UNSUPPORTED"
        },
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
    // Preserve the profile's exact design & target settings (e.g. max_boost_db, inter_resonance_bump_db,
    // crossover_phase_linearize) while merging [calibration] and [verify] from any external --config!
    let mut cfg = manifest.config.clone();
    if let Some(p) = args.config_path.as_deref() {
        let ext = RoomfirConfig::load(p)?;
        cfg.calibration = ext.calibration;
        cfg.verify = ext.verify;
        if ext.geometry.is_some() {
            cfg.geometry = ext.geometry;
        }
    }
    args.geometry.apply_to_config(&mut cfg)?;
    if let Some(ang) = args.mic_angle_deg {
        cfg.calibration.default_mic_angle_deg = ang;
        cfg.verify.default_mic_angle_deg = ang;
    }
    if let Some(f0) = args.sweep_start_hz {
        cfg.verify.sweep_start_hz = f0;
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

    // Resolve seed measurement inputs (explicit --seed or SHA-256-verified manifest provenance).
    let seed_paths = resolve_verified_seed_paths(&args.seed_inputs, &manifest)?;
    let inferred_timing_ref =
        args.timing_ref || manifest.criteria.c6_delay_source == "timing_reference";
    let seed_set = load_inputs_with_dual_cal(
        &seed_paths,
        None,
        args.cal_direct_path.as_deref(),
        args.cal_vertical_path.as_deref(),
        &cfg,
        false,
        inferred_timing_ref,
    )?;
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
        position_label: args
            .position_label
            .clone()
            .unwrap_or_else(|| "listening_position".to_string()),
        position_m: args.position_m,
        campaign_pass_offset: 0,
        campaign_total_passes: None,
        playback_gain_db: args.playback_gain_db,
        active_profile_hash: Some(actual_hash),
        tail_s: 0.75,
        playback_tier: if args.through_player {
            PlaybackTier::TierBFullPlayerPipeline
        } else {
            PlaybackTier::TierAFilterIsolation
        },
        reject_clipped_capture: true,
    };
    let stop = AtomicBool::new(false);

    let session = if args.simulate_seed {
        let l_meas = seed_set.left.first().ok_or_else(|| {
            "seed measurements contain no Left channel for --simulate-seed".to_string()
        })?;
        let r_meas = seed_set.right.first().ok_or_else(|| {
            "seed measurements contain no Right channel for --simulate-seed".to_string()
        })?;
        let ir_l = l_meas.ir.as_ref().ok_or_else(|| {
            "seed Left measurement lacks time-domain IR for --simulate-seed".to_string()
        })?;
        let ir_r = r_meas.ir.as_ref().ok_or_else(|| {
            "seed Right measurement lacks time-domain IR for --simulate-seed".to_string()
        })?;
        let cap_sr = l_meas
            .sample_rate_hz
            .or(r_meas.sample_rate_hz)
            .unwrap_or(48_000);
        // Preserve full FDW pre-window (>= 42 ms) + 0.75 s room decay tail for deterministic loopback simulation.
        let max_sim_len = ((0.75 * f64::from(cap_sr)).round() as usize).max(4_096);
        let sim_l = trim_ir_around_peak(ir_l, l_meas.ir_peak_index, max_sim_len);
        let sim_r = trim_ir_around_peak(ir_r, r_meas.ir_peak_index, max_sim_len);
        let mut sim = SimulatedRoomTransceiver::new(cap_sr, sim_l, sim_r).with_auto_scale_sim(true);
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
        ensure_render_rate_matches_fir(render_rate, wav.sample_rate_hz)?;
        run_verification_session(
            &mut hw,
            &wav.left,
            &wav.right,
            wav.sample_rate_hz,
            &dual_cal,
            &sess_cfg,
            &stop,
        )?
    };

    let report = evaluate_acoustic_verification(&session, &reference, &cfg)?;
    let out_dir = args.out_dir.as_deref().unwrap_or(&args.profile_dir);
    if args.guard_existing_dir {
        guard_non_roomfir_file(
            out_dir,
            "verify_report.md",
            "roomfir Acoustic Self-Verification Report",
        )?;
    }
    let exported = export_acoustic_verification_report(out_dir, &report)?;
    let abs_prof = fs::canonicalize(&args.profile_dir).unwrap_or_else(|_| args.profile_dir.clone());

    Ok(VerifyAcousticOutput {
        profile_dir: abs_prof.display().to_string(),
        report_json: exported.report_json.display().to_string(),
        report_md: exported.report_md.display().to_string(),
        overlay_dir: exported.overlay_dir.display().to_string(),
        rew_dir: exported.overlay_dir.display().to_string(),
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
        if out.simulated {
            "simulated-seed"
        } else {
            "live-hardware"
        },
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
    let _ = writeln!(s, "  report:  {} | {}", out.report_md, out.report_json);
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

/// Capture calibrated, sample-locked Left & Right room impulse responses directly from live
/// WASAPI Exclusive DAC + UMIK-1 (`[WASAPI Exclusive]`) in one continuous stream, saving
/// `L_mic.wav`, `R_mic.wav`, and `capture_report.json` ready for `roomfir design --timing-ref`.
pub fn run_capture(args: &CaptureArgs) -> Result<CaptureOutput, String> {
    if !args.playback_gain_db.is_finite()
        || args.playback_gain_db > 0.0
        || args.playback_gain_db < -40.0
    {
        return Err(format!(
            "invalid playback_gain_db={} (must be finite and in [-40, 0] dB)",
            args.playback_gain_db
        ));
    }
    if !args.confirm_playback {
        return Err(
            "live capture seizes the DAC in WASAPI Exclusive mode and plays full-band sweeps; \
             re-run with --confirm-playback"
                .to_string(),
        );
    }
    let left_existing = args.out_dir.join("L_mic.wav");
    let right_existing = args.out_dir.join("R_mic.wav");
    let left_legacy = args.out_dir.join("L_umik.wav");
    let right_legacy = args.out_dir.join("R_umik.wav");
    if !args.force
        && (left_existing.exists()
            || right_existing.exists()
            || left_legacy.exists()
            || right_legacy.exists())
    {
        return Err(format!(
            "capture output directory '{}' already contains L_mic.wav/R_mic.wav (or legacy L_umik.wav/R_umik.wav); \
             pass --force to overwrite or choose a new --out directory",
            args.out_dir.display()
        ));
    }
    let mut cfg = load_or_default_config(args.config_path.as_deref())?;
    if let Some(ang) = args.mic_angle_deg {
        cfg.calibration.default_mic_angle_deg = ang;
        cfg.verify.default_mic_angle_deg = ang;
    }
    if let Some(v) = args.start_hz {
        cfg.verify.sweep_start_hz = v;
    }
    if let Some(v) = args.end_hz {
        cfg.verify.sweep_end_hz = v;
    }
    if let Some(v) = args.level_dbfs {
        cfg.verify.sweep_level_dbfs = v;
    }
    if let Some(v) = args.duration_s {
        cfg.verify.sweep_duration_s = v;
    }
    let eff_start_hz = cfg.verify.sweep_start_hz;
    let eff_end_hz = cfg.verify.sweep_end_hz;
    let eff_level_dbfs = cfg.verify.sweep_level_dbfs;
    let eff_duration_s = cfg.verify.sweep_duration_s;
    args.geometry.apply_to_config(&mut cfg)?;
    cfg.validate()?;

    let dual_cal = resolve_dual_calibration(
        args.cal_direct_path.as_deref(),
        args.cal_vertical_path.as_deref(),
        None,
        &cfg,
    )?;
    let mic_angle = cfg.effective_mic_angle_deg();
    let selected_cal = dual_cal.select_for_angle(Some(mic_angle)).cloned();
    let cal_source_name = selected_cal.as_ref().map(|c| c.source_name.clone());
    let cal_content_hash = selected_cal.as_ref().map(MicCalibration::content_hash);
    if cal_source_name.is_none() {
        eprintln!(
            "warning: no microphone calibration file loaded (capture will be uncalibrated; pass --cal-direct/--cal-vertical or set [calibration] in config)"
        );
    }

    let mut hw = WasapiHardwareTransceiver::open(
        args.dac_filter.as_deref(),
        args.mic_filter.as_deref(),
        384_000,
    )?;
    let render_rate_hz = hw.render_rate_hz();
    let capture_rate_hz = hw.capture_rate_hz();
    let (dac_name, mic_probe_name) = hw.device_names();
    if let Some(cal_name) = cal_source_name.as_deref()
        && let (Some(cal_sn), Some(mic_sn)) = (
            extract_umik_serial(cal_name),
            extract_umik_serial(&mic_probe_name),
        )
        && cal_sn != mic_sn
    {
        eprintln!(
            "warning: calibration file '{cal_name}' appears to be for mic serial {cal_sn}, which does not match selected mic '{mic_probe_name}' (serial {mic_sn})"
        );
    }

    // Sweep down slightly below requested start_hz (0.75x, min 20 Hz) so deconvolved IR is
    // 100% Fresnel-free right at `start_hz` (e.g. 40 Hz)!
    let sweep_gen_start = (eff_start_hz * 0.75).max(20.0);
    let sweep_gen_end = eff_end_hz.min(0.45 * f64::from(capture_rate_hz));
    let sweep = generate_exponential_sweep(SweepConfig {
        sample_rate_hz: capture_rate_hz,
        start_hz: sweep_gen_start,
        end_hz: sweep_gen_end,
        duration_s: eff_duration_s,
        level_dbfs: eff_level_dbfs,
    })?;

    let mut sweep_render = resample_fft_exact(&sweep.samples, capture_rate_hz, render_rate_hz)?;
    let gain_lin = db_to_mag(args.playback_gain_db);
    for v in &mut sweep_render {
        *v *= gain_lin;
    }
    let zeros = vec![0.0_f64; sweep_render.len()];
    let passes: Vec<(&[f64], &[f64])> = vec![
        (sweep_render.as_slice(), zeros.as_slice()),
        (zeros.as_slice(), sweep_render.as_slice()),
    ];
    let stop = AtomicBool::new(false);
    let tail_s = 0.75;
    let gap_s = 1.0;
    let (full_cap, pass_start_s) = hw
        .play_and_capture_continuous(&passes, render_rate_hz, gap_s, &stop)?
        .ok_or_else(|| "hardware transceiver does not support continuous capture".to_string())?;
    let mic_name = full_cap.device_name.clone();
    if full_cap.discontinuities > 0 {
        return Err(format!(
            "room capture suffered {} discontinuity event(s); measurement rejected",
            full_cap.discontinuities
        ));
    }

    let cap_sr_f = f64::from(capture_rate_hz);
    let pass_dur_s = (sweep_render.len() as f64) / f64::from(render_rate_hz);
    let min_total_samples =
        ((pass_start_s[1] + pass_dur_s + tail_s - 0.15).max(0.0) * cap_sr_f).round() as usize;
    if full_cap.samples.len() < min_total_samples {
        return Err(format!(
            "room capture truncated: got {} samples ({:.2} s), expected >= {} samples ({:.2} s)",
            full_cap.samples.len(),
            (full_cap.samples.len() as f64) / cap_sr_f,
            min_total_samples,
            (min_total_samples as f64) / cap_sr_f
        ));
    }
    let inv_gain = 1.0 / gain_lin;
    let p0_end_idx =
        (((pass_start_s[1] + 0.15) * cap_sr_f).round() as usize).min(full_cap.samples.len());
    let p0_scaled: Vec<f64> = full_cap.samples[..p0_end_idx]
        .iter()
        .map(|&s| s * inv_gain)
        .collect();
    let anchor_dec = deconvolve_sweep(&p0_scaled, &sweep, tail_s)?;
    let anchor_lag = anchor_dec.lag_samples;

    let mut ch_results = Vec::with_capacity(2);
    for k in 0..2 {
        let expected_start =
            anchor_lag + (((pass_start_s[k] - pass_start_s[0]) * cap_sr_f).round() as isize);
        let pre_margin = (0.20 * cap_sr_f).round() as isize;
        let post_margin = ((pass_dur_s + tail_s + 0.20) * cap_sr_f).round() as isize;
        let s0 = (expected_start - pre_margin)
            .clamp(0, full_cap.samples.len().saturating_sub(1) as isize) as usize;
        let s1 = (expected_start + post_margin)
            .clamp((s0 + 1) as isize, full_cap.samples.len() as isize) as usize;
        let slice = &full_cap.samples[s0..s1];
        let mut peak_abs = 0.0_f64;
        let mut clipped = 0usize;
        for &v in slice {
            let a = v.abs();
            if a > peak_abs {
                peak_abs = a;
            }
            if a >= 0.9999 {
                clipped += 1;
            }
        }
        // H2: reject overloaded/clipped room captures before saving or feeding filter design.
        if clipped > 0 || peak_abs >= 0.9999 {
            return Err(format!(
                "post-capture clip guard tripped on {} channel: peak={peak_abs:.4} ({clipped} clipped samples); lower sweep level or mic gain",
                if k == 0 { "Left" } else { "Right" }
            ));
        }
        let scaled: Vec<f64> = slice.iter().map(|&v| v * inv_gain).collect();
        let dec = deconvolve_sweep(&scaled, &sweep, tail_s)?;
        let rel_lag = (s0 as isize - expected_start) + dec.lag_samples;
        ch_results.push((dec, rel_lag, peak_abs, clipped));
    }

    let (dec_l, rel_lag_l, peak_l, clip_l) = ch_results.remove(0);
    let (dec_r, rel_lag_r, peak_r, clip_r) = ch_results.remove(0);
    let lr_arrival_diff_us = ((rel_lag_l - rel_lag_r) as f64) / cap_sr_f * 1_000_000.0;

    // Build calibrated Measurement structs & apply selected 0/90-deg mic calibration in IR domain.
    let mut meas_l = Measurement {
        label: "L_mic".to_string(),
        channel: Some(Channel::Left),
        sample_rate_hz: Some(capture_rate_hz),
        ir: Some(dec_l.ir),
        ir_peak_index: Some(dec_l.ir_peak_index),
        ir_start_time_s: 0.0,
        used_timing_ref: true,
        timing_offset_s: (rel_lag_l as f64) / cap_sr_f,
        uses_embedded_cal: false,
        cal_state: CalibrationState::Uncalibrated,
        applied_cal: None,
        spl_offset_db: 0.0,
        output_name: Some(dac_name.clone()),
        input_source_name: Some(mic_name.clone()),
        active_profile_hash: None,
        mic_angle_deg: Some(mic_angle),
        position_label: Some(
            args.position_label
                .clone()
                .unwrap_or_else(|| "listening_position".to_string()),
        ),
        position_m: args.position_m,
        fr: None,
        distortion: None,
    };
    let mut meas_r = Measurement {
        label: "R_mic".to_string(),
        channel: Some(Channel::Right),
        sample_rate_hz: Some(capture_rate_hz),
        ir: Some(dec_r.ir),
        ir_peak_index: Some(dec_r.ir_peak_index),
        ir_start_time_s: 0.0,
        used_timing_ref: true,
        timing_offset_s: (rel_lag_r as f64) / cap_sr_f,
        uses_embedded_cal: false,
        cal_state: CalibrationState::Uncalibrated,
        applied_cal: None,
        spl_offset_db: 0.0,
        output_name: Some(dac_name.clone()),
        input_source_name: Some(mic_name.clone()),
        active_profile_hash: None,
        mic_angle_deg: Some(mic_angle),
        position_label: Some(
            args.position_label
                .clone()
                .unwrap_or_else(|| "listening_position".to_string()),
        ),
        position_m: args.position_m,
        fr: None,
        distortion: None,
    };
    if let Some(ref cal) = selected_cal {
        let _ = meas_l.apply_calibration(cal, false)?;
        let _ = meas_r.apply_calibration(cal, false)?;
    }

    // Shift the later-arriving channel's WAV by exact integer `rel_lag_l - rel_lag_r` samples so
    // both saved mono WAVs share the EXACT same sample-locked timing origin for `design --timing-ref`!
    let mut ir_l = meas_l.ir.clone().unwrap();
    let mut ir_r = meas_r.ir.clone().unwrap();
    let delta_samples = rel_lag_l - rel_lag_r;
    if delta_samples > 0 {
        let pad = (delta_samples as usize).min(4_096);
        let mut shifted = vec![0.0_f64; pad + ir_l.len()];
        shifted[pad..].copy_from_slice(&ir_l);
        ir_l = shifted;
        ir_r.resize(ir_l.len(), 0.0);
    } else if delta_samples < 0 {
        let pad = ((-delta_samples) as usize).min(4_096);
        let mut shifted = vec![0.0_f64; pad + ir_r.len()];
        shifted[pad..].copy_from_slice(&ir_r);
        ir_r = shifted;
        ir_l.resize(ir_r.len(), 0.0);
    }

    fs::create_dir_all(&args.out_dir).map_err(|e| {
        format!(
            "failed to create capture dir '{}': {e}",
            args.out_dir.display()
        )
    })?;
    let left_wav = args.out_dir.join("L_mic.wav");
    let right_wav = args.out_dir.join("R_mic.wav");
    let report_path = args.out_dir.join("capture_report.json");

    // Stage WAVs + inspection + report in a sibling temp directory before publishing so any
    // inspection or write failure leaves any previous capture & capture_report.json untouched.
    let stage_dir = args.out_dir.join(
        format!(
            ".capture_staging_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        )
        .replace(['(', ')', ' '], "_"),
    );
    fs::create_dir_all(&stage_dir).map_err(|e| {
        format!(
            "failed to create capture staging dir '{}': {e}",
            stage_dir.display()
        )
    })?;
    let stage_left = stage_dir.join("L_mic.wav");
    let stage_right = stage_dir.join("R_mic.wav");
    let stage_report = stage_dir.join("capture_report.json");

    let staged_output: Result<CaptureOutput, String> = (|| {
        write_mono_f32_wav(&stage_left, capture_rate_hz, &ir_l)?;
        write_mono_f32_wav(&stage_right, capture_rate_hz, &ir_r)?;

        // Inspect the freshly captured & calibrated measurement set (with timing_ref = true).
        let set = load_input_paths(
            &[stage_left.clone(), stage_right.clone()],
            None,
            false,
            true,
        )?;
        let insp = inspect_measurement_set(&set, &cfg)?;
        let delay_source = match insp.alignment.delay_source {
            DelaySource::TimingReference => "timing_reference",
            DelaySource::UserOverride => "user_override",
            DelaySource::UnreferencedSkipped => "unreferenced_skipped",
        }
        .to_string();
        let inspect = InspectOutput {
            inputs: vec![
                left_wav.display().to_string(),
                right_wav.display().to_string(),
            ],
            lr_level_mismatch_db: insp.alignment.lr_level_mismatch_db,
            headroom_shift_db: insp.alignment.headroom_shift_db,
            delay_source,
            left_delay_us: insp.alignment.left_delay_s * 1e6,
            right_delay_us: insp.alignment.right_delay_s * 1e6,
            detected_crossover_hz: insp.detected_crossover_hz,
            detected_crossover_gd_ms: insp.detected_crossover_gd_ms,
            left: summarize_channel(&insp.left),
            right: summarize_channel(&insp.right),
        };

        let abs_out = fs::canonicalize(&args.out_dir).unwrap_or_else(|_| args.out_dir.clone());
        let output = CaptureOutput {
            out_dir: abs_out.display().to_string(),
            left_wav: left_wav.display().to_string(),
            right_wav: right_wav.display().to_string(),
            dac_name,
            mic_name,
            render_rate_hz,
            capture_rate_hz,
            mic_angle_deg: mic_angle,
            position_label: args
                .position_label
                .clone()
                .unwrap_or_else(|| "listening_position".to_string()),
            position_m: args.position_m,
            cal_source_name,
            cal_content_hash,
            sweep_start_hz: eff_start_hz,
            sweep_end_hz: eff_end_hz,
            sweep_level_dbfs: eff_level_dbfs,
            capture_peak_dbfs_left: 20.0 * peak_l.max(1e-15).log10(),
            capture_peak_dbfs_right: 20.0 * peak_r.max(1e-15).log10(),
            capture_clipped_samples: clip_l + clip_r,
            snr_db_left: dec_l.distortion.snr_db,
            snr_db_right: dec_r.distortion.snr_db,
            lr_arrival_diff_us,
            inspect,
        };
        let meta_json = serde_json::to_string_pretty(&output)
            .map_err(|e| format!("failed to serialize capture_report.json: {e}"))?;
        {
            use std::io::Write as _;
            let mut rf = fs::File::create(&stage_report)
                .map_err(|e| format!("failed to create staged capture_report.json: {e}"))?;
            rf.write_all(meta_json.as_bytes())
                .map_err(|e| format!("failed to write staged capture_report.json: {e}"))?;
            rf.sync_all()
                .map_err(|e| format!("failed to fsync staged capture_report.json: {e}"))?;
        }
        Ok(output)
    })();

    let output = match staged_output {
        Ok(o) => o,
        Err(e) => {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(e);
        }
    };
    let rename_res = fs::rename(&stage_left, &left_wav)
        .and_then(|()| fs::rename(&stage_right, &right_wav))
        .and_then(|()| fs::rename(&stage_report, &report_path));
    let _ = fs::remove_dir_all(&stage_dir);
    rename_res.map_err(|e| format!("failed to publish staged capture artifacts: {e}"))?;
    Ok(output)
}

/// Extract a 7-digit UMIK serial number token from a calibration filename or device name (BUG-4).
pub(crate) fn extract_umik_serial(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i - start == 7 {
                return Some(&s[start..i]);
            }
        } else {
            i += 1;
        }
    }
    None
}

pub fn format_capture_human(out: &CaptureOutput) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "roomfir capture -> {}", out.out_dir);
    let _ = writeln!(
        s,
        "  DAC: '{}' ({} Hz) | Mic: '{}' ({} Hz, {:.0} deg, cal={})",
        out.dac_name,
        out.render_rate_hz,
        out.mic_name,
        out.capture_rate_hz,
        out.mic_angle_deg,
        out.cal_source_name.as_deref().unwrap_or("none")
    );
    let _ = writeln!(
        s,
        "  sweep: {:.0}-{:.0} Hz @ {:.1} dBFS | cap peak: L={:.1} dBFS, R={:.1} dBFS (overs={})",
        out.sweep_start_hz,
        out.sweep_end_hz,
        out.sweep_level_dbfs,
        out.capture_peak_dbfs_left,
        out.capture_peak_dbfs_right,
        out.capture_clipped_samples
    );
    let _ = writeln!(
        s,
        "  SNR: L={:.1} dB, R={:.1} dB | sample-locked L-R arrival: {:+.1} us",
        out.snr_db_left, out.snr_db_right, out.lr_arrival_diff_us
    );
    let _ = writeln!(s, "  saved: {} | {}", out.left_wav, out.right_wav);
    let _ = write!(s, "{}", format_inspect_human(&out.inspect));
    s
}

fn write_mono_f32_wav(path: &Path, sample_rate_hz: u32, samples: &[f64]) -> Result<(), String> {
    use std::io::Write as _;
    let data_bytes = (samples.len() * 4) as u32;
    let riff_size = 4 + 24 + 8 + data_bytes;
    let mut f = fs::File::create(path)
        .map_err(|e| format!("failed to create '{}': {e}", path.display()))?;
    let write_err = |e: std::io::Error| format!("failed writing '{}': {e}", path.display());
    f.write_all(b"RIFF").map_err(write_err)?;
    f.write_all(&riff_size.to_le_bytes()).map_err(write_err)?;
    f.write_all(b"WAVE").map_err(write_err)?;
    f.write_all(b"fmt ").map_err(write_err)?;
    f.write_all(&16u32.to_le_bytes()).map_err(write_err)?;
    f.write_all(&3u16.to_le_bytes()).map_err(write_err)?; // IEEE float
    f.write_all(&1u16.to_le_bytes()).map_err(write_err)?; // mono
    f.write_all(&sample_rate_hz.to_le_bytes())
        .map_err(write_err)?;
    f.write_all(&(sample_rate_hz * 4).to_le_bytes())
        .map_err(write_err)?;
    f.write_all(&4u16.to_le_bytes()).map_err(write_err)?;
    f.write_all(&32u16.to_le_bytes()).map_err(write_err)?;
    f.write_all(b"data").map_err(write_err)?;
    f.write_all(&data_bytes.to_le_bytes()).map_err(write_err)?;
    for &s in samples {
        f.write_all(&(s as f32).to_le_bytes()).map_err(write_err)?;
    }
    f.sync_all().map_err(write_err)?;
    Ok(())
}

/// Run a recursive self-improving closed-loop experiment (`roomfir optimize`):
/// iteratively designs, measures (live WASAPI DAC + UMIK-1 or simulated seed room), refines
/// residual magnitude & 3-way/2-way crossover excess phase, exports the strictly best filter
/// bundle (`ap.room_profile/1`), and writes `experiment_report.md` + `verify_report.md`!
pub fn run_optimize(args: &OptimizeArgs) -> Result<OptimizeOutput, String> {
    if !args.simulate_seed && !args.confirm_playback {
        return Err(
            "live closed-loop optimization seizes the DAC in WASAPI Exclusive mode and plays sweeps; \
             re-run with --confirm-playback (or --simulate-seed for hardware-free simulation)"
                .to_string(),
        );
    }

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
    if let Some(irb) = args.inter_resonance_bump_db {
        cfg.target.inter_resonance_bump_db = irb;
    }
    if let Some(cmin) = args.corr_min_hz {
        cfg.design.corr_min_hz = cmin;
    }
    if let Some(xo_en) = args.crossover_phase_linearize {
        cfg.design.crossover_phase_linearize = xo_en;
    }
    if let Some(xo_hz) = args.crossover_hz_override {
        cfg.design.crossover_hz_override = Some(xo_hz);
    }
    if let Some(ang) = args.mic_angle_deg {
        cfg.calibration.default_mic_angle_deg = ang;
        cfg.verify.default_mic_angle_deg = ang;
    }
    if let Some(f0) = args.sweep_start_hz {
        cfg.verify.sweep_start_hz = f0;
    }
    if let Some(lvl) = args.sweep_level_dbfs {
        cfg.verify.sweep_level_dbfs = lvl;
    }
    if let Some(dur) = args.sweep_duration_s {
        cfg.verify.sweep_duration_s = dur;
    }
    args.geometry.apply_to_config(&mut cfg)?;
    cfg.validate()?;

    let opt_cfg = OptimizeConfig {
        max_iterations: args.max_iterations,
        mag_damping: args.mag_damping,
        phase_damping: args.phase_damping,
        ..OptimizeConfig::default()
    };
    opt_cfg.validate()?;

    // Seed inputs: apply configured dual mic calibration to uncalibrated seeds (matching `design`).
    let seed_set = load_inputs_with_dual_cal(
        &args.seed_inputs,
        None,
        args.cal_direct_path.as_deref(),
        args.cal_vertical_path.as_deref(),
        &cfg,
        false,
        args.timing_ref,
    )?;
    let dual_cal = resolve_dual_calibration(
        args.cal_direct_path.as_deref(),
        args.cal_vertical_path.as_deref(),
        None,
        &cfg,
    )?;

    let playback_tier = if args.through_player {
        PlaybackTier::TierBFullPlayerPipeline
    } else {
        PlaybackTier::TierAFilterIsolation
    };
    let sess_cfg = SessionConfig {
        verify: cfg.verify.clone(),
        mic_angle_deg: cfg.effective_mic_angle_deg(),
        position_label: "listening_position".to_string(),
        position_m: cfg.geometry.as_ref().map(|g| g.listener_m),
        campaign_pass_offset: 0,
        campaign_total_passes: None,
        active_profile_hash: None,
        playback_gain_db: args.playback_gain_db,
        tail_s: 0.75,
        playback_tier,
        reject_clipped_capture: true,
    };
    let stop = AtomicBool::new(false);

    let exp = if args.simulate_seed {
        let l_meas = seed_set.left.first().ok_or_else(|| {
            "seed measurements contain no Left channel for --simulate-seed".to_string()
        })?;
        let r_meas = seed_set.right.first().ok_or_else(|| {
            "seed measurements contain no Right channel for --simulate-seed".to_string()
        })?;
        let ir_l = l_meas
            .ir
            .clone()
            .ok_or_else(|| "simulated optimize requires time-domain IR on Left seed".to_string())?;
        let ir_r = r_meas.ir.clone().ok_or_else(|| {
            "simulated optimize requires time-domain IR on Right seed".to_string()
        })?;
        let sr = l_meas
            .sample_rate_hz
            .or(r_meas.sample_rate_hz)
            .unwrap_or(48_000);
        let mut sim = SimulatedRoomTransceiver::new(sr, ir_l, ir_r).with_auto_scale_sim(true);
        run_recursive_optimization(
            &seed_set,
            &mut sim,
            384_000,
            &DualMicCalibration::default(),
            &cfg,
            &opt_cfg,
            &sess_cfg,
            &stop,
        )?
    } else {
        let mut hw = WasapiHardwareTransceiver::open(
            args.dac_filter.as_deref(),
            args.mic_filter.as_deref(),
            384_000,
        )?;
        let render_rate_hz = hw.render_rate_hz();
        ensure_render_rate_is_8fs(render_rate_hz)?;
        run_recursive_optimization(
            &seed_set,
            &mut hw,
            render_rate_hz,
            &dual_cal,
            &cfg,
            &opt_cfg,
            &sess_cfg,
            &stop,
        )?
    };

    let source_label = args
        .seed_inputs
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    if args.guard_existing_dir {
        guard_non_roomfir_file(
            &args.out_dir,
            "verify_report.md",
            "roomfir Acoustic Self-Verification Report",
        )?;
        guard_non_roomfir_file(
            &args.out_dir,
            "experiment_report.md",
            "Recursive Self-Improving",
        )?;
    }
    let seed_files = compute_seed_provenance(&args.seed_inputs)?;
    let (_manifest, _peak_exp, paths, published) = export_room_profile_with_seeds(
        &args.out_dir,
        &source_label,
        &seed_files,
        &exp.best_design,
        &cfg,
        args.wav_format,
        ExportOptions {
            allow_fail: args.allow_fail,
            guard_existing_dir: args.guard_existing_dir,
        },
    )?;

    let (verify_report_md, exp_report_md, exp_log_json) = if published {
        let verify_paths =
            export_acoustic_verification_report(&args.out_dir, &exp.best_verify_report)?;
        let exp_paths = export_experiment_report(&args.out_dir, &exp)?;
        (
            verify_paths.report_md.display().to_string(),
            exp_paths.report_md.display().to_string(),
            exp_paths.log_json.display().to_string(),
        )
    } else {
        (String::new(), String::new(), String::new())
    };
    let abs_dir = fs::canonicalize(&paths.dir).unwrap_or_else(|_| paths.dir.clone());

    Ok(OptimizeOutput {
        published,
        profile_dir: abs_dir.display().to_string(),
        wav_352800: paths.wav_352800.display().to_string(),
        wav_384000: paths.wav_384000.display().to_string(),
        experiment_report_md: exp_report_md,
        experiment_log_json: exp_log_json,
        verify_report_md,
        simulated: args.simulate_seed,
        experiment: exp.log_summary(),
        best_verify_report: exp.best_verify_report,
    })
}

pub fn format_optimize_human(out: &OptimizeOutput) -> String {
    let mut s = String::new();
    let mode = if out.simulated {
        "SIMULATED"
    } else {
        "LIVE HARDWARE"
    };
    let _ = writeln!(
        s,
        "roomfir recursive self-improving experiment [{mode}] -> {} (published={})",
        out.profile_dir, out.published
    );
    let _ = writeln!(
        s,
        "  best iteration: {} / {} | 352.8k WAV: {} | 384k WAV: {}",
        out.experiment.best_iteration,
        out.experiment.iterations.len().saturating_sub(1),
        out.wav_352800,
        out.wav_384000
    );
    for it in &out.experiment.iterations {
        let star = if it.iteration == out.experiment.best_iteration {
            " <-- BEST"
        } else {
            ""
        };
        let _ = writeln!(
            s,
            "  iter {}: score={:.3} | mag RMS L/R={:.2}/{:.2} dB | inter-res L/R={:.2}/{:.2} dB | LR={:.2} dB | XO GD L/R={:.3}/{:.3} ms | T3={:.2} dB | T4={:.1} dB | G_c={:.2} dB{}",
            it.iteration,
            it.score,
            it.mag_rms_err_l_db,
            it.mag_rms_err_r_db,
            it.inter_res_err_l_db.unwrap_or(0.0),
            it.inter_res_err_r_db.unwrap_or(0.0),
            it.lr_match_rms_db,
            it.xo_excess_gd_l_ms,
            it.xo_excess_gd_r_ms,
            it.t3_delta_rms_db,
            it.t4_prering_db,
            it.max_boost_db,
            star
        );
    }
    let _ = writeln!(
        s,
        "  reports: {} | {}",
        out.experiment_report_md, out.verify_report_md
    );
    s
}

pub fn run_devices() -> Result<DevicesOutput, String> {
    let live_audio_supported = cfg!(windows);
    let (render_dacs, render_error) = if live_audio_supported {
        match list_render_devices() {
            Ok(v) => (v, None),
            Err(e) => (Vec::new(), Some(e)),
        }
    } else {
        (
            Vec::new(),
            Some(
                "live WASAPI playback is Windows-only; offline analysis, design, crossover simulation, and MCP work on all platforms"
                    .to_string(),
            ),
        )
    };
    let (capture_mics, capture_error) = if live_audio_supported {
        match list_capture_devices() {
            Ok(v) => (v, None),
            Err(e) => (Vec::new(), Some(e)),
        }
    } else {
        (
            Vec::new(),
            Some("live WASAPI microphone capture is Windows-only".to_string()),
        )
    };
    let player_cfg = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("audiophile-player").join("config.toml"))
        .filter(|p| p.is_file());
    let player_config_toml = player_cfg.as_ref().and_then(|p| fs::read_to_string(p).ok());
    Ok(DevicesOutput {
        live_audio_supported,
        render_dacs,
        render_error,
        capture_mics,
        capture_error,
        player_config_path: player_cfg.map(|p| p.display().to_string()),
        player_config_toml,
    })
}

pub fn format_devices_human(out: &DevicesOutput) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "roomfir audio hardware & player configuration");
    if !out.live_audio_supported {
        let _ = writeln!(
            s,
            "  Live audio: unsupported on this OS (Windows-only). Offline inspect/design/verify/xo/MCP are available."
        );
    }
    let _ = writeln!(s, "  WASAPI Exclusive DACs ({}):", out.render_dacs.len());
    for d in &out.render_dacs {
        let _ = writeln!(s, "    - {d}");
    }
    if let Some(ref e) = out.render_error {
        let _ = writeln!(s, "    error: {e}");
    }
    let _ = writeln!(s, "  WASAPI Capture Mics ({}):", out.capture_mics.len());
    for m in &out.capture_mics {
        let _ = writeln!(s, "    - {m}");
    }
    if let Some(ref e) = out.capture_error {
        let _ = writeln!(s, "    error: {e}");
    }
    if let Some(ref p) = out.player_config_path {
        let _ = writeln!(s, "  audiophile-player config: {p}");
    }
    s
}

/// Generate a complete Markdown Speakers & Room Report (`speakers_room_report.md`,
/// `speakers_room_report.json`, and 5 publication-grade SVG charts under `charts/`).
pub fn run_room_report(args: &RoomReportArgs) -> Result<RoomReportData, String> {
    if !args.offline && !args.simulate_seed && !args.confirm_playback {
        return Err(
            "live room report seizes the DAC in WASAPI Exclusive mode and plays 6 calibrated sweeps; \
             re-run with --confirm-playback, or use --simulate-seed (hardware-free simulation) or --offline (from existing profile + seed)"
                .to_string(),
        );
    }

    let manifest = load_room_profile_manifest(&args.profile_dir)?;
    // Preserve the profile's exact design & target settings (e.g. max_boost_db, inter_resonance_bump_db,
    // crossover_phase_linearize) while merging [calibration] and [verify] from any external --config!
    let mut cfg = manifest.config.clone();
    if let Some(p) = args.config_path.as_deref() {
        let ext = RoomfirConfig::load(p)?;
        cfg.calibration = ext.calibration;
        cfg.verify = ext.verify;
        if ext.geometry.is_some() {
            cfg.geometry = ext.geometry;
        }
    }
    args.geometry.apply_to_config(&mut cfg)?;
    if let Some(ang) = args.mic_angle_deg {
        cfg.calibration.default_mic_angle_deg = ang;
        cfg.verify.default_mic_angle_deg = ang;
    }
    if let Some(f0) = args.sweep_start_hz {
        cfg.verify.sweep_start_hz = f0;
    }
    if let Some(lvl) = args.sweep_level_dbfs {
        cfg.verify.sweep_level_dbfs = lvl;
    }
    if let Some(dur) = args.sweep_duration_s {
        cfg.verify.sweep_duration_s = dur;
    }
    cfg.validate()?;

    let wav_384_path = args.profile_dir.join(&manifest.filter_384000.file);
    let wav_352_path = args.profile_dir.join(&manifest.filter_352800.file);
    let (wav_path, expected_hash) = if wav_384_path.is_file() {
        (wav_384_path, manifest.filter_384000.content_hash.clone())
    } else if wav_352_path.is_file() {
        (wav_352_path, manifest.filter_352800.content_hash.clone())
    } else {
        return Err(format!(
            "profile '{}' missing FIR WAV '{}' (and '{}')",
            args.profile_dir.display(),
            manifest.filter_384000.file,
            manifest.filter_352800.file
        ));
    };
    let wav = load_stereo_wav(&wav_path)?;
    let actual_hash = stereo_ir_fingerprint(wav.sample_rate_hz, &wav.left, &wav.right);
    if actual_hash != expected_hash {
        return Err(format!(
            "FIR WAV '{}' hash mismatch vs profile.yaml (actual={actual_hash}, manifest={expected_hash})",
            wav_path.display()
        ));
    }

    let seed_paths = resolve_verified_seed_paths(&args.seed_inputs, &manifest)?;
    let inferred_timing_ref =
        args.timing_ref || manifest.criteria.c6_delay_source == "timing_reference";
    let seed_set = load_inputs_with_dual_cal(
        &seed_paths,
        None,
        args.cal_direct_path.as_deref(),
        args.cal_vertical_path.as_deref(),
        &cfg,
        false,
        inferred_timing_ref,
    )?;
    let inspection = inspect_measurement_set(&seed_set, &cfg)?;

    let dual_cal = resolve_dual_calibration(
        args.cal_direct_path.as_deref(),
        args.cal_vertical_path.as_deref(),
        None,
        &cfg,
    )?;
    let mic_angle = cfg.effective_mic_angle_deg();
    let cal_name = dual_cal
        .select_for_angle(Some(mic_angle))
        .map(|c| c.source_name.clone());

    let (session_opt, verify_opt) = if args.offline {
        (None, None)
    } else {
        let reference = AcousticReference::from_inspection_and_fir(
            &inspection,
            &wav.left,
            &wav.right,
            wav.sample_rate_hz,
            &cfg,
            Some(expected_hash.clone()),
        )?;
        let playback_tier = if args.through_player {
            PlaybackTier::TierBFullPlayerPipeline
        } else {
            PlaybackTier::TierAFilterIsolation
        };
        let sess_cfg = SessionConfig {
            verify: cfg.verify.clone(),
            mic_angle_deg: mic_angle,
            position_label: args
                .position_label
                .clone()
                .unwrap_or_else(|| "listening_position".to_string()),
            position_m: args
                .position_m
                .or_else(|| cfg.geometry.as_ref().map(|g| g.listener_m)),
            campaign_pass_offset: 0,
            campaign_total_passes: None,
            active_profile_hash: Some(expected_hash.clone()),
            playback_gain_db: args.playback_gain_db,
            tail_s: 0.75,
            playback_tier,
            reject_clipped_capture: true,
        };
        let stop = AtomicBool::new(false);
        let session = if args.simulate_seed {
            let l_meas = seed_set.left.first().ok_or_else(|| {
                "seed measurements contain no Left channel for --simulate-seed".to_string()
            })?;
            let r_meas = seed_set.right.first().ok_or_else(|| {
                "seed measurements contain no Right channel for --simulate-seed".to_string()
            })?;
            let ir_l = l_meas.ir.clone().ok_or_else(|| {
                "simulated room-report requires time-domain IR on Left seed".to_string()
            })?;
            let ir_r = r_meas.ir.clone().ok_or_else(|| {
                "simulated room-report requires time-domain IR on Right seed".to_string()
            })?;
            let sr = l_meas
                .sample_rate_hz
                .or(r_meas.sample_rate_hz)
                .unwrap_or(48_000);
            let mut sim = SimulatedRoomTransceiver::new(sr, ir_l, ir_r).with_auto_scale_sim(true);
            run_verification_session(
                &mut sim,
                &wav.left,
                &wav.right,
                wav.sample_rate_hz,
                &DualMicCalibration::default(),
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
            ensure_render_rate_matches_fir(render_rate, wav.sample_rate_hz)?;
            run_verification_session(
                &mut hw,
                &wav.left,
                &wav.right,
                wav.sample_rate_hz,
                &dual_cal,
                &sess_cfg,
                &stop,
            )?
        };
        let vrep = evaluate_acoustic_verification(&session, &reference, &cfg)?;
        (Some(session), Some(vrep))
    };

    // Load sibling experiment_log.json if present (e.g. produced by `roomfir optimize`).
    let exp_summary = fs::read_to_string(args.profile_dir.join("experiment_log.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<ExperimentLogSummary>(&s).ok());

    let out_dir = args
        .out_dir
        .clone()
        .unwrap_or_else(|| default_report_dir(&args.profile_dir));
    if args.guard_existing_dir {
        guard_non_roomfir_file(
            &out_dir,
            "speakers_room_report.md",
            "## 1. Detected Speaker Topology",
        )?;
    }
    let title = args
        .title
        .clone()
        .unwrap_or_else(|| "Speakers & Room Acoustic Report".to_string());

    generate_room_report(
        &out_dir,
        &RoomReportInput {
            title,
            inspection: &inspection,
            fir_left_8fs: &wav.left,
            fir_right_8fs: &wav.right,
            fir_sample_rate_hz: wav.sample_rate_hz,
            max_boost_cap_db: cfg.design.max_boost_db,
            session: session_opt.as_ref(),
            seed_left: seed_set.left.first(),
            seed_right: seed_set.right.first(),
            verify_report: verify_opt.as_ref(),
            experiment_summary: exp_summary.as_ref(),
            geometry: cfg.geometry.as_ref(),
            mic_angle_deg: mic_angle,
            cal_source_name: cal_name,
        },
    )
}

pub fn format_room_report_human(r: &RoomReportData) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "roomfir speakers & room report generated -> {}",
        r.markdown_path
    );
    let _ = writeln!(
        s,
        "  DAC: '{}' | Mic: '{}' ({:.0} deg, cal={})",
        r.dac_name,
        r.mic_name,
        r.mic_angle_deg,
        r.cal_source_name.as_deref().unwrap_or("none")
    );
    let _ = writeln!(
        s,
        "  multi-method room resonances: L={}, R={} | dampened frequencies: {}",
        r.left_resonances.len(),
        r.right_resonances.len(),
        r.dampened_frequencies.len()
    );
    let _ = writeln!(
        s,
        "  charts: {}, {}, {}, {}, {}",
        r.charts.speakers_response_svg,
        r.charts.correction_dampening_svg,
        r.charts.distortion_h2_h3_svg,
        r.charts.room_waterfall_svg,
        r.charts.crossover_phase_gd_svg
    );
    let _ = writeln!(s, "  json: {}", r.json_path);
    s
}

pub fn run_agent_guide() -> AgentGuideOutput {
    let md = r#"# RoomFIR + Audiophile Player AI-Agent Playbook

`roomfir` exports both a rich self-documenting CLI (`roomfir <cmd> --help`) and a full JSON-RPC 2.0 MCP stdio server (`roomfir mcp`) backed by `audiophile_player`'s hardware WASAPI Exclusive (`audiophile-player-output-win`), calibrated UMIK capture (`audiophile-player-capture`), and 8fS UPOLS/AudioPipeline (`audiophile-player-dsp`) crates.

## 1. Recommended End-to-End AI Agent Workflow

0. **Create a config once** (works for `cargo install roomfir` users, no repo checkout needed):
   - CLI: `roomfir config-init --out roomfir.toml`
1. **Discover hardware & current player state:**
   - CLI: `roomfir devices --json`
   - MCP tool: `list_audio_devices`
2. **Capture or inspect room measurements (vertical 90° mic at listening position):**
   - Live capture: `roomfir capture --config roomfir.toml --dac "Gungnir" --mic "UMIK-1" --mic-angle 90 --start-hz 18 --level-dbfs -10 --confirm-playback`
   - MCP tool: `capture_room` / `inspect_measurements`
   - Inspects per-channel **3-way vs 2-way topology**, **dual `< 100 Hz` resonances + sub-50 Hz mode**, **CSD slow decay ridges**, and **H2/H3 distortion**.
3. **Design or recursively optimize paired 352.8 kHz / 384 kHz FIR filters:**
   - One-shot: `roomfir design <L.wav> <R.wav> --timing-ref --crossover-phase --inter-resonance-bump 2.5 --out filters` (MCP: `design_filters`)
   - Recursive closed-loop self-improvement: `roomfir optimize --seed <L.wav> <R.wav> --timing-ref --config roomfir.toml --dac "Gungnir" --mic "UMIK-1" --inter-resonance-bump 2.5 --crossover-phase --through-player --confirm-playback` (MCP: `optimize_room`)
4. **Verify DSP & closed-loop acoustics:**
   - Filter DSP audit: `roomfir verify filters/ir_384000.f64.wav` (MCP: `verify_filter`)
   - 6-pass closed-loop T1–T9 / C8 / C9 audit: `roomfir verify-acoustic --profile filters --through-player --confirm-playback` (MCP: `verify_acoustic`)
5. **Generate the complete Markdown Speakers & Room Report with SVG charts:**
   - Live: `roomfir room-report --profile filters --config roomfir.toml --dac "Gungnir" --mic "UMIK-1" --mic-angle 90 --through-player --confirm-playback`
   - Offline / Simulated: pass `--offline` or `--simulate-seed`
   - MCP tool: `generate_room_report`
   - Outputs `speakers_room_report.md`, `speakers_room_report.json`, and 5 vector SVG charts under `charts/`:
     - `speakers_response.svg` (final L/R corrected vs raw response + target + crossover markers)
     - `correction_and_dampening.svg` (FIR correction + dampened room modes + inter-resonance lift)
     - `distortion_h2_h3.svg` (2nd harmonic H2, 3rd harmonic H3, THD & noise floor)
     - `room_waterfall.svg` (3D isometric 20–500 Hz × 0–350 ms CSD room waterfall)
     - `crossover_phase_gd.svg` (3-way / 2-way crossover excess group delay before vs after)

6. **Plan multi-position spatial campaigns & verify passive acoustic panel placements:**
   - Guided measurement positions: `roomfir plan-measurements --config roomfir.toml --goal spatial-average` (MCP: `plan_measurements`)
   - Plan passive absorber / bass-trap spot trials: `roomfir panel-experiment-plan --seed <L.wav> <R.wav> --state panel_exp.json` (MCP: `panel_experiment_plan`)
   - Record & rank measured panel placements empirically: `roomfir panel-experiment-record --state panel_exp.json --candidate <id> --baseline <L.wav> <R.wav> --candidate-inputs <L2.wav> <R2.wav>` (MCP: `panel_experiment_record`)

## 2. Customizing Reports for Any User Request

Every `generate_room_report` / `roomfir room-report` invocation emits **both** a ready-to-read Markdown report (`speakers_room_report.md`) **and** a complete structured JSON file (`speakers_room_report.json`) containing:
- `left_topology` / `right_topology` (3-way vs 2-way crossover frequencies & excess GD)
- `left_resonances` / `right_resonances` (cross-validated across `magnitude_prominence`, `csd_slow_decay`, `excess_group_delay`, and `harmonic_excitation`)
- `dampened_frequencies` (exact frequencies cut by the FIR filter, cut depth dB, measured acoustic reduction dB, decay improvement dB)
- `distortion_left` / `distortion_right` (broadband + peak H2, H3, THD)
- `waterfall_left` / `waterfall_right` (EDT, T20, raw vs corrected CSD decay ridges)
- `charts` (paths to all 5 SVG plots ready to embed in custom Markdown!)

An AI agent can either deliver `speakers_room_report.md` directly or read `speakers_room_report.json` to synthesize a custom Markdown report (e.g. executive summary, DIY crossover tuning advice, acoustic room-treatment plan, or before/after comparison) while embedding the generated SVG charts.

## 3. Hardware Safety Contract

- Live WASAPI Exclusive playback (`capture_room`, `verify_acoustic`, `optimize_room`, live `generate_room_report`) ALWAYS requires explicit `confirm_playback: true` (`--confirm-playback`).
- All filter designs enforce strict C3 boost caps (`G_c <= max_boost_db`), C4 non-minimum-phase null guards, C5 pre-ringing limits, and exact `0.0000 dB` ultrasonic unity (C7).
- Use `simulate_seed: true` or `offline: true` whenever testing without live audio hardware.

## 4. Passive Crossover Development Projects (`roomfir xo` / `xo_*` MCP tools)

- Read `roomfir://xo/playbook` and `roomfir://xo/language-reference` (plus `roomfir://xo/schema/{project,state,measurement}`) before starting a crossover project.
- Use `xo_repo_init` + `xo_project_init` to create an immutable per-side state project, `xo_session_start` + `xo_measurement_plan` for bench discipline (naked control sweep first, D4; hardcoded >= 800 Hz tweeter floor, D11; mandatory sum + reverse-null for phase without timing ref, D1).
- Import REW measurements via `xo_measurement_list_source` + `xo_measurement_import`, evaluate with `xo_null_test` / `xo_crossover_evaluate` / `xo_iteration_verdict`, and track persistent issues via `xo_problems` and `xo_suggest_next`.
- Use the `crossover_iteration_step` prompt to inject live project status, top open problems, and the next playbook step.
"#;
    let mut mcp_tools: Vec<String> = vec![
        "list_audio_devices".into(),
        "inspect_measurements".into(),
        "capture_room".into(),
        "design_filters".into(),
        "optimize_room".into(),
        "verify_filter".into(),
        "verify_acoustic".into(),
        "generate_room_report".into(),
        "plan_measurements".into(),
        "panel_experiment_plan".into(),
        "panel_experiment_record".into(),
        "default_config".into(),
        "agent_guide".into(),
    ];
    mcp_tools.extend(
        crate::mcp_xo::XO_MCP_TOOL_NAMES
            .iter()
            .map(|s| (*s).to_string()),
    );
    AgentGuideOutput {
        version: env!("CARGO_PKG_VERSION").to_string(),
        mcp_command: "roomfir mcp".to_string(),
        markdown_guide: md.to_string(),
        cli_commands: vec![
            "devices".into(),
            "capture".into(),
            "inspect".into(),
            "design".into(),
            "optimize".into(),
            "verify".into(),
            "verify-acoustic".into(),
            "room-report".into(),
            "plan-measurements".into(),
            "panel-experiment-plan".into(),
            "panel-experiment-record".into(),
            "config-init".into(),
            "agent-guide".into(),
            "mcp".into(),
            "xo".into(),
        ],
        mcp_tools,
    }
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
        lf_corner_source: ch.bass.lf_corner_source,
        primary_bass_resonance_hz: ch.bass.primary_resonance.map(|r| r.freq_hz),
        primary_bass_prominence_db: ch.bass.primary_resonance.map(|r| r.prominence_db),
        primary_bass_q: ch.bass.primary_resonance.map(|r| r.q_factor),
        sub_100_resonances: ch.bass.sub_100_resonances.clone(),
        sub_50_resonance: ch.bass.sub_50_resonance,
        sub_100_pair: ch.bass.sub_100_pair,
        topology: ch.phase.as_ref().map(|p| p.topology.clone()),
        detected_crossover_hz: ch.phase.as_ref().and_then(|p| p.detected_crossover_hz),
        crossover_excess_gd_ms: ch.phase.as_ref().and_then(|p| p.crossover_excess_gd_ms),
        crossover_phase_span_deg: ch.phase.as_ref().and_then(|p| p.crossover_phase_span_deg),
        detected_low_mid_crossover_hz: ch
            .phase
            .as_ref()
            .and_then(|p| p.detected_low_mid_crossover_hz),
        low_mid_crossover_gd_ms: ch.phase.as_ref().and_then(|p| p.low_mid_crossover_gd_ms),
        bass_excess_gd_peak_ms: ch.phase.as_ref().map(|p| p.bass_excess_gd_peak_ms),
        top_decay_peaks_hz: ch
            .decay
            .as_ref()
            .map(|d| {
                d.peaks
                    .iter()
                    .take(5)
                    .map(|p| (p.freq_hz * 10.0).round() / 10.0)
                    .collect()
            })
            .unwrap_or_default(),
        top_harmonic_peaks_hz: ch
            .harmonics
            .as_ref()
            .map(|h| {
                h.peaks
                    .iter()
                    .take(5)
                    .map(|p| (p.freq_hz * 10.0).round() / 10.0)
                    .collect()
            })
            .unwrap_or_default(),
        guarded_null_bins,
    }
}

/// Parameters for generating a structured multi-position measurement plan (`plan-measurements`).
#[derive(Debug, Clone)]
pub struct PlanMeasurementsArgs {
    pub config_path: Option<PathBuf>,
    pub geometry: GeometryOverride,
    pub goal: MeasurementPlanGoal,
    pub flagged_null_hz: Vec<f64>,
}

/// Build a physics-grounded [`MeasurementPlan`] for AI-in-the-loop multi-position room sweeps.
pub fn run_plan_measurements(args: &PlanMeasurementsArgs) -> Result<MeasurementPlan, String> {
    let mut cfg = load_or_default_config(args.config_path.as_deref())?;
    args.geometry.apply_to_config(&mut cfg)?;
    cfg.validate()?;
    let modes = cfg
        .geometry
        .as_ref()
        .and_then(|g| predict_modes(g, DEFAULT_MODAL_FMAX_HZ).ok())
        .unwrap_or_default();
    build_measurement_plan(
        cfg.geometry.as_ref(),
        args.goal,
        &args.flagged_null_hz,
        &modes,
    )
}

pub fn format_plan_measurements_human(plan: &MeasurementPlan) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "roomfir measurement plan ({:?}) — {} steps ({} capture sweeps / {} verify passes)",
        plan.goal,
        plan.steps.len(),
        plan.estimated_passes_capture,
        plan.estimated_passes_verify
    );
    for st in &plan.steps {
        let frame = if st.coordinates_absolute {
            "room"
        } else {
            "rel"
        };
        let _ = writeln!(
            s,
            "  {}. {} [{:.2}, {:.2}, {:.2}] m ({frame}, {:.0} deg, {:?}) — {}",
            st.step_index,
            st.label,
            st.target_position_m[0],
            st.target_position_m[1],
            st.target_position_m[2],
            st.recommended_mic_angle_deg,
            st.purpose,
            st.rationale
        );
    }
    let _ = writeln!(s, "  {}", plan.safety_note);
    s
}

/// Parameters for planning an interactive acoustic-panel placement experiment (`panel-experiment-plan`).
#[derive(Debug, Clone)]
pub struct PanelExperimentPlanArgs {
    pub seed_inputs: Vec<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub geometry: GeometryOverride,
    pub state_path: PathBuf,
    pub panel_round: usize,
    pub max_candidates: usize,
    pub timing_ref: bool,
    pub placed_panels: Vec<PanelCandidate>,
    pub force: bool,
}

/// Generate and persist a greedy [`PanelExperiment`] candidate plan from room geometry + seed IRs.
///
/// When `state_path` already exists and `force` is false, loads the existing state, requires
/// `panel_round == previous.panel_round + 1`, carries over `placed_panels` plus the previous
/// round's winning candidate, and archives the previous round's results in `completed_rounds`.
pub fn run_panel_experiment_plan(
    args: &PanelExperimentPlanArgs,
) -> Result<PanelExperiment, String> {
    let mut cfg = load_or_default_config(args.config_path.as_deref())?;
    args.geometry.apply_to_config(&mut cfg)?;
    cfg.validate()?;
    let geom = cfg.geometry.as_ref().ok_or_else(|| {
        "panel-experiment-plan requires room geometry (pass --room-dims/--speaker-l/--speaker-r/--listener or [geometry] in config)".to_string()
    })?;

    let is_same_panel = |a: &PanelCandidate, b: &PanelCandidate| -> bool {
        if a.candidate_id == b.candidate_id {
            return true;
        }
        let dx = a.location_m[0] - b.location_m[0];
        let dy = a.location_m[1] - b.location_m[1];
        let dz = a.location_m[2] - b.location_m[2];
        (dx * dx + dy * dy + dz * dz).sqrt() < 0.05
    };

    let mut effective_placed_panels: Vec<PanelCandidate> = Vec::new();
    let mut completed_rounds: Vec<CompletedPanelRound> = Vec::new();
    if args.state_path.exists() && !args.force {
        let prev = load_panel_experiment(&args.state_path)?;
        let expected_next = prev.panel_round.saturating_add(1);
        if args.panel_round != expected_next {
            return Err(format!(
                "panel experiment state '{}' already exists at round {}; pass --round {expected_next} to advance sequentially (preserving placed panels and prior results) or pass --force to overwrite",
                args.state_path.display(),
                prev.panel_round
            ));
        }
        for p in &prev.placed_panels {
            if !effective_placed_panels.iter().any(|e| is_same_panel(e, p)) {
                effective_placed_panels.push(p.clone());
            }
        }
        if let Some(ref winner_id) = prev.winner_candidate_id {
            let winner = prev
                .results
                .iter()
                .find(|r| r.candidate.candidate_id == *winner_id)
                .map(|r| r.candidate.clone())
                .or_else(|| {
                    prev.candidates
                        .iter()
                        .find(|c| c.candidate_id == *winner_id)
                        .cloned()
                });
            if let Some(w) = winner
                && !effective_placed_panels.iter().any(|e| is_same_panel(e, &w))
            {
                effective_placed_panels.push(w);
            }
        }
        completed_rounds = prev.completed_rounds;
        completed_rounds.push(CompletedPanelRound {
            panel_round: prev.panel_round,
            experiment_id: prev.experiment_id,
            winner_candidate_id: prev.winner_candidate_id,
            results: prev.results,
        });
    }
    for p in &args.placed_panels {
        if !effective_placed_panels.iter().any(|e| is_same_panel(e, p)) {
            effective_placed_panels.push(p.clone());
        }
    }

    let set = load_input_paths(&args.seed_inputs, None, false, args.timing_ref)?;
    let insp = inspect_measurement_set(&set, &cfg)?;
    let freqs = &insp.grid.freqs_hz;
    let left_res = detect_room_resonances_with_geometry(
        freqs,
        &insp.left.bass,
        insp.left.decay.as_ref(),
        insp.left.phase.as_ref(),
        insp.left.harmonics.as_ref(),
        None,
        None,
        Some(geom),
        Some(Channel::Left),
        Some(&insp.left.geometry_reflection_matches),
    );
    let right_res = detect_room_resonances_with_geometry(
        freqs,
        &insp.right.bass,
        insp.right.decay.as_ref(),
        insp.right.phase.as_ref(),
        insp.right.harmonics.as_ref(),
        None,
        None,
        Some(geom),
        Some(Channel::Right),
        Some(&insp.right.geometry_reflection_matches),
    );
    let advice = build_room_advice(
        geom,
        &left_res,
        &right_res,
        &insp.left.geometry_reflection_matches,
        &insp.right.geometry_reflection_matches,
        &[],
        &MoveBoundsConfig::default(),
    )?;
    let mut exp = plan_panel_experiment(
        geom,
        &advice,
        args.panel_round,
        args.max_candidates,
        &effective_placed_panels,
    )?;
    exp.completed_rounds = completed_rounds;
    save_panel_experiment(&args.state_path, &exp)?;
    Ok(exp)
}

/// Parameters for recording one empirically measured panel placement trial (`panel-experiment-record`).
#[derive(Debug, Clone)]
pub struct PanelExperimentRecordArgs {
    pub state_path: PathBuf,
    pub candidate_id: String,
    pub baseline_inputs: Vec<PathBuf>,
    pub candidate_inputs: Vec<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub geometry: GeometryOverride,
    pub timing_ref: bool,
    pub spatial_variance_delta_db: f64,
}

/// Ingest measured baseline vs candidate-spot IRs, score empirical acoustic improvement, update
/// ranking in `state_path`, and return the updated [`PanelExperiment`].
pub fn run_panel_experiment_record(
    args: &PanelExperimentRecordArgs,
) -> Result<PanelExperiment, String> {
    let mut cfg = load_or_default_config(args.config_path.as_deref())?;
    args.geometry.apply_to_config(&mut cfg)?;
    cfg.validate()?;
    let geom = cfg.geometry.as_ref().ok_or_else(|| {
        "panel-experiment-record requires room geometry (via --room-dims/... or [geometry] in config)".to_string()
    })?;

    let mut exp = load_panel_experiment(&args.state_path)?;
    let cand = exp
        .candidates
        .iter()
        .find(|c| c.candidate_id == args.candidate_id)
        .cloned()
        .ok_or_else(|| {
            format!(
                "candidate_id '{}' not found in '{}'",
                args.candidate_id,
                args.state_path.display()
            )
        })?;

    let base_set = load_input_paths(&args.baseline_inputs, None, false, args.timing_ref)?;
    let cand_set = load_input_paths(&args.candidate_inputs, None, false, args.timing_ref)?;
    let bl = base_set
        .left
        .first()
        .and_then(|m| {
            m.ir.as_deref()
                .map(|ir| (ir, m.sample_rate_hz.unwrap_or(48_000)))
        })
        .ok_or_else(|| "baseline_inputs missing Left time-domain IR".to_string())?;
    let br = base_set
        .right
        .first()
        .and_then(|m| m.ir.as_deref())
        .ok_or_else(|| "baseline_inputs missing Right time-domain IR".to_string())?;
    let cl = cand_set
        .left
        .first()
        .and_then(|m| m.ir.as_deref())
        .ok_or_else(|| "candidate_inputs missing Left time-domain IR".to_string())?;
    let cr = cand_set
        .right
        .first()
        .and_then(|m| m.ir.as_deref())
        .ok_or_else(|| "candidate_inputs missing Right time-domain IR".to_string())?;

    let metrics = evaluate_panel_candidate_from_irs(
        bl.0,
        br,
        cl,
        cr,
        bl.1,
        geom,
        &cand,
        args.spatial_variance_delta_db,
    )?;
    let measured_positions = cand_set.left.len().min(cand_set.right.len()).max(1);
    let _ =
        record_panel_candidate_result(&mut exp, &args.candidate_id, metrics, measured_positions)?;
    save_panel_experiment(&args.state_path, &exp)?;
    Ok(exp)
}

pub fn format_panel_experiment_human(exp: &PanelExperiment) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "roomfir panel experiment '{}' (round {}, {} candidates, {} passes/cand)",
        exp.experiment_id,
        exp.panel_round,
        exp.candidates.len(),
        exp.pass_budget_per_candidate
    );
    for c in &exp.candidates {
        let _ = writeln!(
            s,
            "  - {} [{} @ {}]: {} (pred +{:.1} dB @ {:.0} Hz)",
            c.candidate_id,
            c.kind.label(),
            c.surface,
            c.location_description,
            c.predicted_improvement_db,
            c.target_freq_hz
        );
    }
    if !exp.results.is_empty() {
        let _ = writeln!(s, "  Empirical Ranking:");
        for r in &exp.results {
            let _ = writeln!(
                s,
                "    #{} {} — score={:+.2} (refl Δ={:+.2} dB, decay Δ={:+.2} dB, band RMS Δ={:+.2} dB)",
                r.rank,
                r.candidate.candidate_id,
                r.metrics.composite_improvement_score,
                r.metrics.reflection_delta_db,
                r.metrics.modal_decay_delta_db,
                r.metrics.target_band_rms_delta_db
            );
        }
        if let Some(ref w) = exp.winner_candidate_id {
            let _ = writeln!(s, "  Confirmed Winner: {w}");
        }
    }
    s
}
