# Configuration reference

roomfir reads an optional TOML file passed with `--config` (for the commands that accept it). Every key is optional; omitted keys take the built-in default. All sections reject unknown keys, and values are range-checked on load.

- Generate the built-in defaults: `roomfir config-init --out roomfir.toml` (`--force` to overwrite; without `--out` it prints to stdout; MCP: tool `default_config`, resource `roomfir://config/default`).
- [`roomfir.example.toml`](../roomfir.example.toml) is a **tuned example**, not the defaults. The "Example" column below shows where it differs.
- Relative paths (`calibration.*`, `target.custom_curve_path`, `verify.cal_*_path`, `xo.projects_root`) are resolved against the config file's directory.
- CLI flags override config values for a single run.

Sections: [`[calibration]`](#calibration) | [`[fdw]`](#fdw) | [`[target]`](#target) | [`[penalties]`](#penalties) | [`[design]`](#design) | [`[verify]`](#verify) | [`[geometry]`](#geometry) | [`[xo]`](#xo)

## `[calibration]`

Microphone calibration files. See [Room correction](room-correction.md#microphone-calibration-0-and-90-degrees).

| Key | Default | Example | Notes |
|---|---|---|---|
| `direct_path` | none | `samples/calibration/usb-mic-example/7211809.txt` | 0-degree (on-axis) calibration |
| `vertical_path` | none | `samples/calibration/usb-mic-example/7211809_90deg.txt` | 90-degree (vertical) calibration |
| `default_mic_angle_deg` | 90.0 | 90.0 | Range 0-180 |

## `[fdw]`

Frequency-dependent windowing.

| Key | Default | Notes |
|---|---|---|
| `cycles` | 15.0 | Range (0, 200] |
| `min_window_ms` | 1.5 | Must be positive |
| `max_window_ms` | 500.0 | Must exceed the minimum |

## `[target]`

Adaptive target curve.

| Key | Default | Example | Range / notes |
|---|---|---|---|
| `bass_bump_db` | 3.0 | 5.0 | -6 to 12 |
| `bass_shelf_hz` | 150.0 | 105.0 | 30-500 |
| `bass_shelf_width_oct` | 1.2 | 0.85 | (0, 4] |
| `treble_tilt_db_per_oct` | 0.0 | 0.0 | -3 to 3 |
| `treble_tilt_start_hz` | 1000.0 | 1000.0 | 100-10000 |
| `respect_lf_rolloff` | true | true | Keep the natural low-frequency roll-off |
| `anchor_mode` | `prefer_cuts` | `prefer_cuts` | `prefer_cuts` or `midband` |
| `custom_curve_path` | none | commented out | House-curve text file |
| `inter_resonance_bump_db` | 0.0 | 1.5 | 0-6; lifts the valley between two sub-100 Hz resonances |
| `open_baffle_3way_eq` | true | true | |
| `open_baffle_lf_floor_hz` | 30.0 | 30.0 | 18-60 |
| `asymmetric_sub100_target` | true | true | Independent per-channel capability below `omni_bass_max_hz` |
| `omni_bass_max_hz` | 100.0 | 100.0 | 60-200 |
| `omni_bass_compensation_max_db` | 3.0 | 4.5 | 0-6; power-sum compensation on the deeper-extending speaker |
| `speaker_lf_corner_hz` | none | — | 15-200; explicit speaker **-6 dB (`F6`)** LF corner (sealed Q=0.707: `F3 / 1.316`; vented B4: `F3 / 1.147`; if unsure, enter datasheet `F3` unchanged) |
| `port_tuning_hz` | none | — | 15-120; vented enclosure port tuning frequency (floors LF boost and subsonic HPF) |
| `subsonic_hpf_enabled` | false | false | Enable 4th-order Butterworth subsonic HPF below speaker LF corner / port tuning |
| `subsonic_hpf_hz` | none | — | 10-100; explicit cutoff for the 4th-order subsonic HPF |

## `[penalties]`

Anti-boom, decay and distortion penalties (all `*_db` values in 0-12 dB).

| Key | Default | Example | Notes |
|---|---|---|---|
| `max_bass_resonance_penalty_db` | 2.5 | 4.2 | |
| `max_decay_penalty_db` | 2.0 | 2.0 | |
| `max_harmonic_penalty_db` | 2.0 | 2.0 | |
| `max_total_annoyance_penalty_db` | 3.0 | 4.5 | Must be at least the largest individual penalty |
| `block_boost_above_score` | 0.25 | 0.25 | 0-1 |
| `penalty_smoothing_oct` | 0.1667 (1/6) | 0.1666667 | 0-2 |

## `[design]`

Filter design limits.

| Key | Default | Range / notes |
|---|---|---|
| `max_boost_db` | 6.0 | 0-15 (criterion C3) |
| `max_cut_db` | 20.0 | 0-40 |
| `corr_min_hz` | 20.0 | Correction band lower edge; band must lie within 10-40000 Hz |
| `corr_max_hz` | 20000.0 | Correction band upper edge |
| `taps` | 524288 (2^19) | Power of two, 16384-1048576 |
| `spatial_null_spread_db` | 6.0 | 0.5-30 |
| `override_lr_delay_us` | none | Explicit L/R delay (CLI `--delay-us`) |
| `crossover_phase_linearize` | false | Enable crossover phase linearization (CLI `--crossover-phase`) |
| `crossover_hz_override` | none | 100-12000 Hz (CLI `--crossover-hz`) |
| `crossover_phase_window_oct` | 2.5 | 0.5-6.0 |
| `crossover_phase_strength` | 0.85 | 0.0-1.0 |
| `crossover_phase_bulk_delay_ms` | 8.0 | 0.5-25.0 |

The example file sets only `max_boost_db`, `max_cut_db`, `corr_min_hz`, `corr_max_hz`, `taps` and `spatial_null_spread_db` (all equal to the defaults).

## `[verify]`

Acoustic self-verification sweeps and test tolerances. See [Room correction](room-correction.md#acoustic-self-verification).

| Key | Default | Notes |
|---|---|---|
| `cal_direct_path`, `cal_vertical_path` | none | Fallbacks used when `[calibration]` paths are unset |
| `default_mic_angle_deg` | 90.0 | 0-180 |
| `sweep_level_dbfs` | -18.0 | -60 up to `max_sweep_level_dbfs` |
| `max_sweep_level_dbfs` | -6.0 | Safety ceiling, -40 to -1 |
| `sweep_duration_s` | 3.0 | 0.25-30 |
| `sweep_start_hz` | 20.0 | At least 10 |
| `sweep_end_hz` | 20000.0 | Above start, at most 24000 |
| `t1_bypass_tol_db` | 2.0 | T1 bypass sanity |
| `t2_above_schroeder_tol_db` | 1.0 | T2 / C8 above Schroeder |
| `t2_below_schroeder_tol_db` | 2.0 | T2 / C8 below Schroeder |
| `t3_delta_rms_tol_db` | 1.5 | T3 correction delta RMS |
| `t4_max_prering_db` | -20.0 | -120 to 0 |
| `t4_max_excess_gd_ms` | 6.0 | Not in the example file |
| `t6_lr_level_tol_db` | 0.5 | T6 L/R level |
| `t6_lr_delay_tol_us` | 150.0 | T6 L/R delay |
| `t8_max_thd_percent` | 5.0 | T8 distortion |

All `t*` tolerances other than `t4_max_prering_db` must be positive.

## `[geometry]`

Optional shoebox room (metres, origin at the front-left-floor corner; the front wall is the wall behind the speakers). The section has no defaults: when present, `dims_m`, `speaker_l_m`, `speaker_r_m` and `listener_m` are required. CLI geometry flags override the file.

| Key | Default | Notes |
|---|---|---|
| `dims_m` | required | `[W, D, H]`, each 0.5-50 m |
| `speaker_l_m`, `speaker_r_m`, `listener_m` | required | `[X, Y, Z]`, each within the room |
| `surface_absorption` | 0.15 | Mean broadband wall absorption in [0, 1) |

The example file describes a 14 ft x 10 ft x 7 ft 7 in room (`dims_m = [4.2672, 3.0480, 2.3114]`) with speakers 1 ft from the front wall and the listener at 6 ft from the left wall.

## `[xo]`

| Key | Default | Notes |
|---|---|---|
| `projects_root` | none | Default crossover projects repo. Used as rule 4 of [root resolution](crossover/user-guide.md#how-roomfir-finds-the-projects-repo). |

`roomfir xo` and the MCP `xo_*` tools read this key only from a `roomfir.toml` in the **current working directory**; they do not take `--config`. The example file does not contain an `[xo]` section.
