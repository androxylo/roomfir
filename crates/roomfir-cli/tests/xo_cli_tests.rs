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
    assert_eq!(schema_json["properties"]["schema"]["const"], "roomfir.xo_state/1");

    let _ = std::fs::remove_dir_all(&dir);
}
