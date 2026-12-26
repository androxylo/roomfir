// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! CLI subcommands for crossover development projects (`roomfir xo ...`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Subcommand, ValueEnum};
use roomfir_core::io::cal::MicCalibration;
use roomfir_core::xover::XO_PROJECT_SCHEMA;
use roomfir_core::xover::bands::derive_band_plan;
use roomfir_core::xover::capture::{
    DEFAULT_XO_CAPTURE_DURATION_S, DEFAULT_XO_CAPTURE_END_HZ, DEFAULT_XO_CAPTURE_LEVEL_DBFS,
    DEFAULT_XO_CAPTURE_START_HZ, DEFAULT_XO_DETAIL_DURATION_S, DEFAULT_XO_PLAYBACK_GAIN_DB,
    HARD_MAX_XO_LEVEL_DBFS, XoCaptureRequest, build_capture_wiring_prompt,
    capture_xo_measurement_live, validate_capture_request_with_store,
};
use roomfir_core::xover::compare::{compare_measurements, evaluate_iteration_verdict};
use roomfir_core::xover::crossover::evaluate_crossover;
use roomfir_core::xover::describe::describe_state;
use roomfir_core::xover::digest::{
    compute_and_store_digest, format_digest_detail, load_curves, load_digest,
};
use roomfir_core::xover::impedance_fit::estimate_driver_impedance;
use roomfir_core::xover::ingest::{
    ImportMappingItem, import_measurements, list_measurements, load_measurement_meta,
};
use roomfir_core::xover::null_test::evaluate_null_test;
use roomfir_core::xover::pair::evaluate_pair_match;
use roomfir_core::xover::pair_fir::{
    PairFirRequest, PairFirTargetMode, design_pair_matching_fir, verify_pair_fir,
};
use roomfir_core::xover::plan::{build_measurement_plan, project_status, suggest_next_steps};
use roomfir_core::xover::problems::{
    load_problems_ledger, reconcile_problems_for_digest, update_problem_status,
};
use roomfir_core::xover::provenance::now_utc_iso8601;
use roomfir_core::xover::repo::{
    LfsPolicy, RepoGitConfig, XoRepoConfig, init_projects_repo, resolve_xo_root, sync_projects_repo,
};
use roomfir_core::xover::report::generate_xo_report;
use roomfir_core::xover::schema::{
    AuthorKind, BandPlanSpec, ChangeOp, CrossoverPoint, DetailLevel, DriverSpec,
    MeasurementDefaults, MeasurementKind, MicPosition, ProblemStatus, ProjectGoals, Side,
    SpeakerSpec, TargetGoal, TargetGoalKind, TimingBasis, VerdictPriority, XoProject,
    xo_measurement_json_schema, xo_project_json_schema, xo_state_json_schema,
};
use roomfir_core::xover::session::start_session;
use roomfir_core::xover::simulate::{compute_sensitivity, predict_what_if, simulate_state};
use roomfir_core::xover::store::XoProjectStore;
use roomfir_core::xover::validate::{ValidationReport, validate_yaml_file};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliSide {
    Left,
    Right,
}

impl From<CliSide> for Side {
    fn from(s: CliSide) -> Self {
        match s {
            CliSide::Left => Side::Left,
            CliSide::Right => Side::Right,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliLfsPolicy {
    Required,
    Preferred,
    Off,
}

impl From<CliLfsPolicy> for LfsPolicy {
    fn from(p: CliLfsPolicy) -> Self {
        match p {
            CliLfsPolicy::Required => LfsPolicy::Required,
            CliLfsPolicy::Preferred => LfsPolicy::Preferred,
            CliLfsPolicy::Off => LfsPolicy::Off,
        }
    }
}

#[derive(Debug, Args)]
pub struct XoCliArgs {
    #[command(subcommand)]
    pub command: XoCommands,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Subcommand)]
pub enum XoCommands {
    /// Initialize (or adopt) a dedicated crossover projects git repository (§3.1–3.2).
    RepoInit {
        /// Path to the projects repository directory (never inside the roomfir code repo).
        path: PathBuf,
        /// Git LFS policy (`required`, `preferred`, or `off`).
        #[arg(long, value_enum, default_value_t = CliLfsPolicy::Preferred)]
        lfs: CliLfsPolicy,
        /// Disable automatic git commits on mutating calls.
        #[arg(long)]
        no_auto_commit: bool,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Run public-repo hygiene scan and optionally sync (`pull --rebase` + `push`) the projects repo.
    RepoSync {
        /// Projects repo root (falls back to ROOMFIR_XO_ROOT / Windows default).
        #[arg(long)]
        xo_root: Option<PathBuf>,
        /// Scan only without running git pull/push.
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Initialize a new crossover project (`<slug>.xoproj/`) with left/right baseline states.
    Init {
        /// Project folder slug (NTFS-safe `[A-Za-z0-9._-]`, e.g. `bookshelf-v2`).
        slug: String,
        /// Human-readable project display name (defaults to slug).
        #[arg(long)]
        name: Option<String>,
        /// Projects repo root directory (overrides ROOMFIR_XO_ROOT / Windows default).
        #[arg(long)]
        xo_root: Option<PathBuf>,
        /// Comma-separated speaker ways ordered low-to-high (1..=3, default `woofer,tweeter`).
        #[arg(long, default_value = "woofer,tweeter")]
        ways: String,
        /// Optional comma-separated explicit roles matching `--ways` (`woofer`, `midrange`, `tweeter`, `fullrange`).
        #[arg(long)]
        roles: Option<String>,
        /// Default crossover target frequency in Hz (default 2200).
        #[arg(long, default_value_t = 2200.0)]
        xo_hz: f64,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Manage immutable crossover states (`create`, `list`, `diff`, `describe`, `activate`, `promote`, `abandon`, `mirror`).
    State {
        #[command(subcommand)]
        command: XoStateCommands,
    },
    /// Validate a crossover state YAML (`roomfir.xo_state/1`) or project YAML (`roomfir.xo_project/1`).
    Validate {
        /// Path to the YAML file to validate (`state.yaml` or `project.yaml`).
        file: PathBuf,
        /// Optional `project.yaml` to cross-check driver and crossover references when validating a state.
        #[arg(long)]
        project: Option<PathBuf>,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Evaluate a reverse-polarity null test measurement (`Mxxxx`) and update its digest (§6.4).
    Null {
        /// Project path or bare project name.
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        /// Null measurement ID (`Mxxxx`).
        measurement: String,
        /// Optional explicit paired summed/pair_sum measurement ID.
        #[arg(long)]
        sum: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Evaluate crossover acoustic frequency, slopes, timing fit, and phase tracking (§6.5).
    XoEval {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        #[arg(long, value_enum)]
        side: CliSide,
        #[arg(long)]
        state: String,
        #[arg(long)]
        crossover: Option<String>,
        #[arg(long)]
        position: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Emit JSON Schema (Draft 2020-12) for `project`, `state`, or `measurement`.
    Schema {
        /// Which schema to emit: `state`, `project`, or `measurement`.
        #[arg(default_value = "state")]
        kind: String,
    },
    /// Show project status (active/champion states, open problems, stale digests, missing measurements).
    Status {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Import measurement file(s) using a JSON mappings array and compute digests immediately.
    Import {
        /// Project path or bare project name.
        #[arg(long)]
        project: String,
        /// Optional projects root for resolving bare project names.
        #[arg(long)]
        xo_root: Option<PathBuf>,
        /// Source file (.mdat, .wav, .txt, .frd, or .zma).
        file: PathBuf,
        /// JSON array of ImportMappingItem objects.
        #[arg(long)]
        mappings_json: Option<String>,
        /// Alternative: path to a JSON file containing the ImportMappingItem array (avoids PowerShell quote stripping).
        #[arg(long)]
        mappings_file: Option<PathBuf>,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Live single-channel crossover measurement capture (requires --confirm-playback; enforces D11 800 Hz tweeter floor).
    Capture {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        #[arg(long, value_enum)]
        side: CliSide,
        #[arg(long)]
        state: Option<String>,
        #[arg(long)]
        session: Option<String>,
        /// Measurement kind (summed, driver_solo, null_reverse, driver_naked, naked_probe, ...).
        #[arg(long)]
        kind: String,
        /// Comma-separated active ways (e.g. `woofer,tweeter` or `tweeter`).
        #[arg(long)]
        ways: String,
        #[arg(long)]
        crossover: Option<String>,
        /// Optional polarity overrides for null_reverse (repeatable: `--polarity-override tweeter=inverted`, F-7).
        #[arg(long = "polarity-override")]
        polarity_override: Vec<String>,
        /// Optional probe resistor JSON for naked_probe (e.g. `'{"R":"10R","measured":"9.98R"}'`).
        #[arg(long)]
        probe_json: Option<String>,
        /// Optional driver mounting for naked/probe captures (`in_cabinet`, `baffle`, `bench`).
        #[arg(long)]
        mounting: Option<String>,
        /// Optional FIR filter ID (`Fxxxx`) when verifying a matched pair through convolution (F-7).
        #[arg(long)]
        fir: Option<String>,
        /// Optional measurement ID (`Mxxxx`) this capture repeats for repeatability tracking (F-7).
        #[arg(long)]
        repeat_of: Option<String>,
        #[arg(long)]
        position: Option<String>,
        #[arg(long, default_value_t = DEFAULT_XO_CAPTURE_START_HZ)]
        start_hz: f64,
        #[arg(long, default_value_t = DEFAULT_XO_CAPTURE_END_HZ)]
        end_hz: f64,
        #[arg(long, default_value_t = DEFAULT_XO_CAPTURE_DURATION_S)]
        duration_s: f64,
        #[arg(long, allow_hyphen_values = true, default_value_t = DEFAULT_XO_CAPTURE_LEVEL_DBFS)]
        level_dbfs: f64,
        /// Enable REW-style opposite-channel acoustic timing reference chirp.
        #[arg(long)]
        acoustic_timing_ref: bool,
        #[arg(long)]
        dac: Option<String>,
        #[arg(long)]
        mic: Option<String>,
        #[arg(long)]
        cal: Option<PathBuf>,
        #[arg(long)]
        mic_angle: Option<f64>,
        /// Skip the second detailed crossover-region sweep (default: run both broadband + detailed XO pass).
        #[arg(long)]
        no_xo_detail: bool,
        /// Duration in seconds for the detailed crossover-region sweep (default 4.0 s).
        #[arg(long, default_value_t = DEFAULT_XO_DETAIL_DURATION_S)]
        xo_detail_duration_s: f64,
        /// Print bench wiring prompt without playing audio.
        #[arg(long)]
        plan_only: bool,
        /// Explicitly authorize live WASAPI audio playback.
        #[arg(long)]
        confirm_playback: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show (or compute) a measurement digest.
    Digest {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        measurement: String,
        #[arg(long, default_value = "brief")]
        detail: String,
        #[arg(long)]
        json: bool,
    },
    /// Show compact decimated curves (points <= 200) for a measurement.
    Curves {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        measurement: String,
        #[arg(long, default_value_t = 100)]
        points: usize,
        #[arg(long)]
        json: bool,
    },
    /// Compare two measurements (`Mxxxx`) or two states (`Sxxxx`).
    Compare {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        a: String,
        b: String,
        #[arg(long)]
        position: Option<String>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
    /// Compute combined iteration verdict for the active state against its parent.
    Verdict {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        #[arg(long, value_enum)]
        side: Option<CliSide>,
        #[arg(long)]
        state: Option<String>,
        #[arg(long)]
        position: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List open/all problems or update a problem status (`accepted`/`wontfix`).
    Problems {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        #[arg(long)]
        problem_id: Option<String>,
        #[arg(long)]
        set_status: Option<String>,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Print the deterministic bench measurement plan for a side's active state.
    Plan {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        #[arg(long, value_enum, default_value_t = CliSide::Left)]
        side: CliSide,
        #[arg(long)]
        position: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Print heuristic next-step suggestions for a side.
    Suggest {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        #[arg(long, value_enum, default_value_t = CliSide::Left)]
        side: CliSide,
        #[arg(long)]
        json: bool,
    },
    /// Run informational L/R pair match analysis with driver/network decomposition (D12).
    PairMatch {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        #[arg(long)]
        position: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Start a bench measurement session (requests naked control sweep first, D4).
    SessionStart {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        #[arg(long, value_enum)]
        side: CliSide,
        #[arg(long)]
        position: Option<String>,
        #[arg(long)]
        notes: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Record a note or listening impression.
    Note {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        text: String,
        #[arg(long, value_enum)]
        side: Option<CliSide>,
        #[arg(long)]
        state: Option<String>,
        #[arg(long)]
        measurement: Option<String>,
        #[arg(long)]
        rating: Option<u8>,
        #[arg(long)]
        json: bool,
    },
    /// Attach a hashed photo/file to the project.
    Attach {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        file: PathBuf,
        #[arg(long)]
        caption: String,
        #[arg(long, value_enum)]
        side: Option<CliSide>,
        #[arg(long)]
        state: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Run §6.3 relative-delay timing fit for a state/crossover/position.
    TimingFit {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        #[arg(long, value_enum)]
        side: CliSide,
        #[arg(long)]
        state: String,
        #[arg(long)]
        crossover: Option<String>,
        #[arg(long)]
        position: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Simulate electrical transfer, speaker Z_in / EPDR, and part stress (§8.1).
    Simulate {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        #[arg(long)]
        state: String,
        #[arg(long)]
        drive_vrms: Option<f64>,
        #[arg(long)]
        json: bool,
    },
    /// Predict acoustic delta & null depth for candidate ops before soldering (§8.1).
    WhatIf {
        /// Project path or bare project name.
        #[arg(long)]
        project: String,
        /// Optional projects root for resolving bare project names.
        #[arg(long)]
        xo_root: Option<PathBuf>,
        /// Parent state ID (e.g. `S0001`).
        #[arg(long)]
        parent: String,
        /// JSON array of ChangeOp objects.
        #[arg(long)]
        ops_json: Option<String>,
        /// Alternative: path to a JSON file containing the ChangeOp array (avoids PowerShell quote stripping).
        #[arg(long)]
        ops_file: Option<PathBuf>,
        /// Optional mic position label (defaults to project default).
        #[arg(long)]
        position: Option<String>,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Rank passive components by sensitivity d(metric)/d(ln(value)) (§8.1).
    Sensitivity {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        #[arg(long)]
        state: String,
        #[arg(long, default_value = "null_freq_hz")]
        metric: String,
        #[arg(long)]
        band: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Fit driver unit parametric impedance model Z(f) with CIs & probe suggestions (§8.2).
    ImpedanceEstimate {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        #[arg(long, value_enum, default_value_t = CliSide::Left)]
        side: CliSide,
        #[arg(long)]
        way: String,
        #[arg(long)]
        position: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Generate Markdown report + SVG charts for the project or a specific state.
    Report {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        #[arg(long, value_enum)]
        side: Option<CliSide>,
        #[arg(long)]
        state: Option<String>,
        #[arg(long)]
        out_dir: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Design (or verify) final L/R matching FIR convolution filters from champions (X12, D12).
    PairFir {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        #[arg(long)]
        left_state: Option<String>,
        #[arg(long)]
        right_state: Option<String>,
        #[arg(long)]
        position: Option<String>,
        #[arg(long, default_value_t = 3.0)]
        max_correction_db: f64,
        #[arg(long, default_value = "average")]
        target_mode: String,
        #[arg(long)]
        linear_phase: bool,
        #[arg(long)]
        force_ignore_network_fault: bool,
        /// Optional FIR ID (`F0001`) to verify measured fir-tagged summed imports instead of designing.
        #[arg(long)]
        verify: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum XoStateCommands {
    /// Create a new immutable child state by applying JSON-encoded ops (or full state YAML).
    Create {
        /// Project path or bare project name.
        #[arg(long)]
        project: String,
        /// Optional projects root for resolving bare project names.
        #[arg(long)]
        xo_root: Option<PathBuf>,
        /// Parent state ID (e.g. `S0001`). Required when using `--ops-json`.
        #[arg(long)]
        parent: Option<String>,
        /// Short human-readable title for the new state.
        #[arg(long, default_value = "State update")]
        title: String,
        /// JSON array of ChangeOp objects (e.g. `[{"op":"set_polarity","way":"tweeter","to":"inverted"}]`).
        #[arg(long)]
        ops_json: Option<String>,
        /// Alternative: path to a JSON file containing the ChangeOp array (avoids PowerShell quote stripping).
        #[arg(long)]
        ops_file: Option<PathBuf>,
        /// Alternative: path to a full state YAML file (diff computed automatically from parent).
        #[arg(long)]
        from_yaml: Option<PathBuf>,
        /// Optional AI/human rationale recorded in the state.
        #[arg(long)]
        rationale: Option<String>,
        /// Optional hypothesis recorded in `change.hypothesis`.
        #[arg(long)]
        hypothesis: Option<String>,
        /// Do not update `active_state` to the new state.
        #[arg(long)]
        no_activate: bool,
        /// Explicitly allow creating a no-op state with an empty ops list (F-6).
        #[arg(long)]
        allow_noop: bool,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// List states in the project (optionally filtered by side).
    List {
        /// Project path or bare project name.
        #[arg(long)]
        project: String,
        /// Optional projects root for resolving bare project names.
        #[arg(long)]
        xo_root: Option<PathBuf>,
        /// Optional side filter (`left` or `right`).
        #[arg(long, value_enum)]
        side: Option<CliSide>,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Compute structural diff between two states (same-side or cross-side).
    Diff {
        /// Project path or bare project name.
        #[arg(long)]
        project: String,
        /// Optional projects root for resolving bare project names.
        #[arg(long)]
        xo_root: Option<PathBuf>,
        /// Source state ID.
        from: String,
        /// Target state ID.
        to: String,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Get a state's YAML and circuit description.
    Get {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Describe a state's circuit in natural language and ASCII ladder form.
    Describe {
        /// Project path or bare project name.
        #[arg(long)]
        project: String,
        /// Optional projects root for resolving bare project names.
        #[arg(long)]
        xo_root: Option<PathBuf>,
        /// State ID (e.g. `S0001`).
        id: String,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Mark a state as the bench `active_state` for its side.
    Activate {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Promote a state to `champion_state` for its side.
    Promote {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Mark a state as `abandoned`.
    Abandon {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        id: String,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Mirror a state from one side onto the opposite side (§5.7).
    Mirror {
        #[arg(long)]
        project: String,
        #[arg(long)]
        xo_root: Option<PathBuf>,
        #[arg(long)]
        from: String,
        #[arg(long, value_enum)]
        to_side: CliSide,
        /// Copy LCR measured values from source instead of preserving target side's measured values.
        #[arg(long)]
        copy_measured: bool,
        #[arg(long)]
        json: bool,
    },
}

fn config_xo_root_from_toml() -> Option<PathBuf> {
    let cwd_toml = Path::new("roomfir.toml");
    if cwd_toml.is_file()
        && let Ok(cfg) = roomfir_core::config::RoomfirConfig::load(cwd_toml)
        && let Some(p) = cfg.xo.projects_root
        && !p.trim().is_empty()
    {
        return Some(PathBuf::from(p));
    }
    None
}

fn open_store(project: &str, xo_root: Option<&Path>) -> Result<XoProjectStore, String> {
    let toml_root = config_xo_root_from_toml();
    let resolved_root = match xo_root {
        Some(p) => Some(p.to_path_buf()),
        None => resolve_xo_root(None, None, toml_root.as_deref())
            .ok()
            .map(|r| r.path),
    };
    let dir = XoProjectStore::resolve_project_dir(project, resolved_root.as_deref())?;
    XoProjectStore::open(&dir)
}

pub fn dispatch_xo(args: XoCliArgs) -> Result<ExitCode, String> {
    match args.command {
        XoCommands::RepoInit {
            path,
            lfs,
            no_auto_commit,
            json,
        } => {
            let cfg = XoRepoConfig {
                git: RepoGitConfig {
                    auto_commit: !no_auto_commit,
                    auto_push: false,
                    lfs: lfs.into(),
                },
                ..XoRepoConfig::default()
            };
            let res = init_projects_repo(&path, Some(cfg))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!(
                    "Initialized projects repo at {} (git={}, lfs={})",
                    res.root.display(),
                    res.git_initialized,
                    res.lfs_available
                );
                for w in &res.warnings {
                    println!("  [WARN] {w}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::RepoSync {
            xo_root,
            dry_run,
            json,
        } => {
            let toml_root = config_xo_root_from_toml();
            let resolved = resolve_xo_root(xo_root.as_deref(), None, toml_root.as_deref())?;
            let res = sync_projects_repo(&resolved.path, dry_run)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("{}", res.summary);
                for h in &res.hygiene_findings {
                    println!("  [HYGIENE] {} @ {}: {}", h.rule, h.location, h.excerpt);
                }
            }
            if res.hygiene_findings.is_empty() {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::from(2))
            }
        }
        XoCommands::Init {
            slug,
            name,
            xo_root,
            ways,
            roles,
            xo_hz,
            json,
        } => {
            let toml_root = config_xo_root_from_toml();
            let resolved = resolve_xo_root(xo_root.as_deref(), None, toml_root.as_deref())?;
            let way_list: Vec<String> = ways
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let role_list = match roles {
                Some(raw) => Some(parse_way_roles_csv(&raw)?),
                None => None,
            };
            let (proj, mut init_warnings) = build_quick_init_project_with_roles(
                &slug,
                name.as_deref(),
                None,
                way_list,
                role_list.as_deref(),
                xo_hz,
            )?;

            let mut res =
                XoProjectStore::init(&resolved.path, &slug, proj, None, None, AuthorKind::Cli)?;
            init_warnings.append(&mut res.warnings);
            res.warnings = init_warnings;
            let out = serde_json::json!({
                "project_dir": res.value.root().to_string_lossy(),
                "slug": res.value.slug(),
                "root_source": resolved.source,
                "active_state": { "left": "S0001", "right": "S0002" },
                "commit": res.commit,
                "warnings": res.warnings,
            });
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&out)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!(
                    "Initialized project '{}' at {}",
                    res.value.slug(),
                    res.value.root().display()
                );
                for w in &res.warnings {
                    println!("  [WARN] {w}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::State { command } => dispatch_xo_state(command),
        XoCommands::Validate {
            file,
            project,
            json,
        } => {
            let report = validate_yaml_file(&file, project.as_deref())?;
            if json {
                let s = serde_json::to_string_pretty(&report)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", format_validation_human(&file, &report));
            }
            if report.valid {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::from(2))
            }
        }
        XoCommands::Null {
            project,
            xo_root,
            measurement,
            sum,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let res = evaluate_null_test(&store, &measurement, sum.as_deref(), AuthorKind::Cli)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!(
                    "Null {}: f={:.0} Hz, depth={:.1} dB, equiv_err={:.1} deg, shape={:?}",
                    res.crossover,
                    res.null_freq_hz,
                    res.null_depth_db,
                    res.equiv_phase_error_deg,
                    res.shape
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::XoEval {
            project,
            xo_root,
            side,
            state,
            crossover,
            position,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let proj = store.load_project()?;
            let xo_id = cli_resolve_crossover(crossover, &proj)?;
            let pos = cli_resolve_position(position, &proj);
            let res =
                evaluate_crossover(&store, side.into(), &state, &xo_id, &pos, AuthorKind::Cli)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                let sa = res
                    .summary
                    .slope_a_db_oct
                    .map(|v| format!("{v:.1}"))
                    .unwrap_or_else(|| "n/a".to_string());
                let sb = res
                    .summary
                    .slope_b_db_oct
                    .map(|v| format!("{v:.1}"))
                    .unwrap_or_else(|| "n/a".to_string());
                println!(
                    "Crossover {} ({}): xo={:.0} Hz, level={:.1} dB, slopes={sa}/{sb} dB/oct, phase_diff={:?} deg (basis={:?})",
                    res.summary.crossover,
                    state,
                    res.summary.acoustic_xo_hz,
                    res.summary.level_at_xo_db,
                    res.summary.phase_diff_at_xo_deg,
                    res.summary.timing_basis
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::Schema { kind } => {
            let schema = match kind.as_str() {
                "state" => xo_state_json_schema(),
                "project" => xo_project_json_schema(),
                "measurement" => xo_measurement_json_schema(),
                other => {
                    return Err(format!(
                        "unknown schema kind '{other}'; expected 'state', 'project', or 'measurement'"
                    ));
                }
            };
            let s = serde_json::to_string_pretty(&schema)
                .map_err(|e| format!("JSON serialize failed: {e}"))?;
            println!("{s}");
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::Status {
            project,
            xo_root,
            json,
        } => {
            let toml_root = config_xo_root_from_toml();
            let resolved = resolve_xo_root(xo_root.as_deref(), None, toml_root.as_deref()).ok();
            let store = open_store(&project, xo_root.as_deref())?;
            let rep = project_status(&store, resolved.map(|r| r.source))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rep)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("{}", rep.summary);
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::Import {
            project,
            xo_root,
            file,
            mappings_json,
            mappings_file,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let raw_mappings = read_json_arg(
                mappings_json,
                mappings_file,
                "--mappings-json",
                "--mappings-file",
            )?
            .ok_or_else(|| "xo import requires --mappings-json or --mappings-file".to_string())?;
            let mappings: Vec<ImportMappingItem> = serde_json::from_str(&raw_mappings)
                .map_err(|e| format!("invalid mappings JSON: {e}"))?;
            let res = import_measurements(&store, &file, &mappings, AuthorKind::Cli)?;
            let proj = store.load_project()?;
            let bands = derive_band_plan(&proj);
            for meta in &res.value {
                match compute_and_store_digest(&store, &meta.id, false, AuthorKind::Cli) {
                    Ok(run) => {
                        if let Err(e) = reconcile_problems_for_digest(
                            &store,
                            &run.digest,
                            &proj,
                            &bands,
                            AuthorKind::Cli,
                        ) {
                            eprintln!(
                                "warning: problem reconciliation failed for {}: {e}",
                                meta.id
                            );
                        }
                    }
                    Err(e) => {
                        eprintln!("warning: digest computation failed for {}: {e}", meta.id);
                    }
                }
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("Imported {} measurement(s).", res.value.len());
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::Capture {
            project,
            xo_root,
            side,
            state,
            session,
            kind,
            ways,
            crossover,
            polarity_override,
            probe_json,
            mounting,
            fir,
            repeat_of,
            position,
            start_hz,
            end_hz,
            duration_s,
            level_dbfs,
            acoustic_timing_ref,
            dac,
            mic,
            cal,
            mic_angle,
            no_xo_detail,
            xo_detail_duration_s,
            plan_only,
            confirm_playback,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let proj = store.load_project()?;
            let kind_val: MeasurementKind =
                serde_json::from_value(serde_json::Value::String(kind.clone()))
                    .map_err(|_| format!("invalid --kind '{kind}'"))?;
            let active_ways: Vec<String> = ways
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let s_side: Side = side.into();
            let resolved_state = state.or_else(|| {
                if !kind_val.is_networkless() {
                    proj.active_state.get(&s_side).cloned().flatten()
                } else {
                    None
                }
            });
            let mut pol_map = BTreeMap::new();
            for entry in &polarity_override {
                let (w, p_str) = entry.split_once('=').ok_or_else(|| {
                    format!("invalid --polarity-override '{entry}' (expected way=normal|inverted)")
                })?;
                let p_val: roomfir_core::xover::schema::Polarity =
                    serde_json::from_value(serde_json::Value::String(p_str.trim().to_string()))
                        .map_err(|_| {
                            format!("invalid polarity '{p_str}' in --polarity-override (expected normal|inverted)")
                        })?;
                pol_map.insert(w.trim().to_string(), p_val);
            }
            let probe = match probe_json {
                Some(ref raw) => Some(
                    serde_json::from_str(raw).map_err(|e| format!("invalid --probe-json: {e}"))?,
                ),
                None => None,
            };
            let mounting_val = match mounting {
                Some(ref raw) => Some(
                    serde_json::from_value(serde_json::Value::String(raw.clone())).map_err(
                        |_| {
                            format!(
                                "invalid --mounting '{raw}' (expected in_cabinet|free_air|baffle)"
                            )
                        },
                    )?,
                ),
                None => None,
            };
            let resolved_pos = cli_resolve_position(position, &proj);
            let resolved_xo = crossover.or_else(|| {
                if matches!(
                    kind_val,
                    MeasurementKind::NullReverse | MeasurementKind::PairSum
                ) {
                    proj.crossovers.first().map(|c| c.id.clone())
                } else {
                    None
                }
            });
            let req = XoCaptureRequest {
                side: s_side,
                state: resolved_state.clone(),
                session,
                kind: kind_val,
                active_ways,
                inactive_handling: Default::default(),
                polarity_override: pol_map,
                crossover: resolved_xo,
                position: resolved_pos,
                angle: None,
                mounting: mounting_val,
                probe,
                fir,
                repeat_of,
                conditions: None,
                start_hz,
                end_hz,
                duration_s,
                level_dbfs,
                max_level_dbfs: HARD_MAX_XO_LEVEL_DBFS,
                playback_gain_db: DEFAULT_XO_PLAYBACK_GAIN_DB,
                acoustic_timing_ref,
                excitation_channel: None,
                confirm_playback,
                mic_angle_deg: mic_angle,
                xo_detail_sweep: !no_xo_detail,
                xo_detail_duration_s,
            };
            if plan_only {
                let st_obj = match resolved_state.as_deref() {
                    Some(sid) => Some(store.load_state(sid)?),
                    None => None,
                };
                let check = validate_capture_request_with_store(
                    Some(&store),
                    &proj,
                    st_obj.as_ref(),
                    &req,
                )?;
                let (prompt, prompt_safety) =
                    build_capture_wiring_prompt(&proj, st_obj.as_ref(), &req);
                let safety = check.safety_note.or(prompt_safety);
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "wiring_prompt": prompt,
                            "safety_note": safety,
                            "effective_start_hz": check.effective_start_hz,
                            "tweeter_floor_clamped": check.tweeter_floor_clamped,
                            "confirm_playback_required": true
                        }))
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                    );
                } else {
                    println!("{prompt}");
                    if let Some(s) = safety {
                        println!("[SAFETY] {s}");
                    }
                }
                return Ok(ExitCode::SUCCESS);
            }
            let cal_opt = match cal {
                Some(p) => Some(MicCalibration::load(&p)?),
                None => None,
            };
            let res = capture_xo_measurement_live(
                &store,
                &req,
                dac.as_deref(),
                mic.as_deref(),
                cal_opt.as_ref(),
                AuthorKind::Cli,
            )?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!(
                    "Captured {} ({:?}, SNR={:.1} dB, start={:.0} Hz)",
                    res.value.measurement.id,
                    res.value.measurement.kind,
                    res.value.capture.snr_db,
                    res.value.capture.sweep_start_hz
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::Digest {
            project,
            xo_root,
            measurement,
            detail,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let d = match load_digest(&store, &measurement) {
                Ok(d) => d,
                Err(_) => {
                    compute_and_store_digest(&store, &measurement, false, AuthorKind::Cli)?.digest
                }
            };
            let lvl = match detail.as_str() {
                "brief" => DetailLevel::Brief,
                "normal" => DetailLevel::Normal,
                "full" => DetailLevel::Full,
                other => return Err(format!("invalid --detail '{other}' (brief|normal|full)")),
            };
            let out = format_digest_detail(&d, lvl, None);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&out)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!(
                    "Digest {} ({:?}): ref={:.1} dB, {} evaluation band(s), {} feature(s)",
                    out.measurement,
                    out.kind,
                    out.facts.ref_level_db,
                    out.evaluation.bands.len(),
                    out.facts.features.len()
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::Curves {
            project,
            xo_root,
            measurement,
            points,
            json,
        } => {
            if points == 0 || points > 200 {
                return Err(format!("--points must be in 1..=200 (got {points})"));
            }
            let store = open_store(&project, xo_root.as_deref())?;
            let curves = match load_curves(&store, &measurement) {
                Ok(c) => c,
                Err(_) => {
                    compute_and_store_digest(&store, &measurement, false, AuthorKind::Cli)?;
                    load_curves(&store, &measurement)?
                }
            };
            let step_rows: Vec<_> = if curves.rows.len() <= points {
                curves.rows.iter().collect()
            } else {
                let last = curves.rows.len() - 1;
                (0..points)
                    .map(|i| &curves.rows[(i * last) / (points - 1).max(1)])
                    .collect()
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&step_rows)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("Curves {}: {} point(s)", measurement, step_rows.len());
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::Compare {
            project,
            xo_root,
            a,
            b,
            position,
            force,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let proj = store.load_project()?;
            let (ma, mb) = if a.starts_with('M') && b.starts_with('M') {
                (a, b)
            } else if a.starts_with('S') && b.starts_with('S') {
                let pos = cli_resolve_position(position, &proj);
                let all = list_measurements(&store)?;
                let pick = |sid: &str| -> Result<String, String> {
                    all.iter()
                        .rev()
                        .find(|m| {
                            m.state.as_deref() == Some(sid)
                                && m.kind == MeasurementKind::Summed
                                && m.position == pos
                        })
                        .map(|m| m.id.clone())
                        .ok_or_else(|| {
                            format!("no summed measurement for state '{sid}' at '{pos}'")
                        })
                };
                (pick(&a)?, pick(&b)?)
            } else {
                return Err(
                    "arguments 'a' and 'b' must both be measurement IDs (Mxxxx) or both be state IDs (Sxxxx)"
                        .to_string(),
                );
            };
            let _ = load_measurement_meta(&store, &ma)?;
            let res = compare_measurements(&store, &ma, &mb, force, None, AuthorKind::Cli)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!(
                    "Comparison {}: {:?} (confidence={:?})",
                    res.value.id, res.value.verdict, res.value.confidence
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::Verdict {
            project,
            xo_root,
            side,
            state,
            position,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let proj = store.load_project()?;
            let sb = match state {
                Some(s_id) => s_id,
                None => {
                    let s: Side = side.map(Into::into).unwrap_or(Side::Left);
                    proj.active_state
                        .get(&s)
                        .cloned()
                        .flatten()
                        .ok_or_else(|| format!("no active state on side '{}'", s.as_str()))?
                }
            };
            let st_b = store.load_state(&sb)?;
            let s: Side = side.map(Into::into).or(st_b.side).unwrap_or(Side::Left);
            let sa = st_b
                .parent
                .ok_or_else(|| format!("state '{sb}' has no parent"))?;
            let pos = cli_resolve_position(position, &proj);
            let rep = evaluate_iteration_verdict(&store, s, &sa, &sb, &pos, AuthorKind::Cli)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rep)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("{}", rep.summary);
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::Problems {
            project,
            xo_root,
            problem_id,
            set_status,
            note,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            if let Some(pid) = problem_id {
                let st_str = set_status
                    .ok_or_else(|| "--set-status is required with --problem-id".to_string())?;
                let st: ProblemStatus =
                    serde_json::from_value(serde_json::Value::String(st_str.clone()))
                        .map_err(|_| format!("invalid --set-status '{st_str}'"))?;
                let updated = update_problem_status(&store, &pid, st, note, AuthorKind::Cli)?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&updated)
                            .map_err(|e| format!("JSON serialize failed: {e}"))?
                    );
                } else {
                    println!("Updated {} -> {:?}", updated.id, updated.status);
                }
            } else {
                let ledger = load_problems_ledger(&store)?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&ledger)
                            .map_err(|e| format!("JSON serialize failed: {e}"))?
                    );
                } else {
                    println!("{} problem(s) in ledger.", ledger.problems.len());
                    for p in &ledger.problems {
                        println!(
                            "  {} [{:?} {:?}] {} ({:.0}-{:.0} Hz)",
                            p.id, p.severity, p.status, p.title, p.range_hz[0], p.range_hz[1]
                        );
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::Plan {
            project,
            xo_root,
            side,
            position,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let plan = build_measurement_plan(&store, side.into(), None, position.as_deref())?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&plan)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                print!("{}", format_xo_plan_human(&plan));
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::Suggest {
            project,
            xo_root,
            side,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let sug = suggest_next_steps(&store, side.into())?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&sug)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("{}", sug.summary);
                for item in &sug.suggestions {
                    println!(
                        "  {}. [{}] {} — {}",
                        item.rank, item.category, item.title, item.suggested_action
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::PairMatch {
            project,
            xo_root,
            position,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let proj = store.load_project()?;
            let pos = cli_resolve_position(position, &proj);
            let res = evaluate_pair_match(
                &store,
                MeasurementKind::Summed,
                &pos,
                None,
                None,
                AuthorKind::Cli,
            )?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("{}", res.value.summary);
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::SessionStart {
            project,
            xo_root,
            side,
            position,
            notes,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let proj = store.load_project()?;
            let pos = cli_resolve_position(position, &proj);
            let rec = start_session(&store, side.into(), pos, notes, AuthorKind::Cli)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rec)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("Started session {}", rec.id);
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::Note {
            project,
            xo_root,
            text,
            side,
            state,
            measurement,
            rating,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let res = store.add_note(
                text,
                side.map(Into::into),
                state,
                measurement,
                rating,
                None,
                None,
                AuthorKind::Cli,
            )?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("Added note {}", res.value.id);
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::Attach {
            project,
            xo_root,
            file,
            caption,
            side,
            state,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let res = store.add_attachment(
                &file,
                caption,
                side.map(Into::into),
                state,
                None,
                AuthorKind::Cli,
            )?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("Attached {}", res.value.id);
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::TimingFit {
            project,
            xo_root,
            side,
            state,
            crossover,
            position,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let proj = store.load_project()?;
            let xo_id = cli_resolve_crossover(crossover, &proj)?;
            let pos = cli_resolve_position(position, &proj);
            let eval =
                evaluate_crossover(&store, side.into(), &state, &xo_id, &pos, AuthorKind::Cli)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&eval.timing_fit)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("Timing fit: {:?}", eval.timing_fit);
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::Simulate {
            project,
            xo_root,
            state,
            drive_vrms,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let rep = simulate_state(&store, &state, drive_vrms)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rep)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("{}", rep.summary);
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::WhatIf {
            project,
            xo_root,
            parent,
            ops_json,
            ops_file,
            position,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let raw_ops = read_json_arg(ops_json, ops_file, "--ops-json", "--ops-file")?
                .ok_or_else(|| "xo what-if requires --ops-json or --ops-file".to_string())?;
            let ops: Vec<ChangeOp> =
                serde_json::from_str(&raw_ops).map_err(|e| format!("invalid ops JSON: {e}"))?;
            let rep = predict_what_if(&store, &parent, &ops, position.as_deref())?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rep)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("{}", rep.summary);
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::Sensitivity {
            project,
            xo_root,
            state,
            metric,
            band,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let rep = compute_sensitivity(&store, &state, &metric, band.as_deref(), None)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rep)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("{}", rep.summary);
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::ImpedanceEstimate {
            project,
            xo_root,
            side,
            way,
            position,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let res = estimate_driver_impedance(
                &store,
                side.into(),
                &way,
                position.as_deref(),
                AuthorKind::Cli,
            )?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("{}", res.value.summary);
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::Report {
            project,
            xo_root,
            side,
            state,
            out_dir,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let rep = generate_xo_report(
                &store,
                side.map(Into::into),
                state.as_deref(),
                out_dir.as_deref(),
            )?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rep)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("{}", rep.summary);
            }
            Ok(ExitCode::SUCCESS)
        }
        XoCommands::PairFir {
            project,
            xo_root,
            left_state,
            right_state,
            position,
            max_correction_db,
            target_mode,
            linear_phase,
            force_ignore_network_fault,
            verify,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            if let Some(fid) = verify {
                let rep = verify_pair_fir(&store, &fid, position.as_deref(), AuthorKind::Cli)?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&rep)
                            .map_err(|e| format!("JSON serialize failed: {e}"))?
                    );
                } else {
                    println!("{}", rep.summary);
                }
                return Ok(ExitCode::SUCCESS);
            }
            let req = PairFirRequest {
                left_state,
                right_state,
                position,
                max_correction_db,
                target_mode: match target_mode.as_str() {
                    "average" => PairFirTargetMode::Average,
                    "left" => PairFirTargetMode::Left,
                    "right" => PairFirTargetMode::Right,
                    other => {
                        return Err(format!(
                            "invalid --target-mode '{other}' (expected average|left|right)"
                        ));
                    }
                },
                linear_phase,
                force_ignore_network_fault,
                ..PairFirRequest::default()
            };
            let res = design_pair_matching_fir(&store, &req, AuthorKind::Cli)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("{}", res.value.summary);
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn dispatch_xo_state(cmd: XoStateCommands) -> Result<ExitCode, String> {
    match cmd {
        XoStateCommands::Create {
            project,
            xo_root,
            parent,
            title,
            ops_json,
            ops_file,
            from_yaml,
            rationale,
            hypothesis,
            no_activate,
            allow_noop,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let res = if let Some(yaml_path) = from_yaml {
                let text = std::fs::read_to_string(&yaml_path)
                    .map_err(|e| format!("read '{}': {e}", yaml_path.display()))?;
                store.create_state_from_yaml(&text, !no_activate, AuthorKind::Cli)?
            } else {
                let parent_id = parent.ok_or_else(|| {
                    "--parent is required unless --from-yaml is supplied".to_string()
                })?;
                let ops: Vec<ChangeOp> =
                    match read_json_arg(ops_json, ops_file, "--ops-json", "--ops-file")? {
                        Some(s) => serde_json::from_str(&s)
                            .map_err(|e| format!("invalid ops JSON: {e}"))?,
                        None => Vec::new(),
                    };
                if ops.is_empty() && !allow_noop {
                    return Err(
                        "xo state create requires non-empty --ops-json or --ops-file (pass --allow-noop if intentionally creating a no-op clone, F-6)"
                            .to_string(),
                    );
                }
                store.create_state_from_ops(
                    &parent_id,
                    ops,
                    title,
                    rationale,
                    hypothesis,
                    Vec::new(),
                    None,
                    !no_activate,
                    AuthorKind::Cli,
                )?
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("Created state {} ({})", res.value.id, res.value.title);
            }
            Ok(ExitCode::SUCCESS)
        }
        XoStateCommands::List {
            project,
            xo_root,
            side,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let rows = store.list_states(side.map(Into::into))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rows)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                for r in &rows {
                    let marks = format!(
                        "{}{}",
                        if r.is_active { " [ACTIVE]" } else { "" },
                        if r.is_champion { " [CHAMPION]" } else { "" }
                    );
                    println!(
                        "{} ({}) parent={} — {}{marks}",
                        r.id,
                        r.side.as_str(),
                        r.parent.as_deref().unwrap_or("-"),
                        r.title
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        XoStateCommands::Diff {
            project,
            xo_root,
            from,
            to,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let diff = store.diff_state_ids(&from, &to)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&diff)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("{from} -> {to}: {}", diff.summary);
            }
            Ok(ExitCode::SUCCESS)
        }
        XoStateCommands::Get {
            project,
            xo_root,
            id,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let proj = store.load_project()?;
            let st = store.load_state(&id)?;
            let yaml = store.load_state_yaml(&id)?;
            let desc = describe_state(&st, Some(&proj))?;
            if json {
                let out = serde_json::json!({
                    "id": st.id,
                    "state": st,
                    "yaml": yaml,
                    "describe_text": desc.text,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&out)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("{yaml}");
            }
            Ok(ExitCode::SUCCESS)
        }
        XoStateCommands::Describe {
            project,
            xo_root,
            id,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let proj = store.load_project()?;
            let st = store.load_state(&id)?;
            let desc = describe_state(&st, Some(&proj))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&desc)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("{}", desc.text);
            }
            Ok(ExitCode::SUCCESS)
        }
        XoStateCommands::Activate {
            project,
            xo_root,
            id,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let res = store.activate_state(&id, AuthorKind::Cli)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("Activated state {id}");
            }
            Ok(ExitCode::SUCCESS)
        }
        XoStateCommands::Promote {
            project,
            xo_root,
            id,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let res = store.promote_state(&id, AuthorKind::Cli)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("Promoted state {id} to champion");
            }
            Ok(ExitCode::SUCCESS)
        }
        XoStateCommands::Abandon {
            project,
            xo_root,
            id,
            note,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let res = store.abandon_state(&id, note, AuthorKind::Cli)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("Abandoned state {id}");
            }
            Ok(ExitCode::SUCCESS)
        }
        XoStateCommands::Mirror {
            project,
            xo_root,
            from,
            to_side,
            copy_measured,
            json,
        } => {
            let store = open_store(&project, xo_root.as_deref())?;
            let res = store.mirror_state(
                &from,
                to_side.into(),
                copy_measured,
                None,
                None,
                true,
                AuthorKind::Cli,
            )?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| format!("JSON serialize failed: {e}"))?
                );
            } else {
                println!("Mirrored {from} -> {}", res.value.id);
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn format_validation_human(file: &Path, report: &ValidationReport) -> String {
    let mut out = String::new();
    let status = if report.valid { "VALID" } else { "INVALID" };
    out.push_str(&format!(
        "{}: {status} ({} error(s), {} warning(s))\n",
        file.display(),
        report.errors.len(),
        report.warnings.len()
    ));
    for err in &report.errors {
        out.push_str(&format!(
            "  [ERROR] {} @ {}: {}\n",
            err.code, err.path, err.message
        ));
    }
    for warn in &report.warnings {
        out.push_str(&format!(
            "  [WARN]  {} @ {}: {}\n",
            warn.code, warn.path, warn.message
        ));
    }
    out
}

/// F-8: Resolve CLI position default identically to MCP (`project.default_position` -> first -> `"P1"`).
fn cli_resolve_position(
    position: Option<String>,
    proj: &roomfir_core::xover::schema::XoProject,
) -> String {
    position
        .or_else(|| proj.measurement.default_position.clone())
        .or_else(|| proj.measurement.positions.keys().next().cloned())
        .unwrap_or_else(|| "P1".to_string())
}

/// F-8: Resolve CLI crossover default identically to MCP (`project.crossovers.first()`).
fn cli_resolve_crossover(
    crossover: Option<String>,
    proj: &roomfir_core::xover::schema::XoProject,
) -> Result<String, String> {
    crossover
        .or_else(|| proj.crossovers.first().map(|c| c.id.clone()))
        .ok_or_else(|| "project has no crossovers defined".to_string())
}

/// Read an inline JSON argument or load it from a file (avoiding PowerShell 5.1 quote stripping).
fn read_json_arg(
    inline: Option<String>,
    file: Option<PathBuf>,
    inline_flag: &str,
    file_flag: &str,
) -> Result<Option<String>, String> {
    match (inline, file) {
        (Some(_), Some(_)) => Err(format!("pass only one of {inline_flag} or {file_flag}")),
        (Some(s), None) => Ok(Some(s)),
        (None, Some(path)) => std::fs::read_to_string(&path)
            .map(Some)
            .map_err(|e| format!("failed to read {file_flag} '{}': {e}", path.display())),
        (None, None) => Ok(None),
    }
}

/// Format a crossover measurement plan as a human-readable numbered checklist including wiring
/// instructions and D11 tweeter safety notes (BUG-5).
pub(crate) fn format_xo_plan_human(plan: &roomfir_core::xover::plan::MeasurementPlan) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(out, "{}", plan.summary);
    for (idx, item) in plan.items.iter().enumerate() {
        let done = if item.completed { "[x]" } else { "[ ]" };
        let ways = item.active_ways.join("+");
        let _ = writeln!(
            out,
            "{}. {} [{:?}] {} @ {}: {}",
            idx + 1,
            done,
            item.kind,
            ways,
            item.position,
            item.wiring_instructions
        );
        if let Some(note) = &item.safety_note {
            let _ = writeln!(out, "   ! {note}");
        }
    }
    out
}

/// Parse a comma-separated list of explicit speaker way roles (`woofer`, `midrange`, `tweeter`, `fullrange`).
pub(crate) fn parse_way_roles_csv(
    raw: &str,
) -> Result<Vec<roomfir_core::xover::schema::WayRole>, String> {
    use roomfir_core::xover::schema::WayRole;

    let mut out = Vec::new();
    for tok in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let role = match tok.to_ascii_lowercase().as_str() {
            "woofer" | "midwoofer" | "subwoofer" | "lf" | "bass" => WayRole::Woofer,
            "midrange" | "mid" | "mf" => WayRole::Midrange,
            "tweeter" | "supertweeter" | "hf" | "tw" => WayRole::Tweeter,
            "fullrange" | "full" | "fr" => WayRole::Fullrange,
            other => {
                return Err(format!(
                    "invalid way role '{other}' (expected woofer, midrange, tweeter, or fullrange)"
                ));
            }
        };
        out.push(role);
    }
    Ok(out)
}

/// Shared quick-init project builder used by both `roomfir xo init` and MCP `xo_project_init`.
///
/// Leaves `DriverSpec::role` as `None` when roles are not provided so `is_tweeter_way` / D11
/// safety heuristics run on driver names. Never auto-assigns `WayRole::Midrange` to tweeter-like
/// transducer names (`horn`, `dome`, `ribbon`, `amt`, `planar`, `esl`) so compression drivers and
/// dome mids retain D11 LF protection unless the user explicitly sets `role: midrange` (N1).
pub(crate) fn build_quick_init_project_with_roles(
    slug: &str,
    name: Option<&str>,
    description: Option<&str>,
    mut way_list: Vec<String>,
    explicit_roles: Option<&[roomfir_core::xover::schema::WayRole]>,
    xo_hz: f64,
) -> Result<(XoProject, Vec<String>), String> {
    use roomfir_core::xover::{
        has_explicit_tweeter_token, is_non_tweeter_name, is_tweeter_name, schema::WayRole,
    };

    if let Some(roles) = explicit_roles
        && roles.len() != way_list.len()
    {
        return Err(format!(
            "--roles count ({}) must match --ways count ({})",
            roles.len(),
            way_list.len()
        ));
    }

    let mut warnings = Vec::new();
    let is_tweeter_like = |name: &str| -> bool {
        let lower = name.to_ascii_lowercase();
        lower.contains("dome")
            || lower.contains("horn")
            || lower.contains("ribbon")
            || lower.contains("planar")
            || lower.contains("amt")
            || lower.contains("esl")
            || has_explicit_tweeter_token(&lower)
            || is_tweeter_name(&lower)
    };

    // N4: detect inverted implicit way order (e.g. `horn,woofer`) when roles aren't explicit.
    if explicit_roles.is_none() && way_list.len() >= 2 {
        let first_tw = is_tweeter_like(&way_list[0]);
        let last_non_tw = is_non_tweeter_name(&way_list[way_list.len() - 1].to_ascii_lowercase());
        if first_tw && last_non_tw {
            warnings.push(format!(
                "way order {:?} appears inverted (tweeter-like way '{}' before low-frequency way '{}'); crossovers should list ways low-to-high (e.g. woofer,tweeter)",
                way_list,
                way_list[0],
                way_list[way_list.len() - 1]
            ));
        }
    }

    // Track per-way initial role (N1: never auto-assign Midrange to tweeter-like tokens;
    // N3: if no explicit --roles were passed and a single trailing way is unclassified, fail safe
    // by marking it WayRole::Tweeter with an explicit warning).
    let mut assigned_roles: Vec<Option<WayRole>> = Vec::with_capacity(way_list.len());
    for (idx, w) in way_list.iter().enumerate() {
        let lower = w.to_ascii_lowercase();
        let role = if let Some(roles) = explicit_roles {
            Some(roles[idx])
        } else if way_list.len() == 3
            && idx == 1
            && !has_explicit_tweeter_token(&lower)
            && !is_non_tweeter_name(&lower)
        {
            if is_tweeter_like(&lower) {
                warnings.push(format!(
                    "middle way '{w}' has a tweeter-like transducer name; leaving role unset so D11 >= 800 Hz protection applies (set drivers.{w}.role: midrange explicitly only if it is a midrange driver)"
                ));
                None
            } else {
                Some(WayRole::Midrange)
            }
        } else {
            None
        };
        assigned_roles.push(role);
    }

    if explicit_roles.is_none() && way_list.len() >= 2 {
        let unclassified_indices: Vec<usize> = way_list
            .iter()
            .enumerate()
            .filter_map(|(idx, w)| {
                let lower = w.to_ascii_lowercase();
                (assigned_roles[idx].is_none()
                    && !has_explicit_tweeter_token(&lower)
                    && !is_non_tweeter_name(&lower)
                    && !is_tweeter_name(&lower))
                .then_some(idx)
            })
            .collect();
        let any_positive_tw = way_list.iter().enumerate().any(|(idx, w)| {
            let lower = w.to_ascii_lowercase();
            assigned_roles[idx] == Some(WayRole::Tweeter)
                || has_explicit_tweeter_token(&lower)
                || is_tweeter_name(&lower)
        });
        if !any_positive_tw
            && unclassified_indices.len() == 1
            && unclassified_indices[0] == way_list.len() - 1
        {
            let last_idx = unclassified_indices[0];
            assigned_roles[last_idx] = Some(WayRole::Tweeter);
            warnings.push(format!(
                "trailing unclassified way '{}' defaulted to role 'tweeter' for D11 safety (pass --roles to override)",
                way_list[last_idx]
            ));
        }
    }

    let mut drivers = BTreeMap::new();
    for (idx, w) in way_list.iter().enumerate() {
        drivers.insert(
            w.clone(),
            DriverSpec {
                model: format!("{w} driver"),
                role: assigned_roles[idx],
                library: None,
                nominal_impedance_ohm: Some(8.0),
                datasheet: None,
                baffle_position_mm: None,
                acoustic_depth_mm: None,
                units: BTreeMap::new(),
            },
        );
    }

    let mut crossovers = Vec::new();
    for pair_idx in 0..way_list.len().saturating_sub(1) {
        crossovers.push(CrossoverPoint {
            id: format!("X{}", pair_idx + 1),
            between: [way_list[pair_idx].clone(), way_list[pair_idx + 1].clone()],
            target_hz: xo_hz,
            tolerance_oct: 0.2,
            alignment_intent: Some("LR4".to_string()),
            min_null_depth_db: 20.0,
        });
    }

    // Preserve caller order (already flagged above if inverted) and ensure reference axis picks tweeter.
    let ref_axis = way_list
        .iter()
        .enumerate()
        .find(|(idx, w)| {
            assigned_roles[*idx] == Some(WayRole::Tweeter)
                || is_tweeter_name(&w.to_ascii_lowercase())
        })
        .map(|(_, w)| w)
        .or_else(|| way_list.last())
        .cloned()
        .unwrap_or_else(|| "tweeter".to_string());
    let mut positions = BTreeMap::new();
    positions.insert(
        "P1".to_string(),
        MicPosition {
            description: Some("on-axis reference, 1.0 m".to_string()),
            distance_m: Some(1.0),
            axis: Some(ref_axis),
            h_deg: Some(0.0),
            v_deg: Some(0.0),
            nearfield: false,
        },
    );

    let proj = XoProject {
        schema: XO_PROJECT_SCHEMA.to_string(),
        name: name.unwrap_or(slug).to_string(),
        created: now_utc_iso8601(),
        description: description.map(str::to_string),
        sides: vec![Side::Left, Side::Right],
        active_state: BTreeMap::new(),
        champion_state: BTreeMap::new(),
        speaker: SpeakerSpec {
            ways: std::mem::take(&mut way_list),
            cabinet: None,
        },
        drivers,
        crossovers,
        goals: ProjectGoals {
            target: TargetGoal {
                kind: TargetGoalKind::Flat,
                tilt_db_per_oct: None,
                curve_file: None,
                ref_band_hz: [300.0, 3000.0],
            },
            tolerance_db: 1.5,
            priorities: vec![
                VerdictPriority::NullDepth,
                VerdictPriority::OnAxisFlatness,
                VerdictPriority::Distortion,
                VerdictPriority::PhaseTracking,
            ],
            distortion_limits: None,
            pair_match: None,
        },
        band_plan: BandPlanSpec::Auto,
        measurement: MeasurementDefaults {
            reference_drive_vrms: 2.83,
            timing_default: TimingBasis::None,
            mic: None,
            default_position: Some("P1".to_string()),
            positions,
            repeatability: BTreeMap::new(),
        },
    };
    Ok((proj, warnings))
}
