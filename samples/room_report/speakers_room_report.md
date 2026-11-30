# 5-Position DIY 3-Way Open-Baffle Left (RS225-8 + W6-2313) / 2-Way Right (W6-2313) Room &amp; Treatment Report

> **Measurement Setup:** DAC `Speakers (3- Gungnir 2 Unison 384)` · Mic `Microphone (UMIK-1) [WASAPI Exclusive]` (90° listening position, cal `7211809_90deg.txt`) · Path `tier_b_full_player_pipeline` · Max Boost `G_c = 2.65 dB`
> **Active FIR Profile Hash:** `fnv1a128:555f987c73f0f16151a9cafb7f161010`

## 1. Detected Speaker Topology & Low-Frequency Capabilities

- **Left Speaker:** **3-Way** (low/mid `159 Hz` [`0.46 ms`], mid/high `2487 Hz` [`0.22 ms`]) · Natural `-6 dB` LF rolloff: **`43.3 Hz`**
  - Dual `< 100 Hz` resonances: **`49.7 Hz`** (+6.0 dB) & **`76.1 Hz`** (+3.3 dB) → valley at **`59.9 Hz`** (depth `2.4 dB`, lifted smoothly by target curve)
  - Sub-50 Hz secondary resonance (below penalized ~50 Hz mode): **`31.3 Hz`** (+3.3 dB)
- **Right Speaker:** **2-Way** (mid/high `2365 Hz` [`0.17 ms`]) · Natural `-6 dB` LF rolloff: **`39.4 Hz`**
  - Dual `< 100 Hz` resonances: **`48.6 Hz`** (+12.1 dB) & **`75.0 Hz`** (+11.7 dB) → valley at **`61.7 Hz`** (depth `8.0 dB`, lifted smoothly by target curve)
  - Sub-50 Hz secondary resonance (below penalized ~50 Hz mode): **`24.1 Hz`** (+5.6 dB)

## 2. Final Speakers Frequency Response

![Final Speakers Frequency Response](charts/speakers_response.svg)

- **Acoustic L/R 1/3-Octave Balance:** `1.01 dB` · **L/R Arrival Time Alignment:** `60.8 µs`
- **Realized FIR Transfer Fidelity (`T3`):** `0.77 dB RMS` · **Acoustic Pre-Ringing (`T4`):** `-27.5 dB`

## 3. Multi-Method Room Resonances & Dampened Frequencies

Room resonances are cross-validated across **four independent acoustic methods**: `magnitude_prominence` (1/12-oct + sub-100 Hz dual/sub-50 Hz scan), `csd_slow_decay` (8-cycle waterfall lingering energy), `excess_group_delay` (phase/GD anomaly), and `harmonic_excitation` (H2/H3 cabinet/driver stress).

![FIR Correction and Dampened Room Resonances](charts/correction_and_dampening.svg)

### Frequencies Dampened to Fix the Room

| Channel | Freq (Hz) | FIR Dampening (dB) | Measured Acoustic Δ (dB) | Raw Peak (dB) | CSD Decay Excess (dB) | Detection Methods |
|---|---:|---:|---:|---:|---:|---|
| Right | **145.7** | `-17.8` | -16.5 | +11.0 | 3.6 | `magnitude_prominence`, `csd_slow_decay`, `theoretical_room_mode` |
| Left | **191.7** | `-16.6` | -15.6 | +5.5 | 13.3 | `magnitude_prominence`, `csd_slow_decay`, `theoretical_room_mode` |
| Right | **229.6** | `-14.8` | -13.9 | +14.8 | 0.0 | `fir_peak_cut` |
| Right | **75.0** | `-14.6` | -13.1 | +11.7 | 0.0 | `magnitude_prominence`, `excess_group_delay`, `theoretical_room_mode` |
| Left | **145.7** | `-14.5` | -13.8 | +5.1 | 7.3 | `magnitude_prominence`, `csd_slow_decay`, `theoretical_room_mode` |
| Left | **257.7** | `-13.8` | -14.2 | +0.0 | 8.9 | `csd_slow_decay`, `theoretical_room_mode` |
| Right | **194.4** | `-11.7` | -11.8 | +0.0 | 9.9 | `csd_slow_decay`, `theoretical_room_mode` |
| Left | **341.5** | `-11.5` | -11.1 | +11.5 | 1.5 | `fir_peak_cut` |
| Right | **89.8** | `-10.4` | -8.9 | +6.8 | 4.9 | `magnitude_prominence`, `csd_slow_decay`, `excess_group_delay`, `harmonic_excitation` |
| Right | **48.6** | `-10.1` | -8.8 | +12.1 | 7.3 | `magnitude_prominence`, `csd_slow_decay`, `excess_group_delay`, `harmonic_excitation` |
| Left | **608.5** | `-9.2` | -8.4 | +9.2 | 0.0 | `fir_peak_cut` |
| Left | **442.9** | `-9.2` | -8.7 | +9.2 | 0.0 | `fir_peak_cut` |
| Left | **49.7** | `-9.1` | -8.4 | +6.0 | 6.9 | `magnitude_prominence`, `csd_slow_decay`, `excess_group_delay`, `harmonic_excitation` |
| Right | **297.7** | `-8.5` | -10.2 | +0.0 | 8.2 | `csd_slow_decay`, `theoretical_room_mode` |
| Left | **111.5** | `-8.3` | -8.1 | +8.3 | 0.0 | `fir_peak_cut` |
| Left | **76.1** | `-6.4` | -5.6 | +3.3 | 0.0 | `magnitude_prominence`, `excess_group_delay`, `harmonic_excitation`, `theoretical_room_mode` |

## Suggested Position Changes (Predicted — Unverified)

> _Note:_ All position-move and acoustic-treatment effects below are physics-based predictions (unverified) from approximate room geometry. Confirm improvements with a follow-up sweep.

| Target | Current `[x,y,z]` (m) | Suggested `[x,y,z]` (m) | Delta (cm) | Predicted Effect | Status |
|---|---|---|---:|---|:---:|
| **Listening Position** | `[1.83, 1.24, 0.95]` | `[1.91, 1.10, 0.89]` | `+8, -14, -6` (17 cm) | Mode (0,2,0) @113Hz (+1.6 dB); Mode (5,0,0) @201Hz (+1.4 dB) | Predicted (unverified) |
| **Left Speaker** | `[1.22, 0.30, 0.95]` | `[1.09, 0.32, 0.89]` | `-13, +2, -6` (14 cm) | Mode (3,0,2) @191Hz (+1.6 dB); SBIR (floor) @90Hz (+1.6 dB) | Predicted (unverified) |
| **Right Speaker** | `[2.34, 0.30, 0.95]` | `[2.31, 0.32, 0.89]` | `-3, +2, -6` (7 cm) | Mode (0,0,4) @297Hz (+1.1 dB); Mode (0,0,2) @148Hz (+0.9 dB) | Predicted (unverified) |

## Suggested Acoustic Treatment (Predicted — Unverified)

| Problem | Treatment | Placement Location | Predicted Δ (dB) | Status |
|---|---|---|---:|:---:|
| Right 111.5 Hz mode (0,2,0) (+0.0 dB peak, CSD +18.6 dB, Q=6.0) | **Bass Trap** | Rear wall center (2.13 m from left wall, 0.95 m height) modal antinode (`[2.13, 3.05, 0.95] m`) | `+6.5` | Predicted (unverified) |
| Left floor reflection (3.2 ms, -6.6 dB rel direct) | **Broadband Absorber** | Floor reflection point (thick rug): 1.52 m from left wall, 0.77 m from front wall (`[1.52, 0.77, 0.00] m`) | `+9.0` | Predicted (unverified) |
| Right floor reflection (3.2 ms, -6.9 dB rel direct) | **Broadband Absorber** | Floor reflection point (thick rug): 2.08 m from left wall, 0.77 m from front wall (`[2.08, 0.77, 0.00] m`) | `+9.0` | Predicted (unverified) |
| Left 191.7 Hz mode (3,0,2) (+5.5 dB peak, CSD +13.3 dB, Q=11.1) | **Bass Trap** | Left wall midpoint (1.52 m from front wall, ear height) pressure antinode (`[0.00, 1.52, 0.95] m`) | `+6.0` | Predicted (unverified) |
| Right 48.6 Hz low-frequency room mode (+12.1 dB peak, CSD +7.3 dB, Q=9.5) | **Bass Trap** | Rear-right corner bass trap (straddling corner at [4.12, 2.90] m) (`[4.12, 2.90, 1.16] m`) | `+5.6` | Predicted (unverified) |
| Right ceiling reflection (4.9 ms, -13.6 dB rel direct) | **Broadband Absorber** | Ceiling cloud first-reflection point: 2.08 m from left wall, 0.77 m from front wall (`[2.08, 0.77, 2.31] m`) | `+5.7` | Predicted (unverified) |
| Left ceiling reflection (5.4 ms, -15.3 dB rel direct) | **Broadband Absorber** | Ceiling cloud first-reflection point: 1.52 m from left wall, 0.77 m from front wall (`[1.52, 0.77, 2.31] m`) | `+4.8` | Predicted (unverified) |
| Left left_wall reflection (5.4 ms, -15.3 dB rel direct) | **Broadband Absorber** | Left wall first-reflection mirror point: 0.68 m from front wall, 0.95 m height (`[0.00, 0.68, 0.95] m`) | `+4.8` | Predicted (unverified) |


## 4. Harmonic Distortion Analysis (2nd & 3rd Harmonics)

![Harmonic Distortion H2 and H3](charts/distortion_h2_h3.svg)

| Channel | Broadband THD | Midband H2 (100Hz–5kHz) | Midband H3 (100Hz–5kHz) | Peak H2 (Freq / Level) | Peak H3 (Freq / Level) |
|---|---:|---:|---:|---:|---:|
| Left | 0.20% | -47.3 dBc (0.43%) | -46.7 dBc (0.46%) | 94 Hz (-30.3 dBc / 3.05%) | 42 Hz (-35.3 dBc / 1.72%) |
| Right | 0.12% | -47.5 dBc (0.42%) | -47.4 dBc (0.43%) | 41 Hz (-26.6 dBc / 4.69%) | 43 Hz (-34.5 dBc / 1.89%) |

## 5. Room Cumulative Spectral Decay (CSD) Waterfall

![Room CSD Waterfall](charts/room_waterfall.svg)

- **Left Room Decay:** EDT = `287.1 ms` · T20 = `295.7 ms` · Raw decay ridges: `[522.9, 169.5, 257.7, 95.1, 53.8]` Hz · Corrected ridges: `[522.9, 257.7, 168.3, 22.0, 96.5]` Hz
- **Right Room Decay:** EDT = `284.9 ms` · T20 = `302.9 ms` · Raw decay ridges: `[111.5, 194.4, 582.7, 297.7, 52.6]` Hz · Corrected ridges: `[111.5, 582.7, 194.4, 61.7, 20.4]` Hz

## 6. Crossover Phase & Excess Group Delay

![Crossover Excess Group Delay](charts/crossover_phase_gd.svg)

## 7. Recursive Self-Improving Optimization Convergence (Selected: Iteration 2)

| Iter | Score | Mag RMS L/R (dB) | Inter-Res Err L/R (dB) | L/R Match (dB) | XO GD L/R (ms) | T3 Delta (dB) | T4 Pre-Ring (dB) | `G_c` (dB) |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 0 | 5.201 | 1.17 / 1.07 | 0.63 / 1.08 | 1.60 | 0.169 / 0.026 | 0.73 | -26.4 | 1.92 |
| 1 | 4.491 | 0.79 / 0.76 | 0.55 / 0.72 | 1.48 | 0.092 / 0.014 | 0.74 | -26.4 | 2.52 |
| 2 (BEST) | 4.202 | 0.60 / 0.57 | 0.46 / 0.67 | 1.42 | 0.091 / 0.010 | 0.75 | -27.0 | 2.66 |

## 8. Closed-Loop Acoustic Verification Scorecard

| Check | Status | Summary |
|---|:---:|---|
| `T1` | FAIL | bypass vs seed REW max err (40-10k Hz) = 5.91 dB (<=2.00 dB) |
| `T2/C8` | FAIL | acoustic active vs target: above 250 Hz = 3.42 dB (<=1.00), below = 1.62 dB (<=2.00), 1/24-oct = 12.47 dB [111 guarded bins] |
| `T3` | PASS | realized delta (active-bypass) vs predicted FIR RMS = 0.77 dB (<=1.50 dB) |
| `T4/C5` | PASS | acoustic pre-ringing = -27.5 dB (<=-20.0 dB), median excess GD = 0.70 ms |
| `T5` | PASS | ETC reflections (report-only): L=14 (first=1.2ms/-23.0dB), R=11 (first=1.0ms/-18.5dB), T20=296/303 ms |
| `T6/C6` | FAIL | acoustic L/R 1/3-oct diff = 1.01 dB (<=0.50), arrival delay diff = 60.8 us (<=150.0 us) |
| `T7` | PASS | stereo sum vs L+R power sum worst comb dip = 1.91 dB at 100 Hz |
| `T8` | PASS | broadband THD = 0.53% (<=5.00%), H2=0.09%, H3=0.34%, capture_overs=0 |
| `T9` | PASS | playback gain = -5.66 dB, peak = -12.93 dBFS, playback_overs = 0, capture_overs = 0 |
| `C9` | FAIL | aggregate closed-loop verification FAIL (active_profile_hash=fnv1a128:555f987c73f0f16151a9cafb7f161010) |

