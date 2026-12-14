# Crossover YAML language

Crossover circuits and projects are described in YAML. Two documents matter:

| File | Schema id | Purpose |
|---|---|---|
| `project.yaml` | `roomfir.xo_project/1` | Identity, sides, drivers, crossover targets, goals, positions |
| `states/Sxxxx.yaml` | `roomfir.xo_state/1` | One immutable circuit snapshot |

JSON Schemas (Draft 2020-12) are available with `roomfir xo schema project|state|measurement` and as MCP resources `roomfir://xo/schema/{project,state,measurement}`. The MCP resource `roomfir://xo/language-reference` carries runnable examples (2-way LR4, 2-way LR2 with inverted tweeter, 3-way with notch + BSC + Zobel, netlist escape hatch). Validate any file with `roomfir xo validate <file> [--project project.yaml]` or the `xo_state_validate` tool. Unknown keys are rejected everywhere.

## Values and units

Component values are strings with SI prefixes. Bare numbers are rejected for component values because ambiguity is worse than verbosity.

| Quantity | Accepted forms | Canonical output |
|---|---|---|
| Resistance | `3.3R`, `3R3`, `3.3ohm`, `3.3Ω`, `1k5`, `1.5k` | `3.3R`, `1.5kR` |
| Inductance | `0.82mH`, `820uH`, `820µH`, `0m82H` | `0.82mH` |
| Capacitance | `6.8uF`, `6u8`, `6.8µF`, `680nF`, `4n7` | `6.8uF` |
| Frequency | `2200Hz`, `2.2kHz` | `2200Hz` |
| Power | `10W` | `10W` |
| Tolerance | `5%`, `1%` | `5%` |

Values parse into `f64` base units and keep their original text for display. Non-positive and non-finite values are errors.

## Parts

A part is a two-terminal element. The minimal form has one key (`R`, `L` or `C`). Optional keys carry physical identity and parasitics:

```yaml
C1:
  C: 6.8uF                 # nominal
  measured: 6.71uF         # LCR-meter value; simulator and impedance fit prefer it
  tolerance: 2%
  esr: 0.02R               # optional parasitic
  voltage: 250V
  part: "Jantzen Cross Cap 6.8uF/400V"   # free-text brand/model
  inventory_id: INV-014    # link to library/parts/inventory.yaml
  note: "bypassed with 0.1uF in S0009"
L1:
  L: 0.82mH
  dcr: 0.28R               # inductor DC resistance (strongly recommended)
  core: air                # air | ferrite | iron | laminated
  wire_awg: 18
R1:
  R: 3.3R
  power_w: 10              # plain number, watts
  type: wirewound          # free text
```

Other part keys: `bypassed: short|open` (temporary experiment; the part stays in the file). LCR-measured values (`measured`, inductor `dcr`, capacitor `esr`) are the expected case; nominal-only parts are accepted with a warning and get wide priors in the impedance fit.

Composite impedances (notches, Zobels, contours) nest with `series:` and `parallel:` lists:

```yaml
N1:
  series:                  # R-L-C in series (classic series-notch branch)
    - { R: 2.2R }
    - { L: 0.10mH, dcr: 0.15R }
    - { C: 10uF }
```

## Network model

Each way's `network:` is an ordered list **from the amplifier towards the driver**. An element is a block or a raw ladder element:

- `series: <impedance>` sits in the hot signal path.
- `shunt: <impedance>` connects the hot path to return at the current position.
- Raw elements may carry `id`, `intent` and `bypassed`.

Practical passive crossovers (filters, L-pads, notches, Zobels, BSC, contour, compensation) are all ladders. Blocks are sugar that expand deterministically into ladder elements with stable component paths such as `tweeter.HP.C1` (`<way>.<block_id>.<part_name>`).

Non-ladder topologies (bridged-T, lattice all-pass, parts between non-adjacent nodes) use the `netlist` escape hatch, a 2-port from `in` to `out` that can appear anywhere in the list:

```yaml
network:
  - netlist:
      id: AP1
      nodes: [in, n1, n2, out, gnd]        # in = way input, out = driver +, gnd = return
      parts:
        - { id: C1, between: [in, n1], C: 4.7uF }
        - { id: L1, between: [n1, gnd], L: 0.5mH }
        - { id: R1, between: [in, out], R: 8R }
        - { id: C2, between: [n1, out], C: 4.7uF }
```

## Block catalog

Every block has a required `id` (unique within its way), a `parts` map (part name to part spec) and an optional `intent` string. Part names are fixed per block type so paths stay stable.

| Block | Parameters | Parts | Expands to (ladder, in order) |
|---|---|---|---|
| `lowpass` | `order: 1..4`, optional `topology` | `L1`, `C1`, `L2`, `C2`... up to `order` | series L1, shunt C1, series L2, shunt C2 |
| `highpass` | `order: 1..4`, optional `topology` | `C1`, `L1`, `C2`, `L2`... | series C1, shunt L1, series C2, shunt L2 |
| `series_resistor` | `role: pre_filter \| post_filter \| level` | `R` | series R |
| `shunt_resistor` | | `R` | shunt R |
| `lpad` | | `series`, `shunt` | series `series`, shunt `shunt` |
| `notch` | `kind: series_shunt \| parallel_series`, `target_hz` (info) | `R`, `L`, `C` | `series_shunt`: shunt (R+L+C in series), a trap to ground. `parallel_series`: series (R ‖ L ‖ C) |
| `zobel` | | `R`, `C` (optional `R2`, `L2` for the extended form) | shunt (R+C) [‖ (R2+L2)] |
| `impedance_comp` | `target: fs \| le`, `target_hz` | `R`, `L`, `C` (fs) or `R`, `C` (le) | shunt R+L+C or R+C |
| `bsc` | `target_db` (info) | `L`, `R` | series (L ‖ R) |
| `contour` | `kind: series_rc \| series_rl` | `R`, `C` or `R`, `L` | series (R ‖ C) or (R ‖ L) |
| `bypass_cap` | | `C` | parallels the immediately preceding series element |
| `jumper` | `mode: short \| open` | none | series 0 ohm or series open, to bypass a stage without deleting it |

`topology` on `lowpass`/`highpass` is a space-separated element string whose length must equal `order` (for example `"L C L C"`). Orders above 4 use raw ladder elements. `polarity` is not a block; it is a way-level field.

`alignment_intent` (on a way, a filter block, or a project crossover) states the intended **acoustic** result: `LR4@2200Hz`, `LR2@2200Hz`, `BW3@2500Hz`, `Bessel2@1800Hz` or `custom`. It is informational except that it sets the expected phase relationship at the crossover for null-test interpretation ([Evaluation](evaluation.md#null-test)).

### Expand, describe, diff

- **expand** gives the canonical ladder with full component paths and deterministic ordering.
- **describe** (`xo state describe`, `xo_state_get`) renders natural language plus an ASCII ladder, for example "Tweeter (inverted, intent LR4 @ 2.2 kHz): 1.5 ohm series resistor (pre-filter) -> 3rd-order high-pass [...] -> L-pad [...]". Corner and attenuation numbers are closed-form approximations and are tagged as such.
- **diff** (`xo state diff`, `xo_state_diff`) computes structural ops between any two states, including across sides.

## State files

```yaml
schema: roomfir.xo_state/1
id: S0004
side: left                           # left | right; parent must be on the same side
title: "Tweeter L-pad series 3.9R -> 3.3R"
parent: S0003
based_on: null                       # cross-side origin (set by state mirror)
asymmetry_reason: null               # why this side intentionally differs from the other
rationale: >                         # why this change was chosen (AI or human)
  P001 (2-5 kHz shelf -1.0 dB) is a level mismatch, not a phase issue.
created: 2026-12-11T14:02:00Z
author: mcp                          # mcp | cli | human
tags: [level-trim]
status: active                       # active | abandoned (default active; omitted when active)

change:                              # absent only on root states
  summary: "Raise tweeter level ~0.8 dB to fill the 2-5 kHz shelf"
  ops:
    - op: set_value
      target: tweeter.lpad.series
      from: 3.9R
      to: 3.3R
  hypothesis: >
    Tweeter passband +0.8 dB; 2-5 kHz shelf closes; null depth unchanged or better.
  expected:                          # machine-checkable expectations
    - { measurement_kind: summed, band_hz: [2000, 5000], metric: level_mean_db, direction: up, amount_db: 0.8, tolerance_db: 0.4 }
    - { measurement_kind: null_reverse, metric: null_depth_db, direction: not_worse }
  batch_reason: null                 # required to silence the multi-op warning

kind: passive                        # passive; active is reserved and not implemented
ways:
  woofer:
    driver: woofer                   # key into project.yaml drivers
    polarity: normal                 # normal | inverted
    alignment_intent: LR4@2200Hz
    network:
      - block: lowpass
        id: LP
        order: 2
        parts:
          L1: { L: 0.82mH, dcr: 0.28R, core: air }
          C1: { C: 6.8uF }
      - block: notch
        id: N1
        kind: series_shunt
        target_hz: 4700
        intent: "suppress cone breakup peak at 4.7 kHz"
        parts:
          R: { R: 2.2R }
          L: { L: 0.10mH, dcr: 0.15R }
          C: { C: 10uF }
  tweeter:
    driver: tweeter
    polarity: inverted
    alignment_intent: LR4@2200Hz
    network:
      - { block: series_resistor, id: RS, role: pre_filter, parts: { R: { R: 1.5R, power_w: 10, type: wirewound } } }
      - block: highpass
        id: HP
        order: 3
        parts:
          C1: { C: 8.2uF }
          L1: { L: 0.33mH, dcr: 0.40R }
          C2: { C: 22uF }
      - block: lpad
        id: lpad
        parts:
          series: { R: 3.3R }
          shunt:  { R: 10R }
```

`expected.direction` is one of `up`, `down`, `closer_to_zero`, `not_worse`, `unchanged`.

### Polarity

- `ways.<w>.polarity` is the wiring of the driver terminals relative to the network output: `normal` sends network `out` to driver `+`, `inverted` sends it to `-`. Changing it permanently is the `set_polarity` op.
- A measurement may declare `polarity_override: { tweeter: inverted }`, relative to the state and valid for that measurement only. It is stored against the unchanged state, so null tests do not create states.
- Digests always record the **effective polarity** per way (state XOR override).
- The electrical phase of the network itself (for example the 180 degrees of a 2nd-order pair) is not polarity; it comes from the transfer function and `alignment_intent`.

### 3-way specifics

Ways are typically `woofer`, `mid`, `tweeter`; the mid usually has both a `highpass` and a `lowpass` block (list order gives the band-pass). `project.yaml` lists crossover points as pairs (`between: [woofer, mid]`, `between: [mid, tweeter]`); each gets its own targets, band region, null tests and problems. Pairwise measurements (`pair_sum`, `null_reverse` with two active ways) are the default for 3-way null tests, with the third driver disconnected.

## States and change ops

Lifecycle:

1. `xo init` creates `project.yaml` and a baseline state per side (`S0001` left, `S0002` right, mirrored from the left unless a separate YAML is supplied).
2. `xo state create` (`xo_state_create`) applies ops to a parent, validates, writes `Sxxxx.yaml` and by default activates it. `--from-yaml` (`xo_state_create_from_yaml`) accepts a full state YAML and computes `change.ops` for you.
3. States are never edited. The only mutable fields are `status` (`abandoned`, via `state abandon`) and `notes`, both journaled. Abandoned states cannot be promoted.
4. `active_state` is what is soldered now; new measurements default to it. `state promote` sets the `champion_state`.
5. Revert with `state activate <earlier>` (re-solder the old circuit; later measurements attach to it) or by creating a child with no ops (`--allow-noop`).

### Change ops

| `op` | Fields | Notes |
|---|---|---|
| `set_value` | `target`, `from` (optional, verified against parent), `to` | Value change for R/L/C and `dcr`/`esr` |
| `replace_part` | `target`, `part` (a full part spec) | Different physical part, same or different value |
| `set_polarity` | `way`, `to: normal \| inverted` | Permanent flip |
| `add_block` | `way`, `after: <block_id> \| start \| end` (default `end`), `block` | |
| `remove_block` | `way`, `block_id` | |
| `replace_block` | `way`, `block_id`, `block` | |
| `bypass` | `target` (block or part path), `mode: short \| open` | Keeps the part, marks it bypassed |
| `unbypass` | `target` | |
| `set_param` | `target` (block), `key`, `to` | For example filter `order` or `topology` |
| `move_block` | `way`, `block_id`, `after` | |
| `set_intent` | `target` (way or crossover), `alignment_intent` | No circuit change; evaluation only |
| `add_way` | `way`, `spec` | |
| `remove_way` | `way` | |
| `set_driver` | `way`, `driver` | |

Consistency contract: `apply(parent, ops)` must equal the state after expansion, ignoring metadata. The validator enforces it, so the diff you reason about is exactly what changed.

One change at a time: the playbook and `xo suggest` push single-op states. Multi-op states are allowed but warn, and verdicts are labelled `attribution: multi_change_ambiguous` unless `change.batch_reason` is given.

### Left and right

- Each side has its own state tree, `active_state` and `champion_state`; a state's `parent` is always on the same side.
- Typical flow: iterate on one side, then copy to the other with `xo state mirror --from S0007 --to-side right` (`xo_state_mirror`). The new state is a child of the right side's active state with `based_on: S0007`. By default the right side keeps its own `measured` values and `inventory_id`s where the nominal value is unchanged; `--copy-measured` (`copy_measured: true`) copies the source's instead.
- Sides may legitimately differ (tolerance, driver variance, placement). `state diff` works across sides, and `asymmetry_reason` documents intended differences.
- Measurements, comparisons, problems and impedance estimates are all per side. Pair analysis is the only cross-side evaluation and is informational ([Evaluation](evaluation.md#leftright-pair-analysis)).

## Validation

Errors (rejected):

- Unknown schema or version; missing `id`; unknown parent (except the root); a cycle in the parent chain.
- More than 3 ways, a way referencing an unknown driver, or one driver used twice.
- Missing `side`, or a parent on the other side (use `based_on` for cross-side derivation).
- A block missing a required part, an unknown part name, a duplicate block id in a way, `order` out of range, or `topology` length different from `order`.
- Unparseable values or the wrong unit for a key (`C: 3.3R`); non-positive values (except `jumper`); NaN or infinity.
- Netlist problems: unknown node, floating node, a part shorted between identical nodes, `in`/`out`/`gnd` missing.
- `change.ops` that do not reproduce the state from its parent.

Warnings (accepted, reported):

- Parts without `measured` (one aggregated warning per state; the impedance fit widens its priors).
- An inductor without `dcr`; an electrolytic in the signal path without `esr`; a tweeter pre-filter resistor without `power_w`.
- More than one op in `change.ops`, unless `batch_reason` is given.
- `alignment_intent` inconsistent between the two ways sharing a crossover.
- A notch `target_hz` more than a third of an octave from `1/(2π√LC)`.
- Implausible values (tweeter series C over 100 µF, woofer series L over 10 mH, Zobel R below half of Re, ...).

## project.yaml

```yaml
schema: roomfir.xo_project/1
name: "Bookshelf 2-way v2"
created: 2026-12-11
description: "Vented 18 L, 6.5in woofer + 1in dome"
sides: [left, right]
active_state:   { left: S0004, right: S0002 }
champion_state: { left: S0003, right: S0002 }

speaker:
  ways: [woofer, tweeter]
  cabinet: { type: vented, volume_l: 18, tuning_hz: 48, baffle_w_mm: 210, baffle_h_mm: 360 }

drivers:                                       # per way: model data plus physical units per side
  woofer:
    model: "SB Acoustics SB17NRX2C35-8"
    role: woofer                               # woofer | midrange | tweeter | fullrange
    library: library/drivers/sb-acoustics-sb17nrx2c35-8
    nominal_impedance_ohm: 8
    datasheet: { re_ohm: 5.8, le_mh: 0.35, fs_hz: 37, qms: 3.1, qes: 0.43 }   # priors for the impedance fit
    baffle_position_mm: { x: 105, y: 110 }
    acoustic_depth_mm: 22                      # acoustic centre behind the baffle (prior for the timing fit)
    units:
      left:  { serial: "A1022", re_dmm_ohm: 5.84 }   # DMM Re is the strong anchor for impedance estimation
      right: { serial: "A1027", re_dmm_ohm: 5.79 }
  tweeter: { ... }                             # same shape

crossovers:                                    # one per adjacent pair
  - id: X1
    between: [woofer, tweeter]
    target_hz: 2200
    tolerance_oct: 0.2                         # default 0.2
    alignment_intent: LR4
    min_null_depth_db: 20                      # default 20

goals:
  target: { kind: tilt, tilt_db_per_oct: -0.3, ref_band_hz: [300, 3000] }   # kind: flat | tilt | curve_file
  tolerance_db: 1.5                            # default 1.5
  priorities: [null_depth, on_axis_flatness, distortion, phase_tracking]    # default order; drives verdict weighting
  distortion_limits:
    thd_pct: { "200-2000": 1.0, "2000-20000": 0.5 }
    h3_dbc_max: -50
  pair_match:                                  # informational only; never affects verdicts
    tolerance_db: { "200-5000": 0.5, "5000-20000": 1.0 }
    xo_tolerance_oct: 0.05

band_plan: auto                                # auto | explicit list of {id, name, range_hz, rationale}

measurement:
  reference_drive_vrms: 2.83                   # default 2.83
  timing_default: none                         # none | estimated | acoustic
  mic: library/mics/umik1-7211809
  default_position: P1
  positions:
    P1:  { description: "tweeter axis, 1.0 m", distance_m: 1.0, axis: tweeter, h_deg: 0, v_deg: 0 }
    NFW: { description: "woofer near-field", nearfield: true, axis: woofer }
  repeatability:                               # filled by roomfir from repeat and naked-control measurements
    left:  { P1: { static: null, repositioned: null } }
```

`cabinet.type` is one of `sealed`, `vented`, `open_baffle`, `transmission_line`, `passive_radiator`, `horn`, `custom`. `project.yaml` paths are relative to the project folder, or to the repo root when prefixed with `library/`. Update goals, crossovers, positions or drivers on an existing project with `xo_project_update` (journaled; it marks affected evaluations stale).

### Band plan

`band_plan: auto` derives contiguous bands from the crossover targets and is shared by digest and evaluation. For a 2-way at 2.2 kHz:

| Band | Name | Range | Note |
|---|---|---|---|
| B1 | `lf` | 20 - 200 Hz | Near-field/port merged or gated-invalid at 1 m |
| B2 | `woofer_passband` | 200 Hz - fx/2 | |
| B3 | `xo:X1` | fx/2 - 2·fx (1.1-4.4 kHz) | Crossover region, 2 octaves |
| B4 | `tweeter_passband` | 2·fx - 10 kHz | |
| B5 | `air` | 10 - 20 kHz | |

A 3-way has two `xo:` bands; overlapping regions are clipped. The band-plan hash is part of the evaluation cache key.
