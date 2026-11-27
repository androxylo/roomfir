# roomfir

Measurement-driven room-correction FIR filter generator in Rust, built to pair directly with [`audiophile_player`](https://github.com/androxylo/audiophile_player).

## Goals
- **Native REW `.mdat` input** (plus exported mono IR WAV and `.txt` fallback) — reads impulse responses, harmonic distortion (`H2`–`H9` / THD), calibration state, and timing-reference metadata directly.
- **Measurement-driven adaptive target curve:** flat mids and treble, **+3 dB psychoacoustic bass bump**, automatic **bass resonance** anti-boom penalty, and **decay (CSD) + harmonic distortion** annoyance penalties (configurable via TOML/CLI).
- **Minimum-phase Kirkeby inversion** with boost caps, natural LF rolloff protection, non-minimum-phase & position-dependent null guards, and L/R matching with conditional `8fS` delay folding.
- **Direct independent synthesis at 352,800 Hz and 384,000 Hz** (`8fS`) with exact unity above the measurement band and bit-exact `G_c` parity with `ap-dsp`.
- **CLI + MCP stdio server (`roomfir mcp`)** so AI assistants can inspect measurements, design filters, and verify outputs directly.

## Development Setup

`roomfir` expects [`audiophile_player`](https://github.com/androxylo/audiophile_player) checked out as a sibling directory (`../audiophile_player`) during local development so it reuses `ap-core`, `ap-dsp`, and `ap-verify` with zero DSP duplication.

```bash
cargo test --workspace
```

## License

GPL-3.0-or-later (see [LICENSE](LICENSE)).
