# Crossover simulation and impedance estimation

The simulator lets you predict what a circuit change will do before you solder it. It reads the same YAML as everything else, and it is only as good as the load it assumes, so it is paired with an impedance estimator that infers each driver's impedance from schematic values and repeated measurements.

Commands: `xo simulate`, `xo what-if`, `xo sensitivity`, `xo impedance-estimate`. MCP: `xo_simulate`, `xo_what_if`, `xo_sensitivity`, `xo_impedance_estimate`.

## Simulator

- **Engine.** Frequency-domain and complex. Ladders use ABCD chain matrices per element; `netlist` blocks use modified nodal analysis (a small dense complex solve per frequency, up to about 10 nodes). The load is the driver unit's impedance estimate; measured `.zma` or `impedance` data are only weak priors.
- **Outputs.** Per-way electrical transfer `T_w(f)` (V_driver / V_amp), whole-speaker input impedance `Z_in(f)` (minimum, phase extremes, EPDR) and per-part voltage, current and power at the reference drive, flagging resistors that exceed their `power_w` rating.
- **Drive.** `roomfir xo simulate --state S0003 [--drive-vrms V]`; the default is the project's `measurement.reference_drive_vrms` (2.83 V).
- **Acoustic prediction.** If a `driver_solo` measurement exists for state S, the raw driver response is de-embedded as `D_w = M_w / T_w(S)` (preferably from `driver_naked`), and any candidate state S' predicts `M'_w = D_w · T_w(S')`. The summed prediction is `Σ M'_w` with effective polarities, with way-to-way timing from the fitted delay. Without solo measurements, a driver `response_file` (`.frd`) can be used.

### What-if

```powershell
roomfir xo what-if --project my-2way --parent S0003 --position P1 `
  --ops-json '[{"op":"set_value","target":"tweeter.lpad.series","to":"3.3R"}]'
```

Predicts per-band acoustic deltas, the crossover frequency, reverse-null depth and frequency, and minimum impedance for candidate change ops, before anything is soldered. The ops use the same format as `state create` ([change ops](yaml-language.md#change-ops)).

### Sensitivity

```powershell
roomfir xo sensitivity --project my-2way --state S0003 --metric null_freq_hz [--band B3]
```

Ranks every passive component by `d(metric)/d(ln(value))`, answering "which part moves the null frequency most?". Metrics: `null_freq_hz` (default), `null_depth_db`, `xo_freq_hz` and `band_mean_db` (with `--band`, a band id).

### Consistency check

Measured `impedance` versus simulated `Z_in`, and measured versus predicted `driver_solo` shape for the same state, produce `model_mismatch` problems that catch wrong part values, miswiring, or YAML that does not match the bench. A leave-one-out residual above 1 dB for a state, while the rest of the data agrees, points to a wrong part, wiring error or YAML error in that state.

## Impedance estimation

**Premise.** Direct impedance measurements are missing or inaccurate, but component values are known (normally LCR-measured), as are inductor DCR and capacitor ESR, and the DMM-measured Re of each driver unit is accurate. Every iteration with different parts is an experiment whose **magnitude ratios** depend only on the networks and the driver impedance; mic, room and driver acoustics cancel.

**Model** (per driver unit, so per side and way): `Z(f) = Re + Z_Le(f) + Z_mot(f)`, where `Z_Le` is a lossy voice-coil inductance and `Z_mot` a motional parallel resonance (`fs`, `Qms`, `Qes`). Roughly 5-9 parameters are fitted.

**Observation equations** (magnitude only, within one side, valid bins only):

| Data | Equation |
|---|---|
| `naked_probe` versus `driver_naked` (same session) | `|M_probe(R)| / |M_naked| = |Z / (Z + R)|` |
| `driver_solo` versus `driver_naked` | `|M_solo(S)| / |M_naked| = |T_w(S; Z)|` using the YAML parts (measured value over nominal; DCR and ESR included) |
| `driver_solo` across states (no naked needed) | `|M_solo(S1)| / |M_solo(S2)| = |T_w(S1; Z)| / |T_w(S2; Z)|`; each iteration with a changed part adds data |
| Priors | `re_dmm_ohm` (tight, σ about 2%), datasheet T/S (loose, σ 20-30%), vendor ZMA and user impedance measurements (weak) |

Cross-session pairs are used only after session-control level alignment, with lower weight.

**Fit.** Huber-weighted nonlinear least squares in dB using an in-house Levenberg-Marquardt solver; parameter covariance gives per-parameter σ and per-band |Z| and phase confidence intervals. It refits whenever usable data arrives.

**Output.** `drivers/<side>-<way>.zest.yaml` (`roomfir.xo_zest/1`) holds the parameters with uncertainties, derived quantities, fit RMS, the measurements used, a compact |Z| and phase table with confidence intervals, information-ranked probe suggestions, and history.

**Guidance.** A series element only informs the fit where its impedance is comparable to |Z|, so `xo plan` / `xo_measurement_plan` ranks candidate next measurements by expected uncertainty reduction ("naked plus a 10 ohm probe would halve the uncertainty around fs"). With states only (no probes), roomfir reports which bands are unconstrained.

**Priors from part data.** LCR-measured values enter as near-fixed (σ about 1% or the meter's accuracy); nominal-only parts get σ equal to their tolerance (default 5% for capacitors, 10% for inductors).

**Tweeter caveat.** Tweeter observations start at 800 Hz ([D11](measurements.md#tweeter-safety-d11)), so `fs` and `Qms` rely on the datasheet prior plus the resonance skirt; the estimate reports `fs: prior_dominated` when the data cannot move it, and results sensitive to tweeter `fs` have lower confidence.

**Consumers.** The simulator load, `describe` (real corners instead of the resistive approximation), `what-if`, `sensitivity`, model-mismatch detection and the left/right decomposition in [pair analysis](evaluation.md#leftright-pair-analysis).

**Synthetic validation targets** (0.2 dB noise): naked plus two probes plus three states gives |Z| within 5% over 100 Hz - 10 kHz; states only gives within 10% wherever the networks are sensitive (series impedance within 0.3-3× |Z|); `fs` within 3%.
