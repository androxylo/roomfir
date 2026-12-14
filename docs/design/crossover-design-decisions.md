# Crossover suite: design decisions

This page records why the `roomfir xo` suite works the way it does. Usage is in the [crossover user guide](../crossover/user-guide.md); the module layout is in [Architecture](../architecture.md). Decisions keep their original D-numbers because commit history, tool descriptions and notes refer to them.

## Goals

- Support passive crossovers for 1 to 3 ways, exactly one driver per way, for two separate speakers (left and right) in one project.
- Describe any practical passive network in YAML: filters of any order, L-pads, series and shunt resistors, notches, Zobels, baffle-step and contour networks, bypassed parts, and an arbitrary netlist escape hatch.
- Track a tree of states (each with one parent) and support "change one thing, measure, keep or revert".
- Make permanent polarity switching (a state change) and temporary inversion (a measurement condition for null tests) both first-class and unambiguous.
- Run null tests for every crossover point.
- Store a descriptive digest for every measurement, including distortion, and recompute only when the analyzer version or relevant config changes.
- Express results as frequency ranges with problems that have a lifecycle, and say with stated confidence whether a change was an improvement.
- Keep every MCP response compact by default.
- Work without a timing reference; features that need cross-measurement phase use a fitted delay and say so.
- Keep the projects repo a complete, reproducible record of the build.

## Non-goals

- Active or DSP crossovers (the schema reserves `kind: active`; nothing implements it).
- Automatic crossover optimization or synthesis. roomfir measures, describes, compares and simulates; the human and the AI decide what to change.
- Full spinorama or CTA-2034 analysis.
- Schematic image input or output. YAML is the interface; an ASCII ladder is rendered for humans.

## Principles

1. YAML is the source of truth and files are append-mostly. States and measurements are immutable; editing a state creates a child state.
2. Raw data is never mutated. Imports are copied and SHA-256 hashed.
3. Facts and evaluation are separate. A digest has a goal-independent facts part and a goal-dependent evaluation part, so changing goals re-evaluates without re-analysis.
4. Output is deterministic and versioned. Derived artifacts record `analyzer_version` and config hashes; identical inputs give byte-identical YAML.
5. Comparisons are guarded. Two measurements are compared only when position, distance, angle, drive level, timing basis and gating are comparable; otherwise roomfir refuses or downgrades confidence and says why.
6. The suite reuses the room-correction analyzers instead of duplicating them.
7. Output is friendly to language models: stable IDs (`S0007`, `M0031`, `P004`, `tweeter.HP.C1`), short enumerations, units in key names, a `summary` beside the numbers, and no unbounded arrays in default responses.

## Decisions

| # | Decision | Rationale |
|---|---|---|
| D1 | No loopback. A regular USB measurement microphone with its own clock is the instrument; by default there is no timing reference. | Typical bench setups have no loopback. Relative phase between separate measurements comes from the null test, the sum, solo magnitudes, minimum-phase reconstruction and a fitted relative delay. An acoustic timing reference stays optional. |
| D2 | One driver per way, at most three ways. | Keeps the model identifiable and the schema small. Multi-driver ways are not planned. |
| D3 | Impedance measurements are not trusted; each driver's impedance is estimated. | The estimate combines the known schematic values with magnitude ratios across repeated measurements that use different parts (states, naked sweeps, series-resistor probes). A DMM-measured Re is the strong anchor; a measured impedance curve is only a weak prior. |
| D4 | Naked-driver sweeps are regular iteration steps. | They anchor network de-embedding and impedance estimation, and serve as a per-session position and level control. |
| D5 | Projects live in a separate repo, never inside the roomfir code repo, and capture everything. | Raw files, full recordings, calibration files, photos, notes, rationale, listening impressions and tool versions make every result reproducible. roomfir auto-commits; pushing only happens on request. |
| D6 | Left and right are separate speakers with their own units, parts, state trees and measurements. | They may differ through tolerance or on purpose. `side` is mandatory everywhere and cross-side parents are rejected. |
| D7 | The implementation order was confirmed and extended with the L/R FIR step. | Historical; each step was mergeable on its own. |
| D8 | The AI tells roomfir where the projects repo is. | The location comes from `--xo-root`, an absolute `project` path or `xo_root`. The only built-in default is `%USERPROFILE%\speaker-projects` on Windows, the primary platform for paths, git and file locking. Elsewhere a missing location is an error. |
| D9 | The projects repo may be public, and auto-commit on every mutating call is confirmed. | roomfir never writes personal or machine data into the repo (absolute paths, user names, host names, device serials other than the microphone and driver serials the user enters). Push only happens through `xo repo-sync`, which scans for hygiene findings first. |
| D10 | An LCR meter is normally available. | Measured values (`measured`, inductor `dcr`, capacitor `esr`) are the expected case. Nominal-only parts are allowed but warned about and get wide priors in the impedance fit. |
| D11 | Tweeter-only sweeps start at 800 Hz, hardcoded. | Naked, probe and solo sweeps of a tweeter protect the driver. This is a compile-time constant with no override, and data below 800 Hz in tweeter-only measurements is invalid. As a consequence the tweeter's fs and Qms are not observable and rely on the datasheet prior; results sensitive to them are flagged as lower confidence. |
| D12 | Left/right matching is not a crossover goal. | Passive parts cannot cheaply chase a mismatch. Pair analysis is informational during crossover work and never affects verdicts, champion promotion or `xo_suggest_next` priorities; the residual is corrected last with FIR convolution filters (`xo pair-fir`). |

Default verdict priorities, highest first: null depth, on-axis flatness, distortion, phase tracking.

## Risks and mitigations

| Risk | Mitigation |
|---|---|
| Phase comparability without a timing reference | Null test and sum as primary evidence; minimum-phase reconstruction with a delay fit, a geometric prior and a confidence; explicit `timing_basis` tags; optional acoustic reference |
| Impedance not identifiable from the data | Parametric model with Re and Thiele-Small priors, per-band confidence intervals, information-ranked probe suggestions, honest "unconstrained" reporting |
| Tweeter damage during naked or solo sweeps | Hardcoded 800 Hz floor, level caps, warning on import |
| Left/right confusion | Mandatory `side`, no cross-side parents, capture prompts that name the side |
| Repo bloat and personal data in a public repo | Git LFS, a 50 MB guard, push only on explicit sync, hygiene scan |
| Microphone position drift corrupting verdicts | Named positions, naked control sweeps per session, timing stability, control-band check, repeatability baseline, confidence labels |
| Gating limits low-frequency validity at 1 m | `gate_valid_above_hz` per measurement; low bands are marked invalid rather than judged |
| YAML ambiguity producing wrong circuits | Strict units, fixed part names per block, ops-versus-state consistency checks, validation warnings, a description echoed after every create |
| Silent recomputation changing history | Versioned cache keys; comparisons record the digest versions they used; refresh is explicit and journaled |
| Token blow-up in MCP responses | `detail` levels, band filters, capped lists, decimated curves |
| Windows file locking, CRLF, credential prompts | Retrying atomic replace, exclusive lock, `.gitattributes`, non-interactive git with timeouts |
| `serde_yaml` is unmaintained | YAML I/O is isolated behind `store` helpers so a replacement is local |

## Open question

Real REW sessions (naked, solo, sum and reverse-null at 1 m, no timing reference, ideally both sides) are wanted as regression fixtures. Until they arrive, tests use synthetic data.

## Deferred extensions

- Near-field, port and far-field merge with baffle-step diffraction modelling for a full-range predicted response.
- Off-axis sets giving listening window, early reflections, power response, directivity index (a CTA-2034 subset) and vertical lobing analysis at each crossover.
- Active or DSP crossover states (`kind: active` with biquads or FIR per way) reusing the same measurement and comparison engine, with export to the player's convolution.
- Optimizer suggestions: a constrained search over E-series values using the sensitivity ranking, presented as candidates while the human or AI still applies one change at a time.
- Handoff from a finished crossover project to room-correction `design_filters`, with speaker-specific topology hints replacing the auto-detected topology.
- Multi-driver ways are not planned (D2).
