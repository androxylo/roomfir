# roomfir-core

[![crates.io](https://img.shields.io/crates/v/roomfir-core.svg)](https://crates.io/crates/roomfir-core) [![docs.rs](https://docs.rs/roomfir-core/badge.svg)](https://docs.rs/roomfir-core)

Room-correction FIR filter generation (352.8/384 kHz) and passive loudspeaker crossover design engine behind the [`roomfir`](https://crates.io/crates/roomfir) CLI. Most users want `cargo install roomfir --locked` instead of this library.

## Modules

- `io`: REW `.mdat` / IR `.wav` / FR `.txt` readers and microphone calibration handling.
- `analysis`: per-channel acoustic analysis (resonances, decay ridges, distortion peaks, nulls).
- `target`: adaptive target curve.
- `design`: Kirkeby inversion, null guard, FIR synthesis, acceptance criteria and the closed-loop optimizer.
- `measure`: sweep capture and acoustic self-verification.
- `report`: report generation with SVG charts.
- `xover`: passive crossover project engine (YAML states, MNA simulation, impedance fit, null tests, project repo).
- `config`: the `roomfir.toml` model and validation.

API documentation: [docs.rs/roomfir-core](https://docs.rs/roomfir-core). Project docs: [roomfir on GitHub](https://github.com/androxylo/roomfir#readme).

## Community

Official forum thread: [diyAudio — roomfir Open-Source Crossover and Convolution Filter MCP AI Companion](https://www.diyaudio.com/community/threads/roomfir-open-source-crossover-and-convolution-filter-mcp-ai-companion.446986/)

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/roomfir/blob/main/LICENSE).
