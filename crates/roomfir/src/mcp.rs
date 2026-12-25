// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! JSON-RPC 2.0 stdio Model Context Protocol (MCP) server (`roomfir mcp`).
//!
//! Exports a complete AI-agent acoustic engineering toolkit backed by `audiophile_player`'s
//! hardware WASAPI Exclusive (`audiophile-player-output-win`), calibrated UMIK capture (`audiophile-player-capture`), and
//! 8fS UPOLS/AudioPipeline (`audiophile-player-dsp`) crates:
//!
//! **Tools (13):**
//! - `list_audio_devices`
//! - `inspect_measurements`
//! - `capture_room`
//! - `design_filters`
//! - `optimize_room`
//! - `verify_filter`
//! - `verify_acoustic`
//! - `generate_room_report`
//! - `plan_measurements`
//! - `panel_experiment_plan`
//! - `panel_experiment_record`
//! - `default_config`
//! - `agent_guide`
//!
//! **Prompts (2):**
//! - `generate_speakers_and_room_report`
//! - `optimize_asymmetric_speakers`
//!
//! **Resources (2):**
//! - `roomfir://guide/agent-playbook`
//! - `roomfir://config/default`

use std::io::{self, BufRead, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};

use roomfir_core::WavOutputFormat;
use roomfir_core::config::{RoomfirConfig, TargetAnchorMode};
use roomfir_core::measure::plan::MeasurementPlanGoal;
use serde_json::{Value, json};

use crate::commands::{
    CaptureArgs, DEFAULT_CAPTURE_DURATION_S, DEFAULT_CAPTURE_END_HZ, DEFAULT_CAPTURE_LEVEL_DBFS,
    DEFAULT_CAPTURE_PLAYBACK_GAIN_DB, DEFAULT_CAPTURE_START_HZ, DesignArgs, GeometryOverride,
    OptimizeArgs, PanelExperimentPlanArgs, PanelExperimentRecordArgs, PlanMeasurementsArgs,
    RoomReportArgs, VerifyAcousticArgs, run_agent_guide, run_capture, run_config_init, run_design,
    run_devices, run_inspect, run_optimize, run_panel_experiment_plan, run_panel_experiment_record,
    run_plan_measurements, run_room_report, run_verify, run_verify_acoustic,
};

use crate::mcp_xo::{
    dispatch_xo_tool, handle_xo_prompt_get, handle_xo_resource_read, is_xo_tool,
    xo_prompt_definitions, xo_resource_definitions, xo_tool_definitions,
};

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";

/// Run the newline-delimited JSON-RPC 2.0 MCP server loop over stdin/stdout.
pub fn run_stdio_server(default_xo_root: Option<PathBuf>) -> Result<(), String> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();

    for line_res in stdin.lock().lines() {
        let line = line_res.map_err(|e| format!("MCP stdin read error: {e}"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // F-17: extract JSON-RPC request `id` before catch_unwind so a recovered panic echoes it
        let recovered_id = serde_json::from_str::<Value>(trimmed)
            .ok()
            .and_then(|v| v.get("id").cloned())
            .unwrap_or(Value::Null);
        let xo_root_ref = default_xo_root.as_deref();
        let resp_opt = match catch_unwind(AssertUnwindSafe(|| {
            handle_json_line_with_root(trimmed, xo_root_ref)
        })) {
            Ok(r) => r,
            Err(_) => Some(json_rpc_error(
                recovered_id,
                -32603,
                "Internal server error (unexpected panic recovered)",
            )),
        };
        if let Some(resp) = resp_opt {
            let serialized = serde_json::to_string(&resp)
                .map_err(|e| format!("MCP response serialize error: {e}"))?;
            writeln!(out, "{serialized}").map_err(|e| format!("MCP stdout write error: {e}"))?;
            out.flush()
                .map_err(|e| format!("MCP stdout flush error: {e}"))?;
        }
    }
    Ok(())
}

/// Process a single JSON-RPC 2.0 request/notification line and return an optional response value.
#[allow(dead_code)]
pub fn handle_json_line(line: &str) -> Option<Value> {
    handle_json_line_with_root(line, None)
}

pub fn handle_json_line_with_root(line: &str, default_xo_root: Option<&Path>) -> Option<Value> {
    let msg: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return Some(json_rpc_error(
                Value::Null,
                -32700,
                &format!("Parse error: {e}"),
            ));
        }
    };

    // RC21: Reject JSON-RPC batch arrays and non-object requests cleanly with -32600.
    let Some(obj) = msg.as_object() else {
        return Some(json_rpc_error(
            Value::Null,
            -32600,
            "Invalid Request: expected JSON-RPC 2.0 object (batch arrays are not supported)",
        ));
    };

    // RC21: Silently ignore client JSON-RPC responses (no method, has result or error).
    if !obj.contains_key("method") && (obj.contains_key("result") || obj.contains_key("error")) {
        return None;
    }

    let id = obj.get("id").cloned();
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return id.map(|req_id| {
            json_rpc_error(req_id, -32600, "Invalid Request: jsonrpc must be \"2.0\"")
        });
    }

    let method = match obj.get("method").and_then(Value::as_str) {
        Some(m) => m,
        None => {
            return id
                .map(|req_id| json_rpc_error(req_id, -32600, "Invalid Request: missing method"));
        }
    };

    // JSON-RPC notifications omit `id` and must not elicit a response.
    let req_id = id?;

    let params = obj.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "initialize" => Some(json_rpc_ok(
            req_id,
            json!({
                "protocolVersion": DEFAULT_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "prompts": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false }
                },
                "serverInfo": {
                    "name": "roomfir",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": "Room-correction workflow: read agent_guide or roomfir://guide/agent-playbook, then use list_audio_devices, inspect_measurements/capture_room, design_filters/optimize_room, and generate_room_report. Passive crossover development workflow: read roomfir://xo/playbook and roomfir://xo/language-reference first, then use the xo_* tools (xo_repo_init, xo_project_init, xo_session_start, xo_measurement_plan, xo_measurement_capture/import, xo_impedance_estimate, xo_simulate, xo_what_if, xo_sensitivity, xo_state_create, xo_null_test, xo_crossover_evaluate, xo_iteration_verdict, xo_pair_match, xo_pair_fir, xo_report)."
            }),
        )),
        "ping" => Some(json_rpc_ok(req_id, json!({}))),
        "tools/list" => Some(json_rpc_ok(req_id, json!({ "tools": tool_definitions() }))),
        "tools/call" => Some(handle_tools_call(req_id, &params, default_xo_root)),
        "prompts/list" => Some(json_rpc_ok(
            req_id,
            json!({ "prompts": prompt_definitions() }),
        )),
        "prompts/get" => Some(handle_prompts_get(req_id, &params, default_xo_root)),
        "resources/list" => Some(json_rpc_ok(
            req_id,
            json!({ "resources": resource_definitions() }),
        )),
        "resources/read" => Some(handle_resources_read(req_id, &params)),
        other => Some(json_rpc_error(
            req_id,
            -32601,
            &format!("Method not found: {other}"),
        )),
    }
}

fn handle_tools_call(req_id: Value, params: &Value, default_xo_root: Option<&Path>) -> Value {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return json_rpc_error(req_id, -32602, "Invalid params: missing tool 'name'");
    };
    let args = match params.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(v) if v.is_object() => v.clone(),
        Some(_) => {
            return json_rpc_error(
                req_id,
                -32602,
                "Invalid params: 'arguments' must be an object",
            );
        }
    };

    let result: Result<(String, bool), String> = if is_xo_tool(name) {
        dispatch_xo_tool(name, &args, default_xo_root)
    } else {
        match name {
            "list_audio_devices" => call_list_devices().map(|s| (s, false)),
            "inspect_measurements" => call_inspect(&args).map(|s| (s, false)),
            "capture_room" => call_capture(&args).map(|s| (s, false)),
            "design_filters" => call_design(&args),
            "optimize_room" => call_optimize(&args),
            "verify_filter" => call_verify(&args),
            "verify_acoustic" => call_verify_acoustic(&args),
            "generate_room_report" => call_generate_room_report(&args).map(|s| (s, false)),
            "plan_measurements" => call_plan_measurements(&args).map(|s| (s, false)),
            "panel_experiment_plan" => call_panel_experiment_plan(&args).map(|s| (s, false)),
            "panel_experiment_record" => call_panel_experiment_record(&args).map(|s| (s, false)),
            "default_config" => call_default_config().map(|s| (s, false)),
            "agent_guide" => call_agent_guide().map(|s| (s, false)),
            other => Err(format!("Unknown tool: '{other}'")),
        }
    };

    match result {
        Ok((text, is_error)) => json_rpc_ok(
            req_id,
            json!({
                "content": [{ "type": "text", "text": text }],
                "isError": is_error
            }),
        ),
        Err(err) => json_rpc_ok(
            req_id,
            json!({
                "content": [{ "type": "text", "text": err }],
                "isError": true
            }),
        ),
    }
}

fn handle_prompts_get(req_id: Value, params: &Value, default_xo_root: Option<&Path>) -> Value {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return json_rpc_error(req_id, -32602, "Invalid params: missing prompt 'name'");
    };
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    if let Some(res) = handle_xo_prompt_get(name, &args, default_xo_root) {
        return match res {
            Ok(val) => json_rpc_ok(req_id, val),
            Err((code, msg)) => json_rpc_error(req_id, code, &msg),
        };
    }
    let mic_angle = args
        .get("mic_angle_deg")
        .and_then(Value::as_str)
        .unwrap_or("90");
    let profile_dir = args
        .get("profile_dir")
        .and_then(Value::as_str)
        .unwrap_or("filters");

    match name {
        "generate_speakers_and_room_report" => json_rpc_ok(
            req_id,
            json!({
                "description": "End-to-end AI-driven speakers & room report workflow with embedded SVG curves, multi-method resonances, H2/H3 distortion, and CSD waterfall.",
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": format!(
                            "Run a complete Speakers & Room Acoustic Report for profile '{profile_dir}' with microphone at {mic_angle}° listening position:\n\
                             1. Call `list_audio_devices` to identify the WASAPI Exclusive DAC and calibrated UMIK microphone.\n\
                             2. Call `generate_room_report` with `profile_dir`, `mic_angle_deg: {mic_angle}`, `through_player: true`, and `confirm_playback: true` (or `simulate_seed: true` / `offline: true` if no live hardware).\n\
                             3. Read the returned JSON (`left_topology`, `right_topology`, `left_resonances`, `right_resonances`, `dampened_frequencies`, `distortion_left/right`, `waterfall_left/right`, `charts`) and the generated `speakers_room_report.md`.\n\
                             4. Summarize or customize the Markdown report for the user, highlighting multi-method room resonances, which frequencies were dampened, final corrected response curves, H2/H3 harmonic distortion, and room waterfall decay."
                        )
                    }
                }]
            }),
        ),
        "optimize_asymmetric_speakers" => json_rpc_ok(
            req_id,
            json!({
                "description": "Recursive closed-loop optimization workflow for asymmetric DIY (e.g. 3-way Left / 2-way Right) speakers with dual <100 Hz resonances.",
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": format!(
                            "Optimize an asymmetric speaker pair with vertical {mic_angle}° listening-position microphone:\n\
                             1. Call `list_audio_devices` and `capture_room` (18 Hz – 20 kHz, -10 dBFS, mic_angle_deg={mic_angle}) if fresh seed IRs are needed.\n\
                             2. Call `inspect_measurements` to confirm per-channel 3-way vs 2-way crossover topology, dual <100 Hz resonance pair, and sub-50 Hz mode.\n\
                             3. Call `optimize_room` with `crossover_phase_linearize: true`, `inter_resonance_bump_db: 2.5`, `max_iterations: 3`, `through_player: true`, and `confirm_playback: true`.\n\
                             4. Call `generate_room_report` to publish final curves, dampened modes, H2/H3 distortion plots, and CSD waterfall."
                        )
                    }
                }]
            }),
        ),
        other => json_rpc_error(req_id, -32602, &format!("Unknown prompt: '{other}'")),
    }
}

fn handle_resources_read(req_id: Value, params: &Value) -> Value {
    let Some(uri) = params.get("uri").and_then(Value::as_str) else {
        return json_rpc_error(req_id, -32602, "Invalid params: missing resource 'uri'");
    };
    if let Some(res) = handle_xo_resource_read(uri) {
        return match res {
            Ok(val) => json_rpc_ok(req_id, val),
            Err((code, msg)) => json_rpc_error(req_id, code, &msg),
        };
    }
    match uri {
        "roomfir://guide/agent-playbook" => {
            let guide = run_agent_guide();
            json_rpc_ok(
                req_id,
                json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "text/markdown",
                        "text": guide.markdown_guide
                    }]
                }),
            )
        }
        "roomfir://config/default" => match run_config_init(None, false) {
            Ok(toml_text) => json_rpc_ok(
                req_id,
                json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "text/plain",
                        "text": toml_text
                    }]
                }),
            ),
            Err(e) => json_rpc_error(req_id, -32603, &e),
        },
        other => json_rpc_error(req_id, -32602, &format!("Unknown resource URI: '{other}'")),
    }
}

fn call_list_devices() -> Result<String, String> {
    let out = run_devices()?;
    serde_json::to_string_pretty(&out).map_err(|e| format!("JSON serialize error: {e}"))
}

fn call_agent_guide() -> Result<String, String> {
    let out = run_agent_guide();
    serde_json::to_string_pretty(&out).map_err(|e| format!("JSON serialize error: {e}"))
}

fn call_inspect(args: &Value) -> Result<String, String> {
    let inputs = extract_path_list(args, "inputs")?;
    let config_path = opt_path_strict(args, "config_path")?;
    let cal_path = opt_path_strict(args, "cal_path")?;
    let cal_direct_path = opt_path_strict(args, "cal_direct_path")?;
    let cal_vertical_path = opt_path_strict(args, "cal_vertical_path")?;
    let force_cal = opt_bool_strict(args, "force_cal")?.unwrap_or(false);
    let timing_ref = opt_bool_strict(args, "timing_ref")?.unwrap_or(false);
    let geometry = opt_geometry_override(args)?;

    let out = run_inspect(
        &inputs,
        config_path.as_deref(),
        cal_path.as_deref(),
        cal_direct_path.as_deref(),
        cal_vertical_path.as_deref(),
        force_cal,
        timing_ref,
        &geometry,
    )?;
    serde_json::to_string_pretty(&out).map_err(|e| format!("JSON serialize error: {e}"))
}

fn call_capture(args: &Value) -> Result<String, String> {
    let out_dir = require_abs_path(args, "out_dir")?;
    let out = run_capture(&CaptureArgs {
        out_dir,
        config_path: opt_path_strict(args, "config_path")?,
        dac_filter: opt_str_strict(args, "dac_filter")?.map(str::to_string),
        mic_filter: opt_str_strict(args, "mic_filter")?.map(str::to_string),
        cal_direct_path: opt_path_strict(args, "cal_direct_path")?,
        cal_vertical_path: opt_path_strict(args, "cal_vertical_path")?,
        mic_angle_deg: opt_f64_strict(args, "mic_angle_deg")?,
        position_label: opt_str_strict(args, "position_label")?.map(str::to_string),
        position_m: opt_vec3_strict(args, "position_m")?,
        geometry: opt_geometry_override(args)?,
        start_hz: opt_f64_strict(args, "start_hz")?.unwrap_or(DEFAULT_CAPTURE_START_HZ),
        end_hz: opt_f64_strict(args, "end_hz")?.unwrap_or(DEFAULT_CAPTURE_END_HZ),
        level_dbfs: opt_f64_strict(args, "level_dbfs")?.unwrap_or(DEFAULT_CAPTURE_LEVEL_DBFS),
        duration_s: opt_f64_strict(args, "duration_s")?.unwrap_or(DEFAULT_CAPTURE_DURATION_S),
        playback_gain_db: opt_f64_strict(args, "playback_gain_db")?
            .unwrap_or(DEFAULT_CAPTURE_PLAYBACK_GAIN_DB),
        confirm_playback: opt_bool_strict(args, "confirm_playback")?.unwrap_or(false),
        force: opt_bool_strict(args, "force")?.unwrap_or(false),
    })?;
    serde_json::to_string_pretty(&out).map_err(|e| format!("JSON serialize error: {e}"))
}

fn call_design(args: &Value) -> Result<(String, bool), String> {
    let inputs = extract_path_list(args, "inputs")?;
    let out_dir = require_abs_path(args, "out_dir")?;

    let wav_format = match opt_str_strict(args, "format")?.unwrap_or("f64") {
        "f64" | "float64" => WavOutputFormat::Float64,
        "f32" | "float32" => WavOutputFormat::Float32,
        other => {
            return Err(format!(
                "invalid 'format' '{other}' (expected 'f64' or 'f32')"
            ));
        }
    };
    let anchor_mode = match opt_str_strict(args, "anchor_mode")? {
        None => None,
        Some("prefer_cuts") | Some("prefer-cuts") => Some(TargetAnchorMode::PreferCuts),
        Some("midband") => Some(TargetAnchorMode::Midband),
        Some(other) => {
            return Err(format!(
                "invalid 'anchor_mode' '{other}' (expected 'prefer_cuts' or 'midband')"
            ));
        }
    };
    let taps = opt_usize_strict(args, "taps")?;
    let allow_fail = opt_bool_strict(args, "allow_fail")?.unwrap_or(false);

    let res = run_design(&DesignArgs {
        inputs,
        out_dir,
        config_path: opt_path_strict(args, "config_path")?,
        cal_path: opt_path_strict(args, "cal_path")?,
        cal_direct_path: opt_path_strict(args, "cal_direct_path")?,
        cal_vertical_path: opt_path_strict(args, "cal_vertical_path")?,
        force_cal: opt_bool_strict(args, "force_cal")?.unwrap_or(false),
        wav_used_timing_ref: opt_bool_strict(args, "timing_ref")?.unwrap_or(false),
        wav_format,
        taps,
        max_boost_db: opt_f64_strict(args, "max_boost_db")?,
        bass_bump_db: opt_f64_strict(args, "bass_bump_db")?,
        inter_resonance_bump_db: opt_f64_strict(args, "inter_resonance_bump_db")?,
        anchor_mode,
        override_lr_delay_us: opt_f64_strict(args, "override_lr_delay_us")?,
        corr_min_hz: opt_f64_strict(args, "corr_min_hz")?,
        crossover_phase_linearize: opt_bool_strict(args, "crossover_phase_linearize")?,
        crossover_hz_override: opt_f64_strict(args, "crossover_hz_override")?,
        geometry: opt_geometry_override(args)?,
        allow_fail,
        guard_existing_dir: true,
    })?;
    let is_error = !res.published;
    let text =
        serde_json::to_string_pretty(&res).map_err(|e| format!("JSON serialize error: {e}"))?;
    Ok((text, is_error))
}

fn call_optimize(args: &Value) -> Result<(String, bool), String> {
    let seed_inputs = extract_path_list(args, "seed_inputs")?;
    let out_dir = require_abs_path(args, "out_dir")?;
    let wav_format = match opt_str_strict(args, "format")?.unwrap_or("f64") {
        "f64" | "float64" => WavOutputFormat::Float64,
        "f32" | "float32" => WavOutputFormat::Float32,
        other => {
            return Err(format!(
                "invalid 'format' '{other}' (expected 'f64' or 'f32')"
            ));
        }
    };
    let res = run_optimize(&OptimizeArgs {
        seed_inputs,
        out_dir,
        config_path: opt_path_strict(args, "config_path")?,
        dac_filter: opt_str_strict(args, "dac_filter")?.map(str::to_string),
        mic_filter: opt_str_strict(args, "mic_filter")?.map(str::to_string),
        cal_direct_path: opt_path_strict(args, "cal_direct_path")?,
        cal_vertical_path: opt_path_strict(args, "cal_vertical_path")?,
        mic_angle_deg: opt_f64_strict(args, "mic_angle_deg")?,
        corr_min_hz: opt_f64_strict(args, "corr_min_hz")?,
        max_boost_db: opt_f64_strict(args, "max_boost_db")?,
        bass_bump_db: opt_f64_strict(args, "bass_bump_db")?,
        inter_resonance_bump_db: opt_f64_strict(args, "inter_resonance_bump_db")?,
        crossover_phase_linearize: opt_bool_strict(args, "crossover_phase_linearize")?,
        crossover_hz_override: opt_f64_strict(args, "crossover_hz_override")?,
        geometry: opt_geometry_override(args)?,
        taps: opt_usize_strict(args, "taps")?,
        sweep_start_hz: opt_f64_strict(args, "sweep_start_hz")?,
        sweep_level_dbfs: opt_f64_strict(args, "sweep_level_dbfs")?,
        sweep_duration_s: opt_f64_strict(args, "sweep_duration_s")?,
        playback_gain_db: opt_f64_strict(args, "playback_gain_db")?.unwrap_or(-3.0),
        max_iterations: opt_usize_strict(args, "max_iterations")?.unwrap_or(3),
        mag_damping: opt_f64_strict(args, "mag_damping")?.unwrap_or(0.55),
        phase_damping: opt_f64_strict(args, "phase_damping")?.unwrap_or(0.50),
        simulate_seed: opt_bool_strict(args, "simulate_seed")?.unwrap_or(false),
        confirm_playback: opt_bool_strict(args, "confirm_playback")?.unwrap_or(false),
        through_player: opt_bool_strict(args, "through_player")?.unwrap_or(false),
        timing_ref: opt_bool_strict(args, "timing_ref")?.unwrap_or(false),
        // CLI1: default allow_fail to false & enforce existing-directory guard (RC9/RC10).
        allow_fail: opt_bool_strict(args, "allow_fail")?.unwrap_or(false),
        wav_format,
        guard_existing_dir: true,
    })?;
    let is_error = !res.published;
    let text =
        serde_json::to_string_pretty(&res).map_err(|e| format!("JSON serialize error: {e}"))?;
    Ok((text, is_error))
}

fn call_verify(args: &Value) -> Result<(String, bool), String> {
    let wav_path = match args.get("wav_path") {
        Some(Value::String(s)) if !s.is_empty() => PathBuf::from(s),
        _ => return Err("missing required string parameter 'wav_path'".to_string()),
    };
    let rep = run_verify(&wav_path)?;
    let is_error = !rep.upols_impulse_ok
        || !rep.rate_supported_8fs
        || rep.gc_parity_err_db >= 1e-6
        || rep.profile_parity_ok == Some(false);
    let text =
        serde_json::to_string_pretty(&rep).map_err(|e| format!("JSON serialize error: {e}"))?;
    Ok((text, is_error))
}

fn call_verify_acoustic(args: &Value) -> Result<(String, bool), String> {
    let profile_dir = require_abs_path(args, "profile_dir")?;
    let out_dir = opt_abs_path(args, "out_dir")?;
    let seed_inputs = match args.get("seed_inputs") {
        None | Some(Value::Null) => Vec::new(),
        Some(_) => extract_path_list(args, "seed_inputs")?,
    };

    let res = run_verify_acoustic(&VerifyAcousticArgs {
        profile_dir,
        seed_inputs,
        config_path: opt_path_strict(args, "config_path")?,
        out_dir,
        dac_filter: opt_str_strict(args, "dac_filter")?.map(str::to_string),
        mic_filter: opt_str_strict(args, "mic_filter")?.map(str::to_string),
        cal_direct_path: opt_path_strict(args, "cal_direct_path")?,
        cal_vertical_path: opt_path_strict(args, "cal_vertical_path")?,
        mic_angle_deg: opt_f64_strict(args, "mic_angle_deg")?,
        position_label: opt_str_strict(args, "position_label")?.map(str::to_string),
        position_m: opt_vec3_strict(args, "position_m")?,
        geometry: opt_geometry_override(args)?,
        sweep_start_hz: opt_f64_strict(args, "sweep_start_hz")?,
        sweep_level_dbfs: opt_f64_strict(args, "sweep_level_dbfs")?,
        sweep_duration_s: opt_f64_strict(args, "sweep_duration_s")?,
        playback_gain_db: opt_f64_strict(args, "playback_gain_db")?.unwrap_or(-3.0),
        simulate_seed: opt_bool_strict(args, "simulate_seed")?.unwrap_or(false),
        confirm_playback: opt_bool_strict(args, "confirm_playback")?.unwrap_or(false),
        through_player: opt_bool_strict(args, "through_player")?.unwrap_or(false),
        timing_ref: opt_bool_strict(args, "timing_ref")?.unwrap_or(false),
        guard_existing_dir: true,
    })?;
    let is_error = !res.report.c9_passed;
    let text =
        serde_json::to_string_pretty(&res).map_err(|e| format!("JSON serialize error: {e}"))?;
    Ok((text, is_error))
}

fn call_generate_room_report(args: &Value) -> Result<String, String> {
    let profile_dir = require_abs_path(args, "profile_dir")?;
    let out_dir = opt_abs_path(args, "out_dir")?;
    let seed_inputs = match args.get("seed_inputs") {
        None | Some(Value::Null) => Vec::new(),
        Some(_) => extract_path_list(args, "seed_inputs")?,
    };
    let rep = run_room_report(&RoomReportArgs {
        profile_dir,
        seed_inputs,
        out_dir,
        title: opt_str_strict(args, "title")?.map(str::to_string),
        config_path: opt_path_strict(args, "config_path")?,
        dac_filter: opt_str_strict(args, "dac_filter")?.map(str::to_string),
        mic_filter: opt_str_strict(args, "mic_filter")?.map(str::to_string),
        cal_direct_path: opt_path_strict(args, "cal_direct_path")?,
        cal_vertical_path: opt_path_strict(args, "cal_vertical_path")?,
        mic_angle_deg: opt_f64_strict(args, "mic_angle_deg")?,
        position_label: opt_str_strict(args, "position_label")?.map(str::to_string),
        position_m: opt_vec3_strict(args, "position_m")?,
        geometry: opt_geometry_override(args)?,
        sweep_start_hz: opt_f64_strict(args, "sweep_start_hz")?,
        sweep_level_dbfs: opt_f64_strict(args, "sweep_level_dbfs")?,
        sweep_duration_s: opt_f64_strict(args, "sweep_duration_s")?,
        playback_gain_db: opt_f64_strict(args, "playback_gain_db")?.unwrap_or(-3.0),
        offline: opt_bool_strict(args, "offline")?.unwrap_or(false),
        simulate_seed: opt_bool_strict(args, "simulate_seed")?.unwrap_or(false),
        confirm_playback: opt_bool_strict(args, "confirm_playback")?.unwrap_or(false),
        through_player: opt_bool_strict(args, "through_player")?.unwrap_or(false),
        timing_ref: opt_bool_strict(args, "timing_ref")?.unwrap_or(false),
        guard_existing_dir: true,
    })?;
    serde_json::to_string_pretty(&rep).map_err(|e| format!("JSON serialize error: {e}"))
}

fn call_default_config() -> Result<String, String> {
    let toml_text = run_config_init(None, false)?;
    let cfg = RoomfirConfig::default();
    let payload = json!({
        "toml": toml_text,
        "config": cfg
    });
    serde_json::to_string_pretty(&payload).map_err(|e| format!("JSON serialize error: {e}"))
}

fn call_plan_measurements(args: &Value) -> Result<String, String> {
    let goal = match opt_str_strict(args, "goal")?.unwrap_or("spatial_average") {
        "spatial_average" => MeasurementPlanGoal::SpatialAverage,
        "null_localization" => MeasurementPlanGoal::NullLocalization,
        "modal_mapping" => MeasurementPlanGoal::ModalMapping,
        "reflection_check" => MeasurementPlanGoal::ReflectionCheck,
        "comprehensive" => MeasurementPlanGoal::Comprehensive,
        other => {
            return Err(format!(
                "invalid goal '{other}' (expected spatial_average|null_localization|modal_mapping|reflection_check|comprehensive)"
            ));
        }
    };
    let flagged_null_hz = match args.get("flagged_null_hz") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|v| {
                v.as_f64()
                    .filter(|f| f.is_finite() && *f > 0.0)
                    .ok_or_else(|| {
                        "every entry in 'flagged_null_hz' must be a positive number".to_string()
                    })
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err("'flagged_null_hz' must be an array of numbers".to_string()),
    };
    let plan = run_plan_measurements(&PlanMeasurementsArgs {
        config_path: opt_path_strict(args, "config_path")?,
        geometry: opt_geometry_override(args)?,
        goal,
        flagged_null_hz,
    })?;
    serde_json::to_string_pretty(&plan).map_err(|e| format!("JSON serialize error: {e}"))
}

fn call_panel_experiment_plan(args: &Value) -> Result<String, String> {
    let seed_inputs = extract_path_list(args, "seed_inputs")?;
    let state_path = require_abs_path(args, "state_path")?;
    let exp = run_panel_experiment_plan(&PanelExperimentPlanArgs {
        seed_inputs,
        config_path: opt_path_strict(args, "config_path")?,
        geometry: opt_geometry_override(args)?,
        state_path,
        panel_round: opt_usize_strict(args, "panel_round")?.unwrap_or(1),
        max_candidates: opt_usize_strict(args, "max_candidates")?.unwrap_or(4),
        timing_ref: opt_bool_strict(args, "timing_ref")?.unwrap_or(false),
        placed_panels: Vec::new(),
        force: opt_bool_strict(args, "force")?.unwrap_or(false),
    })?;
    serde_json::to_string_pretty(&exp).map_err(|e| format!("JSON serialize error: {e}"))
}

fn call_panel_experiment_record(args: &Value) -> Result<String, String> {
    let state_path = require_abs_path(args, "state_path")?;
    let candidate_id = opt_str_strict(args, "candidate_id")?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing required non-empty string parameter 'candidate_id'".to_string())?
        .to_string();
    let baseline_inputs = extract_path_list(args, "baseline_inputs")?;
    let candidate_inputs = extract_path_list(args, "candidate_inputs")?;
    let exp = run_panel_experiment_record(&PanelExperimentRecordArgs {
        state_path,
        candidate_id,
        baseline_inputs,
        candidate_inputs,
        config_path: opt_path_strict(args, "config_path")?,
        geometry: opt_geometry_override(args)?,
        timing_ref: opt_bool_strict(args, "timing_ref")?.unwrap_or(false),
        spatial_variance_delta_db: opt_f64_strict(args, "spatial_variance_delta_db")?
            .unwrap_or(0.0),
    })?;
    serde_json::to_string_pretty(&exp).map_err(|e| format!("JSON serialize error: {e}"))
}

fn opt_vec3_strict(args: &Value, key: &str) -> Result<Option<[f64; 3]>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) if arr.len() == 3 => {
            let mut out = [0.0_f64; 3];
            for (i, v) in arr.iter().enumerate() {
                out[i] = v
                    .as_f64()
                    .filter(|f| f.is_finite())
                    .ok_or_else(|| format!("'{key}[{i}]' must be a finite number"))?;
            }
            Ok(Some(out))
        }
        Some(_) => Err(format!(
            "parameter '{key}' must be a 3-element [x, y, z] number array"
        )),
    }
}

fn opt_geometry_override(args: &Value) -> Result<GeometryOverride, String> {
    let Some(g) = args.get("geometry") else {
        return Ok(GeometryOverride::default());
    };
    if g.is_null() {
        return Ok(GeometryOverride::default());
    }
    if !g.is_object() {
        return Err("parameter 'geometry' must be an object with dims_m, speaker_l_m, speaker_r_m, listener_m".to_string());
    }
    Ok(GeometryOverride {
        dims_m: opt_vec3_strict(g, "dims_m")?,
        speaker_l_m: opt_vec3_strict(g, "speaker_l_m")?,
        speaker_r_m: opt_vec3_strict(g, "speaker_r_m")?,
        listener_m: opt_vec3_strict(g, "listener_m")?,
        surface_absorption: opt_f64_strict(g, "surface_absorption")?,
    })
}

fn reject_parent_traversal(path: &Path, key: &str) -> Result<(), String> {
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!(
            "MCP '{key}' must not contain parent-directory traversal ('..'), got '{}'",
            path.display()
        ));
    }
    Ok(())
}

fn require_abs_path(args: &Value, key: &str) -> Result<PathBuf, String> {
    let path = match args.get(key) {
        Some(Value::String(s)) if !s.is_empty() => PathBuf::from(s),
        _ => {
            return Err(format!(
                "missing required non-empty string parameter '{key}'"
            ));
        }
    };
    if !path.is_absolute() {
        return Err(format!(
            "MCP '{key}' must be an absolute path, got '{}'",
            path.display()
        ));
    }
    reject_parent_traversal(&path, key)?;
    Ok(path)
}

fn opt_abs_path(args: &Value, key: &str) -> Result<Option<PathBuf>, String> {
    let p = opt_path_strict(args, key)?;
    if let Some(ref od) = p {
        if !od.is_absolute() {
            return Err(format!(
                "MCP '{key}' must be an absolute path, got '{}'",
                od.display()
            ));
        }
        reject_parent_traversal(od, key)?;
    }
    Ok(p)
}

fn extract_path_list(args: &Value, key: &str) -> Result<Vec<PathBuf>, String> {
    let arr = args
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("missing required string array parameter '{key}'"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| format!("every entry in '{key}' must be a string path"))?;
        out.push(PathBuf::from(s));
    }
    if out.is_empty() {
        return Err(format!("parameter '{key}' must contain at least one path"));
    }
    Ok(out)
}

fn opt_path_strict(args: &Value, key: &str) -> Result<Option<PathBuf>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(PathBuf::from(s))),
        Some(Value::String(_)) => Ok(None),
        Some(_) => Err(format!("parameter '{key}' must be a string path")),
    }
}

fn opt_str_strict<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("parameter '{key}' must be a string")),
    }
}

fn opt_bool_strict(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("parameter '{key}' must be a boolean")),
    }
}

fn opt_f64_strict(args: &Value, key: &str) -> Result<Option<f64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_f64() {
            Some(f) if f.is_finite() => Ok(Some(f)),
            _ => Err(format!("parameter '{key}' must be a finite number")),
        },
    }
}

fn opt_usize_strict(args: &Value, key: &str) -> Result<Option<usize>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| format!("'{key}' must be a positive integer"))?;
            Ok(Some(
                usize::try_from(n).map_err(|_| format!("'{key}' overflow"))?,
            ))
        }
    }
}

fn json_rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn json_rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn prompt_definitions() -> Value {
    let mut defs = vec![
        json!({
            "name": "generate_speakers_and_room_report",
            "description": "Guided workflow for an AI agent to measure/inspect a speaker system and generate a Markdown report with 5 SVG plots (final response, dampened room modes, H2/H3 distortion, CSD room waterfall, crossover GD).",
            "arguments": [
                { "name": "profile_dir", "description": "Path to ap.room_profile/1 directory (default 'filters').", "required": false },
                { "name": "mic_angle_deg", "description": "Microphone angle in degrees (default '90').", "required": false }
            ]
        }),
        json!({
            "name": "optimize_asymmetric_speakers",
            "description": "Guided recursive self-improving workflow for asymmetric (e.g. 3-way Left / 2-way Right) DIY speakers with dual <100 Hz resonances and inter-resonance valley lift.",
            "arguments": [
                { "name": "mic_angle_deg", "description": "Microphone angle in degrees (default '90').", "required": false }
            ]
        }),
    ];
    defs.extend(xo_prompt_definitions());
    Value::Array(defs)
}

fn resource_definitions() -> Value {
    let mut defs = vec![
        json!({
            "uri": "roomfir://guide/agent-playbook",
            "name": "RoomFIR AI-Agent Playbook",
            "description": "Complete command catalog, MCP workflow guide, safety contract, and report customization instructions.",
            "mimeType": "text/markdown"
        }),
        json!({
            "uri": "roomfir://config/default",
            "name": "RoomFIR Default TOML Configuration",
            "description": "Default validated roomfir TOML configuration.",
            "mimeType": "text/plain"
        }),
    ];
    defs.extend(xo_resource_definitions());
    Value::Array(defs)
}

fn geometry_schema() -> Value {
    json!({
        "type": "object",
        "description": "Optional shoebox room geometry (meters from front-left-floor corner; overrides TOML [geometry]).",
        "properties": {
            "dims_m": { "type": "array", "items": { "type": "number" }, "minItems": 3, "maxItems": 3 },
            "speaker_l_m": { "type": "array", "items": { "type": "number" }, "minItems": 3, "maxItems": 3 },
            "speaker_r_m": { "type": "array", "items": { "type": "number" }, "minItems": 3, "maxItems": 3 },
            "listener_m": { "type": "array", "items": { "type": "number" }, "minItems": 3, "maxItems": 3 },
            "surface_absorption": { "type": "number" }
        }
    })
}

fn tool_definitions() -> Value {
    let mut tools = vec![
        json!({
            "name": "list_audio_devices",
            "description": "Enumerate live WASAPI Exclusive DAC render devices (audiophile-player-output-win), WASAPI capture microphones (audiophile-player-capture), and active audiophile_player configuration.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "inspect_measurements",
            "description": "Inspect REW measurements (.mdat, mono IR .wav, or FR .txt) and report per-channel 3-way vs 2-way speaker topology, dual <100 Hz resonances + sub-50 Hz mode, LF rolloff, CSD decay ridges, harmonic distortion peaks, guarded nulls, and L/R alignment.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "inputs": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "config_path": { "type": "string" },
                    "cal_path": { "type": "string" },
                    "cal_direct_path": { "type": "string" },
                    "cal_vertical_path": { "type": "string" },
                    "force_cal": { "type": "boolean" },
                    "timing_ref": { "type": "boolean" },
                    "geometry": geometry_schema()
                },
                "required": ["inputs"]
            }
        }),
        json!({
            "name": "capture_room",
            "description": "Capture sample-locked, mic-calibrated L/R room impulse responses + frequency-resolved H2/H3 distortion from live WASAPI Exclusive DAC + UMIK microphone (requires confirm_playback=true).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "out_dir": { "type": "string", "description": "Absolute output directory for L_umik.wav, R_umik.wav, and capture_report.json." },
                    "config_path": { "type": "string" },
                    "dac_filter": { "type": "string" },
                    "mic_filter": { "type": "string" },
                    "cal_direct_path": { "type": "string" },
                    "cal_vertical_path": { "type": "string" },
                    "mic_angle_deg": { "type": "number", "description": "Mic orientation angle (90.0 = vertical listening position, 0.0 = on-axis)." },
                    "position_label": { "type": "string" },
                    "position_m": { "type": "array", "items": { "type": "number" }, "minItems": 3, "maxItems": 3 },
                    "geometry": geometry_schema(),
                    "start_hz": { "type": "number", "default": DEFAULT_CAPTURE_START_HZ },
                    "end_hz": { "type": "number", "default": DEFAULT_CAPTURE_END_HZ },
                    "level_dbfs": { "type": "number", "default": DEFAULT_CAPTURE_LEVEL_DBFS },
                    "duration_s": { "type": "number", "default": DEFAULT_CAPTURE_DURATION_S },
                    "playback_gain_db": { "type": "number", "minimum": -40.0, "maximum": 0.0, "default": DEFAULT_CAPTURE_PLAYBACK_GAIN_DB },
                    "confirm_playback": { "type": "boolean" },
                    "force": { "type": "boolean", "description": "Overwrite existing L_umik.wav / R_umik.wav in out_dir." }
                },
                "required": ["out_dir", "confirm_playback"]
            }
        }),
        json!({
            "name": "design_filters",
            "description": "Design paired 352,800 Hz and 384,000 Hz stereo room-correction FIR WAV filters (with per-channel 3-way/2-way crossover phase linearization and inter-resonance target lift) and export an ap.room_profile/1 folder.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "inputs": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "out_dir": { "type": "string", "description": "Absolute output directory path for the ap.room_profile/1 bundle." },
                    "config_path": { "type": "string" },
                    "cal_path": { "type": "string" },
                    "cal_direct_path": { "type": "string" },
                    "cal_vertical_path": { "type": "string" },
                    "force_cal": { "type": "boolean" },
                    "timing_ref": { "type": "boolean" },
                    "format": { "type": "string", "enum": ["f64", "f32"] },
                    "taps": { "type": "integer" },
                    "max_boost_db": { "type": "number" },
                    "bass_bump_db": { "type": "number" },
                    "inter_resonance_bump_db": { "type": "number" },
                    "corr_min_hz": { "type": "number" },
                    "crossover_phase_linearize": { "type": "boolean" },
                    "crossover_hz_override": { "type": "number" },
                    "anchor_mode": { "type": "string", "enum": ["prefer_cuts", "midband"] },
                    "override_lr_delay_us": { "type": "number" },
                    "geometry": geometry_schema(),
                    "allow_fail": { "type": "boolean" }
                },
                "required": ["inputs", "out_dir"]
            }
        }),
        json!({
            "name": "optimize_room",
            "description": "Run the recursive self-improving closed-loop acoustic experiment (iteratively designs, plays sweeps via DAC or simulation, refines magnitude & 3-way/2-way crossover phase, publishes best 352.8k/384k FIRs + experiment_report.md).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "seed_inputs": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "out_dir": { "type": "string", "description": "Absolute output directory for best published profile." },
                    "config_path": { "type": "string" },
                    "dac_filter": { "type": "string" },
                    "mic_filter": { "type": "string" },
                    "cal_direct_path": { "type": "string" },
                    "cal_vertical_path": { "type": "string" },
                    "mic_angle_deg": { "type": "number" },
                    "corr_min_hz": { "type": "number" },
                    "max_boost_db": { "type": "number" },
                    "bass_bump_db": { "type": "number" },
                    "inter_resonance_bump_db": { "type": "number" },
                    "crossover_phase_linearize": { "type": "boolean" },
                    "crossover_hz_override": { "type": "number" },
                    "geometry": geometry_schema(),
                    "taps": { "type": "integer" },
                    "sweep_start_hz": { "type": "number" },
                    "sweep_level_dbfs": { "type": "number" },
                    "sweep_duration_s": { "type": "number" },
                    "playback_gain_db": { "type": "number", "minimum": -40.0, "maximum": 0.0 },
                    "max_iterations": { "type": "integer" },
                    "mag_damping": { "type": "number" },
                    "phase_damping": { "type": "number" },
                    "simulate_seed": { "type": "boolean" },
                    "confirm_playback": { "type": "boolean" },
                    "through_player": { "type": "boolean" },
                    "timing_ref": { "type": "boolean" },
                    "allow_fail": { "type": "boolean" },
                    "format": { "type": "string", "enum": ["f64", "f32"] }
                },
                "required": ["seed_inputs", "out_dir"]
            }
        }),
        json!({
            "name": "verify_filter",
            "description": "Verify a stereo FIR WAV filter through audiophile_player's real audiophile-player-dsp UPOLS convolver, checking exact G_c parity, L1 norm, active taps, worst 1/3-octave transient peak expansion, and deterministic content hash.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "wav_path": { "type": "string" }
                },
                "required": ["wav_path"]
            }
        }),
        json!({
            "name": "verify_acoustic",
            "description": "Run 6-pass closed-loop acoustic self-verification (T1-T9, real C8, acoustic C5/C6, ETC reflections, and C9) on an exported ap.room_profile/1 folder via live WASAPI hardware or simulation.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile_dir": { "type": "string" },
                    "seed_inputs": { "type": "array", "items": { "type": "string" } },
                    "config_path": { "type": "string" },
                    "out_dir": { "type": "string" },
                    "dac_filter": { "type": "string" },
                    "mic_filter": { "type": "string" },
                    "cal_direct_path": { "type": "string" },
                    "cal_vertical_path": { "type": "string" },
                    "mic_angle_deg": { "type": "number" },
                    "position_label": { "type": "string" },
                    "position_m": { "type": "array", "items": { "type": "number" }, "minItems": 3, "maxItems": 3 },
                    "geometry": geometry_schema(),
                    "sweep_start_hz": { "type": "number" },
                    "sweep_level_dbfs": { "type": "number" },
                    "sweep_duration_s": { "type": "number" },
                    "playback_gain_db": { "type": "number", "minimum": -40.0, "maximum": 0.0 },
                    "simulate_seed": { "type": "boolean" },
                    "confirm_playback": { "type": "boolean" },
                    "through_player": { "type": "boolean" },
                    "timing_ref": { "type": "boolean" }
                },
                "required": ["profile_dir"]
            }
        }),
        json!({
            "name": "generate_room_report",
            "description": "Generate a comprehensive AI-ready Markdown Speakers & Room Report (speakers_room_report.md + speakers_room_report.json + 5 vector SVG charts: final speakers response, dampened room resonances, 2nd & 3rd harmonic distortion, 3D room CSD waterfall, and crossover excess group delay). Supports live 90-deg sweeps (confirm_playback=true), hardware-free simulation (simulate_seed=true), or offline profile analysis (offline=true).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile_dir": { "type": "string", "description": "Absolute path to the ap.room_profile/1 directory." },
                    "seed_inputs": { "type": "array", "items": { "type": "string" } },
                    "out_dir": { "type": "string", "description": "Optional absolute output directory (defaults to <profile_dir>/room_report)." },
                    "title": { "type": "string", "description": "Optional custom Markdown report title." },
                    "config_path": { "type": "string" },
                    "dac_filter": { "type": "string" },
                    "mic_filter": { "type": "string" },
                    "cal_direct_path": { "type": "string" },
                    "cal_vertical_path": { "type": "string" },
                    "mic_angle_deg": { "type": "number", "description": "Microphone orientation angle (default 90.0 = vertical listening position)." },
                    "position_label": { "type": "string" },
                    "position_m": { "type": "array", "items": { "type": "number" }, "minItems": 3, "maxItems": 3 },
                    "geometry": geometry_schema(),
                    "sweep_start_hz": { "type": "number" },
                    "sweep_level_dbfs": { "type": "number" },
                    "sweep_duration_s": { "type": "number" },
                    "playback_gain_db": { "type": "number", "minimum": -40.0, "maximum": 0.0 },
                    "offline": { "type": "boolean" },
                    "simulate_seed": { "type": "boolean" },
                    "confirm_playback": { "type": "boolean" },
                    "through_player": { "type": "boolean" },
                    "timing_ref": { "type": "boolean" }
                },
                "required": ["profile_dir"]
            }
        }),
        json!({
            "name": "plan_measurements",
            "description": "Generate a physics-grounded multi-position microphone measurement plan (spatial_average, null_localization, modal_mapping, reflection_check, or comprehensive) with exact room coordinates and pass budget.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "config_path": { "type": "string" },
                    "geometry": geometry_schema(),
                    "goal": { "type": "string", "enum": ["spatial_average", "null_localization", "modal_mapping", "reflection_check", "comprehensive"] },
                    "flagged_null_hz": { "type": "array", "items": { "type": "number" } }
                }
            }
        }),
        json!({
            "name": "panel_experiment_plan",
            "description": "Plan a greedy interactive acoustic-panel placement experiment from room geometry and baseline seed IRs, returning ranked candidate locations, a per-candidate measurement plan, and pass budget.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "seed_inputs": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "state_path": { "type": "string", "description": "Absolute path to persist panel_experiment.json state." },
                    "config_path": { "type": "string" },
                    "geometry": geometry_schema(),
                    "panel_round": { "type": "integer" },
                    "max_candidates": { "type": "integer" },
                    "timing_ref": { "type": "boolean" },
                    "force": { "type": "boolean", "description": "Overwrite an existing state file even if panel_round != previous.panel_round + 1." }
                },
                "required": ["seed_inputs", "state_path"]
            }
        }),
        json!({
            "name": "panel_experiment_record",
            "description": "Ingest measured baseline vs panel-placed candidate L/R IRs, score empirical reflection/modal/band improvement, update rankings in state_path, and report the confirmed winner.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "state_path": { "type": "string", "description": "Absolute path to panel_experiment.json state." },
                    "candidate_id": { "type": "string" },
                    "baseline_inputs": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "candidate_inputs": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "config_path": { "type": "string" },
                    "geometry": geometry_schema(),
                    "timing_ref": { "type": "boolean" },
                    "spatial_variance_delta_db": { "type": "number" }
                },
                "required": ["state_path", "candidate_id", "baseline_inputs", "candidate_inputs"]
            }
        }),
        json!({
            "name": "default_config",
            "description": "Return the default validated roomfir configuration in both TOML and JSON formats.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "agent_guide",
            "description": "Return the complete AI-agent workflow playbook, CLI/MCP catalog, hardware safety rules, and custom Markdown report authoring guide.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
    ];
    tools.extend(xo_tool_definitions());
    Value::Array(tools)
}
