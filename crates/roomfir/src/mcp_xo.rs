// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Crossover development MCP surface (`xo_*` tools, `roomfir://xo/*` resources,
//! and `crossover_iteration_step` prompt; §9).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use roomfir_core::io::cal::MicCalibration;
use roomfir_core::xover::XO_PROJECT_SCHEMA;
use roomfir_core::xover::bands::derive_band_plan;
use roomfir_core::xover::blocks::expand_state;
use roomfir_core::xover::capture::{
    DEFAULT_XO_CAPTURE_DURATION_S, DEFAULT_XO_CAPTURE_END_HZ, DEFAULT_XO_CAPTURE_LEVEL_DBFS,
    DEFAULT_XO_CAPTURE_START_HZ, DEFAULT_XO_DETAIL_DURATION_S, DEFAULT_XO_PLAYBACK_GAIN_DB,
    HARD_MAX_XO_LEVEL_DBFS, XoCaptureRequest, build_capture_wiring_prompt,
    capture_xo_measurement_live, validate_capture_request_with_store,
};
use roomfir_core::xover::compare::{compare_measurements, evaluate_iteration_verdict};
use roomfir_core::xover::crossover::{evaluate_crossover, evaluate_crossover_with_opts};
use roomfir_core::xover::describe::describe_state;
use roomfir_core::xover::digest::{
    RefreshScope, compute_and_store_digest, format_digest_detail, load_curves, load_digest,
    refresh_digests,
};
use roomfir_core::xover::impedance_fit::{estimate_driver_impedance, load_impedance_estimate};
use roomfir_core::xover::ingest::{ImportMappingItem, list_measurements, list_source_entries};
use roomfir_core::xover::null_test::evaluate_null_test;
use roomfir_core::xover::pair::evaluate_pair_match;
use roomfir_core::xover::pair_fir::{
    PairFirRequest, PairFirTargetMode, design_pair_matching_fir, verify_pair_fir,
};
use roomfir_core::xover::plan::{build_measurement_plan, project_status, suggest_next_steps};
use roomfir_core::xover::problems::{
    load_problems_ledger, rebuild_problems_ledger, reconcile_problems_for_digest,
    update_problem_status,
};
use roomfir_core::xover::provenance::now_utc_iso8601;
use roomfir_core::xover::repo::{
    LfsPolicy, RepoGitConfig, XoRepoConfig, init_projects_repo, resolve_xo_root, sync_projects_repo,
};
use roomfir_core::xover::report::generate_xo_report;
use roomfir_core::xover::schema::{
    AuthorKind, BandPlanSpec, ChangeOp, CrossoverPoint, DetailLevel, DriverSpec, ExpectedOutcome,
    MeasurementDefaults, MeasurementKind, MicPosition, ProblemSide, ProblemStatus, ProjectGoals,
    Side, SpeakerSpec, TargetGoal, TargetGoalKind, TimingBasis, VerdictPriority, XoProject,
    xo_measurement_json_schema, xo_project_json_schema, xo_state_json_schema,
};
use roomfir_core::xover::session::start_session;
use roomfir_core::xover::simulate::{compute_sensitivity, predict_what_if, simulate_state};
use roomfir_core::xover::store::{XoProjectStore, parse_project_yaml, parse_state_yaml};
use roomfir_core::xover::timing_fit::{StoredTimingFits, load_stored_timing_fits};
use roomfir_core::xover::validate::validate_yaml_str;
use serde_json::{Value, json};

/// Canonical ordered list of all X8 crossover MCP tools (kept in sync with `agent_guide`).
pub const XO_MCP_TOOL_NAMES: &[&str] = &[
    "xo_repo_init",
    "xo_repo_sync",
    "xo_project_init",
    "xo_project_status",
    "xo_project_update",
    "xo_state_get",
    "xo_state_validate",
    "xo_state_create",
    "xo_state_create_from_yaml",
    "xo_state_activate",
    "xo_state_promote",
    "xo_state_diff",
    "xo_state_list",
    "xo_state_mirror",
    "xo_measurement_list_source",
    "xo_measurement_import",
    "xo_measurement_capture",
    "xo_measurement_list",
    "xo_measurement_digest",
    "xo_measurement_curves",
    "xo_digest_refresh",
    "xo_null_test",
    "xo_crossover_evaluate",
    "xo_compare",
    "xo_iteration_verdict",
    "xo_problems",
    "xo_measurement_plan",
    "xo_suggest_next",
    "xo_pair_match",
    "xo_session_start",
    "xo_note",
    "xo_attach",
    "xo_timing_fit",
    "xo_simulate",
    "xo_what_if",
    "xo_sensitivity",
    "xo_impedance_estimate",
    "xo_report",
    "xo_pair_fir",
];

pub fn is_xo_tool(name: &str) -> bool {
    XO_MCP_TOOL_NAMES.contains(&name)
}

pub fn dispatch_xo_tool(
    name: &str,
    args: &Value,
    default_xo_root: Option<&Path>,
) -> Result<(String, bool), String> {
    let payload = match name {
        "xo_repo_init" => call_xo_repo_init(args)?,
        "xo_repo_sync" => call_xo_repo_sync(args, default_xo_root)?,
        "xo_project_init" => call_xo_project_init(args, default_xo_root)?,
        "xo_project_status" => call_xo_project_status(args, default_xo_root)?,
        "xo_project_update" => call_xo_project_update(args, default_xo_root)?,
        "xo_state_get" => call_xo_state_get(args, default_xo_root)?,
        "xo_state_validate" => call_xo_state_validate(args, default_xo_root)?,
        "xo_state_create" => call_xo_state_create(args, default_xo_root)?,
        "xo_state_create_from_yaml" => call_xo_state_create_from_yaml(args, default_xo_root)?,
        "xo_state_activate" => call_xo_state_activate(args, default_xo_root)?,
        "xo_state_promote" => call_xo_state_promote(args, default_xo_root)?,
        "xo_state_diff" => call_xo_state_diff(args, default_xo_root)?,
        "xo_state_list" => call_xo_state_list(args, default_xo_root)?,
        "xo_state_mirror" => call_xo_state_mirror(args, default_xo_root)?,
        "xo_measurement_list_source" => call_xo_measurement_list_source(args, default_xo_root)?,
        "xo_measurement_import" => call_xo_measurement_import(args, default_xo_root)?,
        "xo_measurement_capture" => call_xo_measurement_capture(args, default_xo_root)?,
        "xo_measurement_list" => call_xo_measurement_list(args, default_xo_root)?,
        "xo_measurement_digest" => call_xo_measurement_digest(args, default_xo_root)?,
        "xo_measurement_curves" => call_xo_measurement_curves(args, default_xo_root)?,
        "xo_digest_refresh" => call_xo_digest_refresh(args, default_xo_root)?,
        "xo_null_test" => call_xo_null_test(args, default_xo_root)?,
        "xo_crossover_evaluate" => call_xo_crossover_evaluate(args, default_xo_root)?,
        "xo_compare" => call_xo_compare(args, default_xo_root)?,
        "xo_iteration_verdict" => call_xo_iteration_verdict(args, default_xo_root)?,
        "xo_problems" => call_xo_problems(args, default_xo_root)?,
        "xo_measurement_plan" => call_xo_measurement_plan(args, default_xo_root)?,
        "xo_suggest_next" => call_xo_suggest_next(args, default_xo_root)?,
        "xo_pair_match" => call_xo_pair_match(args, default_xo_root)?,
        "xo_session_start" => call_xo_session_start(args, default_xo_root)?,
        "xo_note" => call_xo_note(args, default_xo_root)?,
        "xo_attach" => call_xo_attach(args, default_xo_root)?,
        "xo_timing_fit" => call_xo_timing_fit(args, default_xo_root)?,
        "xo_simulate" => call_xo_simulate(args, default_xo_root)?,
        "xo_what_if" => call_xo_what_if(args, default_xo_root)?,
        "xo_sensitivity" => call_xo_sensitivity(args, default_xo_root)?,
        "xo_impedance_estimate" => call_xo_impedance_estimate(args, default_xo_root)?,
        "xo_report" => call_xo_report(args, default_xo_root)?,
        "xo_pair_fir" => call_xo_pair_fir(args, default_xo_root)?,
        other => return Err(format!("Unknown crossover tool: '{other}'")),
    };
    let text = serialize_compact_summary_first(&payload)?;
    Ok((text, false))
}

/// F-11: Emit compact JSON with `"summary"` guaranteed first when present so token budgets and
/// client truncation always preserve the executive summary.
fn serialize_compact_summary_first(val: &Value) -> Result<String, String> {
    let Some(obj) = val.as_object() else {
        return serde_json::to_string(val).map_err(|e| format!("JSON serialize error: {e}"));
    };
    if !obj.contains_key("summary") {
        return serde_json::to_string(val).map_err(|e| format!("JSON serialize error: {e}"));
    }
    let mut out = String::from("{");
    let mut first = true;
    let mut write_kv = |k: &str, v: &Value| -> Result<(), String> {
        if !first {
            out.push(',');
        }
        first = false;
        let ks = serde_json::to_string(k).map_err(|e| format!("JSON key error: {e}"))?;
        let vs = serde_json::to_string(v).map_err(|e| format!("JSON val error: {e}"))?;
        out.push_str(&ks);
        out.push(':');
        out.push_str(&vs);
        Ok(())
    };
    if let Some(sv) = obj.get("summary") {
        write_kv("summary", sv)?;
    }
    for (k, v) in obj {
        if k == "summary" {
            continue;
        }
        write_kv(k, v)?;
    }
    out.push('}');
    Ok(out)
}

pub fn xo_resource_definitions() -> Vec<Value> {
    vec![
        json!({
            "uri": "roomfir://xo/language-reference",
            "name": "Crossover Circuit YAML Language Reference",
            "description": "Complete YAML circuit language reference (§4) with 4 runnable examples (2-way LR4, 2-way LR2 inverted tweeter, 3-way with notch+BSC+Zobel, netlist escape hatch).",
            "mimeType": "text/markdown"
        }),
        json!({
            "uri": "roomfir://xo/schema/project",
            "name": "Crossover Project JSON Schema (roomfir.xo_project/1)",
            "description": "Draft 2020-12 JSON Schema for project.yaml.",
            "mimeType": "application/schema+json"
        }),
        json!({
            "uri": "roomfir://xo/schema/state",
            "name": "Crossover State JSON Schema (roomfir.xo_state/1)",
            "description": "Draft 2020-12 JSON Schema for states/Sxxxx.yaml.",
            "mimeType": "application/schema+json"
        }),
        json!({
            "uri": "roomfir://xo/schema/measurement",
            "name": "Crossover Measurement Metadata JSON Schema (roomfir.xo_measurement/1)",
            "description": "Draft 2020-12 JSON Schema for measurements/Mxxxx/meta.yaml.",
            "mimeType": "application/schema+json"
        }),
        json!({
            "uri": "roomfir://xo/playbook",
            "name": "Crossover Iterative Tuning AI Playbook",
            "description": "End-to-end AI workflow for passive crossover development: session naked-control ritual, one-change-at-a-time loop, null tests without timing reference (D1), and left-to-right convergence (D6/D12).",
            "mimeType": "text/markdown"
        }),
    ]
}

pub fn handle_xo_resource_read(uri: &str) -> Option<Result<Value, (i32, String)>> {
    match uri {
        "roomfir://xo/language-reference" => Some(Ok(json!({
            "contents": [{
                "uri": uri,
                "mimeType": "text/markdown",
                "text": XO_LANGUAGE_REFERENCE_MD
            }]
        }))),
        "roomfir://xo/schema/project" => {
            let text = serde_json::to_string_pretty(&xo_project_json_schema())
                .unwrap_or_else(|_| "{}".to_string());
            Some(Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/schema+json",
                    "text": text
                }]
            })))
        }
        "roomfir://xo/schema/state" => {
            let text = serde_json::to_string_pretty(&xo_state_json_schema())
                .unwrap_or_else(|_| "{}".to_string());
            Some(Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/schema+json",
                    "text": text
                }]
            })))
        }
        "roomfir://xo/schema/measurement" => {
            let text = serde_json::to_string_pretty(&xo_measurement_json_schema())
                .unwrap_or_else(|_| "{}".to_string());
            Some(Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/schema+json",
                    "text": text
                }]
            })))
        }
        "roomfir://xo/playbook" => Some(Ok(json!({
            "contents": [{
                "uri": uri,
                "mimeType": "text/markdown",
                "text": XO_PLAYBOOK_MD
            }]
        }))),
        _ => None,
    }
}

pub fn xo_prompt_definitions() -> Vec<Value> {
    vec![json!({
        "name": "crossover_iteration_step",
        "description": "Inject current crossover project status, top open problems, missing measurements, and the exact next AI playbook step for an iterative bench session.",
        "arguments": [
            { "name": "project", "description": "Project path or bare slug under the projects root.", "required": true },
            { "name": "side", "description": "Optional speaker side ('left' or 'right'; defaults to 'left').", "required": false },
            { "name": "xo_root", "description": "Optional projects repo root override.", "required": false }
        ]
    })]
}

pub fn handle_xo_prompt_get(
    name: &str,
    args: &Value,
    default_xo_root: Option<&Path>,
) -> Option<Result<Value, (i32, String)>> {
    if name != "crossover_iteration_step" {
        return None;
    }
    let project = match args.get("project").and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => s.trim(),
        _ => {
            return Some(Err((
                -32602,
                "Invalid params: 'project' argument is required for crossover_iteration_step"
                    .to_string(),
            )));
        }
    };
    let side = match args.get("side").and_then(Value::as_str) {
        None | Some("left") => Side::Left,
        Some("right") => Side::Right,
        Some(other) => {
            return Some(Err((
                -32602,
                format!("Invalid params: unknown side '{other}' (expected 'left' or 'right')"),
            )));
        }
    };
    let xo_root_arg = args
        .get("xo_root")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let (store, root_source) = match open_xo_store(project, xo_root_arg.as_deref(), default_xo_root)
    {
        Ok(v) => v,
        // F-17: unknown/unopenable caller-supplied project is -32602 (Invalid params), not -32603
        Err(e) => return Some(Err((-32602, e))),
    };
    let status = match project_status(&store, root_source) {
        Ok(s) => s,
        Err(e) => return Some(Err((-32603, e))),
    };
    // F-18: do not silently swallow a corrupt problems ledger
    let ledger = match load_problems_ledger(&store) {
        Ok(l) => l,
        Err(e) => {
            return Some(Err((
                -32603,
                format!("failed to load problems ledger: {e}"),
            )));
        }
    };
    let target_side = ProblemSide::from(side);
    let mut top_probs: Vec<String> = ledger
        .problems
        .iter()
        .filter(|p| {
            p.side == target_side
                && matches!(
                    p.status,
                    ProblemStatus::Open | ProblemStatus::Improving | ProblemStatus::Regressed
                )
        })
        .take(5)
        .map(|p| {
            format!(
                "- {} [{:?}/{:?}] {:.0}-{:.0} Hz: {}",
                p.id, p.severity, p.kind, p.range_hz[0], p.range_hz[1], p.title
            )
        })
        .collect();
    if top_probs.is_empty() {
        top_probs.push("- (no open same-side problems recorded yet)".to_string());
    }
    let plan_line = build_measurement_plan(&store, side, None, None)
        .map(|p| p.summary)
        .unwrap_or_else(|e| format!("Plan unavailable: {e}"));
    let suggest_line = suggest_next_steps(&store, side)
        .map(|s| s.summary)
        .unwrap_or_else(|e| format!("Suggestions unavailable: {e}"));

    let text = format!(
        "Crossover Iteration Step for project '{}' (side: {}):\n\n\
         ### Current Status\n{}\n\
         - Measurement Plan: {}\n\
         - Heuristic Next Step: {}\n\n\
         ### Top Open Problems ({})\n{}\n\n\
         ### Playbook Discipline\n\
         1. Complete every missing measurement in `xo_measurement_plan` (including session naked control sweep and reverse-polarity null test for D1 phase evidence; D11: tweeter-only sweeps >= 800 Hz).\n\
         2. Run `xo_iteration_verdict` against the parent state to judge keep vs revert.\n\
         3. Propose ONE physical circuit change (`xo_state_create`) with an explicit `hypothesis` targeting the top-priority open problem.\n\
         4. Only mirror left -> right (`xo_state_mirror`) once left converges; treat `xo_pair_match` as informational for final FIR matching (D12).",
        status.project_name,
        side.as_str(),
        status.summary,
        plan_line,
        suggest_line,
        side.as_str(),
        top_probs.join("\n")
    );

    Some(Ok(json!({
        "description": "Guided crossover tuning iteration step with live project status, open problems, and playbook discipline.",
        "messages": [{
            "role": "user",
            "content": { "type": "text", "text": text }
        }]
    })))
}

// ---------------------------------------------------------------------------
// Tool handlers (32 X8 tools)
// ---------------------------------------------------------------------------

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

fn open_xo_store(
    project: &str,
    xo_root_arg: Option<&Path>,
    default_xo_root: Option<&Path>,
) -> Result<
    (
        XoProjectStore,
        Option<roomfir_core::xover::repo::RootSource>,
    ),
    String,
> {
    let toml_root = config_xo_root_from_toml();
    let resolved = resolve_xo_root(xo_root_arg, default_xo_root, toml_root.as_deref()).ok();
    let root_path = resolved.as_ref().map(|r| r.path.as_path());
    let root_src = resolved.as_ref().map(|r| r.source);
    let dir = XoProjectStore::resolve_project_dir(project, root_path)?;
    let store = XoProjectStore::open(&dir)?;
    Ok((store, root_src))
}

fn open_from_args(
    args: &Value,
    default_xo_root: Option<&Path>,
) -> Result<
    (
        XoProjectStore,
        Option<roomfir_core::xover::repo::RootSource>,
    ),
    String,
> {
    let project = require_str(args, "project")?;
    let xo_root_arg = opt_path(args, "xo_root")?;
    open_xo_store(project, xo_root_arg.as_deref(), default_xo_root)
}

fn call_xo_repo_init(args: &Value) -> Result<Value, String> {
    let path = PathBuf::from(require_str(args, "path")?);
    let lfs = match opt_str(args, "lfs")?.unwrap_or("required") {
        "required" => LfsPolicy::Required,
        "preferred" => LfsPolicy::Preferred,
        "off" => LfsPolicy::Off,
        other => {
            return Err(format!(
                "invalid 'lfs' policy '{other}' (expected required|preferred|off)"
            ));
        }
    };
    let auto_commit = opt_bool(args, "auto_commit")?.unwrap_or(true);
    let cfg = XoRepoConfig {
        git: RepoGitConfig {
            auto_commit,
            auto_push: false,
            lfs,
        },
        ..XoRepoConfig::default()
    };
    let res = init_projects_repo(&path, Some(cfg))?;
    let summary = format!(
        "Initialized crossover projects repository at '{}' (git={}, lfs_available={}, {} warning(s)).",
        res.root.display(),
        res.git_initialized,
        res.lfs_available,
        res.warnings.len()
    );
    Ok(json!({
        "summary": summary,
        "repo": res,
    }))
}

fn call_xo_repo_sync(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let xo_root_arg = opt_path(args, "xo_root")?;
    let toml_root = config_xo_root_from_toml();
    let resolved = resolve_xo_root(
        xo_root_arg.as_deref(),
        default_xo_root,
        toml_root.as_deref(),
    )?;
    let dry_run = opt_bool(args, "dry_run")?.unwrap_or(false);
    let res = sync_projects_repo(&resolved.path, dry_run)?;
    Ok(json!({
        "summary": res.summary,
        "root": resolved.path.to_string_lossy(),
        "root_source": resolved.source,
        "synced_folder_warning": resolved.synced_folder_warning,
        "sync": res,
    }))
}

fn call_xo_project_init(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let slug = require_str(args, "slug")?;
    let xo_root_arg = opt_path(args, "xo_root")?;
    let toml_root = config_xo_root_from_toml();
    let resolved = resolve_xo_root(
        xo_root_arg.as_deref(),
        default_xo_root,
        toml_root.as_deref(),
    )?;

    let proj = if let Some(yaml) = opt_str(args, "project_yaml")? {
        parse_project_yaml(yaml)?
    } else {
        let name = opt_str(args, "name")?.unwrap_or(slug).to_string();
        let ways: Vec<String> = match args.get("ways") {
            Some(Value::Array(arr)) => arr
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| "'ways' entries must be strings".to_string())
                })
                .collect::<Result<Vec<_>, _>>()?,
            None | Some(Value::Null) => vec!["woofer".to_string(), "tweeter".to_string()],
            Some(_) => return Err("'ways' must be an array of way names".to_string()),
        };
        let xo_hz = opt_f64(args, "xo_hz")?.unwrap_or(2200.0);
        let mut drivers = BTreeMap::new();
        for (idx, w) in ways.iter().enumerate() {
            // A3-4: assign positional WayRole so 3-ways with "dome"/"horn" midranges validate cleanly.
            let role = if ways.len() == 1 {
                Some(roomfir_core::xover::schema::WayRole::Fullrange)
            } else if idx == 0 {
                Some(roomfir_core::xover::schema::WayRole::Woofer)
            } else if idx + 1 == ways.len() {
                Some(roomfir_core::xover::schema::WayRole::Tweeter)
            } else {
                Some(roomfir_core::xover::schema::WayRole::Midrange)
            };
            drivers.insert(
                w.clone(),
                DriverSpec {
                    model: format!("{w} driver"),
                    role,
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
        for i in 0..ways.len().saturating_sub(1) {
            crossovers.push(CrossoverPoint {
                id: format!("X{}", i + 1),
                between: [ways[i].clone(), ways[i + 1].clone()],
                target_hz: xo_hz,
                tolerance_oct: 0.2,
                alignment_intent: Some("LR4".to_string()),
                min_null_depth_db: 20.0,
            });
        }
        let mut positions = BTreeMap::new();
        positions.insert(
            "P1".to_string(),
            MicPosition {
                description: Some("on-axis reference, 1.0 m".to_string()),
                distance_m: Some(1.0),
                axis: Some(
                    ways.last()
                        .cloned()
                        .unwrap_or_else(|| "tweeter".to_string()),
                ),
                h_deg: Some(0.0),
                v_deg: Some(0.0),
                nearfield: false,
            },
        );
        XoProject {
            schema: XO_PROJECT_SCHEMA.to_string(),
            name,
            created: now_utc_iso8601(),
            description: opt_str(args, "description")?.map(str::to_string),
            sides: vec![Side::Left, Side::Right],
            active_state: BTreeMap::new(),
            champion_state: BTreeMap::new(),
            speaker: SpeakerSpec {
                ways,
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
        }
    };

    let baseline_left = opt_str(args, "baseline_left_yaml")?
        .map(parse_state_yaml)
        .transpose()?;
    let baseline_right = opt_str(args, "baseline_right_yaml")?
        .map(parse_state_yaml)
        .transpose()?;

    let mut res = XoProjectStore::init(
        &resolved.path,
        slug,
        proj,
        baseline_left,
        baseline_right,
        AuthorKind::Mcp,
    )?;
    if let Some(w) = resolved.synced_folder_warning {
        res.warnings.push(w);
    }
    let summary = format!(
        "Initialized crossover project '{}' at '{}' with baseline states S0001 (left) and S0002 (right).",
        res.value.slug(),
        res.value.root().display()
    );
    Ok(json!({
        "summary": summary,
        "project_dir": res.value.root().to_string_lossy(),
        "slug": res.value.slug(),
        "root_source": resolved.source,
        "active_state": { "left": "S0001", "right": "S0002" },
        "commit": res.commit,
        "warnings": res.warnings,
    }))
}

fn call_xo_project_status(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, root_source) = open_from_args(args, default_xo_root)?;
    let report = project_status(&store, root_source)?;
    let summary = report.summary.clone();
    Ok(json!({
        "summary": summary,
        "status": report,
    }))
}

fn call_xo_project_update(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let yaml_arg = opt_str(args, "project_yaml")?.map(str::to_string);
    let name_arg = opt_str(args, "name")?.map(str::to_string);
    let desc_arg = opt_str(args, "description")?.map(str::to_string);
    let goals_arg = args.get("goals").filter(|v| !v.is_null()).cloned();
    let xo_arg = args.get("crossovers").filter(|v| !v.is_null()).cloned();
    let pos_arg = args.get("positions").filter(|v| !v.is_null()).cloned();
    let def_pos_arg = opt_str(args, "default_position")?.map(str::to_string);
    let drivers_arg = args.get("drivers").filter(|v| !v.is_null()).cloned();
    let summary_arg = opt_str(args, "summary")?.map(str::to_string);

    let mut changed_fields: Vec<&'static str> = Vec::new();
    if yaml_arg.is_some() {
        changed_fields.push("project_yaml");
    }
    if name_arg.is_some() {
        changed_fields.push("name");
    }
    if desc_arg.is_some() {
        changed_fields.push("description");
    }
    if goals_arg.is_some() {
        changed_fields.push("goals");
    }
    if xo_arg.is_some() {
        changed_fields.push("crossovers");
    }
    if pos_arg.is_some() {
        changed_fields.push("positions");
    }
    if def_pos_arg.is_some() {
        changed_fields.push("default_position");
    }
    if drivers_arg.is_some() {
        changed_fields.push("drivers");
    }
    if changed_fields.is_empty() {
        return Err(
            "xo_project_update requires at least one field to update (project_yaml, name, description, goals, crossovers, positions, default_position, or drivers)"
                .to_string(),
        );
    }
    let change_note =
        summary_arg.unwrap_or_else(|| format!("updated {}", changed_fields.join(", ")));

    // Perform read-modify-write strictly inside ProjectLock, preserving active/champion state (F-5, F-22).
    let res = store.mutate_project(
        |proj| {
            if let Some(ref yaml) = yaml_arg {
                *proj = parse_project_yaml(yaml)?;
            }
            if let Some(ref name) = name_arg {
                proj.name = name.clone();
            }
            if let Some(ref desc) = desc_arg {
                proj.description = Some(desc.clone());
            }
            if let Some(ref v) = goals_arg {
                proj.goals = serde_json::from_value(v.clone())
                    .map_err(|e| format!("invalid 'goals': {e}"))?;
            }
            if let Some(ref v) = xo_arg {
                proj.crossovers = serde_json::from_value(v.clone())
                    .map_err(|e| format!("invalid 'crossovers': {e}"))?;
            }
            if let Some(ref v) = pos_arg {
                proj.measurement.positions = serde_json::from_value(v.clone())
                    .map_err(|e| format!("invalid 'positions': {e}"))?;
            }
            if let Some(ref def_pos) = def_pos_arg {
                proj.measurement.default_position = Some(def_pos.clone());
            }
            if let Some(ref v) = drivers_arg {
                proj.drivers = serde_json::from_value(v.clone())
                    .map_err(|e| format!("invalid 'drivers': {e}"))?;
            }
            Ok(())
        },
        &change_note,
        AuthorKind::Mcp,
    )?;
    let summary = format!(
        "Updated project '{}' ({}); stale digest evaluations will refresh on demand.",
        res.value.name, change_note
    );
    Ok(json!({
        "summary": summary,
        "updated_fields": changed_fields,
        "commit": res.commit,
        "warnings": res.warnings,
    }))
}

fn call_xo_state_get(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    let state_id = resolve_state_id(args, &proj)?;
    let detail = parse_detail(args)?;
    let st = store.load_state(&state_id)?;
    let desc = describe_state(&st, Some(&proj))?;
    let include_yaml = opt_bool(args, "include_yaml")?.unwrap_or(detail != DetailLevel::Brief);
    let include_expanded =
        opt_bool(args, "include_expanded")?.unwrap_or(detail == DetailLevel::Full);

    let summary = format!(
        "State {} ({}, status={:?}): {} — {} way(s).",
        st.id,
        st.side.map(|s| s.as_str()).unwrap_or("unspecified"),
        st.status,
        st.title,
        st.ways.len()
    );
    let mut obj = json!({
        "summary": summary,
        "id": st.id,
        "side": st.side,
        "parent": st.parent,
        "title": st.title,
        "status": st.status,
        "describe_text": desc.text,
    });
    if include_yaml {
        let yaml = store.load_state_yaml(&state_id)?;
        obj["yaml"] = Value::String(yaml);
    }
    if detail != DetailLevel::Brief {
        obj["ascii"] =
            serde_json::to_value(&desc.ascii).map_err(|e| format!("serialize ascii: {e}"))?;
        obj["state"] = serde_json::to_value(&st).map_err(|e| format!("serialize state: {e}"))?;
    }
    if include_expanded {
        let expanded = expand_state(&st)?;
        obj["expanded"] =
            serde_json::to_value(&expanded).map_err(|e| format!("serialize expanded: {e}"))?;
    }
    Ok(obj)
}

fn call_xo_state_validate(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let yaml = require_str(args, "yaml")?;
    let proj_yaml = if let Some(project) = opt_str(args, "project")? {
        let xo_root_arg = opt_path(args, "xo_root")?;
        let (store, _) = open_xo_store(project, xo_root_arg.as_deref(), default_xo_root)?;
        Some(store.load_project_yaml()?)
    } else {
        None
    };
    // F-17: structural YAML deserialization failures return valid:false with errors[] rather than isError:true
    match validate_yaml_str(yaml, proj_yaml.as_deref()) {
        Ok(report) => {
            let summary = format!(
                "Validation {}: {} error(s), {} warning(s).",
                if report.valid { "PASSED" } else { "FAILED" },
                report.errors.len(),
                report.warnings.len()
            );
            Ok(json!({
                "summary": summary,
                "validation": report,
            }))
        }
        Err(parse_err) => Ok(json!({
            "summary": format!("Validation FAILED: 1 error(s), 0 warning(s) ({parse_err})."),
            "validation": {
                "valid": false,
                "errors": [{
                    "severity": "error",
                    "code": "yaml_parse_error",
                    "path": "$",
                    "message": parse_err
                }],
                "warnings": []
            },
        })),
    }
}

fn call_xo_state_create(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    let parent_id = match opt_str(args, "parent")? {
        Some(p) => {
            // F2-7: If caller also supplies `side`, verify it agrees with `parent`'s side.
            if let Some(explicit_side) = opt_side(args)? {
                let parent_st = store.load_state(p)?;
                if let Some(ps) = parent_st.side
                    && ps != explicit_side
                {
                    return Err(format!(
                        "side conflict: parent state '{p}' belongs to side '{}', not '{}'",
                        ps.as_str(),
                        explicit_side.as_str()
                    ));
                }
            }
            p.to_string()
        }
        None => {
            let side = require_side(args)?;
            proj.active_state
                .get(&side)
                .cloned()
                .flatten()
                .ok_or_else(|| format!("no active state on side '{}'", side.as_str()))?
        }
    };
    let title = opt_str(args, "title")?
        .unwrap_or("State update")
        .to_string();
    let ops: Vec<ChangeOp> = match args.get("ops") {
        Some(v) if !v.is_null() => {
            serde_json::from_value(v.clone()).map_err(|e| format!("invalid 'ops' array: {e}"))?
        }
        _ => Vec::new(),
    };
    let allow_noop = opt_bool(args, "allow_noop")?.unwrap_or(false);
    if ops.is_empty() && !allow_noop {
        return Err(
            "xo_state_create requires a non-empty 'ops' array (pass allow_noop: true only if intentionally creating a no-op repeatability clone, F-6)"
                .to_string(),
        );
    }
    let expected: Vec<ExpectedOutcome> = match args.get("expected") {
        Some(v) if !v.is_null() => serde_json::from_value(v.clone())
            .map_err(|e| format!("invalid 'expected' array: {e}"))?,
        _ => Vec::new(),
    };
    let rationale = opt_str(args, "rationale")?.map(str::to_string);
    let hypothesis = opt_str(args, "hypothesis")?.map(str::to_string);
    let batch_reason = opt_str(args, "batch_reason")?.map(str::to_string);
    let activate = opt_bool(args, "activate")?.unwrap_or(true);

    let res = store.create_state_from_ops(
        &parent_id,
        ops,
        title,
        rationale,
        hypothesis,
        expected,
        batch_reason,
        activate,
        AuthorKind::Mcp,
    )?;
    let desc = describe_state(&res.value, Some(&proj))?;
    let summary = format!(
        "Created state {} ({}) from {parent_id} (active={activate}): {}",
        res.value.id,
        res.value.side.map(|s| s.as_str()).unwrap_or("-"),
        res.value
            .change
            .as_ref()
            .map(|c| c.summary.as_str())
            .unwrap_or(&res.value.title)
    );
    Ok(json!({
        "summary": summary,
        "id": res.value.id,
        "side": res.value.side,
        "parent": res.value.parent,
        "describe_text": desc.text,
        "commit": res.commit,
        "warnings": res.warnings,
    }))
}

fn call_xo_state_create_from_yaml(
    args: &Value,
    default_xo_root: Option<&Path>,
) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    let yaml = require_str(args, "yaml")?;
    let activate = opt_bool(args, "activate")?.unwrap_or(true);
    let res = store.create_state_from_yaml(yaml, activate, AuthorKind::Mcp)?;
    let desc = describe_state(&res.value, Some(&proj))?;
    let summary = format!(
        "Created state {} ({}) from YAML (active={activate}): {}.",
        res.value.id,
        res.value.side.map(|s| s.as_str()).unwrap_or("-"),
        res.value.title
    );
    Ok(json!({
        "summary": summary,
        "id": res.value.id,
        "side": res.value.side,
        "parent": res.value.parent,
        "describe_text": desc.text,
        "commit": res.commit,
        "warnings": res.warnings,
    }))
}

fn call_xo_state_activate(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let id = require_str(args, "state")?;
    let st = store.load_state(id)?;
    let res = store.activate_state(id, AuthorKind::Mcp)?;
    Ok(json!({
        "summary": format!("Activated state {} on side '{}'.", st.id, st.side.map(|s| s.as_str()).unwrap_or("-")),
        "id": st.id,
        "side": st.side,
        "active_state": res.value.active_state,
        "commit": res.commit,
        "warnings": res.warnings,
    }))
}

fn call_xo_state_promote(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let id = require_str(args, "state")?;
    let st = store.load_state(id)?;
    let res = store.promote_state(id, AuthorKind::Mcp)?;
    Ok(json!({
        "summary": format!("Promoted state {} to champion on side '{}'.", st.id, st.side.map(|s| s.as_str()).unwrap_or("-")),
        "id": st.id,
        "side": st.side,
        "champion_state": res.value.champion_state,
        "commit": res.commit,
        "warnings": res.warnings,
    }))
}

fn call_xo_state_diff(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let from = require_str(args, "from")?;
    let to = require_str(args, "to")?;
    let diff = store.diff_state_ids(from, to)?;
    Ok(json!({
        "summary": format!("Diff {from} -> {to}: {} ({} op(s)).", diff.summary, diff.ops.len()),
        "from": from,
        "to": to,
        "diff": diff,
    }))
}

fn call_xo_state_list(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let side = opt_side(args)?;
    let rows = store.list_states(side)?;
    let all_meas = list_measurements(&store)?;
    let mut meas_counts: BTreeMap<String, usize> = BTreeMap::new();
    for m in &all_meas {
        if let Some(sid) = &m.state {
            *meas_counts.entry(sid.clone()).or_insert(0) += 1;
        }
    }
    let enriched: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "side": r.side,
                "parent": r.parent,
                "based_on": r.based_on,
                "title": r.title,
                "status": r.status,
                "is_active": r.is_active,
                "is_champion": r.is_champion,
                "measurement_count": meas_counts.get(&r.id).copied().unwrap_or(0),
            })
        })
        .collect();
    let summary = format!(
        "Listed {} state(s){}.",
        enriched.len(),
        side.map(|s| format!(" on side '{}'", s.as_str()))
            .unwrap_or_default()
    );
    Ok(json!({
        "summary": summary,
        "states": enriched,
    }))
}

fn call_xo_state_mirror(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let from = require_str(args, "from")?;
    let to_side = match opt_str(args, "to_side")? {
        Some("left") => Side::Left,
        Some("right") => Side::Right,
        Some(other) => {
            return Err(format!(
                "invalid 'to_side' '{other}' (expected 'left' or 'right')"
            ));
        }
        None => {
            let src = store.load_state(from)?;
            match src.side {
                Some(Side::Left) => Side::Right,
                Some(Side::Right) => Side::Left,
                None => return Err("source state has no side; pass explicit 'to_side'".to_string()),
            }
        }
    };
    let copy_measured = opt_bool(args, "copy_measured")?.unwrap_or(false);
    let activate = opt_bool(args, "activate")?.unwrap_or(true);
    let title = opt_str(args, "title")?.map(str::to_string);
    let asymmetry_reason = opt_str(args, "asymmetry_reason")?.map(str::to_string);
    let res = store.mirror_state(
        from,
        to_side,
        copy_measured,
        title,
        asymmetry_reason,
        activate,
        AuthorKind::Mcp,
    )?;
    Ok(json!({
        "summary": format!("Mirrored state {from} -> {} on side '{}' (copy_measured={copy_measured}).", res.value.id, to_side.as_str()),
        "id": res.value.id,
        "side": res.value.side,
        "based_on": res.value.based_on,
        "commit": res.commit,
        "warnings": res.warnings,
    }))
}

fn call_xo_measurement_list_source(
    args: &Value,
    default_xo_root: Option<&Path>,
) -> Result<Value, String> {
    let path = PathBuf::from(require_str(args, "path")?);
    let project_opt = if let Some(project) = opt_str(args, "project")? {
        let xo_root_arg = opt_path(args, "xo_root")?;
        let (store, _) = open_xo_store(project, xo_root_arg.as_deref(), default_xo_root)?;
        Some(store.load_project()?)
    } else {
        None
    };
    let entries = list_source_entries(&path, project_opt.as_ref())?;
    let summary = format!(
        "Found {} measurement entry/entries in '{}'.",
        entries.len(),
        path.file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string())
    );
    Ok(json!({
        "summary": summary,
        "entries": entries,
    }))
}

fn call_xo_measurement_import(
    args: &Value,
    default_xo_root: Option<&Path>,
) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let path = PathBuf::from(require_str(args, "path")?);
    let mappings_val = args
        .get("mappings")
        .ok_or_else(|| "missing required array parameter 'mappings'".to_string())?;
    let mappings: Vec<ImportMappingItem> = serde_json::from_value(mappings_val.clone())
        .map_err(|e| format!("invalid 'mappings': {e}"))?;

    let imported = roomfir_core::xover::ingest::import_measurements_with_commit(
        &store,
        &path,
        &mappings,
        AuthorKind::Mcp,
        false,
    )?;
    let proj = store.load_project()?;
    let bands = derive_band_plan(&proj);

    let mut digest_summaries = Vec::new();
    let mut all_warnings = imported.warnings.clone();
    for meta in &imported.value {
        match compute_and_store_digest(&store, &meta.id, false, AuthorKind::Mcp) {
            Ok(run) => {
                if let Err(e) = reconcile_problems_for_digest(
                    &store,
                    &run.digest,
                    &proj,
                    &bands,
                    AuthorKind::Mcp,
                ) {
                    all_warnings.push(format!(
                        "problem reconciliation for '{}' failed: {e}",
                        meta.id
                    ));
                }
                digest_summaries.push(json!({
                    "id": meta.id,
                    "side": meta.side,
                    "state": meta.state,
                    "kind": meta.kind,
                    "position": meta.position,
                    "ref_level_db": run.digest.facts.ref_level_db,
                    "gate_valid_above_hz": run.digest.quality.gate_valid_above_hz,
                }));
            }
            Err(e) => {
                all_warnings.push(format!("digest for '{}' skipped/failed: {e}", meta.id));
            }
        }
    }
    // G3-7: Commit imported measurement files + computed digests + problems together in one
    // path-scoped commit so digests are never left dangling for later commits to sweep up.
    let ids: Vec<&str> = imported.value.iter().map(|m| m.id.as_str()).collect();
    let mut commit_paths: Vec<String> = Vec::with_capacity(imported.value.len() * 2 + 3);
    for meta in &imported.value {
        commit_paths.push(format!("measurements/{}", meta.id));
        commit_paths.push(meta.source.file.clone());
    }
    commit_paths.push("problems.yaml".to_string());
    commit_paths.push("project.yaml".to_string());
    commit_paths.push("journal.yaml".to_string());
    let commit_refs: Vec<&str> = commit_paths.iter().map(String::as_str).collect();
    let src_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "source".to_string());
    let commit = roomfir_core::xover::repo::auto_commit_project_paths(
        store.root(),
        store.slug(),
        &format!("import {} ({src_name})", ids.join(",")),
        AuthorKind::Mcp,
        &commit_refs,
    );
    if let Some(ref w) = commit.warning {
        all_warnings.push(w.clone());
    }
    let summary = format!(
        "Imported {} measurement(s) [{}]; computed {}/{} digest(s).",
        ids.len(),
        ids.join(", "),
        digest_summaries.len(),
        ids.len()
    );
    Ok(json!({
        "summary": summary,
        "imported": digest_summaries,
        "commit": commit,
        "warnings": all_warnings,
    }))
}

fn call_xo_measurement_capture(
    args: &Value,
    default_xo_root: Option<&Path>,
) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    let kind = opt_measurement_kind(args, "kind")?
        .ok_or_else(|| "missing required parameter 'kind'".to_string())?;
    let active_ways = opt_string_array(args, "active_ways")?
        .ok_or_else(|| "missing required string array 'active_ways'".to_string())?;
    let position = resolve_position(args, &proj)?;
    let explicit_state = opt_str(args, "state")?.map(str::to_string);
    let side = if let Some(ref sid) = explicit_state {
        let st = store.load_state(sid)?;
        if let Some(explicit_side) = opt_side(args)? {
            if let Some(st_side) = st.side
                && st_side != explicit_side
            {
                return Err(format!(
                    "side conflict: state '{sid}' belongs to side '{}', not '{}'",
                    st_side.as_str(),
                    explicit_side.as_str()
                ));
            }
            explicit_side
        } else {
            st.side.ok_or_else(|| {
                "missing required parameter 'side' ('left' or 'right')".to_string()
            })?
        }
    } else {
        require_side(args)?
    };
    let state = explicit_state.or_else(|| {
        if !kind.is_networkless() {
            proj.active_state.get(&side).cloned().flatten()
        } else {
            None
        }
    });
    let crossover = opt_str(args, "crossover")?.map(str::to_string).or_else(|| {
        if matches!(
            kind,
            MeasurementKind::NullReverse | MeasurementKind::PairSum
        ) && proj.crossovers.len() == 1
        {
            Some(proj.crossovers[0].id.clone())
        } else {
            None
        }
    });
    let polarity_override: BTreeMap<String, roomfir_core::xover::schema::Polarity> =
        match args.get("polarity_override") {
            Some(v) if !v.is_null() => serde_json::from_value(v.clone())
                .map_err(|e| format!("invalid 'polarity_override': {e}"))?,
            _ => BTreeMap::new(),
        };
    let probe = match args.get("probe") {
        Some(v) if !v.is_null() => {
            Some(serde_json::from_value(v.clone()).map_err(|e| format!("invalid 'probe': {e}"))?)
        }
        _ => None,
    };
    let mounting = match args.get("mounting") {
        Some(v) if !v.is_null() => Some(
            serde_json::from_value(v.clone()).map_err(|e| format!("invalid 'mounting': {e}"))?,
        ),
        _ => None,
    };

    if args.get("max_level_dbfs").is_some_and(|v| !v.is_null()) {
        return Err(format!(
            "'max_level_dbfs' is server-enforced at {HARD_MAX_XO_LEVEL_DBFS:.1} dBFS and cannot be overridden"
        ));
    }

    let req = XoCaptureRequest {
        side,
        state: state.clone(),
        session: opt_str(args, "session")?.map(str::to_string),
        kind,
        active_ways,
        inactive_handling: Default::default(),
        polarity_override,
        crossover,
        position,
        angle: None,
        mounting,
        probe,
        fir: opt_str(args, "fir")?.map(str::to_string),
        repeat_of: opt_str(args, "repeat_of")?.map(str::to_string),
        conditions: None,
        start_hz: opt_f64(args, "start_hz")?.unwrap_or(DEFAULT_XO_CAPTURE_START_HZ),
        end_hz: opt_f64(args, "end_hz")?.unwrap_or(DEFAULT_XO_CAPTURE_END_HZ),
        duration_s: opt_f64(args, "duration_s")?.unwrap_or(DEFAULT_XO_CAPTURE_DURATION_S),
        level_dbfs: opt_f64(args, "level_dbfs")?.unwrap_or(DEFAULT_XO_CAPTURE_LEVEL_DBFS),
        max_level_dbfs: HARD_MAX_XO_LEVEL_DBFS,
        playback_gain_db: opt_f64(args, "playback_gain_db")?.unwrap_or(DEFAULT_XO_PLAYBACK_GAIN_DB),
        acoustic_timing_ref: opt_bool(args, "acoustic_timing_ref")?.unwrap_or(false),
        excitation_channel: None,
        confirm_playback: opt_bool(args, "confirm_playback")?.unwrap_or(false),
        mic_angle_deg: opt_f64(args, "mic_angle_deg")?,
        xo_detail_sweep: opt_bool(args, "xo_detail_sweep")?.unwrap_or(true),
        xo_detail_duration_s: opt_f64(args, "xo_detail_duration_s")?
            .unwrap_or(DEFAULT_XO_DETAIL_DURATION_S),
    };

    if opt_bool(args, "plan_only")?.unwrap_or(false) {
        let st_obj = match state.as_deref() {
            Some(sid) => Some(store.load_state(sid)?),
            None => None,
        };
        let check =
            validate_capture_request_with_store(Some(&store), &proj, st_obj.as_ref(), &req)?;
        let (prompt, prompt_safety) = build_capture_wiring_prompt(&proj, st_obj.as_ref(), &req);
        let safety = check.safety_note.or(prompt_safety);
        return Ok(json!({
            "summary": format!("Bench wiring prompt ready (no audio played): {prompt}"),
            "wiring_prompt": prompt,
            "safety_note": safety,
            "effective_start_hz": check.effective_start_hz,
            "tweeter_floor_clamped": check.tweeter_floor_clamped,
            "confirm_playback_required": true,
        }));
    }

    let cal_opt = match opt_path(args, "cal_path")? {
        Some(p) => Some(MicCalibration::load(&p)?),
        None => None,
    };
    let dac_filter = opt_str(args, "dac_filter")?;
    let mic_filter = opt_str(args, "mic_filter")?;
    let res = capture_xo_measurement_live(
        &store,
        &req,
        dac_filter,
        mic_filter,
        cal_opt.as_ref(),
        AuthorKind::Mcp,
    )?;
    let summary = format!(
        "Captured {} ({}, {:?}, pos={}): ref={:.1} dB, SNR={:.1} dB, start={:.0} Hz (tweeter_clamped={}).",
        res.value.measurement.id,
        res.value.measurement.side.as_str(),
        res.value.measurement.kind,
        res.value.measurement.position,
        res.value.ref_level_db,
        res.value.capture.snr_db,
        res.value.capture.sweep_start_hz,
        res.value.capture.tweeter_floor_clamped
    );
    Ok(json!({
        "summary": summary,
        "result": res.value,
        "commit": res.commit,
        "warnings": res.warnings,
    }))
}

fn call_xo_measurement_list(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let side_filter = opt_side(args)?;
    let state_filter = opt_str(args, "state")?;
    let kind_filter = opt_measurement_kind(args, "kind")?;
    let pos_filter = opt_str(args, "position")?;
    let xo_filter = opt_str(args, "crossover")?;

    let mut rows = list_measurements(&store)?;
    rows.retain(|m| {
        side_filter.is_none_or(|s| m.side == s)
            && state_filter.is_none_or(|st| m.state.as_deref() == Some(st))
            && kind_filter.is_none_or(|k| m.kind == k)
            && pos_filter.is_none_or(|p| m.position == p)
            && xo_filter.is_none_or(|x| m.crossover.as_deref() == Some(x))
    });
    let compact: Vec<Value> = rows
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "side": m.side,
                "state": m.state,
                "kind": m.kind,
                "active_ways": m.active_ways,
                "crossover": m.crossover,
                "position": m.position,
                "session": m.session,
            })
        })
        .collect();
    Ok(json!({
        "summary": format!("Found {} matching measurement(s).", compact.len()),
        "measurements": compact,
    }))
}

fn call_xo_measurement_digest(
    args: &Value,
    default_xo_root: Option<&Path>,
) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let id = require_str(args, "measurement")?;
    let detail = parse_detail(args)?;
    let band_ids = opt_string_array(args, "bands")?;

    let digest = match load_digest(&store, id) {
        Ok(d) => d,
        Err(_) => compute_and_store_digest(&store, id, false, AuthorKind::Mcp)?.digest,
    };
    let filtered = format_digest_detail(&digest, detail, band_ids.as_deref());
    let summary = format!(
        "Digest for {} ({}, {:?}): ref={:.1} dB, gate_valid>={:.0} Hz, {} feature(s), {} evaluation band(s).",
        filtered.measurement,
        filtered.side.as_str(),
        filtered.kind,
        filtered.facts.ref_level_db,
        filtered.quality.gate_valid_above_hz,
        filtered.facts.features.len(),
        filtered.evaluation.bands.len()
    );
    Ok(json!({
        "summary": summary,
        "detail": detail,
        "digest": filtered,
    }))
}

fn call_xo_measurement_curves(
    args: &Value,
    default_xo_root: Option<&Path>,
) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let id = require_str(args, "measurement")?;
    let points = opt_usize(args, "points")?.unwrap_or(100);
    if points == 0 || points > 200 {
        return Err(format!(
            "parameter 'points' must be in 1..=200 (got {points})"
        ));
    }
    let proj = store.load_project()?;
    let (f_lo, f_hi) = resolve_band_freq_range(args, &proj)?;
    let curves = match load_curves(&store, id) {
        Ok(c) => c,
        Err(_) => {
            compute_and_store_digest(&store, id, false, AuthorKind::Mcp)?;
            load_curves(&store, id)?
        }
    };
    let filtered: Vec<_> = curves
        .rows
        .iter()
        .filter(|r| r.freq_hz >= f_lo && r.freq_hz <= f_hi)
        .collect();
    let decimated = decimate_rows(&filtered, points);
    let compact: Vec<Value> = decimated
        .iter()
        .map(|r| {
            json!({
                "freq_hz": r.freq_hz,
                "spl_db": r.spl_db,
                "spl_db_s6": r.spl_db_s6,
                "phase_deg": r.phase_deg,
                "minphase_deg": r.minphase_deg,
                "thd_pct": r.thd_pct,
                "valid": r.valid,
            })
        })
        .collect();
    let summary = format!(
        "Returned {} decimated curve point(s) for {} over {:.0}-{:.0} Hz (from {} native bins).",
        compact.len(),
        id,
        f_lo,
        f_hi,
        filtered.len()
    );
    Ok(json!({
        "summary": summary,
        "measurement": id,
        "range_hz": [f_lo, f_hi],
        "points": compact,
    }))
}

fn call_xo_digest_refresh(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let scope = if let Some(id) = opt_str(args, "measurement")? {
        RefreshScope::One(id.to_string())
    } else if opt_bool(args, "all")?.unwrap_or(false) {
        RefreshScope::All
    } else {
        RefreshScope::Stale
    };
    let results = refresh_digests(&store, scope, AuthorKind::Mcp)?;
    let facts_recomputed = results.iter().filter(|r| r.recomputed_facts).count();
    let eval_recomputed = results.iter().filter(|r| r.recomputed_evaluation).count();
    let summary = format!(
        "Processed {} digest(s): {} facts recomputed, {} evaluation(s) recomputed.",
        results.len(),
        facts_recomputed,
        eval_recomputed
    );
    let rows: Vec<Value> = results
        .iter()
        .map(|r| {
            json!({
                "measurement": r.digest.measurement,
                "recomputed_facts": r.recomputed_facts,
                "recomputed_evaluation": r.recomputed_evaluation,
            })
        })
        .collect();
    Ok(json!({
        "summary": summary,
        "refreshed": rows,
    }))
}

fn call_xo_null_test(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    let null_id = match opt_str(args, "measurement")? {
        Some(id) => id.to_string(),
        None => {
            let state_id = resolve_state_id(args, &proj)?;
            let st = store.load_state(&state_id)?;
            let side = resolve_checked_side(args, &st)?;
            let xo = opt_str(args, "crossover")?;
            let pos = opt_str(args, "position")?;
            list_measurements(&store)?
                .into_iter()
                .rev()
                .find(|m| {
                    m.side == side
                        && m.state.as_deref() == Some(state_id.as_str())
                        && m.kind == MeasurementKind::NullReverse
                        && xo.is_none_or(|x| m.crossover.as_deref() == Some(x))
                        && pos.is_none_or(|p| m.position == p)
                })
                .map(|m| m.id)
                .ok_or_else(|| {
                    format!(
                        "no null_reverse measurement found for state '{state_id}' (pass explicit 'measurement' ID)"
                    )
                })?
        }
    };
    let sum_id = opt_str(args, "sum_measurement")?;
    let res = evaluate_null_test(&store, &null_id, sum_id, AuthorKind::Mcp)?;
    let summary = format!(
        "Null test {} ({} vs {}): depth {:.1} dB at {:.0} Hz (offset {:+.2} oct), equiv phase error {:.1} deg, shape {:?}.",
        res.crossover,
        res.paired_sum.as_deref().unwrap_or("-"),
        null_id,
        res.null_depth_db,
        res.null_freq_hz,
        res.null_offset_oct,
        res.equiv_phase_error_deg,
        res.shape
    );
    Ok(json!({
        "summary": summary,
        "null_test": res,
    }))
}

fn call_xo_crossover_evaluate(
    args: &Value,
    default_xo_root: Option<&Path>,
) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    let state_id = resolve_state_id(args, &proj)?;
    let st = store.load_state(&state_id)?;
    let side = resolve_checked_side(args, &st)?;
    let crossover = opt_str(args, "crossover")?
        .map(str::to_string)
        .or_else(|| proj.crossovers.first().map(|c| c.id.clone()))
        .ok_or_else(|| "project has no crossovers defined".to_string())?;
    let position = resolve_position(args, &proj)?;
    let res = evaluate_crossover(
        &store,
        side,
        &state_id,
        &crossover,
        &position,
        AuthorKind::Mcp,
    )?;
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
    let summary = format!(
        "Crossover {} ({} {}, pos={}): acoustic xo {:.0} Hz, slopes {sa}/{sb} dB/oct, phase_diff={:?} deg (basis={:?}).",
        res.summary.crossover,
        side.as_str(),
        state_id,
        position,
        res.summary.acoustic_xo_hz,
        res.summary.phase_diff_at_xo_deg,
        res.summary.timing_basis
    );
    Ok(json!({
        "summary": summary,
        "evaluation": res,
    }))
}

fn call_xo_compare(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    let a = require_str(args, "a")?;
    let b = require_str(args, "b")?;
    let force = opt_bool(args, "force")?.unwrap_or(false);
    let rationale = opt_str(args, "rationale")?.map(str::to_string);
    let detail = parse_detail(args)?;

    let (meas_a, meas_b) = if a.starts_with('M') && b.starts_with('M') {
        (a.to_string(), b.to_string())
    } else if a.starts_with('S') && b.starts_with('S') {
        let kind = opt_measurement_kind(args, "kind")?.unwrap_or(MeasurementKind::Summed);
        let pos = resolve_position(args, &proj)?;
        let all = list_measurements(&store)?;
        let pick = |sid: &str| -> Result<String, String> {
            all.iter()
                .rev()
                .find(|m| m.state.as_deref() == Some(sid) && m.kind == kind && m.position == pos)
                .map(|m| m.id.clone())
                .ok_or_else(|| {
                    format!(
                        "no {:?} measurement found for state '{sid}' at '{pos}'",
                        kind
                    )
                })
        };
        (pick(a)?, pick(b)?)
    } else {
        return Err("parameters 'a' and 'b' must both be measurement IDs (Mxxxx) or both be state IDs (Sxxxx)".to_string());
    };

    let res = compare_measurements(&store, &meas_a, &meas_b, force, rationale, AuthorKind::Mcp)?;
    let mut cmp = res.value;
    if detail == DetailLevel::Brief && cmp.bands.len() > 8 {
        cmp.bands.truncate(8);
    }
    let summary = format!(
        "Comparison {} ({} vs {}): verdict={:?} (confidence={:?}), {} band(s), {} anomaly/anomalies.",
        cmp.id,
        meas_a,
        meas_b,
        cmp.verdict,
        cmp.confidence,
        cmp.bands.len(),
        cmp.anomalies.len()
    );
    Ok(json!({
        "summary": summary,
        "comparison": cmp,
        "commit": res.commit,
        "warnings": res.warnings,
    }))
}

fn call_xo_iteration_verdict(
    args: &Value,
    default_xo_root: Option<&Path>,
) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    let state_b = resolve_state_id(args, &proj)?;
    let st_b = store.load_state(&state_b)?;
    let side = resolve_checked_side(args, &st_b)?;
    let state_a = match opt_str(args, "parent")? {
        Some(p) => p.to_string(),
        None => st_b
            .parent
            .clone()
            .ok_or_else(|| format!("state '{state_b}' has no parent; pass explicit 'parent'"))?,
    };
    let position = resolve_position(args, &proj)?;
    let rep =
        evaluate_iteration_verdict(&store, side, &state_a, &state_b, &position, AuthorKind::Mcp)?;
    let summary = format!(
        "Iteration verdict ({} {} -> {} at {}): {:?} (confidence={:?}, {} comparison(s)). {}",
        side.as_str(),
        state_a,
        state_b,
        position,
        rep.verdict,
        rep.confidence,
        rep.comparisons.len(),
        rep.summary
    );
    Ok(json!({
        "summary": summary,
        "verdict": rep,
    }))
}

fn call_xo_problems(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    if opt_bool(args, "rebuild")?.unwrap_or(false) {
        let rebuilt = rebuild_problems_ledger(&store, AuthorKind::Mcp)?;
        return Ok(json!({
            "summary": format!("Rebuilt problems ledger from measurement digests ({} problem(s)).", rebuilt.problems.len()),
            "problems": rebuilt.problems,
        }));
    }
    if let Some(pid) = opt_str(args, "problem_id")? {
        let status_str = require_str(args, "set_status")?;
        let status: ProblemStatus = serde_json::from_value(Value::String(status_str.to_string()))
            .map_err(|_| {
            format!(
                "invalid 'set_status' '{status_str}' (expected open|improving|resolved|regressed|accepted|wontfix|deferred_to_fir)"
            )
        })?;
        let note = opt_str(args, "note")?.map(str::to_string);
        let updated = update_problem_status(&store, pid, status, note, AuthorKind::Mcp)?;
        return Ok(json!({
            "summary": format!("Updated problem {} status to {:?}.", updated.id, updated.status),
            "problem": updated,
        }));
    }

    let side_filter: Option<ProblemSide> = match opt_str(args, "side")? {
        None => None,
        Some("left") => Some(ProblemSide::Left),
        Some("right") => Some(ProblemSide::Right),
        Some("pair") => Some(ProblemSide::Pair),
        Some(other) => {
            return Err(format!(
                "invalid 'side' '{other}' (expected left|right|pair)"
            ));
        }
    };
    let status_filter: Option<ProblemStatus> = match opt_str(args, "status")? {
        None => None,
        Some(s) => Some(
            serde_json::from_value(Value::String(s.to_string()))
                .map_err(|_| format!("invalid 'status' filter '{s}'"))?,
        ),
    };
    let detail = parse_detail(args)?;
    let ledger = load_problems_ledger(&store)?;
    let mut items: Vec<_> = ledger
        .problems
        .into_iter()
        .filter(|p| {
            side_filter.is_none_or(|s| p.side == s) && status_filter.is_none_or(|st| p.status == st)
        })
        .collect();
    if detail == DetailLevel::Brief && items.len() > 15 {
        items.truncate(15);
    }
    Ok(json!({
        "summary": format!("Returning {} problem(s) from ledger.", items.len()),
        "problems": items,
    }))
}

fn call_xo_measurement_plan(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    let state_override = opt_str(args, "state")?;
    // F2-7: When `state` is provided, derive & cross-check `side` from that state instead of
    // silently defaulting to `left`.
    let side = if let Some(sid) = state_override {
        let st = store.load_state(sid)?;
        resolve_checked_side(args, &st)?
    } else {
        opt_side(args)?.unwrap_or_else(|| resolve_default_side(&proj))
    };
    let pos_override = opt_str(args, "position")?;
    let plan = build_measurement_plan(&store, side, state_override, pos_override)?;
    let summary = plan.summary.clone();
    Ok(json!({
        "summary": summary,
        "plan": plan,
    }))
}

fn call_xo_suggest_next(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    let side = opt_side(args)?.unwrap_or_else(|| resolve_default_side(&proj));
    let sug = suggest_next_steps(&store, side)?;
    let summary = sug.summary.clone();
    Ok(json!({
        "summary": summary,
        "suggestions": sug,
    }))
}

fn call_xo_pair_match(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    let kind = opt_measurement_kind(args, "kind")?.unwrap_or(MeasurementKind::Summed);
    let pos = resolve_position(args, &proj)?;
    let left_state = opt_str(args, "left_state")?;
    let right_state = opt_str(args, "right_state")?;
    let res = evaluate_pair_match(&store, kind, &pos, left_state, right_state, AuthorKind::Mcp)?;
    let summary = res.value.summary.clone();
    Ok(json!({
        "summary": summary,
        "pair_match": res.value,
        "commit": res.commit,
        "warnings": res.warnings,
    }))
}

fn call_xo_session_start(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    let side = require_side(args)?;
    let position = resolve_position(args, &proj)?;
    let notes = opt_str(args, "notes")?.map(str::to_string);
    let rec = start_session(&store, side, position.clone(), notes, AuthorKind::Mcp)?;
    let plan = build_measurement_plan(&store, side, None, Some(&position)).ok();
    let summary = format!(
        "Started session {} on side '{}' at position '{}'. Run a naked control sweep first (D4).",
        rec.id,
        side.as_str(),
        position
    );
    Ok(json!({
        "summary": summary,
        "session": rec,
        "plan_summary": plan.map(|p| p.summary),
    }))
}

fn call_xo_note(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let text = require_str(args, "text")?.to_string();
    let side = opt_side(args)?;
    let state_id = opt_str(args, "state")?.map(str::to_string);
    let measurement_id = opt_str(args, "measurement")?.map(str::to_string);
    let rating = opt_usize(args, "rating_1_to_5")?
        .map(|n| u8::try_from(n).map_err(|_| "'rating_1_to_5' out of range".to_string()))
        .transpose()?;
    let music = opt_str(args, "music")?.map(str::to_string);
    let ambient_temp_c = opt_f64(args, "ambient_temp_c")?;
    let res = store.add_note(
        text,
        side,
        state_id,
        measurement_id,
        rating,
        music,
        ambient_temp_c,
        AuthorKind::Mcp,
    )?;
    Ok(json!({
        "summary": format!("Recorded note {}.", res.value.id),
        "note": res.value,
        "commit": res.commit,
        "warnings": res.warnings,
    }))
}

fn call_xo_attach(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let path = PathBuf::from(require_str(args, "path")?);
    let caption = require_str(args, "caption")?.to_string();
    let side = opt_side(args)?;
    let state_id = opt_str(args, "state")?.map(str::to_string);
    let measurement_id = opt_str(args, "measurement")?.map(str::to_string);
    let res = store.add_attachment(
        &path,
        caption,
        side,
        state_id,
        measurement_id,
        AuthorKind::Mcp,
    )?;
    Ok(json!({
        "summary": format!("Attached '{}' as {} (sha256={}...).", res.value.original_filename, res.value.id, &res.value.sha256[..12]),
        "attachment": res.value,
        "commit": res.commit,
        "warnings": res.warnings,
    }))
}

fn call_xo_timing_fit(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    let run = opt_bool(args, "run")?.unwrap_or(true);
    let side = opt_side(args)?;
    let crossover = opt_str(args, "crossover")?
        .map(str::to_string)
        .or_else(|| proj.crossovers.first().map(|c| c.id.clone()));
    let position = resolve_position(args, &proj)?;

    if run {
        let state_id = resolve_state_id(args, &proj)?;
        let st = store.load_state(&state_id)?;
        let eff_side = resolve_checked_side(args, &st)?;
        let xo = crossover.ok_or_else(|| "project has no crossovers defined".to_string())?;
        let accept_drift = opt_bool(args, "accept_drift")?.unwrap_or(false);
        let eval = evaluate_crossover_with_opts(
            &store,
            eff_side,
            &state_id,
            &xo,
            &position,
            accept_drift,
            AuthorKind::Mcp,
        )?;
        let summary = match &eval.timing_fit {
            Some(tf) => format!(
                "Timing fit {} ({} {}, pos={}): tau={:+.3} ms, residual={:.2} dB, drift_detected={}.",
                xo,
                eff_side.as_str(),
                state_id,
                position,
                tf.tau_ms,
                tf.residual_rms_db,
                tf.position_drift_detected
            ),
            None => format!(
                "Crossover {} ({} {}, pos={}) evaluated with timing_basis={:?} (no min-phase delay fit required).",
                xo,
                eff_side.as_str(),
                state_id,
                position,
                eval.summary.timing_basis
            ),
        };
        return Ok(json!({
            "summary": summary,
            "timing_basis": eval.summary.timing_basis,
            "timing_fit": eval.timing_fit,
        }));
    }

    let stored = load_stored_timing_fits(&store)?;
    if let (Some(s), Some(xo)) = (side, crossover.as_deref()) {
        let key = StoredTimingFits::key(s, xo, &position);
        let rec = stored.entries.get(&key);
        let summary = match rec {
            Some(r) => format!(
                "Stored timing fit {key}: tau={:+.3} ms (state={}, residual={:.2} dB).",
                r.tau_ms, r.state_id, r.residual_rms_db
            ),
            None => format!("No stored timing fit for {key}."),
        };
        return Ok(json!({
            "summary": summary,
            "key": key,
            "fit": rec,
        }));
    }
    Ok(json!({
        "summary": format!("Loaded {} stored timing fit series.", stored.entries.len()),
        "fits": stored.entries,
    }))
}

fn call_xo_simulate(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    let state_id = resolve_state_id(args, &proj)?;
    let drive_vrms = opt_f64(args, "drive_vrms")?;
    let detail = parse_detail(args)?;
    let mut rep = simulate_state(&store, &state_id, drive_vrms)?;
    if detail == DetailLevel::Brief {
        for w in rep.ways.values_mut() {
            w.transfer_db_sample.clear();
            w.phase_deg_sample.clear();
        }
        rep.input_impedance.z_mag_sample.clear();
    }
    let summary = rep.summary.clone();
    Ok(json!({
        "summary": summary,
        "simulation": rep,
    }))
}

fn call_xo_what_if(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    let parent_id = match opt_str(args, "parent")? {
        Some(p) => p.to_string(),
        None => resolve_state_id(args, &proj)?,
    };
    let ops: Vec<ChangeOp> = match args.get("ops") {
        Some(v) if !v.is_null() => {
            serde_json::from_value(v.clone()).map_err(|e| format!("invalid 'ops' array: {e}"))?
        }
        _ => return Err("missing required 'ops' array for xo_what_if".to_string()),
    };
    let pos = opt_str(args, "position")?;
    let rep = predict_what_if(&store, &parent_id, &ops, pos)?;
    let summary = rep.summary.clone();
    Ok(json!({
        "summary": summary,
        "what_if": rep,
    }))
}

fn call_xo_sensitivity(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    let state_id = resolve_state_id(args, &proj)?;
    let target_metric = opt_str(args, "target_metric")?.unwrap_or("null_freq_hz");
    let band = opt_str(args, "band")?;
    let pos = opt_str(args, "position")?;
    let rep = compute_sensitivity(&store, &state_id, target_metric, band, pos)?;
    let summary = rep.summary.clone();
    Ok(json!({
        "summary": summary,
        "sensitivity": rep,
    }))
}

fn call_xo_impedance_estimate(
    args: &Value,
    default_xo_root: Option<&Path>,
) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let proj = store.load_project()?;
    // F2-7: Honor optional `state` side inference & conflict check, or fall back to the active
    // working side rather than hard-coding `Side::Left`.
    let side = if let Some(sid) = opt_str(args, "state")? {
        let st = store.load_state(sid)?;
        resolve_checked_side(args, &st)?
    } else {
        opt_side(args)?.unwrap_or_else(|| resolve_default_side(&proj))
    };
    let way = require_str(args, "way")?;
    let refit = opt_bool(args, "refit")?.unwrap_or(true);
    let pos = opt_str(args, "position")?;
    let detail = parse_detail(args)?;

    if refit {
        let mut res = estimate_driver_impedance(&store, side, way, pos, AuthorKind::Mcp)?;
        if detail == DetailLevel::Brief {
            res.value.curve_12oct.clear();
        }
        let summary = res.value.summary.clone();
        return Ok(json!({
            "summary": summary,
            "estimate": res.value,
            "commit": res.commit,
            "warnings": res.warnings,
        }));
    }

    match load_impedance_estimate(&store, side, way)? {
        Some(mut est) => {
            if detail == DetailLevel::Brief {
                est.curve_12oct.clear();
            }
            let summary = est.summary.clone();
            Ok(json!({
                "summary": summary,
                "estimate": est,
            }))
        }
        None => Ok(json!({
            "summary": format!("No stored impedance estimate for {} {way}; pass refit=true to fit.", side.as_str()),
            "estimate": Value::Null,
        })),
    }
}

fn call_xo_report(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    let side = opt_side(args)?;
    let state = opt_str(args, "state")?;
    let out_dir = opt_path(args, "out_dir")?;
    let rep = generate_xo_report(&store, side, state, out_dir.as_deref())?;
    let summary = rep.summary.clone();
    Ok(json!({
        "summary": summary,
        "report": rep,
    }))
}

fn call_xo_pair_fir(args: &Value, default_xo_root: Option<&Path>) -> Result<Value, String> {
    let (store, _) = open_from_args(args, default_xo_root)?;
    if let Some(verify_id) = opt_str(args, "verify_fir_id")? {
        let pos = opt_str(args, "position")?;
        let rep = verify_pair_fir(&store, verify_id, pos, AuthorKind::Mcp)?;
        let summary = rep.summary.clone();
        return Ok(json!({
            "summary": summary,
            "verification": rep,
        }));
    }

    let mut req = PairFirRequest {
        left_state: opt_str(args, "left_state")?.map(str::to_string),
        right_state: opt_str(args, "right_state")?.map(str::to_string),
        position: opt_str(args, "position")?.map(str::to_string),
        ..PairFirRequest::default()
    };
    if let Some(v) = args.get("band_hz")
        && !v.is_null()
    {
        let arr = v
            .as_array()
            .filter(|a| a.len() == 2)
            .ok_or_else(|| "'band_hz' must be a 2-element array [f_lo, f_hi]".to_string())?;
        let lo = arr[0]
            .as_f64()
            .filter(|f| f.is_finite())
            .ok_or_else(|| "'band_hz[0]' must be a finite number".to_string())?;
        let hi = arr[1]
            .as_f64()
            .filter(|f| f.is_finite())
            .ok_or_else(|| "'band_hz[1]' must be a finite number".to_string())?;
        if lo <= 0.0 || hi <= lo {
            return Err("'band_hz' must satisfy 0 < f_lo < f_hi".to_string());
        }
        req.band_hz = [lo, hi];
    }
    if let Some(cap) = opt_f64(args, "max_correction_db")? {
        req.max_correction_db = cap;
    }
    if let Some(sm) = opt_f64(args, "smoothing_oct")? {
        req.smoothing_oct = sm;
    }
    if let Some(tm) = opt_str(args, "target_mode")? {
        req.target_mode = match tm {
            "average" => PairFirTargetMode::Average,
            "left" => PairFirTargetMode::Left,
            "right" => PairFirTargetMode::Right,
            other => {
                return Err(format!(
                    "invalid 'target_mode' '{other}' (expected average|left|right)"
                ));
            }
        };
    }
    if let Some(lp) = opt_bool(args, "linear_phase")? {
        req.linear_phase = lp;
    }
    if let Some(t) = opt_usize(args, "taps")? {
        req.taps = t;
    }
    if let Some(force) = opt_bool(args, "force_ignore_network_fault")? {
        req.force_ignore_network_fault = force;
    }
    if let Some(force_fir) = opt_bool(args, "force_ignore_fir_friendliness")? {
        req.force_ignore_fir_friendliness = force_fir;
    }

    let res = design_pair_matching_fir(&store, &req, AuthorKind::Mcp)?;
    let summary = res.value.summary.clone();
    Ok(json!({
        "summary": summary,
        "fir": res.value,
        "commit": res.commit,
        "warnings": res.warnings,
    }))
}

// ---------------------------------------------------------------------------
// Parsing & projection helpers
// ---------------------------------------------------------------------------

fn require_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    match args.get(key) {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(s.as_str()),
        _ => Err(format!(
            "missing required non-empty string parameter '{key}'"
        )),
    }
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.as_str())),
        Some(Value::String(_)) => Err(format!("parameter '{key}' must not be an empty string")),
        Some(_) => Err(format!("parameter '{key}' must be a string")),
    }
}

fn opt_path(args: &Value, key: &str) -> Result<Option<PathBuf>, String> {
    Ok(opt_str(args, key)?.map(PathBuf::from))
}

fn opt_bool(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("parameter '{key}' must be a boolean")),
    }
}

fn opt_f64(args: &Value, key: &str) -> Result<Option<f64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .filter(|f| f.is_finite())
            .map(Some)
            .ok_or_else(|| format!("parameter '{key}' must be a finite number")),
    }
}

fn opt_usize(args: &Value, key: &str) -> Result<Option<usize>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("parameter '{key}' must be a non-negative integer")),
    }
}

fn opt_string_array(args: &Value, key: &str) -> Result<Option<Vec<String>>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for v in arr {
                let s = v
                    .as_str()
                    .ok_or_else(|| format!("all entries in '{key}' must be strings"))?;
                out.push(s.to_string());
            }
            Ok(Some(out))
        }
        Some(_) => Err(format!("parameter '{key}' must be an array of strings")),
    }
}

fn opt_side(args: &Value) -> Result<Option<Side>, String> {
    match opt_str(args, "side")? {
        None => Ok(None),
        Some("left") => Ok(Some(Side::Left)),
        Some("right") => Ok(Some(Side::Right)),
        Some(other) => Err(format!(
            "invalid 'side' '{other}' (expected 'left' or 'right')"
        )),
    }
}

fn require_side(args: &Value) -> Result<Side, String> {
    opt_side(args)?
        .ok_or_else(|| "missing required parameter 'side' ('left' or 'right')".to_string())
}

fn opt_measurement_kind(args: &Value, key: &str) -> Result<Option<MeasurementKind>, String> {
    match opt_str(args, key)? {
        None => Ok(None),
        Some(s) => serde_json::from_value(Value::String(s.to_string()))
            .map(Some)
            .map_err(|_| format!("invalid measurement kind '{s}'")),
    }
}

fn parse_detail(args: &Value) -> Result<DetailLevel, String> {
    match opt_str(args, "detail")?.unwrap_or("brief") {
        "brief" => Ok(DetailLevel::Brief),
        "normal" => Ok(DetailLevel::Normal),
        "full" => Ok(DetailLevel::Full),
        other => Err(format!(
            "invalid 'detail' '{other}' (expected brief|normal|full)"
        )),
    }
}

/// Pick the most sensible default side when caller omits both `side` and `state` (F2-7):
/// prefer a side with a champion or non-baseline active state (`S0003+`) when the other side is
/// untouched (`S0001`/`S0002`), falling back to `Side::Left` when both are equal/initial.
fn resolve_default_side(proj: &XoProject) -> Side {
    let left_champ = proj
        .champion_state
        .get(&Side::Left)
        .and_then(|o| o.as_deref())
        .is_some();
    let right_champ = proj
        .champion_state
        .get(&Side::Right)
        .and_then(|o| o.as_deref())
        .is_some();
    if right_champ && !left_champ {
        return Side::Right;
    }
    if left_champ && !right_champ {
        return Side::Left;
    }
    let parse_num = |s: Option<&str>| -> u32 {
        s.and_then(|id| id.strip_prefix('S'))
            .and_then(|n| n.parse::<u32>().ok())
            .unwrap_or(0)
    };
    let l_num = parse_num(
        proj.active_state
            .get(&Side::Left)
            .and_then(|o| o.as_deref()),
    );
    let r_num = parse_num(
        proj.active_state
            .get(&Side::Right)
            .and_then(|o| o.as_deref()),
    );
    if r_num > 2 && l_num <= 2 {
        return Side::Right;
    }
    if l_num == 0 && r_num > 0 {
        return Side::Right;
    }
    Side::Left
}

fn resolve_state_id(args: &Value, proj: &XoProject) -> Result<String, String> {
    if let Some(s) = opt_str(args, "state")? {
        return Ok(s.to_string());
    }
    let side = opt_side(args)?.unwrap_or_else(|| resolve_default_side(proj));
    proj.active_state
        .get(&side)
        .cloned()
        .flatten()
        .ok_or_else(|| format!("no active state on side '{}'", side.as_str()))
}

fn resolve_checked_side(
    args: &Value,
    st: &roomfir_core::xover::schema::XoState,
) -> Result<Side, String> {
    match (opt_side(args)?, st.side) {
        (Some(explicit), Some(st_side)) if explicit != st_side => Err(format!(
            "side conflict: state '{}' belongs to side '{}', not '{}'",
            st.id,
            st_side.as_str(),
            explicit.as_str()
        )),
        (Some(explicit), _) => Ok(explicit),
        (None, Some(st_side)) => Ok(st_side),
        (None, None) => Err("missing 'side' ('left' or 'right')".to_string()),
    }
}

fn resolve_position(args: &Value, proj: &XoProject) -> Result<String, String> {
    if let Some(p) = opt_str(args, "position")? {
        return Ok(p.to_string());
    }
    Ok(proj
        .measurement
        .default_position
        .clone()
        .or_else(|| proj.measurement.positions.keys().next().cloned())
        .unwrap_or_else(|| "P1".to_string()))
}

fn resolve_band_freq_range(args: &Value, proj: &XoProject) -> Result<(f64, f64), String> {
    if let Some(v) = args.get("range_hz")
        && !v.is_null()
    {
        let arr = v
            .as_array()
            .filter(|a| a.len() == 2)
            .ok_or_else(|| "'range_hz' must be a 2-element array [f_lo, f_hi]".to_string())?;
        let lo = arr[0]
            .as_f64()
            .filter(|f| f.is_finite())
            .ok_or_else(|| "'range_hz[0]' must be a finite number".to_string())?;
        let hi = arr[1]
            .as_f64()
            .filter(|f| f.is_finite())
            .ok_or_else(|| "'range_hz[1]' must be a finite number".to_string())?;
        if lo <= 0.0 || hi <= lo {
            return Err("'range_hz' must satisfy 0 < f_lo < f_hi".to_string());
        }
        return Ok((lo, hi));
    }
    if let Some(band_id) = opt_str(args, "band")? {
        let bands = derive_band_plan(proj);
        let b = bands
            .iter()
            .find(|b| b.id == band_id)
            .ok_or_else(|| format!("unknown band id '{band_id}'"))?;
        return Ok((b.range_hz[0], b.range_hz[1]));
    }
    Ok((20.0, 20_000.0))
}

fn decimate_rows<'a, T>(rows: &'a [&'a T], max_points: usize) -> Vec<&'a T> {
    if rows.len() <= max_points || max_points == 0 {
        return rows.to_vec();
    }
    if max_points == 1 {
        return vec![rows[0]];
    }
    let last = rows.len() - 1;
    let mut out = Vec::with_capacity(max_points);
    for i in 0..max_points {
        let idx = (i * last) / (max_points - 1);
        out.push(rows[idx]);
    }
    out
}

// ---------------------------------------------------------------------------
// JSON Schemas for the 32 X8 MCP tools
// ---------------------------------------------------------------------------

fn measurement_kind_enum() -> Value {
    json!([
        "summed",
        "pair_sum",
        "driver_solo",
        "null_reverse",
        "driver_naked",
        "naked_probe",
        "nearfield",
        "port",
        "impedance",
        "distortion",
        "off_axis"
    ])
}

/// Discoverable JSON schema for `ChangeOp` tagged union (used by `xo_state_create` & `xo_what_if`, A2-1 / F2-2).
fn change_op_item_schema() -> Value {
    json!({
        "type": "object",
        "required": ["op"],
        "properties": {
            "op": {
                "type": "string",
                "enum": [
                    "set_value", "replace_part", "bypass", "unbypass", "set_polarity",
                    "add_block", "remove_block", "replace_block", "move_block",
                    "set_param", "set_intent", "add_way", "remove_way", "set_driver"
                ]
            },
            "target": { "type": "string", "description": "Dot path e.g. 'tweeter.T_PAD.series' or 'woofer.W_LP.L1'." },
            "from": { "description": "Optional previous value guard for set_value." },
            "to": { "description": "New value with unit (e.g. '4.7R', '6.8uF', '1.2mH'), polarity ('normal'|'inverted' for set_polarity), or parameter value (for set_param)." },
            "part": { "type": "object", "description": "Replacement PartSpec object for replace_part." },
            "key": { "type": "string", "description": "Block parameter name for set_param." },
            "alignment_intent": { "type": ["string", "null"], "description": "Target alignment intent string for set_intent (e.g. 'LR4@2200Hz')." },
            "mode": { "type": "string", "enum": ["short", "open"] },
            "way": { "type": "string" },
            "spec": { "type": "object", "description": "WaySpec object for add_way." },
            "block": { "type": "object" },
            "block_id": { "type": "string" },
            "after": { "type": "string", "description": "Insert position ('start', 'end', or existing block ID)." },
            "driver": { "type": "string" }
        }
    })
}

/// Discoverable JSON schema for `ImportMappingItem` (used by `xo_measurement_import`, A2-1 / F2-2).
fn import_mapping_item_schema() -> Value {
    json!({
        "type": "object",
        "required": ["side", "kind", "active_ways", "position"],
        "properties": {
            "rew_index": { "type": "integer", "minimum": 0, "default": 0 },
            "side": { "type": "string", "enum": ["left", "right"] },
            "state": { "type": "string", "description": "State ID Sxxxx (required for networked kinds, omitted for networkless)." },
            "session": { "type": "string" },
            "kind": { "type": "string", "enum": measurement_kind_enum() },
            "active_ways": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
            "inactive_handling": { "type": "string", "enum": ["disconnected", "shorted"] },
            "polarity_override": { "type": "object", "additionalProperties": { "type": "string", "enum": ["normal", "inverted"] } },
            "crossover": { "type": "string", "description": "Crossover ID e.g. 'X1' (required for null_reverse/pair_sum)." },
            "position": { "type": "string" },
            "mounting": { "type": "string", "enum": ["in_cabinet", "baffle", "bench"] },
            "probe": { "type": "object", "properties": { "R": { "type": "string" }, "measured": { "type": "string" } }, "required": ["R"] },
            "fir": { "type": "string" },
            "repeat_of": { "type": "string" }
        }
    })
}

pub fn xo_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "xo_repo_init",
            "description": "Initialize or adopt a dedicated crossover projects git repository with marker, .gitattributes (LF + Git LFS), .gitignore, and README.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to create/adopt the projects repository (must not be inside the roomfir code repo)." },
                    "lfs": { "type": "string", "enum": ["required", "preferred", "off"], "default": "required" },
                    "auto_commit": { "type": "boolean", "default": true }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "xo_repo_sync",
            "description": "Run public-repo hygiene scan and optionally git pull --rebase + push on the crossover projects repo (only syncs remote when explicitly called).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "xo_root": { "type": "string" },
                    "dry_run": { "type": "boolean", "default": false }
                }
            }
        }),
        json!({
            "name": "xo_project_init",
            "description": "Create a new crossover project (<slug>.xoproj/) with per-side baseline states S0001 (left) and S0002 (right) from YAML or skeleton arguments.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "slug": { "type": "string", "description": "NTFS-safe folder slug (e.g. 'bookshelf-v2')." },
                    "xo_root": { "type": "string" },
                    "name": { "type": "string" },
                    "description": { "type": "string" },
                    "ways": { "type": "array", "items": { "type": "string" }, "default": ["woofer", "tweeter"] },
                    "xo_hz": { "type": "number", "default": 2200.0 },
                    "project_yaml": { "type": "string", "description": "Optional full roomfir.xo_project/1 YAML." },
                    "baseline_left_yaml": { "type": "string" },
                    "baseline_right_yaml": { "type": "string" }
                },
                "required": ["slug"]
            }
        }),
        json!({
            "name": "xo_project_status",
            "description": "Return active/champion states, latest verdicts, open problem counts by severity, stale digest count, and missing measurements per side.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_project_update",
            "description": "Update project goals, crossovers, positions, or drivers (journaled; marks affected digest evaluations stale).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "project_yaml": { "type": "string" },
                    "name": { "type": "string" },
                    "description": { "type": "string" },
                    "goals": { "type": "object" },
                    "crossovers": { "type": "array" },
                    "positions": { "type": "object" },
                    "default_position": { "type": "string" },
                    "drivers": { "type": "object" },
                    "summary": { "type": "string" }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_state_get",
            "description": "Return a crossover state's natural-language description, optional YAML, ASCII ladder, and expanded elements.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "state": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"] },
                    "detail": { "type": "string", "enum": ["brief", "normal", "full"], "default": "brief" },
                    "include_yaml": { "type": "boolean" },
                    "include_expanded": { "type": "boolean" }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_state_validate",
            "description": "Validate arbitrary roomfir.xo_state/1 or roomfir.xo_project/1 YAML without writing to disk.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "yaml": { "type": "string" },
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" }
                },
                "required": ["yaml"]
            }
        }),
        json!({
            "name": "xo_state_create",
            "description": "Create an immutable child crossover state by applying structured ChangeOps with hypothesis and expected outcomes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "parent": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"] },
                    "title": { "type": "string" },
                    "ops": { "type": "array", "items": change_op_item_schema(), "minItems": 1 },
                    "allow_noop": { "type": "boolean", "default": false, "description": "Explicitly allow empty ops (e.g. repeatability clone)." },
                    "rationale": { "type": "string" },
                    "hypothesis": { "type": "string" },
                    "expected": { "type": "array", "items": { "type": "object" } },
                    "batch_reason": { "type": "string" },
                    "activate": { "type": "boolean", "default": true }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_state_create_from_yaml",
            "description": "Create an immutable child state from full roomfir.xo_state/1 YAML (change ops auto-derived from parent).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "yaml": { "type": "string" },
                    "activate": { "type": "boolean", "default": true }
                },
                "required": ["project", "yaml"]
            }
        }),
        json!({
            "name": "xo_state_activate",
            "description": "Set the state currently soldered on the bench (`active_state`) for its side.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "state": { "type": "string" }
                },
                "required": ["project", "state"]
            }
        }),
        json!({
            "name": "xo_state_promote",
            "description": "Promote a state to `champion_state` for its side.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "state": { "type": "string" }
                },
                "required": ["project", "state"]
            }
        }),
        json!({
            "name": "xo_state_diff",
            "description": "Compute structured ChangeOp diff between any two states (same-side or cross-side).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "from": { "type": "string" },
                    "to": { "type": "string" }
                },
                "required": ["project", "from", "to"]
            }
        }),
        json!({
            "name": "xo_state_list",
            "description": "List the crossover state tree with titles, active/champion flags, and measurement counts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"] }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_state_mirror",
            "description": "Copy a state's circuit topology/nominal parts to the opposite speaker side (§5.7).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "from": { "type": "string" },
                    "to_side": { "type": "string", "enum": ["left", "right"] },
                    "copy_measured": { "type": "boolean", "default": false },
                    "title": { "type": "string" },
                    "asymmetry_reason": { "type": "string" },
                    "activate": { "type": "boolean", "default": true }
                },
                "required": ["project", "from"]
            }
        }),
        json!({
            "name": "xo_measurement_list_source",
            "description": "List measurement entries inside an .mdat, .wav, .txt, .frd, or .zma file with proposed mappings before import.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "xo_measurement_import",
            "description": "Import measurement file(s) with explicit mapping metadata into content-addressed raw storage, compute digests immediately, and reconcile problems.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "path": { "type": "string" },
                    "mappings": { "type": "array", "items": import_mapping_item_schema(), "minItems": 1 }
                },
                "required": ["project", "path", "mappings"]
            }
        }),
        json!({
            "name": "xo_measurement_capture",
            "description": "Live single-channel crossover measurement capture via WASAPI Exclusive DAC + UMIK microphone (requires confirm_playback=true; enforces D11 hardcoded 800 Hz tweeter floor and -6 dBFS ceiling, stores full mic recording + capture.yaml + digest; supports optional opposite-channel acoustic timing ref chirp).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"] },
                    "state": { "type": "string" },
                    "session": { "type": "string" },
                    "kind": { "type": "string", "enum": measurement_kind_enum() },
                    "active_ways": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "crossover": { "type": "string" },
                    "polarity_override": { "type": "object", "additionalProperties": { "type": "string", "enum": ["normal", "inverted"] } },
                    "position": { "type": "string" },
                    "mounting": { "type": "string", "enum": ["in_cabinet", "baffle", "bench"] },
                    "probe": { "type": "object", "properties": { "R": { "type": "string" }, "measured": { "type": "string" } }, "required": ["R"] },
                    "fir": { "type": "string" },
                    "repeat_of": { "type": "string" },
                    "start_hz": { "type": "number", "default": DEFAULT_XO_CAPTURE_START_HZ },
                    "end_hz": { "type": "number", "default": DEFAULT_XO_CAPTURE_END_HZ },
                    "duration_s": { "type": "number", "default": DEFAULT_XO_CAPTURE_DURATION_S },
                    "level_dbfs": { "type": "number", "maximum": -6.0, "default": DEFAULT_XO_CAPTURE_LEVEL_DBFS },
                    "playback_gain_db": { "type": "number", "maximum": 0.0, "default": DEFAULT_XO_PLAYBACK_GAIN_DB },
                    "acoustic_timing_ref": { "type": "boolean", "default": false },
                    "dac_filter": { "type": "string" },
                    "mic_filter": { "type": "string" },
                    "cal_path": { "type": "string" },
                    "mic_angle_deg": { "type": "number" },
                    "xo_detail_sweep": { "type": "boolean", "default": true, "description": "Automatically repeat with a higher-resolution crossover-region sweep and splice into the composite IR (respects D11 >= 800 Hz tweeter floor)." },
                    "xo_detail_duration_s": { "type": "number", "default": DEFAULT_XO_DETAIL_DURATION_S, "description": "Duration in seconds of the detailed crossover-region sweep." },
                    "plan_only": { "type": "boolean", "default": false },
                    "confirm_playback": { "type": "boolean", "default": false }
                },
                "required": ["project", "side", "kind", "active_ways"]
            }
        }),
        json!({
            "name": "xo_measurement_list",
            "description": "List imported measurements filtered by side, state, kind, position, or crossover.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"] },
                    "state": { "type": "string" },
                    "kind": { "type": "string", "enum": measurement_kind_enum() },
                    "position": { "type": "string" },
                    "crossover": { "type": "string" }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_measurement_digest",
            "description": "Return a measurement's cached digest (facts + evaluation + quality + null/crossover metrics) with detail level and band filtering.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "measurement": { "type": "string" },
                    "detail": { "type": "string", "enum": ["brief", "normal", "full"], "default": "brief" },
                    "bands": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["project", "measurement"]
            }
        }),
        json!({
            "name": "xo_measurement_curves",
            "description": "Return compact decimated SPL/phase/THD curves for a measurement over a band or frequency range (points <= 200).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "measurement": { "type": "string" },
                    "band": { "type": "string" },
                    "range_hz": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2 },
                    "points": { "type": "integer", "minimum": 1, "maximum": 200, "default": 100 }
                },
                "required": ["project", "measurement"]
            }
        }),
        json!({
            "name": "xo_digest_refresh",
            "description": "Recompute stale, one, or all measurement digests in the project.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "measurement": { "type": "string" },
                    "all": { "type": "boolean", "default": false }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_null_test",
            "description": "Evaluate a reverse-polarity null test (auto-pairing S/N or using explicit IDs) and store metrics in the digest.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "measurement": { "type": "string" },
                    "sum_measurement": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"] },
                    "state": { "type": "string" },
                    "crossover": { "type": "string" },
                    "position": { "type": "string" }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_crossover_evaluate",
            "description": "Evaluate acoustic crossover frequency, stopband slopes, timing fit, phase tracking, and summation error for a state.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"] },
                    "state": { "type": "string" },
                    "crossover": { "type": "string" },
                    "position": { "type": "string" }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_compare",
            "description": "Compare two measurements (Mxxxx) or two states (Sxxxx) with comparability guards, normalization, hypothesis check, and priority-weighted verdict.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "a": { "type": "string" },
                    "b": { "type": "string" },
                    "kind": { "type": "string", "default": "summed" },
                    "position": { "type": "string" },
                    "force": { "type": "boolean", "default": false },
                    "rationale": { "type": "string" },
                    "detail": { "type": "string", "enum": ["brief", "normal", "full"], "default": "brief" }
                },
                "required": ["project", "a", "b"]
            }
        }),
        json!({
            "name": "xo_iteration_verdict",
            "description": "Evaluate the active state against its parent across all comparable measurement kinds and return one combined verdict.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"] },
                    "state": { "type": "string" },
                    "parent": { "type": "string" },
                    "position": { "type": "string" }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_problems",
            "description": "List/filter problems from the persistent ledger or update a problem's status (`accepted`/`wontfix`) and note.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right", "pair"] },
                    "status": { "type": "string" },
                    "problem_id": { "type": "string" },
                    "set_status": { "type": "string" },
                    "note": { "type": "string" },
                    "detail": { "type": "string", "enum": ["brief", "normal", "full"], "default": "brief" }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_measurement_plan",
            "description": "Generate the deterministic bench measurement plan (with explicit wiring & D11 safety instructions) for the active state.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"], "default": "left" },
                    "state": { "type": "string" },
                    "position": { "type": "string" }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_suggest_next",
            "description": "Return ranked heuristic next steps based on missing data, top open problems, and left-to-right convergence.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"], "default": "left" }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_pair_match",
            "description": "Informational left-vs-right pair analysis with driver/network decomposition and FIR handoff estimate (never gates same-side verdicts, D12).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "kind": { "type": "string", "default": "summed" },
                    "position": { "type": "string" },
                    "left_state": { "type": "string" },
                    "right_state": { "type": "string" }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_session_start",
            "description": "Start a measurement session (side + position) so the measurement plan requests a naked control sweep first (D4).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"] },
                    "position": { "type": "string" },
                    "notes": { "type": "string" }
                },
                "required": ["project", "side"]
            }
        }),
        json!({
            "name": "xo_note",
            "description": "Record a session note, listening impression (1-5 rating, music), or rationale linked to a state/measurement.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "text": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"] },
                    "state": { "type": "string" },
                    "measurement": { "type": "string" },
                    "rating_1_to_5": { "type": "integer", "minimum": 1, "maximum": 5 },
                    "music": { "type": "string" },
                    "ambient_temp_c": { "type": "number" }
                },
                "required": ["project", "text"]
            }
        }),
        json!({
            "name": "xo_attach",
            "description": "Attach a photo or file (board layout, wiring, mic setup) hashed into attachments/ with caption and links.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "path": { "type": "string" },
                    "caption": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"] },
                    "state": { "type": "string" },
                    "measurement": { "type": "string" }
                },
                "required": ["project", "path", "caption"]
            }
        }),
        json!({
            "name": "xo_timing_fit",
            "description": "Run or inspect the §6.3 minimum-phase + relative-delay fit (for timing-ref-less measurements, D1) and position-drift tracking.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"] },
                    "state": { "type": "string" },
                    "crossover": { "type": "string" },
                    "position": { "type": "string" },
                    "run": { "type": "boolean", "default": true },
                    "accept_drift": { "type": "boolean", "default": false, "description": "If true, accepts a drifted tau as the new pinned baseline after an intentional mic/rig reposition (C3-7)." }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_simulate",
            "description": "Simulate complex passive crossover electrical transfer functions (ABCD ladder + MNA netlist), whole-speaker Z_in / EPDR, and per-part voltage/current/power stress (§8.1).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "state": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"] },
                    "drive_vrms": { "type": "number" },
                    "detail": { "type": "string", "enum": ["brief", "normal", "full"], "default": "brief" }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_what_if",
            "description": "Predict per-band acoustic deltas, crossover frequency, reverse-null depth/frequency, and Z_min for candidate ChangeOps before soldering (§8.1).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "parent": { "type": "string" },
                    "state": { "type": "string", "description": "Alias for parent state ID." },
                    "side": { "type": "string", "enum": ["left", "right"] },
                    "ops": { "type": "array", "items": change_op_item_schema(), "minItems": 1 },
                    "position": { "type": "string" }
                },
                "required": ["project", "ops"]
            }
        }),
        json!({
            "name": "xo_sensitivity",
            "description": "Rank every passive component by d(metric)/d(ln(value)) for null_freq_hz, null_depth_db, xo_freq_hz, or band_mean_db (§8.1).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "state": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"] },
                    "target_metric": { "type": "string", "enum": ["null_freq_hz", "null_depth_db", "xo_freq_hz", "band_mean_db"], "default": "null_freq_hz" },
                    "band": { "type": "string" },
                    "position": { "type": "string" }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_impedance_estimate",
            "description": "Fit or inspect a driver unit's parametric impedance model Z(f) from naked/probe/crossover ratios with per-band CIs and information-ranked probe suggestions (§8.2, D3).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"] },
                    "state": { "type": "string", "description": "Optional state ID from which to infer side (cross-checked against 'side' if both are supplied)." },
                    "way": { "type": "string" },
                    "position": { "type": "string" },
                    "refit": { "type": "boolean", "default": true },
                    "detail": { "type": "string", "enum": ["brief", "normal", "full"], "default": "brief" }
                },
                "required": ["project", "way"]
            }
        }),
        json!({
            "name": "xo_report",
            "description": "Generate a human-readable Markdown report + vector SVG charts (state tree, circuit description + ASCII ladders, summed/null & electrical transfer charts, problems table, comparison history).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "side": { "type": "string", "enum": ["left", "right"], "default": "left" },
                    "state": { "type": "string" },
                    "out_dir": { "type": "string" }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "xo_pair_fir",
            "description": "Design (or verify via verify_fir_id) final L/R matching FIR convolution filters from converged champions with ±cap, no-boost-into-nulls, gate-floor, and network-fault refusal guards (X12, D12).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "xo_root": { "type": "string" },
                    "left_state": { "type": "string" },
                    "right_state": { "type": "string" },
                    "position": { "type": "string" },
                    "band_hz": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2 },
                    "max_correction_db": { "type": "number", "default": 3.0 },
                    "smoothing_oct": { "type": "number" },
                    "target_mode": { "type": "string", "enum": ["average", "left", "right"], "default": "average" },
                    "linear_phase": { "type": "boolean", "default": false },
                    "taps": { "type": "integer", "default": 16384 },
                    "force_ignore_network_fault": { "type": "boolean", "default": false },
                    "verify_fir_id": { "type": "string", "description": "Optional FIR ID (e.g. 'F0001') to verify measured fir-tagged summed curves instead of designing a new FIR." }
                },
                "required": ["project"]
            }
        }),
    ]
}

// ---------------------------------------------------------------------------
// MCP Resource Documents (§9.2)
// ---------------------------------------------------------------------------

const XO_LANGUAGE_REFERENCE_MD: &str = r#"# RoomFIR Crossover YAML Language Reference (`roomfir.xo_state/1`)

## Units & Part Grammar (§4.1)
- Bare numbers are **rejected**. Always specify SI units or engineering infix notation:
  - Resistance: `3.3R`, `3R3`, `4.7ohm`, `1k5`
  - Capacitance: `6.8uF`, `6u8`, `470nF`, `100pF`
  - Inductance: `1.5mH`, `1m5`, `330uH`
- Part keys are uppercase `R`, `L`, `C`; optional LCR measured value (`measured: 1.52mH`, `dcr: 0.42R`) overrides nominal value in expansion and simulation (D10).

## Canonical Blocks (§4.4)
`lowpass` (orders 1-4), `highpass` (orders 1-4), `series_resistor`, `shunt_resistor`, `lpad` (`series`, `shunt`), `zobel` (`R`, `C`), `impedance_comp`, `notch` (`series_shunt` or `parallel_series`, `R`/`L`/`C`), `bsc` (`R`, `L`), `contour`, `bypass_cap`, `jumper`, `netlist`.

## Example 1 — 2-Way LR4
```yaml
schema: roomfir.xo_state/1
id: S0001
side: left
title: "2-way LR4 baseline"
created: "2026-01-01T00:00:00Z"
kind: passive
ways:
  woofer:
    driver: woofer
    polarity: normal
    network:
      - block: lowpass
        id: W_LP
        order: 4
        parts:
          L1: { L: 1.5mH, dcr: 0.35R }
          C1: { C: 15uF }
          L2: { L: 0.82mH, dcr: 0.25R }
          C2: { C: 6.8uF }
  tweeter:
    driver: tweeter
    polarity: normal
    network:
      - block: highpass
        id: T_HP
        order: 4
        parts:
          C1: { C: 4.7uF }
          L1: { L: 0.47mH }
          C2: { C: 10uF }
          L2: { L: 0.27mH }
```

## Example 2 — 2-Way LR2 with Inverted Tweeter & L-Pad
```yaml
schema: roomfir.xo_state/1
id: S0001
side: left
title: "2-way LR2 inverted tweeter"
created: "2026-01-01T00:00:00Z"
kind: passive
ways:
  woofer:
    driver: woofer
    polarity: normal
    network:
      - block: lowpass
        id: W_LP
        order: 2
        parts:
          L1: { L: 1.2mH, dcr: 0.32R }
          C1: { C: 10uF }
  tweeter:
    driver: tweeter
    polarity: inverted
    network:
      - block: highpass
        id: T_HP
        order: 2
        parts:
          C1: { C: 6.8uF }
          L1: { L: 0.47mH }
      - block: lpad
        id: T_PAD
        parts:
          series: { R: 2.2R }
          shunt: { R: 15R }
```

## Example 3 — 3-Way with Breakup Notch, BSC, and Zobel
```yaml
schema: roomfir.xo_state/1
id: S0001
side: left
title: "3-way with BSC, notch, and Zobel"
created: "2026-01-01T00:00:00Z"
kind: passive
ways:
  woofer:
    driver: woofer
    polarity: normal
    network:
      - block: bsc
        id: W_BSC
        parts: { R: { R: 3.3R }, L: { L: 2.7mH } }
      - block: lowpass
        id: W_LP
        order: 2
        parts: { L1: { L: 3.3mH }, C1: { C: 47uF } }
      - block: zobel
        id: W_ZOB
        parts: { R: { R: 8.2R }, C: { C: 22uF } }
  midrange:
    driver: midrange
    polarity: inverted
    network:
      - block: highpass
        id: M_HP
        order: 2
        parts: { C1: { C: 33uF }, L1: { L: 2.2mH } }
      - block: lowpass
        id: M_LP
        order: 2
        parts: { L1: { L: 0.68mH }, C1: { C: 6.8uF } }
      - block: notch
        id: M_NOTCH
        kind: series_shunt
        parts: { R: { R: 4.7R }, L: { L: 0.18mH }, C: { C: 2.2uF } }
  tweeter:
    driver: tweeter
    polarity: normal
    network:
      - block: highpass
        id: T_HP
        order: 3
        parts: { C1: { C: 4.7uF }, L1: { L: 0.33mH }, C2: { C: 12uF } }
```

## Example 4 — Netlist Escape Hatch
```yaml
schema: roomfir.xo_state/1
id: S0001
side: left
title: "Custom bridge-T netlist escape hatch"
created: "2026-01-01T00:00:00Z"
kind: passive
ways:
  tweeter:
    driver: tweeter
    polarity: normal
    network:
      - netlist:
          id: CUSTOM_T
          nodes: [in, out, gnd, n1]
          parts:
            - { id: C1, between: [in, n1], C: 6.8uF }
            - { id: L1, between: [n1, gnd], L: 0.47mH }
            - { id: R1, between: [n1, out], R: 2.2R }
```
"#;

const XO_PLAYBOOK_MD: &str = r#"# RoomFIR Passive Crossover AI-Agent Playbook

## Core Engineering Decisions
- **D1 (No timing reference):** Separate USB-mic sweeps have no shared clock. Always collect `summed` + `null_reverse` at the reference position; reverse-polarity null depth is primary phase evidence.
- **D4 (Session ritual):** Start every bench session with `xo_session_start` and a `driver_naked` control sweep before modifying parts so mic/speaker position drift is detectable.
- **D6 (Per-side states):** Left and right have independent state trees (`side: left | right`). Tune one side (typically left) to convergence first, then `xo_state_mirror` to right.
- **D10 (LCR measured values):** Record measured LCR values (`measured: { r/l/c/dcr }`) on physical components whenever measured.
- **D11 (Hard 800 Hz tweeter floor):** Tweeter-only (`driver_naked`, `naked_probe`, `driver_solo`) sweeps MUST start at >= 800 Hz with no override.
- **D12 (Informational pair match):** `xo_pair_match` is strictly informational during passive tuning; residual smooth L/R spread is handled by final FIR matching (X12) rather than chasing passive parts.

## Build-Thread & Progress Documentation Procedure (diyAudio / Forum-Ready Report)
- **Record every milestone step with `xo_note`:** Whenever a bench phase completes (baseline analysis, driver characterization, circuit decision, listening check, or unexpected finding), log a concise human-readable note linked to `side`, `state`, and/or `measurement` (plus `rating_1_to_5` and `music` for listening impressions).
- **Document intent on every state:** Always populate `rationale`, `hypothesis`, and `expected` deltas on `xo_state_create` so the automated build log explains *why* each change was tried and *what* it achieved.
- **Attach bench photos with `xo_attach`:** Store breadboard/soldering/mic-setup photos linked to the active state so captions and paths appear in the report.
- **Regenerate `xo_report` at every milestone:** `xo_report` renders the full human-readable Markdown build log (`Step-by-Step Build & Design Log`, `Driver Characterization & Bench Notes`, `Chronological Project Journal`) plus up to 5 vector SVG graphs (`summed_and_null`, `naked_drivers`, `progression` baseline-to-latest overlay, `electrical_transfer`, and `impedance`) ready to post on diyAudio.

## Iterative Loop
1. **Initialize:** `xo_repo_init` (once) -> `xo_project_init` -> `xo_session_start(side="left")`.
2. **Establish Baseline & Repeatability:** Follow `xo_measurement_plan(side="left")` (naked control + solos + summed + reverse-null + one repeat sweep). Capture directly via `xo_measurement_capture` (preview first with `plan_only=true`, then `confirm_playback=true`, optionally with `acoustic_timing_ref=true`; by default `xo_detail_sweep=true` automatically runs a second high-resolution 4 s sweep across the crossover band and splices it into the composite IR for maximum accuracy) or import REW exports via `xo_measurement_import` (digests compute immediately).
3. **Characterize Drivers & Simulate (X10):** Fit parametric driver impedance `Z(f)` from naked + series-probe + solo ratios via `xo_impedance_estimate`, inspect whole-speaker `Z_in`, EPDR, and resistor power stress via `xo_simulate`, and rank the highest-leverage parts with `xo_sensitivity`.
4. **Inspect & Prioritize:** Run `xo_project_status`, `xo_problems`, `xo_null_test`, `xo_crossover_evaluate`, and `xo_suggest_next`.
5. **Predict Before Soldering & Make ONE Change:** Preview candidate `ChangeOp`s with `xo_what_if` (checks predicted band deltas, null depth/freq, and `Z_min`) BEFORE soldering. Then call `xo_state_create` with a single physical `ChangeOp`, explicit `hypothesis`, and `expected` deltas. Echo the returned `describe_text` to the human for soldering.
6. **Measure & Judge:** Follow `xo_measurement_plan`, capture/import measurements, then run `xo_iteration_verdict`.
7. **Keep or Revert:** Promote improvements with `xo_state_promote`; revert regressions by branching from the parent state.
8. **Mirror to Right, Report & Final FIR Pair Match (X11–X12):** Once left converges, call `xo_state_mirror` -> measure right -> run `xo_pair_match` -> check for network faults -> generate a Markdown + SVG report with `xo_report` -> design final L/R matching FIR filters with `xo_pair_fir` and verify with `xo_pair_fir(verify_fir_id=...)`.
"#;
