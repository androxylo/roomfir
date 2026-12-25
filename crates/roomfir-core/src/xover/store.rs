// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! On-disk crossover project store (`*.xoproj/`): atomic writes with Windows bounded retry,
//! exclusive `.lock` with stale cleanup, monotonic ID allocation, append-only multi-doc
//! `journal.yaml`, content-addressed `raw/` & `attachments/`, and full per-side state
//! lifecycle (`init`, `create`, `create_from_yaml`, `mirror`, `activate`, `promote`, `abandon`)
//! (§3.1, §3.4, §3.5, §5.1, §5.4, §5.7).

use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::xover::ops::{StateDiff, apply_ops, diff_states};
use crate::xover::provenance::{
    AttachmentRecord, AttachmentsIndex, JournalEvent, NoteEntry, now_utc_iso8601,
    sanitize_basename, scan_bytes_for_hygiene_leaks, sha256_bytes, validate_ntfs_safe_name,
    validate_xo_id,
};
use crate::xover::repo::{
    GitCommitOutcome, auto_commit_project, auto_commit_project_paths, check_binary_lfs_policy,
    find_projects_repo_root, guard_not_inside_roomfir_code_repo,
};
use crate::xover::schema::{
    AuthorKind, ChangeOp, ExpectedOutcome, ImpedanceExpr, NetworkItem, PartSpec, Polarity, Side,
    StateChange, StateKind, StateStatus, WaySpec, XoProject, XoState,
};
use crate::xover::validate::{
    format_validation_issues, validate_project, validate_state, validate_state_with_history,
};
use crate::xover::{XO_PROJECT_SCHEMA, XO_STATE_SCHEMA};

/// Atomic write with `*.tmp`, `sync_all`, and Windows bounded replace retry (5 × 50 ms, §3.5).
pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or_else(|| {
        format!(
            "cannot atomic-write '{}': no parent directory",
            path.display()
        )
    })?;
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

/// Exclusive project writer lock (`.lock`, §3.5, B-3, B-22, B-23).
///
/// - On Windows, opened with `share_mode(0)` and `FILE_FLAG_DELETE_ON_CLOSE` so concurrent
///   writers are blocked and `.lock` is removed automatically on clean Drop or process crash.
/// - On Unix, records `pid` + `host`, reclaims stale locks when the owning same-host PID is
///   dead, and only unlinks `.lock` on Drop if the lock token still belongs to this holder.
pub struct ProjectLock {
    path: PathBuf,
    in_proc_key: PathBuf,
    #[cfg(not(windows))]
    token: String,
    _file: File,
}

fn held_locks() -> &'static Mutex<HashSet<PathBuf>> {
    static HELD: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    HELD.get_or_init(|| Mutex::new(HashSet::new()))
}

fn lock_identity_key(lock_path: &Path) -> PathBuf {
    let parent = lock_path
        .parent()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .unwrap_or_else(|| lock_path.parent().unwrap_or(Path::new(".")).to_path_buf());
    parent.join(lock_path.file_name().unwrap_or_default())
}

fn current_lock_host() -> String {
    if let Ok(v) = std::env::var("COMPUTERNAME") {
        let t = v.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    if let Ok(v) = std::env::var("HOSTNAME") {
        let t = v.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(etc) = std::fs::read_to_string("/etc/hostname") {
            let t = etc.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
        if let Ok(out) = std::process::Command::new("uname").arg("-n").output()
            && out.status.success()
        {
            let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !t.is_empty() {
                return t;
            }
        }
    }
    "local".to_string()
}

#[cfg(not(windows))]
fn is_unix_pid_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    let proc_path = PathBuf::from(format!("/proc/{pid}"));
    if Path::new("/proc").is_dir() {
        return proc_path.exists();
    }
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(true)
}

#[cfg(not(windows))]
fn is_empty_lock_stale(lock_path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(lock_path) else {
        return false;
    };
    if meta.len() > 0 {
        return false;
    }
    meta.modified()
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .map(|age| age >= Duration::from_secs(5))
        .unwrap_or(false)
}

impl ProjectLock {
    /// Try once without waiting (used by read-only `open()` to skip tmp cleanup if a writer is active).
    pub fn try_acquire(project_dir: &Path) -> Result<Self, String> {
        Self::acquire_with_timeout(project_dir, Duration::ZERO)
    }

    /// Acquire the exclusive project lock with bounded backoff retry on transient contention (B-23, B2-12).
    pub fn acquire(project_dir: &Path) -> Result<Self, String> {
        Self::acquire_with_timeout(project_dir, Duration::from_secs(5))
    }

    pub fn acquire_with_timeout(project_dir: &Path, timeout: Duration) -> Result<Self, String> {
        let lock_path = project_dir.join(".lock");
        let in_proc_key = lock_identity_key(&lock_path);
        {
            let mut guard = held_locks().lock().unwrap_or_else(|e| e.into_inner());
            if !guard.insert(in_proc_key.clone()) {
                return Err(format!(
                    "project '{}' is already locked by this process (pid {})",
                    project_dir.display(),
                    std::process::id()
                ));
            }
        }

        let host = current_lock_host();
        let pid = std::process::id();
        let token = format!("pid={pid}\nhost={host}\n");
        let deadline = Instant::now() + timeout;
        let mut sleep_ms = 15u64;

        loop {
            match Self::try_acquire_once(project_dir, &lock_path, &in_proc_key, &token, pid, &host)
            {
                Ok(lock) => return Ok(lock),
                Err((err, retryable)) => {
                    if !retryable || Instant::now() >= deadline {
                        let mut guard = held_locks().lock().unwrap_or_else(|e| e.into_inner());
                        guard.remove(&in_proc_key);
                        return Err(err);
                    }
                    std::thread::sleep(Duration::from_millis(sleep_ms));
                    sleep_ms = (sleep_ms * 2).min(100);
                }
            }
        }
    }

    fn try_acquire_once(
        project_dir: &Path,
        lock_path: &Path,
        in_proc_key: &Path,
        token: &str,
        pid: u32,
        host: &str,
    ) -> Result<Self, (String, bool)> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
            let _ = (pid, host);
            let mut opts = OpenOptions::new();
            opts.create(true)
                .read(true)
                .write(true)
                .share_mode(0)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
            match opts.open(lock_path) {
                Ok(mut f) => {
                    let _ = f.set_len(0);
                    let _ = f.write_all(token.as_bytes());
                    let _ = f.sync_all();
                    Ok(Self {
                        path: lock_path.to_path_buf(),
                        in_proc_key: in_proc_key.to_path_buf(),
                        _file: f,
                    })
                }
                Err(e) => {
                    let retryable = matches!(
                        e.raw_os_error(),
                        Some(32) | Some(33) | Some(5) // sharing/lock violation or pending delete
                    );
                    Err((
                        format!(
                            "project '{}' is locked by another active writer ({}): {e}",
                            project_dir.display(),
                            lock_path.display()
                        ),
                        retryable,
                    ))
                }
            }
        }

        #[cfg(not(windows))]
        {
            if let Ok(mut f) = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(lock_path)
            {
                let _ = f.write_all(token.as_bytes());
                let _ = f.sync_all();
                return Ok(Self {
                    path: lock_path.to_path_buf(),
                    in_proc_key: in_proc_key.to_path_buf(),
                    token: token.to_string(),
                    _file: f,
                });
            }

            // Inspect existing lock to detect and reclaim stale locks from dead same-host PIDs
            // or crashed empty locks older than 5s (B-3, B2-3).
            if let Ok(content) = std::fs::read_to_string(lock_path) {
                let mut lock_pid: Option<u32> = None;
                let mut lock_host: Option<String> = None;
                for line in content.lines() {
                    let t = line.trim();
                    if let Some(p) = t.strip_prefix("pid=") {
                        lock_pid = p.parse::<u32>().ok();
                    } else if let Some(h) = t.strip_prefix("host=") {
                        lock_host = Some(h.to_string());
                    } else if lock_pid.is_none() {
                        lock_pid = t.parse::<u32>().ok();
                    }
                }
                let same_host = lock_host.as_deref().map(|h| h == host).unwrap_or(true);
                let should_reclaim = if content.trim().is_empty() {
                    is_empty_lock_stale(lock_path)
                } else if same_host && let Some(owner_pid) = lock_pid {
                    if owner_pid == pid {
                        return Err((
                            format!(
                                "project '{}' is already locked by this process (pid {pid})",
                                project_dir.display()
                            ),
                            false,
                        ));
                    }
                    !is_unix_pid_alive(owner_pid)
                } else {
                    false
                };

                if should_reclaim {
                    // Serialize stale-lock reclaim via `.lock.reclaim` (`create_new`) and re-verify
                    // that `.lock` still has the exact stale content before unlinking (B2-3).
                    let reclaim_guard = project_dir.join(".lock.reclaim");
                    if let Ok(_guard_file) = OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .open(&reclaim_guard)
                    {
                        let still_stale = std::fs::read_to_string(lock_path)
                            .map(|cur| {
                                if content.trim().is_empty() {
                                    cur.trim().is_empty() && is_empty_lock_stale(lock_path)
                                } else {
                                    cur == content
                                }
                            })
                            .unwrap_or(false);
                        if still_stale {
                            let _ = std::fs::remove_file(lock_path);
                        }
                        let _ = std::fs::remove_file(&reclaim_guard);

                        if still_stale
                            && let Ok(mut f) = OpenOptions::new()
                                .create_new(true)
                                .write(true)
                                .open(lock_path)
                        {
                            let _ = f.write_all(token.as_bytes());
                            let _ = f.sync_all();
                            return Ok(Self {
                                path: lock_path.to_path_buf(),
                                in_proc_key: in_proc_key.to_path_buf(),
                                token: token.to_string(),
                                _file: f,
                            });
                        }
                    } else if is_empty_lock_stale(&reclaim_guard) {
                        let _ = std::fs::remove_file(&reclaim_guard);
                    }
                }
            }

            Err((
                format!(
                    "project '{}' is locked by another active writer ({})",
                    project_dir.display(),
                    lock_path.display()
                ),
                true,
            ))
        }
    }
}

impl Drop for ProjectLock {
    fn drop(&mut self) {
        #[cfg(not(windows))]
        {
            // Only remove `.lock` if it still holds our token (prevents deleting another holder's lock, B-22).
            if let Ok(content) = std::fs::read_to_string(&self.path)
                && content == self.token
            {
                let _ = std::fs::remove_file(&self.path);
            }
        }
        #[cfg(windows)]
        {
            // FILE_FLAG_DELETE_ON_CLOSE removes `.lock` automatically when `_file` closes.
            let _ = &self.path;
        }
        let mut guard = held_locks().lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.in_proc_key);
    }
}

/// Remove any leftover `*.tmp` files from previously crashed writers (recursively across
/// `measurements/*/`, §3.4, B-7). Caller MUST hold `ProjectLock` so live writers are never disrupted.
pub fn cleanup_stale_tmp_files(project_dir: &Path) {
    let mut dirs = vec![
        project_dir.to_path_buf(),
        project_dir.join("states"),
        project_dir.join("raw"),
        project_dir.join("measurements"),
        project_dir.join("comparisons"),
        project_dir.join("attachments"),
        project_dir.join("notes"),
        project_dir.join("drivers"),
    ];
    // Include nested measurement directories `measurements/Mxxxx/` (B-7).
    if let Ok(meas_entries) = std::fs::read_dir(project_dir.join("measurements")) {
        for entry in meas_entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                dirs.push(p);
            }
        }
    }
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

    /// Resolve a project path: accepts ONLY an absolute path or a validated bare project slug
    /// resolved under `xo_root` (rejects relative paths with separators and invalid names, §3.1,
    /// B-13, B-31, F-15).
    pub fn resolve_project_dir(project: &str, xo_root: Option<&Path>) -> Result<PathBuf, String> {
        if project.trim().is_empty() {
            return Err("project identifier must be non-empty".to_string());
        }
        let p = Path::new(project);
        if p.is_absolute() {
            if p.components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(format!(
                    "invalid project path '{project}': '..' traversal components are forbidden"
                ));
            }
            return Ok(p.to_path_buf());
        }
        if project.contains('\\') || project.contains('/') || project.contains(':') {
            return Err(format!(
                "invalid project '{project}': relative paths with separators or drive prefixes are forbidden; pass an absolute path or a bare project slug (B-13/F-15)"
            ));
        }
        let clean_slug = project.strip_suffix(".xoproj").unwrap_or(project);
        validate_ntfs_safe_name(clean_slug)?;
        let root = xo_root.ok_or_else(|| {
            format!("bare project name '{project}' requires a projects root (--xo-root / xo_root)")
        })?;
        Ok(root.join(format!("{clean_slug}.xoproj")))
    }

    /// Open an existing `*.xoproj/` folder, verifying `project.yaml` exists and cleaning up any
    /// crash-leftover `*.tmp` files ONLY if no active writer currently holds `.lock` (B-7).
    pub fn open(project_dir: &Path) -> Result<Self, String> {
        if !project_dir.join("project.yaml").is_file() {
            return Err(format!(
                "'{}' is not a valid crossover project (missing project.yaml)",
                project_dir.display()
            ));
        }
        if let Ok(_lock) = ProjectLock::try_acquire(project_dir) {
            cleanup_stale_tmp_files(project_dir);
        }
        let fname = project_dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "project".to_string());
        let slug = fname.strip_suffix(".xoproj").unwrap_or(&fname).to_string();
        Ok(Self {
            root: project_dir.to_path_buf(),
            slug,
        })
    }

    /// Initialize a new `<slug>.xoproj/` inside `parent_root` with baseline states `S0001` (left)
    /// and `S0002` (right, mirrored from `S0001` unless `baseline_right` is provided) (§5.1, B-6).
    ///
    /// Validates project AND both baseline states BEFORE creating any directory on disk, uses
    /// atomic `create_dir` for mutual exclusion, and cleans up on error so retries are never blocked.
    pub fn init(
        parent_root: &Path,
        slug: &str,
        mut project: XoProject,
        baseline_left: Option<XoState>,
        baseline_right: Option<XoState>,
        actor: AuthorKind,
    ) -> Result<StoreMutation<Self>, String> {
        let clean_slug = slug.strip_suffix(".xoproj").unwrap_or(slug);
        validate_ntfs_safe_name(clean_slug)?;
        guard_not_inside_roomfir_code_repo(parent_root)?;

        // 1. Validate project and BOTH baseline states completely in memory BEFORE touching disk (B-6).
        if project.schema.is_empty() {
            project.schema = XO_PROJECT_SCHEMA.to_string();
        }
        if project.sides.is_empty() {
            project.sides = vec![Side::Left, Side::Right];
        }
        let pr = validate_project(&project);
        if !pr.valid {
            return Err(format!(
                "invalid project.yaml: {}",
                format_validation_issues(&pr.errors)
            ));
        }

        let now = now_utc_iso8601();
        let mut s_left = baseline_left
            .unwrap_or_else(|| skeleton_state(&project, Side::Left, "S0001", &now, actor));
        s_left.schema = XO_STATE_SCHEMA.to_string();
        s_left.id = "S0001".to_string();
        s_left.side = Some(Side::Left);
        s_left.parent = None;

        let rl = validate_state(&s_left, Some(&project));
        if !rl.valid {
            return Err(format!(
                "invalid baseline left state: {}",
                format_validation_issues(&rl.errors)
            ));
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
            return Err(format!(
                "invalid baseline right state: {}",
                format_validation_issues(&rr.errors)
            ));
        }

        project
            .active_state
            .insert(Side::Left, Some("S0001".to_string()));
        project
            .active_state
            .insert(Side::Right, Some("S0002".to_string()));
        project.champion_state.entry(Side::Left).or_insert(None);
        project.champion_state.entry(Side::Right).or_insert(None);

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

        // 2. Atomic exclusive directory creation (fails on concurrent init race, B-6).
        let proj_dir = parent_root.join(&folder_name);
        std::fs::create_dir(&proj_dir).map_err(|e| {
            format!("project '{folder_name}' already exists or could not be created: {e}")
        })?;

        // 3. Populate inside a closure so any error cleans up `proj_dir` completely (B-6).
        let init_inner = || -> Result<StoreMutation<Self>, String> {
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

            store.write_project_unlocked(&project)?;
            store.write_state_unlocked(&s_left)?;
            store.write_state_unlocked(&s_right)?;
            store.write_id_hwm_unlocked('S', 2)?;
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
                format!(
                    "initialized project '{}' with S0001 (left) and S0002 (right)",
                    project.name
                ),
            ))?;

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
        };

        match init_inner() {
            Ok(m) => Ok(m),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&proj_dir);
                Err(e)
            }
        }
    }

    /// Read-modify-write `project.yaml` strictly inside `ProjectLock`, preserving store-managed
    /// pointers (`active_state`, `champion_state`, `created`, `schema`) and rejecting breaking
    /// `speaker.ways` changes that would orphan existing states (F-5, F-22, B-8).
    pub fn mutate_project<F>(
        &self,
        f: F,
        summary: &str,
        actor: AuthorKind,
    ) -> Result<StoreMutation<XoProject>, String>
    where
        F: FnOnce(&mut XoProject) -> Result<(), String>,
    {
        let _lock = ProjectLock::acquire(&self.root)?;
        let current = self.load_project()?;
        let orig_schema = current.schema.clone();
        let orig_created = current.created.clone();
        let orig_active = current.active_state.clone();
        let orig_champion = current.champion_state.clone();
        let orig_ways = current.speaker.ways.clone();

        let mut updated = current;
        f(&mut updated)?;

        // Always preserve store-managed lifecycle fields (F-5).
        updated.schema = orig_schema;
        updated.created = orig_created;
        updated.active_state = orig_active;
        updated.champion_state = orig_champion;

        // Reject breaking `speaker.ways` edits that remove ways referenced by existing states (F-5).
        if updated.speaker.ways != orig_ways {
            let new_ways: std::collections::BTreeSet<&str> =
                updated.speaker.ways.iter().map(String::as_str).collect();
            let states = self.load_all_states()?;
            for (sid, st) in &states {
                for w in st.ways.keys() {
                    if !new_ways.contains(w.as_str()) {
                        return Err(format!(
                            "cannot remove way '{w}' from speaker.ways: existing state '{sid}' still references way '{w}'"
                        ));
                    }
                }
            }
        }

        // A3-5 / F2-13: Require at least `ways.len() - 1` crossover points on multi-way updates
        // so evaluate, null test, and capture are not silently broken.
        if updated.speaker.ways.len() >= 2
            && updated.crossovers.len() < updated.speaker.ways.len() - 1
        {
            return Err(format!(
                "invalid updated project.yaml: incomplete_crossover_coverage: {}-way speaker requires at least {} crossover point(s), got {} @ crossovers",
                updated.speaker.ways.len(),
                updated.speaker.ways.len() - 1,
                updated.crossovers.len()
            ));
        }

        let rep = validate_project(&updated);
        if !rep.valid {
            return Err(format!(
                "invalid updated project.yaml: {}",
                format_validation_issues(&rep.errors)
            ));
        }

        self.write_project_unlocked(&updated)?;
        self.append_journal_unlocked(&JournalEvent::new(
            "project_updated",
            actor,
            None,
            None,
            summary.to_string(),
        ))?;
        let commit = auto_commit_project_paths(
            &self.root,
            &self.slug,
            &format!("update project — {summary}"),
            actor,
            &["project.yaml", "journal.yaml"],
        );
        // A3-5: Surface validate_project warnings alongside any commit warning.
        let mut warnings: Vec<String> = rep
            .warnings
            .iter()
            .map(|w| format!("{}: {} @ {}", w.code, w.message, w.path))
            .collect();
        if let Some(w) = &commit.warning {
            warnings.push(w.clone());
        }
        Ok(StoreMutation {
            value: updated,
            commit,
            warnings,
        })
    }

    /// Update `project.yaml` (e.g. goals, crossovers, positions, drivers), validating first,
    /// preserving store-managed pointers, journaling `project_updated`, and auto-committing.
    pub fn update_project(
        &self,
        project: XoProject,
        summary: &str,
        actor: AuthorKind,
    ) -> Result<StoreMutation<XoProject>, String> {
        self.mutate_project(
            |cur| {
                *cur = project;
                Ok(())
            },
            summary,
            actor,
        )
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
        std::fs::read_to_string(&p).map_err(|e| format!("failed to read '{}': {e}", p.display()))
    }

    /// Load one state by ID (e.g. `S0001`).
    pub fn load_state(&self, id: &str) -> Result<XoState, String> {
        validate_ntfs_safe_name(id)?;
        let p = self.root.join("states").join(format!("{id}.yaml"));
        let text = std::fs::read_to_string(&p)
            .map_err(|e| format!("state '{id}' not found ({}): {e}", p.display()))?;
        serde_yaml::from_str(&text).map_err(|e| format!("failed to parse state '{id}': {e}"))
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
            let text =
                std::fs::read_to_string(&p).map_err(|e| format!("read '{}': {e}", p.display()))?;
            let st: XoState =
                serde_yaml::from_str(&text).map_err(|e| format!("parse '{}': {e}", p.display()))?;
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
            let is_active =
                proj.active_state.get(&s_side).and_then(|o| o.as_deref()) == Some(st.id.as_str());
            let is_champion =
                proj.champion_state.get(&s_side).and_then(|o| o.as_deref()) == Some(st.id.as_str());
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
            return Err(format!(
                "state validation failed: {}",
                format_validation_issues(&report.errors)
            ));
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

        let st_rel = format!("states/{new_id}.yaml");
        let commit = auto_commit_project_paths(
            &self.root,
            &self.slug,
            &format!("{new_id} {} — {summary}", side.as_str()),
            actor,
            &[st_rel.as_str(), "ids.yaml", "project.yaml", "journal.yaml"],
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

        let mut child: XoState =
            serde_yaml::from_str(yaml).map_err(|e| format!("failed to parse state YAML: {e}"))?;
        let side = child
            .side
            .ok_or_else(|| "state YAML must specify 'side' ('left' or 'right')".to_string())?;
        let parent_id = child
            .parent
            .clone()
            .or_else(|| proj.active_state.get(&side).cloned().flatten())
            .ok_or_else(|| {
                format!(
                    "no parent state specified and no active state for {}",
                    side.as_str()
                )
            })?;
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
            return Err(format!(
                "state validation failed: {}",
                format_validation_issues(&report.errors)
            ));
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
            format!(
                "{new_id} ({}) from {parent_id} (YAML): {}",
                side.as_str(),
                diff.summary
            ),
        ))?;

        let st_rel = format!("states/{new_id}.yaml");
        let commit = auto_commit_project_paths(
            &self.root,
            &self.slug,
            &format!("{new_id} {} — {}", side.as_str(), diff.summary),
            actor,
            &[st_rel.as_str(), "ids.yaml", "project.yaml", "journal.yaml"],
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
    #[allow(clippy::too_many_arguments)]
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
            .ok_or_else(|| {
                format!(
                    "side '{}' has no active state to branch from",
                    to_side.as_str()
                )
            })?;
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
            format!(
                "Mirror {from_state_id} to {} ({})",
                to_side.as_str(),
                source.title
            )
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
            return Err(format!(
                "mirrored state validation failed: {}",
                format_validation_issues(&report.errors)
            ));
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
            format!(
                "mirrored {from_state_id} -> {new_id} ({})",
                to_side.as_str()
            ),
        ))?;

        let st_rel = format!("states/{new_id}.yaml");
        let commit = auto_commit_project_paths(
            &self.root,
            &self.slug,
            &format!("{new_id} {} — mirror {from_state_id}", to_side.as_str()),
            actor,
            &[st_rel.as_str(), "ids.yaml", "project.yaml", "journal.yaml"],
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

        let commit = auto_commit_project_paths(
            &self.root,
            &self.slug,
            &format!("activate {state_id} ({})", side.as_str()),
            actor,
            &["project.yaml", "journal.yaml"],
        );
        let warnings = commit.warning.clone().into_iter().collect();
        Ok(StoreMutation {
            value: proj,
            commit,
            warnings,
        })
    }

    /// Promote a state to `champion_state` for its side (§5.1, R3-3).
    /// Refuses promoting an `abandoned` state.
    pub fn promote_state(
        &self,
        state_id: &str,
        actor: AuthorKind,
    ) -> Result<StoreMutation<XoProject>, String> {
        let _lock = ProjectLock::acquire(&self.root)?;
        let st = self.load_state(state_id)?;
        if st.status == StateStatus::Abandoned {
            return Err(format!(
                "cannot promote abandoned state '{state_id}' as champion (R3-3)"
            ));
        }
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

        let commit = auto_commit_project_paths(
            &self.root,
            &self.slug,
            &format!("promote {state_id} ({}) as champion", side.as_str()),
            actor,
            &["project.yaml", "journal.yaml"],
        );
        let warnings = commit.warning.clone().into_iter().collect();
        Ok(StoreMutation {
            value: proj,
            commit,
            warnings,
        })
    }

    /// Mark a state as `abandoned` (the only mutable metadata alongside `notes`, §5.1, R3-3).
    /// Automatically clears `champion_state[side]` if this state was champion, and steps
    /// `active_state[side]` back to its parent if this state was active.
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

        let mut warnings: Vec<String> = Vec::new();
        if let Some(s) = side {
            let mut proj = self.load_project()?;
            let mut proj_changed = false;
            if proj.champion_state.get(&s).and_then(|o| o.as_deref()) == Some(state_id) {
                proj.champion_state.insert(s, None);
                proj_changed = true;
                warnings.push(format!(
                    "cleared champion_state[{}] because '{state_id}' was abandoned (R3-3)",
                    s.as_str()
                ));
            }
            if proj.active_state.get(&s).and_then(|o| o.as_deref()) == Some(state_id) {
                let fallback = st.parent.clone();
                proj.active_state.insert(s, fallback.clone());
                proj_changed = true;
                warnings.push(format!(
                    "active_state[{}] stepped back from abandoned '{state_id}' to {}",
                    s.as_str(),
                    fallback.as_deref().unwrap_or("none")
                ));
            }
            if proj_changed {
                self.write_project_unlocked(&proj)?;
            }
        }

        self.append_journal_unlocked(&JournalEvent::new(
            "state_abandoned",
            actor,
            side,
            Some(state_id.to_string()),
            format!("marked {state_id} abandoned"),
        ))?;

        let st_rel = format!("states/{state_id}.yaml");
        let commit = auto_commit_project_paths(
            &self.root,
            &self.slug,
            &format!("abandon {state_id}"),
            actor,
            &[st_rel.as_str(), "project.yaml", "journal.yaml"],
        );
        if let Some(w) = &commit.warning {
            warnings.push(w.clone());
        }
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

        // Read once to avoid TOCTOU between hash and copy (B-28).
        let bytes = std::fs::read(src_path)
            .map_err(|e| format!("failed to read '{}': {e}", src_path.display()))?;
        if crate::xover::provenance::is_git_lfs_pointer_bytes(&bytes) {
            return Err(format!(
                "refusing to store '{}': file is a Git LFS pointer (binary object not downloaded): run `git lfs install && git lfs pull`",
                src_path.display()
            ));
        }
        let sha = sha256_bytes(&bytes);
        let orig_name = sanitize_basename(src_path);
        let ext = src_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .filter(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or_else(|| "bin".to_string());
        let rel_path = format!("raw/{sha}.{ext}");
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
        Ok((sha, rel_path, orig_name, warnings))
    }

    /// Store raw bytes directly into `raw/<sha256>.<ext>` (deduplicated, B-27).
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
        let mut clean_ext: String = ext
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        if clean_ext.is_empty() {
            clean_ext = "bin".to_string();
        }
        let rel_path = format!("raw/{sha}.{clean_ext}");
        let dst = self.root.join(&rel_path);
        let need_write = if dst.exists() {
            std::fs::metadata(&dst)
                .map(|m| m.len() != bytes.len() as u64)
                .unwrap_or(true)
        } else {
            true
        };
        if need_write {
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
        if let Some(ref sid) = state_id {
            validate_xo_id(sid)?;
        }
        if let Some(ref mid) = measurement_id {
            validate_xo_id(mid)?;
        }
        let _lock = ProjectLock::acquire(&self.root)?;
        // F2-9: Validate referenced state and measurement IDs actually exist in this project.
        if let Some(ref sid) = state_id
            && !self
                .root
                .join("states")
                .join(format!("{sid}.yaml"))
                .is_file()
        {
            return Err(format!("note references unknown state '{sid}'"));
        }
        if let Some(ref mid) = measurement_id
            && !self
                .root
                .join("measurements")
                .join(mid)
                .join("meta.yaml")
                .is_file()
        {
            return Err(format!("note references unknown measurement '{mid}'"));
        }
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
        let yaml = serde_yaml::to_string(&entry).map_err(|e| format!("serialize note: {e}"))?;
        atomic_write_str(&self.root.join("notes").join(format!("{id}.yaml")), &yaml)?;
        self.append_journal_unlocked(&JournalEvent::new(
            "note_added",
            actor,
            side,
            Some(id.clone()),
            format!("added note {id}"),
        ))?;

        let note_rel = format!("notes/{id}.yaml");
        let commit = auto_commit_project_paths(
            &self.root,
            &self.slug,
            &format!("note {id}"),
            actor,
            &[note_rel.as_str(), "ids.yaml", "journal.yaml"],
        );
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
        if let Some(ref sid) = state_id {
            validate_xo_id(sid)?;
        }
        if let Some(ref mid) = measurement_id {
            validate_xo_id(mid)?;
        }
        if let Some(reason) = forbidden_attachment_reason(src_path) {
            return Err(format!(
                "refusing to attach '{}': {reason} (F-2 public-repo safety guard)",
                sanitize_basename(src_path)
            ));
        }

        let _lock = ProjectLock::acquire(&self.root)?;
        // F2-9: Validate referenced state and measurement IDs actually exist in this project.
        if let Some(ref sid) = state_id
            && !self
                .root
                .join("states")
                .join(format!("{sid}.yaml"))
                .is_file()
        {
            return Err(format!("attachment references unknown state '{sid}'"));
        }
        if let Some(ref mid) = measurement_id
            && !self
                .root
                .join("measurements")
                .join(mid)
                .join("meta.yaml")
                .is_file()
        {
            return Err(format!("attachment references unknown measurement '{mid}'"));
        }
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

        let commit = auto_commit_project_paths(
            &self.root,
            &self.slug,
            &format!("attach {id} ({})", rec.original_filename),
            actor,
            &[
                "attachments/attachments.yaml",
                rec.rel_path.as_str(),
                "ids.yaml",
                "journal.yaml",
            ],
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

    /// Inspect `journal.yaml`, returning `(events, skipped_tail, torn_truncate_offset)`.
    ///
    /// Rules (B-4, B2-1, B2-2, B3-2):
    /// - Trailing partial document separators (`\n-` or `\n--`) left by a crash after a complete
    ///   event are stripped without discarding the preceding complete document.
    /// - Valid YAML documents that fail `JournalEvent` deserialization (e.g., future `roomfir`
    ///   versions adding new actor/side variants) are preserved verbatim and NEVER treated as torn.
    /// - Only a trailing YAML syntax error at EOF is classified as torn; interior syntax errors
    ///   fail closed.
    fn inspect_journal_raw(&self) -> Result<(Vec<JournalEvent>, usize, Option<usize>), String> {
        let p = self.root.join("journal.yaml");
        if !p.is_file() {
            return Ok((Vec::new(), 0, None));
        }
        let text = std::fs::read_to_string(&p).map_err(|e| format!("read journal.yaml: {e}"))?;

        // B3-2(1): Detect a trailing partial separator (`\n-` or `\n--` at EOF) before parsing
        // so it cannot corrupt the preceding complete document.
        let mut parse_end = text.len();
        let mut skipped_tail = 0usize;
        let mut torn_truncate_offset: Option<usize> = None;
        if let Some(last_nl) = text.rfind('\n') {
            let tail_line = text[last_nl + 1..].trim_end_matches(['\r', ' ', '\t']);
            if tail_line == "-" || tail_line == "--" {
                parse_end = last_nl + 1;
                skipped_tail = 1;
                torn_truncate_offset = Some(parse_end);
            }
        } else {
            let only = text.trim_end_matches(['\r', ' ', '\t']);
            if only == "-" || only == "--" {
                return Ok((Vec::new(), 1, Some(0)));
            }
        }

        let parse_slice = &text[..parse_end];
        let mut events = Vec::new();
        let mut doc_idx = 0usize;

        for doc in serde_yaml::Deserializer::from_str(parse_slice) {
            doc_idx += 1;
            match serde_yaml::Value::deserialize(doc) {
                Ok(val) => {
                    if val.is_null() {
                        continue;
                    }
                    // B3-2(2): Valid YAML from a newer roomfir schema is NOT a torn write; skip
                    // for typed decoding while preserving it verbatim on disk.
                    if let Ok(ev) = serde_yaml::from_value::<JournalEvent>(val) {
                        events.push(ev);
                    }
                }
                Err(e) => {
                    let err_offset = e.location().map(|l| l.index()).unwrap_or(parse_slice.len());
                    let tail = parse_slice.get(err_offset..).unwrap_or("");
                    let has_following_doc = tail
                        .lines()
                        .skip(1)
                        .any(|line| line == "---" || line == "---\r");
                    if has_following_doc {
                        return Err(format!("parse journal document {doc_idx}: {e}"));
                    }
                    // Compute byte offset of the document separator starting this torn tail so
                    // repair can truncate byte-for-byte without re-serializing earlier events.
                    let cut = find_last_doc_separator_before(parse_slice, err_offset);
                    torn_truncate_offset = Some(cut);
                    skipped_tail += 1;
                    break;
                }
            }
        }
        Ok((events, skipped_tail, torn_truncate_offset))
    }

    /// Read append-only multi-document YAML entries from `journal.yaml`, tolerating a torn
    /// trailing partial document left by a mid-write crash (B-4, B2-1, B2-2, B3-2).
    /// Returns `(events, skipped_tail)`.
    pub fn read_journal_tolerant(&self) -> Result<(Vec<JournalEvent>, usize), String> {
        let (events, skipped_tail, _) = self.inspect_journal_raw()?;
        Ok((events, skipped_tail))
    }

    /// Read all valid append-only multi-document YAML entries from `journal.yaml` (§3.4, B-4).
    pub fn read_journal(&self) -> Result<Vec<JournalEvent>, String> {
        self.read_journal_tolerant().map(|(evs, _)| evs)
    }

    fn read_id_hwm_map(&self) -> Result<BTreeMap<String, u32>, String> {
        let p = self.root.join("ids.yaml");
        if !p.is_file() {
            return Ok(BTreeMap::new());
        }
        let text = std::fs::read_to_string(&p).map_err(|e| format!("read ids.yaml: {e}"))?;
        serde_yaml::from_str(&text).map_err(|e| format!("parse ids.yaml: {e}"))
    }

    pub(crate) fn write_id_hwm_unlocked(&self, prefix: char, num: u32) -> Result<(), String> {
        let mut map = self.read_id_hwm_map()?;
        let key = prefix.to_string();
        let entry = map.entry(key).or_insert(0);
        if num > *entry {
            *entry = num;
            let yaml =
                serde_yaml::to_string(&map).map_err(|e| format!("serialize ids.yaml: {e}"))?;
            atomic_write_str(&self.root.join("ids.yaml"), &yaml)?;
        }
        Ok(())
    }

    /// Allocate the next monotonic ID (`S0001`, `M0001`, `C0001`, `P001`, `N0001`, `A0001`),
    /// scanning the atomic high-water mark (`ids.yaml`), target folder, AND `journal.yaml`
    /// (failing closed on interior corruption) so IDs never regress even after file deletion
    /// plus a torn journal tail (§3.4, B-4).
    pub(crate) fn allocate_id_unlocked(
        &self,
        subdir: &str,
        prefix: char,
        width: usize,
    ) -> Result<String, String> {
        let mut max_num: u32 = 0;

        // 1. Atomic high-water mark persisted in `ids.yaml` (fail-closed on corruption, B-4)
        let hwm = self.read_id_hwm_map()?;
        if let Some(&n) = hwm.get(&prefix.to_string()) {
            max_num = max_num.max(n);
        }

        // 2. Existing files/folders in target subdir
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

        // 3. Also scan attachments.yaml for A-ids if allocating attachments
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

        // 4. Scan journal.yaml (tolerant of a torn trailing doc, fail-closed on interior errors, B-4)
        let (events, _) = self.read_journal_tolerant()?;
        for ev in events {
            if let Some(oid) = ev.object_id
                && let Some(n) = parse_prefixed_id(&oid, prefix)
            {
                max_num = max_num.max(n);
            }
        }

        let next = max_num + 1;
        self.write_id_hwm_unlocked(prefix, next)?;
        Ok(format!("{prefix}{next:0width$}"))
    }

    pub(crate) fn write_project_unlocked(&self, project: &XoProject) -> Result<(), String> {
        let yaml =
            serde_yaml::to_string(project).map_err(|e| format!("serialize project.yaml: {e}"))?;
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

    /// Repair a torn trailing YAML syntax fragment in `journal.yaml` by truncating byte-for-byte
    /// at the last document boundary (never re-serializing or stripping unknown fields from
    /// earlier documents, B2-2, B3-2, B3-9).
    fn repair_torn_journal_tail_unlocked(&self) -> Result<bool, String> {
        let (_, skipped, truncate_at) = self.inspect_journal_raw()?;
        let Some(cut) = truncate_at else {
            return Ok(false);
        };
        if skipped == 0 {
            return Ok(false);
        }
        let p = self.root.join("journal.yaml");
        let text = std::fs::read_to_string(&p)
            .map_err(|e| format!("read journal.yaml for repair: {e}"))?;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // B3-9: archive torn backup outside the project git repo so auto-commit never commits it.
        let backup =
            std::env::temp_dir().join(format!("roomfir_{}_journal_torn_{ts}.yaml", self.slug));
        let _ = std::fs::copy(&p, &backup);

        let safe_cut = cut.min(text.len());
        let truncated = &text[..safe_cut];
        atomic_write_str(&p, truncated)?;
        Ok(true)
    }

    pub(crate) fn append_journal_unlocked(&self, event: &JournalEvent) -> Result<(), String> {
        // B2-2: truncate/archive any torn trailing document before appending so it cannot become
        // an interior parse failure on the next allocation.
        self.repair_torn_journal_tail_unlocked()?;

        let yaml =
            serde_yaml::to_string(event).map_err(|e| format!("serialize journal event: {e}"))?;
        let p = self.root.join("journal.yaml");
        let needs_leading_nl = p.metadata().map(|m| m.len() > 0).unwrap_or(false);
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .map_err(|e| format!("open journal.yaml: {e}"))?;
        let body = yaml.replace("\r\n", "\n");
        let chunk = if needs_leading_nl {
            format!("\n---\n{body}")
        } else {
            format!("---\n{body}")
        };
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
    let norm = resolved
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();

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

/// Find the byte offset of the last YAML document separator (`---` on its own line) at or before
/// `err_offset`, so torn-tail repair truncates strictly at the trailing document boundary (B3-2).
fn find_last_doc_separator_before(text: &str, err_offset: usize) -> usize {
    let limit = err_offset.min(text.len());
    let mut last_sep = 0usize;
    let mut pos = 0usize;
    for line in text[..limit].split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == "---" {
            last_sep = pos;
        }
        pos += line.len();
    }
    // Strip a blank newline immediately before the separator if present
    last_sep
}
