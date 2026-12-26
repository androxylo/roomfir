# Speakers &amp; Room Acoustic Report

> **Measurement Setup:** DAC `Simulated DAC (loopback)` · Mic `Simulated measurement mic (loopback)` (90° listening position, cal `7211809_90deg.txt`) · Path `tier_b_full_player_pipeline` · Max Boost `G_c = 4.07 dB`
> **Active FIR Profile Hash:** `fnv1a128:95d3580bb0cad427fa5dd60f227af1c0`

## 1. Detected Speaker Topology & Low-Frequency Capabilities

- **Left Speaker:** **3-Way** (low/mid `159 Hz` [`0.46 ms`], mid/high `2487 Hz` [`0.22 ms`]) · Natural `-6 dB` LF rolloff: **`39.6 Hz`** → Open-Baffle 3-Way dipole EQ floor: **`30.0 Hz`**
  - Dual `< 100 Hz` resonances: **`53.8 Hz`** (+6.3 dB) & **`76.1 Hz`** (+5.3 dB) → valley at **`68.3 Hz`** (depth `3.7 dB`, lifted smoothly by target curve)
  - Sub-50 Hz secondary resonance (below penalized ~50 Hz mode): **`24.0 Hz`** (+11.1 dB)
- **Right Speaker:** **2-Way** (mid/high `2365 Hz` [`0.17 ms`]) · Natural `-6 dB` LF rolloff: **`41.3 Hz`**
  - Dual `< 100 Hz` resonances: **`49.0 Hz`** (+18.4 dB) & **`74.4 Hz`** (+14.4 dB) → valley at **`61.2 Hz`** (depth `12.3 dB`, lifted smoothly by target curve)
  - Sub-50 Hz secondary resonance (below penalized ~50 Hz mode): **`24.0 Hz`** (+7.5 dB)

### Asymmetric Sub-100 Hz Omnidirectional Bass Targets

Below `100 Hz`, bass radiation is strictly omnidirectional; each speaker uses its own capability-adapted target curve (with smooth power-sum compensation when one speaker extends deeper than the other), while targets `>= 100 Hz` remain matched for stereo imaging.

| Band (Hz) | Left Target (rel mid) | Right Target (rel mid) | L−R Target Δ | Left Omni Comp | Right Omni Comp | Left FIR | Right FIR |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 31.5 | -7.9 dB | -4.8 dB | -3.1 dB | +0.0 dB | +0.0 dB | -0.1 dB | -0.0 dB |
| 40.0 | +7.5 dB | -5.9 dB | +13.4 dB | +2.6 dB | +0.0 dB | +3.7 dB | -0.0 dB |
| 50.0 | +3.2 dB | +1.6 dB | +1.6 dB | +0.0 dB | +0.0 dB | -5.1 dB | -6.6 dB |
| 63.0 | +5.6 dB | +5.0 dB | +0.6 dB | +0.3 dB | +0.0 dB | -0.6 dB | +0.0 dB |
| 80.0 | +4.9 dB | +2.3 dB | +2.5 dB | +0.0 dB | +0.0 dB | -3.0 dB | -10.5 dB |
| 100.0 | +3.1 dB | +1.8 dB | +1.2 dB | +0.0 dB | +0.0 dB | -6.9 dB | -4.2 dB |

## 2. Final Speakers Frequency Response

![Final Speakers Frequency Response](charts/speakers_response.svg)

- **Acoustic L/R 1/3-Octave Balance:** `2.51 dB` · **L/R Arrival Time Alignment:** `38.0 µs`
- **Realized FIR Transfer Fidelity (`T3`):** `0.79 dB RMS` · **Acoustic Pre-Ringing (`T4`):** `-26.1 dB`

## 3. Multi-Method Room Resonances & Dampened Frequencies

Room resonances are cross-validated across **four independent acoustic methods**: `magnitude_prominence` (1/12-oct + sub-100 Hz dual/sub-50 Hz scan), `csd_slow_decay` (8-cycle waterfall lingering energy), `excess_group_delay` (phase/GD anomaly), and `harmonic_excitation` (H2/H3 cabinet/driver stress).

![FIR Correction and Dampened Room Resonances](charts/correction_and_dampening.svg)

### Frequencies Dampened to Fix the Room

| Channel | Freq (Hz) | FIR Dampening (dB) | Measured Acoustic Δ (dB) | Raw Peak (dB) | CSD Decay Excess (dB) | Detection Methods |
|---|---:|---:|---:|---:|---:|---|
| Right | **146.7** | `-20.0` | -19.6 | +12.7 | 3.6 | `magnitude_prominence`, `csd_slow_decay`, `theoretical_room_mode` |
| Left | **188.9** | `-18.5` | -17.7 | +6.1 | 13.3 | `magnitude_prominence`, `csd_slow_decay`, `theoretical_room_mode` |
| Left | **146.7** | `-18.4` | -17.5 | +5.9 | 8.4 | `magnitude_prominence`, `csd_slow_decay`, `theoretical_room_mode` |
| Right | **226.3** | `-15.4` | -15.1 | +15.4 | 0.0 | `fir_peak_cut` |
| Left | **257.7** | `-15.2` | -15.7 | +0.0 | 9.0 | `csd_slow_decay`, `theoretical_room_mode` |
| Left | **127.0** | `-14.9` | -14.6 | +14.9 | 0.0 | `fir_peak_cut` |
| Right | **194.4** | `-14.9` | -14.5 | +0.0 | 9.9 | `csd_slow_decay`, `theoretical_room_mode` |
| Right | **74.4** | `-14.4` | -12.9 | +14.4 | 0.0 | `magnitude_prominence`, `excess_group_delay`, `theoretical_room_mode` |
| Left | **334.2** | `-13.0` | -12.7 | +13.0 | 1.1 | `fir_peak_cut` |
| Left | **526.6** | `-12.2` | -11.2 | +12.2 | 17.3 | `fir_peak_cut` |
| Right | **89.8** | `-11.0` | -10.1 | +8.4 | 4.9 | `magnitude_prominence`, `csd_slow_decay`, `excess_group_delay` |
| Right | **297.7** | `-10.9` | -12.3 | +0.0 | 8.2 | `csd_slow_decay`, `theoretical_room_mode` |
| Left | **449.3** | `-10.3` | -10.2 | +10.3 | 0.0 | `fir_peak_cut` |
| Left | **718.4** | `-7.9` | -6.9 | +7.9 | 16.3 | `fir_peak_cut` |
| Right | **49.0** | `-7.2` | -6.0 | +18.4 | 7.3 | `magnitude_prominence`, `csd_slow_decay`, `excess_group_delay` |
| Left | **924.9** | `-6.7` | -6.3 | +6.7 | 6.2 | `fir_peak_cut` |

## Suggested Position Changes (Predicted — Unverified)

> _Note:_ All position-move and acoustic-treatment effects below are physics-based predictions (unverified) from approximate room geometry. Confirm improvements with a follow-up sweep.

| Target | Current `[x,y,z]` (m) | Suggested `[x,y,z]` (m) | Delta (cm) | Predicted Effect | Status |
|---|---|---|---:|---|:---:|
| **Listening Position** | `[1.83, 1.24, 0.95]` | `[1.95, 1.10, 0.89]` | `+12, -14, -6` (19 cm) | Mode (5,0,0) @201Hz (+2.1 dB); Mode (0,2,0) @113Hz (+1.6 dB) | Predicted (unverified) |
| **Left Speaker** | `[1.22, 0.30, 0.95]` | `[1.16, 0.52, 0.89]` | `-6, +22, -6` (24 cm) | Mode (0,2,2) @186Hz (+2.1 dB); SBIR (floor) @90Hz (+1.5 dB) | Predicted (unverified) |
| **Right Speaker** | `[2.34, 0.30, 0.95]` | `[2.31, 0.32, 0.89]` | `-3, +2, -6` (7 cm) | Mode (0,0,4) @297Hz (+1.1 dB); Mode (0,0,2) @148Hz (+0.9 dB) | Predicted (unverified) |

## Suggested Acoustic Treatment (Predicted — Unverified)

| Problem | Treatment | Placement Location | Predicted Δ (dB) | Status |
|---|---|---|---:|:---:|
| Right 49.0 Hz low-frequency room mode (+18.4 dB peak, CSD +7.3 dB, Q=9.4) | **Bass Trap** | Rear-right corner bass trap (straddling corner at [4.12, 2.90] m) (`[4.12, 2.90, 1.16] m`) | `+7.2` | Predicted (unverified) |
| Left 188.9 Hz mode (0,2,2) (+6.1 dB peak, CSD +13.3 dB, Q=10.9) | **Bass Trap** | Rear wall center (2.13 m from left wall, 0.95 m height) modal antinode (`[2.13, 3.05, 0.95] m`) | `+6.2` | Predicted (unverified) |
| Left floor reflection (3.2 ms, -6.6 dB rel direct) | **Broadband Absorber** | Floor reflection point (thick rug): 1.52 m from left wall, 0.77 m from front wall (`[1.52, 0.77, 0.00] m`) | `+9.0` | Predicted (unverified) |
| Right floor reflection (3.2 ms, -6.9 dB rel direct) | **Broadband Absorber** | Floor reflection point (thick rug): 2.08 m from left wall, 0.77 m from front wall (`[2.08, 0.77, 0.00] m`) | `+9.0` | Predicted (unverified) |
| Right ceiling reflection (4.9 ms, -13.5 dB rel direct) | **Broadband Absorber** | Ceiling cloud first-reflection point: 2.08 m from left wall, 0.77 m from front wall (`[2.08, 0.77, 2.31] m`) | `+5.8` | Predicted (unverified) |
| Left left_wall reflection (4.9 ms, -14.6 dB rel direct) | **Broadband Absorber** | Left wall first-reflection mirror point: 0.68 m from front wall, 0.95 m height (`[0.00, 0.68, 0.95] m`) | `+5.1` | Predicted (unverified) |
| Left 24.0 Hz low-frequency room mode (+11.1 dB peak, CSD +5.0 dB, Q=12.1) | **Bass Trap** | Rear-left corner bass trap (straddling corner at [0.15, 2.90] m) (`[0.15, 2.90, 1.16] m`) | `+4.5` | Predicted (unverified) |
| Left back_wall reflection (10.1 ms, -13.0 dB rel direct) | **Diffusor** | Rear wall behind listener: 1.59 m from left wall, 0.95 m height (`[1.59, 3.05, 0.95] m`) | `+6.1` | Predicted (unverified) |


## 4. Harmonic Distortion Analysis (2nd & 3rd Harmonics)

![Harmonic Distortion H2 and H3](charts/distortion_h2_h3.svg)

| Channel | Broadband THD | Midband H2 (100Hz–5kHz) | Midband H3 (100Hz–5kHz) | Peak H2 (Freq / Level) | Peak H3 (Freq / Level) |
|---|---:|---:|---:|---:|---:|
| Left | 0.00% | — | — | 41 Hz (-77.7 dBc / 0.01%) | 5869 Hz (-40.4 dBc / 0.96%) |
| Right | 0.00% | — | — | 41 Hz (-78.4 dBc / 0.01%) | 5869 Hz (-41.7 dBc / 0.82%) |

## 5. Room Cumulative Spectral Decay (CSD) Waterfall

![Room CSD Waterfall](charts/room_waterfall.svg)

- **Left Room Decay:** EDT = `276.4 ms` · T20 = `278.0 ms` · Raw decay ridges: `[526.6, 169.5, 257.7, 95.1, 53.8]` Hz · Corrected ridges: `[522.9, 20.4, 168.3, 257.7, 95.1]` Hz
- **Right Room Decay:** EDT = `295.6 ms` · T20 = `296.4 ms` · Raw decay ridges: `[111.5, 194.4, 582.7, 297.7, 52.6]` Hz · Corrected ridges: `[111.5, 194.4, 582.7, 62.6, 295.6]` Hz

## 6. Crossover Phase & Excess Group Delay

![Crossover Excess Group Delay](charts/crossover_phase_gd.svg)

## 7. Closed-Loop Acoustic Verification Scorecard

| Check | Status | Summary |
|---|:---:|---|
| `T1` | PASS | bypass vs seed measurement max err (40-10k Hz) = 0.00 dB (<=2.00 dB) |
| `T2/C8` | FAIL | acoustic active vs target: above 250 Hz = 5.32 dB (<=1.00), below = 6.41 dB (<=2.00), 1/24-oct = 11.68 dB [174 guarded bins] |
| `T3` | PASS | realized delta (active-bypass) vs predicted FIR RMS = 0.79 dB (<=1.50 dB) |
| `T4/C5` | PASS | acoustic pre-ringing = -26.1 dB (<=-20.0 dB), median excess GD = 0.80 ms (<=6.0 ms) |
| `T5` | PASS | ETC reflections (report-only): L=9 (first=1.1ms/-22.5dB), R=12 (first=1.0ms/-17.5dB), T20=278/296 ms |
| `T6/C6` | FAIL | acoustic L/R 1/3-oct diff = 2.51 dB (<=0.50), arrival delay diff = 38.0 us (<=150.0 us) |
| `T7` | PASS | stereo sum vs L+R power sum worst comb dip = 1.54 dB at 99 Hz |
| `T8` | PASS | broadband THD = 0.00% (<=5.00%), H2=0.00%, H3=0.00%, capture_overs=0 |
| `T9` | PASS | playback gain = -7.10 dB, peak = -22.61 dBFS, playback_overs = 0, capture_overs = 0 |
| `C9` | FAIL | aggregate closed-loop verification FAIL (active_profile_hash=fnv1a128:95d3580bb0cad427fa5dd60f227af1c0) |

