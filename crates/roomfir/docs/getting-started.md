# Getting started

This page takes you from a clean checkout to a first designed and verified room-correction filter, then shows how to hand the result to `audiophile_player`. Crossover work starts in the [crossover user guide](crossover/user-guide.md).

## Prerequisites

- Rust 1.88 or newer (workspace `rust-version`, edition 2024).
- Nothing else to check out: the `audiophile-player-core`, `audiophile-player-dsp`, `audiophile-player-output-win`, `audiophile-player-capture` and `audiophile-player-verify` crates come from crates.io. See [Architecture](architecture.md#cross-repo-dependency-on-audiophile_player).
- For live sweeps: Windows with a WASAPI Exclusive-capable DAC and a calibrated USB measurement microphone (UMIK-1 class). Everything else (inspect, design, verify, simulated verification, crossover import/simulation/reports) needs no audio hardware.
- A REW `.mdat` file, or a pair of mono impulse-response WAVs (left and right), or REW frequency-response `.txt` exports.

## Install or build

- **Windows 10/11 x64 prebuilt zip (recommended, no compiler):** download [roomfir-win-x64.zip](https://github.com/androxylo/roomfir/releases/latest/download/roomfir-win-x64.zip), unzip, and run `roomfir.exe` (standalone static-CRT build; no VC++ Redistributable required). Other versions are on [GitHub Releases](https://github.com/androxylo/roomfir/releases).
- **Prebuilt via `cargo-binstall` (Windows x64):** `cargo binstall roomfir`.
- **Build from source (crates.io — Windows / macOS / Linux):** `cargo install roomfir --locked` installs the `roomfir` binary into `~/.cargo/bin`.

From a clone:

```bash
cargo build --release
cargo test --workspace
```

The examples below use `cargo run --release --`; with a prebuilt or installed binary, substitute `roomfir`.

## First run

### 1. Inspect

```bash
cargo run --release -- inspect path/to/rs225_2.mdat
```

`inspect` reports per-channel speaker topology (2-way or 3-way), low-frequency resonances, decay ridges, harmonic-distortion peaks, guarded nulls and left/right alignment. Add `--json` for machine-readable output. See [Room correction](room-correction.md#inspect).

### 2. Design

```bash
cargo run --release -- design path/to/rs225_2.mdat
```

This writes a stable-named bundle into `./filters` (change with `--out`): `ir_352800.f64.wav`, `ir_384000.f64.wav`, `profile.yaml`, `curve.csv`, `peak_expansion.csv`, `report.md` and `overlays/*.txt` overlays. The design is staged and checked against criteria C1-C7 before it replaces the live files. If a criterion fails, the live filters are not overwritten and the exit code is `3` unless you pass `--allow-fail`.

### 3. Verify the filter

```bash
cargo run --release -- verify ./filters/ir_384000.f64.wav
```

`verify` loads the stereo FIR through `audiophile-player-dsp`'s UPOLS convolution engine and checks gain parity, L1 norm, active taps, worst 1/3-octave transient peak expansion and a content hash.

### 4. Verify acoustically (no hardware)

```bash
cargo run --release -- verify-acoustic --profile ./filters --simulate-seed --json
```

`--simulate-seed` replays the sweeps against the seed room impulse responses, so you can exercise the whole closed loop offline. The command exits `0` when aggregate criterion C9 passes and `3` otherwise.

### 5. Verify acoustically (live)

```bash
cargo run --release -- verify-acoustic --profile ./filters --cal-vertical path/to/umik_90deg.txt --confirm-playback
```

Live sweeps take over the DAC in WASAPI Exclusive mode, so `--confirm-playback` is mandatory. Read [Safety](room-correction.md#safety) first.

### 6. Create a config file

```bash
cargo run --release -- config-init --out roomfir.toml
```

`config-init` writes the built-in defaults (all sections, serialized). The shipped [`roomfir.example.toml`](../roomfir.example.toml) is a tuned example, not the defaults; see [Configuration](configuration.md).

## Pairing with `audiophile_player`

`roomfir design` replaces `ir_352800.f64.wav` and `ir_384000.f64.wav` atomically and only when the design passes. Run it from your `roomfir` directory (output goes to `./filters`) or pass an absolute `--out`. Then point the player's configuration at that folder once, and every passing rebuild is picked up automatically. On Windows, configure `audiophile_player` via CLI (or edit `%APPDATA%\audiophile-player\config.toml`):

```powershell
audiophile-player config set convolution.enabled true
audiophile-player config set convolution.dir 'C:\path\to\roomfir\filters'
```

```toml
[convolution]
enabled = true
dir = 'C:\path\to\roomfir\filters'
```

Prefer `dir` alone (do **not** pin `file_352800` / `file_384000`) so switching between `--format f64` and `--format f32` always picks the newest rate-matched filter automatically.

The player also supplies the engine used for live acoustic verification (`--through-player` routes sweeps through its full audio pipeline).

## Where next

- Correct a room end to end: [Room correction](room-correction.md).
- Set microphone calibration and tune targets: [Configuration](configuration.md).
- Build a crossover: [Crossover user guide](crossover/user-guide.md).
- Drive roomfir from an AI assistant: [MCP reference](mcp-reference.md).
