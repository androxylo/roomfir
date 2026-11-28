// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

use clap::{Parser, Subcommand};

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

#[derive(Debug, Subcommand)]
enum Commands {
    /// Inspect REW measurements (.mdat / WAV) and report detected resonances, decays, and harmonics.
    Inspect,
    /// Design paired 352.8 kHz and 384 kHz stereo FIR convolution filters.
    Design,
    /// Verify generated FIR WAV filters against measurements and audiophile_player's UPOLS engine.
    Verify,
    /// Run the JSON-RPC 2.0 MCP stdio server so an AI assistant can execute roomfir directly.
    Mcp,
}

fn main() {
    let cli = Cli::parse();
    let rates = roomfir_core::TARGET_RATES_HZ;
    match cli.command {
        Commands::Inspect => eprintln!("roomfir inspect: not yet implemented"),
        Commands::Design => eprintln!(
            "roomfir design (targets {} / {} Hz): not yet implemented",
            rates[0], rates[1]
        ),
        Commands::Verify => eprintln!("roomfir verify: not yet implemented"),
        Commands::Mcp => eprintln!("roomfir mcp: not yet implemented"),
    }
    std::process::exit(2);
}
