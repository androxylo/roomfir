# roomfir documentation

roomfir has two halves that share one binary, one config format and one MCP server:

- **Room correction**: measure, design FIR filters, verify them acoustically.
- **Passive crossover design** (`roomfir xo`): iterate on a crossover with measurements, simulation and an audit trail.

## Documentation map

| Document | Audience | Contents |
|---|---|---|
| [Getting started](getting-started.md) | new users | Build, first `inspect` / `design` / `verify` run, pairing with `audiophile_player` |
| [Room correction](room-correction.md) | room-correction users | Inspect, design, verify, simulated and live acoustic self-verification, optimizer, calibration, geometry, safety |
| [Configuration](configuration.md) | everyone | Every `roomfir.toml` section, key, default and range |
| [Crossover user guide](crossover/user-guide.md) | crossover builders | End-to-end workflow from `repo-init` to report |
| [Crossover YAML language](crossover/yaml-language.md) | crossover builders | Project and state files, units, blocks, change ops, validation |
| [Crossover measurements](crossover/measurements.md) | crossover builders | Live capture, import, D11 tweeter safety, naked and probe sweeps |
| [Crossover evaluation](crossover/evaluation.md) | crossover builders | Digest, null tests, crossover metrics, comparison, problems ledger, verdicts |
| [Crossover simulation](crossover/simulation.md) | crossover builders | MNA simulator, what-if, sensitivity, impedance estimation |
| [CLI reference](cli-reference.md) | scripters | Every command and flag as implemented |
| [MCP reference](mcp-reference.md) | AI-assistant integrators | Server setup, all 52 tools, resources, prompts |
| [Architecture](architecture.md) | contributors | Crates, modules, dependency on `audiophile_player` |
| [Crossover design decisions](design/crossover-design-decisions.md) | contributors | Rationale, resolved decisions D1-D12, deferred work |

## Related files in the repository

- [`roomfir.example.toml`](../roomfir.example.toml): annotated example configuration.
- [`samples/xo/README.md`](../samples/xo/README.md): crossover fixtures, synthetic generator and golden scenarios; [`samples/xo/example_2way.xoproj`](../samples/xo/example_2way.xoproj) is a minimal 2-way LR4 project.
- [`samples/room_report/speakers_room_report.md`](../samples/room_report/speakers_room_report.md): a generated room report.

## Conventions

- Commands are shown as `roomfir <command>`; from a source checkout use `cargo run --release -- <command>`.
- Crossover shell examples use PowerShell paths because the projects repo defaults to Windows. On other platforms there is no default projects root: pass `--xo-root <path>` (or `roomfir mcp --xo-root <path>`) or set `ROOMFIR_XO_ROOT`.
- "State" means an immutable crossover circuit snapshot (`S0001`), "measurement" means `M0001`, "problem" means `P001`, "FIR" means `F0001`.
