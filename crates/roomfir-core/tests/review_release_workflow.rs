// SPDX-License-Identifier: GPL-3.0-or-later
//! Static repo-consistency checks covering release/CI workflow findings
//! (RF-REL-1..4, RF-DOC-2, PLY-1, PLY-3).

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn release_yml() -> String {
    std::fs::read_to_string(repo_root().join(".github/workflows/release.yml")).unwrap()
}

fn ci_yml() -> String {
    std::fs::read_to_string(repo_root().join(".github/workflows/ci.yml")).unwrap()
}

/// Return the lines of the step whose `- name:` line contains `name_part`.
fn step_block(yml: &str, name_part: &str) -> String {
    let lines: Vec<&str> = yml.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.trim_start().starts_with("- name:") && l.contains(name_part))
        .unwrap_or_else(|| panic!("step '{name_part}' not found"));
    let mut out = vec![lines[start]];
    for l in &lines[start + 1..] {
        if l.trim_start().starts_with("- name:") {
            break;
        }
        out.push(l);
    }
    out.join("\n")
}

fn is_commit_sha(s: &str) -> bool {
    s.len() == 40 && s.chars().all(|c| c.is_ascii_hexdigit())
}

#[test]
fn review_rf_rel1_git_rev_parse_resets_lastexitcode() {
    let meta = step_block(&release_yml(), "Determine release tag and version");
    let rev_parse_idx = meta
        .find("git rev-parse -q --verify")
        .expect("git rev-parse tag probe missing");
    let after_probe = &meta[rev_parse_idx..];
    assert!(
        after_probe.contains("$global:LASTEXITCODE = 0"),
        "Determine release tag and version must reset $global:LASTEXITCODE = 0 after git rev-parse:\n{meta}"
    );
}

#[test]
fn review_rf_rel2_player_crates_come_from_crates_io_not_a_sibling_checkout() {
    // audiophile-player-* are consumed from crates.io; a sibling checkout would silently test
    // different code than what `cargo install roomfir` users get.
    for (name, yml) in [("release.yml", release_yml()), ("ci.yml", ci_yml())] {
        assert!(
            !yml.contains("repository: androxylo/audiophile_player"),
            "{name}: must not check out a sibling audiophile_player"
        );
    }

    let rel = release_yml();
    assert!(
        rel.contains("Test-Path -LiteralPath .cargo/config.toml"),
        "release.yml must refuse to build with a local .cargo/config.toml [patch] override"
    );
    let publish = step_block(&rel, "Create or update GitHub Release");
    assert!(
        publish.contains("ALLOW_CLOBBER"),
        "release.yml must guard --clobber with ALLOW_CLOBBER"
    );
    assert!(
        publish.contains("PLAYER_VERSION"),
        "release.yml must record the audiophile-player crate version (PLAYER_VERSION) in release notes"
    );
}

#[test]
fn review_rf_rel3_actions_are_pinned_to_commit_shas() {
    let workflows_dir = repo_root().join(".github/workflows");
    let mut workflows = vec![
        ("release.yml".to_string(), release_yml()),
        ("ci.yml".to_string(), ci_yml()),
    ];
    for extra in ["mcp-registry.yml", "nix.yml"] {
        let p = workflows_dir.join(extra);
        if p.is_file() {
            workflows.push((extra.to_string(), std::fs::read_to_string(p).unwrap()));
        }
    }
    for (name, yml) in workflows {
        let unpinned: Vec<String> = yml
            .lines()
            .filter_map(|l| {
                let t = l.trim_start();
                t.strip_prefix("uses:")
                    .or_else(|| t.strip_prefix("- uses:"))
            })
            .map(|u| u.split('#').next().unwrap_or("").trim())
            .filter(|u| {
                // Local same-repo reusable workflows (`uses: ./.github/workflows/...`) are pinned to the same commit.
                if u.starts_with("./.github/workflows/") {
                    return false;
                }
                let r = u.rsplit('@').next().unwrap_or("");
                !is_commit_sha(r)
            })
            .map(String::from)
            .collect();
        assert!(
            unpinned.is_empty(),
            "{name}: actions pinned to mutable tags: {unpinned:?}"
        );
    }
}

#[test]
fn review_rf_rel4_prerelease_tags_are_version_checked_and_marked_prerelease() {
    let yml = release_yml();
    let only_plain = yml.contains(r"$tag -match '^v(\d+\.\d+\.\d+)$' -and $Matches[1] -ne $ver");
    let unconditional_check = yml.contains("if ($tagVer -ne $ver)");
    let marks_prerelease = yml.contains("--prerelease");
    assert!(
        !only_plain && unconditional_check && marks_prerelease,
        "prerelease tags must be version-checked unconditionally (only_plain={only_plain}, \
         unconditional_check={unconditional_check}) and marked --prerelease (marks_prerelease={marks_prerelease})"
    );
}

#[test]
fn review_rf_doc2_release_zip_contains_samples_linked_from_docs() {
    let root = repo_root();
    let mut linked = Vec::new();
    let mut stack = vec![root.join("docs")];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "md") {
                let t = std::fs::read_to_string(&p).unwrap();
                if t.contains("../samples/") {
                    linked.push(p.strip_prefix(&root).unwrap().display().to_string());
                }
            }
        }
    }
    assert!(!linked.is_empty(), "precondition: docs link into samples/");
    let pkg = step_block(&release_yml(), "Build release binary & package");
    assert!(
        pkg.contains("samples"),
        "release zip packages docs/ but not samples/, breaking links in {linked:?}"
    );
}

#[test]
fn review_ply3_ci_uses_locked_and_dry_runs_crates_io_packaging() {
    let yml = ci_yml();
    for step in [
        "Clippy (roomfir workspace)",
        "Test roomfir workspace",
        "Package for crates.io",
    ] {
        let block = step_block(&yml, step);
        assert!(
            block.contains("--locked"),
            "ci.yml step '{step}' must pass --locked:\n{block}"
        );
    }
    assert!(
        step_block(&yml, "Package for crates.io").contains("cargo package --workspace"),
        "ci.yml must verify `cargo package --workspace`"
    );
}

#[test]
fn crates_io_publishing_config_is_consistent_and_guarded() {
    let root = repo_root();
    let cargo_toml = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let ws_ver = cargo_toml
        .lines()
        .find_map(|l| {
            let t = l.trim();
            t.strip_prefix("version = \"")
                .and_then(|s| s.strip_suffix('"'))
        })
        .expect("[workspace.package] version missing in Cargo.toml");

    let dep_line = |dep: &str| {
        cargo_toml
            .lines()
            .find(|l| l.trim_start().starts_with(&format!("{dep} = ")))
            .unwrap_or_else(|| panic!("missing workspace dependency '{dep}' in Cargo.toml"))
            .to_string()
    };
    let core = dep_line("roomfir-core");
    assert!(
        core.contains(&format!("version = \"{ws_ver}\"")) && core.contains("path = \""),
        "roomfir-core must carry version '{ws_ver}' AND a local path: {core}"
    );
    for dep in [
        "audiophile-player-core",
        "audiophile-player-dsp",
        "audiophile-player-output-win",
        "audiophile-player-capture",
        "audiophile-player-verify",
    ] {
        let line = dep_line(dep);
        assert!(
            !line.contains("path"),
            "'{dep}' must come from crates.io (use .cargo/config.toml.example for local co-development): {line}"
        );
    }

    let rel = release_yml();
    let job = &rel[rel
        .find("  publish-crates:")
        .expect("release.yml must define publish-crates job")..];
    assert!(
        job.contains("prerelease != 'true'"),
        "publish-crates must skip prereleases"
    );
    assert!(
        job.contains("id-token: write") && job.contains("rust-lang/crates-io-auth-action@"),
        "publish-crates must use crates.io trusted publishing (OIDC)"
    );
    assert!(
        !rel.contains("secrets.CARGO_REGISTRY_TOKEN"),
        "release.yml must not use a long-lived CARGO_REGISTRY_TOKEN secret"
    );
    assert!(
        job.contains("scripts/publish-crates.sh roomfir-core roomfir"),
        "publish-crates must publish roomfir-core before roomfir via scripts/publish-crates.sh"
    );
    assert!(
        root.join("scripts/publish-crates.sh").is_file(),
        "scripts/publish-crates.sh missing"
    );
}
