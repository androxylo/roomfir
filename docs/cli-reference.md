# CLI reference

Binary: `roomfir` (crate `roomfir`). From a checkout use `cargo run --release -- <command>`. This page reflects the clap definitions in `crates/roomfir/src/main.rs` and `xo_commands.rs`; `roomfir <command> --help` is authoritative.

- [Room-correction commands](#room-correction-commands) (14)
- [`roomfir xo`](#roomfir-xo) (29 subcommands, plus `xo state` with 9)
- [Exit codes](#exit-codes)

Most commands accept `--json` to print machine-readable JSON to stdout. Every command has an MCP counterpart; see the [mapping table](mcp-reference.md#cli-to-mcp-mapping).

## Shared flag groups

**Calibration** (`inspect`, `design`, `capture`, `verify-acoustic`, `optimize`, `room-report`)

| Flag | Meaning |
|---|---|
| `--config <file>` | TOML configuration ([Configuration](configuration.md)) |
| `--cal <file>` | Legacy single calibration file for both angles (`inspect`, `design` only) |
| `--cal-direct <file>` | 0-degree (on-axis) calibration; overrides config |
| `--cal-vertical <file>` | 90-degree (vertical) calibration; overrides config |
| `--force-cal` | Apply external calibration even when the input embeds or has unknown calibration (`inspect`, `design`) |
| `--mic-angle <deg>` | Microphone orientation, default 90 (live commands) |
| `--timing-ref` | Mark mono WAV inputs as sharing an acoustic/loopback timing reference |

**Geometry** (`inspect`, `design`, `capture`, `verify-acoustic`, `optimize`, `room-report`, `plan-measurements`, `panel-experiment-plan`, `panel-experiment-record`). CLI overrides TOML `[geometry]`.

| Flag | Meaning |
|---|---|
| `--room-dims W,D,H` | Shoebox room in metres |
| `--speaker-l X,Y,Z`, `--speaker-r X,Y,Z` | Speaker acoustic centres from the front-left-floor corner |
| `--listener X,Y,Z` | Primary listening position |
| `--surface-absorption <a>` | Mean wall absorption in [0, 1), default 0.15 |

**Live audio** (`capture`, `verify-acoustic`, `optimize`, `room-report`)

| Flag | Meaning |
|---|---|
| `--dac <substr>` | Filter for the WASAPI Exclusive render device |
| `--mic <substr>` | Filter for the capture microphone (UMIK-1 preferred) |
| `--confirm-playback` | Required before seizing the DAC |
| `--simulate-seed` | Hardware-free simulation against the seed room IRs (`verify-acoustic`, `optimize`, `room-report`) |
| `--through-player` | Route sweeps through `audiophile_player`'s full AudioPipeline (`verify-acoustic`, `optimize`, `room-report`) |
| `--position-label <text>`, `--position X,Y,Z` | Microphone placement label and coordinates (`capture`, `verify-acoustic`, `room-report`) |
| `--start-hz`, `--level-dbfs`, `--duration`, `--playback-gain-db` | Sweep overrides; `--playback-gain-db` default -3 (must be ≤ 0) |

## Room-correction commands

### `inspect`

`roomfir inspect <inputs>... [--config] [--cal*] [--force-cal] [--timing-ref] [geometry] [--json]`

Inspects REW measurements (`.mdat`, mono IR `.wav`, FR `.txt`): resonances, decays, harmonics, topology. At least one input is required.

### `design`

`roomfir design <inputs>... [options]`

| Flag | Default | Description |
|---|---|---|
| `-o, --out <dir>` | `filters` | Output directory for the `ap.room_profile` bundle |
| `--format f64\|f32` | `f64` | WAV sample format |
| `--taps <n>` | config (524288) | Power of two in 16384-1048576 |
| `--max-boost <dB>` | config | Boost cap (C3) |
| `--bass-bump <dB>` | config | Psychoacoustic bass bump |
| `--inter-resonance-bump <dB>` | config | 0-6 dB lift between two sub-100 Hz resonances |
| `--anchor prefer-cuts\|midband` | config | Target level anchor mode |
| `--delay-us <us>` | auto | L/R delay override (positive delays Left, negative delays Right) |
| `--corr-min-hz <Hz>` | config | Lower correction band edge |
| `--crossover-phase` | off | All-pass excess-phase linearization around the crossover |
| `--crossover-hz <Hz>` | auto | Explicit crossover frequency |
| `--allow-fail` | off | Publish even if C1-C7 fail |
| plus | | calibration, geometry, `--timing-ref`, `--json` |

### `capture`

`roomfir capture [options]`: live L/R room-impulse capture (requires `--confirm-playback`).

| Flag | Default | Description |
|---|---|---|
| `-o, --out <dir>` | `captures/latest` | Writes `L_mic.wav`, `R_mic.wav`, `capture_report.json` |
| `--start-hz` / `--end-hz` | 20 / 20000 | Sweep range |
| `--level-dbfs` | -10 | Sweep level |
| `--duration <s>` | 3.5 | Sweep duration |
| `--playback-gain-db` | -3 | Headroom gain, must be ≤ 0 |
| `--force` | off | Overwrite existing `L_mic.wav`/`R_mic.wav` (or legacy `L_umik.wav`/`R_umik.wav`) in `--out` |
| plus | | `--dac`, `--mic`, calibration, `--mic-angle`, `--position-label`, `--position`, geometry, `--confirm-playback`, `--json` |

### `verify`

`roomfir verify <wav> [--json]`: verifies a stereo FIR WAV through `audiophile-player-dsp`'s UPOLS engine.

### `verify-acoustic`

`roomfir verify-acoustic [options]`: closed-loop acoustic self-verification (T1-T9, C8, C9).

| Flag | Default | Description |
|---|---|---|
| `--profile <dir>` | `filters` | `ap.room_profile` directory under test |
| `--seed <files>...` | from `profile.yaml` | Seed measurement file(s) |
| `-o, --out <dir>` | profile dir | Where `verify_report.{md,json}` and `overlays/` go |
| `--simulate-seed` | off | Deterministic simulation instead of hardware |
| `--confirm-playback` | off | Required for live sweeps |
| `--through-player` | off | Tier B: full audiophile_player pipeline |
| `--start-hz`, `--level-dbfs`, `--duration` | config | Sweep overrides (config: -18 dBFS, 3.0 s) |
| plus | | `--config`, `--dac`, `--mic`, calibration, `--mic-angle`, position, geometry, `--playback-gain-db`, `--timing-ref`, `--json` |

### `optimize`

`roomfir optimize --seed <files>... [options]`: recursive closed-loop optimizer. Accepts the design overrides `--taps`, `--max-boost`, `--bass-bump`, `--inter-resonance-bump`, `--corr-min-hz`, `--crossover-phase`, `--crossover-hz`, the live-audio and sweep flags of `verify-acoustic`, calibration, geometry, `--timing-ref` and `--json`, plus:

| Flag | Default | Description |
|---|---|---|
| `--seed <files>...` | required | Seed measurements for iteration 0 |
| `-o, --out <dir>` | `filters` | Best published profile |
| `--iterations <n>` | 3 | Total iterations, 1-6 |
| `--mag-damping <f>` | 0.55 | 0.05-0.95 |
| `--phase-damping <f>` | 0.50 | 0.0-0.95 |
| `--allow-fail` | off | Publish best filters even if strict offline C1-C7 fail |
| `--format f64\|f32` | `f64` | WAV format |

### `devices`

`roomfir devices [--json]`: lists WASAPI DAC render devices, capture microphones and the active `audiophile_player` configuration.

### `room-report`

`roomfir room-report [options]`: Markdown report with five SVG charts.

| Flag | Default | Description |
|---|---|---|
| `--profile <dir>` | `filters` | Profile directory |
| `--seed <files>...` | from `profile.yaml` | Seed measurements |
| `-o, --out <dir>` | `<profile>/room_report` | Output directory |
| `--title <text>` | | Report title |
| `--offline` | off | No sweeps; report from the existing profile and seed |
| `--simulate-seed`, `--confirm-playback`, `--through-player` | off | As for `verify-acoustic` |

### `plan-measurements`

`roomfir plan-measurements [--config] [geometry] [--goal <goal>] [--null-hz <Hz>...] [--json]`

`--goal`: `spatial-average` (default), `null-localization`, `modal-mapping`, `reflection-check`, `comprehensive`.

### `panel-experiment-plan`

`roomfir panel-experiment-plan --seed <files>... [--config] [geometry] [-s|--state panel_experiment.json] [--round 1] [--max-candidates 4] [--timing-ref] [--force] [--json]`

Plans a greedy acoustic-panel placement round. `--max-candidates` is 1-6.

### `panel-experiment-record`

`roomfir panel-experiment-record --state <file> --candidate-id <id> --baseline <files>... --candidate <files>... [--config] [geometry] [--timing-ref] [--json]`

Scores a measured candidate against the baseline and updates the ranking in the state file.

### `agent-guide`

`roomfir agent-guide [--json]`: prints the AI-agent workflow playbook and catalogs.

### `config-init`

`roomfir config-init [-o|--out <file>] [--force]`: writes the built-in default configuration (all sections). Prints to stdout without `--out`; refuses to overwrite an existing file without `--force`.

### `mcp`

`roomfir mcp [--xo-root <dir>]`: starts the MCP stdio server. See the [MCP reference](mcp-reference.md).

## `roomfir xo`

Passive crossover suite. Most subcommands take:

- `--project <path-or-name>` (a bare name resolves under the projects root),
- `--xo-root <dir>` (projects root; see [root resolution](crossover/user-guide.md#how-roomfir-finds-the-projects-repo)),
- `--json`.

`--side` takes `left` or `right`. Positional arguments are noted per command. The 29 subcommands:

### Repo and project lifecycle

| Command | Synopsis |
|---|---|
| `repo-init` | `xo repo-init <path> [--lfs required\|preferred\|off] [--no-auto-commit] [--json]` creates or adopts the projects repo (default `--lfs required`) |
| `repo-sync` | `xo repo-sync [--xo-root] [--dry-run] [--json]` hygiene scan, then `pull --rebase` and `push`; exit 2 on hygiene findings |
| `init` | `xo init <slug> [--name] [--xo-root] [--ways woofer,tweeter] [--xo-hz 2200] [--json]` creates `<slug>.xoproj/` with baseline states per side; `--ways` takes 1-3 names ordered low-to-high; slug must be NTFS-safe `[A-Za-z0-9._-]` |
| `status` | `xo status --project [--xo-root] [--json]` active/champion states, open problems, stale digests, missing measurements |
| `validate` | `xo validate <file> [--project <project.yaml>] [--json]` validates a state or project YAML; exit 2 if invalid |
| `schema` | `xo schema [state\|project\|measurement]` prints a JSON Schema (default `state`) |
| `session-start` | `xo session-start --project --side [--position] [--notes] [--json]` starts a bench session; the plan then requests a naked control sweep |
| `note` | `xo note <text> --project [--side] [--state] [--measurement] [--rating <n>] [--json]` records a note or listening impression |
| `attach` | `xo attach <file> --caption <text> --project [--side] [--state] [--json]` stores a hashed photo or file |

### States (`xo state ...`)

All take `--project`, `--xo-root`, `--json`.

| Subcommand | Synopsis |
|---|---|
| `create` | `--parent <Sxxxx> [--title] [--ops-json <json>] [--from-yaml <file>] [--rationale] [--hypothesis] [--no-activate] [--allow-noop]` creates an immutable child state; `--parent` is required with `--ops-json` |
| `list` | `[--side]` lists states |
| `diff` | `<from> <to>` structural diff, same-side or cross-side |
| `get` | `<id>` state YAML and circuit description |
| `describe` | `<id>` natural-language description plus ASCII ladder |
| `activate` | `<id>` mark as the bench `active_state` |
| `promote` | `<id>` mark as `champion_state` |
| `abandon` | `<id> [--note]` mark as abandoned |
| `mirror` | `--from <id> --to-side <side> [--copy-measured]` copy a state onto the other side |

### Measurement

| Command | Synopsis |
|---|---|
| `plan` | `xo plan --project [--side left] [--position] [--json]` deterministic bench plan with wiring and safety notes |
| `suggest` | `xo suggest --project [--side left]` heuristic next steps |
| `capture` | see below |
| `import` | `xo import <file> --project --mappings-json <json>` imports `.mdat`, `.wav`, `.txt`, `.frd` or `.zma` with a JSON array of mapping objects |
| `digest` | `xo digest <Mxxxx> --project [--detail brief]` shows (computing if needed) a digest |
| `curves` | `xo curves <Mxxxx> --project [--points 100]` decimated curves (at most 200 points) |

`xo capture --project --side --kind <kind> --ways <w1,w2> [options]` (requires `--confirm-playback` unless `--plan-only`):

| Flag | Default | Description |
|---|---|---|
| `--state`, `--session`, `--crossover`, `--position` | | Context |
| `--kind` | required | `summed`, `driver_solo`, `null_reverse`, `driver_naked`, `naked_probe`, ... |
| `--ways` | required | Active ways, for example `woofer,tweeter` or `tweeter` |
| `--polarity-override way=normal\|inverted` | | Repeatable, for null tests |
| `--probe-json` | | `'{"R":"10R","measured":"9.98R"}'` for `naked_probe` |
| `--mounting` | | `in_cabinet`, `baffle` or `bench` |
| `--fir <Fxxxx>` | | Matched-pair verification |
| `--repeat-of <Mxxxx>` | | Repeatability capture |
| `--start-hz` / `--end-hz` | 20 / 20000 | Tweeter-only sweeps are clamped to 800 Hz |
| `--duration-s` | 2.0 | Broadband sweep |
| `--level-dbfs` | -12 | Hard ceiling -6 |
| `--acoustic-timing-ref` | off | Opposite-channel reference chirp |
| `--no-xo-detail` | off | Skip the crossover detail pass |
| `--xo-detail-duration-s` | 4.0 | Detail pass duration |
| `--dac`, `--mic`, `--cal`, `--mic-angle` | | Device and calibration |
| `--plan-only` | off | Print the wiring prompt, play nothing |
| `--confirm-playback` | off | Authorize live playback |

### Evaluation

| Command | Synopsis |
|---|---|
| `null` | `xo null <Mxxxx> --project [--sum <Myyyy>]` reverse-polarity null evaluation |
| `xo-eval` | `xo xo-eval --project --side --state [--crossover] [--position]` crossover frequency, slopes, timing fit, phase tracking |
| `timing-fit` | `xo timing-fit --project --side --state [--crossover] [--position]` relative-delay fit |
| `compare` | `xo compare <A> <B> --project [--position] [--force]` two measurements or two states |
| `verdict` | `xo verdict --project [--side] [--state] [--position]` active state versus parent |
| `problems` | `xo problems --project [--problem-id <Pxxx> --set-status accepted\|wontfix [--note]]` list or update |
| `pair-match` | `xo pair-match --project [--position]` informational L/R analysis |

### Simulation and prediction

| Command | Synopsis |
|---|---|
| `simulate` | `xo simulate --project --state [--drive-vrms]` transfer, `Z_in`/EPDR, part stress |
| `what-if` | `xo what-if --project --parent <Sxxxx> --ops-json <json> [--position]` |
| `sensitivity` | `xo sensitivity --project --state [--metric null_freq_hz] [--band]` |
| `impedance-estimate` | `xo impedance-estimate --project --way <way> [--side left] [--position]` |

### Output

| Command | Synopsis |
|---|---|
| `report` | `xo report --project [--side] [--state] [--out-dir]` Markdown report plus SVG charts (default `<project>/reports`) |
| `pair-fir` | `xo pair-fir --project [--left-state] [--right-state] [--position] [--max-correction-db 3.0] [--target-mode average] [--linear-phase] [--force-ignore-network-fault] [--verify <Fxxxx>]` designs or verifies pair-matching FIR |

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success |
| `1` | Error, or `verify` found the filter unacceptable |
| `2` | `xo validate` found an invalid file; `xo repo-sync` found hygiene findings |
| `3` | `design`, `optimize` or `verify-acoustic` failed its acceptance criteria (live filters are not overwritten) |
