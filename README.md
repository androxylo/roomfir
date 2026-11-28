# roomfir

Measurement-driven room-correction FIR filter generator in Rust, built to pair directly with [`audiophile_player`](https://github.com/androxylo/audiophile_player).

## Features
- **Native REW `.mdat` parser in pure Rust** (plus mono IR `.wav` and REW FR `.txt` fallbacks) — extracts impulse responses, harmonic distortion (`H2`–`H9` / THD), embedded calibration state (`CalibrationState` double-cal guard), and timing-reference metadata directly.
- **Measurement-driven adaptive target curve:** flat mids and treble, **+3 dB psychoacoustic bass shelf** (with headroom-saving `prefer_cuts` anchoring), automatic **bass resonance** anti-boom attenuation, and **CSD decay + perceptually weighted harmonic distortion** penalties + boost locks.
- **Minimum-phase Kirkeby inversion** with C3 boost/cut caps, natural LF `−6 dB` rolloff guard, C4 non-minimum-phase & position-dependent null guard, and C6 L/R level matching + conditional `8fS` integer-sample delay folding.
- **Independent direct `352,800 Hz` and `384,000 Hz` (`8fS`) synthesis** using `ap-dsp`'s audited cepstrum, exact ultrasonic flatness above the measurement band (C7), and exact realized `G_c` / `L1` parity with `ap-dsp`.
- **Suite room-profile bundle (`ap.room_profile/1`):** exports `profile.yaml`, `ir_352800.f64.wav`, `ir_384000.f64.wav`, `curve.csv`, `peak_expansion.csv` (31-band transient peak-expansion stress contract), `report.md`, and REW-importable `rew/*.txt` overlays.
- **Headless CLI (`--json`) & MCP stdio server (`roomfir mcp`)** so AI assistants can inspect measurements, design filters, and verify outputs directly.

## Quick Start

`roomfir` expects [`audiophile_player`](https://github.com/androxylo/audiophile_player) checked out as a sibling directory (`../audiophile_player`) during local development so it reuses `ap-core`, `ap-dsp`, and `ap-verify` with zero DSP duplication.

```bash
# Build and test
cargo test --workspace

# Inspect a REW .mdat file (or L/R mono IR WAVs)
cargo run --release -- inspect path/to/rs225_2.mdat

# Design paired 352.8 kHz and 384 kHz filters into ./filters (stable ir_352800.f64.wav / ir_384000.f64.wav)
cargo run --release -- design path/to/rs225_2.mdat

# Verify a generated stereo FIR WAV through ap-dsp's UPOLS engine
cargo run --release -- verify ./filters/ir_384000.f64.wav

# Generate a customizable TOML config
cargo run --release -- config-init --out roomfir.toml
```

`inspect`, `design`, and `verify` accept `--json` for machine-readable headless output. `design` stages and validates C1–C7 before atomically replacing live files (exiting with code `3` without overwriting live filters on criteria failure unless `--allow-fail` is passed); `--out` defaults to `./filters` in the current working directory.

### Pairing with `audiophile_player`

Because `roomfir design` writes the latest `f64` filters atomically to the same filenames (`ir_352800.f64.wav` and `ir_384000.f64.wav`) in `--out` (run from your `roomfir` directory or pass `--out c:\Users\andro\work\roomfir\filters`), point `%APPDATA%\audiophile-player\config.toml` at your `roomfir\filters` folder once and every passing rebuild is picked up automatically:

```toml
[convolution]
enabled = true
dir = 'c:\Users\andro\work\roomfir\filters'
file_352800 = 'c:\Users\andro\work\roomfir\filters\ir_352800.f64.wav'
file_384000 = 'c:\Users\andro\work\roomfir\filters\ir_384000.f64.wav'
```

## MCP Server Setup (`roomfir mcp`)

`roomfir mcp` speaks newline-delimited JSON-RPC 2.0 over stdio and exposes four tools:
- `inspect_measurements`
- `design_filters`
- `verify_filter`
- `default_config`

Build the release binary (`cargo build --release`) and add it to your MCP client configuration:

```json
{
  "mcpServers": {
    "roomfir": {
      "command": "/path/to/roomfir/target/release/roomfir",
      "args": ["mcp"]
    }
  }
}
```

## License

GPL-3.0-or-later (see [LICENSE](LICENSE)).
