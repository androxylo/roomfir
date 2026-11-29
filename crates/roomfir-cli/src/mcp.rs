// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! JSON-RPC 2.0 stdio Model Context Protocol (MCP) server (`roomfir mcp`).
//!
//! Allows AI assistants to invoke `roomfir` directly via structured tools:
//! - `inspect_measurements`
//! - `design_filters`
//! - `verify_filter`
//! - `verify_acoustic`
//! - `default_config`

use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use roomfir_core::WavOutputFormat;
use roomfir_core::config::{RoomfirConfig, TargetAnchorMode};
use serde_json::{Value, json};

use crate::commands::{
    DesignArgs, VerifyAcousticArgs, run_config_init, run_design, run_inspect, run_verify,
    run_verify_acoustic,
};

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";

/// Run the newline-delimited JSON-RPC 2.0 MCP server loop over stdin/stdout.
pub fn run_stdio_server() -> Result<(), String> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();

    for line_res in stdin.lock().lines() {
        let line = line_res.map_err(|e| format!("MCP stdin read error: {e}"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(resp) = handle_json_line(trimmed) {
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
pub fn handle_json_line(line: &str) -> Option<Value> {
    let msg: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return Some(json_rpc_error(Value::Null, -32700, &format!("Parse error: {e}")));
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
            return id.map(|req_id| json_rpc_error(req_id, -32600, "Invalid Request: missing method"));
        }
    };

    // JSON-RPC notifications omit `id` and must not elicit a response.
    let Some(req_id) = id else {
        return None;
    };

    let params = obj.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "initialize" => Some(json_rpc_ok(
            req_id,
            json!({
                "protocolVersion": DEFAULT_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "roomfir",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )),
        "ping" => Some(json_rpc_ok(req_id, json!({}))),
        "tools/list" => Some(json_rpc_ok(req_id, json!({ "tools": tool_definitions() }))),
        "tools/call" => Some(handle_tools_call(req_id, &params)),
        other => Some(json_rpc_error(
            req_id,
            -32601,
            &format!("Method not found: {other}"),
        )),
    }
}

fn handle_tools_call(req_id: Value, params: &Value) -> Value {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return json_rpc_error(req_id, -32602, "Invalid params: missing tool 'name'");
    };
    let args = match params.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(v) if v.is_object() => v.clone(),
        Some(_) => {
            return json_rpc_error(req_id, -32602, "Invalid params: 'arguments' must be an object");
        }
    };

    let result: Result<(String, bool), String> = match name {
        "inspect_measurements" => call_inspect(&args).map(|s| (s, false)),
        "design_filters" => call_design(&args),
        "verify_filter" => call_verify(&args),
        "verify_acoustic" => call_verify_acoustic(&args),
        "default_config" => call_default_config().map(|s| (s, false)),
        other => Err(format!("Unknown tool: '{other}'")),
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

fn call_inspect(args: &Value) -> Result<String, String> {
    let inputs = extract_path_list(args, "inputs")?;
    let config_path = opt_path_strict(args, "config_path")?;
    let cal_path = opt_path_strict(args, "cal_path")?;
    let cal_direct_path = opt_path_strict(args, "cal_direct_path")?;
    let cal_vertical_path = opt_path_strict(args, "cal_vertical_path")?;
    let force_cal = opt_bool_strict(args, "force_cal")?.unwrap_or(false);
    let timing_ref = opt_bool_strict(args, "timing_ref")?.unwrap_or(false);

    let out = run_inspect(
        &inputs,
        config_path.as_deref(),
        cal_path.as_deref(),
        cal_direct_path.as_deref(),
        cal_vertical_path.as_deref(),
        force_cal,
        timing_ref,
    )?;
    serde_json::to_string_pretty(&out).map_err(|e| format!("JSON serialize error: {e}"))
}

fn call_design(args: &Value) -> Result<(String, bool), String> {
    let inputs = extract_path_list(args, "inputs")?;
    let out_dir = match args.get("out_dir") {
        Some(Value::String(s)) if !s.is_empty() => PathBuf::from(s),
        _ => return Err("missing required non-empty string parameter 'out_dir'".to_string()),
    };
    if !out_dir.is_absolute() {
        return Err(format!(
            "MCP 'out_dir' must be an absolute path, got '{}'",
            out_dir.display()
        ));
    }

    let wav_format = match opt_str_strict(args, "format")?.unwrap_or("f64") {
        "f64" | "float64" => WavOutputFormat::Float64,
        "f32" | "float32" => WavOutputFormat::Float32,
        other => return Err(format!("invalid 'format' '{other}' (expected 'f64' or 'f32')")),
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
    let taps = match args.get("taps") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| "'taps' must be a positive integer".to_string())?;
            Some(usize::try_from(n).map_err(|_| "'taps' overflow".to_string())?)
        }
    };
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
        allow_fail,
        guard_existing_dir: true,
    })?;
    let is_error = !res.published;
    let text = serde_json::to_string_pretty(&res)
        .map_err(|e| format!("JSON serialize error: {e}"))?;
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
    let text = serde_json::to_string_pretty(&rep)
        .map_err(|e| format!("JSON serialize error: {e}"))?;
    Ok((text, is_error))
}

fn call_verify_acoustic(args: &Value) -> Result<(String, bool), String> {
    let profile_dir = match args.get("profile_dir") {
        Some(Value::String(s)) if !s.is_empty() => PathBuf::from(s),
        _ => return Err("missing required non-empty string parameter 'profile_dir'".to_string()),
    };
    if !profile_dir.is_absolute() {
        return Err(format!(
            "MCP 'profile_dir' must be an absolute path, got '{}'",
            profile_dir.display()
        ));
    }
    let out_dir = opt_path_strict(args, "out_dir")?;
    if let Some(ref od) = out_dir
        && !od.is_absolute()
    {
        return Err(format!(
            "MCP 'out_dir' must be an absolute path, got '{}'",
            od.display()
        ));
    }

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
        sweep_start_hz: opt_f64_strict(args, "sweep_start_hz")?,
        sweep_level_dbfs: opt_f64_strict(args, "sweep_level_dbfs")?,
        sweep_duration_s: opt_f64_strict(args, "sweep_duration_s")?,
        playback_gain_db: opt_f64_strict(args, "playback_gain_db")?.unwrap_or(-3.0),
        simulate_seed: opt_bool_strict(args, "simulate_seed")?.unwrap_or(false),
        confirm_playback: opt_bool_strict(args, "confirm_playback")?.unwrap_or(false),
        through_player: opt_bool_strict(args, "through_player")?.unwrap_or(false),
        timing_ref: opt_bool_strict(args, "timing_ref")?.unwrap_or(false),
    })?;
    let is_error = !res.report.c9_passed;
    let text = serde_json::to_string_pretty(&res)
        .map_err(|e| format!("JSON serialize error: {e}"))?;
    Ok((text, is_error))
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

fn tool_definitions() -> Value {
    json!([
        {
            "name": "inspect_measurements",
            "description": "Inspect REW measurements (.mdat, mono IR .wav, or FR .txt) and report L/R natural LF rolloff, detected bass resonances, CSD decay ridges, perceptually weighted harmonic distortion peaks, guarded non-minimum-phase nulls, and L/R level/delay alignment.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "inputs": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "description": "Paths to REW .mdat, mono IR .wav, or FR .txt measurement files."
                    },
                    "config_path": { "type": "string", "description": "Optional path to a roomfir TOML config file." },
                    "cal_path": { "type": "string", "description": "Optional legacy external mic calibration .txt file." },
                    "cal_direct_path": { "type": "string", "description": "Optional 0-degree (direct on-axis) mic calibration .txt file." },
                    "cal_vertical_path": { "type": "string", "description": "Optional 90-degree (vertical listening-position) mic calibration .txt file." },
                    "force_cal": { "type": "boolean", "description": "Force applying external cal even when embedded/unknown calibration is detected." },
                    "timing_ref": { "type": "boolean", "description": "Mark mono WAV inputs as having a shared acoustic/loopback timing reference." }
                },
                "required": ["inputs"]
            }
        },
        {
            "name": "design_filters",
            "description": "Design paired 352,800 Hz and 384,000 Hz minimum-phase stereo room-correction FIR WAV filters and export a complete ap.room_profile/1 folder (profile.yaml, ir_352800.*.wav, ir_384000.*.wav, curve.csv, peak_expansion.csv, report.md, rew/*.txt).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "inputs": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "description": "Paths to REW .mdat, mono IR .wav, or FR .txt measurement files."
                    },
                    "out_dir": { "type": "string", "description": "Absolute output directory path for the ap.room_profile/1 bundle." },
                    "config_path": { "type": "string", "description": "Optional TOML configuration file path." },
                    "cal_path": { "type": "string", "description": "Optional legacy external mic calibration .txt file." },
                    "cal_direct_path": { "type": "string", "description": "Optional 0-degree (direct on-axis) mic calibration .txt file." },
                    "cal_vertical_path": { "type": "string", "description": "Optional 90-degree (vertical listening-position) mic calibration .txt file." },
                    "force_cal": { "type": "boolean" },
                    "timing_ref": { "type": "boolean" },
                    "format": { "type": "string", "enum": ["f64", "f32"], "description": "Output IEEE float WAV precision (default f64)." },
                    "taps": { "type": "integer", "description": "Power-of-two tap count at 8fS in [16384, 1048576] (default 524288)." },
                    "max_boost_db": { "type": "number", "description": "Maximum positive boost cap in dB (C3, default 6.0)." },
                    "bass_bump_db": { "type": "number", "description": "Psychoacoustic bass bump in dB (default 3.0)." },
                    "inter_resonance_bump_db": { "type": "number", "description": "Target lift in dB (0..=6) applied strictly in the valley between two < 100 Hz resonances." },
                    "anchor_mode": { "type": "string", "enum": ["prefer_cuts", "midband"], "description": "Target level anchoring strategy (default prefer_cuts)." },
                    "override_lr_delay_us": { "type": "number", "description": "Explicit L/R delay override in microseconds (>0 delays Left, <0 delays Right)." },
                    "allow_fail": { "type": "boolean", "description": "Publish staged files even if C1-C7 criteria fail (default false)." }
                },
                "required": ["inputs", "out_dir"]
            }
        },
        {
            "name": "verify_filter",
            "description": "Verify a stereo FIR WAV filter through audiophile_player's real ap-dsp UPOLS convolver, checking exact G_c parity, L1 norm, active taps, worst 1/3-octave transient peak expansion, and deterministic content hash.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "wav_path": { "type": "string", "description": "Path to the stereo FIR WAV file to verify." }
                },
                "required": ["wav_path"]
            }
        },
        {
            "name": "verify_acoustic",
            "description": "Run closed-loop acoustic self-verification (T1-T9, real C8, acoustic C5/C6, ETC reflections, and aggregate C9) on an exported ap.room_profile/1 folder using either live WASAPI Exclusive DAC + UMIK-1 capture (requires confirm_playback=true) or offline seed-room simulation (simulate_seed=true), atomically publishing verify_report.{json,md} and REW overlays.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile_dir": { "type": "string", "description": "Absolute path to the ap.room_profile/1 directory under test." },
                    "seed_inputs": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional seed REW measurement paths (defaults to profile.yaml input_source)."
                    },
                    "config_path": { "type": "string", "description": "Optional TOML config override." },
                    "out_dir": { "type": "string", "description": "Optional absolute output directory for verify_report.{json,md} (defaults to profile_dir)." },
                    "dac_filter": { "type": "string", "description": "Optional substring filter for WASAPI Exclusive DAC device." },
                    "mic_filter": { "type": "string", "description": "Optional substring filter for WASAPI capture microphone (defaults to UMIK-1)." },
                    "cal_direct_path": { "type": "string", "description": "Optional 0-degree direct mic calibration .txt file." },
                    "cal_vertical_path": { "type": "string", "description": "Optional 90-degree vertical mic calibration .txt file." },
                    "mic_angle_deg": { "type": "number", "description": "Microphone angle in degrees (default 90.0)." },
                    "sweep_level_dbfs": { "type": "number", "description": "ESS playback level in dBFS (default -18.0)." },
                    "sweep_duration_s": { "type": "number", "description": "ESS duration in seconds (default 3.0)." },
                    "playback_gain_db": { "type": "number", "description": "Recorded headroom gain in dB <= 0.0 (default -3.0)." },
                    "simulate_seed": { "type": "boolean", "description": "Run deterministic hardware-free simulation against seed IRs (default false)." },
                    "confirm_playback": { "type": "boolean", "description": "Required explicit confirmation before seizing live DAC in WASAPI Exclusive mode." },
                    "through_player": { "type": "boolean", "description": "Route sweeps through audiophile_player's full AudioPipeline (Tier B: upsampler + headroom + UPOLS + quantizer)." },
                    "timing_ref": { "type": "boolean", "description": "Mark mono WAV seed inputs as having a shared timing reference." }
                },
                "required": ["profile_dir"]
            }
        },
        {
            "name": "default_config",
            "description": "Return the default validated roomfir configuration in both TOML and JSON formats.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }
    ])
}
