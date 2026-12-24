# Architecture

roomfir is a Cargo workspace (version 0.2.1, edition 2024, Rust 1.88 or newer, GPL-3.0-or-later) with two crates. The CLI and the MCP server are thin front ends over the same core library, so every capability is available both as a command and as an MCP tool.

```
roomfir/
  Cargo.toml                workspace
  crates/
    roomfir-core/           library: all analysis, design, IO and crossover logic
    roomfir/            binary `roomfir`: CLI and MCP server
```

## roomfir-core

| Module | Responsibility |
|---|---|
| `config` | TOML configuration structs, defaults and validation |
| `io` | REW `.mdat` parsing (`mdat`, `java_ser`), microphone calibration files (`cal`), fallback inputs |
| `analysis` | Smoothing, frequency-dependent windowing (`fdw`), resonance and mode detection, decay, harmonics, phase, reflections, SBIR, spatial averaging |
| `target` | Target curves, including the adaptive target |
| `design` | Time alignment, Kirkeby inversion, null guard, FIR synthesis at 352.8 and 384 kHz, the closed-loop optimizer |
| `measure` | Sweep generation, deconvolution, measurement planning, capture sessions |
| `report` | Criteria C1-C9, acoustic verification, geometry advisor, panel experiments, peak expansion, REW export, room report and SVG charts |
| `xover` | The crossover suite, below |

### `xover` modules

| Area | Modules |
|---|---|
| Schema (YAML types and JSON Schemas) | `schema/` |
| Language | `blocks` (block catalog), `units`, `ops` (change operations), `validate`, `describe` |
| Storage | `repo` (projects repo, marker, hygiene, sync), `store` (projects, states, measurements, journal), `provenance` |
| Measurements | `ingest` (import), `capture` (live capture), `bands`, `digest` (digests and curves) |
| Evaluation | `null_test`, `timing_fit`, `crossover` (crossover evaluation), `compare` (comparison and verdict), `problems` (problems ledger), `plan` (measurement plan and next-step suggestions), `session` |
| Pair matching | `pair`, `pair_fir` |
| Electrical model | `simulate` (MNA/ABCD simulator), `impedance_fit` (Huber-LM driver impedance fit) |
| Output | `report` |

## roomfir

| File | Content |
|---|---|
| `main.rs` | Entry point and top-level clap definitions |
| `commands.rs` | Room-correction commands |
| `xo_commands.rs` | `roomfir xo ...` subcommands |
| `mcp.rs` | MCP server loop, room-correction tools, resources and prompts |
| `mcp_xo.rs` | Crossover tools, resources and prompts |

Command behavior is described in the [CLI reference](cli-reference.md) and tool behavior in the [MCP reference](mcp-reference.md).

## Tests

Integration tests live beside each crate. `roomfir-core/tests` covers IO, analysis, design, synthesis, measurement, criteria, acoustic verification, reports and the geometry advisor. `roomfir/tests` has `cli_tests.rs`, `mcp_tests.rs`, `xo_cli_tests.rs` and `xo_mcp_tests.rs`.

## Cross-repo dependency on audiophile_player

roomfir depends on crates published to crates.io from the [`audiophile_player`](https://github.com/androxylo/audiophile_player) repository (version requirements live in the workspace `Cargo.toml`). To develop both together, put the repositories side by side and enable the local override:

```
parent/
  roomfir/
  audiophile_player/
```

```bash
cp .cargo/config.toml.example .cargo/config.toml   # git-ignored; adds [patch.crates-io] paths
```

Delete `.cargo/config.toml` again before releasing; the release workflow refuses to run with it.

| Crate | Used for |
|---|---|
| `audiophile-player-core` | Shared types, including the `ap.room_profile/2` bundle |
| `audiophile-player-dsp` | The UPOLS partitioned convolver used by `verify` and the optimizer |
| `audiophile-player-output-win` | WASAPI Exclusive playback (Windows) |
| `audiophile-player-capture` | Microphone capture |
| `audiophile-player-verify` | Verification helpers |

The player consumes the `filters/` bundle that `design` and `optimize` write. See [Getting started](getting-started.md) for the pairing steps. Live playback and capture need Windows; analysis, design and the whole crossover suite work offline.
