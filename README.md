# roomfir

Measurement-driven **room-correction FIR filter generator** and **passive loudspeaker crossover design suite**, written in Rust. roomfir pairs directly with [`audiophile_player`](https://github.com/androxylo/audiophile_player) and reuses its `audiophile-player-core`, `audiophile-player-dsp`, `audiophile-player-output-win`, `audiophile-player-capture` and `audiophile-player-verify` crates, so there is no duplicated audio I/O or DSP.

## Features

**Room correction** ([guide](docs/room-correction.md))
- Native REW `.mdat` parser (plus mono IR `.wav` and REW FR `.txt` fallbacks) with calibration-state guards.
- Adaptive target curve, minimum-phase Kirkeby inversion, and acceptance criteria C1-C7 checked on the realized filters.
- Independent direct synthesis at 352,800 Hz and 384,000 Hz (`8fS`), exported as an `ap.room_profile` bundle.
- Closed-loop acoustic self-verification (tests T1-T9 plus C8/C9), a recursive optimizer, and a report engine with SVG charts.
- Dual 0-degree / 90-degree microphone calibration, shoebox room geometry, and multi-position measurement planning.

**Passive crossover design** (`roomfir xo`, [guide](docs/crossover/user-guide.md))
- Bench-iteration and audit tool for an existing driver, baseline crossover network, and measurement mic — tells you whether each change helped.
- A separate projects git repo with immutable, versioned per-side circuit states described in YAML.
- Live bench capture with hardcoded tweeter protection (D11) or REW import.
- Acoustic digests, reverse-polarity null tests, timing fit, A/B verdicts, and a persistent problems ledger.
- MNA simulation, pre-solder what-if prediction, driver impedance estimation, and L/R pair-matching FIR.
- Forum-ready Markdown reports with vector SVG charts.

**Headless CLI and MCP server** ([CLI](docs/cli-reference.md), [MCP](docs/mcp-reference.md))
- Every command accepts `--json` where it produces results.
- `roomfir mcp` serves 52 JSON-RPC 2.0 tools (13 room-correction, 39 `xo_*`), 7 resources and 3 prompts over stdio.

## Download (Windows x64)

| Method | Command / link | Notes |
|---|---|---|
| **Windows 10/11 x64 zip** (recommended, no compiler) | [roomfir-win-x64.zip](https://github.com/androxylo/roomfir/releases/latest/download/roomfir-win-x64.zip) | Unzip and run `roomfir.exe`. Standalone static-CRT build — no VC++ Redistributable or Rust toolchain required. Unsigned (SmartScreen: *More info → Run anyway*; clean Win 11 PCs with **Smart App Control** on can build from source via Cargo). Verified via `SHA256SUMS` and GitHub build provenance attestation. |
| **`cargo-binstall` / winget / Scoop** *(templates in `packaging/`)* | `cargo binstall roomfir` | Installs the prebuilt release zip without compiling (`winget install androxylo.RoomFIR` / `scoop install roomfir` once submitted). |
| **Build from source** (crates.io — Windows / macOS / Linux) | `cargo install roomfir --locked` | Needs Rust 1.88+ (and MSVC build tools on Windows). See [Releasing](docs/RELEASING.md) for cross-repo release order. |

## Quick start

```bash
roomfir config-init --out roomfir.toml                 # optional: editable config with all defaults
roomfir inspect --config roomfir.toml path/to/measurement.mdat         # what does the room look like?
roomfir design --config roomfir.toml path/to/measurement.mdat          # writes ./filters/ir_352800.f64.wav and ir_384000.f64.wav
roomfir verify-acoustic --profile ./filters --simulate-seed --json     # hardware-free closed-loop check
roomfir xo --help                                      # passive crossover suite
```

Pass `--config roomfir.toml` to any room-correction command whenever you customize `roomfir.toml` (for example under `[calibration]`); commands do not auto-load `./roomfir.toml` silently.

Building from a clone, live capture, the Audiophile Player hookup and AI-agent setup are covered in [Getting started](docs/getting-started.md) and the [MCP reference](docs/mcp-reference.md). Quick MCP registration: `claude mcp add roomfir -- roomfir mcp`.

## Documentation

Start at the [documentation index](docs/index.md). Highlights:

| I want to... | Read |
|---|---|
| Build and run something | [Getting started](docs/getting-started.md) |
| Correct a room | [Room correction](docs/room-correction.md) |
| Develop a crossover | [Crossover user guide](docs/crossover/user-guide.md) |
| Look up a flag or tool | [CLI reference](docs/cli-reference.md), [MCP reference](docs/mcp-reference.md) |
| Look up a config key | [Configuration](docs/configuration.md) |
| Understand the code layout | [Architecture](docs/architecture.md) |

A generated example report lives in [`samples/room_report/speakers_room_report.md`](samples/room_report/speakers_room_report.md).

## License

GPL-3.0-or-later (see [LICENSE](LICENSE)).

## Community and discussion

Official support forum: [diyAudio — roomfir Open-Source Crossover and Convolution Filter MCP AI Companion](https://www.diyaudio.com/community/threads/roomfir-open-source-crossover-and-convolution-filter-mcp-ai-companion.446986/)
