# 5-Position Asymmetric Sub-100 Hz Omni Bass Report (3-Way OB Left / 2-Way Right)

> **Measurement Setup:** DAC `Simulated DAC (loopback)` · Mic `Simulated UMIK-1 (loopback)` (90° listening position, cal `7211809_90deg.txt`) · Path `tier_b_full_player_pipeline` · Max Boost `G_c = 4.00 dB`
> **Active FIR Profile Hash:** `fnv1a128:41c36bcb0d4b827afec892b217208ee6`

## 1. Detected Speaker Topology & Low-Frequency Capabilities

- **Left Speaker:** **3-Way** (low/mid `159 Hz` [`0.46 ms`], mid/high `2487 Hz` [`0.22 ms`]) · Natural `-6 dB` LF rolloff: **`37.8 Hz`** → Open-Baffle 3-Way dipole EQ floor: **`32.9 Hz`**
  - Dual `< 100 Hz` resonances: **`49.7 Hz`** (+6.0 dB) & **`76.1 Hz`** (+3.3 dB) → valley at **`59.9 Hz`** (depth `2.4 dB`, lifted smoothly by target curve)
  - Sub-50 Hz secondary resonance (below penalized ~50 Hz mode): **`31.3 Hz`** (+3.3 dB)
- **Right Speaker:** **2-Way** (mid/high `2365 Hz` [`0.17 ms`]) · Natural `-6 dB` LF rolloff: **`41.3 Hz`**
  - Dual `< 100 Hz` resonances: **`48.6 Hz`** (+12.1 dB) & **`75.0 Hz`** (+11.7 dB) → valley at **`61.7 Hz`** (depth `8.0 dB`, lifted smoothly by target curve)
  - Sub-50 Hz secondary resonance (below penalized ~50 Hz mode): **`24.1 Hz`** (+5.6 dB)

### Asymmetric Sub-100 Hz Omnidirectional Bass Targets

Below `100 Hz`, bass radiation is strictly omnidirectional; each speaker uses its own capability-adapted target curve (with smooth power-sum compensation when one speaker extends deeper than the other), while targets `>= 100 Hz` remain matched for stereo imaging.

| Band (Hz) | Left Target (rel mid) | Right Target (rel mid) | L−R Target Δ | Left Omni Comp | Right Omni Comp | Left FIR | Right FIR |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 31.5 | -8.7 dB | -7.1 dB | -1.6 dB | +0.0 dB | +0.0 dB | -0.1 dB | -0.0 dB |
| 40.0 | +4.3 dB | -6.3 dB | +10.6 dB | +1.7 dB | +0.0 dB | +3.8 dB | -0.0 dB |
| 50.0 | +1.5 dB | +1.4 dB | +0.2 dB | +0.0 dB | +0.0 dB | -4.6 dB | -6.0 dB |
| 63.0 | +5.6 dB | +2.7 dB | +2.9 dB | +1.2 dB | +0.0 dB | +0.2 dB | +0.0 dB |
| 80.0 | +2.7 dB | +1.5 dB | +1.2 dB | +0.0 dB | +0.0 dB | -3.2 dB | -9.9 dB |
| 100.0 | +3.0 dB | +2.0 dB | +1.0 dB | +0.0 dB | +0.0 dB | -5.4 dB | -2.5 dB |

## 2. Final Speakers Frequency Response

![Final Speakers Frequency Response](charts/speakers_response.svg)

- **Acoustic L/R 1/3-Octave Balance:** `2.51 dB` · **L/R Arrival Time Alignment:** `2.9 µs`
- **Realized FIR Transfer Fidelity (`T3`):** `0.70 dB RMS` · **Acoustic Pre-Ringing (`T4`):** `-27.3 dB`

## 3. Multi-Method Room Resonances & Dampened Frequencies

Room resonances are cross-validated across **four independent acoustic methods**: `magnitude_prominence` (1/12-oct + sub-100 Hz dual/sub-50 Hz scan), `csd_slow_decay` (8-cycle waterfall lingering energy), `excess_group_delay` (phase/GD anomaly), and `harmonic_excitation` (H2/H3 cabinet/driver stress).

![FIR Correction and Dampened Room Resonances](charts/correction_and_dampening.svg)

### Frequencies Dampened to Fix the Room

| Channel | Freq (Hz) | FIR Dampening (dB) | Measured Acoustic Δ (dB) | Raw Peak (dB) | CSD Decay Excess (dB) | Detection Methods |
|---|---:|---:|---:|---:|---:|---|
| Right | **145.7** | `-17.0` | -15.8 | +11.0 | 3.6 | `magnitude_prominence`, `csd_slow_decay`, `theoretical_room_mode` |
| Left | **191.7** | `-16.0` | -15.2 | +5.5 | 13.3 | `magnitude_prominence`, `csd_slow_decay`, `theoretical_room_mode` |
| Left | **145.7** | `-14.3` | -13.5 | +5.1 | 7.3 | `magnitude_prominence`, `csd_slow_decay`, `theoretical_room_mode` |
| Right | **226.3** | `-13.8` | -13.4 | +13.8 | 0.0 | `fir_peak_cut` |
| Left | **257.7** | `-13.6` | -14.1 | +0.0 | 8.9 | `csd_slow_decay`, `theoretical_room_mode` |
| Right | **75.0** | `-13.4` | -12.0 | +11.7 | 0.0 | `magnitude_prominence`, `excess_group_delay`, `theoretical_room_mode` |
| Right | **194.4** | `-13.0` | -12.5 | +0.0 | 9.9 | `csd_slow_decay`, `theoretical_room_mode` |
| Left | **334.2** | `-11.4` | -11.1 | +11.4 | 1.1 | `fir_peak_cut` |
| Left | **526.6** | `-10.6` | -9.5 | +10.6 | 17.3 | `fir_peak_cut` |
| Right | **89.8** | `-9.8` | -9.0 | +6.8 | 4.9 | `magnitude_prominence`, `csd_slow_decay`, `excess_group_delay` |
| Right | **297.7** | `-9.3` | -10.7 | +0.0 | 8.2 | `csd_slow_decay`, `theoretical_room_mode` |
| Left | **110.7** | `-8.9` | -8.6 | +8.9 | 0.0 | `fir_peak_cut` |
| Left | **449.3** | `-8.6` | -8.6 | +8.6 | 0.0 | `fir_peak_cut` |
| Right | **48.6** | `-6.5` | -5.4 | +12.1 | 7.3 | `magnitude_prominence`, `csd_slow_decay`, `excess_group_delay` |
| Left | **718.4** | `-6.3` | -5.3 | +6.3 | 16.3 | `fir_peak_cut` |
| Left | **924.9** | `-5.1` | -4.7 | +5.1 | 6.3 | `fir_peak_cut` |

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
| Right ceiling reflection (4.9 ms, -12.7 dB rel direct) | **Broadband Absorber** | Ceiling cloud first-reflection point: 2.08 m from left wall, 0.77 m from front wall (`[2.08, 0.77, 2.31] m`) | `+6.2` | Predicted (unverified) |
| Left floor reflection (3.2 ms, -6.6 dB rel direct) | **Broadband Absorber** | Floor reflection point (thick rug): 1.52 m from left wall, 0.77 m from front wall (`[1.52, 0.77, 0.00] m`) | `+9.0` | Predicted (unverified) |
| Right floor reflection (3.2 ms, -6.9 dB rel direct) | **Broadband Absorber** | Floor reflection point (thick rug): 2.08 m from left wall, 0.77 m from front wall (`[2.08, 0.77, 0.00] m`) | `+9.0` | Predicted (unverified) |
| Right 111.5 Hz mode (0,2,0) (+0.0 dB peak, CSD +18.6 dB, Q=6.0) | **Bass Trap** | Rear wall center (2.13 m from left wall, 0.95 m height) modal antinode (`[2.13, 3.05, 0.95] m`) | `+6.5` | Predicted (unverified) |
| Left 191.7 Hz mode (3,0,2) (+5.5 dB peak, CSD +13.3 dB, Q=11.1) | **Bass Trap** | Left wall midpoint (1.52 m from front wall, ear height) pressure antinode (`[0.00, 1.52, 0.95] m`) | `+6.0` | Predicted (unverified) |
| Right 48.6 Hz low-frequency room mode (+12.1 dB peak, CSD +7.3 dB, Q=9.5) | **Bass Trap** | Rear-right corner bass trap (straddling corner at [4.12, 2.90] m) (`[4.12, 2.90, 1.16] m`) | `+5.6` | Predicted (unverified) |
| Left ceiling reflection (5.5 ms, -16.3 dB rel direct) | **Broadband Absorber** | Ceiling cloud first-reflection point: 1.52 m from left wall, 0.77 m from front wall (`[1.52, 0.77, 2.31] m`) | `+4.2` | Predicted (unverified) |
| Left left_wall reflection (5.5 ms, -16.3 dB rel direct) | **Broadband Absorber** | Left wall first-reflection mirror point: 0.68 m from front wall, 0.95 m height (`[0.00, 0.68, 0.95] m`) | `+4.2` | Predicted (unverified) |


## 4. Harmonic Distortion Analysis (2nd & 3rd Harmonics)

![Harmonic Distortion H2 and H3](charts/distortion_h2_h3.svg)

| Channel | Broadband THD | Midband H2 (100Hz–5kHz) | Midband H3 (100Hz–5kHz) | Peak H2 (Freq / Level) | Peak H3 (Freq / Level) |
|---|---:|---:|---:|---:|---:|
| Left | 0.00% | — | — | 41 Hz (-77.5 dBc / 0.01%) | 5869 Hz (-42.0 dBc / 0.80%) |
| Right | 0.00% | — | — | 41 Hz (-80.9 dBc / 0.01%) | 5869 Hz (-43.3 dBc / 0.68%) |

## 5. Room Cumulative Spectral Decay (CSD) Waterfall

![Room CSD Waterfall](charts/room_waterfall.svg)

- **Left Room Decay:** EDT = `278.8 ms` · T20 = `279.6 ms` · Raw decay ridges: `[522.9, 169.5, 257.7, 95.1, 53.8]` Hz · Corrected ridges: `[526.6, 20.4, 168.3, 95.1, 257.7]` Hz
- **Right Room Decay:** EDT = `291.7 ms` · T20 = `299.7 ms` · Raw decay ridges: `[111.5, 194.4, 582.7, 297.7, 52.6]` Hz · Corrected ridges: `[111.5, 194.4, 582.7, 62.6, 295.6]` Hz

## 6. Crossover Phase & Excess Group Delay

![Crossover Excess Group Delay](charts/crossover_phase_gd.svg)

## 7. Closed-Loop Acoustic Verification Scorecard

| Check | Status | Summary |
|---|:---:|---|
| `T1` | FAIL | bypass vs seed REW max err (40-10k Hz) = 5.94 dB (<=2.00 dB) |
| `T2/C8` | FAIL | acoustic active vs target: above 250 Hz = 5.30 dB (<=1.00), below = 3.82 dB (<=2.00), 1/24-oct = 14.21 dB [137 guarded bins] |
| `T3` | PASS | realized delta (active-bypass) vs predicted FIR RMS = 0.70 dB (<=1.50 dB) |
| `T4/C5` | PASS | acoustic pre-ringing = -27.3 dB (<=-20.0 dB), median excess GD = 0.82 ms |
| `T5` | PASS | ETC reflections (report-only): L=9 (first=1.1ms/-22.1dB), R=15 (first=1.1ms/-18.8dB), T20=280/300 ms |
| `T6/C6` | FAIL | acoustic L/R 1/3-oct diff = 2.51 dB (<=0.50), arrival delay diff = 2.9 us (<=150.0 us) |
| `T7` | PASS | stereo sum vs L+R power sum worst comb dip = 1.85 dB at 99 Hz |
| `T8` | PASS | broadband THD = 0.00% (<=5.00%), H2=0.00%, H3=0.00%, capture_overs=0 |
| `T9` | PASS | playback gain = -7.03 dB, peak = -22.42 dBFS, playback_overs = 0, capture_overs = 0 |
| `C9` | FAIL | aggregate closed-loop verification FAIL (active_profile_hash=fnv1a128:41c36bcb0d4b827afec892b217208ee6) |

