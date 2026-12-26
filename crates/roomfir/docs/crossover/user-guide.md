# Crossover user guide

`roomfir xo` helps you develop a passive loudspeaker crossover on the bench. You change the circuit, measure, and roomfir tells you what changed and whether it helped. An AI assistant can drive the same workflow over MCP (see the [MCP reference](../mcp-reference.md#crossover-tools-xo_)); every step below has a CLI command and an MCP tool.

| Page | Covers |
|---|---|
| This guide | Concepts, the projects repo, the bench loop from `repo-init` to report |
| [YAML language](yaml-language.md) | Describing circuits, states and change ops |
| [Measurements](measurements.md) | Capture, import, tweeter safety, naked and probe sweeps |
| [Evaluation](evaluation.md) | Digests, null tests, comparison, problems, verdicts |
| [Simulation](simulation.md) | What-if prediction and impedance estimation |
| [Design decisions](../design/crossover-design-decisions.md) | Why it works this way |

## Concepts

| Term | Meaning |
|---|---|
| **Projects repo** | A dedicated git repo holding many projects and a shared `library/`. Never inside the roomfir code repo. |
| **Project** | One speaker-pair build, a folder `<slug>.xoproj/`. |
| **Side** | `left` or `right`: a physically separate speaker with its own board, driver units, state tree and measurements. |
| **Way** | A frequency branch (`woofer`, `mid`/`midrange`, `tweeter`). Up to 3 ways, exactly one driver per way. |
| **State** | An immutable snapshot of the whole crossover (all ways, parts, polarities) plus how it differs from its parent. IDs `S0001`... |
| **Change op** | A structured edit that turns a parent state into a child state (`set_value`, `add_block`, ...). |
| **Measurement** | One response file plus a `meta.yaml` describing exact conditions. IDs `M0001`... |
| **Digest** | The cached descriptive result of a measurement (`digest.yaml` + `curves.csv`). |
| **Problem** | A tracked issue in a frequency range with a status history across states. IDs `P001`... |
| **Active / champion state** | Active is what is soldered on the bench now; champion is the best so far. Tracked per side. |
| **Session** | A run of measurements without moving the mic or speaker, anchored by a naked control sweep. |
| **Position** | A named, reusable mic placement defined in `project.yaml` (for example `P1`). |
| **Timing basis** | How cross-measurement phase is known: `none` (default), `estimated` (fitted delay) or `acoustic` (reference chirp). |

Principles that shape the tools:

- States and measurements are immutable. "Editing" a circuit means creating a child state.
- Raw data is never changed; imports are copied and SHA-256 hashed.
- Same inputs give byte-identical YAML, so git diffs are meaningful.
- Comparisons are guarded: two measurements are compared only when comparable (same position, angle, drive level, timing basis, gating).
- Everything works with a regular USB mic and no timing reference.
- Responses are compact by default (`detail: brief|normal|full`).

## The projects repo

### How roomfir finds the projects repo

Every command and tool takes `project` as either an absolute path or a bare name. A bare name resolves under the projects root, found in this order:

1. `--xo-root` on the CLI command, or `xo_root` in the tool call.
2. The MCP server launch argument `roomfir mcp --xo-root <path>`.
3. Environment variable `ROOMFIR_XO_ROOT`.
4. `[xo] projects_root` from a `roomfir.toml` in the current directory ([Configuration](../configuration.md#xo)).
5. Windows only: `%USERPROFILE%\speaker-projects`. On other platforms a missing root is an error: `projects root not set: pass xo_root or start the server with --xo-root`.

`xo_project_status` reports which rule produced the root. Project creation refuses to run inside a directory that contains the roomfir workspace `Cargo.toml`, and `repo-init` refuses to adopt a non-empty git repo that lacks the marker file.

### Repo and project layout

```
speaker-projects/                      # separate git repo (may be public)
├── roomfir-projects.yaml              # marker: schema roomfir.xo_repo/1, git policy, defaults
├── README.md                          # static stub created by repo-init
├── .gitattributes                     # LFS rules + LF line endings
├── .gitignore                         # *.tmp, .lock, ...
├── library/
│   ├── mics/                          # calibration files + mic.yaml
│   ├── drivers/                       # datasheets, vendor FRD/ZMA
│   └── parts/inventory.yaml           # physical parts box with LCR-measured values
└── bookshelf-v2.xoproj/
    ├── project.yaml                   # sides, drivers + units, crossovers, goals, positions, active/champion
    ├── states/S0001.yaml ...          # one file per state (immutable)
    ├── raw/                           # content-addressed imports and full mic recordings
    ├── measurements/M0001/            # meta.yaml, capture.yaml (live), digest.yaml, curves.csv
    ├── comparisons/C0001.yaml ...
    ├── attachments/                   # photos and files, attachments.yaml index
    ├── notes/                         # listening impressions, session notes, rationale
    ├── drivers/                       # per driver-unit impedance estimates (*.zest.yaml), timing_fits.yaml, sessions.yaml
    ├── fir/F0001/                     # pair-matching FIR output (left.wav, right.wav, fir.yaml, ...)
    ├── reports/                       # generated reports and charts/
    ├── problems.yaml                  # problems ledger
    ├── journal.yaml                   # append-only multi-document event log
    └── .lock                          # writer lock (gitignored)
```

`repo-init` creates the marker, `.gitattributes`, `.gitignore`, `README.md`, the `library/` folders and the inventory file. `fir/` and `reports/` appear when those commands first run.

### Git behaviour

- `roomfir-projects.yaml` records `git: { auto_commit, auto_push, lfs }` and `defaults`. `repo-init` writes `auto_commit: true`, `auto_push: false`, and the LFS policy from `--lfs` (`required` by default; `preferred` or `off`).
- With `auto_commit`, each mutating call (including null evaluation, timing fit, crossover evaluation, digest refresh and report generation) creates a path-scoped commit touching only the files that operation wrote plus `journal.yaml`, never sweeping unrelated dirty files. The subject is `xo(<project>): <what changed>`, with trailers `Roomfir-Version:`, `Roomfir-Commit:` and `Actor: mcp|cli`. roomfir shells out to the `git` CLI with timeouts and `GIT_TERMINAL_PROMPT=0`, so a credential prompt cannot hang a call. If git fails, nothing is lost: files are already written atomically and a warning is returned.
- Pushing is outward-facing and only happens through `roomfir xo repo-sync` (`pull --rebase`, then `push`) or the `xo_repo_sync` tool. `--dry-run` only scans.
- LFS covers `*.mdat`, `*.wav`, `*.bin`, `*.pdf`, `*.jpg`, `*.jpeg`, `*.png`, `*.heic` and `*.zip`. When LFS is `required` and `git-lfs` is missing, calls that add binaries fail; when `preferred`, they warn. Files over 50 MB are not committed without LFS.

### Public-repo hygiene

The projects repo may be public, so roomfir never writes absolute paths, user or host names, or device GUIDs into it. Imported files keep only their base name, and audio device names are sanitized. Before pushing, `repo-sync` scans commit messages, diffs and files for absolute user paths, token-like strings and e-mail addresses, and refuses to push on any hit (exit code `2` from the CLI). `xo attach` stores only what you attach; remember the repo may be public.

### Windows notes

Windows is the primary platform for the projects repo. Paths in YAML are relative and use `/`; project and file names are limited to `[A-Za-z0-9._-]` so they are valid on NTFS. `.gitattributes` pins LF endings for text files so `core.autocrlf` cannot flip hashes. The writer lock is held with an exclusive share mode, `core.longpaths` is enabled, and `repo-init` warns when the root sits inside a OneDrive/Dropbox/iCloud folder.

## Workflow: from `repo-init` to report

The commands below use `--xo-root` for clarity; omit it if one of the root rules above applies. Flags are listed in the [CLI reference](../cli-reference.md#roomfir-xo).

### 1. Create the repo and a project

```powershell
roomfir xo repo-init C:\path\to\xo-projects --lfs preferred
roomfir xo init my-2way --xo-root C:\path\to\xo-projects --ways woofer,tweeter --xo-hz 2200
```

`init` creates `my-2way.xoproj/` with `project.yaml` and one baseline state per side: `S0001` (left) and `S0002` (right). Edit `project.yaml` (drivers, DMM-measured Re per unit, crossovers, goals, positions); see [YAML language](yaml-language.md#projectyaml). Describe the real circuit by creating states (below). Check any file with `roomfir xo validate <file> [--project project.yaml]`.

### 2. Describe the circuit

Create a child state from a full YAML file or from structured ops (in Windows PowerShell 5.1, prefer `--from-yaml` or `--ops-file ops.json` to avoid native quote stripping on inline JSON):

```powershell
roomfir xo state create --project my-2way --xo-root C:\path\to\xo-projects --parent S0001 `
  --title "Tweeter L-pad series 3.9R -> 3.3R" `
  --ops-file ops.json `
  --hypothesis "Tweeter passband +0.8 dB; 2-5 kHz shelf closes"
roomfir xo state describe --project my-2way S0003
```

New states become the side's `active_state` unless `--no-activate`. Prefer one change per state; multi-change states get a warning and verdicts are labelled `attribution: multi_change_ambiguous`. Revert by activating an earlier state (`state activate`) or creating a child with no ops (`--allow-noop`). Copy a converged circuit to the other speaker with `state mirror`. See [states and ops](yaml-language.md#states-and-change-ops).

### 3. Start a session and read the plan

```powershell
roomfir xo session-start --project my-2way --side left --position P1
roomfir xo plan --project my-2way --side left
```

`session-start` begins a measurement session so the plan asks for a naked control sweep first. `plan` prints the deterministic list of measurements to take for the active state, with wiring instructions ("disconnect the woofer network at the binding post", "swap tweeter wires for this measurement only") and the tweeter safety notes. After a change in a way, the plan requires a solo of that way, a summed measurement and a reverse-polarity null for every crossover touching it, because sum plus null are the phase evidence when there is no timing reference. `roomfir xo suggest --side left` adds heuristic next steps.

### 4. Capture or import measurements

```powershell
roomfir xo capture --project my-2way --side left --state S0003 --kind summed --ways woofer,tweeter --position P1 --confirm-playback
roomfir xo import --project my-2way session.mdat --mappings-json "[...]"
```

See [Measurements](measurements.md). Digests are computed immediately.

### 5. Evaluate

```powershell
roomfir xo null M0006 --project my-2way
roomfir xo xo-eval --project my-2way --side left --state S0003 --crossover X1 --position P1
roomfir xo compare M0004 M0007 --project my-2way
roomfir xo verdict --project my-2way --side left
roomfir xo problems --project my-2way
```

`verdict` compares the active state with its parent across all comparable measurement kinds and returns one combined verdict. See [Evaluation](evaluation.md). Keep the state (`state promote` to make it champion) or revert, then repeat from step 2 with the top open problem.

### 6. Predict before soldering

```powershell
roomfir xo simulate    --project my-2way --state S0003
roomfir xo what-if     --project my-2way --parent S0003 --ops-json '[...]'
roomfir xo sensitivity --project my-2way --state S0003 --metric null_freq_hz
roomfir xo impedance-estimate --project my-2way --side left --way tweeter
```

See [Simulation](simulation.md).

### 7. Match left and right, then report

Pair analysis is informational during crossover work. Left and right are each optimized against the goals on their own; the residual L/R difference is handled at the end with FIR filters.

```powershell
roomfir xo pair-match --project my-2way
roomfir xo pair-fir   --project my-2way          # design pair-matching FIR; add --verify F0001 to check
roomfir xo report     --project my-2way --side left
```

`pair-fir` refuses when the mismatch looks like a network fault that should be fixed passively first (override with `--force-ignore-network-fault`). The report is written to `<project>/reports/<slug>_<side>_report.md` with vector SVG charts in `charts/`, ready to paste into a forum build thread. See [`samples/xo/`](../../samples/xo/README.md) for an example project.

### Notes, photos and rationale

`xo note` records a session note or listening impression (rating, linked state or measurement) and `xo attach` stores a hashed photo or file with a caption. These are committed with everything else, so the repo is a complete record of the build.

## Typical AI-assisted loop

1. Read `roomfir://xo/playbook` or run the `crossover_iteration_step` prompt for the project.
2. `xo_project_status`, then `xo_measurement_plan` for the active state.
3. Capture or import the planned measurements.
4. Pick the top open problem, state a hypothesis, make one change (`xo_state_create`).
5. Measure the plan again, then `xo_iteration_verdict`.
6. Keep or revert, update problems, repeat. When one side converges, `xo_state_mirror`, repeat on the right, then `xo_pair_match` and `xo_pair_fir`.
