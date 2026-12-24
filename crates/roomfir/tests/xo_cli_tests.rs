// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! CLI integration tests for `roomfir xo ...` commands.

use std::process::Command;

fn roomfir_bin() -> &'static str {
    env!("CARGO_BIN_EXE_roomfir")
}

#[test]
fn cli_xo_validate_json_accepts_valid_state_and_rejects_invalid_state() {
    let dir = std::env::temp_dir().join(format!("roomfir_xo_cli_test_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    let valid_path = dir.join("valid_state.yaml");
    std::fs::write(
        &valid_path,
        r#"
schema: roomfir.xo_state/1
id: S0001
side: left
title: "2-way baseline"
created: "2026-12-11"
kind: passive
ways:
  woofer:
    driver: woofer
    polarity: normal
    network:
      - block: lowpass
        id: LP
        order: 2
        parts:
          L1: { L: 0.82mH, measured: 0.815mH, dcr: 0.28R }
          C1: { C: 6.8uF, measured: 6.75uF }
  tweeter:
    driver: tweeter
    polarity: inverted
    network:
      - block: highpass
        id: HP
        order: 2
        parts:
          C1: { C: 6.8uF, measured: 6.81uF }
          L1: { L: 0.33mH, measured: 0.331mH, dcr: 0.38R }
"#,
    )
    .unwrap();

    let out = Command::new(roomfir_bin())
        .args(["xo", "validate", valid_path.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected exit 0; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["valid"], true);
    assert_eq!(json["errors"].as_array().unwrap().len(), 0);

    let invalid_path = dir.join("invalid_state.yaml");
    std::fs::write(
        &invalid_path,
        r#"
schema: roomfir.xo_state/1
id: S0002
side: left
title: "wrong unit"
created: "2026-12-11"
kind: passive
ways:
  tweeter:
    driver: tweeter
    network:
      - block: highpass
        id: HP
        order: 1
        parts:
          C1: { C: 3.3R }
"#,
    )
    .unwrap();

    let out_bad = Command::new(roomfir_bin())
        .args(["xo", "validate", invalid_path.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert_eq!(out_bad.status.code(), Some(2));
    let bad_json: serde_json::Value = serde_json::from_slice(&out_bad.stdout).unwrap();
    assert_eq!(bad_json["valid"], false);
    assert_eq!(bad_json["errors"][0]["code"], "wrong_unit");
    assert_eq!(
        bad_json["errors"][0]["path"],
        "ways.tweeter.network[0].parts.C1"
    );

    // Schema command emits valid JSON Schema
    let out_schema = Command::new(roomfir_bin())
        .args(["xo", "schema", "state"])
        .output()
        .unwrap();
    assert!(out_schema.status.success());
    let schema_json: serde_json::Value = serde_json::from_slice(&out_schema.stdout).unwrap();
    assert_eq!(
        schema_json["properties"]["schema"]["const"],
        "roomfir.xo_state/1"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_xo_init_state_create_list_and_diff_on_real_folder() {
    let xo_root = std::env::temp_dir().join(format!("roomfir_xo_cli_x3_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&xo_root);
    std::fs::create_dir_all(&xo_root).unwrap();

    // 1. roomfir xo init
    let init_out = Command::new(roomfir_bin())
        .args([
            "xo",
            "init",
            "bench-2way",
            "--xo-root",
            xo_root.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        init_out.status.success(),
        "xo init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let init_json: serde_json::Value = serde_json::from_slice(&init_out.stdout).unwrap();
    assert_eq!(init_json["slug"], "bench-2way");
    assert_eq!(init_json["active_state"]["left"], "S0001");

    // 2. roomfir xo state create
    let create_out = Command::new(roomfir_bin())
        .args([
            "xo",
            "state",
            "create",
            "--project",
            "bench-2way",
            "--xo-root",
            xo_root.to_str().unwrap(),
            "--parent",
            "S0001",
            "--title",
            "Invert tweeter",
            "--ops-json",
            r#"[{"op":"set_polarity","way":"tweeter","to":"inverted"}]"#,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        create_out.status.success(),
        "xo state create failed: {}",
        String::from_utf8_lossy(&create_out.stderr)
    );
    let create_json: serde_json::Value = serde_json::from_slice(&create_out.stdout).unwrap();
    assert_eq!(create_json["value"]["id"], "S0003");

    // 3. roomfir xo state list
    let list_out = Command::new(roomfir_bin())
        .args([
            "xo",
            "state",
            "list",
            "--project",
            "bench-2way",
            "--xo-root",
            xo_root.to_str().unwrap(),
            "--side",
            "left",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(list_out.status.success());
    let list_json: serde_json::Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(list_json.as_array().unwrap().len(), 2);

    // 4. roomfir xo state diff
    let diff_out = Command::new(roomfir_bin())
        .args([
            "xo",
            "state",
            "diff",
            "--project",
            "bench-2way",
            "--xo-root",
            xo_root.to_str().unwrap(),
            "S0001",
            "S0003",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(diff_out.status.success());
    let diff_json: serde_json::Value = serde_json::from_slice(&diff_out.stdout).unwrap();
    assert_eq!(diff_json["ops"][0]["op"], "set_polarity");
    assert_eq!(diff_json["ops"][0]["to"], "inverted");

    let _ = std::fs::remove_dir_all(&xo_root);
}

#[test]
fn r8_cli_capture_options_and_project_defaults() {
    let xo_root = std::env::temp_dir().join(format!("roomfir_xo_cli_r8_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&xo_root);
    std::fs::create_dir_all(&xo_root).unwrap();

    // Init project
    let init_out = Command::new(roomfir_bin())
        .args([
            "xo",
            "init",
            "r8-bench",
            "--xo-root",
            xo_root.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        init_out.status.success(),
        "xo init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );

    // Add a tweeter high-pass filter so S0003 is D11-protected for full-range null_reverse capture
    let hp_out = Command::new(roomfir_bin())
        .args([
            "xo",
            "state",
            "create",
            "--project",
            "r8-bench",
            "--xo-root",
            xo_root.to_str().unwrap(),
            "--parent",
            "S0001",
            "--title",
            "Add tweeter HP",
            "--ops-json",
            r#"[{"op":"add_block","way":"tweeter","block":{"block":"highpass","id":"HP","order":2,"parts":{"C1":{"C":"6.8uF"},"L1":{"L":"0.47mH"}}}}]"#,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        hp_out.status.success(),
        "add HP state failed: {}",
        String::from_utf8_lossy(&hp_out.stderr)
    );

    // F-7: xo capture --kind null_reverse --polarity-override tweeter=inverted --plan-only --json
    let cap_null = Command::new(roomfir_bin())
        .args([
            "xo",
            "capture",
            "--project",
            "r8-bench",
            "--xo-root",
            xo_root.to_str().unwrap(),
            "--side",
            "left",
            "--state",
            "S0003",
            "--kind",
            "null_reverse",
            "--ways",
            "woofer,tweeter",
            "--polarity-override",
            "tweeter=inverted",
            "--crossover",
            "X1",
            "--plan-only",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        cap_null.status.success(),
        "F-7 null_reverse plan_only failed: {}",
        String::from_utf8_lossy(&cap_null.stderr)
    );
    let null_json: serde_json::Value = serde_json::from_slice(&cap_null.stdout).unwrap();
    assert_eq!(null_json["confirm_playback_required"], true);
    assert!(
        null_json["wiring_prompt"]
            .as_str()
            .unwrap()
            .contains("tweeter: soldered Normal -> wire Inverted (flip)"),
        "expected soldered+effective polarity prompt (E2-10/F2-6), got: {}",
        null_json["wiring_prompt"]
    );

    // F-7: xo capture --kind naked_probe --probe-json '{"r":"10R"}' --mounting in_cabinet --plan-only --json
    let cap_probe = Command::new(roomfir_bin())
        .args([
            "xo",
            "capture",
            "--project",
            "r8-bench",
            "--xo-root",
            xo_root.to_str().unwrap(),
            "--side",
            "left",
            "--kind",
            "naked_probe",
            "--ways",
            "woofer",
            "--probe-json",
            r#"{"R":"10R"}"#,
            "--mounting",
            "in_cabinet",
            "--plan-only",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        cap_probe.status.success(),
        "F-7 naked_probe plan_only failed: {}",
        String::from_utf8_lossy(&cap_probe.stderr)
    );
    let probe_json: serde_json::Value = serde_json::from_slice(&cap_probe.stdout).unwrap();
    assert_eq!(probe_json["confirm_playback_required"], true);
    assert!(
        probe_json["wiring_prompt"]
            .as_str()
            .unwrap()
            .contains("woofer")
    );

    // F-8: xo compare rejects mixed Mxxxx and Sxxxx IDs
    let cmp_bad = Command::new(roomfir_bin())
        .args([
            "xo",
            "compare",
            "--project",
            "r8-bench",
            "--xo-root",
            xo_root.to_str().unwrap(),
            "M0001",
            "S0001",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        !cmp_bad.status.success(),
        "F-8: mixed Mxxxx/Sxxxx compare must fail"
    );

    let _ = std::fs::remove_dir_all(&xo_root);
}
