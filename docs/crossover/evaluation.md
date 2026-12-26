# Crossover evaluation

This page explains how roomfir turns measurements into judgments: the digest, null tests, crossover metrics, comparisons and verdicts, the problems ledger and left/right pair analysis. Commands: `xo digest`, `xo curves`, `xo null`, `xo xo-eval`, `xo timing-fit`, `xo compare`, `xo verdict`, `xo problems`, `xo pair-match`, `xo pair-fir` (MCP names in the [MCP reference](../mcp-reference.md#crossover-tools-xo_)).

## Digest

A digest is computed once per measurement and cached, so neither you nor an AI assistant has to re-parse `.mdat` files. It is a compact, goal-aware YAML description (`digest.yaml`, schema `roomfir.xo_digest/1`) plus a resampled `curves.csv`. Show one with `roomfir xo digest <Mxxxx> --detail brief|normal|full`.

```yaml
schema: roomfir.xo_digest/1
measurement: M0031
side: left
kind: null_reverse
state: S0004
effective_polarity: { woofer: normal, tweeter: normal }     # state XOR override
analyzer: { roomfir: 0.3.5, roomfir_commit: ..., digest_version: 2, config_sha: ..., source_sha256: ..., entry_index: 7 }

quality:
  snr_db: 54.1
  clipped_samples: 0
  timing: none                     # phase relative to own IR peak
  phase_comparable: false
  cal_state: embedded
  gate_ms: 5.2
  gate_valid_above_hz: 290
  tweeter_floor_hz: null
  confidence: high                 # high | medium | low, plus reasons[]
  reasons: []

facts:                             # goal-independent
  ref_level_db: 86.4               # mean SPL 300-3000 Hz (1/6 oct smoothed)
  bandwidth: { f6_low_hz: null, f6_high_hz: 21500, note: "LF below gate validity" }
  features:                        # peaks and dips (feature_type, f_hz, magnitude_db, q, note)
  resonances:                      # stored-energy ridges (f_hz, excess_db, bandwidth_oct)
  distortion:                      # drive_vrms; by_band: thd_pct_mean/max, at_hz, h2_dbc_mean, h3_dbc_mean
  phase: { excess_gd_ms_by_band: {...}, phase_ref: own_peak }

null_test: { ... }                 # null_reverse only, see below
crossover_eval: { ... }            # when solo/sum data allow, see below

evaluation:                        # goal-dependent; recomputed when goals or the band plan change
  goals_sha: ...
  band_plan_sha: ...
  alignment_intent_sha: ...
  summary: >
    Reverse null at 2.31 kHz (+0.07 oct vs 2.2 kHz target), -27 dB deep: excellent phase match.
  bands:
    - { id: B3, name: "xo:X1", range_hz: [1100, 4400], verdict: good, metrics: { null_depth_db: -27.4 }, issues: [] }
  problems_touched: [P002]
```

Facts versus evaluation: facts (features, distortion, phase, quality) do not depend on your goals, so changing goals or the band plan re-evaluates without re-analysing. Band `verdict` is one of `good`, `acceptable`, `needs_work`, `bad`, `not_applicable`, `invalid_data`. For `summed`, `pair_sum` and `driver_solo`, band metrics include `level_mean_db`, `tilt_db_per_oct`, `dev_rms_db`, `max_dev_db {value_db, at_hz}`, `within_tolerance_pct` and `thd_pct_max`. For `driver_solo`, bands are evaluated against the way's intended acoustic target (the ideal LR/BW slope at the crossover derived from `alignment_intent`), so "the tweeter rolls off at 18 dB/oct instead of 24" appears as a band issue.

Digests are deterministic and versioned: the cache key covers the source hash, REW index, digest version and analysis configuration; the evaluation additionally depends on the goals, band plan and alignment intent. `xo_project_status` reports stale digests and `xo_digest_refresh` recomputes them.

### `curves.csv`

Grid: 1/48 octave from 10 Hz to 24 kHz (about 530 rows), interpolated in log frequency from the FDW and smoothed spectra. Columns:

`freq_hz, spl_db, spl_db_s6, phase_deg, minphase_deg, phase_unwrapped_deg, excess_gd_ms, h2_dbc, h3_dbc, thd_pct, noise_db, valid`

`spl_db_s6` is 1/6-octave smoothed; `phase_deg` is relative to the measurement's own IR peak (see the `# phase_ref:` and `# spl_units:` comment headers); `valid` is 0 or 1 for gate and SNR validity. `xo curves <Mxxxx> --points N` (and `xo_measurement_curves`, with `band` or `range_hz`) returns a decimated view of at most 200 points.

## Null test

For a crossover between ways *a* and *b*:

- Design sum `S = Ha + Hb` (measured as `summed` or `pair_sum`).
- Reverse sum `N = Ha - Hb` (measured as `null_reverse`: one driver's effective polarity flipped).

With amplitude ratio `r = |Hb|/|Ha|` and phase difference `Δφ = ∠Hb - ∠Ha`, `|N|/|S| = |1 - r·e^{jΔφ}| / |1 + r·e^{jΔφ}|`, which for `r = 1` reduces to `tan(Δφ/2)`. Reference values at `r = 1`:

| Δφ | 5.7° | 11.4° | 20° | 35° | 90° |
|---|---|---|---|---|---|
| Null depth | -26 dB | -20 dB | -15 dB | -10 dB | 0 dB |

A level mismatch alone (Δφ = 0) gives -24.7 dB at 1 dB and -15.3 dB at 3 dB.

`roomfir xo null Mxxxx [--sum Myyyy]` evaluates a null measurement (and `null_reverse` captures/digests also run null evaluation automatically, auto-pairing with the matching sum or falling back to a band-edge reference when no sum exists) on 1/24-octave smoothed magnitude across a widened crossover search band (`[min(xo_lo, 0.35·target), max(xo_hi, 2.5·target)]`, clamped away from neighboring crossovers, with an `at_band_edge` guard) and stores the result in the digest:

| Metric | Definition |
|---|---|
| `null_freq_hz` | Frequency of the minimum of `N - S` in dB (falls back to `N` alone without a paired sum) |
| `null_depth_db` | `min(N_dB - S_dB)`; negative, deeper is better |
| `null_width_oct` | Width where `N - S ≤ -10 dB`, a proxy for phase-tracking bandwidth |
| `null_offset_oct` | `log2(null_freq / target_hz)` |
| `equiv_phase_error_deg` | `2·atan(10^(depth/20))`; an upper bound when amplitude mismatch is unknown |
| `shape` | `deep_narrow`, `deep_wide`, `shallow`, `double`, `inverted` or `none` |

`inverted` means the design sum cancels deeply while the reverse sum adds, which suggests the design polarity is inverted. The summary also carries `quadrature_expected`, `depth_ok`, `freq_ok` (`|null_offset_oct| ≤ tolerance_oct`), `meets_target` (requires both `depth_ok` and `freq_ok` for in-phase alignments), `reference_kind` and `warnings`.

**Interpretation depends on `alignment_intent`:**

- In-phase alignments (LR2 with an inverted driver, LR4, LR8, in-phase Bessel): a deep null is expected; evaluate against the crossover's `min_null_depth_db` (default 20 dB).
- Quadrature alignments (odd-order Butterworth, BW1/BW3): Δφ is about 90° by design, so no deep null is expected. roomfir then evaluates `|Δφ - 90°|` from solo measurements (if phase-valid) and the equal-level ratio `N ≈ S` (±1 dB), and the digest says so.
- `custom`: metrics are reported without pass/fail.

Practical requirements (violations lower confidence): mic distance at least 3× the driver spacing (warn below 0.5 m for typical 2-ways), mic on the design axis, identical drive level and position for `S` and `N`, and a gate long enough for the crossover band (`gate_valid_above_hz ≤ fx/2`).

## Crossover metrics

`roomfir xo xo-eval --side --state [--crossover X1] [--position P1]` (`xo_crossover_evaluate`) uses `driver_solo` measurements for both ways (same side, state and position) and optionally the `summed` and `null_reverse` measurements. Without a timing reference the sum and null are needed for the [delay fit](measurements.md#phase-without-a-timing-reference); with only solos, phase metrics are `unavailable`.

| Metric | Definition |
|---|---|
| `acoustic_xo_hz` | Intersection of the solo magnitude curves within 1/3-3× the target (closest to target if several) |
| `level_at_xo_db` | Solo level at the crossover relative to the summed reference (LR expects about -6 dB, BW2 about -3 dB) |
| `slope_a_db_oct`, `slope_b_db_oct` | Least-squares slope over the octave from 1 to 2 octaves beyond the crossover, rounded to the nearest order (`≈ LR2/LR4/...`) |
| `slope_symmetry_db_oct` | `|slope_a| - |slope_b|` |
| `phase_diff_at_xo_deg` | `∠Hb - ∠Ha` with effective polarity, wrapped to ±180°; needs `estimated` or `acoustic` timing basis |
| `phase_tracking_bw_oct` | Contiguous width around the crossover where `|Δφ - Δφ_intended| ≤ 30°` |
| `fitted_delay_ms`, `acoustic_offset_mm` | τ from the delay fit, and `τ·c` for diagnosing drivers that are not time aligned |
| `summation_error_rms_db` | RMS(measured sum - predicted sum) in the crossover band; above 1.5 dB means setup, position or timing mismatch (or the network loads differently with both ways connected) |

The prediction uses `Ha + Hb` for the sum and `Ha - Hb` for the null. `roomfir xo timing-fit` runs or shows the delay fit alone.

## Comparison

`roomfir xo compare <A> <B>` compares two measurements (`Mxxxx`, A is before) or two states (`Sxxxx`, resolved to their latest comparable measurements with `--position`). Steps:

1. **Comparability guard.** Same side (cross-side uses pair analysis), kind, position, angle, active ways, crossover (for `null_reverse` and `pair_sum`), effective polarity pattern (unless the state diff is exactly a polarity change), drive within ±0.5 dB, source format, microphone calibration, analysis config hash, the same timing basis for phase metrics, and compatible gating windows (scoring is restricted to `>= min_common_valid_hz`). Failure gives `not_comparable` with reasons; `--force` degrades to a low-confidence comparison.
2. **Level normalization** on a band the change should not affect: the woofer passband for tweeter-network changes, the tweeter passband for woofer-network changes, the band farthest from the mid for 3-way mid changes. When multiple ways changed (so no unaffected passband exists) or on single-driver kinds, normalization is skipped rather than normalizing on `ref_band_hz` (which contains the crossover). The applied offset is reported, and an L-pad change is never normalized away in its own way's band.
3. **Control-band check.** The normalization band's residual RMS change must stay below the repeatability threshold; otherwise roomfir warns that an unaffected band changed (mic moved, level changed, or unexpected circuit effect). When A and B come from different sessions, the naked control sweeps are compared too and drift lowers confidence.
4. **Per-band deltas** on `dev_rms_db`, `max_dev_db`, `level_mean_db`, `tilt`, null metrics, crossover offset, slope symmetry, phase-tracking width, drive-matched distortion and breakup attenuation.
5. **Significance** against the band's threshold (below).
6. **Scoring**: a priority-weighted sum over significant deltas, with weights 1.0, 0.7, 0.5, 0.35 following the order of `goals.priorities` (default `null_depth`, `on_axis_flatness`, `distortion`, `phase_tracking`). The verdict is one of:

| Verdict | Meaning |
|---|---|
| `improved` | Significant improvements dominate |
| `regressed` | Significant regressions dominate |
| `mixed` | Significant moves in both directions, neither dominating by 2× |
| `no_significant_change` | Nothing exceeded its threshold |
| `not_comparable` | The guard failed |

7. **Hypothesis check** against `change.expected[]` (below).
8. The result is stored as `comparisons/Cxxxx.yaml` (`type: iteration` or `pair`, with `attribution: single_change | multi_change_ambiguous | no_circuit_change`) and the problems ledger is updated.

`roomfir xo verdict [--side] [--state] [--position]` (`xo_iteration_verdict`) is the shortcut: the active state against its parent across all comparable measurement kinds, with one combined verdict.

### Significance and repeatability

The significance threshold per band is `max(0.25 dB, 2·σ)` where σ is the measured repeatability (`repositioned` if known, else `static`). Without a baseline, roomfir falls back to default floors of about 0.3 dB, and 0.8 dB for bands centred above 5 kHz (positional sensitivity), and labels the verdict `confidence: medium (no repeatability baseline)`. Naked control sweeps supply repeatability samples every session at no extra effort. See [Measurements](measurements.md#repeatability-and-caching).

### Hypothesis check and anomalies

Each `expected` item is evaluated as `met`, `partially_met` (right direction, wrong magnitude beyond tolerance), `not_met` (no significant change) or `contradicted` (wrong direction). A `contradicted` level or polarity expectation raises an **anomaly**: check wiring or polarity, measure the part value, or confirm the right state is soldered. A `set_polarity` op without the expected swap of null and sum behavior (for example the new `summed` looks like the old `null_reverse`) is flagged as a likely polarity bookkeeping error.

## Problems ledger

`problems.yaml` (`roomfir.xo_problems/1`) tracks issues across states.

```yaml
problems:
  - id: P002
    side: left                        # left | right | pair
    kind: shallow_null
    crossover: X1
    range_hz: [1800, 2800]
    title: "Reverse null only -12 dB at 2.0 kHz"
    severity: high                    # low | medium | high
    status: resolved                  # open | improving | resolved | regressed | accepted | wontfix | deferred_to_fir
    opened: { state: S0001, measurement: M0004, value: -12.1 }
    history:
      - { state: S0002, measurement: M0012, value: -16.8, trend: improving }
      - { state: S0003, measurement: M0024, value: -27.0, trend: resolved }
    resolved_by: S0003
    notes: ["Fixed by flipping tweeter polarity and +1 order HP"]
```

Problems are matched across digests by `(side, kind, crossover or band, range overlap ≥ 50%)`. `status` is computed from the latest value versus its threshold and the trend (problems are never resolved when less than 70% of `range_hz` is valid in the observing curve); `accepted` and `wontfix` are set by you or the AI and are sticky. List with `roomfir xo problems`; set with `--problem-id P002 --set-status accepted --note "..."`; rebuild the full ledger from stored digests via MCP `xo_problems` with `rebuild: true`.

| Kind | Trigger |
|---|---|
| `peak`, `dip` | Feature in a summed band with `|dev| > tolerance_db` (narrow high-Q dips under 1/6 octave are `minor`) |
| `shelf` | Band mean offset above tolerance with low ripple (level mismatch between ways) |
| `tilt` | Band tilt deviates from target by more than 0.5 dB/oct over at least 1 octave |
| `shallow_null` | `null_depth_db` shallower than `min_null_depth_db` for an in-phase alignment |
| `xo_offset` | `|null_offset_oct|` or `|acoustic_xo - target|` beyond `tolerance_oct` |
| `slope_asymmetry` | `|slope_symmetry| > 6 dB/oct` |
| `phase_tracking_narrow` | `phase_tracking_bw_oct < 1.0` |
| `breakup_insufficient` | Breakup peak attenuated by less than 30 dB below the passband |
| `distortion_band` | Band THD or H3 above `distortion_limits` |
| `distortion_low_xo` | Tweeter H2/H3 rising more than 10 dB across the octave below the crossover |
| `stored_energy` | CSD decay excess above 1.5 ms in band |
| `summation_mismatch` | `summation_error_rms_db > 1.5` |
| `pair_mismatch` | Information only: left versus right beyond `goals.pair_match`; `side: pair`, `status: deferred_to_fir`; never counted in verdicts or suggestions |
| `position_drift` | Naked control or fitted τ changed beyond repeatability between sessions |
| `model_mismatch` | De-embedded `|T_meas|` deviates more than 1 dB from the simulated transfer while the impedance fit agrees with other states |
| `data_quality` | Low SNR, missing timing reference, gate too short; tracked separately so it never pollutes verdicts |

Thresholds come from `goals` or the documented defaults above.

## Left/right pair analysis

`roomfir xo pair-match [--position]` (`xo_pair_match`) compares the latest comparable left and right measurements and is **informational**: nothing here feeds verdicts or champion promotion.

- Per-band level and shape differences after normalization, plus differences in null depth and frequency, crossover point, slopes and drive-matched distortion.
- A **decomposition**: `Δtotal(f) ≈ Δdriver(f) + Δnetwork(f)`, where `Δdriver` is the naked-response difference and `Δnetwork` is the difference of the de-embedded transfers. This says whether a mismatch comes from driver unit variance (accept it, or compensate) or from crossover parts (tolerance or a wrong part, so measure or swap).
- The circuit asymmetry (`state diff` across sides).
- A **FIR handoff estimate**: the per-band correction `pair-fir` would need, and whether it is FIR-friendly (smooth, under about 3 dB) or points to a network fault worth fixing passively.

Thresholds come from `goals.pair_match` and only decide what the report highlights. Results are stored as a comparison with `type: pair`.

### Pair-matching FIR (`pair-fir`)

After both sides have a champion, `roomfir xo pair-fir` designs a smooth matching filter (not room correction) from the champions' latest comparable `summed` measurements.

- By default each side is corrected half-way toward the power average of both (`--target-mode average`; `left` or `right` match to one side). Several positions are averaged when `--position` is omitted.
- The normalized L/R difference is smoothed (1/6 octave) and synthesized as minimum phase (default) or linear phase (`--linear-phase`), at 16,384 taps by default and in the band 150 Hz - 18 kHz (MCP: `taps`, `band_hz`, `smoothing_oct`).
- Guards: corrections are capped at `--max-correction-db` (default 3.0 dB); no boost into narrow acoustic nulls; the correction tapers to 0 dB below the gate-valid frequency and outside the band; and the command refuses, with an explanation, when the in-band difference looks like a network fault (`--force-ignore-network-fault` overrides) or fails the in-band FIR-friendliness gate (MCP `force_ignore_fir_friendliness: true` overrides).
- Output in `fir/F0001/`: `left.wav`, `right.wav`, `stereo_384000.f64.wav`, `stereo_352800.f64.wav`, `fir.yaml` (inputs, limits, versions) and a predicted post-correction pair report.
- Verify by capturing or importing a `summed` measurement per side through the convolution with `fir: F0001`, then run `roomfir xo pair-fir --verify F0001` for the before-versus-after report.
