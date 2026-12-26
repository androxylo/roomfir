// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Projects repository management, Windows/cross-platform root resolution (D8),
//! git CLI auto-commit/sync with timeouts, Git LFS guards, and pre-push public-repo
//! hygiene scanning (§3.1, §3.2, §3.5, §3.6).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::xover::provenance::{
    HygieneFinding, ROOMFIR_GIT_SHA, ROOMFIR_VERSION, scan_file_for_hygiene_leaks,
    scan_text_for_hygiene_leaks,
};
use crate::xover::schema::AuthorKind;

/// Schema version for `roomfir-projects.yaml`.
pub const XO_REPO_SCHEMA: &str = "roomfir.xo_repo/1";

/// Files above this size (50 MB) are never committed without Git LFS (§3.2).
pub const MAX_NON_LFS_BYTES: u64 = 50 * 1024 * 1024;

/// Default timeout for local git subprocess calls (§3.2, §3.5).
pub const GIT_TIMEOUT_SECS: u64 = 30;

/// Longer timeout for network git operations (`pull --rebase`, `push`) (B-14).
pub const GIT_NETWORK_TIMEOUT_SECS: u64 = 300;

/// Git LFS enforcement policy for a projects repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LfsPolicy {
    Required,
    #[default]
    Preferred,
    Off,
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
            lfs: LfsPolicy::Preferred,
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
            let home = std::env::var("HOME").map_err(|_| {
                "projects root not set and HOME is unavailable: pass xo_root or start the server with --xo-root"
                    .to_string()
            })?;
            (
                PathBuf::from(home).join("speaker-projects"),
                RootSource::WindowsDefault,
            )
        }
    };

    let synced_folder_warning = detect_synced_folder_warning(&path);
    Ok(ResolvedXoRoot {
        path,
        source,
        synced_folder_warning,
    })
}

/// Warn if a path sits inside a cloud-synced folder (OneDrive, Dropbox, Google Drive, iCloud) (§3.5, B-34).
pub fn detect_synced_folder_warning(path: &Path) -> Option<String> {
    let lower = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    for provider in [
        "onedrive",
        "dropbox",
        "google drive",
        "my drive",
        "iclouddrive",
        "icloud drive",
        "mobile documents/com~apple~clouddocs",
    ] {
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

static GIT_EXE_CACHE: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Locate the `git` executable (cached via `OnceLock`; checks PATH then Git for Windows, §3.5, B-32).
pub fn find_git_exe() -> Option<PathBuf> {
    GIT_EXE_CACHE
        .get_or_init(|| {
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
        })
        .clone()
}

/// Run a `git` command non-interactively with concurrent stdout/stderr draining, process-tree
/// termination on timeout, and neutralized repo hooks (§3.5, B-1/F-1, B-14, F-21, B2-6, B2-10, F2-3).
pub fn run_git_with_timeout(
    cwd: &Path,
    args: &[&str],
    timeout_secs: u64,
) -> Result<(bool, String, String), String> {
    run_git_inner(cwd, args, timeout_secs, true)
}

fn run_git_inner(
    cwd: &Path,
    args: &[&str],
    timeout_secs: u64,
    disable_hooks: bool,
) -> Result<(bool, String, String), String> {
    let git = find_git_exe().ok_or_else(|| {
        "git executable not found on PATH or standard Git install paths".to_string()
    })?;

    let mut cmd = Command::new(&git);
    cmd.current_dir(cwd).args([
        "--no-pager",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "protocol.file.allow=never",
        "-c",
        "commit.gpgsign=false",
        "-c",
        "tag.gpgsign=false",
        "-c",
        "core.pager=cat",
        "-c",
        "core.editor=true",
    ]);
    if disable_hooks {
        // Point core.hooksPath to OS null device (never empty string `""`, which causes git-lfs
        // to drop hook scripts in repo root). LFS uploads run explicitly via `git lfs push`
        // during sync so arbitrary repo hooks never execute (F2-3, B2-4).
        #[cfg(windows)]
        cmd.args(["-c", "core.hooksPath=NUL"]);
        #[cfg(not(windows))]
        cmd.args(["-c", "core.hooksPath=/dev/null"]);
    }
    cmd.args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_PAGER", "cat")
        .env("GIT_EDITOR", "true")
        // B2-10: do NOT set GIT_ASKPASS=echo (sends prompt text as bogus credentials) and do NOT
        // clobber user's core.sshCommand/GIT_SSH_COMMAND (breaks Windows OpenSSH / ssh-agent).
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn git {:?}: {e}", args))?;

    // Drain stdout and stderr concurrently on dedicated threads via channels so timeout never
    // hangs waiting for an orphaned grandchild holding pipe descriptors open (B-1/F-1, B2-6).
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = stdout_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        let _ = out_tx.send(buf);
    });
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = stderr_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        let _ = err_tx.send(buf);
    });

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_process_tree(&mut child);
                    return Err(format!("git {:?} timed out after {timeout_secs}s", args));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                kill_process_tree(&mut child);
                return Err(format!("failed waiting on git {:?}: {e}", args));
            }
        }
    };

    let stdout_bytes = out_rx
        .recv_timeout(Duration::from_millis(500))
        .map_err(|_| {
            format!(
                "git {:?} exited but stdout pipe remained open (fail-closed, B3-6)",
                args
            )
        })?;
    let stderr_bytes = err_rx
        .recv_timeout(Duration::from_millis(500))
        .map_err(|_| {
            format!(
                "git {:?} exited but stderr pipe remained open (fail-closed, B3-6)",
                args
            )
        })?;
    Ok((
        status.success(),
        String::from_utf8_lossy(&stdout_bytes).into_owned(),
        String::from_utf8_lossy(&stderr_bytes).into_owned(),
    ))
}

fn kill_process_tree(child: &mut std::process::Child) {
    let pid = child.id();
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-KILL", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Inspect repository-local and worktree git config (including `include.path` / `includeIf.*`)
/// and refuse repos carrying arbitrary external filter/diff/merge drivers, protocol/remote pack
/// overrides, or command hooks (F2-3, B3-1, A3-3, B3-7).
pub fn check_safe_local_git_config(repo_root: &Path) -> Result<(), String> {
    check_safe_local_git_config_for(repo_root, true)
}

fn is_canonical_lfs_config(key_lower: &str, val: &str) -> bool {
    let v = val.trim();
    match key_lower {
        "filter.lfs.clean" => v == "git-lfs clean -- %f",
        "filter.lfs.smudge" => v == "git-lfs smudge -- %f",
        "filter.lfs.process" => v == "git-lfs filter-process",
        "filter.lfs.required" => v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("false"),
        _ => false,
    }
}

fn is_safe_http_url(val: &str) -> bool {
    let v = val.trim();
    if v.is_empty() || v.starts_with('-') || v.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = v.to_ascii_lowercase();
    for scheme in ["https://", "http://"] {
        if let Some(rest) = lower.strip_prefix(scheme) {
            return !rest.is_empty() && !rest.starts_with('/');
        }
    }
    false
}

fn is_safe_remote_url(val: &str) -> bool {
    let v = val.trim();
    if v.is_empty() || v.starts_with('-') || v.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = v.to_ascii_lowercase();
    // Block remote helpers (`ext::`, `fd::`, etc.) and local `file:` URLs.
    if lower.contains("::") || lower.starts_with("file:") {
        return false;
    }
    for scheme in ["https://", "http://", "ssh://", "git://"] {
        if let Some(rest) = lower.strip_prefix(scheme) {
            return !rest.is_empty() && !rest.starts_with('/');
        }
    }
    // Reject any other scheme containing `://`.
    if v.contains("://") {
        return false;
    }
    // Allow SCP-style `[user@]host:path` remotes (reject Windows drive letters like `C:\...`,
    // local paths `./...`, `/...`, `\\...`).
    if let Some((host, path)) = v.split_once(':') {
        return host.len() >= 2
            && !host.starts_with('.')
            && !host.starts_with('-')
            && !host.contains('/')
            && !host.contains('\\')
            && !path.is_empty();
    }
    false
}

fn is_allowed_local_git_config_key(key_lower: &str, val: &str) -> bool {
    if key_lower.starts_with("filter.lfs.") {
        return is_canonical_lfs_config(key_lower, val);
    }
    if key_lower.starts_with("lfs.") {
        return match key_lower {
            "lfs.repositoryformatversion"
            | "lfs.fetchinclude"
            | "lfs.fetchexclude"
            | "lfs.concurrenttransfers"
            | "lfs.activitytimeout"
            | "lfs.dialtimeout"
            | "lfs.tlstimeout"
            | "lfs.batch"
            | "lfs.locksverify"
            | "lfs.allowincompletepush"
            | "lfs.basictransfersonly"
            | "lfs.pruneoffsetdays"
            | "lfs.pruneverifyremotealways"
            | "lfs.pruneverifyunreachablealways" => true,
            "lfs.url" | "lfs.pushurl" => is_safe_http_url(val),
            _ => false,
        };
    }
    if key_lower.starts_with("core.") {
        return matches!(
            key_lower,
            "core.repositoryformatversion"
                | "core.filemode"
                | "core.bare"
                | "core.logallrefupdates"
                | "core.symlinks"
                | "core.ignorecase"
                | "core.precomposeunicode"
                | "core.longpaths"
                | "core.autocrlf"
                | "core.safecrlf"
                | "core.eol"
                | "core.quotepath"
                | "core.hidedotfiles"
                | "core.protectntfs"
                | "core.protecthfs"
                | "core.fscache"
                | "core.untrackedcache"
                | "core.preloadindex"
                | "core.compression"
                | "core.editor"
                | "core.pager"
        );
    }
    if matches!(key_lower, "user.name" | "user.email") {
        return true;
    }
    if let Some(rest) = key_lower.strip_prefix("branch.")
        && let Some((_, leaf)) = rest.rsplit_once('.')
    {
        return matches!(
            leaf,
            "remote" | "merge" | "rebase" | "description" | "pushremote" | "vscode-merge-base"
        );
    }
    if let Some(rest) = key_lower.strip_prefix("remote.")
        && let Some((_, leaf)) = rest.rsplit_once('.')
    {
        return match leaf {
            "url" | "pushurl" => is_safe_remote_url(val),
            "fetch" | "mirror" | "tagopt" | "prune" | "prunetags" => true,
            _ => false,
        };
    }
    if key_lower.starts_with("color.") || key_lower.starts_with("advice.") {
        return true;
    }
    matches!(
        key_lower,
        "init.defaultbranch"
            | "push.default"
            | "push.autosetupremote"
            | "push.followtags"
            | "pull.rebase"
            | "pull.ff"
            | "fetch.prune"
            | "fetch.prunetags"
            | "merge.ff"
            | "merge.conflictstyle"
            | "rebase.autostash"
            | "rebase.autosquash"
            | "diff.algorithm"
            | "diff.renames"
            | "diff.colormoved"
            | "status.showuntrackedfiles"
            | "status.short"
            | "status.branch"
            | "pack.threads"
            | "pack.window"
            | "pack.depth"
            | "gc.auto"
            | "gc.autopacklimit"
            | "receive.denynonfastforwards"
            | "receive.denydeletes"
            | "http.postbuffer"
            | "http.lowspeedlimit"
            | "http.lowspeedtime"
            | "http.version"
    )
}

fn check_safe_local_git_config_for(
    repo_root: &Path,
    _check_network_keys: bool,
) -> Result<(), String> {
    // B3-1 / A3-3 / XOV-1: Read config as git actually sees it (with --show-scope and --includes
    // so local, worktree, and included files are ALL inspected), enforce a strict ALLOWLIST,
    // and FAIL CLOSED on git errors.
    let (ok, out, err) = run_git_with_timeout(
        repo_root,
        &["config", "--list", "--show-scope", "--includes"],
        10,
    )?;
    if !ok {
        return Err(format!(
            "refusing git operation in '{}': failed to inspect git config (fail-closed): {}",
            repo_root.display(),
            err.trim()
        ));
    }

    for line in out.lines() {
        // Format: `<scope>\t<key>=<value>`
        let Some((scope, rest)) = line.split_once('\t') else {
            continue;
        };
        if !matches!(scope.trim(), "local" | "worktree") {
            continue;
        }
        let Some((key, val)) = rest.split_once('=') else {
            continue;
        };
        let k = key.trim().to_ascii_lowercase();
        let v = val.trim();
        if v.is_empty() {
            continue;
        }

        if k == "include.path" || k.starts_with("includeif.") {
            return Err(format!(
                "refusing git operation in '{}': repo-local git config uses untrusted include directive '{key}'",
                repo_root.display()
            ));
        }

        if !is_allowed_local_git_config_key(&k, v) {
            let reason =
                if k.starts_with("remote.") && (k.ends_with(".url") || k.ends_with(".pushurl")) {
                    "uses disallowed local, file://, or helper remote URL"
                } else {
                    "is not in the safe repo-local git config allowlist"
                };
            return Err(format!(
                "refusing git operation in '{}': repo-local git config key '{key}' {reason}",
                repo_root.display()
            ));
        }
    }
    Ok(())
}

/// Check whether `git lfs` is installed AND its clean filter is configured (B-10).
pub fn is_git_lfs_available(cwd: &Path) -> bool {
    let bin_ok = run_git_with_timeout(cwd, &["lfs", "version"], 10)
        .map(|(ok, _, _)| ok)
        .unwrap_or(false);
    if !bin_ok {
        return false;
    }
    run_git_with_timeout(cwd, &["config", "--get", "filter.lfs.clean"], 10)
        .map(|(ok, out, _)| ok && !out.trim().is_empty())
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

*.mdat filter=lfs diff=lfs merge=lfs -text
*.wav filter=lfs diff=lfs merge=lfs -text
*.bin filter=lfs diff=lfs merge=lfs -text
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
.lock.reclaim
**/.lock.reclaim
journal.yaml.torn-*
**/journal.yaml.torn-*
";

const REQUIRED_GITIGNORE_LINES: &[&str] = &[
    "*.tmp",
    ".lock",
    "**/.lock",
    ".lock.reclaim",
    "**/.lock.reclaim",
    "journal.yaml.torn-*",
    "**/journal.yaml.torn-*",
];

fn ensure_lines_present(
    path: &Path,
    default_content: &str,
    required_lines: &[&str],
) -> Result<(), String> {
    if !path.exists() {
        return crate::xover::store::atomic_write_str(path, default_content);
    }
    let existing = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
    let existing_lines: std::collections::BTreeSet<&str> =
        existing.lines().map(str::trim).collect();
    let missing: Vec<&str> = required_lines
        .iter()
        .copied()
        .filter(|line| !existing_lines.contains(line))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut updated = existing;
    if !updated.ends_with('\n') && !updated.is_empty() {
        updated.push('\n');
    }
    for line in missing {
        updated.push_str(line);
        updated.push('\n');
    }
    crate::xover::store::atomic_write_str(path, &updated)
}

/// Initialize a dedicated crossover projects git repository (§3.1–3.2).
/// Refuses to adopt an existing non-empty foreign git repository that lacks `roomfir-projects.yaml`
/// so sync guards cannot be bypassed via `xo_repo_init` + `xo_repo_sync` (F2-1).
pub fn init_projects_repo(
    root: &Path,
    config: Option<XoRepoConfig>,
) -> Result<RepoInitResult, String> {
    guard_not_inside_roomfir_code_repo(root)?;
    let cfg_path = root.join("roomfir-projects.yaml");
    if root.join(".git").exists() {
        // B3-1(f): Always inspect existing repo-local/worktree config even for unborn repos!
        check_safe_local_git_config(root)?;
        if !cfg_path.is_file() {
            let has_commits = run_git_with_timeout(root, &["rev-parse", "--verify", "HEAD"], 10)
                .map(|(ok, _, _)| ok)
                .unwrap_or(false);
            if has_commits {
                return Err(format!(
                    "refusing to initialize '{}': directory is an existing non-empty git repository without 'roomfir-projects.yaml'; create a dedicated projects directory instead",
                    root.display()
                ));
            }
        }
    }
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
    if !cfg_path.exists() {
        let yaml = serde_yaml::to_string(&cfg)
            .map_err(|e| format!("serialize roomfir-projects.yaml: {e}"))?;
        crate::xover::store::atomic_write_str(&cfg_path, &yaml)?;
    }

    let attr_path = root.join(".gitattributes");
    ensure_lines_present(
        &attr_path,
        DEFAULT_GITATTRIBUTES,
        &[
            "*.yaml text eol=lf",
            "*.mdat filter=lfs diff=lfs merge=lfs -text",
            "*.wav filter=lfs diff=lfs merge=lfs -text",
            "*.bin filter=lfs diff=lfs merge=lfs -text",
        ],
    )?;

    let ign_path = root.join(".gitignore");
    let has_wildcard_ignore = ign_path.is_file()
        && std::fs::read_to_string(&ign_path)
            .map(|s| s.lines().any(|l| l.trim() == "*"))
            .unwrap_or(false);
    if !has_wildcard_ignore {
        ensure_lines_present(&ign_path, DEFAULT_GITIGNORE, REQUIRED_GITIGNORE_LINES)?;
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
            Err(_) => warnings.push("git not found: history disabled (optional)".to_string()),
        }
    }

    let lfs_available = git_initialized && is_git_lfs_available(root);
    if git_initialized {
        // Enable longpaths for deep measurements/Mxxxx/ paths on Windows (B-30).
        let _ = run_git_with_timeout(
            root,
            &["config", "core.longpaths", "true"],
            GIT_TIMEOUT_SECS,
        );
        // Install local Git LFS hooks when available so manual git pushes upload LFS objects too (B2-4).
        if lfs_available && cfg.git.lfs != LfsPolicy::Off {
            let _ = run_git_inner(
                root,
                &["lfs", "install", "--local"],
                GIT_TIMEOUT_SECS,
                false,
            );
        }
        // Commit top-level repo scaffolding files so .gitattributes/.gitignore/marker/library
        // are tracked from the very first commit (B-9).
        let root_files = [
            "roomfir-projects.yaml",
            ".gitattributes",
            ".gitignore",
            "README.md",
            "library/parts/inventory.yaml",
        ];
        if cfg.git.auto_commit {
            let mut add_args = vec!["add", "--"];
            add_args.extend_from_slice(&root_files);
            if let Ok((true, _, _)) = run_git_with_timeout(root, &add_args, GIT_TIMEOUT_SECS)
                && let Ok((false, _, _)) =
                    run_git_with_timeout(root, &["diff", "--cached", "--quiet"], GIT_TIMEOUT_SECS)
            {
                let msg = format!(
                    "xo(repo): initialize roomfir projects repository\n\nRoomfir-Version: {ROOMFIR_VERSION}\nRoomfir-Commit: {ROOMFIR_GIT_SHA}\nActor: cli"
                );
                let mut commit_args =
                    vec!["-c", "commit.gpgsign=false", "commit", "-m", &msg, "--"];
                commit_args.extend_from_slice(&root_files);
                match run_git_with_timeout(root, &commit_args, GIT_TIMEOUT_SECS) {
                    Ok((true, _, _)) => {}
                    Ok((false, out, err)) => {
                        let combined = format!("{} {}", out.trim(), err.trim());
                        if combined.contains("Author identity unknown")
                            || combined.contains("unable to auto-detect email")
                            || combined.contains("Please tell me who you are")
                        {
                            warnings.push(
                                "initial repo commit skipped because git user.name/user.email are not set; files are staged — run `git config --global user.name \"Your Name\"` and `git config --global user.email \"you@example.com\"`, then `git commit`"
                                    .to_string(),
                            );
                        } else {
                            warnings.push(format!("initial repo commit skipped: {combined}"));
                        }
                    }
                    Err(e) => warnings.push(format!("initial repo commit error: {e}")),
                }
            }
        }
    }

    if git_initialized && cfg.git.lfs == LfsPolicy::Required && !lfs_available {
        warnings.push(
            "git-lfs is not installed or filter.lfs.clean is not configured while lfs policy is 'required'; run `git lfs install` or set lfs to 'preferred'/'off'".to_string(),
        );
    } else if git_initialized && cfg.git.lfs == LfsPolicy::Preferred && !lfs_available {
        warnings
            .push("git-lfs not found; LFS tracking disabled for this repo (optional)".to_string());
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
    serde_yaml::from_str(&text).map_err(|e| format!("failed to parse '{}': {e}", p.display()))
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
    auto_commit_project_paths(project_dir, project_slug, subject_detail, actor, &[])
}

/// Auto-commit ONLY the specified project-relative paths (G3-7), preventing unrelated dirty
/// files in the project folder from being swept into another operation's commit.
/// Passing an empty `rel_paths` slice falls back to committing the entire project folder.
pub fn auto_commit_project_paths(
    project_dir: &Path,
    project_slug: &str,
    subject_detail: &str,
    actor: AuthorKind,
    rel_paths: &[&str],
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

    // B3-7: local auto-commit checks local filter/diff/merge/include/fsmonitor/hooksPath rules
    // without blocking legitimate per-repo core.sshCommand/core.editor/core.pager settings.
    if let Err(e) = check_safe_local_git_config_for(&repo_root, false) {
        return GitCommitOutcome {
            committed: false,
            commit_sha: None,
            warning: Some(e),
        };
    }

    let target_paths: Vec<String> = if rel_paths.is_empty() {
        vec![rel_project.clone()]
    } else {
        let mut out = Vec::new();
        for raw in rel_paths {
            let norm = raw.replace('\\', "/");
            let trimmed = norm.trim().trim_start_matches("./").trim_matches('/');
            if trimmed.is_empty() || trimmed.split('/').any(|seg| seg == "..") {
                continue;
            }
            let repo_rel = if rel_project.is_empty() {
                trimmed.to_string()
            } else {
                format!("{rel_project}/{trimmed}")
            };
            if out.contains(&repo_rel) {
                continue;
            }
            let on_disk = project_dir.join(trimmed).exists();
            let tracked = !on_disk
                && matches!(
                    run_git_with_timeout(
                        &repo_root,
                        &["ls-files", "--error-unmatch", "--", &repo_rel],
                        GIT_TIMEOUT_SECS,
                    ),
                    Ok((true, _, _))
                );
            if on_disk || tracked {
                out.push(repo_rel);
            }
        }
        if out.is_empty() {
            return GitCommitOutcome::default();
        }
        out
    };

    // Stage only the target path(s)
    let mut add_args: Vec<&str> = Vec::with_capacity(2 + target_paths.len());
    add_args.push("add");
    add_args.push("--");
    for p in &target_paths {
        add_args.push(p.as_str());
    }
    if let Err(e) = run_git_with_timeout(&repo_root, &add_args, GIT_TIMEOUT_SECS) {
        return GitCommitOutcome {
            committed: false,
            commit_sha: None,
            warning: Some(format!("git add failed (files saved safely): {e}")),
        };
    }

    // Check if there are staged changes among target_paths
    let mut diff_args: Vec<&str> = Vec::with_capacity(4 + target_paths.len());
    diff_args.extend_from_slice(&["diff", "--cached", "--quiet", "--"]);
    for p in &target_paths {
        diff_args.push(p.as_str());
    }
    match run_git_with_timeout(&repo_root, &diff_args, GIT_TIMEOUT_SECS) {
        Ok((true, _, _)) => return GitCommitOutcome::default(), // nothing staged for these paths
        Ok((false, _, _)) => {}                                 // has staged diff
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

    // Commit ONLY target_paths so unrelated dirty files are never swept in (G3-7).
    let mut commit_args: Vec<&str> = Vec::with_capacity(6 + target_paths.len());
    commit_args.extend_from_slice(&["-c", "commit.gpgsign=false", "commit", "-m", &message, "--"]);
    for p in &target_paths {
        commit_args.push(p.as_str());
    }
    let commit_res = run_git_with_timeout(&repo_root, &commit_args, GIT_TIMEOUT_SECS);

    match commit_res {
        Ok((true, _, _)) => {
            let sha = run_git_with_timeout(
                &repo_root,
                &["rev-parse", "--short=12", "HEAD"],
                GIT_TIMEOUT_SECS,
            )
            .ok()
            .and_then(|(ok, out, _)| {
                if ok {
                    Some(out.trim().to_string())
                } else {
                    None
                }
            });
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    pub pulled: bool,
    pub pushed: bool,
    pub summary: String,
}

/// Pre-push public-repo hygiene scan + optional `pull --rebase` and `push` (§3.2, §3.6).
///
/// Hardened guarantees (B-1/F-1, F-2, F-3, B-14, B-15):
/// - Requires `roomfir-projects.yaml` marker file (refuses arbitrary git repositories).
/// - Refuses when a merge, rebase, or cherry-pick is already in progress.
/// - Fails CLOSED if any git inspection command fails or times out.
/// - Scans commit messages AND diffs over the pushed commit range (`@{u}..HEAD` or all commits),
///   plus every tracked file (text AND binary secret signatures, regardless of extension).
pub fn sync_projects_repo(repo_root: &Path, dry_run: bool) -> Result<RepoSyncResult, String> {
    if !repo_root.join(".git").exists() {
        return Err(format!(
            "'{}' is not a git repository (run `roomfir xo repo-init` first)",
            repo_root.display()
        ));
    }
    if !repo_root.join("roomfir-projects.yaml").is_file() {
        return Err(format!(
            "'{}' is missing 'roomfir-projects.yaml' marker; refusing to sync a non-roomfir git repository",
            repo_root.display()
        ));
    }
    check_safe_local_git_config(repo_root)?;
    let repo_cfg = load_repo_config(repo_root)?;

    // Require roomfir-projects.yaml to be tracked when HEAD already exists (F2-1).
    let (has_head_pre, _, _) = run_git_with_timeout(
        repo_root,
        &["rev-parse", "--verify", "HEAD"],
        GIT_TIMEOUT_SECS,
    )?;
    if has_head_pre {
        let (tracked_ok, _, _) = run_git_with_timeout(
            repo_root,
            &["ls-files", "--error-unmatch", "roomfir-projects.yaml"],
            GIT_TIMEOUT_SECS,
        )?;
        if !tracked_ok {
            return Err(format!(
                "'roomfir-projects.yaml' in '{}' is untracked; commit it before syncing",
                repo_root.display()
            ));
        }
    }

    // Refuse if a rebase, merge, or cherry-pick is already in progress (worktree/gitfile safe, B2-13).
    for state_entry in [
        "rebase-merge",
        "rebase-apply",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
    ] {
        let entry_path = run_git_with_timeout(
            repo_root,
            &["rev-parse", "--git-path", state_entry],
            GIT_TIMEOUT_SECS,
        )
        .ok()
        .and_then(|(ok, out, _)| {
            if ok {
                let p = PathBuf::from(out.trim());
                Some(if p.is_absolute() {
                    p
                } else {
                    repo_root.join(p)
                })
            } else {
                None
            }
        })
        .unwrap_or_else(|| repo_root.join(".git").join(state_entry));
        if entry_path.exists() {
            return Err(format!(
                "refusing to sync '{}': git operation in progress ({state_entry} exists); resolve or abort it first",
                repo_root.display()
            ));
        }
    }

    // 1. Stream-scan EVERY tracked file (using `-z` for safe filename handling, scanning the
    //    entire file in overlapping chunks without loading multi-hundred-MB WAVs into RAM, F2-4).
    let (ok, tracked_stdout, stderr) =
        run_git_with_timeout(repo_root, &["ls-files", "-z"], GIT_TIMEOUT_SECS)?;
    if !ok {
        return Err(format!("git ls-files failed: {}", stderr.trim()));
    }

    let mut findings = Vec::new();
    let mut scanned = 0usize;
    for rel in tracked_stdout.split('\0').filter(|s| !s.is_empty()) {
        let full = repo_root.join(rel);
        if !full.is_file() {
            continue;
        }
        scanned += 1;
        findings.extend(scan_file_for_hygiene_leaks(rel, &full)?);
    }

    // 2. Determine whether HEAD exists and whether an upstream tracking branch @{u} exists.
    let has_head = has_head_pre;
    let has_upstream = run_git_with_timeout(
        repo_root,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
        GIT_TIMEOUT_SECS,
    )?
    .0;

    let mut warnings: Vec<String> = Vec::new();
    // 3. Fail-closed scan of commit messages AND text diffs in the pushed commit range
    //    with --no-textconv --no-ext-diff -m --first-parent (B-1/F-1, B-15, F2-3, B2-13, G3-13).
    if has_head {
        let log_msg_args: Vec<&str> = if has_upstream {
            vec!["log", "@{u}..HEAD", "--format=%H %B"]
        } else {
            vec!["log", "--format=%H %B"]
        };
        let (ok_log, log_out, log_err) =
            run_git_with_timeout(repo_root, &log_msg_args, GIT_NETWORK_TIMEOUT_SECS)?;
        if !ok_log {
            return Err(format!(
                "hygiene scan aborted (fail-closed): git log failed: {}",
                log_err.trim()
            ));
        }
        findings.extend(scan_text_for_hygiene_leaks("git-commit-log", &log_out));

        // G3-13: warn-only scan of commit author/committer metadata for personal email addresses.
        let log_author_args: Vec<&str> = if has_upstream {
            vec!["log", "@{u}..HEAD", "--format=%an <%ae> %cn <%ce>"]
        } else {
            vec!["log", "--format=%an <%ae> %cn <%ce>"]
        };
        if let Ok((true, auth_out, _)) =
            run_git_with_timeout(repo_root, &log_author_args, GIT_TIMEOUT_SECS)
        {
            let auth_hits = scan_text_for_hygiene_leaks("git-commit-author", &auth_out);
            if !auth_hits.is_empty() {
                warnings.push(format!(
                    "public-repo hygiene note (G3-13): {} commit author/committer line(s) contain email metadata (consider git noreply email for public repos)",
                    auth_hits.len()
                ));
            }
        }

        let log_patch_args: Vec<&str> = if has_upstream {
            vec![
                "log",
                "-p",
                "-m",
                "--first-parent",
                "--no-textconv",
                "--no-ext-diff",
                "--no-color",
                "--format=commit %H",
                "@{u}..HEAD",
            ]
        } else {
            vec![
                "log",
                "-p",
                "-m",
                "--first-parent",
                "--no-textconv",
                "--no-ext-diff",
                "--no-color",
                "--format=commit %H",
            ]
        };
        let (ok_patch, patch_out, patch_err) =
            run_git_with_timeout(repo_root, &log_patch_args, GIT_NETWORK_TIMEOUT_SECS)?;
        if !ok_patch {
            return Err(format!(
                "hygiene scan aborted (fail-closed): git log -p failed: {}",
                patch_err.trim()
            ));
        }
        // Scan added/context patch lines (skipping diff headers like `+++ b/...`)
        let added_lines: String = patch_out
            .lines()
            .filter(|l| l.starts_with('+') && !l.starts_with("+++ "))
            .map(|l| &l[1..])
            .collect::<Vec<_>>()
            .join("\n");
        if !added_lines.is_empty() {
            findings.extend(scan_text_for_hygiene_leaks(
                "git-commit-patch",
                &added_lines,
            ));
        }
    }

    if !findings.is_empty() {
        return Ok(RepoSyncResult {
            scanned_files: scanned,
            hygiene_findings: findings,
            warnings,
            pulled: false,
            pushed: false,
            summary: "refused to push: public-repo hygiene scan found sensitive or machine-specific data (§3.6)".to_string(),
        });
    }

    if dry_run {
        return Ok(RepoSyncResult {
            scanned_files: scanned,
            hygiene_findings: Vec::new(),
            warnings,
            pulled: false,
            pushed: false,
            summary: format!(
                "hygiene scan clean ({scanned} file(s) scanned); dry-run skipped push"
            ),
        });
    }

    // Pull --rebase --autostash (if upstream exists); auto-abort on failure so repo is never left
    // wedged in a mid-rebase state (B-14, B2-8).
    let mut pulled = false;
    if has_upstream {
        let (ok_pull, _, err_pull) = run_git_with_timeout(
            repo_root,
            &["pull", "--rebase", "--autostash"],
            GIT_NETWORK_TIMEOUT_SECS,
        )?;
        if !ok_pull {
            let _ = run_git_with_timeout(repo_root, &["rebase", "--abort"], GIT_TIMEOUT_SECS);
            return Err(format!(
                "git pull --rebase failed (rebase aborted cleanly): {}",
                err_pull.trim()
            ));
        }
        pulled = true;
    }

    // Resolve target remote & branch for explicit refspec push (B3-5, B2-13).
    let remote = run_git_with_timeout(
        repo_root,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
        GIT_TIMEOUT_SECS,
    )
    .ok()
    .and_then(|(ok, out, _)| {
        if ok {
            out.trim().split('/').next().map(str::to_string)
        } else {
            None
        }
    })
    .or_else(|| {
        run_git_with_timeout(repo_root, &["remote"], GIT_TIMEOUT_SECS)
            .ok()
            .and_then(|(ok, out, _)| {
                if ok {
                    let remotes: Vec<&str> = out
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .collect();
                    if remotes.contains(&"origin") {
                        Some("origin".to_string())
                    } else {
                        remotes.first().map(|s| (*s).to_string())
                    }
                } else {
                    None
                }
            })
    })
    .unwrap_or_else(|| "origin".to_string());

    // Explicitly upload LFS objects before git push so objects are NEVER omitted even with
    // core.hooksPath neutralized (B2-4, F2-3, B3-4).
    if repo_cfg.git.lfs != LfsPolicy::Off && is_git_lfs_available(repo_root) {
        let (ok_lfs, _, err_lfs) = run_git_with_timeout(
            repo_root,
            &["lfs", "push", "--all", &remote],
            GIT_NETWORK_TIMEOUT_SECS,
        )?;
        if !ok_lfs {
            if repo_cfg.git.lfs == LfsPolicy::Required {
                return Err(format!("git lfs push failed: {}", err_lfs.trim()));
            }
            // B3-4: under LfsPolicy::Preferred, check if LFS pointers exist; refuse pointer-only
            // push if pointers are tracked, otherwise surface an explicit warning.
            let has_lfs_pointers = run_git_with_timeout(repo_root, &["lfs", "ls-files"], 10)
                .map(|(ok, out, _)| ok && !out.trim().is_empty())
                .unwrap_or(false);
            if has_lfs_pointers {
                return Err(format!(
                    "refusing pointer-only push: git lfs push failed under lfs=preferred while LFS objects are tracked: {}",
                    err_lfs.trim()
                ));
            }
            warnings.push(format!(
                "git lfs push failed (lfs=preferred, no LFS pointers detected): {}",
                err_lfs.trim()
            ));
        }
    }

    // B3-5 / B2-13: push explicit HEAD:<branch> (and configure upstream with -u on first push).
    let branch = run_git_with_timeout(
        repo_root,
        &["rev-parse", "--abbrev-ref", "HEAD"],
        GIT_TIMEOUT_SECS,
    )
    .ok()
    .and_then(|(ok, out, _)| {
        let b = out.trim();
        if ok && !b.is_empty() && b != "HEAD" {
            Some(b.to_string())
        } else {
            None
        }
    });
    let (ok_push, _, err_push) = if let Some(ref br) = branch {
        let refspec = format!("HEAD:{br}");
        if has_upstream {
            run_git_with_timeout(
                repo_root,
                &["push", &remote, &refspec],
                GIT_NETWORK_TIMEOUT_SECS,
            )?
        } else {
            run_git_with_timeout(
                repo_root,
                &["push", "-u", &remote, &refspec],
                GIT_NETWORK_TIMEOUT_SECS,
            )?
        }
    } else {
        run_git_with_timeout(repo_root, &["push"], GIT_NETWORK_TIMEOUT_SECS)?
    };
    if !ok_push {
        return Err(format!("git push failed: {}", err_push.trim()));
    }

    Ok(RepoSyncResult {
        scanned_files: scanned,
        hygiene_findings: Vec::new(),
        warnings,
        pulled,
        pushed: true,
        summary: format!("hygiene scan clean ({scanned} file(s)); synced with remote"),
    })
}
