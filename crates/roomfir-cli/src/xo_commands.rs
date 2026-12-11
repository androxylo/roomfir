// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! CLI subcommands for crossover development projects (`roomfir xo ...`).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Subcommand};
use roomfir_core::xover::schema::{xo_project_json_schema, xo_state_json_schema};
use roomfir_core::xover::validate::{ValidationReport, validate_yaml_file};

#[derive(Debug, Args)]
pub struct XoCliArgs {
    #[command(subcommand)]
    pub command: XoCommands,
}

#[derive(Debug, Subcommand)]
pub enum XoCommands {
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
    /// Emit JSON Schema (Draft 2020-12) for `project` or `state`.
    Schema {
        /// Which schema to emit: `state` or `project`.
        #[arg(default_value = "state")]
        kind: String,
    },
}

pub fn dispatch_xo(args: XoCliArgs) -> Result<ExitCode, String> {
    match args.command {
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
        XoCommands::Schema { kind } => {
            let schema = match kind.as_str() {
                "state" => xo_state_json_schema(),
                "project" => xo_project_json_schema(),
                other => {
                    return Err(format!(
                        "unknown schema kind '{other}'; expected 'state' or 'project'"
                    ));
                }
            };
            let s = serde_json::to_string_pretty(&schema)
                .map_err(|e| format!("JSON serialize failed: {e}"))?;
            println!("{s}");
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
