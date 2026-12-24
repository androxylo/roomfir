# Crossover Measurement Fixtures (`samples/xo/`)

## Purpose

`samples/xo/` holds the runnable 2-way LR4 reference project ([`example_2way.xoproj`](example_2way.xoproj)), crossover measurement fixtures (REW `.mdat` sessions captured on Windows: naked, solo, sum, and reverse-null at 1 m, no timing reference, both L/R sides), and documents the deterministic synthetic fixture generator in `crates/roomfir-core/tests/support/xo_synth.rs`.

## Synthetic Generator Capabilities

- **Analytic driver models**: woofer (2nd-order HP at `fs`/`Qts` + 1st-order LP inductance roll-off + breakup peak `Q = 8`, `+8 dB` at `4.7 kHz`), midrange, and tweeter (2nd-order HP at `fs` + gentle HF rise).
- **Ground-truth electro-mechanical impedance**: `Z(jω) = Re + jωLe + R_es / (1 + j·Qms·(ω/ω_s − ω_s/ω))`, naked responses, and series-resistor probe responses (`Z / (R_probe + Z)`).
- **Ideal networks**: Butterworth (orders 1–4) and Linkwitz-Riley (orders 2 & 4) LP/HP/BP transfer functions, acoustic offset delays, harmonic distortion curves (H2/H3/noise floor), minimum-phase-consistent mono 32-bit float IR WAVs (with peak-aligned no-timing-ref USB mic mode per D1), and REW-compatible `.txt` exports.
- **Deterministic reproducibility**: `SplitMix64` seed reproducibility, Left/Right physical unit spread (±0.5 dB sensitivity, ±5% `fs`), and session mic offsets.
- **Hardcoded tweeter-only sweep floor**: `TWEETER_MIN_SWEEP_HZ = 800.0` (D11).

## Five Golden Scenarios

| Scenario | Description | Expected Null Depth |
| :--- | :--- | :--- |
| **(a) `lr4_aligned`** | 2-way LR4 at 2.2 kHz, ~3.6° residual phase error | ≈ −30.0 dB |
| **(b) `phase_error_15deg`** | 15° phase error at equal level | `20·log10(tan 7.5°)` ≈ −17.61 dB |
| **(c) `wrong_polarity`** | Tweeter inverted; normal sum shows the −30 dB null, reverse sum is flat | ≈ +30.0 dB (inverted) |
| **(d) `three_way_misaligned`** | 3-way (400 Hz aligned, 3 kHz misaligned by 30°) | ≈ −30.0 dB (low), ≈ −11.44 dB (high) |
| **(e) `level_mismatch_neg2db`** | 0° phase error, −2.0 dB tweeter level mismatch | ≈ −18.82 dB |

## Step X0 Architectural Decisions

- **JSON Schema generation**: Hand-authored, versioned `serde_json::Value` schema emitters in `xover::schema` (zero extra proc-macro crate deps, exact support for the custom unit-string grammar and tagged YAML enums), verified by round-trip unit tests.
- **Content hashing**: `sha2` crate (pure Rust, small, no C deps; added in X3 when the project store hashes raw imported files), since `audiophile-player-core` does not expose SHA-256.

## Running Generator Self-Checks

```bash
cargo test -p roomfir-core --test xo_synth_tests
```

## Checklist for Adding Real REW `.mdat` Sessions

- [ ] Capture at 1 m on-axis (named position recorded).
- [ ] No timing reference (standard USB mic capture).
- [ ] Enforce the 800 Hz sweep floor for all tweeter-only sweeps (`driver_naked`, `naked_probe`, `driver_solo`).
- [ ] Capture naked, solo, summed, and reverse-polarity null sweeps for both Left and Right speakers.
- [ ] Suggested naming: `{speaker}_{pos}_{side}_{session}.mdat`.
