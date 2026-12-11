// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Projects repository management, Windows/cross-platform root resolution (D8),
//! git CLI auto-commit/sync with timeouts, Git LFS guards, and pre-push public-repo
//! hygiene scanning (§3.1, §3.2, §3.5, §3.6).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::xover::provenance::{
    HygieneFinding, ROOMFIR_GIT_SHA, ROOMFIR_VERSION, scan_text_for_hygiene_leaks,
};
use crate::xover::schema::AuthorKind;

/// Schema version for `roomfir-projects.yaml`.
pub const XO_REPO_SCHEMA: &str = "roomfir.xo_repo/1";

/// Files above this size (50 MB) are never committed without Git LFS (§3.2).
pub const MAX_NON_LFS_BYTES: u64 = 50 * 1024 * 1024;

/// Default timeout for any git subprocess call (§3.2, §3.5).
pub const GIT_TIMEOUT_SECS: u64 = 30;

/// Git LFS enforcement policy for a projects repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LfsPolicy {
    Required,
    Preferred,
    Off,
}

impl Default for LfsPolicy {
    fn default() -> Self {
        Self::Required
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoGitConfig {
    #[serde(default = "default_true")]
    pub auto_commit: bool,
    #[serde(default)]
    pub auto_push: bool,
    #[serde(default)]
    pub lfs: LfsPolicy,
}

fn default_true() -> bool {
    true
}

impl Default for RepoGitConfig {
    fn default() -> Self {
        Self {
            auto_commit: true,
            auto_push: false,
            lfs: LfsPolicy::Required,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RepoDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_vrms: Option<f64>,
}

/// Top-level `roomfir-projects.yaml` marker file (§3.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct XoRepoConfig {
    pub schema: String,
    #[serde(default)]
    pub git: RepoGitConfig,
    #[serde(default)]
    pub defaults: RepoDefaults,
}

impl Default for XoRepoConfig {
    fn default() -> Self {
        Self {
            schema: XO_REPO_SCHEMA.to_string(),
            git: RepoGitConfig::default(),
            defaults: RepoDefaults {
                mic: None,
                drive_vrms: Some(2.83),
            },
        }
    }
}

/// Which precedence rule resolved the projects repo root (§3.1, D8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootSource {
    ExplicitArg,
    ServerFlag,
    EnvVar,
    TomlConfig,
    WindowsDefault,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedXoRoot {
    pub path: PathBuf,
    pub source: RootSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_folder_warning: Option<String>,
}

/// Resolve the projects repo root using §3.1 precedence (D8):
/// 1. `explicit_root` (`xo_root` argument)
/// 2. `server_root` (`--xo-root` launch flag)
/// 3. `ROOMFIR_XO_ROOT` environment variable
/// 4. `config_root` (`[xo] projects_root` in TOML config)
/// 5. Windows only: `%USERPROFILE%\speaker-projects`
pub fn resolve_xo_root(
    explicit_root: Option<&Path>,
    server_root: Option<&Path>,
    config_root: Option<&Path>,
) -> Result<ResolvedXoRoot, String> {
    let (path, source) = if let Some(p) = explicit_root {
        (p.to_path_buf(), RootSource::ExplicitArg)
    } else if let Some(p) = server_root {
        (p.to_path_buf(), RootSource::ServerFlag)
    } else if let Ok(env_val) = std::env::var("ROOMFIR_XO_ROOT")
        && !env_val.trim().is_empty()
    {
        (PathBuf::from(env_val.trim()), RootSource::EnvVar)
    } else if let Some(p) = config_root {
        (p.to_path_buf(), RootSource::TomlConfig)
    } else {
        #[cfg(windows)]
        {
            let home = std::env::var("USERPROFILE").map_err(|_| {
                "projects root not set and USERPROFILE is unavailable: pass xo_root or start the server with --xo-root".to_string()
            })?;
            (
                PathBuf::from(home).join("speaker-projects"),
                RootSource::WindowsDefault,
            )
        }
        #[cfg(not(windows))]
        {
            return Err(
                "projects root not set: pass xo_root or start the server with --xo-root"
                    .to_string(),
            );
        }
    };

    let synced_folder_warning = detect_synced_folder_warning(&path);
    Ok(ResolvedXoRoot {
        path,
        source,
        synced_folder_warning,
    })
}

/// Warn if a path sits inside a cloud-synced folder (OneDrive, Dropbox, Google Drive) (§3.5).
pub fn detect_synced_folder_warning(path: &Path) -> Option<String> {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    for provider in ["onedrive", "dropbox", "google drive", "iclouddrive"] {
        if lower.contains(provider) {
            return Some(format!(
                "projects root appears to be inside a cloud-synced folder ('{provider}'); file locking and partial sync can corrupt git repositories (§3.5)"
            ));
        }
    }
    None
}

/// Guard: refuse to create a crossover project or projects repo inside the `roomfir` code repo (§3.1).
pub fn guard_not_inside_roomfir_code_repo(target: &Path) -> Result<(), String> {
    let abs = if target.is_absolute() {
        target.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(target)
    };

    for anc in abs.ancestors() {
        let cargo = anc.join("Cargo.toml");
        if cargo.is_file()
            && let Ok(text) = std::fs::read_to_string(&cargo)
            && (text.contains("crates/roomfir-core") || text.contains("name = \"roomfir-core\""))
        {
            return Err(
                "refusing to create a crossover project inside the roomfir code repository (§3.1 / D5); use a separate projects repo outside the code tree".to_string(),
            );
        }
    }
    Ok(())
}

/// Locate the `git` executable (checks PATH, then standard Git for Windows install folders, §3.5).
pub fn find_git_exe() -> Option<PathBuf> {
    if Command::new("git")
        .arg("--version")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        return Some(PathBuf::from("git"));
    }

    #[cfg(windows)]
    {
        for candidate in [
            r"C:\Program Files\Git\cmd\git.exe",
            r"C:\Program Files\Git\bin\git.exe",
            r"C:\Program Files (x86)\Git\cmd\git.exe",
        ] {
            let p = PathBuf::from(candidate);
            if p.is_file() {
                return Some(p);
            }
        }
    }

    None
}

/// Run a `git` command with `GIT_TERMINAL_PROMPT=0` and a hard wall-clock timeout (§3.5).
pub fn run_git_with_timeout(
    cwd: &Path,
    args: &[&str],
    timeout_secs: u64,
) -> Result<(bool, String, String), String> {
    let git = find_git_exe()
        .ok_or_else(|| "git executable not found on PATH or standard Git install paths".to_string())?;

    let mut child = Command::new(&git)
        .current_dir(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn git {:?}: {e}", args))?;

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let out = child
                    .wait_with_output()
                    .map_err(|e| format!("failed to collect git output: {e}"))?;
                return Ok((
                    out.status.success(),
                    String::from_utf8_lossy(&out.stdout).into_owned(),
                    String::from_utf8_lossy(&out.stderr).into_owned(),
                ));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "git {:?} timed out after {timeout_secs}s",
                        args
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(format!("failed waiting on git {:?}: {e}", args)),
        }
    }
}

/// Check whether `git lfs` is installed and usable.
pub fn is_git_lfs_available(cwd: &Path) -> bool {
    run_git_with_timeout(cwd, &["lfs", "version"], 10)
        .map(|(ok, _, _)| ok)
        .unwrap_or(false)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoInitResult {
    pub root: PathBuf,
    pub git_initialized: bool,
    pub lfs_available: bool,
    pub warnings: Vec<String>,
}

const DEFAULT_GITATTRIBUTES: &str = "\
# roomfir projects repo line endings and Git LFS rules (§3.2, §3.5)
* text=auto
*.yaml text eol=lf
*.yml text eol=lf
*.csv text eol=lf
*.md text eol=lf
*.txt text eol=lf
*.frd text eol=lf
*.zma text eol=lf

*.mdat filter=lfs diff=lfs merge=lfs -text binary
*.wav filter=lfs diff=lfs merge=lfs -text binary
*.pdf filter=lfs diff=lfs merge=lfs -text
*.jpg filter=lfs diff=lfs merge=lfs -text
*.jpeg filter=lfs diff=lfs merge=lfs -text
*.png filter=lfs diff=lfs merge=lfs -text
*.heic filter=lfs diff=lfs merge=lfs -text
*.zip filter=lfs diff=lfs merge=lfs -text
";

const DEFAULT_GITIGNORE: &str = "\
# roomfir transient files (§3.1)
*.tmp
.lock
**/.lock
";

/// Initialize (or adopt) a dedicated crossover projects git repository (§3.1–3.2).
pub fn init_projects_repo(
    root: &Path,
    config: Option<XoRepoConfig>,
) -> Result<RepoInitResult, String> {
    guard_not_inside_roomfir_code_repo(root)?;
    std::fs::create_dir_all(root)
        .map_err(|e| format!("failed to create repo dir '{}': {e}", root.display()))?;

    let mut warnings = Vec::new();
    if let Some(w) = detect_synced_folder_warning(root) {
        warnings.push(w);
    }

    // Shared library layout
    for sub in ["library/mics", "library/drivers", "library/parts"] {
        std::fs::create_dir_all(root.join(sub))
            .map_err(|e| format!("failed to create '{sub}': {e}"))?;
    }
    let inv_path = root.join("library/parts/inventory.yaml");
    if !inv_path.exists() {
        crate::xover::store::atomic_write_str(
            &inv_path,
            "schema: roomfir.xo_inventory/1\nparts: []\n",
        )?;
    }

    let cfg = config.unwrap_or_default();
    let cfg_path = root.join("roomfir-projects.yaml");
    if !cfg_path.exists() {
        let yaml = serde_yaml::to_string(&cfg)
            .map_err(|e| format!("serialize roomfir-projects.yaml: {e}"))?;
        crate::xover::store::atomic_write_str(&cfg_path, &yaml)?;
    }

    let attr_path = root.join(".gitattributes");
    if !attr_path.exists() {
        crate::xover::store::atomic_write_str(&attr_path, DEFAULT_GITATTRIBUTES)?;
    }

    let ign_path = root.join(".gitignore");
    if !ign_path.exists() {
        crate::xover::store::atomic_write_str(&ign_path, DEFAULT_GITIGNORE)?;
    }

    let readme_path = root.join("README.md");
    if !readme_path.exists() {
        crate::xover::store::atomic_write_str(
            &readme_path,
            "# Speaker Crossover Projects\n\nManaged by `roomfir` (`roomfir.xo_repo/1`).\n",
        )?;
    }

    let mut git_initialized = root.join(".git").exists();
    if !git_initialized {
        match run_git_with_timeout(root, &["init"], GIT_TIMEOUT_SECS) {
            Ok((true, _, _)) => git_initialized = true,
            Ok((false, _, err)) => warnings.push(format!("git init failed: {}", err.trim())),
            Err(e) => warnings.push(format!("git init unavailable: {e}")),
        }
    }

    let lfs_available = is_git_lfs_available(root);
    if cfg.git.lfs == LfsPolicy::Required && !lfs_available {
        warnings.push(
            "git-lfs is not installed while lfs policy is 'required'; adding binary measurements/attachments will be blocked until git-lfs is installed or lfs is set to 'preferred'/'off'".to_string(),
        );
    }

    Ok(RepoInitResult {
        root: root.to_path_buf(),
        git_initialized,
        lfs_available,
        warnings,
    })
}

/// Find the enclosing projects repo root (`roomfir-projects.yaml`) for a project directory.
pub fn find_projects_repo_root(project_dir: &Path) -> Option<PathBuf> {
    for anc in project_dir.ancestors() {
        if anc.join("roomfir-projects.yaml").is_file() {
            return Some(anc.to_path_buf());
        }
    }
    None
}

/// Load `roomfir-projects.yaml` from a repo root.
pub fn load_repo_config(repo_root: &Path) -> Result<XoRepoConfig, String> {
    let p = repo_root.join("roomfir-projects.yaml");
    let text = std::fs::read_to_string(&p)
        .map_err(|e| format!("failed to read '{}': {e}", p.display()))?;
    serde_yaml::from_str(&text)
        .map_err(|e| format!("failed to parse '{}': {e}", p.display()))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitCommitOutcome {
    pub committed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Validate Git LFS policy before storing a binary file in `raw/` or `attachments/` (§3.2).
pub fn check_binary_lfs_policy(repo_root: &Path, byte_len: u64) -> Result<Option<String>, String> {
    let cfg = match load_repo_config(repo_root) {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };
    let lfs_ok = is_git_lfs_available(repo_root);
    if byte_len > MAX_NON_LFS_BYTES && (!lfs_ok || cfg.git.lfs == LfsPolicy::Off) {
        return Err(format!(
            "binary file is {:.1} MB (> 50 MB limit) and Git LFS is unavailable/disabled; refusing to commit oversized binary without LFS (§3.2)",
            byte_len as f64 / (1024.0 * 1024.0)
        ));
    }
    match cfg.git.lfs {
        LfsPolicy::Required if !lfs_ok => Err(
            "projects repo requires Git LFS (lfs: required) but git-lfs was not found (§3.2)"
                .to_string(),
        ),
        LfsPolicy::Preferred if !lfs_ok => Ok(Some(
            "git-lfs is not installed (lfs: preferred); binary stored without LFS".to_string(),
        )),
        _ => Ok(None),
    }
}

/// Auto-commit changes scoped strictly to one project folder with standard trailers (§3.2).
/// Never fails the caller on git errors (files are already persisted atomically); returns warnings.
pub fn auto_commit_project(
    project_dir: &Path,
    project_slug: &str,
    subject_detail: &str,
    actor: AuthorKind,
) -> GitCommitOutcome {
    let Some(repo_root) = find_projects_repo_root(project_dir) else {
        return GitCommitOutcome::default();
    };
    if !repo_root.join(".git").exists() {
        return GitCommitOutcome::default();
    }
    let Ok(cfg) = load_repo_config(&repo_root) else {
        return GitCommitOutcome::default();
    };
    if !cfg.git.auto_commit {
        return GitCommitOutcome::default();
    }

    let rel_project = match project_dir.strip_prefix(&repo_root) {
        Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
        Err(_) => return GitCommitOutcome::default(),
    };

    // Stage only this project's folder (and top-level repo marker files if newly created)
    if let Err(e) = run_git_with_timeout(&repo_root, &["add", "--", &rel_project], GIT_TIMEOUT_SECS)
    {
        return GitCommitOutcome {
            committed: false,
            commit_sha: None,
            warning: Some(format!("git add failed (files saved safely): {e}")),
        };
    }

    // Check if there are staged changes
    match run_git_with_timeout(&repo_root, &["diff", "--cached", "--quiet"], GIT_TIMEOUT_SECS) {
        Ok((true, _, _)) => return GitCommitOutcome::default(), // nothing staged
        Ok((false, _, _)) => {}                                // has staged diff
        Err(e) => {
            return GitCommitOutcome {
                committed: false,
                commit_sha: None,
                warning: Some(format!("git diff --cached failed: {e}")),
            };
        }
    }

    let actor_str = match actor {
        AuthorKind::Mcp => "mcp",
        AuthorKind::Cli => "cli",
        AuthorKind::Human => "human",
    };
    let message = format!(
        "xo({project_slug}): {subject_detail}\n\nRoomfir-Version: {ROOMFIR_VERSION}\nRoomfir-Commit: {ROOMFIR_GIT_SHA}\nActor: {actor_str}"
    );

    // Use fallback git identity only if repo/global user.name is unset so temp test repos work
    let commit_res = run_git_with_timeout(
        &repo_root,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            &message,
            "--",
            &rel_project,
        ],
        GIT_TIMEOUT_SECS,
    );

    match commit_res {
        Ok((true, _, _)) => {
            let sha = run_git_with_timeout(
                &repo_root,
                &["rev-parse", "--short=12", "HEAD"],
                GIT_TIMEOUT_SECS,
            )
            .ok()
            .and_then(|(ok, out, _)| if ok { Some(out.trim().to_string()) } else { None });
            GitCommitOutcome {
                committed: true,
                commit_sha: sha,
                warning: None,
            }
        }
        Ok((false, out, err)) => GitCommitOutcome {
            committed: false,
            commit_sha: None,
            warning: Some(format!(
                "git commit failed (files saved safely): {} {}",
                out.trim(),
                err.trim()
            )),
        },
        Err(e) => GitCommitOutcome {
            committed: false,
            commit_sha: None,
            warning: Some(format!("git commit error (files saved safely): {e}")),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSyncResult {
    pub scanned_files: usize,
    pub hygiene_findings: Vec<HygieneFinding>,
    pub pulled: bool,
    pub pushed: bool,
    pub summary: String,
}

/// Pre-push public-repo hygiene scan + optional `pull --rebase` and `push` (§3.2, §3.6).
pub fn sync_projects_repo(repo_root: &Path, dry_run: bool) -> Result<RepoSyncResult, String> {
    if !repo_root.join(".git").exists() {
        return Err(format!(
            "'{}' is not a git repository (run `roomfir xo repo-init` first)",
            repo_root.display()
        ));
    }

    // Scan tracked text files (YAML, CSV, MD, TXT) in the repo for hygiene leaks (§3.6)
    let (ok, tracked_stdout, stderr) =
        run_git_with_timeout(repo_root, &["ls-files"], GIT_TIMEOUT_SECS)?;
    if !ok {
        return Err(format!("git ls-files failed: {}", stderr.trim()));
    }

    let mut findings = Vec::new();
    let mut scanned = 0usize;
    for rel in tracked_stdout.lines().map(str::trim).filter(|s| !s.is_empty()) {
        let lower = rel.to_ascii_lowercase();
        let is_text = lower.ends_with(".yaml")
            || lower.ends_with(".yml")
            || lower.ends_with(".csv")
            || lower.ends_with(".md")
            || lower.ends_with(".txt")
            || lower.ends_with(".json");
        if !is_text {
            continue;
        }
        let full = repo_root.join(rel);
        if let Ok(content) = std::fs::read_to_string(&full) {
            scanned += 1;
            findings.extend(scan_text_for_hygiene_leaks(rel, &content));
        }
    }

    // Also scan commit messages pending push (or all commits if no upstream configured)
    let log_args: Vec<&str> = match run_git_with_timeout(
        repo_root,
        &["rev-parse", "--abbrev-ref", "@{u}"],
        GIT_TIMEOUT_SECS,
    ) {
        Ok((true, _, _)) => vec!["log", "@{u}..HEAD", "--format=%H %B"],
        _ => vec!["log", "--format=%H %B"],
    };
    if let Ok((true, log_out, _)) = run_git_with_timeout(repo_root, &log_args, GIT_TIMEOUT_SECS) {
        findings.extend(scan_text_for_hygiene_leaks("git-commit-log", &log_out));
    }

    if !findings.is_empty() {
        return Ok(RepoSyncResult {
            scanned_files: scanned,
            hygiene_findings: findings,
            pulled: false,
            pushed: false,
            summary: "refused to push: public-repo hygiene scan found sensitive or machine-specific data (§3.6)".to_string(),
        });
    }

    if dry_run {
        return Ok(RepoSyncResult {
            scanned_files: scanned,
            hygiene_findings: Vec::new(),
            pulled: false,
            pushed: false,
            summary: format!("hygiene scan clean ({scanned} file(s) scanned); dry-run skipped push"),
        });
    }

    // Pull --rebase (if upstream exists) then push
    let mut pulled = false;
    if let Ok((true, _, _)) =
        run_git_with_timeout(repo_root, &["rev-parse", "--abbrev-ref", "@{u}"], GIT_TIMEOUT_SECS)
    {
        let (ok_pull, _, err_pull) =
            run_git_with_timeout(repo_root, &["pull", "--rebase"], GIT_TIMEOUT_SECS)?;
        if !ok_pull {
            return Err(format!("git pull --rebase failed: {}", err_pull.trim()));
        }
        pulled = true;
    }

    let (ok_push, _, err_push) = run_git_with_timeout(repo_root, &["push"], GIT_TIMEOUT_SECS)?;
    if !ok_push {
        return Err(format!("git push failed: {}", err_push.trim()));
    }

    Ok(RepoSyncResult {
        scanned_files: scanned,
        hygiene_findings: Vec::new(),
        pulled,
        pushed: true,
        summary: format!("hygiene scan clean ({scanned} file(s)); synced with remote"),
    })
}
