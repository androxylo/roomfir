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
- A separate projects git repo with immutable, versioned per-side circuit states described in YAML.
- Live bench capture with hardcoded tweeter protection (D11) or REW import.
- Acoustic digests, reverse-polarity null tests, timing fit, A/B verdicts, and a persistent problems ledger.
- MNA simulation, pre-solder what-if prediction, driver impedance estimation, and L/R pair-matching FIR.
- Forum-ready Markdown reports with vector SVG charts.

**Headless CLI and MCP server** ([CLI](docs/cli-reference.md), [MCP](docs/mcp-reference.md))
- Every command accepts `--json` where it produces results.
- `roomfir mcp` serves 52 JSON-RPC 2.0 tools (13 room-correction, 39 `xo_*`), 7 resources and 3 prompts over stdio.

## Quick start

Needs Rust 1.88+ (on Windows, the MSVC build tools). No checkout required:

```bash
cargo install roomfir --locked
roomfir config-init --out roomfir.toml                 # optional: editable config with all defaults
roomfir inspect path/to/measurement.mdat               # what does the room look like?
roomfir design path/to/measurement.mdat                # writes ./filters/ir_352800.f64.wav and ir_384000.f64.wav
roomfir verify-acoustic --profile ./filters --simulate-seed --json   # hardware-free closed-loop check
roomfir xo --help                                      # passive crossover suite
```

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

Audiophile and DIY speaker threads covering **roomfir**, passive crossover design, and **[Audiophile Player](https://github.com/androxylo/audiophile_player)**:

- **DIYaudio (coaxial crossover build with `roomfir xo`):** [TB new line of coax drivers - `roomfir xo` build post](https://www.diyaudio.com/community/threads/tb-new-line-of-coax-drivers.324159/post-8441076)
- **Super Best Audio Friends (SBAF):** [Opensource Audiophile Player](https://www.superbestaudiofriends.org/index.php?threads/opensource-audiophile-player.15837/)
- **Head-Fi:** [Free Audiophile Player - Headless Windows WDM-KS Player, Pure f64 8fS, Up to 4M Taps, UPnP](https://www.head-fi.org/threads/free-audiophile-player-%E2%80%94-headless-windows-wdm-ks-player-pure-f64-8fs-up-to-4m-taps-upnp.982084/)
