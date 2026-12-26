# Room correction

This guide covers the stereo room-correction pipeline: reading measurements, designing FIR filters, verifying them (offline and acoustically), the closed-loop optimizer, calibration, room geometry and safety. Flag-level detail is in the [CLI reference](cli-reference.md); every command has an MCP twin listed in the [MCP reference](mcp-reference.md#room-correction-tools). Config keys are in [Configuration](configuration.md).

## Workflow overview

```
measure (REW .mdat / WAV / live capture)
  -> inspect          what is wrong with the room?
  -> design           FIR filters at 352.8 kHz and 384 kHz + ap.room_profile bundle
  -> verify           offline: audiophile-player-dsp UPOLS convolver checks on the WAV
  -> verify-acoustic  closed loop: sweeps with filters bypassed and active
  -> optimize         iterate design + verification (recursive refinement)
  -> room-report      Markdown report with 5 SVG charts
```

## Inputs

| Input | Notes |
|---|---|
| REW `.mdat` | Parsed natively in pure Rust. Provides impulse responses, harmonic distortion (`H2`-`H9`, THD), embedded calibration state (used for the double-calibration guard) and timing-reference metadata. |
| Mono IR `.wav` | One file per channel. Pass `--timing-ref` when the files share an acoustic or loopback timing reference. |
| REW FR `.txt` | Frequency-response fallback. |
| Live capture | `roomfir capture` produces `L_mic.wav`, `R_mic.wav` and `capture_report.json`. |

## Inspect

```bash
roomfir inspect measurement.mdat [--config roomfir.toml] [--json]
```

Reports per channel: 2-way versus 3-way topology, dual sub-100 Hz resonances and a sub-50 Hz mode, low-frequency roll-off, CSD decay ridges, harmonic-distortion peaks, position-dependent and non-minimum-phase nulls (guarded bins), and left/right alignment. Calibration and geometry flags are accepted so the inspection matches what `design` will see.

## Design

```bash
roomfir design measurement.mdat [--out filters] [--config roomfir.toml] [--json]
```

### What the design does

- **Adaptive target curve.** Flat mids and treble, a psychoacoustic bass shelf (`bass_bump_db`, default +3 dB, with `prefer_cuts` anchoring to save headroom), a natural low-frequency roll-off guard, and bass-resonance (anti-boom) attenuation. Below 100 Hz bass is treated as omnidirectional: each channel gets an independent low-frequency capability target with smooth power-sum compensation, while stereo targets stay matched at 100 Hz and above (`asymmetric_sub100_target`). An optional `inter_resonance_bump_db` lifts the valley between two sub-100 Hz resonances.
- **Penalties.** Decay (CSD) and perceptually weighted harmonic-distortion penalties reduce correction where it would sound worse, and block boosts above a score threshold. See `[penalties]`.
- **Minimum-phase Kirkeby inversion** with boost and cut caps (C3), a natural `-6 dB` low-frequency roll-off guard, a guard for non-minimum-phase and position-dependent nulls (C4), L/R level matching, and conditional integer-sample delay folding at `8fS` (C6). `--delay-us` overrides the L/R delay (positive delays Left, negative delays Right).
- **Optional crossover phase linearization** (`--crossover-phase`, `--crossover-hz`): a smooth all-pass excess-phase correction around the detected speaker crossover.
- **Direct synthesis at both rates.** `352,800 Hz` and `384,000 Hz` filters are synthesized independently using `audiophile-player-dsp`'s audited cepstrum, with exact ultrasonic flatness above the measurement band (C7) and exact realized `G_c` / `L1` parity with `audiophile-player-dsp`. `--taps` overrides the tap count (power of two in 16,384-1,048,576; default 524,288). `--format f32` writes 32-bit float instead of the default `f64`.

### Acceptance criteria

The staged filters are measured directly (not predicted) before publishing.

| ID | Checks |
|---|---|
| C1 | Magnitude error versus target, above and below the Schroeder frequency (250 Hz by default) |
| C2 | Spatial (multi-position) error across listening seats |
| C3 | Maximum realized boost, including below the low-frequency band |
| C4 | Boost into guarded nulls |
| C5 | Pre-ringing (energy before the folded causal onset) |
| C6 | L/R level difference and realized L/R arrival-delay error |
| C7 | Ultrasonic flatness at 352.8 kHz and 384 kHz |

`design` publishes atomically. If any of C1-C7 fails, live filters are not touched and the exit code is `3`; `--allow-fail` publishes anyway.

### Output: the room-profile bundle

The output directory (default `./filters`, so the latest filters keep stable names) holds the suite room-profile bundle. The exporter writes schema `ap.room_profile/2`; the `/1` layout is still the one named in CLI help text.

| File | Content |
|---|---|
| `profile.yaml` | Profile metadata, including the input source and embedded configuration |
| `ir_352800.f64.wav`, `ir_384000.f64.wav` | Stereo FIR filters |
| `curve.csv` | Correction curve |
| `peak_expansion.csv` | 31-band transient peak-expansion stress contract |
| `report.md` | Design report |
| `overlays/*.txt` | FR overlay text files (importable by REW) |

## Verify (offline)

```bash
roomfir verify ./filters/ir_384000.f64.wav [--json]
```

Runs the WAV through `audiophile-player-dsp`'s UPOLS convolver and checks exact `G_c` parity, L1 norm, active taps, worst 1/3-octave transient peak expansion and a deterministic content hash. Exit code `1` on failure.

## Acoustic self-verification

`verify-acoustic` plays calibrated Farina exponential sine sweeps through the profile under test and measures what the room actually does. Sweeps cover `L`, `R` and `Both` channels, each with filters bypassed (`Bypass`) and active (`FilterActive`), which makes the MCP tool description's "6-pass" run.

```bash
roomfir verify-acoustic --profile ./filters --simulate-seed --json                    # simulated
roomfir verify-acoustic --profile ./filters --cal-vertical umik_90deg.txt --confirm-playback   # live
```

### Simulated versus live

| Mode | Flag | Hardware | Use |
|---|---|---|---|
| Simulated | `--simulate-seed` | none | Deterministic loopback against the seed room impulse responses; CI and dry runs |
| Live | `--confirm-playback` | WASAPI Exclusive DAC + UMIK-1 | Real room measurement |
| Live through player | `--through-player` | as live | Routes sweeps through `audiophile_player`'s full AudioPipeline (upsampler, headroom, UPOLS, quantizer) |

Live sweeps are played through `audiophile-player-output-win` (WASAPI Exclusive) and captured with `audiophile-player-capture`. The dual `0` / `90` degree microphone calibration is applied in the impulse-response domain.

### Tests

| Test | Checks |
|---|---|
| T1 | Bypass sanity versus the seed measurement (40 Hz - 10 kHz) |
| T2 / C8 | Filter-active response versus the independent target |
| T3 | Realized correction delta (active minus bypass) versus the predicted FIR curve |
| T4 / acoustic C5 | Pre-ringing and excess group delay on the active impulse responses |
| T5 | Room reflections (ETC), plus optional shoebox `[geometry]` comparison |
| T6 / acoustic C6 | L/R 1/3-octave level match and arrival delay |
| T7 | Stereo sum versus incoherent power sum (comb-null detector) |
| T8 | Harmonic distortion (H2/H3/THD) and zero capture clipping |
| T9 | Headroom and playback overs |
| C9 | Aggregate verdict; the exit code is `0` on PASS and `3` on failure |

Tolerances come from `[verify]` (`t1_bypass_tol_db`, `t6_lr_level_tol_db`, ...). Results are published atomically as `verify_report.json`, `verify_report.md`, vector SVG charts and `overlays/` files in `--out` (default: the profile directory).

## Optimizer

```bash
roomfir optimize --seed measurement.mdat --simulate-seed        # or --confirm-playback for live
```

`optimize` runs a recursive, self-improving loop: design from the seed measurement (iteration 0), sweep, measure the residual, damp it and redesign. It refines both magnitude and 3-way/2-way crossover phase, publishes the best profile to `--out` (default `./filters`) and writes `experiment_report.md`.

| Flag | Default | Range |
|---|---|---|
| `--iterations` | 3 (baseline plus up to 2 refinements) | 1-6 |
| `--mag-damping` | 0.55 | 0.05-0.95 |
| `--phase-damping` | 0.50 | 0.0-0.95 |

Without `--allow-fail`, strict offline C1-C7 failures prevent publishing; with real-room reflections you may want `--allow-fail`.

## Room report

```bash
roomfir room-report --profile filters --mic-angle 90 --through-player --confirm-playback
roomfir room-report --profile filters --offline          # no sweeps
roomfir room-report --profile filters --simulate-seed    # hardware-free
```

Writes `speakers_room_report.md`, `speakers_room_report.json` and five SVG charts under `<profile>/room_report` (override with `--out`): final speaker response, dampened room resonances, H2/H3 distortion, CSD room waterfall and crossover excess group delay. See the [sample report](../samples/room_report/speakers_room_report.md). `--title` customizes the heading.

## Microphone calibration (0 and 90 degrees)

roomfir uses two calibration files for a UMIK-1 class microphone: `0` degrees (direct, on-axis) and `90` degrees (vertical, the listening-position orientation). The `90` degree file is selected by default (`default_mic_angle_deg = 90.0`).

```toml
[calibration]
direct_path = "samples/calibration/usb-mic-example/7211809.txt"
vertical_path = "samples/calibration/usb-mic-example/7211809_90deg.txt"
default_mic_angle_deg = 90.0
```

- Relative paths resolve against the TOML file's directory.
- `inspect`, `design`, `capture`, `verify-acoustic`, `optimize` and `room-report` honour the config. `--cal-direct` and `--cal-vertical` override per run; `inspect` and `design` also accept `--cal` as a legacy fallback for both angles.
- REW `.mdat` files that already embed calibration are protected by a double-calibration guard; `--force-cal` applies the external file anyway.
- `[verify]` has its own `cal_direct_path` and `cal_vertical_path`; `[calibration]` takes precedence.
- Sample UMIK-1 files ship in `samples/calibration/usb-mic-example/`.

## Room geometry and multi-position measurement

A shoebox room model feeds reflection analysis (T5) and measurement planning. Define it in `[geometry]` or override per run with `--room-dims W,D,H`, `--speaker-l X,Y,Z`, `--speaker-r X,Y,Z`, `--listener X,Y,Z` and `--surface-absorption` (all coordinates in metres from the front-left-floor corner; CLI flags override TOML). Ranges and the example are in [Configuration](configuration.md#geometry).

- **`plan-measurements`** produces a physics-grounded multi-position microphone plan with exact coordinates and a pass budget. Goals: `spatial-average` (default), `null-localization`, `modal-mapping`, `reflection-check`, `comprehensive`; `--null-hz` lists flagged null frequencies to localize.
- **`panel-experiment-plan`** ranks greedy acoustic-panel candidate locations from geometry and baseline IRs and persists state (default `panel_experiment.json`); `--round` selects the greedy round and `--max-candidates` (1-6, default 4) limits candidates.
- **`panel-experiment-record`** ingests baseline (panel parked) versus candidate (panel placed) measurements, scores empirical improvement and updates the ranking.
- `capture` and `verify-acoustic` record a `--position-label` and/or `--position X,Y,Z` for each microphone placement.

## Safety

Live commands seize the DAC in WASAPI Exclusive mode and play loud sweeps.

- `--confirm-playback` is required for any live playback (`capture`, live `verify-acoustic`, `optimize`, `room-report`). Without it, commands refuse. MCP tools require `confirm_playback=true`.
- Sweep level is capped by `verify.max_sweep_level_dbfs` (default -6 dBFS; valid range -40 to -1), and `verify.sweep_level_dbfs` must not exceed it. `--level-dbfs` overrides the configured level for a run and is subject to the same validation.
- `--playback-gain-db` must be 0 or negative (default -3) and is applied identically to bypass and active passes.
- Use `roomfir devices` to list DACs and microphones before playing; `--dac` and `--mic` filter by name substring.
- `design`, `optimize` and `room-report` never overwrite live filters on failure unless `--allow-fail` is given.
- For passive speakers, see the [tweeter protection rules](crossover/measurements.md#tweeter-safety-d11).
