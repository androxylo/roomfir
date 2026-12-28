// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

mod commands;
mod mcp;
mod mcp_xo;
mod setup;
mod xo_commands;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use roomfir_core::WavOutputFormat;
use roomfir_core::config::TargetAnchorMode;
use roomfir_core::measure::plan::MeasurementPlanGoal;

use crate::commands::{
    CaptureArgs, DEFAULT_CAPTURE_PLAYBACK_GAIN_DB, DesignArgs, GeometryOverride, OptimizeArgs,
    PanelExperimentPlanArgs, PanelExperimentRecordArgs, PlanMeasurementsArgs, RoomReportArgs,
    VerifyAcousticArgs, format_capture_human, format_design_human, format_devices_human,
    format_inspect_human, format_optimize_human, format_panel_experiment_human,
    format_plan_measurements_human, format_room_report_human, format_verify_acoustic_human,
    format_verify_human, parse_vec3_csv, run_agent_guide, run_capture, run_config_init, run_design,
    run_devices, run_inspect, run_optimize, run_panel_experiment_plan, run_panel_experiment_record,
    run_plan_measurements, run_room_report, run_verify, run_verify_acoustic,
};

/// Shared CLI shoebox room-geometry override flags (precedence: CLI overrides TOML `[geometry]`).
#[derive(Debug, Clone, Args)]
struct CliGeometryArgs {
    /// Shoebox room dimensions `W,D,H` in meters (width X, depth Y, height Z; overrides TOML).
    #[arg(long)]
    room_dims: Option<String>,
    /// Left speaker acoustic center `X,Y,Z` in meters from front-left-floor corner.
    #[arg(long)]
    speaker_l: Option<String>,
    /// Right speaker acoustic center `X,Y,Z` in meters from front-left-floor corner.
    #[arg(long)]
    speaker_r: Option<String>,
    /// Primary listening position `X,Y,Z` in meters from front-left-floor corner.
    #[arg(long)]
    listener: Option<String>,
    /// Mean broadband wall absorption coefficient in [0, 1) (default 0.15).
    #[arg(long)]
    surface_absorption: Option<f64>,
}

impl CliGeometryArgs {
    fn to_override(&self) -> Result<GeometryOverride, String> {
        Ok(GeometryOverride {
            dims_m: self
                .room_dims
                .as_deref()
                .map(|s| parse_vec3_csv(s, "--room-dims"))
                .transpose()?,
            speaker_l_m: self
                .speaker_l
                .as_deref()
                .map(|s| parse_vec3_csv(s, "--speaker-l"))
                .transpose()?,
            speaker_r_m: self
                .speaker_r
                .as_deref()
                .map(|s| parse_vec3_csv(s, "--speaker-r"))
                .transpose()?,
            listener_m: self
                .listener
                .as_deref()
                .map(|s| parse_vec3_csv(s, "--listener"))
                .transpose()?,
            surface_absorption: self.surface_absorption,
        })
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliPlanGoal {
    SpatialAverage,
    NullLocalization,
    ModalMapping,
    ReflectionCheck,
    Comprehensive,
}

impl From<CliPlanGoal> for MeasurementPlanGoal {
    fn from(g: CliPlanGoal) -> Self {
        match g {
            CliPlanGoal::SpatialAverage => Self::SpatialAverage,
            CliPlanGoal::NullLocalization => Self::NullLocalization,
            CliPlanGoal::ModalMapping => Self::ModalMapping,
            CliPlanGoal::ReflectionCheck => Self::ReflectionCheck,
            CliPlanGoal::Comprehensive => Self::Comprehensive,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "roomfir",
    version,
    about = "AI-ready measurement-driven room-correction FIR generator, closed-loop acoustic verifier & passive crossover design suite",
    long_about = "Measurement-driven room-correction FIR filter generator, closed-loop acoustic verifier, \
recursive self-improving optimizer, room report engine, and passive loudspeaker crossover design suite (`roomfir xo`) \
backed by audiophile_player's WASAPI Exclusive (audiophile-player-output-win), UMIK capture (audiophile-player-capture), and 8fS UPOLS/AudioPipeline (audiophile-player-dsp) libraries.",
    after_help = "FIRST TIME? (Quick Start):\n  \
  1. Run `roomfir doctor` (or `roomfir init --demo` for a zero-hardware walkthrough).\n  \
  2. Run `roomfir devices` to see your DAC and measurement mic.\n  \
  3. Run `roomfir capture --out captures/latest --confirm-playback` (defaults to -18 dBFS or config verify.sweep_level_dbfs).\n  \
  4. Run `roomfir design captures/latest/L_mic.wav captures/latest/R_mic.wav --timing-ref --out filters`.\n  \
  5. Enable in Audiophile Player: `audiophile-player config set convolution.enabled true` and `audiophile-player config set convolution.dir <path>`.\n  \
  Docs: `roomfir docs getting-started` or https://github.com/androxylo/roomfir/blob/main/docs/getting-started.md\n  \
  AI agents: run `roomfir agent-guide` or `roomfir mcp` (52 stdio tools).\n\n\
Third-party names (e.g. Room EQ Wizard, UMIK-1) are trademarks of their owners, used only to describe compatibility. Not affiliated with or endorsed by them."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliWavFormat {
    F64,
    F32,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliAnchorMode {
    PreferCuts,
    Midband,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Inspect REW measurements (.mdat / WAV / FR .txt) and report detected resonances, decays, and harmonics.
    Inspect {
        /// One or more input measurement files (.mdat, mono IR .wav, or FR .txt).
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        /// Optional TOML configuration file.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Optional external microphone calibration .txt file (legacy fallback for both angles).
        #[arg(long)]
        cal: Option<PathBuf>,
        /// Optional 0-degree (direct on-axis) microphone calibration .txt file.
        #[arg(long)]
        cal_direct: Option<PathBuf>,
        /// Optional 90-degree (vertical listening-position) microphone calibration .txt file.
        #[arg(long)]
        cal_vertical: Option<PathBuf>,
        /// Force applying external calibration even if embedded/unknown calibration state is present.
        #[arg(long)]
        force_cal: bool,
        /// Mark mono WAV inputs as having a shared acoustic/loopback timing reference.
        #[arg(long)]
        timing_ref: bool,
        #[command(flatten)]
        geometry: CliGeometryArgs,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Design paired 352.8 kHz and 384 kHz stereo FIR filters and export an ap.room_profile/1 folder.
    Design {
        /// One or more input measurement files (.mdat, mono IR .wav, or FR .txt).
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        /// Output directory for the ap.room_profile/1 folder (defaults to ./filters so latest filters keep stable names).
        #[arg(short, long, default_value = "filters")]
        out: PathBuf,
        /// Optional TOML configuration file.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Optional external microphone calibration .txt file (legacy fallback for both angles).
        #[arg(long)]
        cal: Option<PathBuf>,
        /// Optional 0-degree (direct on-axis) microphone calibration .txt file.
        #[arg(long)]
        cal_direct: Option<PathBuf>,
        /// Optional 90-degree (vertical listening-position) microphone calibration .txt file.
        #[arg(long)]
        cal_vertical: Option<PathBuf>,
        /// Force applying external calibration even if embedded/unknown calibration state is present.
        #[arg(long)]
        force_cal: bool,
        /// Mark mono WAV inputs as having a shared acoustic/loopback timing reference.
        #[arg(long)]
        timing_ref: bool,
        /// Output IEEE float WAV precision (f64 default, or f32).
        #[arg(long, value_enum, default_value_t = CliWavFormat::F64)]
        format: CliWavFormat,
        /// Override FIR tap count at 8fS (power of two in [16384, 1048576]).
        #[arg(long)]
        taps: Option<usize>,
        /// Override maximum positive boost cap in dB (C3).
        #[arg(long, allow_hyphen_values = true)]
        max_boost: Option<f64>,
        /// Override psychoacoustic bass bump in dB.
        #[arg(long, allow_hyphen_values = true)]
        bass_bump: Option<f64>,
        /// Target curve bump (dB, 0..=6) applied strictly in the valley between two < 100 Hz resonances.
        #[arg(long)]
        inter_resonance_bump: Option<f64>,
        /// Override target level anchor mode (prefer-cuts or midband).
        #[arg(long, value_enum)]
        anchor: Option<CliAnchorMode>,
        /// Explicit L/R delay override in microseconds (>0 delays Left, <0 delays Right).
        #[arg(long, allow_hyphen_values = true)]
        delay_us: Option<f64>,
        /// Override lower correction band edge in Hz (e.g. 40.0).
        #[arg(long)]
        corr_min_hz: Option<f64>,
        /// Enable smooth all-pass excess-phase linearization around the detected speaker crossover.
        #[arg(long)]
        crossover_phase: bool,
        /// Optional explicit speaker crossover frequency in Hz (defaults to auto-detected crossover).
        #[arg(long)]
        crossover_hz: Option<f64>,
        #[command(flatten)]
        geometry: CliGeometryArgs,
        /// Publish filters even if one or more C1-C7 criteria fail (default: refuse to overwrite live filters and exit 3).
        #[arg(long)]
        allow_fail: bool,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Capture fresh sample-locked calibrated L/R room IRs from live WASAPI DAC + UMIK-1.
    Capture {
        /// Output directory for L_mic.wav, R_mic.wav, and capture_report.json.
        #[arg(short, long, default_value = "captures/latest")]
        out: PathBuf,
        /// Optional TOML config file (resolves [calibration] direct_path / vertical_path).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Optional substring filter for the WASAPI Exclusive DAC render device.
        #[arg(long)]
        dac: Option<String>,
        /// Optional substring filter for the WASAPI capture microphone (defaults to UMIK-1).
        #[arg(long)]
        mic: Option<String>,
        /// Optional 0-degree (direct on-axis) microphone calibration .txt file.
        #[arg(long)]
        cal_direct: Option<PathBuf>,
        /// Optional 90-degree (vertical listening-position) microphone calibration .txt file.
        #[arg(long)]
        cal_vertical: Option<PathBuf>,
        /// Microphone orientation angle in degrees (default 90.0 = vertical).
        #[arg(long)]
        mic_angle: Option<f64>,
        /// Optional human-readable microphone position label (e.g. "main_seat", "left_28cm").
        #[arg(long)]
        position_label: Option<String>,
        /// Optional 3D microphone coordinates `X,Y,Z` in meters in the room-corner frame.
        #[arg(long)]
        position: Option<String>,
        #[command(flatten)]
        geometry: CliGeometryArgs,
        /// Sweep start frequency in Hz (defaults to config verify.sweep_start_hz, 20.0).
        #[arg(long)]
        start_hz: Option<f64>,
        /// Sweep stop frequency in Hz (defaults to config verify.sweep_end_hz, 20000.0).
        #[arg(long)]
        end_hz: Option<f64>,
        /// Sweep playback level in dBFS (defaults to config verify.sweep_level_dbfs, -18.0; capped by verify.max_sweep_level_dbfs).
        #[arg(long, allow_hyphen_values = true)]
        level_dbfs: Option<f64>,
        /// Sweep duration in seconds (defaults to config verify.sweep_duration_s, 3.5).
        #[arg(long)]
        duration: Option<f64>,
        /// Headroom gain in dB in [-40.0, 0.0] (default -3.0).
        #[arg(long, allow_hyphen_values = true, default_value_t = DEFAULT_CAPTURE_PLAYBACK_GAIN_DB)]
        playback_gain_db: f64,
        /// Explicit safety confirmation required before seizing the DAC in WASAPI Exclusive mode.
        #[arg(long)]
        confirm_playback: bool,
        /// Overwrite existing L_mic.wav / R_mic.wav in --out directory.
        #[arg(long)]
        force: bool,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Verify a stereo FIR WAV filter using audiophile_player's UPOLS engine and peak-expansion check.
    Verify {
        /// Path to the stereo FIR WAV file to verify.
        wav: PathBuf,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Run closed-loop acoustic self-verification (T1-T9, real C8, acoustic C5/C6, and C9) against an exported room profile.
    VerifyAcoustic {
        /// Path to the ap.room_profile/1 directory under test (defaults to ./filters).
        #[arg(long, default_value = "filters")]
        profile: PathBuf,
        /// Optional seed measurement file(s) (.mdat / WAV / FR .txt); defaults to profile.yaml input_source.
        #[arg(long, num_args = 1..)]
        seed: Vec<PathBuf>,
        /// Optional TOML config override (defaults to config embedded in profile.yaml).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Optional directory for verify_report.{md,json} and overlays/ (defaults to --profile).
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Optional substring filter for the WASAPI Exclusive DAC render device.
        #[arg(long)]
        dac: Option<String>,
        /// Optional substring filter for the WASAPI capture microphone (defaults to UMIK-1 preference).
        #[arg(long)]
        mic: Option<String>,
        /// Optional 0-degree (direct on-axis) microphone calibration .txt file.
        #[arg(long)]
        cal_direct: Option<PathBuf>,
        /// Optional 90-degree (vertical listening-position) microphone calibration .txt file.
        #[arg(long)]
        cal_vertical: Option<PathBuf>,
        /// Microphone orientation angle in degrees (default 90.0 = vertical at listening position).
        #[arg(long)]
        mic_angle: Option<f64>,
        /// Optional human-readable microphone position label.
        #[arg(long)]
        position_label: Option<String>,
        /// Optional 3D microphone coordinates `X,Y,Z` in meters.
        #[arg(long)]
        position: Option<String>,
        #[command(flatten)]
        geometry: CliGeometryArgs,
        /// Override sweep start frequency in Hz (default from config, e.g. 40.0).
        #[arg(long)]
        start_hz: Option<f64>,
        /// Exponential sine sweep playback level in dBFS (default -18.0, capped by verify.max_sweep_level_dbfs).
        #[arg(long, allow_hyphen_values = true)]
        level_dbfs: Option<f64>,
        /// Sweep duration in seconds (default 3.0).
        #[arg(long)]
        duration: Option<f64>,
        /// Recorded headroom gain applied identically to bypass and active passes (dB, <= 0.0, default -3.0).
        #[arg(long, allow_hyphen_values = true, default_value_t = -3.0)]
        playback_gain_db: f64,
        /// Run deterministic hardware-free loopback simulation against the seed room IRs instead of live audio hardware.
        #[arg(long)]
        simulate_seed: bool,
        /// Explicit safety confirmation required before seizing the DAC in WASAPI Exclusive mode for live sweeps.
        #[arg(long)]
        confirm_playback: bool,
        /// Route sweeps through audiophile_player's full AudioPipeline (Tier B: upsampler + headroom + UPOLS + quantizer).
        #[arg(long)]
        through_player: bool,
        /// Mark mono WAV seed inputs as having a shared timing reference.
        #[arg(long)]
        timing_ref: bool,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Run a recursive self-improving closed-loop acoustic experiment (detect 3-way/2-way, bump inter-resonance valley, iteratively measure & refine, publish best FIRs).
    Optimize {
        /// Seed measurement file(s) (.mdat, mono IR .wav, or FR .txt) to bootstrap Iteration 0.
        #[arg(long, required = true, num_args = 1..)]
        seed: Vec<PathBuf>,
        /// Output directory for the best published ap.room_profile/1 bundle (defaults to ./filters).
        #[arg(short, long, default_value = "filters")]
        out: PathBuf,
        /// Optional TOML configuration file (resolves [calibration] paths and design settings).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Optional substring filter for the WASAPI Exclusive DAC render device.
        #[arg(long)]
        dac: Option<String>,
        /// Optional substring filter for the WASAPI capture microphone (defaults to UMIK-1).
        #[arg(long)]
        mic: Option<String>,
        /// Optional 0-degree (direct on-axis) mic calibration .txt file.
        #[arg(long)]
        cal_direct: Option<PathBuf>,
        /// Optional 90-degree (vertical listening-position) mic calibration .txt file.
        #[arg(long)]
        cal_vertical: Option<PathBuf>,
        /// Microphone orientation angle in degrees (default 90.0 = vertical).
        #[arg(long)]
        mic_angle: Option<f64>,
        /// Lower correction band edge in Hz (e.g. 35.0 or 40.0).
        #[arg(long)]
        corr_min_hz: Option<f64>,
        /// Maximum positive boost cap in dB (C3).
        #[arg(long, allow_hyphen_values = true)]
        max_boost: Option<f64>,
        /// Psychoacoustic bass bump in dB.
        #[arg(long, allow_hyphen_values = true)]
        bass_bump: Option<f64>,
        /// Target lift in dB (0..=6) applied strictly in the valley between two < 100 Hz resonances.
        #[arg(long)]
        inter_resonance_bump: Option<f64>,
        /// Enable smooth per-channel topology all-pass crossover phase linearization (3-way & 2-way).
        #[arg(long)]
        crossover_phase: bool,
        /// Optional explicit crossover override in Hz (omit for automatic 3-way/2-way detection).
        #[arg(long)]
        crossover_hz: Option<f64>,
        #[command(flatten)]
        geometry: CliGeometryArgs,
        /// Override FIR tap count at 8fS (power of two in [16384, 1048576]).
        #[arg(long)]
        taps: Option<usize>,
        /// Sweep start frequency in Hz (default from config).
        #[arg(long)]
        start_hz: Option<f64>,
        /// Sweep playback level in dBFS (capped by verify.max_sweep_level_dbfs).
        #[arg(long, allow_hyphen_values = true)]
        level_dbfs: Option<f64>,
        /// Sweep duration in seconds.
        #[arg(long)]
        duration: Option<f64>,
        /// Recorded headroom gain in dB <= 0.0 (default -3.0).
        #[arg(long, allow_hyphen_values = true, default_value_t = -3.0)]
        playback_gain_db: f64,
        /// Total closed-loop iterations (1..=6, default 3: iter 0 baseline + up to 2 refinements).
        #[arg(long, default_value_t = 3)]
        iterations: usize,
        /// Residual magnitude damping factor (0.05..=0.95, default 0.55).
        #[arg(long, default_value_t = 0.55)]
        mag_damping: f64,
        /// Residual crossover phase damping factor (0.0..=0.95, default 0.50).
        #[arg(long, default_value_t = 0.50)]
        phase_damping: f64,
        /// Run deterministic hardware-free simulation against seed room IRs instead of live audio hardware.
        #[arg(long)]
        simulate_seed: bool,
        /// Explicit safety confirmation required before seizing the DAC in WASAPI Exclusive mode.
        #[arg(long)]
        confirm_playback: bool,
        /// Route sweeps through audiophile_player's full AudioPipeline (Tier B).
        #[arg(long)]
        through_player: bool,
        /// Mark mono WAV seed inputs as having a shared timing reference.
        #[arg(long)]
        timing_ref: bool,
        /// Publish best filters even if strict offline C1-C7 criteria fail on real-room reflections.
        #[arg(long)]
        allow_fail: bool,
        /// Output IEEE float WAV precision (f64 default, or f32).
        #[arg(long, value_enum, default_value_t = CliWavFormat::F64)]
        format: CliWavFormat,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Enumerate live WASAPI Exclusive DACs, WASAPI capture microphones, and active audiophile_player config.
    Devices {
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Generate a full Markdown Speakers & Room Report with 5 SVG charts (final response, dampened modes, H2/H3 distortion, CSD waterfall, crossover GD) + JSON data for AI agents.
    RoomReport {
        /// Path to the ap.room_profile/1 directory (defaults to ./filters).
        #[arg(long, default_value = "filters")]
        profile: PathBuf,
        /// Optional seed measurement file(s) (.mdat / WAV / FR .txt); defaults to profile.yaml input_source.
        #[arg(long, num_args = 1..)]
        seed: Vec<PathBuf>,
        /// Output directory for speakers_room_report.{md,json} and charts/*.svg (defaults to <profile>/room_report).
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Custom title for the Markdown report.
        #[arg(long)]
        title: Option<String>,
        /// Optional TOML config override (resolves [calibration] direct/vertical paths).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Optional substring filter for the WASAPI Exclusive DAC render device.
        #[arg(long)]
        dac: Option<String>,
        /// Optional substring filter for the WASAPI capture microphone (defaults to UMIK-1).
        #[arg(long)]
        mic: Option<String>,
        /// Optional 0-degree (direct on-axis) microphone calibration .txt file.
        #[arg(long)]
        cal_direct: Option<PathBuf>,
        /// Optional 90-degree (vertical listening-position) microphone calibration .txt file.
        #[arg(long)]
        cal_vertical: Option<PathBuf>,
        /// Microphone orientation angle in degrees (default 90.0 = vertical at listening position).
        #[arg(long)]
        mic_angle: Option<f64>,
        /// Optional human-readable microphone position label.
        #[arg(long)]
        position_label: Option<String>,
        /// Optional 3D microphone coordinates `X,Y,Z` in meters.
        #[arg(long)]
        position: Option<String>,
        #[command(flatten)]
        geometry: CliGeometryArgs,
        /// Override sweep start frequency in Hz (e.g. 25.0).
        #[arg(long)]
        start_hz: Option<f64>,
        /// Sweep playback level in dBFS (e.g. -10.0).
        #[arg(long, allow_hyphen_values = true)]
        level_dbfs: Option<f64>,
        /// Sweep duration in seconds (e.g. 3.5).
        #[arg(long)]
        duration: Option<f64>,
        /// Recorded headroom gain in dB <= 0.0 (default -3.0).
        #[arg(long, allow_hyphen_values = true, default_value_t = -3.0)]
        playback_gain_db: f64,
        /// Generate report purely offline from existing profile + seed (no live sweeps).
        #[arg(long)]
        offline: bool,
        /// Run deterministic hardware-free simulation against seed room IRs instead of live hardware.
        #[arg(long)]
        simulate_seed: bool,
        /// Explicit safety confirmation required before seizing the DAC in WASAPI Exclusive mode.
        #[arg(long)]
        confirm_playback: bool,
        /// Route sweeps through audiophile_player's full AudioPipeline (Tier B).
        #[arg(long)]
        through_player: bool,
        /// Mark mono WAV seed inputs as having a shared timing reference.
        #[arg(long)]
        timing_ref: bool,
        /// Emit machine-readable JSON summary to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Plan structured multi-position microphone coordinates for spatial averaging, null localization, modal mapping, or reflection checks.
    PlanMeasurements {
        /// Optional TOML configuration file (supplies [geometry] if CLI flags omitted).
        #[arg(long)]
        config: Option<PathBuf>,
        #[command(flatten)]
        geometry: CliGeometryArgs,
        /// Measurement campaign goal.
        #[arg(long, value_enum, default_value_t = CliPlanGoal::SpatialAverage)]
        goal: CliPlanGoal,
        /// Optional flagged null frequencies in Hz to localize.
        #[arg(long)]
        null_hz: Vec<f64>,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Plan a greedy interactive acoustic-panel placement experiment from room geometry and seed IRs.
    PanelExperimentPlan {
        /// Seed baseline measurement file(s) (.mdat or L/R mono IR .wav).
        #[arg(long, required = true, num_args = 1..)]
        seed: Vec<PathBuf>,
        /// Optional TOML configuration file.
        #[arg(long)]
        config: Option<PathBuf>,
        #[command(flatten)]
        geometry: CliGeometryArgs,
        /// Path to persist panel experiment JSON state.
        #[arg(short, long, default_value = "panel_experiment.json")]
        state: PathBuf,
        /// Greedy round number (1 = first panel, 2 = second panel, ...).
        #[arg(long, default_value_t = 1)]
        round: usize,
        /// Maximum candidate spots to evaluate in this round (1..=6, default 4).
        #[arg(long, default_value_t = 4)]
        max_candidates: usize,
        /// Mark mono WAV seed inputs as having a shared timing reference.
        #[arg(long)]
        timing_ref: bool,
        /// Overwrite an existing state file even if --round is not previous_round + 1.
        #[arg(long)]
        force: bool,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Record empirical baseline-vs-candidate IR measurements for one panel spot and update rankings.
    PanelExperimentRecord {
        /// Path to persisted panel experiment JSON state.
        #[arg(long)]
        state: PathBuf,
        /// Candidate identifier from panel-experiment-plan.
        #[arg(long)]
        candidate_id: String,
        /// Baseline (panel parked) L/R measurement files.
        #[arg(long, required = true, num_args = 1..)]
        baseline: Vec<PathBuf>,
        /// Candidate (panel placed) L/R measurement files.
        #[arg(long, required = true, num_args = 1..)]
        candidate: Vec<PathBuf>,
        /// Optional TOML configuration file.
        #[arg(long)]
        config: Option<PathBuf>,
        #[command(flatten)]
        geometry: CliGeometryArgs,
        /// Mark mono WAV inputs as having a shared timing reference.
        #[arg(long)]
        timing_ref: bool,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Print the AI-agent playbook describing every CLI command, MCP tool, safety rule, and report customization workflow.
    AgentGuide {
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Inspect or initialize the roomfir config file (`path`, `show`, `init [--user]`).
    Config {
        #[command(subcommand)]
        action: ConfigSubcommand,
    },
    /// Print or write the default validated TOML configuration file.
    ConfigInit {
        /// Optional output path (prints to stdout when omitted).
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Overwrite existing config file when --out already exists.
        #[arg(long)]
        force: bool,
    },
    /// Initialize a workspace folder (optionally with synthetic demo IR WAVs for zero-hardware testing).
    Init {
        /// Target folder (defaults to current directory).
        dir: Option<PathBuf>,
        /// Generate deterministic synthetic L/R IR WAVs so inspect/design work offline.
        #[arg(long)]
        demo: bool,
        /// Overwrite an existing roomfir.toml.
        #[arg(long)]
        force: bool,
    },
    /// Check platform, live audio enumeration, git/LFS, and crossover root configuration.
    Doctor {
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// View embedded documentation offline (`roomfir docs [topic]`).
    Docs {
        /// Topic name (omit to list all embedded topics).
        topic: Option<String>,
    },
    /// Print embedded third-party Rust crate license notices.
    Licenses,
    /// Run the JSON-RPC 2.0 MCP stdio server so an AI assistant can execute roomfir directly.
    Mcp {
        /// Optional default root directory for crossover development projects (`--xo-root`, D8).
        #[arg(long)]
        xo_root: Option<PathBuf>,
    },
    /// Crossover development project commands (init, status, state, import, digest, null, compare, verdict, ...).
    Xo(xo_commands::XoCliArgs),
}

#[derive(Debug, Subcommand)]
enum ConfigSubcommand {
    /// Print the effective config path (or OS user default if not created yet).
    Path,
    /// Print the effective config file contents (or built-in defaults).
    Show,
    /// Write the default validated TOML config (`--user` writes to the OS user config path).
    Init {
        /// Write to the OS user config directory instead of stdout / --out.
        #[arg(long)]
        user: bool,
        /// Optional explicit output path (ignored when --user is set).
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Overwrite an existing config file.
        #[arg(long)]
        force: bool,
    },
}

fn format_config_show() -> Result<String, String> {
    match crate::commands::resolve_effective_config_path(None)? {
        Some((p, src)) => {
            let body = std::fs::read_to_string(&p)
                .map_err(|e| format!("failed to read '{}': {e}", p.display()))?;
            Ok(format!("# source: {} ({src})\n{body}", p.display()))
        }
        None => Ok(format!(
            "# source: built-in defaults (no config file found)\n{}",
            run_config_init(None, false)?
        )),
    }
}

fn main() -> ExitCode {
    // Windows defaults the main thread to a 1 MB stack, which unoptimized debug builds of
    // multi-subcommand clap parsers can exceed. Run CLI parsing and dispatch with an 8 MB stack.
    let handle = std::thread::Builder::new()
        .name("roomfir-main".to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(run_main);
    match handle {
        Ok(h) => match h.join() {
            Ok(code) => code,
            Err(_) => {
                eprintln!("error: roomfir main thread panicked");
                ExitCode::FAILURE
            }
        },
        Err(_) => run_main(),
    }
}

#[cfg(windows)]
fn launched_from_explorer_no_args() -> bool {
    if std::env::args_os().len() != 1 {
        return false;
    }
    unsafe extern "system" {
        fn GetConsoleProcessList(lpdw_process_list: *mut u32, dw_process_count: u32) -> u32;
    }
    let mut pids = [0u32; 2];
    let count = unsafe { GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) };
    count == 1
}

#[cfg(not(windows))]
fn launched_from_explorer_no_args() -> bool {
    false
}

fn run_main() -> ExitCode {
    if launched_from_explorer_no_args() {
        eprintln!("roomfir — measurement-driven room-correction & crossover CLI tool");
        eprintln!();
        eprintln!("Open a terminal (PowerShell or Command Prompt) in this folder and run:");
        eprintln!("  roomfir --help");
        eprintln!("  roomfir devices");
        eprintln!("  roomfir capture --out captures/latest --confirm-playback");
        eprintln!();
        eprintln!(
            "Docs: `roomfir docs getting-started` or https://github.com/androxylo/roomfir/blob/main/docs/getting-started.md"
        );
        eprint!("Press Enter to close...");
        let mut _line = String::new();
        let _ = std::io::stdin().read_line(&mut _line);
        return ExitCode::SUCCESS;
    }
    // Bare `roomfir` (also what winget validation runs): print help and exit 0 instead of clap's exit 2.
    if std::env::args_os().len() == 1 {
        let mut cmd = <Cli as clap::CommandFactory>::command();
        let _ = cmd.print_help();
        println!();
        return ExitCode::SUCCESS;
    }
    let cli = Cli::parse();
    match dispatch(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(cli: Cli) -> Result<ExitCode, String> {
    match cli.command {
        Commands::Inspect {
            inputs,
            config,
            cal,
            cal_direct,
            cal_vertical,
            force_cal,
            timing_ref,
            geometry,
            json,
        } => {
            let geom_ov = geometry.to_override()?;
            let out = run_inspect(
                &inputs,
                config.as_deref(),
                cal.as_deref(),
                cal_direct.as_deref(),
                cal_vertical.as_deref(),
                force_cal,
                timing_ref,
                &geom_ov,
            )?;
            if json {
                let s = serde_json::to_string_pretty(&out)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", format_inspect_human(&out));
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Design {
            inputs,
            out,
            config,
            cal,
            cal_direct,
            cal_vertical,
            force_cal,
            timing_ref,
            format,
            taps,
            max_boost,
            bass_bump,
            inter_resonance_bump,
            anchor,
            delay_us,
            corr_min_hz,
            crossover_phase,
            crossover_hz,
            geometry,
            allow_fail,
            json,
        } => {
            let wav_format = match format {
                CliWavFormat::F64 => WavOutputFormat::Float64,
                CliWavFormat::F32 => WavOutputFormat::Float32,
            };
            let anchor_mode = anchor.map(|a| match a {
                CliAnchorMode::PreferCuts => TargetAnchorMode::PreferCuts,
                CliAnchorMode::Midband => TargetAnchorMode::Midband,
            });
            let res = run_design(&DesignArgs {
                inputs,
                out_dir: out,
                config_path: config,
                cal_path: cal,
                cal_direct_path: cal_direct,
                cal_vertical_path: cal_vertical,
                force_cal,
                wav_used_timing_ref: timing_ref,
                wav_format,
                taps,
                max_boost_db: max_boost,
                bass_bump_db: bass_bump,
                inter_resonance_bump_db: inter_resonance_bump,
                anchor_mode,
                override_lr_delay_us: delay_us,
                corr_min_hz,
                crossover_phase_linearize: if crossover_phase { Some(true) } else { None },
                crossover_hz_override: crossover_hz,
                geometry: geometry.to_override()?,
                allow_fail,
                guard_existing_dir: true,
            })?;
            if json {
                let s = serde_json::to_string_pretty(&res)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", format_design_human(&res));
            }
            if res.manifest.criteria.all_passed || allow_fail {
                Ok(ExitCode::SUCCESS)
            } else {
                // Distinct exit code 3 on criteria failure without publishing (RC9).
                Ok(ExitCode::from(3))
            }
        }
        Commands::Capture {
            out,
            config,
            dac,
            mic,
            cal_direct,
            cal_vertical,
            mic_angle,
            position_label,
            position,
            geometry,
            start_hz,
            end_hz,
            level_dbfs,
            duration,
            playback_gain_db,
            confirm_playback,
            force,
            json,
        } => {
            let res = run_capture(&CaptureArgs {
                out_dir: out,
                config_path: config,
                dac_filter: dac,
                mic_filter: mic,
                cal_direct_path: cal_direct,
                cal_vertical_path: cal_vertical,
                mic_angle_deg: mic_angle,
                position_label,
                position_m: position
                    .as_deref()
                    .map(|s| parse_vec3_csv(s, "--position"))
                    .transpose()?,
                geometry: geometry.to_override()?,
                start_hz,
                end_hz,
                level_dbfs,
                duration_s: duration,
                playback_gain_db,
                confirm_playback,
                force,
            })?;
            if json {
                let s = serde_json::to_string_pretty(&res)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", format_capture_human(&res));
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Verify { wav, json } => {
            let rep = run_verify(&wav)?;
            if json {
                let s = serde_json::to_string_pretty(&rep)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", format_verify_human(&rep));
            }
            if rep.upols_impulse_ok
                && rep.rate_supported_8fs
                && rep.gc_parity_err_db < 1e-6
                && rep.profile_parity_ok != Some(false)
            {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::FAILURE)
            }
        }
        Commands::VerifyAcoustic {
            profile,
            seed,
            config,
            out,
            dac,
            mic,
            cal_direct,
            cal_vertical,
            mic_angle,
            position_label,
            position,
            geometry,
            start_hz,
            level_dbfs,
            duration,
            playback_gain_db,
            simulate_seed,
            confirm_playback,
            through_player,
            timing_ref,
            json,
        } => {
            let res = run_verify_acoustic(&VerifyAcousticArgs {
                profile_dir: profile,
                seed_inputs: seed,
                config_path: config,
                out_dir: out,
                dac_filter: dac,
                mic_filter: mic,
                cal_direct_path: cal_direct,
                cal_vertical_path: cal_vertical,
                mic_angle_deg: mic_angle,
                position_label,
                position_m: position
                    .as_deref()
                    .map(|s| parse_vec3_csv(s, "--position"))
                    .transpose()?,
                geometry: geometry.to_override()?,
                sweep_start_hz: start_hz,
                sweep_level_dbfs: level_dbfs,
                sweep_duration_s: duration,
                playback_gain_db,
                simulate_seed,
                confirm_playback,
                through_player,
                timing_ref,
                guard_existing_dir: true,
            })?;
            if json {
                let s = serde_json::to_string_pretty(&res)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", format_verify_acoustic_human(&res));
            }
            if res.report.c9_passed {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::from(3))
            }
        }
        Commands::Optimize {
            seed,
            out,
            config,
            dac,
            mic,
            cal_direct,
            cal_vertical,
            mic_angle,
            corr_min_hz,
            max_boost,
            bass_bump,
            inter_resonance_bump,
            crossover_phase,
            crossover_hz,
            geometry,
            taps,
            start_hz,
            level_dbfs,
            duration,
            playback_gain_db,
            iterations,
            mag_damping,
            phase_damping,
            simulate_seed,
            confirm_playback,
            through_player,
            timing_ref,
            allow_fail,
            format,
            json,
        } => {
            let wav_format = match format {
                CliWavFormat::F64 => WavOutputFormat::Float64,
                CliWavFormat::F32 => WavOutputFormat::Float32,
            };
            let res = run_optimize(&OptimizeArgs {
                seed_inputs: seed,
                out_dir: out,
                config_path: config,
                dac_filter: dac,
                mic_filter: mic,
                cal_direct_path: cal_direct,
                cal_vertical_path: cal_vertical,
                mic_angle_deg: mic_angle,
                corr_min_hz,
                max_boost_db: max_boost,
                bass_bump_db: bass_bump,
                inter_resonance_bump_db: inter_resonance_bump,
                crossover_phase_linearize: if crossover_phase { Some(true) } else { None },
                crossover_hz_override: crossover_hz,
                geometry: geometry.to_override()?,
                taps,
                sweep_start_hz: start_hz,
                sweep_level_dbfs: level_dbfs,
                sweep_duration_s: duration,
                playback_gain_db,
                max_iterations: iterations,
                mag_damping,
                phase_damping,
                simulate_seed,
                confirm_playback,
                through_player,
                timing_ref,
                allow_fail,
                wav_format,
                guard_existing_dir: true,
            })?;
            if json {
                let s = serde_json::to_string_pretty(&res)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", format_optimize_human(&res));
            }
            if res.published {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::from(3))
            }
        }
        Commands::Devices { json } => {
            let out = run_devices()?;
            if json {
                let s = serde_json::to_string_pretty(&out)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", format_devices_human(&out));
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::RoomReport {
            profile,
            seed,
            out,
            title,
            config,
            dac,
            mic,
            cal_direct,
            cal_vertical,
            mic_angle,
            position_label,
            position,
            geometry,
            start_hz,
            level_dbfs,
            duration,
            playback_gain_db,
            offline,
            simulate_seed,
            confirm_playback,
            through_player,
            timing_ref,
            json,
        } => {
            let rep = run_room_report(&RoomReportArgs {
                profile_dir: profile,
                seed_inputs: seed,
                out_dir: out,
                title,
                config_path: config,
                dac_filter: dac,
                mic_filter: mic,
                cal_direct_path: cal_direct,
                cal_vertical_path: cal_vertical,
                mic_angle_deg: mic_angle,
                position_label,
                position_m: position
                    .as_deref()
                    .map(|s| parse_vec3_csv(s, "--position"))
                    .transpose()?,
                geometry: geometry.to_override()?,
                sweep_start_hz: start_hz,
                sweep_level_dbfs: level_dbfs,
                sweep_duration_s: duration,
                playback_gain_db,
                offline,
                simulate_seed,
                confirm_playback,
                through_player,
                timing_ref,
                guard_existing_dir: true,
            })?;
            if json {
                let s = serde_json::to_string_pretty(&rep)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", format_room_report_human(&rep));
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::PlanMeasurements {
            config,
            geometry,
            goal,
            null_hz,
            json,
        } => {
            let plan = run_plan_measurements(&PlanMeasurementsArgs {
                config_path: config,
                geometry: geometry.to_override()?,
                goal: goal.into(),
                flagged_null_hz: null_hz,
            })?;
            if json {
                let s = serde_json::to_string_pretty(&plan)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", format_plan_measurements_human(&plan));
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::PanelExperimentPlan {
            seed,
            config,
            geometry,
            state,
            round,
            max_candidates,
            timing_ref,
            force,
            json,
        } => {
            let exp = run_panel_experiment_plan(&PanelExperimentPlanArgs {
                seed_inputs: seed,
                config_path: config,
                geometry: geometry.to_override()?,
                state_path: state,
                panel_round: round,
                max_candidates,
                timing_ref,
                placed_panels: Vec::new(),
                force,
            })?;
            if json {
                let s = serde_json::to_string_pretty(&exp)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", format_panel_experiment_human(&exp));
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::PanelExperimentRecord {
            state,
            candidate_id,
            baseline,
            candidate,
            config,
            geometry,
            timing_ref,
            json,
        } => {
            let exp = run_panel_experiment_record(&PanelExperimentRecordArgs {
                state_path: state,
                candidate_id,
                baseline_inputs: baseline,
                candidate_inputs: candidate,
                config_path: config,
                geometry: geometry.to_override()?,
                timing_ref,
                spatial_variance_delta_db: 0.0,
            })?;
            if json {
                let s = serde_json::to_string_pretty(&exp)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", format_panel_experiment_human(&exp));
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::AgentGuide { json } => {
            let out = run_agent_guide();
            if json {
                let s = serde_json::to_string_pretty(&out)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", out.markdown_guide);
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Config { action } => match action {
            ConfigSubcommand::Path => {
                match crate::commands::resolve_effective_config_path(None)? {
                    Some((p, src)) => println!("{} ({src})", p.display()),
                    None => match crate::commands::default_user_config_path() {
                        Some(p) => println!("{} (not created)", p.display()),
                        None => {
                            return Err("could not determine OS user config directory".to_string());
                        }
                    },
                }
                Ok(ExitCode::SUCCESS)
            }
            ConfigSubcommand::Show => {
                print!("{}", format_config_show()?);
                Ok(ExitCode::SUCCESS)
            }
            ConfigSubcommand::Init { user, out, force } => {
                let target = if user {
                    Some(crate::commands::default_user_config_path().ok_or_else(|| {
                        "could not determine OS user config directory".to_string()
                    })?)
                } else {
                    out
                };
                if let Some(ref p) = target
                    && let Some(parent) = p.parent()
                {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        format!("failed to create config dir '{}': {e}", parent.display())
                    })?;
                }
                let text = run_config_init(target.as_deref(), force)?;
                if let Some(path) = target {
                    println!("wrote default config to {}", path.display());
                } else {
                    print!("{text}");
                }
                Ok(ExitCode::SUCCESS)
            }
        },
        Commands::ConfigInit { out, force } => {
            let text = run_config_init(out.as_deref(), force)?;
            if let Some(path) = out {
                println!("wrote default config to {}", path.display());
            } else {
                print!("{text}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Init { dir, demo, force } => {
            setup::run_init(dir.as_deref(), demo, force)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Doctor { json } => {
            let rep = setup::run_doctor();
            if json {
                let s = serde_json::to_string_pretty(&rep)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", setup::format_doctor_human(&rep));
            }
            Ok(if rep.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Commands::Docs { topic } => {
            setup::run_docs(topic.as_deref())?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Licenses => {
            setup::run_licenses();
            Ok(ExitCode::SUCCESS)
        }
        Commands::Mcp { xo_root } => {
            mcp::run_stdio_server(xo_root)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Xo(args) => xo_commands::dispatch_xo(args),
    }
}
