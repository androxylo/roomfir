# Crossover measurements

Every crossover measurement is stored with its full context: which state, which drivers were connected, polarity overrides, mic position, drive level, timing basis and gating. Raw files are kept and content-hashed (`raw/<sha256>.<ext>`), so the same file imported twice is stored once.

## Measurement kinds

| `kind` | Active ways | Purpose |
|---|---|---|
| `driver_solo` | exactly 1 | One driver through its network, others disconnected. Basis for acoustic slopes, crossover point and summation prediction. |
| `pair_sum` | 2 adjacent | 3-way pairwise sum with the third driver disconnected. |
| `summed` | all | The real speaker response. |
| `null_reverse` | 2 adjacent (or all, for a 2-way) | A sum with one driver's effective polarity flipped relative to the design. |
| `driver_naked` | exactly 1, no network | Raw driver response wired straight to the amp: session control, network de-embedding, impedance estimation. |
| `naked_probe` | exactly 1, known series R | Acoustic impedance probe. |
| `impedance` | all or 1 | Electrical impedance (REW export or `.zma`). A weak prior only; roomfir does not trust measured impedance. |
| `distortion` | any | Dedicated distortion run (higher drive, stepped sine); the digest focuses on H-curves. |
| `nearfield`, `port` | 1 | Stored and digested; merging is a future extension. |
| `off_axis` | any | Horizontal/vertical angle; stored and digested. |

## Metadata (`measurements/Mxxxx/meta.yaml`, `roomfir.xo_measurement/1`)

```yaml
schema: roomfir.xo_measurement/1
id: M0031
side: left
state: S0004                # absent for driver_naked / naked_probe (no network involved)
session: SE0007             # groups measurements without mic/speaker repositioning
taken: 2026-12-11T14:20:00Z
kind: null_reverse
active_ways: [woofer, tweeter]
inactive_handling: disconnected      # disconnected | shorted (shorting can change shared-node networks)
polarity_override: { tweeter: normal }   # state says inverted -> effective normal -> reverse null
effective_polarity: { woofer: normal, tweeter: normal }
crossover: X1                        # required for null_reverse / pair_sum
position: P1
angle: { h_deg: 0, v_deg: 0 }
drive: { vrms: 2.83, sweep_dbfs: -12 }
timing: { reference: none, ref_speaker: null }   # none | estimated | acoustic
gating: { window_ms: 5.0 }           # optional; otherwise inferred from the first reflection
sweep: { start_hz: 10, end_hz: 24000, length_s: 6 }
mounting: null                       # in_cabinet | baffle | bench (naked/probe only)
probe: null                          # { R: 10R, measured: 9.96R } for naked_probe
fir: null                            # FIR id when verifying a matched pair
source: { file: raw/3f9a...e1.mdat, sha256: 3f9a...e1, entry_index: 7, original_name: "S4 null tw normal 1m", format: mdat }
mic: { cal: embedded, angle_deg: 0 }
conditions: { temp_c: 22.5, grille: off, notes: "" }
repeat_of: null                      # set for repeatability captures
warnings: []
```

IDs are allocated monotonically per project under a lock and never reused; they are global across sides, and each object carries its `side`.

## Import

Supported sources: REW `.mdat` (one file often holds a whole session), mono IR `.wav`, REW FR `.txt` (magnitude and optional phase), `.frd` and `.zma`.

1. **List** what is inside a file: the `xo_measurement_list_source` MCP tool lists entries (index, name, sample rate, has IR, has distortion, calibration state) with proposed mappings. (There is no CLI equivalent.)
2. **Import** with explicit mappings:

```powershell
roomfir xo import --project my-2way session.mdat --mappings-json '[
  {"entry_index":7,"side":"left","state":"S0004","kind":"null_reverse","active_ways":["woofer","tweeter"],
   "polarity_override":{"tweeter":"normal"},"crossover":"X1","position":"P1"}]'
```

Mapping fields: `entry_index` (default 0; legacy alias `rew_index`), `side` and `position` and `kind` and `active_ways` (required), `state`, `session`, `inactive_handling`, `polarity_override`, `crossover`, `angle`, `drive`, `timing`, `gating`, `mounting`, `probe`, `fir`, `conditions`, `repeat_of`.

Imports copy the file into `raw/`, hash it, write `meta.yaml`, compute the digest immediately and reconcile the problems ledger. Tweeter-only measurements are subject to the [D11 rules](#tweeter-safety-d11) on import.

## Live capture

```powershell
roomfir xo capture --project my-2way --side left --state S0003 --kind summed --ways woofer,tweeter --position P1 --confirm-playback
roomfir xo capture --project my-2way --side left --state S0003 --kind null_reverse --ways woofer,tweeter --crossover X1 --polarity-override tweeter=normal --plan-only
```

`xo capture` / `xo_measurement_capture` plays a single-channel sweep through the WASAPI Exclusive DAC and records with the calibrated USB mic (`audiophile-player-output-win`, `audiophile-player-capture`), then stores the full mic recording, `capture.yaml`, the IR and the digest. `--plan-only` prints the bench wiring prompt without playing audio.

| Setting | Default | Notes |
|---|---|---|
| Sweep range | 20 Hz - 20 kHz | `--start-hz`, `--end-hz`; tweeter-only sweeps are clamped to 800 Hz |
| Broadband duration | 2.0 s | `--duration-s` (0.1-60 s; capped at 8 s per pass whenever a tweeter is active) |
| Level | -12 dBFS | `--level-dbfs`; hard ceiling -6 dBFS, not overridable |
| Playback gain | -3 dB | |
| Two-pass crossover detail sweep | on | `--no-xo-detail` skips it; `--xo-detail-duration-s` default 4.0 s (0.2-60 s); capped at 8 s per pass whenever a tweeter is active to limit thermal dwell; combined passes may not exceed 60 s |
| Acoustic timing reference | off | `--acoustic-timing-ref` plays a reference chirp from the opposite channel |

The detail pass re-sweeps the crossover region for more SNR and is spliced into the broadband IR only when it agrees on 1/6-octave-smoothed, acoustically gated responses: it is rejected (and the clean broadband IR kept) if its median level offset exceeds `±0.5 dB` (or `±3σ` when project repeatability σ is known, capped at 1.0 dB), if its smoothed mismatch exceeds the gate, or if its SNR is more than 3 dB lower. In non-locked mode (`timing_basis: none`), Pass 2 blends magnitudes only while preserving Pass 1's continuous phase so independent DAC/mic clock drift produces zero phase step at the splice edges; in locked mode (`--acoustic-timing-ref`), full coherent complex blending is used. `capture.yaml` records `xo_detail_status` (`spliced`, `rejected: ...` or `failed: ...`), `xo_detail_median_offset_db`, `xo_detail_align_shift_samples` and the agreement figures.

Other options: `--polarity-override way=normal|inverted` (repeatable, for null tests), `--probe-json` (`{"R":"10R","measured":"9.98R"}`), `--mounting`, `--fir`, `--repeat-of Mxxxx`, `--session`, `--dac` / `--mic` substring filters, `--cal` (mic calibration) and `--mic-angle`.

`confirm_playback` is checked after request validation: the D11 safety checks run first, so a refused sweep never reaches the DAC. `capture.yaml` stores device names (sanitized), rates, gains, clipping, SNR, estimated clock drift (in `--acoustic-timing-ref` mode, a post-sweep reference chirp measures drift in ppm and applies windowed-sinc resampling whenever `|ppm| > 1.0`), timestamps and a log. No loopback is needed.

### Tweeter safety (D11)

A tweeter swept at low frequency can be destroyed. The rules are compile-time and have **no override flag or setting**:

- `TWEETER_MIN_SWEEP_HZ = 800.0`, defined in `xover/mod.rs`.
- **Tweeter-only and networkless sweeps** (`driver_naked`, `naked_probe`, `driver_solo` of the tweeter way): the sweep starts at 800 Hz or above. A lower request is clamped, `capture.yaml` records `tweeter_floor_clamped`, and the response says so. A request whose end frequency is at or below 800 Hz is refused.
- **Multi-way networked sweeps** (`summed`, `null_reverse`, ...) sweep the full range, but only if the tweeter's high-pass protection is verified from the state: at least 12 dB attenuation versus the passband at or below 400 Hz and at least 6 dB across 400-800 Hz. An empty, shorted or bypassed high-pass, or too gentle a filter, is refused with a `D11 SAFETY REFUSAL` message unless the requested start is 800 Hz or above.
- Which way counts as the tweeter is decided conservatively: an explicit `role: tweeter`, a tweeter-like name, or a tweeter-like driver `fs` always wins; an ambiguous way in a multi-way speaker is treated as a tweeter. Mapping a tweeter driver into a way named `woofer` does not bypass the rule.
- Level ceiling is -6 dBFS, and any capture with an active tweeter (tweeter-only, networkless, or multi-way) caps both Pass 1 (`--duration-s`) and Pass 2 (`--xo-detail-duration-s`) at 8 s to limit thermal dwell.
- **Import:** bins below 800 Hz of tweeter-only measurements are marked `invalid_data` (never judged, never used by fits). A file whose sweep energy extends well below 800 Hz still imports, with a `data_quality` warning ("tweeter swept below the 800 Hz floor").
- **Consequence:** the tweeter's `fs` (often 500-900 Hz) is mostly below the observed range, so the [impedance fit](simulation.md#impedance-estimation) leans on the datasheet prior and reports `fs: prior_dominated` when the data cannot move it.

## Phase without a timing reference

By default there is no loopback: the USB mic has its own clock. REW (without a timing reference) and roomfir's deconvolution align every IR to **its own peak**, so:

- Magnitude, distortion, decay and gating are fully valid per measurement.
- Interference **inside one measurement** (`summed`, `pair_sum`, `null_reverse`) is the real acoustic sum, so its phase information is valid.
- Absolute and relative phase **between separate measurements** (woofer solo versus tweeter solo) is lost. The unknown is their relative delay.

roomfir layers four strategies:

1. **In-measurement phase.** The [null test](evaluation.md#null-test) and the summed response are the primary phase-alignment evidence, and need no timing reference.
2. **Minimum-phase shape.** For each solo measurement, roomfir reconstructs minimum phase from the gated magnitude. A driver plus passive network is close to minimum phase in its passband and crossover region (breakup regions are flagged).
3. **Fitted relative delay** (`timing_basis: estimated`, `xo timing-fit`). For a crossover pair, a model `Ha + p·g·Hb·e^{-jωτ}` with effective polarity `p` and a level drift `g` limited to ±0.5 dB is fitted to the measured sum and null over the crossover band (anchored on measured `acoustic_xo_hz`) by a 1-D search over τ with parabolic refinement. Ambiguities one period apart are resolved using both sum and null, then the geometric prior from `baffle_position_mm`, `acoustic_depth_mm` and mic distance; otherwise the result is `ambiguous`. Output: τ, residual RMS (dB), confidence and `acoustic_offset_mm = τ·c` (c = 343 m/s). τ depends on geometry rather than the network, so it is stored per side, crossover and position in `drivers/timing_fits.yaml` (with a full `history` log) and reused; a new fit more than 0.02 ms (about 7 mm) from the stored value raises `position_drift` without overwriting the baseline unless `accept_drift: true` is passed (and re-evaluating an older state never overwrites a newer baseline).
4. **Optional acoustic reference** (`timing_basis: acoustic`): live capture can play a short HF chirp from the other speaker in the same recording. Nothing depends on it.

Phase-dependent metrics carry a `timing_basis` tag; with basis `none` they report `unavailable` and the evaluation relies on the null and the sum. `curves.csv` stores phase relative to the measurement's own IR peak (`phase_ref: own_peak` or `acoustic`).

## Naked and probe measurements

**`driver_naked`** is one driver wired straight to the amp with no network, normally in the cabinet (`mounting: in_cabinet` is the only value comparable with crossover measurements). It has no `state`, because a naked response does not depend on the crossover.

**`naked_probe`** is a naked driver behind a known series resistor, for example `probe: { R: 10R, measured: 9.96R }`. Since mic, room and driver are shared with the naked sweep of the same session, `|M_probe / M_naked| = |Z / (Z + R)|`, which gives impedance information independent of the acoustics. Two probe values (about Re and about 4·Re) determine complex Z.

Naked sweeps play several roles:

1. **Session control.** A naked sweep of each affected driver at the start of every session, compared with the previous session's, shows whether mic, position, level or the driver itself moved. A difference beyond repeatability raises `position_drift` and lowers cross-session confidence. Sessions are created explicitly with `xo session-start` and stored in `drivers/sessions.yaml`.
2. **Network de-embedding (magnitude).** `|T_meas,w(S)| = |M_solo,w(S)| / |M_naked,w|` is the measured network transfer, compared with the simulated one to verify the YAML against the bench.
3. **Design aid.** The naked digest includes `required_network_db`: target acoustic slope minus naked response.
4. **Driver characterization.** Fs region, distortion versus frequency, breakup peaks and usable bandwidth feed the problem rules.
5. **Repeatability for free.** Repeats in one session give static σ; across sessions, repositioned σ.

## Distortion handling

- Sources are REW harmonic distortion (H2-H9 plus noise floor) and live captures (H2-H5).
- Per band the digest keeps `thd_pct_mean`, `thd_pct_max`, `h2_dbc_mean`, `h3_dbc_mean`, `h3_dbc_max` and noise margin; bins that are too close to the noise are excluded and counted.
- Distortion is tagged with drive level. Distortion deltas in a comparison require matching drive (±0.5 dB) or they are flagged `not_comparable`.
- Crossover-specific diagnoses: tweeter H2/H3 rising below the crossover (`distortion_low_xo`: operated too near `fs` or slope too shallow), woofer H3 peaks coinciding with the breakup region (linked to the breakup problem), and suspected inductor core saturation when two drive levels exist and the inductor `core` is not `air`.

## Repeatability and caching

When two measurements share state, position, drive and kind and one is marked `repeat_of`, roomfir computes a per-band σ (RMS difference / √2) and stores it in `project.yaml` under `measurement.repeatability.<side>.<position>` as `static` (mic untouched) and `repositioned` (mic removed and replaced). Digests are cached by `(source_sha256, entry_index, digest_version, analysis_config_sha)`; refresh stale digests with `xo_digest_refresh`. See [Evaluation](evaluation.md#significance-and-repeatability).
