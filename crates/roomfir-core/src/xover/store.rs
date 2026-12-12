// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! On-disk crossover project store (`*.xoproj/`): atomic writes with Windows bounded retry,
//! exclusive `.lock` with stale cleanup, monotonic ID allocation, append-only multi-doc
//! `journal.yaml`, content-addressed `raw/` & `attachments/`, and full per-side state
//! lifecycle (`init`, `create`, `create_from_yaml`, `mirror`, `activate`, `promote`, `abandon`)
//! (§3.1, §3.4, §3.5, §5.1, §5.4, §5.7).

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::xover::ops::{StateDiff, apply_ops, diff_states};
use crate::xover::provenance::{
    AttachmentRecord, AttachmentsIndex, JournalEvent, NoteEntry, now_utc_iso8601,
    sanitize_basename, scan_bytes_for_hygiene_leaks, sha256_bytes, sha256_file,
    validate_ntfs_safe_name,
};
use crate::xover::repo::{
    GitCommitOutcome, auto_commit_project, check_binary_lfs_policy, find_projects_repo_root,
    guard_not_inside_roomfir_code_repo,
};
use crate::xover::schema::{
    AuthorKind, ChangeOp, ExpectedOutcome, ImpedanceExpr, NetworkItem, PartSpec, Polarity, Side,
    StateChange, StateKind, StateStatus, WaySpec, XoProject, XoState,
};
use crate::xover::validate::{validate_project, validate_state, validate_state_with_history};
use crate::xover::{XO_PROJECT_SCHEMA, XO_STATE_SCHEMA};

/// Atomic write with `*.tmp`, `sync_all`, and Windows bounded replace retry (5 × 50 ms, §3.5).
pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("cannot atomic-write '{}': no parent directory", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("create_dir_all '{}': {e}", parent.display()))?;

    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let tmp_name = format!(
        ".{fname}.{}.{:?}.tmp",
        std::process::id(),
        std::thread::current().id()
    )
    .replace(['(', ')', ' '], "_");
    let tmp_path = parent.join(tmp_name);

    {
        let mut f = File::create(&tmp_path)
            .map_err(|e| format!("failed to create tmp '{}': {e}", tmp_path.display()))?;
        f.write_all(bytes)
            .map_err(|e| format!("failed to write tmp '{}': {e}", tmp_path.display()))?;
        f.sync_all()
            .map_err(|e| format!("failed to fsync tmp '{}': {e}", tmp_path.display()))?;
    }

    let mut last_err = None;
    for attempt in 0..5 {
        match std::fs::rename(&tmp_path, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }
    let _ = std::fs::remove_file(&tmp_path);
    Err(format!(
        "failed to atomically replace '{}' (file may be in use by another process): {}",
        path.display(),
        last_err.unwrap()
    ))
}

/// Atomic UTF-8 LF-normalized text write (prevents CRLF drift on Windows, §3.5).
pub fn atomic_write_str(path: &Path, text: &str) -> Result<(), String> {
    let lf = text.replace("\r\n", "\n");
    atomic_write_bytes(path, lf.as_bytes())
}

/// Exclusive project writer lock (`.lock`, §3.5).
///
/// On Windows, opened with `share_mode(0)` so concurrent writers immediately fail with a clear
/// lock error while stale locks left after a crash are automatically reclaimed by the OS once
/// the owning process exits.
pub struct ProjectLock {
    path: PathBuf,
    _file: File,
}

impl ProjectLock {
    pub fn acquire(project_dir: &Path) -> Result<Self, String> {
        let lock_path = project_dir.join(".lock");
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true);

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(0);
        }

        #[cfg(not(windows))]
        {
            // Portable fallback on non-Windows: try create_new first, reclaim stale PID if dead
            if let Ok(mut f) = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&lock_path)
            {
                let _ = writeln!(f, "{}", std::process::id());
                let _ = f.sync_all();
                return Ok(Self {
                    path: lock_path,
                    _file: f,
                });
            }
            // Check if existing lock is stale
            if let Ok(content) = std::fs::read_to_string(&lock_path)
                && let Ok(pid) = content.trim().parse::<u32>()
                && pid == std::process::id()
            {
                return Err(format!(
                    "project '{}' is already locked by another active writer (pid {pid})",
                    project_dir.display()
                ));
            }
            return Err(format!(
                "project '{}' is locked by another writer ({})",
                project_dir.display(),
                lock_path.display()
            ));
        }

        #[cfg(windows)]
        {
            let mut f = opts.open(&lock_path).map_err(|e| {
                format!(
                    "project '{}' is locked by another active writer ({}): {e}",
                    project_dir.display(),
                    lock_path.display()
                )
            })?;
            let _ = f.set_len(0);
            let _ = writeln!(f, "{}", std::process::id());
            let _ = f.sync_all();
            Ok(Self {
                path: lock_path,
                _file: f,
            })
        }
    }
}

impl Drop for ProjectLock {
    fn drop(&mut self) {
        // Best-effort cleanup of `.lock` on clean exit (on Windows the file handle drops first
        // only after Drop returns, so ignore removal error if still held during Drop).
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Remove any leftover `*.tmp` files from previously crashed writers (§3.4, X3 tests).
pub fn cleanup_stale_tmp_files(project_dir: &Path) {
    let dirs = [
        project_dir.to_path_buf(),
        project_dir.join("states"),
        project_dir.join("raw"),
        project_dir.join("measurements"),
        project_dir.join("comparisons"),
        project_dir.join("attachments"),
        project_dir.join("notes"),
        project_dir.join("drivers"),
    ];
    for dir in dirs {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.eq_ignore_ascii_case("tmp"))
                        .unwrap_or(false)
                {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
    }
}

/// Summary row for `xo_state_list` (§5.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateListEntry {
    pub id: String,
    pub side: Side,
    pub parent: Option<String>,
    pub based_on: Option<String>,
    pub title: String,
    pub status: StateStatus,
    pub is_active: bool,
    pub is_champion: bool,
    pub created: String,
}

/// Result of a mutating store operation carrying the created/updated artifact plus git commit status.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoreMutation<T> {
    pub value: T,
    pub commit: GitCommitOutcome,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Handle to one crossover project folder (`<slug>.xoproj/`).
#[derive(Debug, Clone)]
pub struct XoProjectStore {
    root: PathBuf,
    slug: String,
}

impl XoProjectStore {
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn slug(&self) -> &str {
        &self.slug
    }

    /// Resolve a project path (either an absolute/existing `.xoproj` path or a bare name
    /// resolved under `xo_root`).
    pub fn resolve_project_dir(project: &str, xo_root: Option<&Path>) -> Result<PathBuf, String> {
        let p = Path::new(project);
        if p.is_absolute() || project.contains('\\') || project.contains('/') {
            return Ok(p.to_path_buf());
        }
        let root = xo_root.ok_or_else(|| {
            format!("bare project name '{project}' requires a projects root (--xo-root / xo_root)")
        })?;
        let folder = if project.ends_with(".xoproj") {
            project.to_string()
        } else {
            format!("{project}.xoproj")
        };
        Ok(root.join(folder))
    }

    /// Open an existing `*.xoproj/` folder, verifying `project.yaml` exists and cleaning up any
    /// crash-leftover `*.tmp` files.
    pub fn open(project_dir: &Path) -> Result<Self, String> {
        if !project_dir.join("project.yaml").is_file() {
            return Err(format!(
                "'{}' is not a valid crossover project (missing project.yaml)",
                project_dir.display()
            ));
        }
        cleanup_stale_tmp_files(project_dir);
        let slug = project_dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "project".to_string())
            .trim_end_matches(".xoproj")
            .to_string();
        Ok(Self {
            root: project_dir.to_path_buf(),
            slug,
        })
    }

    /// Initialize a new `<slug>.xoproj/` inside `parent_root` with baseline states `S0001` (left)
    /// and `S0002` (right, mirrored from `S0001` unless `baseline_right` is provided) (§5.1).
    pub fn init(
        parent_root: &Path,
        slug: &str,
        mut project: XoProject,
        baseline_left: Option<XoState>,
        baseline_right: Option<XoState>,
        actor: AuthorKind,
    ) -> Result<StoreMutation<Self>, String> {
        let clean_slug = slug.trim_end_matches(".xoproj");
        validate_ntfs_safe_name(clean_slug)?;
        guard_not_inside_roomfir_code_repo(parent_root)?;

        std::fs::create_dir_all(parent_root)
            .map_err(|e| format!("failed to create '{}': {e}", parent_root.display()))?;

        let folder_name = format!("{clean_slug}.xoproj");
        // Reject case-insensitive folder collisions on NTFS (§3.5)
        if let Ok(entries) = std::fs::read_dir(parent_root) {
            for entry in entries.flatten() {
                let existing = entry.file_name().to_string_lossy().into_owned();
                if existing.eq_ignore_ascii_case(&folder_name) {
                    return Err(format!(
                        "project '{folder_name}' already exists (or collides case-insensitively with '{existing}')"
                    ));
                }
            }
        }

        let proj_dir = parent_root.join(&folder_name);
        if project.schema.is_empty() {
            project.schema = XO_PROJECT_SCHEMA.to_string();
        }
        if project.sides.is_empty() {
            project.sides = vec![Side::Left, Side::Right];
        }
        let pr = validate_project(&project);
        if !pr.valid {
            return Err(format!("invalid project.yaml: {:?}", pr.errors));
        }

        // Create folder layout
        for sub in [
            "drivers",
            "states",
            "raw",
            "measurements",
            "comparisons",
            "attachments",
            "notes",
        ] {
            std::fs::create_dir_all(proj_dir.join(sub))
                .map_err(|e| format!("create '{sub}': {e}"))?;
        }

        let store = Self {
            root: proj_dir.clone(),
            slug: clean_slug.to_string(),
        };
        let _lock = ProjectLock::acquire(&proj_dir)?;

        // Build baseline S0001 (left) and S0002 (right)
        let now = now_utc_iso8601();
        let mut s_left = baseline_left.unwrap_or_else(|| skeleton_state(&project, Side::Left, "S0001", &now, actor));
        s_left.schema = XO_STATE_SCHEMA.to_string();
        s_left.id = "S0001".to_string();
        s_left.side = Some(Side::Left);
        s_left.parent = None;

        let rl = validate_state(&s_left, Some(&project));
        if !rl.valid {
            return Err(format!("invalid baseline left state: {:?}", rl.errors));
        }

        let mut s_right = baseline_right.unwrap_or_else(|| {
            let mut m = s_left.clone();
            m.id = "S0002".to_string();
            m.side = Some(Side::Right);
            m.parent = None;
            m.based_on = Some("S0001".to_string());
            m.title = format!("{} (right baseline)", s_left.title);
            m.created = now.clone();
            m
        });
        s_right.schema = XO_STATE_SCHEMA.to_string();
        s_right.id = "S0002".to_string();
        s_right.side = Some(Side::Right);
        s_right.parent = None;

        let rr = validate_state(&s_right, Some(&project));
        if !rr.valid {
            return Err(format!("invalid baseline right state: {:?}", rr.errors));
        }

        project
            .active_state
            .insert(Side::Left, Some("S0001".to_string()));
        project
            .active_state
            .insert(Side::Right, Some("S0002".to_string()));
        project.champion_state.entry(Side::Left).or_insert(None);
        project.champion_state.entry(Side::Right).or_insert(None);

        store.write_project_unlocked(&project)?;
        store.write_state_unlocked(&s_left)?;
        store.write_state_unlocked(&s_right)?;
        atomic_write_str(
            &proj_dir.join("problems.yaml"),
            "schema: roomfir.xo_problems/1\nproblems: []\n",
        )?;
        atomic_write_str(
            &proj_dir.join("attachments/attachments.yaml"),
            "attachments: []\n",
        )?;

        store.append_journal_unlocked(&JournalEvent::new(
            "project_initialized",
            actor,
            None,
            None,
            format!("initialized project '{}' with S0001 (left) and S0002 (right)", project.name),
        ))?;

        drop(_lock);
        let commit = auto_commit_project(
            &proj_dir,
            clean_slug,
            &format!("init project '{}' (S0001 left, S0002 right)", project.name),
            actor,
        );
        let mut warnings = Vec::new();
        if let Some(w) = &commit.warning {
            warnings.push(w.clone());
        }

        Ok(StoreMutation {
            value: store,
            commit,
            warnings,
        })
    }

    /// Update `project.yaml` (e.g. goals, crossovers, positions, drivers), validating first,
    /// journaling `project_updated`, and auto-committing. Digest evaluations automatically
    /// become stale when `goals_sha` or `band_plan_sha` changes (§9.1).
    pub fn update_project(
        &self,
        project: XoProject,
        summary: &str,
        actor: AuthorKind,
    ) -> Result<StoreMutation<XoProject>, String> {
        let rep = validate_project(&project);
        if !rep.valid {
            return Err(format!("invalid updated project.yaml: {:?}", rep.errors));
        }
        let _lock = ProjectLock::acquire(&self.root)?;
        self.write_project_unlocked(&project)?;
        self.append_journal_unlocked(&JournalEvent::new(
            "project_updated",
            actor,
            None,
            None,
            summary.to_string(),
        ))?;
        drop(_lock);
        let commit = auto_commit_project(&self.root, &self.slug, &format!("update project — {summary}"), actor);
        let warnings = commit.warning.clone().into_iter().collect();
        Ok(StoreMutation {
            value: project,
            commit,
            warnings,
        })
    }

    /// Load `project.yaml`.
    pub fn load_project(&self) -> Result<XoProject, String> {
        let p = self.root.join("project.yaml");
        let text = std::fs::read_to_string(&p)
            .map_err(|e| format!("failed to read '{}': {e}", p.display()))?;
        parse_project_yaml(&text)
    }

    /// Read raw `states/<id>.yaml` text without exposing `serde_yaml` to callers.
    pub fn load_state_yaml(&self, id: &str) -> Result<String, String> {
        validate_ntfs_safe_name(id)?;
        let p = self.root.join("states").join(format!("{id}.yaml"));
        std::fs::read_to_string(&p)
            .map_err(|e| format!("state '{id}' not found ({}): {e}", p.display()))
    }

    /// Read raw `project.yaml` text without exposing `serde_yaml` to callers.
    pub fn load_project_yaml(&self) -> Result<String, String> {
        let p = self.root.join("project.yaml");
        std::fs::read_to_string(&p)
            .map_err(|e| format!("failed to read '{}': {e}", p.display()))
    }

    /// Load one state by ID (e.g. `S0001`).
    pub fn load_state(&self, id: &str) -> Result<XoState, String> {
        validate_ntfs_safe_name(id)?;
        let p = self.root.join("states").join(format!("{id}.yaml"));
        let text = std::fs::read_to_string(&p)
            .map_err(|e| format!("state '{id}' not found ({}): {e}", p.display()))?;
        serde_yaml::from_str(&text)
            .map_err(|e| format!("failed to parse state '{id}': {e}"))
    }

    /// Load all states into a deterministic `BTreeMap<id, XoState>`.
    pub fn load_all_states(&self) -> Result<BTreeMap<String, XoState>, String> {
        let mut out = BTreeMap::new();
        let dir = self.root.join("states");
        if !dir.is_dir() {
            return Ok(out);
        }
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map_err(|e| format!("read_dir states: {e}"))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.eq_ignore_ascii_case("yaml"))
                        .unwrap_or(false)
            })
            .collect();
        files.sort();
        for p in files {
            let text = std::fs::read_to_string(&p)
                .map_err(|e| format!("read '{}': {e}", p.display()))?;
            let st: XoState = serde_yaml::from_str(&text)
                .map_err(|e| format!("parse '{}': {e}", p.display()))?;
            out.insert(st.id.clone(), st);
        }
        Ok(out)
    }

    /// Compact state tree list filtered optionally by `side` (§5.4).
    pub fn list_states(&self, side: Option<Side>) -> Result<Vec<StateListEntry>, String> {
        let proj = self.load_project()?;
        let all = self.load_all_states()?;
        let mut rows = Vec::new();
        for st in all.values() {
            let Some(s_side) = st.side else {
                continue;
            };
            if let Some(filter) = side
                && s_side != filter
            {
                continue;
            }
            let is_active = proj
                .active_state
                .get(&s_side)
                .and_then(|o| o.as_deref())
                == Some(st.id.as_str());
            let is_champion = proj
                .champion_state
                .get(&s_side)
                .and_then(|o| o.as_deref())
                == Some(st.id.as_str());
            rows.push(StateListEntry {
                id: st.id.clone(),
                side: s_side,
                parent: st.parent.clone(),
                based_on: st.based_on.clone(),
                title: st.title.clone(),
                status: st.status,
                is_active,
                is_champion,
                created: st.created.clone(),
            });
        }
        Ok(rows)
    }

    /// Create a new immutable child state by applying structured [`ChangeOp`]s to `parent_id` (§5.1).
    #[allow(clippy::too_many_arguments)]
    pub fn create_state_from_ops(
        &self,
        parent_id: &str,
        ops: Vec<ChangeOp>,
        title: String,
        rationale: Option<String>,
        hypothesis: Option<String>,
        expected: Vec<ExpectedOutcome>,
        batch_reason: Option<String>,
        activate: bool,
        actor: AuthorKind,
    ) -> Result<StoreMutation<XoState>, String> {
        let _lock = ProjectLock::acquire(&self.root)?;
        let mut proj = self.load_project()?;
        let known = self.load_all_states()?;
        let parent = known
            .get(parent_id)
            .ok_or_else(|| format!("parent state '{parent_id}' not found"))?;
        let side = parent
            .side
            .ok_or_else(|| format!("parent state '{parent_id}' missing side"))?;

        let mut child = apply_ops(parent, &ops)?;
        let new_id = self.allocate_id_unlocked("states", 'S', 4)?;
        let summary = if ops.is_empty() {
            format!("revert/clone from {parent_id}")
        } else {
            diff_states(parent, &child).summary
        };

        child.schema = XO_STATE_SCHEMA.to_string();
        child.id = new_id.clone();
        child.side = Some(side);
        child.title = title;
        child.parent = Some(parent_id.to_string());
        child.based_on = None;
        child.rationale = rationale;
        child.created = now_utc_iso8601();
        child.author = Some(actor);
        child.status = StateStatus::Active;
        child.notes = None;
        child.change = Some(StateChange {
            summary: summary.clone(),
            ops,
            hypothesis,
            expected,
            batch_reason,
        });

        let report = validate_state_with_history(&child, Some(&proj), &known);
        if !report.valid {
            return Err(format!("state validation failed: {:?}", report.errors));
        }

        self.write_state_unlocked(&child)?;
        if activate {
            proj.active_state.insert(side, Some(new_id.clone()));
            self.write_project_unlocked(&proj)?;
        }

        self.append_journal_unlocked(&JournalEvent::new(
            "state_created",
            actor,
            Some(side),
            Some(new_id.clone()),
            format!("{new_id} ({}) from {parent_id}: {summary}", side.as_str()),
        ))?;

        drop(_lock);
        let commit = auto_commit_project(
            &self.root,
            &self.slug,
            &format!("{new_id} {} — {summary}", side.as_str()),
            actor,
        );
        let mut warnings: Vec<String> = report.warnings.into_iter().map(|w| w.message).collect();
        if let Some(w) = &commit.warning {
            warnings.push(w.clone());
        }

        Ok(StoreMutation {
            value: child,
            commit,
            warnings,
        })
    }

    /// Create a new immutable child state from full YAML text, computing `change.ops` via diff (§5.1).
    pub fn create_state_from_yaml(
        &self,
        yaml: &str,
        activate: bool,
        actor: AuthorKind,
    ) -> Result<StoreMutation<XoState>, String> {
        let _lock = ProjectLock::acquire(&self.root)?;
        let mut proj = self.load_project()?;
        let known = self.load_all_states()?;

        let mut child: XoState = serde_yaml::from_str(yaml)
            .map_err(|e| format!("failed to parse state YAML: {e}"))?;
        let side = child
            .side
            .ok_or_else(|| "state YAML must specify 'side' ('left' or 'right')".to_string())?;
        let parent_id = child
            .parent
            .clone()
            .or_else(|| proj.active_state.get(&side).cloned().flatten())
            .ok_or_else(|| format!("no parent state specified and no active state for {}", side.as_str()))?;
        let parent = known
            .get(&parent_id)
            .ok_or_else(|| format!("parent state '{parent_id}' not found"))?;

        let diff = diff_states(parent, &child);
        let new_id = self.allocate_id_unlocked("states", 'S', 4)?;
        child.schema = XO_STATE_SCHEMA.to_string();
        child.id = new_id.clone();
        child.parent = Some(parent_id.clone());
        child.created = now_utc_iso8601();
        child.author = Some(actor);
        child.status = StateStatus::Active;

        let mut change = child.change.unwrap_or(StateChange {
            summary: diff.summary.clone(),
            ops: Vec::new(),
            hypothesis: None,
            expected: Vec::new(),
            batch_reason: None,
        });
        change.ops = diff.ops;
        if change.summary.trim().is_empty() {
            change.summary = diff.summary.clone();
        }
        child.change = Some(change);

        let report = validate_state_with_history(&child, Some(&proj), &known);
        if !report.valid {
            return Err(format!("state validation failed: {:?}", report.errors));
        }

        self.write_state_unlocked(&child)?;
        if activate {
            proj.active_state.insert(side, Some(new_id.clone()));
            self.write_project_unlocked(&proj)?;
        }

        self.append_journal_unlocked(&JournalEvent::new(
            "state_created",
            actor,
            Some(side),
            Some(new_id.clone()),
            format!("{new_id} ({}) from {parent_id} (YAML): {}", side.as_str(), diff.summary),
        ))?;

        drop(_lock);
        let commit = auto_commit_project(
            &self.root,
            &self.slug,
            &format!("{new_id} {} — {}", side.as_str(), diff.summary),
            actor,
        );
        let mut warnings: Vec<String> = report.warnings.into_iter().map(|w| w.message).collect();
        if let Some(w) = &commit.warning {
            warnings.push(w.clone());
        }

        Ok(StoreMutation {
            value: child,
            commit,
            warnings,
        })
    }

    /// Mirror a state from one side to the other (`xo_state_mirror`, §5.7).
    ///
    /// Creates a child of `to_side`'s current active state with `based_on: Some(from_state_id)`
    /// and `ops = diff(to_side.active, mirrored)`. When `copy_measured == false` (the default),
    /// keeps `to_side`'s existing `measured` and `inventory_id` on parts whose nominal value is
    /// unchanged.
    pub fn mirror_state(
        &self,
        from_state_id: &str,
        to_side: Side,
        copy_measured: bool,
        title: Option<String>,
        rationale: Option<String>,
        activate: bool,
        actor: AuthorKind,
    ) -> Result<StoreMutation<XoState>, String> {
        let _lock = ProjectLock::acquire(&self.root)?;
        let mut proj = self.load_project()?;
        let known = self.load_all_states()?;

        let source = known
            .get(from_state_id)
            .ok_or_else(|| format!("source state '{from_state_id}' not found"))?;
        if source.side == Some(to_side) {
            return Err(format!(
                "source state '{from_state_id}' is already on side '{}'",
                to_side.as_str()
            ));
        }

        let target_parent_id = proj
            .active_state
            .get(&to_side)
            .cloned()
            .flatten()
            .ok_or_else(|| format!("side '{}' has no active state to branch from", to_side.as_str()))?;
        let target_parent = known
            .get(&target_parent_id)
            .ok_or_else(|| format!("active state '{target_parent_id}' not found"))?;

        let mut mirrored = source.clone();
        if !copy_measured {
            preserve_target_side_measured(&mut mirrored, target_parent);
        }

        let diff = diff_states(target_parent, &mirrored);
        let new_id = self.allocate_id_unlocked("states", 'S', 4)?;
        mirrored.schema = XO_STATE_SCHEMA.to_string();
        mirrored.id = new_id.clone();
        mirrored.side = Some(to_side);
        mirrored.parent = Some(target_parent_id.clone());
        mirrored.based_on = Some(from_state_id.to_string());
        mirrored.title = title.unwrap_or_else(|| {
            format!("Mirror {from_state_id} to {} ({})", to_side.as_str(), source.title)
        });
        mirrored.rationale = rationale;
        mirrored.created = now_utc_iso8601();
        mirrored.author = Some(actor);
        mirrored.status = StateStatus::Active;
        mirrored.change = Some(StateChange {
            summary: format!("mirrored from {from_state_id}: {}", diff.summary),
            ops: diff.ops,
            hypothesis: None,
            expected: Vec::new(),
            batch_reason: Some(format!("mirrored from {from_state_id}")),
        });

        let report = validate_state_with_history(&mirrored, Some(&proj), &known);
        if !report.valid {
            return Err(format!("mirrored state validation failed: {:?}", report.errors));
        }

        self.write_state_unlocked(&mirrored)?;
        if activate {
            proj.active_state.insert(to_side, Some(new_id.clone()));
            self.write_project_unlocked(&proj)?;
        }

        self.append_journal_unlocked(&JournalEvent::new(
            "state_mirrored",
            actor,
            Some(to_side),
            Some(new_id.clone()),
            format!("mirrored {from_state_id} -> {new_id} ({})", to_side.as_str()),
        ))?;

        drop(_lock);
        let commit = auto_commit_project(
            &self.root,
            &self.slug,
            &format!("{new_id} {} — mirror {from_state_id}", to_side.as_str()),
            actor,
        );
        let mut warnings: Vec<String> = report.warnings.into_iter().map(|w| w.message).collect();
        if let Some(w) = &commit.warning {
            warnings.push(w.clone());
        }

        Ok(StoreMutation {
            value: mirrored,
            commit,
            warnings,
        })
    }

    /// Set `active_state` for a state's side (§5.1, §5.4).
    pub fn activate_state(
        &self,
        state_id: &str,
        actor: AuthorKind,
    ) -> Result<StoreMutation<XoProject>, String> {
        let _lock = ProjectLock::acquire(&self.root)?;
        let st = self.load_state(state_id)?;
        let side = st
            .side
            .ok_or_else(|| format!("state '{state_id}' missing side"))?;
        let mut proj = self.load_project()?;
        proj.active_state.insert(side, Some(state_id.to_string()));
        self.write_project_unlocked(&proj)?;

        self.append_journal_unlocked(&JournalEvent::new(
            "active_state_changed",
            actor,
            Some(side),
            Some(state_id.to_string()),
            format!("active_state[{}] = {state_id}", side.as_str()),
        ))?;

        drop(_lock);
        let commit = auto_commit_project(
            &self.root,
            &self.slug,
            &format!("activate {state_id} ({})", side.as_str()),
            actor,
        );
        let warnings = commit.warning.clone().into_iter().collect();
        Ok(StoreMutation {
            value: proj,
            commit,
            warnings,
        })
    }

    /// Promote a state to `champion_state` for its side (§5.1).
    pub fn promote_state(
        &self,
        state_id: &str,
        actor: AuthorKind,
    ) -> Result<StoreMutation<XoProject>, String> {
        let _lock = ProjectLock::acquire(&self.root)?;
        let st = self.load_state(state_id)?;
        let side = st
            .side
            .ok_or_else(|| format!("state '{state_id}' missing side"))?;
        let mut proj = self.load_project()?;
        proj.champion_state.insert(side, Some(state_id.to_string()));
        self.write_project_unlocked(&proj)?;

        self.append_journal_unlocked(&JournalEvent::new(
            "state_promoted",
            actor,
            Some(side),
            Some(state_id.to_string()),
            format!("champion_state[{}] = {state_id}", side.as_str()),
        ))?;

        drop(_lock);
        let commit = auto_commit_project(
            &self.root,
            &self.slug,
            &format!("promote {state_id} ({}) as champion", side.as_str()),
            actor,
        );
        let warnings = commit.warning.clone().into_iter().collect();
        Ok(StoreMutation {
            value: proj,
            commit,
            warnings,
        })
    }

    /// Mark a state as `abandoned` (the only mutable metadata alongside `notes`, §5.1).
    pub fn abandon_state(
        &self,
        state_id: &str,
        note: Option<String>,
        actor: AuthorKind,
    ) -> Result<StoreMutation<XoState>, String> {
        let _lock = ProjectLock::acquire(&self.root)?;
        let mut st = self.load_state(state_id)?;
        let side = st.side;
        st.status = StateStatus::Abandoned;
        if let Some(n) = note {
            st.notes = Some(n);
        }
        self.write_state_unlocked(&st)?;

        self.append_journal_unlocked(&JournalEvent::new(
            "state_abandoned",
            actor,
            side,
            Some(state_id.to_string()),
            format!("marked {state_id} abandoned"),
        ))?;

        drop(_lock);
        let commit = auto_commit_project(
            &self.root,
            &self.slug,
            &format!("abandon {state_id}"),
            actor,
        );
        let warnings = commit.warning.clone().into_iter().collect();
        Ok(StoreMutation {
            value: st,
            commit,
            warnings,
        })
    }

    /// Compute structural diff between any two states (works same-side or cross-side, §5.7).
    pub fn diff_state_ids(&self, from_id: &str, to_id: &str) -> Result<StateDiff, String> {
        let a = self.load_state(from_id)?;
        let b = self.load_state(to_id)?;
        Ok(diff_states(&a, &b))
    }

    /// Copy a raw file into content-addressed `raw/<sha256>.<ext>`, deduplicating by SHA-256 (§3.4).
    /// Returns `(sha256, relative_path, original_basename, lfs_warnings)`.
    pub fn store_raw_file(
        &self,
        src_path: &Path,
    ) -> Result<(String, String, String, Vec<String>), String> {
        let _lock = ProjectLock::acquire(&self.root)?;
        self.store_raw_file_unlocked(src_path)
    }

    pub(crate) fn store_raw_file_unlocked(
        &self,
        src_path: &Path,
    ) -> Result<(String, String, String, Vec<String>), String> {
        let meta = std::fs::metadata(src_path)
            .map_err(|e| format!("failed to stat '{}': {e}", src_path.display()))?;
        let mut warnings = Vec::new();
        if let Some(repo_root) = find_projects_repo_root(&self.root)
            && let Some(w) = check_binary_lfs_policy(&repo_root, meta.len())?
        {
            warnings.push(w);
        }

        let sha = sha256_file(src_path)?;
        let orig_name = sanitize_basename(src_path);
        let ext = src_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .filter(|e| e.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or_else(|| "bin".to_string());
        let rel_path = format!("raw/{sha}.{ext}");
        let dst = self.root.join(&rel_path);
        if !dst.exists() {
            let bytes = std::fs::read(src_path)
                .map_err(|e| format!("failed to read '{}': {e}", src_path.display()))?;
            atomic_write_bytes(&dst, &bytes)?;
        }
        Ok((sha, rel_path, orig_name, warnings))
    }

    /// Store raw bytes directly into `raw/<sha256>.<ext>` (deduplicated).
    pub fn store_raw_bytes(
        &self,
        bytes: &[u8],
        ext: &str,
    ) -> Result<(String, String, Vec<String>), String> {
        let _lock = ProjectLock::acquire(&self.root)?;
        let mut warnings = Vec::new();
        if let Some(repo_root) = find_projects_repo_root(&self.root)
            && let Some(w) = check_binary_lfs_policy(&repo_root, bytes.len() as u64)?
        {
            warnings.push(w);
        }
        let sha = sha256_bytes(bytes);
        let clean_ext: String = ext
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        let rel_path = format!("raw/{sha}.{clean_ext}");
        let dst = self.root.join(&rel_path);
        if !dst.exists() {
            atomic_write_bytes(&dst, bytes)?;
        }
        Ok((sha, rel_path, warnings))
    }

    /// Add a listening impression or session note into `notes/Nxxxx.yaml` (§3.3).
    #[allow(clippy::too_many_arguments)]
    pub fn add_note(
        &self,
        text: String,
        side: Option<Side>,
        state_id: Option<String>,
        measurement_id: Option<String>,
        rating_1_to_5: Option<u8>,
        music: Option<String>,
        ambient_temp_c: Option<f64>,
        actor: AuthorKind,
    ) -> Result<StoreMutation<NoteEntry>, String> {
        if let Some(r) = rating_1_to_5
            && !(1..=5).contains(&r)
        {
            return Err(format!("rating_1_to_5 must be in 1..=5, got {r}"));
        }
        let _lock = ProjectLock::acquire(&self.root)?;
        let id = self.allocate_id_unlocked("notes", 'N', 4)?;
        let entry = NoteEntry {
            id: id.clone(),
            created: now_utc_iso8601(),
            author: actor,
            side,
            state_id,
            measurement_id,
            rating_1_to_5,
            music,
            ambient_temp_c,
            text,
        };
        let yaml = serde_yaml::to_string(&entry)
            .map_err(|e| format!("serialize note: {e}"))?;
        atomic_write_str(&self.root.join("notes").join(format!("{id}.yaml")), &yaml)?;
        self.append_journal_unlocked(&JournalEvent::new(
            "note_added",
            actor,
            side,
            Some(id.clone()),
            format!("added note {id}"),
        ))?;

        drop(_lock);
        let commit = auto_commit_project(&self.root, &self.slug, &format!("note {id}"), actor);
        let warnings = commit.warning.clone().into_iter().collect();
        Ok(StoreMutation {
            value: entry,
            commit,
            warnings,
        })
    }

    /// Attach a photo/receipt/document into content-addressed `attachments/<sha>.<ext>` (§3.3, §3.6, F-2).
    pub fn add_attachment(
        &self,
        src_path: &Path,
        caption: String,
        side: Option<Side>,
        state_id: Option<String>,
        measurement_id: Option<String>,
        actor: AuthorKind,
    ) -> Result<StoreMutation<AttachmentRecord>, String> {
        const MAX_ATTACHMENT_BYTES: u64 = 100 * 1024 * 1024;
        if let Some(reason) = forbidden_attachment_reason(src_path) {
            return Err(format!(
                "refusing to attach '{}': {reason} (F-2 public-repo safety guard)",
                sanitize_basename(src_path)
            ));
        }

        let _lock = ProjectLock::acquire(&self.root)?;
        let meta = std::fs::metadata(src_path)
            .map_err(|e| format!("failed to stat '{}': {e}", src_path.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "refusing to attach '{}': path is not a regular file",
                sanitize_basename(src_path)
            ));
        }
        if meta.len() > MAX_ATTACHMENT_BYTES {
            return Err(format!(
                "refusing to attach '{}': file is {:.1} MB (exceeds 100 MB attachment cap)",
                sanitize_basename(src_path),
                meta.len() as f64 / (1024.0 * 1024.0)
            ));
        }

        let mut warnings = vec![
            "Reminder (§3.6): the projects repository may be public; verify attachments contain no private data.".to_string(),
        ];
        if let Some(repo_root) = find_projects_repo_root(&self.root)
            && let Some(w) = check_binary_lfs_policy(&repo_root, meta.len())?
        {
            warnings.push(w);
        }

        // Read once to avoid TOCTOU between hash, hygiene scan, and copy (B-28, F-2).
        let bytes = std::fs::read(src_path)
            .map_err(|e| format!("failed to read '{}': {e}", src_path.display()))?;
        let orig_name = sanitize_basename(src_path);
        let leak_hits = scan_bytes_for_hygiene_leaks(&orig_name, &bytes);
        if !leak_hits.is_empty() {
            let first = &leak_hits[0];
            return Err(format!(
                "refusing to attach '{}': hygiene scan detected {} ({}) — public-repo safety guard (F-2)",
                orig_name, first.rule, first.excerpt
            ));
        }

        let sha = sha256_bytes(&bytes);
        let ext = src_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .filter(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or_else(|| "bin".to_string());
        let rel_path = format!("attachments/{sha}.{ext}");
        let dst = self.root.join(&rel_path);
        let need_write = if dst.exists() {
            std::fs::metadata(&dst)
                .map(|m| m.len() != bytes.len() as u64)
                .unwrap_or(true)
        } else {
            true
        };
        if need_write {
            atomic_write_bytes(&dst, &bytes)?;
        }

        let idx_path = self.root.join("attachments/attachments.yaml");
        let mut index: AttachmentsIndex = if idx_path.is_file() {
            let t = std::fs::read_to_string(&idx_path)
                .map_err(|e| format!("read attachments.yaml: {e}"))?;
            serde_yaml::from_str(&t).map_err(|e| format!("parse attachments.yaml: {e}"))?
        } else {
            AttachmentsIndex::default()
        };

        let id = self.allocate_id_unlocked("attachments", 'A', 4)?;
        let rec = AttachmentRecord {
            id: id.clone(),
            sha256: sha,
            rel_path,
            original_filename: orig_name,
            created: now_utc_iso8601(),
            caption,
            side,
            state_id,
            measurement_id,
        };
        index.attachments.push(rec.clone());
        let yaml = serde_yaml::to_string(&index)
            .map_err(|e| format!("serialize attachments.yaml: {e}"))?;
        atomic_write_str(&idx_path, &yaml)?;

        self.append_journal_unlocked(&JournalEvent::new(
            "attachment_added",
            actor,
            side,
            Some(id.clone()),
            format!("attached {id} ({})", rec.original_filename),
        ))?;

        drop(_lock);
        let commit = auto_commit_project(
            &self.root,
            &self.slug,
            &format!("attach {id} ({})", rec.original_filename),
            actor,
        );
        if let Some(w) = &commit.warning {
            warnings.push(w.clone());
        }

        Ok(StoreMutation {
            value: rec,
            commit,
            warnings,
        })
    }

    /// Read all append-only multi-document YAML entries from `journal.yaml` (§3.4).
    pub fn read_journal(&self) -> Result<Vec<JournalEvent>, String> {
        let p = self.root.join("journal.yaml");
        if !p.is_file() {
            return Ok(Vec::new());
        }
        let text = std::fs::read_to_string(&p)
            .map_err(|e| format!("read journal.yaml: {e}"))?;
        let mut events = Vec::new();
        for doc in serde_yaml::Deserializer::from_str(&text) {
            let val = serde_yaml::Value::deserialize(doc)
                .map_err(|e| format!("parse journal document: {e}"))?;
            if val.is_null() {
                continue;
            }
            let ev: JournalEvent = serde_yaml::from_value(val)
                .map_err(|e| format!("deserialize journal event: {e}"))?;
            events.push(ev);
        }
        Ok(events)
    }

    /// Allocate the next monotonic ID (`S0001`, `M0001`, `C0001`, `P001`, `N0001`, `A0001`),
    /// scanning BOTH the target folder AND `journal.yaml` so IDs never regress even if the
    /// latest file was deleted (§3.4).
    pub(crate) fn allocate_id_unlocked(
        &self,
        subdir: &str,
        prefix: char,
        width: usize,
    ) -> Result<String, String> {
        let mut max_num: u32 = 0;

        let dir = self.root.join(subdir);
        if dir.is_dir()
            && let Ok(entries) = std::fs::read_dir(&dir)
        {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let stem = name.split('.').next().unwrap_or(&name);
                if let Some(n) = parse_prefixed_id(stem, prefix) {
                    max_num = max_num.max(n);
                }
            }
        }

        // Also scan attachments.yaml for A-ids if allocating attachments
        if prefix == 'A' {
            let idx_path = self.root.join("attachments/attachments.yaml");
            if let Ok(text) = std::fs::read_to_string(&idx_path)
                && let Ok(idx) = serde_yaml::from_str::<AttachmentsIndex>(&text)
            {
                for rec in idx.attachments {
                    if let Some(n) = parse_prefixed_id(&rec.id, prefix) {
                        max_num = max_num.max(n);
                    }
                }
            }
        }

        // Scan journal.yaml for monotonic high-water mark even after file deletion
        if let Ok(events) = self.read_journal() {
            for ev in events {
                if let Some(oid) = ev.object_id
                    && let Some(n) = parse_prefixed_id(&oid, prefix)
                {
                    max_num = max_num.max(n);
                }
            }
        }

        let next = max_num + 1;
        Ok(format!("{prefix}{next:0width$}"))
    }

    pub(crate) fn write_project_unlocked(&self, project: &XoProject) -> Result<(), String> {
        let yaml = serde_yaml::to_string(project)
            .map_err(|e| format!("serialize project.yaml: {e}"))?;
        atomic_write_str(&self.root.join("project.yaml"), &yaml)
    }

    pub(crate) fn write_state_unlocked(&self, state: &XoState) -> Result<(), String> {
        let yaml = serde_yaml::to_string(state)
            .map_err(|e| format!("serialize state {}: {e}", state.id))?;
        atomic_write_str(
            &self.root.join("states").join(format!("{}.yaml", state.id)),
            &yaml,
        )
    }

    pub(crate) fn append_journal_unlocked(&self, event: &JournalEvent) -> Result<(), String> {
        let yaml = serde_yaml::to_string(event)
            .map_err(|e| format!("serialize journal event: {e}"))?;
        let p = self.root.join("journal.yaml");
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .map_err(|e| format!("open journal.yaml: {e}"))?;
        let chunk = format!("---\n{}", yaml.replace("\r\n", "\n"));
        f.write_all(chunk.as_bytes())
            .map_err(|e| format!("append journal.yaml: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("fsync journal.yaml: {e}"))?;
        Ok(())
    }
}

/// Parse a `roomfir.xo_project/1` YAML string (keeps `serde_yaml` isolated inside `roomfir-core`).
pub fn parse_project_yaml(yaml: &str) -> Result<XoProject, String> {
    serde_yaml::from_str(yaml).map_err(|e| format!("failed to parse project YAML: {e}"))
}

/// Parse a `roomfir.xo_state/1` YAML string (keeps `serde_yaml` isolated inside `roomfir-core`).
pub fn parse_state_yaml(yaml: &str) -> Result<XoState, String> {
    serde_yaml::from_str(yaml).map_err(|e| format!("failed to parse state YAML: {e}"))
}

fn parse_prefixed_id(s: &str, prefix: char) -> Option<u32> {
    let rest = s.strip_prefix(prefix)?;
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u32>().ok()
}

fn skeleton_state(
    project: &XoProject,
    side: Side,
    id: &str,
    created: &str,
    actor: AuthorKind,
) -> XoState {
    let mut ways = BTreeMap::new();
    for way_id in &project.speaker.ways {
        ways.insert(
            way_id.clone(),
            WaySpec {
                driver: way_id.clone(),
                polarity: Polarity::Normal,
                alignment_intent: None,
                network: Vec::new(),
            },
        );
    }
    XoState {
        schema: XO_STATE_SCHEMA.to_string(),
        id: id.to_string(),
        side: Some(side),
        title: format!("Baseline ({})", side.as_str()),
        parent: None,
        based_on: None,
        asymmetry_reason: None,
        rationale: Some("Initial project baseline".to_string()),
        created: created.to_string(),
        author: Some(actor),
        tags: vec!["baseline".to_string()],
        status: StateStatus::Active,
        notes: None,
        change: None,
        kind: StateKind::Passive,
        ways,
    }
}

/// Preserve `target_parent`'s `measured` and `inventory_id` on parts whose nominal value is
/// unchanged when mirroring a state from the opposite side with `copy_measured == false` (§5.7).
fn preserve_target_side_measured(mirrored: &mut XoState, target_parent: &XoState) {
    let mut existing_parts: BTreeMap<String, PartSpec> = BTreeMap::new();
    for (way_id, way) in &target_parent.ways {
        collect_named_parts(way_id, way, &mut existing_parts);
    }
    for (way_id, way) in &mut mirrored.ways {
        apply_preserved_measured(way_id, way, &existing_parts);
    }
}

fn collect_named_parts(way_id: &str, way: &WaySpec, out: &mut BTreeMap<String, PartSpec>) {
    for item in &way.network {
        if let NetworkItem::Block(b) = item {
            for (pname, expr) in &b.parts {
                if let ImpedanceExpr::Part(spec) = expr {
                    out.insert(format!("{way_id}.{}.{pname}", b.id), spec.clone());
                }
            }
        }
    }
}

fn apply_preserved_measured(
    way_id: &str,
    way: &mut WaySpec,
    existing: &BTreeMap<String, PartSpec>,
) {
    for item in &mut way.network {
        if let NetworkItem::Block(b) = item {
            for (pname, expr) in &mut b.parts {
                if let ImpedanceExpr::Part(spec) = expr {
                    let key = format!("{way_id}.{}.{pname}", b.id);
                    if let Some(prev) = existing.get(&key)
                        && prev.r == spec.r
                        && prev.l == spec.l
                        && prev.c == spec.c
                    {
                        spec.measured = prev.measured.clone();
                        spec.inventory_id = prev.inventory_id.clone();
                    } else {
                        spec.measured = None;
                        spec.inventory_id = None;
                    }
                }
            }
        }
    }
}

/// Refuse attaching files from sensitive credential/config locations or known secret filenames (F-2).
fn forbidden_attachment_reason(src_path: &Path) -> Option<&'static str> {
    let resolved = std::fs::canonicalize(src_path).unwrap_or_else(|_| src_path.to_path_buf());
    let norm = resolved.to_string_lossy().replace('\\', "/").to_ascii_lowercase();

    for dir_pat in [
        "/.ssh/",
        "/.aws/",
        "/.gnupg/",
        "/.kube/",
        "/.azure/",
        "/.config/gh/",
        "/.config/gcloud/",
        "/appdata/roaming/gnupg/",
        "/appdata/local/microsoft/credentials/",
        "/appdata/roaming/microsoft/credentials/",
        "/etc/shadow",
        "/etc/passwd",
    ] {
        if norm.contains(dir_pat) {
            return Some("source path lies inside a protected credential/system directory");
        }
    }

    let fname = src_path
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(
        fname.as_str(),
        ".env"
            | ".env.local"
            | ".env.production"
            | ".netrc"
            | "_netrc"
            | ".npmrc"
            | ".pypirc"
            | "id_rsa"
            | "id_ed25519"
            | "id_ecdsa"
            | "id_dsa"
            | "credentials"
            | "known_hosts"
            | "authorized_keys"
    ) || fname.starts_with(".env.")
        || fname.ends_with(".pem")
        || fname.ends_with(".key")
        || fname.ends_with(".p12")
        || fname.ends_with(".pfx")
    {
        return Some("source filename matches a known secret/private-key file");
    }

    None
}
