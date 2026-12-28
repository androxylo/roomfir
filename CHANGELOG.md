# Changelog

All notable changes to `roomfir` are documented in this file (Keep a Changelog format).

## [Unreleased]

## [0.3.7] - 2026-12-28

### Added
- Per-user checksum-verified installer one-liners (`scripts/install.ps1` for Windows, `install.sh` for macOS/Linux) attached to releases and verified in CI.
- Linux `arm64` static `musl` release builds (`aarch64-unknown-linux-musl`) with `cargo-binstall` overrides and `.deb` / `.rpm` packages (`packaging/nfpm.yaml`, `amd64` + `arm64`).
- Official MCP Registry packaging (`packaging/mcp/server.json`, `.github/workflows/mcp-registry.yml`, visible `mcp-name: io.github.androxylo/roomfir` in README and crate README).
- Nix flake (`flake.nix`) and CI check (`.github/workflows/nix.yml`), plus Homebrew tap and AUR packaging automation.

### Changed
- Bare invocation (`roomfir` with no arguments) now prints help and exits `0` instead of exit `2` (leaving the Explorer double-click prompt unchanged).
- Updated crates.io keywords (`room-correction`, `fir`, `crossover`, `dsp`, `mcp-server`) and expanded README install/MCP snippets.

## [0.3.6] - 2026-12-26

### Added
- Standalone helpers: `roomfir init [DIR] [--demo] [--force]`, `roomfir doctor [--json]`, `roomfir docs [TOPIC]`, `roomfir licenses` (embedded third-party crate license notices), and `roomfir config path|show|init [--user] [--force]`.
- OS user config discovery (`--config` > `ROOMFIR_CONFIG` > `%APPDATA%\roomfir\roomfir.toml`, `~/Library/Application Support/roomfir/roomfir.toml`, or `$XDG_CONFIG_HOME` / `~/.config/roomfir/roomfir.toml`, printing `using config: <path> (<source>)` on stderr).
- `macos-latest` added to CI matrix; `macos-universal.tar.gz` and `linux-x64.tar.gz` (static `musl`) offline-analysis/MCP release jobs + platform-filtered `scripts/third-party-licenses.sh` + binstall overrides + gated `publish-packages` (4-space CRLF `jq`) added to `release.yml`.
- `SECURITY.md`, `CHANGELOG.md`, `packaging/README.md`, and upgraded winget manifest templates (`1.28.0`); Scoop marked available.

### Fixed
- `roomfir devices` no longer swallows enumeration errors and explicitly reports `live_audio_supported: false` on non-Windows.
- `xo` defaults to `~/speaker-projects` on non-Windows as well as Windows, and explains clearly when `git user.name`/`user.email` are unset during `xo repo-init`.
- `SimulatedRoomTransceiver` auto-scales peak-normalized synthetic IRs so `verify-acoustic --simulate-seed` does not trip the real-mic clip guard.
- Bundled embedded docs under `crates/roomfir/docs/` so `cargo package` succeeds cleanly.

### Breaking / Renamed
- Exported overlay folder renamed from `rew/` to `overlays/` (`overlay_dir` emitted alongside deprecated `rew_dir`).
- Capture output filenames renamed from `L_umik.wav`/`R_umik.wav` to `L_mic.wav`/`R_mic.wav` (overwrite guard checks both).
- Measurement schema key `rew_index` (and `ImportMappingItem` in `xo_measurement_import`) serialized as `entry_index` (reads legacy `rew_index` via serde alias).
- Rust API: `report::rew_export` → `report::profile_export`, `parse_rew_target_txt` → `parse_fr_target_txt`, `load_rew_target_curve` → `load_fr_target_curve` (`#[deprecated]` aliases retained); internal helpers cleaned (`write_fr_txt`, `format_fr_overlay`, `detect_fr_txt_cal_state`).
- Sample calibration folder renamed from `samples/calibration/umik1/` to `samples/calibration/usb-mic-example/`.

## [0.3.5] - 2026-12-26
- Updated `audiophile-player-*` crate dependencies to `0.7.1` and populated release hashes.
