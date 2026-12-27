# roomfir

[![crates.io](https://img.shields.io/crates/v/roomfir.svg)](https://crates.io/crates/roomfir)

Measurement-driven room-correction FIR generator (352.8/384 kHz) and passive loudspeaker crossover designer. One binary: CLI plus an MCP stdio server so an AI agent can run the whole workflow.

You give it REW measurements (`.mdat`); it designs long FIR filters, checks them against acceptance criteria, and can verify them acoustically. The same tool supports iterative passive crossover development with simulation, null tests and a versioned project repo.

## Features

- Native REW `.mdat` parser (mono IR `.wav` and REW FR `.txt` as fallbacks), with a guard against applying a microphone calibration twice.
- Minimum-phase Kirkeby inversion with a null guard (deep room nulls are not boosted) and an adaptive target curve that backs off boost at detected resonances and decay ridges.
- Direct synthesis at 352,800 Hz and 384,000 Hz (`8fS`), up to 1M taps (default 524,288). A design replaces the live filters only if it passes acceptance criteria C1-C7.
- Closed-loop acoustic self-verification (tests T1-T9, aggregate C8/C9). `--simulate-seed` runs it with no hardware.
- Passive crossover suite (`roomfir xo`): MNA circuit simulation, driver impedance fit, reverse-polarity null tests, what-if prediction, L/R pair-matching FIR, git-versioned project repo with immutable circuit states.
- MCP server: 52 tools, 7 resources, 3 prompts, plus an agent playbook.

## Platforms

| Function | Windows | macOS / Linux |
|---|---|---|
| `inspect`, `design`, `verify`, `verify-acoustic --simulate-seed`, `xo` (import, simulate, reports), `mcp` | yes | yes |
| Live capture and playback (`capture`, live `verify-acoustic`, `xo capture`) | yes: WASAPI Exclusive DAC + calibrated mic (UMIK-1 class) | no |

## Install

**Windows 10/11 x64 (no compiler required):** download [roomfir-win-x64.zip](https://github.com/androxylo/roomfir/releases/latest/download/roomfir-win-x64.zip), unzip, and run `roomfir.exe` (static-CRT build; no VC++ Redistributable required). Or install the prebuilt binary with:

```sh
cargo binstall roomfir
```

**Build from source (Windows / macOS / Linux)** — prerequisites: Rust 1.88 or newer; on Windows, the MSVC build tools:

```sh
cargo install roomfir --locked
```

## First run

```sh
roomfir config-init --out roomfir.toml                                 # editable config with all defaults
roomfir inspect --config roomfir.toml path/to/measurement.mdat         # what does the room look like?
roomfir design --config roomfir.toml path/to/measurement.mdat          # writes ./filters/ir_352800.f64.wav, ir_384000.f64.wav, profile.yaml, report.md
roomfir verify ./filters/ir_384000.f64.wav                             # gain parity, L1 norm, peak expansion
roomfir verify-acoustic --profile ./filters --simulate-seed --json     # hardware-free closed-loop check
```

`design` exits with code 3 and leaves existing filters untouched if a criterion fails (override with `--allow-fail`). Add your own microphone calibration files in `roomfir.toml` under `[calibration]` and pass `--config roomfir.toml` (room commands do not auto-load `./roomfir.toml` unless `--config` is given).

## AI agent fast track

```sh
roomfir agent-guide --json          # full playbook: commands, tools, safety rules
claude mcp add roomfir -- roomfir mcp
```

Other MCP clients (Claude Desktop, Cursor, ...), `mcpServers` form:

```json
{ "mcpServers": { "roomfir": { "command": "roomfir", "args": ["mcp"] } } }
```

VS Code, `.vscode/mcp.json`:

```json
{ "servers": { "roomfir": { "type": "stdio", "command": "roomfir", "args": ["mcp"] } } }
```

Crossover tools need a projects root. On Windows it defaults to `%USERPROFILE%\speaker-projects`; elsewhere pass `"args": ["mcp", "--xo-root", "/path/to/xo-projects"]` or set `ROOMFIR_XO_ROOT`. The agent should start by reading the `agent_guide` tool or the `roomfir://guide/agent-playbook` resource. Tools that play audio require `confirm_playback: true`.

MCP Registry identifier:

mcp-name: io.github.androxylo/roomfir

## Use with Audiophile Player

[Audiophile Player](https://crates.io/crates/audiophile-player) (`cargo install audiophile-player --locked`) loads the filters `roomfir design` writes. In its `config.toml` (Windows: `%APPDATA%\audiophile-player\config.toml`):

```toml
[convolution]
enabled = true
dir = 'C:\path\to\filters'
```

`dir` alone is recommended — Audiophile Player automatically selects the newest rate-matched filter WAV per track. (Explicit `file_352800` / `file_384000` keys take precedence over `dir`, so pinning them can leave a stale format active after redesigning.)

`mqa-detector` is a separate, independent tool (no shared crates) that audits the FLAC library the player plays.

## Further reading (optional)

- [Getting started](https://github.com/androxylo/roomfir/blob/main/docs/getting-started.md)
- [Room correction](https://github.com/androxylo/roomfir/blob/main/docs/room-correction.md)
- [Crossover user guide](https://github.com/androxylo/roomfir/blob/main/docs/crossover/user-guide.md)
- [CLI reference](https://github.com/androxylo/roomfir/blob/main/docs/cli-reference.md), [MCP reference](https://github.com/androxylo/roomfir/blob/main/docs/mcp-reference.md), [Configuration](https://github.com/androxylo/roomfir/blob/main/docs/configuration.md)
- Forum: [diyAudio thread](https://www.diyaudio.com/community/threads/roomfir-open-source-crossover-and-convolution-filter-mcp-ai-companion.446986/)

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/roomfir/blob/main/LICENSE).
