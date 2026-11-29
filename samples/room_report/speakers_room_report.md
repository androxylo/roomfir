# DIY 3-Way Left / 2-Way Right Speakers & Room Acoustic Report

> **Measurement Setup:** DAC `Speakers (3- Gungnir 2 Unison 384)` · Mic `Microphone (UMIK-1) [WASAPI Exclusive]` (90° listening position, cal `7211809_90deg.txt`) · Path `tier_b_full_player_pipeline` · Max Boost `G_c = 4.90 dB`
> **Active FIR Profile Hash:** `fnv1a128:df7c396cca9de9896efae215cbb36811`

## 1. Detected Speaker Topology & Low-Frequency Capabilities

- **Left Speaker:** **3-Way** (low/mid `181 Hz` [`0.66 ms`], mid/high `2365 Hz` [`0.19 ms`]) · Natural `-6 dB` LF rolloff: **`42.0 Hz`**
  - Dual `< 100 Hz` resonances: **`48.6 Hz`** (+8.9 dB) & **`76.1 Hz`** (+7.1 dB) → valley at **`68.3 Hz`** (depth `4.1 dB`, lifted smoothly by target curve)
  - Sub-50 Hz secondary resonance (below penalized ~50 Hz mode): **`33.4 Hz`** (+7.5 dB)
- **Right Speaker:** **2-Way** (mid/high `2382 Hz` [`0.17 ms`]) · Natural `-6 dB` LF rolloff: **`38.2 Hz`**
  - Dual `< 100 Hz` resonances: **`48.6 Hz`** (+17.0 dB) & **`75.0 Hz`** (+15.3 dB) → valley at **`60.8 Hz`** (depth `12.0 dB`, lifted smoothly by target curve)
  - Sub-50 Hz secondary resonance (below penalized ~50 Hz mode): **`22.8 Hz`** (+8.1 dB)

## 2. Final Speakers Frequency Response

![Final Speakers Frequency Response](charts/speakers_response.svg)

- **Acoustic L/R 1/3-Octave Balance:** `0.52 dB` · **L/R Arrival Time Alignment:** `1.8 µs`
- **Realized FIR Transfer Fidelity (`T3`):** `0.97 dB RMS` · **Acoustic Pre-Ringing (`T4`):** `-25.5 dB`

## 3. Multi-Method Room Resonances & Dampened Frequencies

Room resonances are cross-validated across **four independent acoustic methods**: `magnitude_prominence` (1/12-oct + sub-100 Hz dual/sub-50 Hz scan), `csd_slow_decay` (8-cycle waterfall lingering energy), `excess_group_delay` (phase/GD anomaly), and `harmonic_excitation` (H2/H3 cabinet/driver stress).

![FIR Correction and Dampened Room Resonances](charts/correction_and_dampening.svg)

### Frequencies Dampened to Fix the Room

| Channel | Freq (Hz) | FIR Dampening (dB) | Measured Acoustic Δ (dB) | Raw Peak (dB) | CSD Decay Excess (dB) | Detection Methods |
|---|---:|---:|---:|---:|---:|---|
| Right | **145.7** | `-19.6` | -18.3 | +12.6 | 6.2 | `magnitude_prominence`, `csd_slow_decay` |
| Left | **193.0** | `-18.5` | -17.2 | +7.3 | 11.6 | `magnitude_prominence`, `csd_slow_decay` |
| Left | **239.7** | `-16.4` | -15.5 | +16.4 | 0.0 | `fir_peak_cut` |
| Left | **144.6** | `-15.5` | -14.5 | +6.5 | 5.4 | `magnitude_prominence`, `csd_slow_decay`, `harmonic_excitation` |
| Right | **75.0** | `-14.9` | -13.2 | +15.3 | 0.2 | `magnitude_prominence` |
| Left | **354.0** | `-13.8` | -13.2 | +0.0 | 10.7 | `csd_slow_decay` |
| Right | **188.9** | `-11.3` | -11.8 | +0.0 | 7.8 | `csd_slow_decay` |
| Right | **89.2** | `-11.0` | -9.3 | +7.1 | 4.4 | `magnitude_prominence`, `csd_slow_decay`, `excess_group_delay` |
| Right | **48.6** | `-10.7` | -8.9 | +17.0 | 7.6 | `magnitude_prominence`, `csd_slow_decay`, `harmonic_excitation` |
| Left | **48.6** | `-10.4` | -11.0 | +8.9 | 2.7 | `magnitude_prominence`, `excess_group_delay`, `harmonic_excitation` |
| Left | **582.7** | `-10.2` | -9.3 | +10.2 | 2.6 | `fir_peak_cut` |
| Left | **110.7** | `-10.1` | -9.6 | +3.5 | 3.2 | `magnitude_prominence`, `csd_slow_decay`, `excess_group_delay`, `harmonic_excitation` |
| Right | **291.3** | `-9.4` | -9.9 | +0.0 | 11.1 | `csd_slow_decay` |
| Right | **336.6** | `-7.2` | -6.6 | +7.2 | 0.0 | `fir_peak_cut` |
| Left | **766.6** | `-6.0` | -5.4 | +6.0 | 2.6 | `fir_peak_cut` |
| Left | **76.1** | `-5.8` | -4.3 | +7.1 | 0.0 | `magnitude_prominence`, `excess_group_delay` |

## 4. Harmonic Distortion Analysis (2nd & 3rd Harmonics)

![Harmonic Distortion H2 and H3](charts/distortion_h2_h3.svg)

| Channel | Broadband THD | Midband H2 (100Hz–5kHz) | Midband H3 (100Hz–5kHz) | Peak H2 (Freq / Level) | Peak H3 (Freq / Level) |
|---|---:|---:|---:|---:|---:|
| Left | 0.24% | -45.8 dBc (0.51%) | -45.8 dBc (0.51%) | 42 Hz (-29.1 dBc / 3.51%) | 59 Hz (-24.1 dBc / 6.25%) |
| Right | 0.28% | -46.7 dBc (0.46%) | -46.3 dBc (0.48%) | 40 Hz (-23.5 dBc / 6.68%) | 59 Hz (-32.3 dBc / 2.43%) |

## 5. Room Cumulative Spectral Decay (CSD) Waterfall

![Room CSD Waterfall](charts/room_waterfall.svg)

- **Left Room Decay:** EDT = `351.9 ms` · T20 = `293.0 ms` · Raw decay ridges: `[515.4, 167.1, 27.7, 354.0, 93.8]` Hz · Corrected ridges: `[26.3, 167.1, 515.4, 95.1, 50.4]` Hz
- **Right Room Decay:** EDT = `311.4 ms` · T20 = `318.1 ms` · Raw decay ridges: `[291.3, 106.0, 511.6, 188.9, 54.2]` Hz · Corrected ridges: `[108.3, 289.2, 515.4, 28.9, 61.2]` Hz

## 6. Crossover Phase & Excess Group Delay

![Crossover Excess Group Delay](charts/crossover_phase_gd.svg)

## 7. Recursive Self-Improving Optimization Convergence (Selected: Iteration 2)

| Iter | Score | Mag RMS L/R (dB) | Inter-Res Err L/R (dB) | L/R Match (dB) | XO GD L/R (ms) | T3 Delta (dB) | T4 Pre-Ring (dB) | `G_c` (dB) |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 0 | 2.854 | 0.68 / 0.73 | 1.06 / 1.92 | 1.16 | 0.238 / 0.024 | 1.12 | -25.2 | 4.65 |
| 1 | 2.070 | 0.60 / 0.48 | 1.17 / 0.89 | 0.90 | 0.155 / 0.016 | 1.14 | -25.7 | 4.65 |
| 2 (BEST) | 2.031 | 0.44 / 0.49 | 0.71 / 1.32 | 0.89 | 0.200 / 0.013 | 1.10 | -26.0 | 4.90 |

## 8. Closed-Loop Acoustic Verification Scorecard

| Check | Status | Summary |
|---|:---:|---|
| `T1` | PASS | bypass vs seed REW max err (40-10k Hz) = 1.14 dB (<=2.00 dB) |
| `T2/C8` | FAIL | acoustic active vs target: above 250 Hz = 1.49 dB (<=1.00), below = 2.11 dB (<=2.00), 1/24-oct = 4.87 dB [68 guarded bins] |
| `T3` | PASS | realized delta (active-bypass) vs predicted FIR RMS = 0.97 dB (<=1.50 dB) |
| `T4/C5` | PASS | acoustic pre-ringing = -25.5 dB (<=-20.0 dB), median excess GD = 0.42 ms |
| `T5` | PASS | ETC reflections (report-only): L=6 (first=5.2ms/-17.2dB), R=10 (first=1.2ms/-19.5dB), T20=293/318 ms |
| `T6/C6` | FAIL | acoustic L/R 1/3-oct diff = 0.52 dB (<=0.50), arrival delay diff = 1.8 us (<=150.0 us) |
| `T7` | PASS | stereo sum vs L+R power sum worst comb dip = 5.32 dB at 3977 Hz |
| `T8` | PASS | broadband THD = 0.28% (<=5.00%), H2=0.14%, H3=0.14%, capture_overs=0 |
| `T9` | PASS | playback gain = -7.90 dB, peak = -13.17 dBFS, playback_overs = 0, capture_overs = 0 |
| `C9` | FAIL | aggregate closed-loop verification FAIL (active_profile_hash=fnv1a128:df7c396cca9de9896efae215cbb36811) |

