# roomfir

[![crates.io](https://img.shields.io/crates/v/roomfir.svg)](https://crates.io/crates/roomfir) [![docs.rs](https://docs.rs/roomfir/badge.svg)](https://docs.rs/roomfir)

Measurement-driven room-correction FIR generator (352.8/384 kHz) and passive loudspeaker crossover designer: CLI and MCP stdio server.

Installs the `roomfir` binary.

```sh
cargo install roomfir --locked
roomfir --help
roomfir config-init --out roomfir.toml
```

Live capture/playback needs Windows; filter design and crossover work run everywhere. Full documentation: https://github.com/androxylo/roomfir#readme

## Community

Official forum thread: [diyAudio — roomfir Open-Source Crossover and Convolution Filter MCP AI Companion](https://www.diyaudio.com/community/threads/roomfir-open-source-crossover-and-convolution-filter-mcp-ai-companion.446986/)

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
