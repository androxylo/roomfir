# roomfir

Measurement-driven room-correction FIR filter generator in Rust, built to pair directly with [`audiophile_player`](https://github.com/androxylo/audiophile_player).

## Features
- **Native REW `.mdat` parser in pure Rust** (plus mono IR `.wav` and REW FR `.txt` fallbacks) — extracts impulse responses, harmonic distortion (`H2`–`H9` / THD), embedded calibration state (`CalibrationState` double-cal guard), and timing-reference metadata directly.
- **Measurement-driven adaptive target curve:** flat mids and treble, **+3 dB psychoacoustic bass shelf** (with headroom-saving `prefer_cuts` anchoring), **asymmetric sub-100 Hz omnidirectional bass targets** (independent per-channel LF capability + smooth power-sum compensation below 100 Hz where bass is non-directional, while keeping stereo targets matched `>= 100 Hz`), automatic **bass resonance** anti-boom attenuation, and **CSD decay + perceptually weighted harmonic distortion** penalties + boost locks.
- **Minimum-phase Kirkeby inversion** with C3 boost/cut caps, natural LF `−6 dB` rolloff guard, C4 non-minimum-phase & position-dependent null guard, and C6 L/R level matching + conditional `8fS` integer-sample delay folding.
- **Independent direct `352,800 Hz` and `384,000 Hz` (`8fS`) synthesis** using `ap-dsp`'s audited cepstrum, exact ultrasonic flatness above the measurement band (C7), and exact realized `G_c` / `L1` parity with `ap-dsp`.
- **Suite room-profile bundle (`ap.room_profile/1`):** exports `profile.yaml`, `ir_352800.f64.wav`, `ir_384000.f64.wav`, `curve.csv`, `peak_expansion.csv` (31-band transient peak-expansion stress contract), `report.md`, and REW-importable `rew/*.txt` overlays.
- **Headless CLI (`--json`) & MCP stdio server (`roomfir mcp`)** so AI assistants can inspect measurements, design filters, verify WAVs, and run closed-loop acoustic self-verification directly.
- **Closed-loop acoustic self-verification (`roomfir verify-acoustic`):** plays calibrated Farina Exponential Sine Sweeps (`L`, `R`, `Both` × `Bypass`, `FilterActive`) through `audiophile_player`'s `ap-output-win` WASAPI Exclusive sink, captures via `ap-capture` (UMIK-1), applies dual `0°`/`90°` mic calibration in the IR domain, evaluates **T1–T9** + real **C8**, acoustic **C5/C6**, ETC reflections, optional shoebox `[geometry]` comparison, and aggregate **C9**, and atomically publishes `verify_report.{json,md}` + REW overlays.

## Quick Start

`roomfir` expects [`audiophile_player`](https://github.com/androxylo/audiophile_player) checked out as a sibling directory (`../audiophile_player`) during local development so it reuses `ap-core`, `ap-dsp`, `ap-output-win`, `ap-capture`, and `ap-verify` with zero audio I/O or DSP duplication.

```bash
# Build and test
cargo test --workspace

# Inspect a REW .mdat file (or L/R mono IR WAVs) with optional 0° / 90° mic calibration
cargo run --release -- inspect path/to/rs225_2.mdat

# Design paired 352.8 kHz and 384 kHz filters into ./filters (stable ir_352800.f64.wav / ir_384000.f64.wav)
cargo run --release -- design path/to/rs225_2.mdat

# Verify a generated stereo FIR WAV through ap-dsp's UPOLS engine
cargo run --release -- verify ./filters/ir_384000.f64.wav

# Run offline simulated closed-loop acoustic self-verification (no hardware playback)
cargo run --release -- verify-acoustic --profile ./filters --simulate-seed --json

# Run live closed-loop acoustic self-verification (requires --confirm-playback before seizing DAC)
cargo run --release -- verify-acoustic --profile ./filters --cal-vertical path/to/umik_90deg.txt --confirm-playback

# Generate a customizable TOML config (includes [calibration], [verify], and optional [geometry])
cargo run --release -- config-init --out roomfir.toml
```

### Microphone Calibration Config (`[calibration]`)

Sample UMIK-1 `0°` direct and `90°` vertical calibration files live in `samples/calibration/umik1/` (`7211809.txt` and `7211809_90deg.txt`) and are pre-wired in `roomfir.example.toml`:

```toml
[calibration]
direct_path = "samples/calibration/umik1/7211809.txt"
vertical_path = "samples/calibration/umik1/7211809_90deg.txt"
default_mic_angle_deg = 90.0
```

Relative paths are resolved against the TOML file's parent directory and are automatically honored by `inspect`, `design`, and `verify-acoustic` (with double-calibration guarding on REW `.mdat` files that already embed calibration). CLI flags `--cal-direct` / `--cal-vertical` override config paths per run.

`inspect`, `design`, `verify`, and `verify-acoustic` accept `--json` for machine-readable headless output. `design` stages and validates C1–C7 before atomically replacing live files (exiting with code `3` without overwriting live filters on criteria failure unless `--allow-fail` is passed); `--out` defaults to `./filters` in the current working directory. `verify-acoustic` exits `0` on `C9` PASS and `3` on failure.

### Pairing with `audiophile_player`

Because `roomfir design` writes the latest `f64` filters atomically to the same filenames (`ir_352800.f64.wav` and `ir_384000.f64.wav`) in `--out` (run from your `roomfir` directory or pass `--out c:\Users\andro\work\roomfir\filters`), point `%APPDATA%\audiophile-player\config.toml` at your `roomfir\filters` folder once and every passing rebuild is picked up automatically:

```toml
[convolution]
enabled = true
dir = 'c:\Users\andro\work\roomfir\filters'
file_352800 = 'c:\Users\andro\work\roomfir\filters\ir_352800.f64.wav'
file_384000 = 'c:\Users\andro\work\roomfir\filters\ir_384000.f64.wav'
```

## Passive Crossover Development (`roomfir xo`)

`roomfir` includes an AI-assisted, MCP-first passive crossover development engine with immutable per-side circuit states, REW `.mdat`/`.wav`/`.txt`/`.frd`/`.zma` import, live WASAPI/UMIK capture with a hardcoded 800 Hz tweeter protection floor, reverse-polarity null analysis without a timing reference, parametric driver impedance estimation, ABCD/MNA simulation + what-if prediction, and Markdown/SVG reporting.

### Quickstart (CLI)

```powershell
# 1. Initialize a dedicated crossover projects repository (kept separate from the roomfir code repo)
roomfir xo repo-init C:\path\to\xo-projects --lfs preferred

# 2. Create a 2-way crossover project with left/right baselines (S0001 left, S0002 right)
roomfir xo init my-2way --xo-root C:\path\to\xo-projects --ways woofer,tweeter --xo-hz 2200

# 3. Start a bench session & inspect the deterministic measurement plan (with wiring & D11 safety notes)
roomfir xo session-start --project my-2way --xo-root C:\path\to\xo-projects --side left --position P1
roomfir xo plan --project my-2way --xo-root C:\path\to\xo-projects --side left

# 4. Import REW sweeps (or capture live via `roomfir xo capture --confirm-playback`), evaluate & simulate
roomfir xo import --project my-2way --xo-root C:\path\to\xo-projects session.mdat --mappings-json "[...]"
roomfir xo null --project my-2way --xo-root C:\path\to\xo-projects M0002
roomfir xo simulate --project my-2way --xo-root C:\path\to\xo-projects --state S0001
roomfir xo report --project my-2way --xo-root C:\path\to\xo-projects --side left
```

See the runnable example project in [samples/xo/example_2way.xoproj](samples/xo/example_2way.xoproj) and MCP resources `roomfir://xo/language-reference`, `roomfir://xo/playbook`, and `roomfir://xo/schema/{project,state,measurement}`.

## MCP Server Setup (`roomfir mcp`)

`roomfir mcp` speaks newline-delimited JSON-RPC 2.0 over stdio and exposes the complete room-correction toolkit (13 tools) plus the passive crossover development suite (`xo_*` tools, `roomfir://xo/*` resources, and the `crossover_iteration_step` prompt).

Build the release binary (`cargo build --release`) and add it to your MCP client configuration (optionally passing `--xo-root` for crossover projects):

```json
{
  "mcpServers": {
    "roomfir": {
      "command": "/path/to/roomfir/target/release/roomfir",
      "args": ["mcp", "--xo-root", "/path/to/xo-projects"]
    }
  }
}
```

## Community & Discussion

Join the ongoing audiophile forum threads covering both **roomfir** and **[Audiophile Player](https://github.com/androxylo/audiophile_player)** (room measurements, FIR filters, listening impressions, and Q&A):

- **Super Best Audio Friends (SBAF):** [Opensource Audiophile Player](https://www.superbestaudiofriends.org/index.php?threads/opensource-audiophile-player.15837/)
- **Head-Fi:** [Free Audiophile Player — Headless Windows WDM-KS Player, Pure f64 8fS, Up to 4M Taps, UPnP](https://www.head-fi.org/threads/free-audiophile-player-%E2%80%94-headless-windows-wdm-ks-player-pure-f64-8fs-up-to-4m-taps-upnp.982084/)

## License

GPL-3.0-or-later (see [LICENSE](LICENSE)).
