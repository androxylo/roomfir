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
fn review_rf_rel2_player_checkout_is_pinned_to_a_ref() {
    for (name, yml) in [("release.yml", release_yml()), ("ci.yml", ci_yml())] {
        let block = step_block(&yml, "Checkout sibling audiophile_player");
        let ref_val = block
            .lines()
            .find_map(|l| l.trim_start().strip_prefix("ref:"))
            .map(str::trim)
            .unwrap_or_else(|| {
                panic!("{name}: audiophile_player checkout has no `ref:`:\n{block}")
            });
        assert!(
            is_commit_sha(ref_val),
            "{name}: audiophile_player ref must be a 40-char commit SHA, got '{ref_val}'"
        );
    }

    let rel = release_yml();
    let publish = step_block(&rel, "Create or update GitHub Release");
    assert!(
        publish.contains("ALLOW_CLOBBER"),
        "release.yml must guard --clobber with ALLOW_CLOBBER"
    );
    assert!(
        publish.contains("PLAYER_SHA"),
        "release.yml must record PLAYER_SHA in release notes"
    );
}

#[test]
fn review_rf_rel3_actions_are_pinned_to_commit_shas() {
    for (name, yml) in [("release.yml", release_yml()), ("ci.yml", ci_yml())] {
        let unpinned: Vec<String> = yml
            .lines()
            .filter_map(|l| {
                let t = l.trim_start();
                t.strip_prefix("uses:")
                    .or_else(|| t.strip_prefix("- uses:"))
            })
            .map(|u| u.split('#').next().unwrap_or("").trim())
            .filter(|u| {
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
fn review_ply3_ci_uses_locked_and_tests_all_consumed_ap_crates() {
    let yml = ci_yml();
    let ap_clippy = step_block(&yml, "Clippy (consumed ap-* crates)");
    let ap_test = step_block(&yml, "Test consumed ap-* crates");
    let rf_clippy = step_block(&yml, "Clippy (roomfir workspace)");
    let rf_test = step_block(&yml, "Test roomfir workspace");

    for (label, block) in [
        ("ap clippy", &ap_clippy),
        ("ap test", &ap_test),
        ("roomfir clippy", &rf_clippy),
        ("roomfir test", &rf_test),
    ] {
        assert!(
            block.contains("--locked"),
            "ci.yml step '{label}' must pass --locked:\n{block}"
        );
    }

    for krate in [
        "audiophile-player-core",
        "audiophile-player-dsp",
        "audiophile-player-output-win",
        "audiophile-player-capture",
        "audiophile-player-verify",
    ] {
        assert!(
            ap_clippy.contains(&format!("-p {krate}")),
            "ci.yml ap clippy must include -p {krate}:\n{ap_clippy}"
        );
        assert!(
            ap_test.contains(&format!("-p {krate}")),
            "ci.yml ap test must include -p {krate}:\n{ap_test}"
        );
    }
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

    for dep in [
        "roomfir-core",
        "audiophile-player-core",
        "audiophile-player-dsp",
        "audiophile-player-output-win",
        "audiophile-player-capture",
    ] {
        let line = cargo_toml
            .lines()
            .find(|l| l.trim_start().starts_with(&format!("{dep} = {{")))
            .unwrap_or_else(|| panic!("missing workspace dependency '{dep}' in Cargo.toml"));
        assert!(
            line.contains("version = \""),
            "workspace dependency '{dep}' must specify version alongside path: {line}"
        );
        assert!(
            line.contains("path = \""),
            "workspace dependency '{dep}' must keep local path: {line}"
        );
        if dep == "roomfir-core" {
            assert!(
                line.contains(&format!("version = \"{ws_ver}\"")),
                "roomfir-core dependency version must match workspace version '{ws_ver}': {line}"
            );
        }
    }

    let rel = release_yml();
    assert!(
        rel.contains("publish-crates:"),
        "release.yml must define publish-crates job"
    );
    assert!(
        rel.contains("prerelease != 'true'"),
        "release.yml publish-crates must skip prereleases"
    );
    assert!(
        rel.contains("secrets.CARGO_REGISTRY_TOKEN"),
        "release.yml publish-crates must read secrets.CARGO_REGISTRY_TOKEN"
    );
    let idx_core = rel
        .find("cargo publish -p roomfir-core --locked")
        .expect("missing cargo publish -p roomfir-core --locked");
    let idx_cli = rel
        .find("cargo publish -p roomfir --locked")
        .expect("missing cargo publish -p roomfir --locked");
    assert!(
        idx_core < idx_cli,
        "roomfir-core must be published before roomfir"
    );
}
