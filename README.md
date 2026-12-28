# roomfir

Measurement-driven **room-correction FIR filter generator** and **passive loudspeaker crossover design suite**, written in Rust. Pairs directly with [`audiophile_player`](https://github.com/androxylo/audiophile_player) and reuses its `audiophile-player-core`, `audiophile-player-dsp`, `audiophile-player-output-win`, `audiophile-player-capture`, and `audiophile-player-verify` crates.

## Features

**Room correction** ([guide](docs/room-correction.md))
- Reads measurement files exported from Room EQ Wizard (REW): `.mdat`, mono IR `.wav`, and FR `.txt`, with calibration-state guards.
- Adaptive target curve, minimum-phase Kirkeby inversion, and acceptance criteria C1–C7 checked on the realized filters.
- Direct synthesis at 352,800 Hz and 384,000 Hz (`8fS`), exported as an `ap.room_profile` bundle (overlays under `overlays/`).
- Closed-loop acoustic self-verification (tests T1–T9 plus C8/C9), a recursive optimizer, and a report engine with SVG charts.
- Dual 0-degree / 90-degree calibration for calibrated USB measurement mics (e.g. miniDSP UMIK-1, Dayton Audio iMM-6), shoebox room geometry, and multi-position planning.

**Passive crossover design** (`roomfir xo`, [guide](docs/crossover/user-guide.md))
- Bench-iteration and audit tool using a separate git projects repository with immutable, versioned per-side YAML circuit states.
- Live bench capture with hardcoded tweeter protection (D11) or `.mdat`/`.wav`/`.txt` import.
- Acoustic digests, reverse-polarity null tests, timing fit, A/B verdicts, MNA simulation, pre-solder what-if prediction, driver impedance estimation, L/R pair-matching FIR, and SVG Markdown reports.

**Headless CLI and MCP server** ([CLI](docs/cli-reference.md), [MCP](docs/mcp-reference.md))
- `roomfir mcp` serves 52 JSON-RPC 2.0 tools (13 room-correction, 39 `xo_*`), 7 resources, and 3 prompts over stdio.

## Install

`roomfir` is a single self-contained executable. **Live measurement (capture/playback) requires Windows 10 (22H2) or Windows 11 x64.** Offline analysis, filter design, crossover simulation, and the MCP server also build and run on macOS and Linux.

| Channel | Command / link | Status |
|---|---|---|
| Windows one-liner (per-user, no admin) | `irm https://github.com/androxylo/roomfir/releases/latest/download/install.ps1 \| iex` | Available |
| macOS / Linux one-liner (per-user, no sudo) | `curl -fsSL https://github.com/androxylo/roomfir/releases/latest/download/install.sh \| sh` | Available |
| Homebrew tap (macOS / Linux) | `brew install androxylo/tap/roomfir` | Available |
| Scoop (Windows) | `scoop bucket add androxylo https://github.com/androxylo/scoop-bucket`; `scoop install androxylo/roomfir` | Available |
| Windows x64 zip | [roomfir-win-x64.zip](https://github.com/androxylo/roomfir/releases/latest/download/roomfir-win-x64.zip) | Available |
| macOS universal2 *(offline + MCP)* | [roomfir-macos-universal.tar.gz](https://github.com/androxylo/roomfir/releases/latest/download/roomfir-macos-universal.tar.gz) | Available |
| Linux x64 / arm64 static musl *(offline + MCP)* | [roomfir-linux-x64.tar.gz](https://github.com/androxylo/roomfir/releases/latest/download/roomfir-linux-x64.tar.gz) · [roomfir-linux-arm64.tar.gz](https://github.com/androxylo/roomfir/releases/latest/download/roomfir-linux-arm64.tar.gz) · `.deb` / `.rpm` on Releases | Available |
| `cargo-binstall` (prebuilt, Win / macOS / Linux) | `cargo binstall roomfir` | Available |
| Build from source (Win / macOS / Linux) | `cargo install roomfir --locked` (Rust 1.88+; MSVC Build Tools on Windows) | Available |
| winget | `winget install --id androxylo.RoomFIR -e` | Coming soon |

> **What the one-liners run.** `install.ps1` and `install.sh` are attached to each GitHub Release by CI, listed in `SHA256SUMS`, and covered by GitHub build-provenance attestations. They verify the archive's SHA-256 before extracting, install per-user without admin/sudo, and are safe to re-run for updates. Because `SHA256SUMS` comes from the same release, it proves integrity; for authenticity, verify with `gh attestation verify install.ps1 -R androxylo/roomfir` (or `install.sh`) before running.

### Other installers

```bash
# cargo-binstall (prebuilt from GitHub Releases)
cargo binstall roomfir

# mise
mise use -g github:androxylo/roomfir
mise use -g cargo:roomfir

# ubi
ubi --project androxylo/roomfir --exe roomfir --in ~/.local/bin

# Nix flakes
nix run github:androxylo/roomfir -- --version
nix profile install github:androxylo/roomfir
```

## Quick start

```bash
roomfir init --demo                                    # zero-hardware synthetic demo IRs + roomfir.toml
roomfir doctor                                         # check platform, DAC/mic, git, and xo root
roomfir inspect --config roomfir.toml measurements/demo_L.wav measurements/demo_R.wav
roomfir design --config roomfir.toml measurements/demo_L.wav measurements/demo_R.wav --out filters
roomfir verify-acoustic --profile ./filters --simulate-seed --json
roomfir xo --help                                      # passive crossover suite
```

Pass `--config roomfir.toml` whenever you customize `roomfir.toml`; commands do not auto-load `./roomfir.toml` silently.

MCP registration (**always use absolute paths** for GUI clients, which do not inherit your shell `PATH`):

| Install method | Binary path |
|---|---|
| Windows `install.ps1` | `%LOCALAPPDATA%\Programs\roomfir\roomfir.exe` |
| Homebrew (Apple Silicon / Intel / Linux) | `/opt/homebrew/bin/roomfir` · `/usr/local/bin/roomfir` · `/home/linuxbrew/.linuxbrew/bin/roomfir` |
| `.deb` / `.rpm` / AUR | `/usr/bin/roomfir` |
| `install.sh` | `~/.local/bin/roomfir` |
| `cargo` / `binstall` | `~/.cargo/bin/roomfir` |

```bash
# Claude Code (user scope)
claude mcp add --scope user roomfir -- /opt/homebrew/bin/roomfir mcp --xo-root "$HOME/speaker-projects"
```

```json
// Claude Desktop / Cursor (~/.cursor/mcp.json)
{ "mcpServers": { "roomfir": { "command": "/opt/homebrew/bin/roomfir", "args": ["mcp", "--xo-root", "/Users/you/speaker-projects"] } } }

// VS Code (.vscode/mcp.json)
{ "servers": { "roomfir": { "type": "stdio", "command": "/opt/homebrew/bin/roomfir", "args": ["mcp", "--xo-root", "/Users/you/speaker-projects"] } } }
```

MCP Registry identifier:

mcp-name: io.github.androxylo/roomfir

## Running the single executable

`roomfir.exe` needs no installer and writes nothing outside the folders you point it at.

| What | Where |
|---|---|
| Config | none by default; pass `--config roomfir.toml` (created by `roomfir init` or `roomfir config-init --out roomfir.toml`) |
| Outputs | current folder or `--out` (`filters\`, `captures\`, `overlays\`) |
| Crossover projects (`xo`) | `--xo-root`, `ROOMFIR_XO_ROOT`, `[xo] projects_root`, or `~/speaker-projects` (requires `git`, optional `git-lfs`) |
| Offline docs & notices | `roomfir docs [topic]` · `roomfir licenses` (compiled in) |

## Uninstall

Delete `roomfir.exe` (or run `cargo uninstall roomfir` / `scoop uninstall roomfir` / `winget uninstall --id androxylo.RoomFIR -e`). Remove any `roomfir` MCP entry from your AI client. Your `filters\`, `captures\`, and `speaker-projects\` folders are yours to keep or delete.

## Windows warnings (unsigned app)

Release binaries are **not Authenticode code-signed** (see [Verifying downloads](#verifying-downloads)).

- **"Windows protected your PC" (SmartScreen):** verify `SHA256SUMS`, then click **More info → Run anyway**.
- **Blocked zip contents:** right-click the zip → Properties → **Unblock** before extracting, or run `Unblock-File .\roomfir-vX.Y.Z-win-x64.zip`.
- **Smart App Control (Windows 11):** when set to **On**, unsigned executables are blocked with no per-app bypass (including executables compiled from source). Turn off Smart App Control in Windows Security → App & browser control → Smart App Control to run unsigned software.
- **Antivirus false positive:** verify against `SHA256SUMS`, submit to <https://www.microsoft.com/wdsi/filesubmission>, and open an issue.

## Verifying downloads

Download `SHA256SUMS` from the same GitHub Release:
- **Windows:** `(Get-FileHash .\roomfir-vX.Y.Z-win-x64.zip -Algorithm SHA256).Hash.ToLower()` must match `SHA256SUMS`.
- **Provenance:** `gh attestation verify .\roomfir-vX.Y.Z-win-x64.zip -R androxylo/roomfir`.

See [SECURITY.md](SECURITY.md) and [CHANGELOG.md](CHANGELOG.md).

## Code signing policy

Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/) (onboarding in progress; releases before onboarding completes remain unsigned).

| Role | Maintainer |
|---|---|
| Author / Committer | `androxylo` |
| Reviewer | `androxylo` |
| Approver | `androxylo` |

- **Build & approval:** Release binaries are built exclusively by GitHub Actions on GitHub-hosted runners from public git tags; each signing request is manually approved by the approver.
- **Privacy:** `roomfir` is strictly local/offline and sends no telemetry or network requests. See [SECURITY.md](SECURITY.md#code-signing-policy).

## Documentation

Start at the [documentation index](docs/index.md): [Getting started](docs/getting-started.md) · [Room correction](docs/room-correction.md) · [Crossover user guide](docs/crossover/user-guide.md) · [CLI reference](docs/cli-reference.md) · [MCP reference](docs/mcp-reference.md) · [Configuration](docs/configuration.md) · [Architecture](docs/architecture.md).

Example report: [`samples/room_report/speakers_room_report.md`](samples/room_report/speakers_room_report.md).

## Community and discussion

Official support forum: [diyAudio — roomfir Open-Source Crossover and Convolution Filter MCP AI Companion](https://www.diyaudio.com/community/threads/roomfir-open-source-crossover-and-convolution-filter-mcp-ai-companion.446986/)

## Trademarks

Room EQ Wizard (REW), miniDSP, UMIK-1, Dayton Audio iMM-6, Microsoft, Windows, Apple, and macOS are trademarks or registered trademarks of their respective owners. They are used here only to describe compatibility or interoperability. This project is independent and is not affiliated with, sponsored by, or endorsed by any of these owners.

## License

GPL-3.0-or-later (see [LICENSE](LICENSE)).
