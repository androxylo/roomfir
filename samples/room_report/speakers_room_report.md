# DIY 3-Way Open-Baffle Left (RS225-8 + W6-2313) / 2-Way Right (W6-2313) Acoustic Report

> **Measurement Setup:** DAC `Speakers (3- Gungnir 2 Unison 384)` · Mic `Microphone (UMIK-1) [WASAPI Exclusive]` (90° listening position, cal `7211809_90deg.txt`) · Path `tier_b_full_player_pipeline` · Max Boost `G_c = 5.61 dB`
> **Active FIR Profile Hash:** `fnv1a128:48821612b9be6fa45039979997f14bb8`

## 1. Detected Speaker Topology & Low-Frequency Capabilities

- **Left Speaker:** **3-Way** (low/mid `180 Hz` [`0.33 ms`], mid/high `2434 Hz` [`0.23 ms`]) · Natural `-6 dB` LF rolloff: **`41.4 Hz`** → Open-Baffle 3-Way dipole EQ floor: **`30.0 Hz`**
  - Dual `< 100 Hz` resonances: **`50.8 Hz`** (+8.3 dB) & **`75.5 Hz`** (+6.5 dB) → valley at **`68.3 Hz`** (depth `5.2 dB`, lifted smoothly by target curve)
  - Sub-50 Hz secondary resonance (below penalized ~50 Hz mode): **`21.8 Hz`** (+6.2 dB)
- **Right Speaker:** **2-Way** (mid/high `2331 Hz` [`0.18 ms`]) · Natural `-6 dB` LF rolloff: **`38.3 Hz`**
  - Dual `< 100 Hz` resonances: **`48.6 Hz`** (+16.3 dB) & **`75.0 Hz`** (+15.0 dB) → valley at **`61.2 Hz`** (depth `12.6 dB`, lifted smoothly by target curve)
  - Sub-50 Hz secondary resonance (below penalized ~50 Hz mode): **`23.8 Hz`** (+6.4 dB)

## 2. Final Speakers Frequency Response

![Final Speakers Frequency Response](charts/speakers_response.svg)

- **Acoustic L/R 1/3-Octave Balance:** `0.61 dB` · **L/R Arrival Time Alignment:** `62.1 µs`
- **Realized FIR Transfer Fidelity (`T3`):** `1.00 dB RMS` · **Acoustic Pre-Ringing (`T4`):** `-24.8 dB`

## 3. Multi-Method Room Resonances & Dampened Frequencies

Room resonances are cross-validated across **four independent acoustic methods**: `magnitude_prominence` (1/12-oct + sub-100 Hz dual/sub-50 Hz scan), `csd_slow_decay` (8-cycle waterfall lingering energy), `excess_group_delay` (phase/GD anomaly), and `harmonic_excitation` (H2/H3 cabinet/driver stress).

![FIR Correction and Dampened Room Resonances](charts/correction_and_dampening.svg)

### Frequencies Dampened to Fix the Room

| Channel | Freq (Hz) | FIR Dampening (dB) | Measured Acoustic Δ (dB) | Raw Peak (dB) | CSD Decay Excess (dB) | Detection Methods |
|---|---:|---:|---:|---:|---:|---|
| Right | **145.7** | `-20.0` | -19.4 | +12.7 | 4.8 | `magnitude_prominence`, `csd_slow_decay` |
| Left | **191.7** | `-19.9` | -19.2 | +8.2 | 11.5 | `magnitude_prominence`, `csd_slow_decay` |
| Left | **238.0** | `-18.5` | -17.7 | +18.5 | 0.0 | `fir_peak_cut` |
| Right | **198.7** | `-17.8` | -17.5 | +8.7 | 7.5 | `magnitude_prominence`, `csd_slow_decay` |
| Left | **144.6** | `-17.6` | -16.5 | +7.3 | 8.0 | `magnitude_prominence`, `csd_slow_decay` |
| Right | **75.0** | `-16.1` | -14.9 | +15.0 | 0.0 | `magnitude_prominence` |
| Left | **354.0** | `-15.1` | -14.7 | +0.0 | 11.0 | `csd_slow_decay` |
| Left | **111.5** | `-13.1` | -12.4 | +4.9 | 3.4 | `magnitude_prominence`, `csd_slow_decay`, `excess_group_delay` |
| Right | **48.6** | `-12.9` | -10.0 | +16.3 | 7.3 | `magnitude_prominence`, `csd_slow_decay`, `excess_group_delay` |
| Right | **89.2** | `-12.2` | -11.0 | +7.3 | 4.2 | `magnitude_prominence`, `csd_slow_decay`, `excess_group_delay` |
| Left | **578.5** | `-11.3` | -10.3 | +11.3 | 1.4 | `fir_peak_cut` |
| Right | **289.2** | `-11.2` | -11.3 | +0.0 | 10.0 | `csd_slow_decay` |
| Right | **250.3** | `-11.1` | -12.1 | +0.0 | 6.6 | `csd_slow_decay` |
| Right | **334.2** | `-10.3` | -9.7 | +10.3 | 0.0 | `fir_peak_cut` |
| Left | **50.8** | `-9.8` | -9.0 | +8.3 | 12.3 | `magnitude_prominence`, `csd_slow_decay`, `excess_group_delay`, `harmonic_excitation` |
| Left | **433.4** | `-9.5` | -9.1 | +9.5 | 0.0 | `fir_peak_cut` |

## 4. Harmonic Distortion Analysis (2nd & 3rd Harmonics)

![Harmonic Distortion H2 and H3](charts/distortion_h2_h3.svg)

| Channel | Broadband THD | Midband H2 (100Hz–5kHz) | Midband H3 (100Hz–5kHz) | Peak H2 (Freq / Level) | Peak H3 (Freq / Level) |
|---|---:|---:|---:|---:|---:|
| Left | 0.15% | -43.2 dBc (0.69%) | -41.9 dBc (0.80%) | 59 Hz (-26.2 dBc / 4.90%) | 41 Hz (-18.6 dBc / 11.80%) |
| Right | 0.29% | -42.2 dBc (0.78%) | -42.7 dBc (0.73%) | 59 Hz (-23.5 dBc / 6.66%) | 41 Hz (-21.3 dBc / 8.56%) |

## 5. Room Cumulative Spectral Decay (CSD) Waterfall

![Room CSD Waterfall](charts/room_waterfall.svg)

- **Left Room Decay:** EDT = `302.0 ms` · T20 = `303.4 ms` · Raw decay ridges: `[20.7, 55.8, 167.1, 354.0, 511.6]` Hz · Corrected ridges: `[24.8, 52.6, 165.9, 354.0, 511.6]` Hz
- **Right Room Decay:** EDT = `343.1 ms` · T20 = `293.5 ms` · Raw decay ridges: `[58.6, 289.2, 109.1, 187.5, 511.6]` Hz · Corrected ridges: `[20.4, 36.7, 287.2, 553.9, 119.0]` Hz

## 6. Crossover Phase & Excess Group Delay

![Crossover Excess Group Delay](charts/crossover_phase_gd.svg)

## 7. Recursive Self-Improving Optimization Convergence (Selected: Iteration 1)

| Iter | Score | Mag RMS L/R (dB) | Inter-Res Err L/R (dB) | L/R Match (dB) | XO GD L/R (ms) | T3 Delta (dB) | T4 Pre-Ring (dB) | `G_c` (dB) |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 0 | 2.347 | 0.59 / 0.55 | 0.71 / 1.14 | 1.24 | 0.113 / 0.030 | 0.99 | -25.4 | 5.16 |
| 1 (BEST) | 2.098 | 0.56 / 0.49 | 1.13 / 0.71 | 1.03 | 0.198 / 0.014 | 0.94 | -26.0 | 5.62 |
| 2 | 2.183 | 0.42 / 0.56 | 0.59 / 1.73 | 0.89 | 0.216 / 0.009 | 0.96 | -24.3 | 5.53 |

## 8. Closed-Loop Acoustic Verification Scorecard

| Check | Status | Summary |
|---|:---:|---|
| `T1` | PASS | bypass vs seed REW max err (40-10k Hz) = 1.32 dB (<=2.00 dB) |
| `T2/C8` | FAIL | acoustic active vs target: above 250 Hz = 1.84 dB (<=1.00), below = 3.01 dB (<=2.00), 1/24-oct = 5.12 dB [84 guarded bins] |
| `T3` | PASS | realized delta (active-bypass) vs predicted FIR RMS = 1.00 dB (<=1.50 dB) |
| `T4/C5` | PASS | acoustic pre-ringing = -24.8 dB (<=-20.0 dB), median excess GD = 0.31 ms |
| `T5` | PASS | ETC reflections (report-only): L=9 (first=1.3ms/-21.4dB), R=9 (first=1.2ms/-23.1dB), T20=303/293 ms |
| `T6/C6` | FAIL | acoustic L/R 1/3-oct diff = 0.61 dB (<=0.50), arrival delay diff = 62.1 us (<=150.0 us) |
| `T7` | PASS | stereo sum vs L+R power sum worst comb dip = 0.00 dB at 100 Hz |
| `T8` | PASS | broadband THD = 0.29% (<=5.00%), H2=0.20%, H3=0.15%, capture_overs=0 |
| `T9` | PASS | playback gain = -8.62 dB, peak = -15.57 dBFS, playback_overs = 0, capture_overs = 0 |
| `C9` | FAIL | aggregate closed-loop verification FAIL (active_profile_hash=fnv1a128:48821612b9be6fa45039979997f14bb8) |

