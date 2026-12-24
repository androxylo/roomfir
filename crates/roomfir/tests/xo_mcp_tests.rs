// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! End-to-end JSON-RPC 2.0 MCP & CLI parity tests for Step X8 (all 32 `xo_*` tools,
//! 5 `roomfir://xo/*` resources, `crossover_iteration_step` prompt, `brief` size budgets,
//! and `isError: true` error shapes).

use std::f64::consts::PI;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_roomfir")
}

/// Write a clean synthetic REW-style `.txt` FR measurement (freq Hz, SPL dB, phase deg).
fn write_rew_fr_txt(path: &Path, f_xo: f64, mode: &str, trim_db: f64) {
    let mut f = File::create(path).unwrap();
    writeln!(f, "* Synthetic REW FR export ({mode})").unwrap();
    let n = 480;
    let f_min = 20.0_f64;
    let f_max = 20_000.0_f64;
    for i in 0..n {
        let freq = f_min * (f_max / f_min).powf(i as f64 / (n - 1) as f64);
        let r = freq / f_xo;
        // Ideal 4th-order LR magnitudes + phases
        let lp_mag = 1.0 / (1.0 + r.powi(4));
        let hp_mag = r.powi(4) / (1.0 + r.powi(4));
        let (mag, phase_deg) = match mode {
            "woofer_naked" => (
                1.0 / (1.0 + (freq / 5500.0).powi(2)).sqrt(),
                -20.0 * (freq / 5500.0).atan().to_degrees() / 90.0,
            ),
            "tweeter_naked" => {
                let hp = (freq / 900.0).powi(2) / (1.0 + (freq / 900.0).powi(2));
                (hp, 15.0)
            }
            "woofer_solo" => (lp_mag, -2.0 * (r * r).atan().to_degrees()),
            "tweeter_solo" => (
                hp_mag * 10.0_f64.powf(trim_db / 20.0),
                -2.0 * (r * r).atan().to_degrees(),
            ),
            "summed" => {
                // Smooth in-phase sum with optional tweeter shelf trim_db
                let g = 10.0_f64.powf(trim_db / 20.0);
                (lp_mag + hp_mag * g, -2.0 * (r * r).atan().to_degrees())
            }
            "null_reverse" => {
                // Deep reverse-polarity null around f_xo
                let g = 10.0_f64.powf(trim_db / 20.0);
                // Small 3 deg phase residual so null is finite (~ -30 dB)
                let phi = 3.0_f64.to_radians();
                let re = lp_mag - hp_mag * g * phi.cos();
                let im = -hp_mag * g * phi.sin();
                (
                    (re * re + im * im).sqrt().max(1e-4),
                    im.atan2(re).to_degrees(),
                )
            }
            _ => (1.0, 0.0),
        };
        let spl = 85.0 + 20.0 * mag.max(1e-6).log10();
        // Keep phase within [-180, 180]
        let ph = ((phase_deg + 180.0).rem_euclid(360.0)) - 180.0;
        let _ = PI;
        writeln!(f, "{freq:.3} {spl:.4} {ph:.3}").unwrap();
    }
}

#[test]
fn xo_mcp_full_loop_all_32_tools_resources_prompt_and_cli_parity() {
    let mut tmp = PathBuf::from(std::env::temp_dir());
    tmp.push(format!("roomfir_xo_mcp_x8_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let repo_dir = tmp.join("xo_projects");
    let data_dir = tmp.join("rew_data");
    fs::create_dir_all(&data_dir).unwrap();

    let w_naked = data_dir.join("L_woofer_naked.txt");
    let t_naked = data_dir.join("L_tweeter_naked.txt");
    let w_solo = data_dir.join("L_S0001_woofer_solo.txt");
    let t_solo = data_dir.join("L_S0001_tweeter_solo.txt");
    let sum_s1 = data_dir.join("L_S0001_summed.txt");
    let null_s1 = data_dir.join("L_S0001_null.txt");
    let sum_s3 = data_dir.join("L_S0003_summed.txt");
    let null_s3 = data_dir.join("L_S0003_null.txt");
    let sum_r = data_dir.join("R_S0004_summed.txt");
    let photo_file = data_dir.join("board.txt");

    write_rew_fr_txt(&w_naked, 2200.0, "woofer_naked", 0.0);
    write_rew_fr_txt(&t_naked, 2200.0, "tweeter_naked", 0.0);
    write_rew_fr_txt(&w_solo, 2200.0, "woofer_solo", 0.0);
    write_rew_fr_txt(&t_solo, 2200.0, "tweeter_solo", 2.5);
    write_rew_fr_txt(&sum_s1, 2200.0, "summed", 2.5);
    write_rew_fr_txt(&null_s1, 2200.0, "null_reverse", 2.5);
    write_rew_fr_txt(&sum_s3, 2200.0, "summed", 0.0);
    write_rew_fr_txt(&null_s3, 2200.0, "null_reverse", 0.0);
    write_rew_fr_txt(&sum_r, 2200.0, "summed", 0.3);
    fs::write(&photo_file, "synthetic board wiring note").unwrap();

    let mut child = Command::new(bin_path())
        .args(["mcp", "--xo-root", repo_dir.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn roomfir mcp --xo-root");

    struct McpClient {
        stdin: std::process::ChildStdin,
        stdout: BufReader<std::process::ChildStdout>,
        next_id: u64,
    }
    impl McpClient {
        fn rpc(&mut self, method: &str, params: Value) -> Value {
            let id = self.next_id;
            self.next_id += 1;
            let req = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            });
            writeln!(self.stdin, "{}", serde_json::to_string(&req).unwrap()).unwrap();
            self.stdin.flush().unwrap();
            let mut line = String::new();
            let n = self.stdout.read_line(&mut line).unwrap();
            assert!(n > 0, "unexpected EOF on method {method}");
            let resp: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(resp["id"], id);
            resp
        }

        fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
            let resp = self.rpc(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            );
            assert_eq!(
                resp["result"]["isError"], false,
                "tool '{name}' returned error: {resp}"
            );
            let text = resp["result"]["content"][0]["text"].as_str().unwrap();
            let parsed: Value = serde_json::from_str(text)
                .unwrap_or_else(|e| panic!("tool '{name}' non-JSON payload: {e}\n{text}"));
            assert!(
                parsed["summary"]
                    .as_str()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false),
                "tool '{name}' must begin with non-empty 'summary' string: {parsed}"
            );
            parsed
        }

        fn import_one(&mut self, path: &Path, mapping: Value) -> String {
            let r = self.call_tool(
                "xo_measurement_import",
                json!({
                    "project": "test-2way",
                    "path": path.to_str().unwrap(),
                    "mappings": [mapping],
                }),
            );
            r["imported"][0]["id"].as_str().unwrap().to_string()
        }
    }

    let mut client = McpClient {
        stdin: child.stdin.take().unwrap(),
        stdout: BufReader::new(child.stdout.take().unwrap()),
        next_id: 1,
    };

    // 1. Initialize & check all 5 xo resources
    let _ = client.rpc("initialize", json!({ "protocolVersion": "2024-11-05" }));
    for uri in [
        "roomfir://xo/language-reference",
        "roomfir://xo/schema/project",
        "roomfir://xo/schema/state",
        "roomfir://xo/schema/measurement",
        "roomfir://xo/playbook",
    ] {
        let r = client.rpc("resources/read", json!({ "uri": uri }));
        let body = r["result"]["contents"][0]["text"].as_str().unwrap();
        assert!(body.len() > 100, "resource '{uri}' unexpectedly short");
    }

    // 2. xo_repo_init + xo_repo_sync (dry_run)
    let _ = client.call_tool(
        "xo_repo_init",
        json!({ "path": repo_dir.to_str().unwrap(), "lfs": "off", "auto_commit": false }),
    );
    let sync = client.call_tool("xo_repo_sync", json!({ "dry_run": true }));
    assert!(
        sync["sync"]["hygiene_findings"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // 3. xo_project_init + xo_project_update + xo_project_status
    let init = client.call_tool(
        "xo_project_init",
        json!({
            "slug": "test-2way",
            "name": "Test 2-Way Monitor",
            "ways": ["woofer", "tweeter"],
            "xo_hz": 2200.0
        }),
    );
    assert_eq!(init["slug"], "test-2way");

    let _ = client.call_tool(
        "xo_project_update",
        json!({
            "project": "test-2way",
            "description": "Updated test project description",
            "summary": "add description"
        }),
    );
    let st = client.call_tool("xo_project_status", json!({ "project": "test-2way" }));
    assert_eq!(st["status"]["active_state"]["left"], "S0001");
    assert_eq!(st["status"]["active_state"]["right"], "S0002");

    // 4. xo_state_get + xo_state_validate + xo_state_create + xo_state_create_from_yaml
    let s1_get = client.call_tool(
        "xo_state_get",
        json!({ "project": "test-2way", "state": "S0001", "detail": "brief" }),
    );
    assert!(
        serde_json::to_string(&s1_get).unwrap().len() < 6000,
        "brief state_get exceeded size budget"
    );
    let s1_full = client.call_tool(
        "xo_state_get",
        json!({ "project": "test-2way", "state": "S0001", "detail": "full" }),
    );
    let s1_yaml = s1_full["yaml"].as_str().unwrap().to_string();

    let val = client.call_tool(
        "xo_state_validate",
        json!({ "project": "test-2way", "yaml": s1_yaml }),
    );
    assert_eq!(val["validation"]["valid"], true);

    let s3 = client.call_tool(
        "xo_state_create",
        json!({
            "project": "test-2way",
            "parent": "S0001",
            "title": "Add tweeter series 2.2R",
            "ops": [{
                "op": "add_block",
                "way": "tweeter",
                "block": {
                    "block": "series_resistor",
                    "id": "T_R1",
                    "parts": { "R": { "R": "2.2R" } }
                }
            }],
            "hypothesis": "Adding 2.2R in tweeter reduces high-frequency shelf by ~2.5 dB",
            "activate": true
        }),
    );
    assert_eq!(s3["id"], "S0003");

    // Create S0004 via YAML (clone of S0003 with different title)
    let s3_yaml_resp = client.call_tool(
        "xo_state_get",
        json!({ "project": "test-2way", "state": "S0003", "include_yaml": true }),
    );
    let s3_yaml = s3_yaml_resp["yaml"]
        .as_str()
        .unwrap()
        .replace("id: S0003", "id: S0004")
        .replace("parent: S0001", "parent: S0003")
        .replace(
            "title: Add tweeter series 2.2R",
            "title: Tweeter YAML branch",
        );
    let s4_yaml_res = client.call_tool(
        "xo_state_create_from_yaml",
        json!({ "project": "test-2way", "yaml": s3_yaml, "activate": false }),
    );
    assert_eq!(s4_yaml_res["id"], "S0004");

    // Activate S0003, promote S0003, diff S0001->S0003, list states, mirror S0003->right (S0005)
    let _ = client.call_tool(
        "xo_state_activate",
        json!({ "project": "test-2way", "state": "S0003" }),
    );
    let _ = client.call_tool(
        "xo_state_promote",
        json!({ "project": "test-2way", "state": "S0003" }),
    );
    let diff = client.call_tool(
        "xo_state_diff",
        json!({ "project": "test-2way", "from": "S0001", "to": "S0003" }),
    );
    assert!(!diff["diff"]["ops"].as_array().unwrap().is_empty());
    let slist = client.call_tool("xo_state_list", json!({ "project": "test-2way" }));
    assert!(slist["states"].as_array().unwrap().len() >= 4);
    let mir = client.call_tool(
        "xo_state_mirror",
        json!({ "project": "test-2way", "from": "S0003", "to_side": "right" }),
    );
    let right_state = mir["id"].as_str().unwrap().to_string();

    // 5. Session start, note, attach
    let sess = client.call_tool(
        "xo_session_start",
        json!({ "project": "test-2way", "side": "left", "position": "P1", "notes": "bench run 1" }),
    );
    let sess_id = sess["session"]["id"].as_str().unwrap().to_string();
    let _ = client.call_tool("xo_note", json!({ "project": "test-2way", "text": "Sounds cleaner on female vocals", "side": "left", "state": "S0003", "rating_1_to_5": 4 }));
    let _ = client.call_tool("xo_attach", json!({ "project": "test-2way", "path": photo_file.to_str().unwrap(), "caption": "Breadboard wiring", "side": "left", "state": "S0003" }));

    // 6. List source & import measurements (naked, solo, sum, null for S0001, sum+null for S0003, sum for right)
    let src_list = client.call_tool(
        "xo_measurement_list_source",
        json!({ "project": "test-2way", "path": sum_s1.to_str().unwrap() }),
    );
    assert_eq!(src_list["entries"].as_array().unwrap().len(), 1);

    let _m_wn = client.import_one(&w_naked, json!({
        "side": "left", "session": sess_id, "kind": "driver_naked", "active_ways": ["woofer"], "position": "P1"
    }));
    let _m_tn = client.import_one(&t_naked, json!({
        "side": "left", "session": sess_id, "kind": "driver_naked", "active_ways": ["tweeter"], "position": "P1"
    }));
    let _m_ws = client.import_one(&w_solo, json!({
        "side": "left", "state": "S0001", "session": sess_id, "kind": "driver_solo", "active_ways": ["woofer"], "position": "P1"
    }));
    let _m_ts = client.import_one(&t_solo, json!({
        "side": "left", "state": "S0001", "session": sess_id, "kind": "driver_solo", "active_ways": ["tweeter"], "position": "P1"
    }));
    let m_sum1 = client.import_one(&sum_s1, json!({
        "side": "left", "state": "S0001", "session": sess_id, "kind": "summed", "active_ways": ["woofer", "tweeter"], "position": "P1"
    }));
    let m_null1 = client.import_one(
        &null_s1,
        json!({
            "side": "left", "state": "S0001", "session": sess_id, "kind": "null_reverse",
            "active_ways": ["woofer", "tweeter"], "crossover": "X1",
            "polarity_override": { "tweeter": "inverted" }, "position": "P1"
        }),
    );
    let m_sum3 = client.import_one(&sum_s3, json!({
        "side": "left", "state": "S0003", "session": sess_id, "kind": "summed", "active_ways": ["woofer", "tweeter"], "position": "P1"
    }));
    let _m_null3 = client.import_one(
        &null_s3,
        json!({
            "side": "left", "state": "S0003", "session": sess_id, "kind": "null_reverse",
            "active_ways": ["woofer", "tweeter"], "crossover": "X1",
            "polarity_override": { "tweeter": "inverted" }, "position": "P1"
        }),
    );
    let _m_sumr = client.import_one(&sum_r, json!({
        "side": "right", "state": right_state, "kind": "summed", "active_ways": ["woofer", "tweeter"], "position": "P1"
    }));

    // 7. Measurement list, digest (brief budget check), curves (decimated), refresh
    let mlist = client.call_tool(
        "xo_measurement_list",
        json!({ "project": "test-2way", "side": "left" }),
    );
    assert_eq!(mlist["measurements"].as_array().unwrap().len(), 8);

    let dig = client.call_tool(
        "xo_measurement_digest",
        json!({ "project": "test-2way", "measurement": m_sum1, "detail": "brief" }),
    );
    assert!(
        serde_json::to_string(&dig).unwrap().len() < 6500,
        "brief digest exceeded ~1.5k token budget"
    );

    let curves = client.call_tool("xo_measurement_curves", json!({ "project": "test-2way", "measurement": m_sum1, "range_hz": [100.0, 10000.0], "points": 60 }));
    assert_eq!(curves["points"].as_array().unwrap().len(), 60);

    let _ = client.call_tool("xo_digest_refresh", json!({ "project": "test-2way" }));

    // 8. Null test, crossover evaluate, timing fit
    let null_res = client.call_tool(
        "xo_null_test",
        json!({ "project": "test-2way", "measurement": m_null1 }),
    );
    assert!(null_res["null_test"]["null_depth_db"].as_f64().unwrap() < -10.0);

    let xo_eval = client.call_tool("xo_crossover_evaluate", json!({ "project": "test-2way", "side": "left", "state": "S0001", "crossover": "X1", "position": "P1" }));
    assert!(
        xo_eval["evaluation"]["summary"]["acoustic_xo_hz"]
            .as_f64()
            .unwrap()
            > 1500.0
    );

    let tf_run = client.call_tool("xo_timing_fit", json!({ "project": "test-2way", "side": "left", "state": "S0001", "crossover": "X1", "position": "P1", "run": true }));
    assert!(tf_run["timing_fit"].is_object());
    let tf_get = client.call_tool("xo_timing_fit", json!({ "project": "test-2way", "side": "left", "crossover": "X1", "position": "P1", "run": false }));
    assert!(tf_get["fit"].is_object());

    // 9. Compare, iteration verdict, problems, plan, suggest, pair_match
    let cmp = client.call_tool(
        "xo_compare",
        json!({ "project": "test-2way", "a": m_sum1, "b": m_sum3 }),
    );
    assert!(cmp["comparison"]["verdict"].is_string());

    let verd = client.call_tool(
        "xo_iteration_verdict",
        json!({ "project": "test-2way", "side": "left", "state": "S0003", "position": "P1" }),
    );
    assert!(verd["verdict"]["verdict"].is_string());

    let probs = client.call_tool(
        "xo_problems",
        json!({ "project": "test-2way", "side": "left" }),
    );
    assert!(probs["problems"].is_array());

    let plan = client.call_tool(
        "xo_measurement_plan",
        json!({ "project": "test-2way", "side": "left" }),
    );
    assert!(plan["plan"]["items"].is_array());

    let sug = client.call_tool(
        "xo_suggest_next",
        json!({ "project": "test-2way", "side": "left" }),
    );
    assert!(sug["suggestions"]["suggestions"].is_array());

    let pair = client.call_tool(
        "xo_pair_match",
        json!({ "project": "test-2way", "position": "P1" }),
    );
    assert!(pair["pair_match"]["bands"].is_array());

    // 9b. Step X9 xo_measurement_capture (plan_only succeeds with wiring prompt; confirm_playback=false refuses live audio)
    let cap_plan = client.call_tool(
        "xo_measurement_capture",
        json!({
            "project": "test-2way",
            "side": "left",
            "kind": "driver_solo",
            "active_ways": ["tweeter"],
            "position": "P1",
            "plan_only": true
        }),
    );
    assert!(cap_plan["safety_note"].as_str().unwrap().contains("800 Hz"));
    let cap_refused = client.rpc(
        "tools/call",
        json!({
            "name": "xo_measurement_capture",
            "arguments": {
                "project": "test-2way",
                "side": "left",
                "kind": "summed",
                "active_ways": ["woofer", "tweeter"],
                "position": "P1",
                "confirm_playback": false
            }
        }),
    );
    assert_eq!(cap_refused["result"]["isError"], true);

    // 9c. Steps X10-X12 MCP tools (xo_simulate, xo_what_if, xo_sensitivity, xo_impedance_estimate, xo_report, xo_pair_fir)
    let sim = client.call_tool(
        "xo_simulate",
        json!({ "project": "test-2way", "state": "S0003" }),
    );
    assert!(
        sim["simulation"]["input_impedance"]["z_min_ohm"]
            .as_f64()
            .unwrap()
            > 1.0
    );

    let wif = client.call_tool(
        "xo_what_if",
        json!({
            "project": "test-2way",
            "parent": "S0003",
            "ops": [{ "op": "set_value", "target": "tweeter.T_R1.R", "to": "4.7R" }]
        }),
    );
    assert!(wif["what_if"]["predicted_bands"].is_array());

    let sens = client.call_tool(
        "xo_sensitivity",
        json!({ "project": "test-2way", "state": "S0003", "target_metric": "band_mean_db" }),
    );
    assert!(sens["sensitivity"]["ranked"].is_array());

    let zest = client.call_tool(
        "xo_impedance_estimate",
        json!({ "project": "test-2way", "side": "left", "way": "woofer" }),
    );
    assert!(zest["estimate"]["model"]["re_ohm"].as_f64().unwrap() > 1.0);

    let rep = client.call_tool(
        "xo_report",
        json!({ "project": "test-2way", "side": "left", "state": "S0003" }),
    );
    assert!(Path::new(rep["report"]["markdown_path"].as_str().unwrap()).is_file());

    let pfir = client.call_tool("xo_pair_fir", json!({ "project": "test-2way", "left_state": "S0003", "right_state": right_state, "taps": 4096 }));
    assert!(pfir["fir"]["id"].as_str().unwrap().starts_with('F'));

    // 10. Prompt `crossover_iteration_step`
    let prompt_resp = client.rpc(
        "prompts/get",
        json!({ "name": "crossover_iteration_step", "arguments": { "project": "test-2way", "side": "left" } }),
    );
    let ptext = prompt_resp["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(ptext.contains("Test 2-Way Monitor") && ptext.contains("xo_iteration_verdict"));

    // 11. Error shapes (`isError: true`) for invalid inputs (including R1 F-4 & F-9 guards)
    for (tool, bad_args) in [
        (
            "xo_measurement_curves",
            json!({ "project": "test-2way", "measurement": m_sum1, "points": 999 }),
        ),
        (
            "xo_state_get",
            json!({ "project": "test-2way", "state": "S9999" }),
        ),
        ("xo_project_status", json!({ "project": "does-not-exist" })),
        (
            "xo_measurement_capture",
            json!({
                "project": "test-2way", "side": "left", "kind": "driver_naked",
                "active_ways": ["woofer"], "max_level_dbfs": 0.0, "plan_only": true
            }),
        ),
        (
            "xo_measurement_capture",
            json!({
                "project": "test-2way", "side": "left", "kind": "driver_naked",
                "active_ways": ["woofer", "tweeter"], "plan_only": true
            }),
        ),
        (
            "xo_measurement_capture",
            json!({
                "project": "test-2way", "side": "left", "kind": "driver_naked",
                "active_ways": ["woofer"], "position": "NO_SUCH_POS", "plan_only": true
            }),
        ),
        (
            "xo_state_create",
            json!({
                "project": "test-2way", "side": "left", "title": "accidental noop"
            }),
        ),
    ] {
        let err_resp = client.rpc("tools/call", json!({ "name": tool, "arguments": bad_args }));
        assert_eq!(
            err_resp["result"]["isError"], true,
            "expected isError=true for {tool}"
        );
    }

    // Valid plan_only tweeter naked capture reports D11 800 Hz clamp preview
    let plan_tw = client.call_tool(
        "xo_measurement_capture",
        json!({
            "project": "test-2way", "side": "left", "kind": "driver_naked",
            "active_ways": ["tweeter"], "start_hz": 20.0, "plan_only": true
        }),
    );
    assert_eq!(plan_tw["effective_start_hz"], 800.0);
    assert_eq!(plan_tw["tweeter_floor_clamped"], true);

    drop(client);
    let status = child.wait().unwrap();
    assert!(status.success());

    // 12. CLI parity spot-checks (`status`, `plan`, `suggest`, `schema measurement`, `state get`)
    for args in [
        vec![
            "xo",
            "status",
            "--project",
            "test-2way",
            "--xo-root",
            repo_dir.to_str().unwrap(),
            "--json",
        ],
        vec![
            "xo",
            "plan",
            "--project",
            "test-2way",
            "--xo-root",
            repo_dir.to_str().unwrap(),
            "--side",
            "left",
            "--json",
        ],
        vec![
            "xo",
            "suggest",
            "--project",
            "test-2way",
            "--xo-root",
            repo_dir.to_str().unwrap(),
            "--side",
            "left",
            "--json",
        ],
        vec![
            "xo",
            "state",
            "get",
            "--project",
            "test-2way",
            "--xo-root",
            repo_dir.to_str().unwrap(),
            "S0003",
            "--json",
        ],
        vec!["xo", "schema", "measurement"],
    ] {
        let out = Command::new(bin_path()).args(&args).output().unwrap();
        assert!(
            out.status.success(),
            "CLI {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: Value =
            serde_json::from_slice(&out.stdout).expect("valid JSON output from CLI");
        assert!(parsed.is_object());
    }

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn r8_mcp_compact_summary_first_schemas_strict_parsing_and_error_contracts() {
    let mut tmp = PathBuf::from(std::env::temp_dir());
    tmp.push(format!("roomfir_xo_mcp_r8_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let repo_dir = tmp.join("xo_projects");

    let mut child = Command::new(bin_path())
        .args(["mcp", "--xo-root", repo_dir.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn roomfir mcp --xo-root");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut next_id = 1u64;
    let mut rpc = |method: &str, params: Value| -> Value {
        let id = next_id;
        next_id += 1;
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(stdin, "{}", serde_json::to_string(&req).unwrap()).unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        assert!(stdout.read_line(&mut line).unwrap() > 0);
        let resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], id);
        resp
    };

    // F-20: initialize.instructions covers xo_* + playbook, and playbook covers X9-X12
    let init = rpc("initialize", json!({ "protocolVersion": "2024-11-05" }));
    let instr = init["result"]["instructions"].as_str().unwrap();
    assert!(
        instr.contains("xo_*"),
        "F-20: initialize.instructions should mention xo_*"
    );
    assert!(
        instr.contains("roomfir://xo/playbook"),
        "F-20: initialize.instructions should mention xo playbook"
    );

    let pb = rpc("resources/read", json!({ "uri": "roomfir://xo/playbook" }));
    let pb_text = pb["result"]["contents"][0]["text"].as_str().unwrap();
    for tool_name in [
        "xo_measurement_capture",
        "xo_what_if",
        "xo_simulate",
        "xo_report",
        "xo_pair_fir",
    ] {
        assert!(
            pb_text.contains(tool_name),
            "F-20: playbook missing {tool_name}"
        );
    }

    // F-10 & F-12: tools/list exposes typed ChangeOp / ImportMappingItem schemas and missing properties
    let tools_resp = rpc("tools/list", json!({}));
    let tools = tools_resp["result"]["tools"].as_array().unwrap();
    let find_tool = |name: &str| {
        tools
            .iter()
            .find(|t| t["name"].as_str() == Some(name))
            .unwrap_or_else(|| panic!("missing tool {name}"))
    };
    let st_create = find_tool("xo_state_create");
    assert!(st_create["inputSchema"]["properties"]["allow_noop"].is_object());
    assert!(
        st_create["inputSchema"]["properties"]["ops"]["items"]["properties"]["op"]["enum"]
            .is_array()
    );

    let what_if = find_tool("xo_what_if");
    assert!(what_if["inputSchema"]["properties"]["state"].is_object());
    assert!(
        what_if["inputSchema"]["properties"]["ops"]["items"]["properties"]["op"]["enum"].is_array()
    );

    let meas_imp = find_tool("xo_measurement_import");
    assert!(
        meas_imp["inputSchema"]["properties"]["mappings"]["items"]["properties"]["kind"]["enum"]
            .is_array()
    );
    assert!(
        meas_imp["inputSchema"]["properties"]["mappings"]["items"]["properties"]["repeat_of"]
            .is_object()
    );

    let meas_cap = find_tool("xo_measurement_capture");
    assert!(meas_cap["inputSchema"]["properties"]["kind"]["enum"].is_array());
    assert!(meas_cap["inputSchema"]["properties"]["playback_gain_db"].is_object());
    assert!(meas_cap["inputSchema"]["properties"]["repeat_of"].is_object());

    // Create a minimal project to exercise tool payloads & strict errors
    let init_proj = rpc(
        "tools/call",
        json!({
            "name": "xo_project_init",
            "arguments": { "slug": "r8-proj", "name": "R8 Test", "ways": ["woofer", "tweeter"], "xo_hz": 2200.0 }
        }),
    );
    assert_eq!(init_proj["result"]["isError"], false);
    // F-11: compact JSON with `"summary"` first
    let raw_text = init_proj["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        !raw_text.contains('\n'),
        "F-11: tool payload should be compact JSON"
    );
    assert!(
        raw_text.starts_with(r#"{"summary":"#),
        "F-11: tool payload must start with {{\"summary\":, got: {}",
        &raw_text[..raw_text.len().min(60)]
    );

    // F-17: xo_state_validate on malformed YAML returns structured valid:false (isError=false)
    let bad_yaml_val = rpc(
        "tools/call",
        json!({
            "name": "xo_state_validate",
            "arguments": { "project": "r8-proj", "yaml": ":::not valid yaml[[[" }
        }),
    );
    assert_eq!(
        bad_yaml_val["result"]["isError"], false,
        "F-17: parse error must be structured validation result"
    );
    let bad_yaml_json: Value = serde_json::from_str(
        bad_yaml_val["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(bad_yaml_json["validation"]["valid"], false);
    assert_eq!(
        bad_yaml_json["validation"]["errors"][0]["code"],
        "yaml_parse_error"
    );

    // F-17: prompts/get crossover_iteration_step on unknown project returns JSON-RPC -32602
    let bad_prompt = rpc(
        "prompts/get",
        json!({ "name": "crossover_iteration_step", "arguments": { "project": "no-such-project", "side": "left" } }),
    );
    assert_eq!(
        bad_prompt["error"]["code"], -32602,
        "F-17: unknown project prompt must return -32602"
    );

    // F-13 & F2-15: strict parameter validation rejects wrong-typed args with SPECIFIC param error text
    for (tool, args, expected_substr) in [
        (
            "xo_pair_match",
            json!({ "project": "r8-proj", "position": 5 }),
            "must be a string",
        ),
        (
            "xo_measurement_curves",
            json!({ "project": "r8-proj", "measurement": "M0001", "range_hz": [100.0, 200.0, 300.0] }),
            "range_hz",
        ),
        (
            "xo_pair_fir",
            json!({ "project": "r8-proj", "band_hz": "not-a-pair" }),
            "band_hz",
        ),
        (
            "xo_sensitivity",
            json!({ "project": "r8-proj", "state": "S0001", "band": 123 }),
            "must be a string",
        ),
        (
            "xo_state_mirror",
            json!({ "project": "r8-proj", "from": "S0001", "to_side": "" }),
            "empty string",
        ),
    ] {
        let resp = rpc("tools/call", json!({ "name": tool, "arguments": args }));
        assert_eq!(
            resp["result"]["isError"], true,
            "F-13: expected isError=true for {tool} with invalid args {args}, got {resp}"
        );
        let err_txt = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            err_txt.to_ascii_lowercase().contains(expected_substr),
            "F2-15: error for {tool} must cite '{expected_substr}', got: {err_txt}"
        );
    }

    // A2-1 & F2-2: Verify MCP JSON schemas match real Rust serde types (no stale `polarity`, `free_air`, lowercase `r`)
    let op_props = &st_create["inputSchema"]["properties"]["ops"]["items"]["properties"];
    assert!(
        op_props.get("polarity").is_none(),
        "A2-1: ChangeOp::SetPolarity uses `to`, not `polarity`"
    );
    for req_key in ["part", "key", "alignment_intent", "spec", "to"] {
        assert!(
            op_props.get(req_key).is_some(),
            "A2-1: ChangeOp schema missing '{req_key}'"
        );
    }
    let imp_props = &meas_imp["inputSchema"]["properties"]["mappings"]["items"]["properties"];
    assert_eq!(
        imp_props["mounting"]["enum"],
        json!(["in_cabinet", "baffle", "bench"])
    );
    assert_eq!(
        imp_props["inactive_handling"]["enum"],
        json!(["disconnected", "shorted"])
    );
    assert!(imp_props["probe"]["properties"].get("R").is_some());
    assert!(imp_props["probe"]["properties"].get("r").is_none());

    let cap_props = &meas_cap["inputSchema"]["properties"];
    assert_eq!(
        cap_props["mounting"]["enum"],
        json!(["in_cabinet", "baffle", "bench"])
    );
    assert!(cap_props["probe"]["properties"].get("R").is_some());

    // F2-7: Conflicting (side="left", state="S0002" [right]) must return explicit side-conflict error
    let side_conflict = rpc(
        "tools/call",
        json!({
            "name": "xo_crossover_evaluate",
            "arguments": { "project": "r8-proj", "side": "left", "state": "S0002" }
        }),
    );
    assert_eq!(side_conflict["result"]["isError"], true);
    let sc_txt = side_conflict["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        sc_txt.contains("side conflict"),
        "F2-7: expected explicit side conflict error, got: {sc_txt}"
    );

    // F2-12: Unknown field in ImportMappingItem is rejected by deny_unknown_fields
    let bad_imp = rpc(
        "tools/call",
        json!({
            "name": "xo_measurement_import",
            "arguments": {
                "project": "r8-proj",
                "path": "dummy.frd",
                "mappings": [{
                    "side": "left",
                    "kind": "summed",
                    "active_ways": ["woofer", "tweeter"],
                    "position": "P1",
                    "bogus_typo_field": 123
                }]
            }
        }),
    );
    assert_eq!(bad_imp["result"]["isError"], true);
    let bi_txt = bad_imp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        bi_txt.contains("unknown field"),
        "F2-12: ImportMappingItem must reject unknown field, got: {bi_txt}"
    );

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
    let _ = fs::remove_dir_all(&tmp);
}
