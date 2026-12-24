# MCP reference

`roomfir mcp` is a Model Context Protocol server: newline-delimited JSON-RPC 2.0 over stdio. It exposes **52 tools** (13 room-correction, 39 crossover `xo_*`), **7 resources** and **3 prompts**, so an AI assistant can run room calibration and end-to-end passive crossover development. The tool definitions live in `crates/roomfir/src/mcp.rs` (room correction) and `mcp_xo.rs` (crossover).

## Setup

Install the binary with `cargo install roomfir --locked` (or download a Windows x64 archive from [GitHub Releases](https://github.com/androxylo/roomfir/releases)), then register it with your MCP client.

Claude Code:

```sh
claude mcp add roomfir -- roomfir mcp
```

Claude Desktop, Cursor and other clients using `mcpServers`:

```json
{
  "mcpServers": {
    "roomfir": {
      "command": "roomfir",
      "args": ["mcp", "--xo-root", "/path/to/xo-projects"]
    }
  }
}
```

VS Code (`.vscode/mcp.json`; note the `servers` key and `"type"`):

```json
{
  "servers": {
    "roomfir": {
      "type": "stdio",
      "command": "roomfir",
      "args": ["mcp", "--xo-root", "/path/to/xo-projects"]
    }
  }
}
```

From a source build, use `target/release/roomfir` as the command instead of `roomfir`.

`--xo-root` is optional (drop it from the examples above if you do not use crossover tools); it sets the default crossover projects repo so tool calls can use bare project names. Resolution order and the Windows-only default are in the [user guide](crossover/user-guide.md#how-roomfir-finds-the-projects-repo). For the MCP surface, the order is: tool argument `xo_root`, server `--xo-root`, `ROOMFIR_XO_ROOT`, `[xo] projects_root` in `./roomfir.toml`, then the Windows default.

Supported JSON-RPC methods: `initialize`, `ping`, `tools/list`, `tools/call`, `prompts/list`, `prompts/get`, `resources/list`, `resources/read`. Any other method returns error `-32601`. Start a session by reading the `agent_guide` tool or the `roomfir://guide/agent-playbook` resource.

## CLI to MCP mapping

| CLI command | MCP tool |
|---|---|
| `devices` | `list_audio_devices` |
| `inspect` | `inspect_measurements` |
| `capture` | `capture_room` |
| `design` | `design_filters` |
| `optimize` | `optimize_room` |
| `verify` | `verify_filter` |
| `verify-acoustic` | `verify_acoustic` |
| `room-report` | `generate_room_report` |
| `plan-measurements` | `plan_measurements` |
| `panel-experiment-plan` / `-record` | `panel_experiment_plan` / `panel_experiment_record` |
| `config-init` | `default_config` |
| `agent-guide` | `agent_guide` |
| `xo plan` | `xo_measurement_plan` |
| `xo suggest` | `xo_suggest_next` |
| `xo null` | `xo_null_test` |
| `xo xo-eval` | `xo_crossover_evaluate` |
| `xo verdict` | `xo_iteration_verdict` |
| `xo init` | `xo_project_init` |
| `xo status` | `xo_project_status` |
| `xo import` | `xo_measurement_import` |
| `xo capture` | `xo_measurement_capture` |
| `xo digest` / `xo curves` | `xo_measurement_digest` / `xo_measurement_curves` |
| `xo state create\|get\|list\|diff\|activate\|promote\|mirror` | `xo_state_create` (or `_from_yaml`), `xo_state_get`, `xo_state_list`, `xo_state_diff`, `xo_state_activate`, `xo_state_promote`, `xo_state_mirror` |
| `xo validate` | `xo_state_validate` |
| other `xo X` | `xo_X` with `-` replaced by `_` (`xo_repo_init`, `xo_repo_sync`, `xo_compare`, `xo_problems`, `xo_pair_match`, `xo_session_start`, `xo_note`, `xo_attach`, `xo_timing_fit`, `xo_simulate`, `xo_what_if`, `xo_sensitivity`, `xo_impedance_estimate`, `xo_report`, `xo_pair_fir`) |

Tools without a CLI command: `xo_project_update`, `xo_measurement_list_source`, `xo_measurement_list`, `xo_digest_refresh`. CLI commands without a tool: `xo schema` (use the schema resources), `xo state describe` (use `xo_state_get`), `xo state abandon`, `repo`-independent `mcp` itself.

## Room-correction tools

Parameter names use `_path`/`_dir`/`_db`/`_hz` suffixes; paths should be absolute. Every tool that accepts it takes an optional `geometry` object (`dims_m`, `speaker_l_m`, `speaker_r_m`, `listener_m`, `surface_absorption`) that overrides `[geometry]`. Tools that play audio require `confirm_playback: true`.

| Tool | Purpose | Required | Main optional parameters |
|---|---|---|---|
| `list_audio_devices` | Enumerate WASAPI Exclusive DACs, capture mics and the active player config | none | |
| `inspect_measurements` | Inspect REW measurements: topology, resonances, decay, distortion, nulls, L/R alignment | `inputs` | `config_path`, `cal_path`, `cal_direct_path`, `cal_vertical_path`, `force_cal`, `timing_ref`, `geometry` |
| `capture_room` | Capture calibrated L/R room IRs and H2/H3 distortion | `out_dir`, `confirm_playback` | `config_path`, `dac_filter`, `mic_filter`, cal paths, `mic_angle_deg`, `position_label`, `position_m`, `start_hz` (20), `end_hz` (20000), `level_dbfs` (-10), `duration_s` (3.5), `playback_gain_db` (-3) |
| `design_filters` | Design 352.8 kHz and 384 kHz FIRs and export an `ap.room_profile` | `inputs`, `out_dir` | `config_path`, cal paths, `force_cal`, `timing_ref`, `format` (`f64`/`f32`), `taps`, `max_boost_db`, `bass_bump_db`, `inter_resonance_bump_db`, `corr_min_hz`, `crossover_phase_linearize`, `crossover_hz_override`, `anchor_mode` (`prefer_cuts`/`midband`), `override_lr_delay_us`, `allow_fail` |
| `optimize_room` | Recursive closed-loop optimization; publishes the best profile and `experiment_report.md` | `seed_inputs`, `out_dir` | design overrides, sweep overrides, `max_iterations`, `mag_damping`, `phase_damping`, `simulate_seed`, `confirm_playback`, `through_player`, `allow_fail`, `format` |
| `verify_filter` | Verify a stereo FIR WAV through the audiophile-player-dsp UPOLS convolver | `wav_path` | |
| `verify_acoustic` | Closed-loop acoustic verification (T1-T9, C8, acoustic C5/C6, ETC, C9) | `profile_dir` | `seed_inputs`, `config_path`, `out_dir`, `dac_filter`, `mic_filter`, cal paths, `mic_angle_deg`, position, sweep overrides, `simulate_seed`, `confirm_playback`, `through_player`, `timing_ref` |
| `generate_room_report` | `speakers_room_report.{md,json}` plus 5 SVG charts | `profile_dir` | `seed_inputs`, `out_dir`, `title`, `offline`, plus the `verify_acoustic` live/simulated options |
| `plan_measurements` | Multi-position microphone plan | none | `config_path`, `geometry`, `goal` (`spatial_average`, `null_localization`, `modal_mapping`, `reflection_check`, `comprehensive`), `flagged_null_hz` |
| `panel_experiment_plan` | Greedy acoustic-panel placement round | `seed_inputs`, `state_path` | `config_path`, `geometry`, `panel_round`, `max_candidates`, `timing_ref` |
| `panel_experiment_record` | Score a measured candidate; update rankings | `state_path`, `candidate_id`, `baseline_inputs`, `candidate_inputs` | `config_path`, `geometry`, `timing_ref`, `spatial_variance_delta_db` |
| `default_config` | Default validated config as TOML and JSON | none | |
| `agent_guide` | AI-agent playbook, CLI/MCP catalog, safety rules, report-authoring guide | none | |

## Crossover tools (`xo_*`)

All crossover tools take `project` (an absolute path or a bare name under the projects root) and an optional `xo_root`, except `xo_repo_init` and `xo_project_init`, which take the location to create (`path`, `slug`) and `xo_state_validate` / `xo_measurement_list_source`, where `project` is optional. Side-specific tools take `side: left | right`, which defaults to the side of the given state or measurement. Common optional parameters: `detail` (`brief` default, `normal`, `full`) and `bands`. Responses are compact JSON whose first key is a one-paragraph `summary`.

"Writes" shows whether the call mutates the project (each mutation is one auto-commit when the repo has `auto_commit`).

### Repo and project

| Tool | Purpose | Required | Main optional parameters | Writes |
|---|---|---|---|---|
| `xo_repo_init` | Create or adopt the projects repo (marker, LFS attributes, ignore, README) | `path` | `lfs`, `auto_commit` | yes |
| `xo_repo_sync` | Hygiene scan, then `git pull --rebase` and push; only when called | none | `xo_root`, `dry_run` | remote |
| `xo_project_init` | Create a project with baseline states per side | `slug` | `xo_root`, `name`, `description`, `ways`, `xo_hz`, `project_yaml`, `baseline_left_yaml`, `baseline_right_yaml` | yes |
| `xo_project_status` | Active/champion states, latest verdicts, open problems by severity, stale digests, missing measurements; reports the root source | `project` | | no |
| `xo_project_update` | Update goals, crossovers, positions, drivers (journaled; marks evaluations stale) | `project` | `project_yaml`, `name`, `description`, `goals`, `crossovers`, `positions`, `default_position`, `drivers`, `summary` | yes |

### States

| Tool | Purpose | Required | Main optional parameters | Writes |
|---|---|---|---|---|
| `xo_state_get` | State description, optional YAML, ASCII ladder and expanded elements | `project` | `state`, `side`, `detail`, `include_yaml`, `include_expanded` | no |
| `xo_state_validate` | Validate state or project YAML without writing | `yaml` | `project`, `xo_root` | no |
| `xo_state_create` | Create a child state from change ops | `project` | `parent`, `side`, `title`, `ops`, `allow_noop`, `rationale`, `hypothesis`, `expected`, `batch_reason`, `activate` | yes |
| `xo_state_create_from_yaml` | Create a child from full state YAML; ops are derived | `project`, `yaml` | `activate` | yes |
| `xo_state_activate` | Set the state on the bench for its side | `project`, `state` | | yes |
| `xo_state_promote` | Set the champion for its side | `project`, `state` | | yes |
| `xo_state_diff` | Structured diff between any two states | `project`, `from`, `to` | | no |
| `xo_state_list` | State tree with titles, flags and measurement counts | `project` | `side` | no |
| `xo_state_mirror` | Copy a state's circuit to the other side | `project`, `from` | `to_side`, `copy_measured`, `title`, `asymmetry_reason`, `activate` | yes |

### Measurements and digests

| Tool | Purpose | Required | Main optional parameters | Writes |
|---|---|---|---|---|
| `xo_measurement_list_source` | List entries in an `.mdat`, `.wav`, `.txt`, `.frd` or `.zma` with proposed mappings | `path` | `project`, `xo_root` | no |
| `xo_measurement_import` | Import file(s) with mapping metadata; digests computed immediately | `project`, `path`, `mappings` | | yes |
| `xo_measurement_capture` | Live single-channel capture (D11 enforced; `confirm_playback` required) | `project`, `side`, `kind`, `active_ways` | `state`, `session`, `crossover`, `polarity_override`, `position`, `mounting`, `probe`, `fir`, `repeat_of`, `start_hz`, `end_hz`, `duration_s`, `level_dbfs`, `playback_gain_db`, `acoustic_timing_ref`, `dac_filter`, `mic_filter`, `cal_path`, `mic_angle_deg`, `xo_detail_sweep`, `xo_detail_duration_s`, `plan_only`, `confirm_playback` | yes |
| `xo_measurement_list` | Filter by side, state, kind, position, crossover | `project` | those filters | no |
| `xo_measurement_digest` | Cached digest | `project`, `measurement` | `detail`, `bands` | no |
| `xo_measurement_curves` | Decimated SPL/phase/THD curves (at most 200 points) | `project`, `measurement` | `band`, `range_hz`, `points` | no |
| `xo_digest_refresh` | Recompute stale, one or all digests | `project` | `measurement`, `all` | yes |

### Evaluation

| Tool | Purpose | Required | Main optional parameters | Writes |
|---|---|---|---|---|
| `xo_null_test` | Evaluate a reverse-polarity null (auto-pairs sum and null) | `project` | `measurement`, `sum_measurement`, `side`, `state`, `crossover`, `position` | stores in digest / problems |
| `xo_crossover_evaluate` | Crossover frequency, slopes, timing fit, phase tracking, summation error | `project` | `side`, `state`, `crossover`, `position` | stores in digest / timing_fits / problems |
| `xo_compare` | Compare two measurements or states with guards and a verdict | `project`, `a`, `b` | `kind`, `position`, `force`, `rationale`, `detail` | stores comparison |
| `xo_iteration_verdict` | Active state versus parent, one combined verdict | `project` | `side`, `state`, `parent`, `position` | stores comparison |
| `xo_problems` | List, rebuild, or filter problems; set `accepted`/`wontfix` with a note | `project` | `side`, `status`, `problem_id`, `set_status`, `note`, `rebuild`, `detail` | on update / rebuild |
| `xo_measurement_plan` | Deterministic bench plan with wiring and safety text | `project` | `side`, `state`, `position` | no |
| `xo_suggest_next` | Ranked heuristic next steps | `project` | `side` | no |
| `xo_pair_match` | Informational L/R analysis with decomposition and FIR handoff estimate | `project` | `kind`, `position`, `left_state`, `right_state` | stores pair comparison |
| `xo_session_start` | Start a session; the plan then asks for a naked control sweep | `project`, `side` | `position`, `notes` | yes |
| `xo_note` | Session note, listening impression or rationale | `project`, `text` | `side`, `state`, `measurement`, `rating_1_to_5`, `music`, `ambient_temp_c` | yes |
| `xo_attach` | Attach a photo or file, hashed, with caption | `project`, `path`, `caption` | `side`, `state`, `measurement` | yes |
| `xo_timing_fit` | Run or show the relative-delay fit | `project` | `side`, `state`, `crossover`, `position`, `run`, `accept_drift` | stores fit |

### Simulation and output

| Tool | Purpose | Required | Main optional parameters | Writes |
|---|---|---|---|---|
| `xo_simulate` | Electrical transfer, `Z_in`/EPDR, part stress | `project` | `state`, `side`, `drive_vrms`, `detail` | no |
| `xo_what_if` | Predicted deltas for candidate change ops | `project`, `ops` | `parent`, `state`, `side`, `position` | no |
| `xo_sensitivity` | Rank parts by `d(metric)/d(ln value)` | `project` | `state`, `side`, `target_metric`, `band`, `position` | no |
| `xo_impedance_estimate` | Fit or inspect a driver unit's impedance model | `project`, `way` | `side`, `state`, `position`, `refit`, `detail` | stores estimate |
| `xo_report` | Markdown report plus SVG charts | `project` | `side`, `state`, `out_dir` | writes files |
| `xo_pair_fir` | Design (or verify with `verify_fir_id`) pair-matching FIR | `project` | `left_state`, `right_state`, `position`, `band_hz`, `max_correction_db`, `smoothing_oct`, `target_mode`, `linear_phase`, `taps`, `force_ignore_network_fault`, `force_ignore_fir_friendliness`, `verify_fir_id` | writes `fir/<id>/` |

Notes on parameter names that differ from the CLI: `xo_measurement_capture` uses `active_ways`, `dac_filter`, `mic_filter`, `cal_path`, `mic_angle_deg` and `xo_detail_sweep` (the CLI uses `--ways`, `--dac`, `--mic`, `--cal`, `--mic-angle` and `--no-xo-detail`); `xo_sensitivity` uses `target_metric` (CLI `--metric`); `xo_note` uses `rating_1_to_5`.

## Resources

| URI | Content |
|---|---|
| `roomfir://guide/agent-playbook` | Complete command catalog, MCP workflow, safety contract, report customization |
| `roomfir://config/default` | Default validated TOML configuration |
| `roomfir://xo/language-reference` | Crossover YAML language reference with four runnable examples |
| `roomfir://xo/schema/project` | JSON Schema for `project.yaml` (`roomfir.xo_project/1`) |
| `roomfir://xo/schema/state` | JSON Schema for `states/Sxxxx.yaml` (`roomfir.xo_state/1`) |
| `roomfir://xo/schema/measurement` | JSON Schema for `measurements/Mxxxx/meta.yaml` (`roomfir.xo_measurement/1`) |
| `roomfir://xo/playbook` | Crossover tuning workflow: session naked-control ritual, one-change-at-a-time loop, null tests without a timing reference, left-to-right convergence |

## Prompts

| Prompt | Arguments | Purpose |
|---|---|---|
| `generate_speakers_and_room_report` | `profile_dir` (default `filters`), `mic_angle_deg` (default 90), both optional | Guided workflow to measure or inspect a system and generate the Markdown report with five SVG plots |
| `optimize_asymmetric_speakers` | `mic_angle_deg` (optional) | Guided recursive optimization for asymmetric speakers (for example 3-way Left, 2-way Right) with dual sub-100 Hz resonances |
| `crossover_iteration_step` | `project` (required), `side` (default `left`), `xo_root` | Injects current project status, top open problems, missing measurements and the next playbook step |

## Typical crossover loop over MCP

`xo_project_status` -> `xo_measurement_plan` -> capture or import -> pick the top open problem -> `xo_state_create` with `hypothesis` and `expected` -> measure again -> `xo_iteration_verdict` -> keep (`xo_state_promote`) or revert (`xo_state_activate` an earlier state) -> repeat; then `xo_state_mirror`, `xo_pair_match`, `xo_pair_fir`, `xo_report`.
