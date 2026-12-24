// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

use std::f64::consts::PI;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_roomfir")
}

fn write_mono_f32_wav(path: &Path, sample_rate_hz: u32, samples: &[f64]) {
    let data_bytes = (samples.len() * 4) as u32;
    let riff_size = 4 + 24 + 8 + data_bytes;
    let mut f = File::create(path).unwrap();
    f.write_all(b"RIFF").unwrap();
    f.write_all(&riff_size.to_le_bytes()).unwrap();
    f.write_all(b"WAVE").unwrap();
    f.write_all(b"fmt ").unwrap();
    f.write_all(&16u32.to_le_bytes()).unwrap();
    f.write_all(&3u16.to_le_bytes()).unwrap();
    f.write_all(&1u16.to_le_bytes()).unwrap();
    f.write_all(&sample_rate_hz.to_le_bytes()).unwrap();
    f.write_all(&(sample_rate_hz * 4).to_le_bytes()).unwrap();
    f.write_all(&4u16.to_le_bytes()).unwrap();
    f.write_all(&32u16.to_le_bytes()).unwrap();
    f.write_all(b"data").unwrap();
    f.write_all(&data_bytes.to_le_bytes()).unwrap();
    for &s in samples {
        f.write_all(&(s as f32).to_le_bytes()).unwrap();
    }
}

fn synth_peaking_ir(
    fs: f64,
    f0_hz: f64,
    gain_db: f64,
    q: f64,
    len: usize,
    lead: usize,
) -> Vec<f64> {
    let a = 10.0_f64.powf(gain_db / 40.0);
    let w0 = 2.0 * PI * f0_hz / fs;
    let alpha = w0.sin() / (2.0 * q);
    let b0 = 1.0 + alpha * a;
    let b1 = -2.0 * w0.cos();
    let b2 = 1.0 - alpha * a;
    let a0 = 1.0 + alpha / a;
    let a1 = -2.0 * w0.cos();
    let a2 = 1.0 - alpha / a;
    let (b0, b1, b2, a1, a2) = (b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0);
    let mut ir = vec![0.0_f64; len];
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    for (n, dst) in ir[lead..].iter_mut().enumerate() {
        let x0 = if n == 0 { 1.0 } else { 0.0 };
        let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        *dst = y0;
        x2 = x1;
        x1 = x0;
        y2 = y1;
        y1 = y0;
    }
    ir
}

#[test]
fn mcp_stdio_server_handles_lifecycle_all_four_tools_and_errors() {
    let mut tmp = PathBuf::from(std::env::temp_dir());
    tmp.push(format!("roomfir_mcp_e2e_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let l_wav = tmp.join("L_seat.wav");
    let r_wav = tmp.join("R_seat.wav");
    write_mono_f32_wav(
        &l_wav,
        48_000,
        &synth_peaking_ir(48_000.0, 75.0, 6.0, 4.0, 16_384, 2_050),
    );
    write_mono_f32_wav(
        &r_wav,
        48_000,
        &synth_peaking_ir(48_000.0, 75.0, 5.0, 4.0, 16_384, 2_048),
    );
    let prof_dir = tmp.join("mcp_profile");
    let wav_384 = prof_dir.join("ir_384000.f64.wav");

    let mut child = Command::new(bin_path())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn roomfir mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut send_raw = |line: &str| {
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
    };
    let mut recv = || -> Value {
        let mut line = String::new();
        let n = stdout.read_line(&mut line).unwrap();
        assert!(n > 0, "unexpected EOF from MCP server");
        serde_json::from_str(&line).unwrap()
    };

    // 1. initialize + notification + ping
    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05" }
        }))
        .unwrap(),
    );
    let init_resp = recv();
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "roomfir");
    assert_eq!(init_resp["result"]["protocolVersion"], "2024-11-05");

    // Notification must not emit a response.
    send_raw(
        &serde_json::to_string(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .unwrap(),
    );
    send_raw(
        &serde_json::to_string(&json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" })).unwrap(),
    );
    let ping_resp = recv();
    assert_eq!(ping_resp["id"], 2);

    // 2. tools/list — verify all 13 room-correction + 32 X8 crossover tools (45 total) are exported!
    send_raw(
        &serde_json::to_string(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }))
            .unwrap(),
    );
    let list_resp = recv();
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names.len(),
        52,
        "expected 13 room tools + 39 X8-X12 crossover tools"
    );
    assert_eq!(
        &names[..13],
        &[
            "list_audio_devices",
            "inspect_measurements",
            "capture_room",
            "design_filters",
            "optimize_room",
            "verify_filter",
            "verify_acoustic",
            "generate_room_report",
            "plan_measurements",
            "panel_experiment_plan",
            "panel_experiment_record",
            "default_config",
            "agent_guide"
        ]
    );
    assert!(names.contains(&"xo_project_init"));
    assert!(names.contains(&"xo_iteration_verdict"));
    assert!(names.contains(&"xo_timing_fit"));

    // 2b. prompts/list, prompts/get, resources/list, resources/read & agent_guide
    send_raw(
        &serde_json::to_string(&json!({ "jsonrpc": "2.0", "id": 31, "method": "prompts/list" }))
            .unwrap(),
    );
    let pr_resp = recv();
    assert!(pr_resp["result"]["prompts"].as_array().unwrap().len() >= 3);

    send_raw(&serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": 32,
        "method": "prompts/get",
        "params": { "name": "generate_speakers_and_room_report", "arguments": { "mic_angle_deg": "90" } }
    })).unwrap());
    let pg_resp = recv();
    assert!(
        pg_resp["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("generate_room_report")
    );

    send_raw(
        &serde_json::to_string(&json!({ "jsonrpc": "2.0", "id": 33, "method": "resources/list" }))
            .unwrap(),
    );
    let rl_resp = recv();
    assert!(rl_resp["result"]["resources"].as_array().unwrap().len() >= 7);

    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 34,
            "method": "resources/read",
            "params": { "uri": "roomfir://guide/agent-playbook" }
        }))
        .unwrap(),
    );
    let rr_resp = recv();
    assert!(
        rr_resp["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("speakers_room_report.md")
    );

    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 35,
            "method": "tools/call",
            "params": { "name": "agent_guide", "arguments": {} }
        }))
        .unwrap(),
    );
    let ag_resp = recv();
    assert_eq!(ag_resp["result"]["isError"], false);
    // M8: agent_guide must advertise all 45 MCP tools and 15 CLI commands (matching tools/list!).
    let ag_json: Value =
        serde_json::from_str(ag_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let ag_tools: Vec<&str> = ag_json["mcp_tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        ag_tools, names,
        "M8: agent_guide mcp_tools must match tools/list (45 tools)"
    );
    assert_eq!(
        ag_json["cli_commands"].as_array().unwrap().len(),
        15,
        "M8: agent_guide must advertise all 15 CLI commands"
    );

    // M9: capture_room schema must document unified defaults (start_hz=20.0, duration_s=3.5).
    let cap_tool = tools.iter().find(|t| t["name"] == "capture_room").unwrap();
    assert_eq!(
        cap_tool["inputSchema"]["properties"]["start_hz"]["default"],
        20.0
    );
    assert_eq!(
        cap_tool["inputSchema"]["properties"]["duration_s"]["default"],
        3.5
    );

    // 3. default_config
    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "default_config", "arguments": {} }
        }))
        .unwrap(),
    );
    let cfg_resp = recv();
    assert_eq!(cfg_resp["result"]["isError"], false);
    let cfg_payload: Value =
        serde_json::from_str(cfg_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(
        cfg_payload["toml"]
            .as_str()
            .unwrap()
            .contains("bass_bump_db")
    );

    // 4. inspect_measurements
    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "inspect_measurements",
                "arguments": {
                    "inputs": [l_wav.to_str().unwrap(), r_wav.to_str().unwrap()],
                    "timing_ref": true
                }
            }
        }))
        .unwrap(),
    );
    let insp_resp = recv();
    assert_eq!(insp_resp["result"]["isError"], false);
    let insp_json: Value =
        serde_json::from_str(insp_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(insp_json["delay_source"], "timing_reference");

    // 5. design_filters
    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "design_filters",
                "arguments": {
                    "inputs": [l_wav.to_str().unwrap(), r_wav.to_str().unwrap()],
                    "out_dir": prof_dir.to_str().unwrap(),
                    "timing_ref": true,
                    "taps": 32768,
                    "format": "f64"
                }
            }
        }))
        .unwrap(),
    );
    let des_resp = recv();
    assert_eq!(des_resp["result"]["isError"], false);
    let des_json: Value =
        serde_json::from_str(des_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(des_json["manifest"]["schema"], "ap.room_profile/2");
    assert!(wav_384.exists());

    // 6. verify_filter
    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "verify_filter",
                "arguments": { "wav_path": wav_384.to_str().unwrap() }
            }
        }))
        .unwrap(),
    );
    let ver_resp = recv();
    assert_eq!(ver_resp["result"]["isError"], false);
    let ver_json: Value =
        serde_json::from_str(ver_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(ver_json["upols_impulse_ok"], true);
    assert!(ver_json["gc_parity_err_db"].as_f64().unwrap() < 1e-9);

    // 6b. generate_room_report (simulated closed-loop via MCP -> MD + JSON + 5 SVG charts!)
    let rep_dir = tmp.join("mcp_room_report");
    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 71,
            "method": "tools/call",
            "params": {
                "name": "generate_room_report",
                "arguments": {
                    "profile_dir": prof_dir.to_str().unwrap(),
                    "out_dir": rep_dir.to_str().unwrap(),
                    "simulate_seed": true,
                    "sweep_duration_s": 1.0,
                    "mic_angle_deg": 90.0,
                    "timing_ref": true
                }
            }
        }))
        .unwrap(),
    );
    let rrep_resp = recv();
    assert_eq!(
        rrep_resp["result"]["isError"], false,
        "generate_room_report failed: {rrep_resp}"
    );
    let rrep_json: Value =
        serde_json::from_str(rrep_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let md_path = PathBuf::from(rrep_json["markdown_path"].as_str().unwrap());
    assert!(md_path.is_file(), "speakers_room_report.md must exist");
    let md_body = fs::read_to_string(&md_path).unwrap();
    assert!(md_body.contains("charts/speakers_response.svg"));
    assert!(md_body.contains("charts/correction_and_dampening.svg"));
    assert!(md_body.contains("charts/distortion_h2_h3.svg"));
    assert!(md_body.contains("charts/room_waterfall.svg"));
    assert!(md_body.contains("charts/crossover_phase_gd.svg"));
    assert!(
        md_body.contains("Midband H2 (100Hz–5kHz)") && md_body.contains("Midband H3 (100Hz–5kHz)"),
        "expected midband H2/H3 distortion metrics in markdown report"
    );
    for rel in [
        "charts/speakers_response.svg",
        "charts/correction_and_dampening.svg",
        "charts/distortion_h2_h3.svg",
        "charts/room_waterfall.svg",
        "charts/crossover_phase_gd.svg",
    ] {
        let svg_text = fs::read_to_string(rep_dir.join(rel)).unwrap();
        assert!(svg_text.starts_with("<svg ") && svg_text.contains("</svg>"));
    }
    let gd_svg = fs::read_to_string(rep_dir.join("charts/crossover_phase_gd.svg")).unwrap();
    assert!(
        gd_svg.contains("0.5 ms") && !gd_svg.contains("-0 ms"),
        "expected decimal ms ticks without '-0 ms' in crossover_phase_gd.svg"
    );
    let wf_svg = fs::read_to_string(rep_dir.join("charts/room_waterfall.svg")).unwrap();
    assert!(
        wf_svg.contains("Raw Room (Bypass)") && wf_svg.contains("Corrected Room (Filter Active)"),
        "expected 2x2 Before-vs-After Raw vs Corrected waterfall panels"
    );
    assert!(
        rrep_json["distortion_left"]["midband_h2_dbc"].is_number()
            || rrep_json["distortion_left"]["broadband_h2_dbc"].is_number(),
        "expected distortion summary fields in JSON"
    );
    assert!(
        !rrep_json["dampened_frequencies"]
            .as_array()
            .unwrap()
            .is_empty(),
        "expected 75 Hz synthetic mode to appear in dampened_frequencies"
    );

    // 7. Protocol & tool error handling without crashing the server loop.
    send_raw("{not valid json");
    let parse_err = recv();
    assert_eq!(parse_err["error"]["code"], -32700);

    send_raw(
        &serde_json::to_string(&json!({ "jsonrpc": "2.0", "id": 8, "method": "unknown/method" }))
            .unwrap(),
    );
    let meth_err = recv();
    assert_eq!(meth_err["error"]["code"], -32601);

    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": { "name": "verify_filter", "arguments": { "wav_path": "missing_file.wav" } }
        }))
        .unwrap(),
    );
    let tool_err = recv();
    assert_eq!(tool_err["result"]["isError"], true);

    // RC10: relative out_dir rejected; RC11: mistyped arguments rejected; RC21: batch array rejected with -32600.
    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "design_filters",
                "arguments": {
                    "inputs": [l_wav.to_str().unwrap(), r_wav.to_str().unwrap()],
                    "out_dir": "relative_dir_forbidden"
                }
            }
        }))
        .unwrap(),
    );
    let rel_err = recv();
    assert_eq!(rel_err["result"]["isError"], true);

    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "design_filters",
                "arguments": {
                    "inputs": [l_wav.to_str().unwrap(), r_wav.to_str().unwrap()],
                    "out_dir": prof_dir.to_str().unwrap(),
                    "max_boost_db": "12"
                }
            }
        }))
        .unwrap(),
    );
    let type_err = recv();
    assert_eq!(type_err["result"]["isError"], true);

    send_raw("[{\"jsonrpc\":\"2.0\",\"id\":12,\"method\":\"ping\"}]");
    let batch_err = recv();
    assert_eq!(batch_err["error"]["code"], -32600);

    // 8. verify_acoustic safety guards (relative profile_dir & unconfirmed live playback rejected)
    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": "verify_acoustic",
                "arguments": { "profile_dir": "relative_profile_forbidden", "simulate_seed": true }
            }
        }))
        .unwrap(),
    );
    let va_rel_err = recv();
    assert_eq!(va_rel_err["result"]["isError"], true);

    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": {
                "name": "verify_acoustic",
                "arguments": { "profile_dir": prof_dir.to_str().unwrap() }
            }
        }))
        .unwrap(),
    );
    let va_unconf_err = recv();
    assert_eq!(va_unconf_err["result"]["isError"], true);
    assert!(
        va_unconf_err["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("--confirm-playback")
    );

    // 9. verify_acoustic offline simulated-seed end-to-end PASS
    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "tools/call",
            "params": {
                "name": "verify_acoustic",
                "arguments": {
                    "profile_dir": prof_dir.to_str().unwrap(),
                    "simulate_seed": true,
                    "sweep_duration_s": 1.0
                }
            }
        }))
        .unwrap(),
    );
    let va_ok = recv();
    assert_eq!(va_ok["result"]["isError"], false, "va_ok={va_ok}");
    let va_json: Value =
        serde_json::from_str(va_ok["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(va_json["simulated"], true);
    assert_eq!(va_json["report"]["c8_passed"], true);
    assert_eq!(va_json["report"]["c9_passed"], true);
    assert!(prof_dir.join("verify_report.json").is_file());
    assert!(prof_dir.join("verify_report.md").is_file());

    // 10. CLI1: reject parent-directory traversal ('..') AND refuse overwriting unrelated files!
    let trav_dir = prof_dir.join("..").join("escape_forbidden");
    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 16,
            "method": "tools/call",
            "params": {
                "name": "generate_room_report",
                "arguments": {
                    "profile_dir": prof_dir.to_str().unwrap(),
                    "out_dir": trav_dir.to_str().unwrap(),
                    "offline": true
                }
            }
        }))
        .unwrap(),
    );
    let trav_err = recv();
    assert_eq!(trav_err["result"]["isError"], true);
    assert!(
        trav_err["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("..")
    );

    let foreign_dir = tmp.join("foreign_dir");
    fs::create_dir_all(&foreign_dir).unwrap();
    fs::write(
        foreign_dir.join("speakers_room_report.md"),
        "my unrelated notes",
    )
    .unwrap();
    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 17,
            "method": "tools/call",
            "params": {
                "name": "generate_room_report",
                "arguments": {
                    "profile_dir": prof_dir.to_str().unwrap(),
                    "out_dir": foreign_dir.to_str().unwrap(),
                    "offline": true
                }
            }
        }))
        .unwrap(),
    );
    let guard_err = recv();
    assert_eq!(guard_err["result"]["isError"], true);
    assert_eq!(
        fs::read_to_string(foreign_dir.join("speakers_room_report.md")).unwrap(),
        "my unrelated notes",
        "CLI1: unrelated file must not be overwritten by MCP generate_room_report"
    );

    // 11. Issue #8 MCP tools: plan_measurements + panel_experiment_plan + panel_experiment_record!
    let geom_json = json!({
        "dims_m": [4.0, 5.0, 2.5],
        "speaker_l_m": [0.85, 0.70, 1.00],
        "speaker_r_m": [3.15, 0.70, 1.00],
        "listener_m": [2.00, 3.20, 1.00],
        "surface_absorption": 0.15
    });
    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 18,
            "method": "tools/call",
            "params": {
                "name": "plan_measurements",
                "arguments": {
                    "geometry": geom_json,
                    "goal": "comprehensive",
                    "flagged_null_hz": [85.0]
                }
            }
        }))
        .unwrap(),
    );
    let plan_resp = recv();
    assert_eq!(plan_resp["result"]["isError"], false);
    let plan_val: Value =
        serde_json::from_str(plan_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(plan_val["steps"].as_array().unwrap().len() >= 5);

    let panel_state = tmp.join("panel_exp.json");
    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 19,
            "method": "tools/call",
            "params": {
                "name": "panel_experiment_plan",
                "arguments": {
                    "seed_inputs": [l_wav.to_str().unwrap(), r_wav.to_str().unwrap()],
                    "state_path": panel_state.to_str().unwrap(),
                    "geometry": geom_json,
                    "timing_ref": true
                }
            }
        }))
        .unwrap(),
    );
    let pplan_resp = recv();
    assert_eq!(
        pplan_resp["result"]["isError"], false,
        "panel_experiment_plan failed: {pplan_resp}"
    );
    let pplan_val: Value =
        serde_json::from_str(pplan_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let first_cand_id = pplan_val["candidates"][0]["candidate_id"]
        .as_str()
        .unwrap()
        .to_string();

    send_raw(
        &serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "tools/call",
            "params": {
                "name": "panel_experiment_record",
                "arguments": {
                    "state_path": panel_state.to_str().unwrap(),
                    "candidate_id": first_cand_id,
                    "baseline_inputs": [l_wav.to_str().unwrap(), r_wav.to_str().unwrap()],
                    "candidate_inputs": [l_wav.to_str().unwrap(), r_wav.to_str().unwrap()],
                    "geometry": geom_json,
                    "timing_ref": true
                }
            }
        }))
        .unwrap(),
    );
    let prec_resp = recv();
    assert_eq!(
        prec_resp["result"]["isError"], false,
        "panel_experiment_record failed: {prec_resp}"
    );
    let prec_val: Value =
        serde_json::from_str(prec_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(prec_val["results"].as_array().unwrap().len(), 1);
    assert_eq!(prec_val["results"][0]["verified"], true);

    drop(send_raw);
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
    let _ = fs::remove_dir_all(&tmp);
}
