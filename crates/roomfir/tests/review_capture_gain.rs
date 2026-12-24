// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Regression tests for Issue #16 (`RFC-2` / `RF-DOC-1`):
//! `roomfir capture --playback-gain-db` and MCP `capture_room` must enforce the
//! `[-40.0, 0.0]` dB range BEFORE attempting to open any audio device.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

const NONEXISTENT_DAC: &str = "__nonexistent_review_dac__";

fn run_capture(gain: &str, out: &Path) -> (bool, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_roomfir"))
        .args([
            "capture",
            "--confirm-playback",
            "--dac",
            NONEXISTENT_DAC,
            "--playback-gain-db",
            gain,
            "--out",
        ])
        .arg(out)
        .output()
        .expect("spawn roomfir");
    (
        o.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        ),
    )
}

#[test]
fn review_rf_doc1_capture_rejects_invalid_playback_gain_before_device_open() {
    let dir = std::env::temp_dir().join(format!("roomfir_review_gain_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (_ok_neg, msg_neg) = run_capture("-3", &dir);

    for bad in ["20", "0.1", "-45", "NaN", "inf"] {
        let (ok, msg) = run_capture(bad, &dir);
        assert!(!ok, "capture with playback-gain-db={bad} must fail");
        let lower = msg.to_ascii_lowercase();
        assert!(
            lower.contains("playback") && lower.contains("gain") && msg != msg_neg,
            "playback-gain-db={bad} was not rejected by argument validation.\n\
             {bad} output: {msg}\n-3 dB output: {msg_neg}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn review_rf_doc1_mcp_capture_room_schema_and_validation() {
    let dir = std::env::temp_dir().join(format!("roomfir_review_mcp_gain_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    let mut child = Command::new(env!("CARGO_BIN_EXE_roomfir"))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn roomfir mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut send = |v: Value| {
        writeln!(stdin, "{}", serde_json::to_string(&v).unwrap()).unwrap();
        stdin.flush().unwrap();
    };
    let mut recv = || -> Value {
        let mut line = String::new();
        let n = stdout.read_line(&mut line).unwrap();
        assert!(n > 0, "unexpected EOF from MCP server");
        serde_json::from_str(&line).unwrap()
    };

    send(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2024-11-05" }
    }));
    let _ = recv();

    send(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));
    let list_resp = recv();
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    let capture_tool = tools
        .iter()
        .find(|t| t["name"] == "capture_room")
        .expect("capture_room tool must exist");
    let gain_prop = &capture_tool["inputSchema"]["properties"]["playback_gain_db"];
    assert_eq!(gain_prop["minimum"].as_f64(), Some(-40.0));
    assert_eq!(gain_prop["maximum"].as_f64(), Some(0.0));

    send(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "capture_room",
            "arguments": {
                "out_dir": dir.to_string_lossy(),
                "confirm_playback": true,
                "dac_filter": NONEXISTENT_DAC,
                "playback_gain_db": 20.0
            }
        }
    }));
    let call_resp = recv();
    assert_eq!(call_resp["result"]["isError"].as_bool(), Some(true));
    let err_text = call_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        err_text.contains("playback_gain_db"),
        "expected playback_gain_db error, got: {err_text}"
    );

    drop(stdin);
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}
