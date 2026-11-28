// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

mod commands;
mod mcp;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use roomfir_core::WavOutputFormat;
use roomfir_core::config::TargetAnchorMode;

use crate::commands::{
    DesignArgs, format_design_human, format_inspect_human, format_verify_human, run_config_init,
    run_design, run_inspect, run_verify,
};

#[derive(Debug, Parser)]
#[command(
    name = "roomfir",
    version,
    about = "Measurement-driven room-correction FIR filter generator for 352.8/384 kHz convolution"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliWavFormat {
    F64,
    F32,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliAnchorMode {
    PreferCuts,
    Midband,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Inspect REW measurements (.mdat / WAV / FR .txt) and report detected resonances, decays, and harmonics.
    Inspect {
        /// One or more input measurement files (.mdat, mono IR .wav, or FR .txt).
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        /// Optional TOML configuration file.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Optional external microphone calibration .txt file (guarded against double-application).
        #[arg(long)]
        cal: Option<PathBuf>,
        /// Force applying --cal even if embedded/unknown calibration state is present.
        #[arg(long)]
        force_cal: bool,
        /// Mark mono WAV inputs as having a shared acoustic/loopback timing reference.
        #[arg(long)]
        timing_ref: bool,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Design paired 352.8 kHz and 384 kHz stereo FIR filters and export an ap.room_profile/1 folder.
    Design {
        /// One or more input measurement files (.mdat, mono IR .wav, or FR .txt).
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        /// Output directory for the ap.room_profile/1 folder (defaults to ./filters so latest filters keep stable names).
        #[arg(short, long, default_value = "filters")]
        out: PathBuf,
        /// Optional TOML configuration file.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Optional external microphone calibration .txt file.
        #[arg(long)]
        cal: Option<PathBuf>,
        /// Force applying --cal even if embedded/unknown calibration state is present.
        #[arg(long)]
        force_cal: bool,
        /// Mark mono WAV inputs as having a shared acoustic/loopback timing reference.
        #[arg(long)]
        timing_ref: bool,
        /// Output IEEE float WAV precision (f64 default, or f32).
        #[arg(long, value_enum, default_value_t = CliWavFormat::F64)]
        format: CliWavFormat,
        /// Override FIR tap count at 8fS (power of two in [16384, 1048576]).
        #[arg(long)]
        taps: Option<usize>,
        /// Override maximum positive boost cap in dB (C3).
        #[arg(long)]
        max_boost: Option<f64>,
        /// Override psychoacoustic bass bump in dB.
        #[arg(long)]
        bass_bump: Option<f64>,
        /// Override target level anchor mode (prefer-cuts or midband).
        #[arg(long, value_enum)]
        anchor: Option<CliAnchorMode>,
        /// Explicit L/R delay override in microseconds (>0 delays Left, <0 delays Right).
        #[arg(long)]
        delay_us: Option<f64>,
        /// Publish filters even if one or more C1-C7 criteria fail (default: refuse to overwrite live filters and exit 3).
        #[arg(long)]
        allow_fail: bool,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Verify a stereo FIR WAV filter using audiophile_player's UPOLS engine and peak-expansion check.
    Verify {
        /// Path to the stereo FIR WAV file to verify.
        wav: PathBuf,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Print or write the default validated TOML configuration file.
    ConfigInit {
        /// Optional output path (prints to stdout when omitted).
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Overwrite existing config file when --out already exists.
        #[arg(long)]
        force: bool,
    },
    /// Run the JSON-RPC 2.0 MCP stdio server so an AI assistant can execute roomfir directly.
    Mcp,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(cli: Cli) -> Result<ExitCode, String> {
    match cli.command {
        Commands::Inspect {
            inputs,
            config,
            cal,
            force_cal,
            timing_ref,
            json,
        } => {
            let out = run_inspect(
                &inputs,
                config.as_deref(),
                cal.as_deref(),
                force_cal,
                timing_ref,
            )?;
            if json {
                let s = serde_json::to_string_pretty(&out)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", format_inspect_human(&out));
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Design {
            inputs,
            out,
            config,
            cal,
            force_cal,
            timing_ref,
            format,
            taps,
            max_boost,
            bass_bump,
            anchor,
            delay_us,
            allow_fail,
            json,
        } => {
            let wav_format = match format {
                CliWavFormat::F64 => WavOutputFormat::Float64,
                CliWavFormat::F32 => WavOutputFormat::Float32,
            };
            let anchor_mode = anchor.map(|a| match a {
                CliAnchorMode::PreferCuts => TargetAnchorMode::PreferCuts,
                CliAnchorMode::Midband => TargetAnchorMode::Midband,
            });
            let res = run_design(&DesignArgs {
                inputs,
                out_dir: out,
                config_path: config,
                cal_path: cal,
                force_cal,
                wav_used_timing_ref: timing_ref,
                wav_format,
                taps,
                max_boost_db: max_boost,
                bass_bump_db: bass_bump,
                anchor_mode,
                override_lr_delay_us: delay_us,
                allow_fail,
                guard_existing_dir: false,
            })?;
            if json {
                let s = serde_json::to_string_pretty(&res)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", format_design_human(&res));
            }
            if res.manifest.criteria.all_passed || allow_fail {
                Ok(ExitCode::SUCCESS)
            } else {
                // Distinct exit code 3 on criteria failure without publishing (RC9).
                Ok(ExitCode::from(3))
            }
        }
        Commands::Verify { wav, json } => {
            let rep = run_verify(&wav)?;
            if json {
                let s = serde_json::to_string_pretty(&rep)
                    .map_err(|e| format!("JSON serialize failed: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", format_verify_human(&rep));
            }
            if rep.upols_impulse_ok
                && rep.rate_supported_8fs
                && rep.gc_parity_err_db < 1e-6
                && rep.profile_parity_ok != Some(false)
            {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::FAILURE)
            }
        }
        Commands::ConfigInit { out, force } => {
            let text = run_config_init(out.as_deref(), force)?;
            if out.is_none() {
                print!("{text}");
            } else {
                println!("wrote default config to {}", out.unwrap().display());
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Mcp => {
            mcp::run_stdio_server()?;
            Ok(ExitCode::SUCCESS)
        }
    }
}
