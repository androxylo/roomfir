# roomfir

Measurement-driven **room-correction FIR filter generator** and **passive loudspeaker crossover design suite** in Rust, built to pair directly with [`audiophile_player`](https://github.com/androxylo/audiophile_player).

## Features

### Room-Correction FIR & Acoustic Verification
- **Native REW `.mdat` parser in pure Rust** (plus mono IR `.wav` and REW FR `.txt` fallbacks) — extracts impulse responses, harmonic distortion (`H2`–`H9` / THD), embedded calibration state (`CalibrationState` double-cal guard), and timing-reference metadata directly.
- **Measurement-driven adaptive target curve:** flat mids and treble, **+3 dB psychoacoustic bass shelf** (with headroom-saving `prefer_cuts` anchoring), **asymmetric sub-100 Hz omnidirectional bass targets** (independent per-channel LF capability + smooth power-sum compensation below 100 Hz where bass is non-directional, while keeping stereo targets matched `>= 100 Hz`), automatic **bass resonance** anti-boom attenuation, and **CSD decay + perceptually weighted harmonic distortion** penalties + boost locks.
- **Minimum-phase Kirkeby inversion** with C3 boost/cut caps, natural LF `−6 dB` rolloff guard, C4 non-minimum-phase & position-dependent null guard, and C6 L/R level matching + conditional `8fS` integer-sample delay folding.
- **Independent direct `352,800 Hz` and `384,000 Hz` (`8fS`) synthesis** using `ap-dsp`'s audited cepstrum, exact ultrasonic flatness above the measurement band (C7), and exact realized `G_c` / `L1` parity with `ap-dsp`.
- **Suite room-profile bundle (`ap.room_profile/1` & `/2`):** exports `profile.yaml`, `ir_352800.f64.wav`, `ir_384000.f64.wav`, `curve.csv`, `peak_expansion.csv` (31-band transient peak-expansion stress contract), `report.md`, and REW-importable `rew/*.txt` overlays.
- **Closed-loop acoustic self-verification (`roomfir verify-acoustic` & `roomfir room-report`):** plays calibrated Farina Exponential Sine Sweeps (`L`, `R`, `Both` × `Bypass`, `FilterActive`) through `audiophile_player`'s `ap-output-win` WASAPI Exclusive sink, captures via `ap-capture` (UMIK-1), applies dual `0°`/`90°` mic calibration in the IR domain, evaluates **T1–T9** + real **C8**, acoustic **C5/C6**, ETC reflections, optional shoebox `[geometry]` comparison, and aggregate **C9**, and atomically publishes `verify_report.{json,md}` + vector SVG charts.

### Passive Loudspeaker Crossover Design (`roomfir xo`)
- **Immutable YAML state tree & path-scoped Git provenance:** per-side versioned circuit states (`S0001`, `S0002`, …) with reversible structured change ops (`set_value`, `add_block`, `replace_block`, `set_polarity`, …), champion/active tracking, abandoned-state guards, content-addressed raw measurement archival, append-only journal, and built-in public-repo hygiene scanning.
- **Calibrated live bench capture with hardcoded tweeter protection (`D11`):** single-channel WASAPI Exclusive + calibrated UMIK-1 sweeps with optional 2-pass crossover-region detail sweep (gated 1/6-oct median-offset rejection + drift-free phase preservation in non-locked mode), `--confirm-playback` gate, driver-keyed `>= 800 Hz` tweeter sweep floor, HP-filter load verification, and thermal dwell cap.
- **Acoustic digest v2, breakup-free timing fit & reverse-polarity null analysis:** works with standard USB microphones without a timing reference (`TimingBasis::None`) or with an acoustic timing chirp; extracts Whittaker-smoothed features, estimates inter-driver acoustic offset `τ` via breakup-free minimum-phase reconstruction, and automatically evaluates reverse-polarity nulls (paired sum or band-edge fallback) with frequency-tolerance and depth checks.
- **MNA electrical/acoustic simulator & pre-solder what-if:** computes per-way transfer functions `|T(f)|`, speaker input impedance `|Z_in(f)|`, EPDR, per-leaf part power dissipation, sensitivity rankings (`d(metric)/d(ln(value))`), parametric driver impedance fitting (`Re`, `Le`, `fs`, `Qms`, `Qes`), and acoustic delta/null-depth what-if predictions before touching a soldering iron.
- **Iteration verdicts, persistent problems ledger & L/R pair-match FIR (`pair-fir`):** structured A/B comparisons with rig/gating/cal comparability guards, repeatability-aware thresholds, persistent problem tracking across states, informational L/R pair decomposition, and bounded in-band `8fS` pair-matching convolution filters.
- **DIYaudio-ready Markdown + vector SVG reports (`roomfir xo report`):** pins the current champion schematic (ASCII ladder + part list) at the top alongside side-scoped summed/null, driver solo, level-normalized lineage progression, electrical transfer, and log-Ω input impedance SVG charts.

### Headless CLI & MCP Server (`roomfir mcp`)
- **Headless CLI (`--json`) & MCP stdio server (`roomfir mcp`)** exposing **52 JSON-RPC 2.0 tools** (13 room-correction tools + 39 `xo_*` passive crossover design tools), plus structured resources and guided prompts so AI assistants can run both room calibration and end-to-end passive crossover development directly.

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

`roomfir` includes an AI-assisted, MCP-first passive crossover development engine covering the full bench loop from raw driver sweeps to a verified stereo pair:

- **Project & State Store (`repo-init`, `repo-sync`, `init`, `state`, `validate`, `note`, `attach`):** keeps crossover projects in a dedicated Git repository separate from the `roomfir` code repo, tracks Left and Right sides independently (`S0001`, `S0002`, …), records structured circuit diffs with exact `dcr`/`esr`/`measured` preservation, and runs path-scoped auto-commits + pre-push hygiene checks.
- **Measurement Capture & Import (`session-start`, `plan`, `capture`, `import`, `digest`, `curves`):** imports REW `.mdat`, mono IR `.wav`, FR `.txt`/`.frd`, and impedance `.zma` files or captures live via WASAPI Exclusive + calibrated UMIK-1 with automatic D11 tweeter protection (`>= 800 Hz` floor, HP filter load check, thermal dwell cap) and 2-pass crossover detail sweeps.
- **Acoustic Evaluation & Optimization (`null`, `xo-eval`, `timing-fit`, `compare`, `verdict`, `problems`, `suggest`):** computes reverse-polarity null depth and offset, acoustic crossover frequency and slopes, breakup-free minimum-phase inter-driver delay `τ`, repeatability-aware A/B verdicts, and a persistent problems ledger.
- **Electrical Simulation & Pre-Solder Prediction (`simulate`, `what-if`, `sensitivity`, `impedance-estimate`):** solves passive ladders and arbitrary MNA netlists for transfer magnitude/phase, `|Z_in(f)|`, EPDR, and per-part power; ranks components by sensitivity; fits parametric driver T/S impedance models; and predicts acoustic delta and null depth before soldering.
- **Reporting & Pair Matching (`report`, `pair-match`, `pair-fir`):** generates side-scoped Markdown reports (`reports/<slug>_<side>_report.md`) with the pinned best schematic at the top and vector SVG charts (summed + null, driver solos, normalized iteration progression, electrical transfer, and log-Ω impedance), plus optional `8fS` pair-match FIR filters for `audiophile_player`.

### Quickstart (CLI)

```powershell
# 1. Initialize a dedicated crossover projects repository (kept separate from the roomfir code repo)
roomfir xo repo-init C:\path\to\xo-projects --lfs preferred

# 2. Create a 2-way crossover project with left/right baselines (S0001 left, S0002 right)
roomfir xo init my-2way --xo-root C:\path\to\xo-projects --ways woofer,tweeter --xo-hz 2200

# 3. Start a bench session & inspect the deterministic measurement plan (with wiring & D11 safety notes)
roomfir xo session-start --project my-2way --xo-root C:\path\to\xo-projects --side left --position P1
roomfir xo plan --project my-2way --xo-root C:\path\to\xo-projects --side left

# 4. Capture live (with D11 tweeter safety & --confirm-playback) or import REW sweeps
roomfir xo capture --project my-2way --xo-root C:\path\to\xo-projects --side left --state S0001 --kind summed --ways woofer,tweeter --position P1 --confirm-playback
# or: roomfir xo import --project my-2way --xo-root C:\path\to\xo-projects session.mdat --mappings-json "[...]"

# 5. Evaluate nulls & crossover alignment, simulate, predict what-if edits & generate report
roomfir xo null --project my-2way --xo-root C:\path\to\xo-projects M0002
roomfir xo xo-eval --project my-2way --xo-root C:\path\to\xo-projects --side left --state S0001 --crossover X1 --position P1
roomfir xo simulate --project my-2way --xo-root C:\path\to\xo-projects --state S0001
roomfir xo sensitivity --project my-2way --xo-root C:\path\to\xo-projects --state S0001
roomfir xo report --project my-2way --xo-root C:\path\to\xo-projects --side left
```

Run `roomfir xo --help` for all 29 crossover CLI subcommands, see the runnable example project in [samples/xo/example_2way.xoproj](samples/xo/example_2way.xoproj) and [samples/xo/README.md](samples/xo/README.md), or read the MCP resources `roomfir://xo/playbook`, `roomfir://xo/language-reference`, and `roomfir://xo/schema/{project,state,measurement}`.

## MCP Server Setup (`roomfir mcp`)

`roomfir mcp` speaks newline-delimited JSON-RPC 2.0 over stdio and exposes **52 tools**:
- **13 room-correction & acoustic verification tools** (`inspect`, `design`, `verify`, `devices`, `capture`, `verify_acoustic`, `optimize`, `room_report`, `plan_measurements`, `panel_experiment_plan`, `panel_experiment_record`, `config_init`, `agent_guide`).
- **39 passive crossover development tools (`xo_*`)** covering project/repo lifecycle, state creation/diff/mirroring/promotion, live capture & REW import, digests/curves, null & crossover evaluation, timing fit, A/B verdicts, problems ledger, MNA simulation/what-if/sensitivity, impedance estimation, pair matching, `pair-fir`, and reporting, plus `roomfir://xo/*` resources and the `crossover_iteration_step` prompt.

Build the release binary (`cargo build --release`) — or download a prebuilt Windows x64 archive from [GitHub Releases](https://github.com/androxylo/roomfir/releases) — and add it to your MCP client configuration (optionally passing `--xo-root` for crossover projects):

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

Join the ongoing audiophile and DIY speaker threads covering **roomfir**, passive crossover design, and **[Audiophile Player](https://github.com/androxylo/audiophile_player)**:

- **DIYaudio (Coaxial Crossover Build with `roomfir xo`):** [TB new line of coax drivers — `roomfir xo` build post](https://www.diyaudio.com/community/threads/tb-new-line-of-coax-drivers.324159/post-8441076)
- **Super Best Audio Friends (SBAF):** [Opensource Audiophile Player](https://www.superbestaudiofriends.org/index.php?threads/opensource-audiophile-player.15837/)
- **Head-Fi:** [Free Audiophile Player — Headless Windows WDM-KS Player, Pure f64 8fS, Up to 4M Taps, UPnP](https://www.head-fi.org/threads/free-audiophile-player-%E2%80%94-headless-windows-wdm-ks-player-pure-f64-8fs-up-to-4m-taps-upnp.982084/)

## License

GPL-3.0-or-later (see [LICENSE](LICENSE)).
