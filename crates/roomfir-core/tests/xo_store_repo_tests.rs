// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Step X3 tests: projects repo init/git auto-commit/trailers/hygiene sync, Windows NTFS &
//! locking rules, crash-leftover `*.tmp` cleanup, monotonic IDs after deletion, multi-doc
//! journal read-back, raw SHA-256 dedup, notes/attachments, and per-side state lifecycle + mirror.

use std::collections::BTreeMap;
use std::path::PathBuf;

use roomfir_core::xover::provenance::{
    ROOMFIR_GIT_SHA, ROOMFIR_VERSION, sanitize_device_name, scan_text_for_hygiene_leaks,
    validate_ntfs_safe_name,
};
use roomfir_core::xover::repo::{
    LfsPolicy, RepoGitConfig, RootSource, XoRepoConfig, detect_synced_folder_warning, find_git_exe,
    guard_not_inside_roomfir_code_repo, init_projects_repo, resolve_xo_root, run_git_with_timeout,
    sync_projects_repo,
};
use roomfir_core::xover::schema::{
    AuthorKind, BandPlanSpec, BlockKind, BlockSpec, ChangeOp, CrossoverPoint, DriverSpec,
    ImpedanceExpr, MeasurementDefaults, MicPosition, NetworkItem, PartSpec, Polarity, ProjectGoals,
    Side, SpeakerSpec, StateStatus, TargetGoal, TargetGoalKind, TimingBasis, VerdictPriority,
    WaySpec, XoProject, XoState,
};
use roomfir_core::xover::store::{ProjectLock, XoProjectStore};
use roomfir_core::xover::units::UnitField;
use roomfir_core::xover::{XO_PROJECT_SCHEMA, XO_STATE_SCHEMA};

fn temp_test_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(
        format!(
            "roomfir_x3_{tag}_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        )
        .replace(['(', ')', ' '], "_"),
    );
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn sample_project() -> XoProject {
    let mut drivers = BTreeMap::new();
    for w in ["woofer", "tweeter"] {
        drivers.insert(
            w.to_string(),
            DriverSpec {
                model: format!("Sample {w}"),
                role: None,
                library: None,
                nominal_impedance_ohm: Some(8.0),
                datasheet: None,
                baffle_position_mm: None,
                acoustic_depth_mm: None,
                units: BTreeMap::new(),
            },
        );
    }
    let mut positions = BTreeMap::new();
    positions.insert(
        "P1".to_string(),
        MicPosition {
            description: Some("1m tweeter axis".into()),
            distance_m: Some(1.0),
            axis: Some("tweeter".into()),
            h_deg: Some(0.0),
            v_deg: Some(0.0),
            nearfield: false,
        },
    );
    XoProject {
        schema: XO_PROJECT_SCHEMA.to_string(),
        name: "Bookshelf Test".to_string(),
        created: "2026-12-11".to_string(),
        description: None,
        sides: vec![Side::Left, Side::Right],
        active_state: BTreeMap::new(),
        champion_state: BTreeMap::new(),
        speaker: SpeakerSpec {
            ways: vec!["woofer".into(), "tweeter".into()],
            cabinet: None,
        },
        drivers,
        crossovers: vec![CrossoverPoint {
            id: "X1".into(),
            between: ["woofer".into(), "tweeter".into()],
            target_hz: 2200.0,
            tolerance_oct: 0.2,
            alignment_intent: Some("LR4".into()),
            min_null_depth_db: 20.0,
        }],
        goals: ProjectGoals {
            target: TargetGoal {
                kind: TargetGoalKind::Flat,
                tilt_db_per_oct: None,
                curve_file: None,
                ref_band_hz: [300.0, 3000.0],
            },
            tolerance_db: 1.5,
            priorities: vec![
                VerdictPriority::NullDepth,
                VerdictPriority::OnAxisFlatness,
                VerdictPriority::Distortion,
                VerdictPriority::PhaseTracking,
            ],
            distortion_limits: None,
            pair_match: None,
        },
        band_plan: BandPlanSpec::Auto,
        measurement: MeasurementDefaults {
            reference_drive_vrms: 2.83,
            timing_default: TimingBasis::None,
            mic: None,
            default_position: Some("P1".into()),
            positions,
            repeatability: BTreeMap::new(),
        },
    }
}

fn sample_baseline_state(side: Side, measured_series: &str, inv_id: &str) -> XoState {
    let mut tw_parts = BTreeMap::new();
    tw_parts.insert(
        "series".into(),
        ImpedanceExpr::Part(PartSpec {
            r: Some(UnitField::text("3.9R")),
            measured: Some(UnitField::text(measured_series)),
            inventory_id: Some(inv_id.into()),
            ..Default::default()
        }),
    );
    tw_parts.insert(
        "shunt".into(),
        ImpedanceExpr::Part(PartSpec {
            r: Some(UnitField::text("10R")),
            measured: Some(UnitField::text("10.02R")),
            ..Default::default()
        }),
    );
    let mut ways = BTreeMap::new();
    ways.insert(
        "woofer".into(),
        WaySpec {
            driver: "woofer".into(),
            polarity: Polarity::Normal,
            alignment_intent: Some("LR4@2200Hz".into()),
            network: Vec::new(),
        },
    );
    ways.insert(
        "tweeter".into(),
        WaySpec {
            driver: "tweeter".into(),
            polarity: Polarity::Normal,
            alignment_intent: Some("LR4@2200Hz".into()),
            network: vec![NetworkItem::Block(BlockSpec {
                block: BlockKind::Lpad,
                id: "lpad".into(),
                order: None,
                topology: None,
                role: None,
                kind: None,
                target: None,
                target_hz: None,
                target_db: None,
                mode: None,
                alignment_intent: None,
                intent: None,
                bypassed: None,
                parts: tw_parts,
            })],
        },
    );
    XoState {
        schema: XO_STATE_SCHEMA.to_string(),
        id: "S0001".into(),
        side: Some(side),
        title: "Baseline".into(),
        parent: None,
        based_on: None,
        asymmetry_reason: None,
        rationale: None,
        created: "2026-12-11T12:00:00Z".into(),
        author: Some(AuthorKind::Cli),
        tags: vec!["baseline".into()],
        status: StateStatus::Active,
        notes: None,
        change: None,
        kind: roomfir_core::xover::schema::StateKind::Passive,
        ways,
    }
}

#[test]
fn store_lifecycle_locking_tmp_cleanup_id_monotonicity_mirror_raw_notes_and_journal() {
    let root = temp_test_dir("lifecycle");
    let left_base = sample_baseline_state(Side::Left, "3.88R", "INV-L1");
    let right_base = sample_baseline_state(Side::Right, "3.94R", "INV-R1");

    let init_res = XoProjectStore::init(
        &root,
        "bookshelf-v2",
        sample_project(),
        Some(left_base),
        Some(right_base),
        AuthorKind::Mcp,
    )
    .unwrap();
    let store = init_res.value;

    // Case-insensitive collision guard on NTFS (§3.5)
    assert!(
        XoProjectStore::init(
            &root,
            "BOOKSHELF-V2",
            sample_project(),
            None,
            None,
            AuthorKind::Cli
        )
        .is_err()
    );

    // Concurrent writer lock test
    {
        let _held = ProjectLock::acquire(store.root()).unwrap();
        let second = ProjectLock::acquire(store.root());
        assert!(
            second.is_err(),
            "second concurrent lock acquisition must fail"
        );
    }

    // Leftover *.tmp files cleaned on open (crash safety)
    let stale_tmp = store.root().join("states").join(".S0099.yaml.1234.tmp");
    std::fs::write(&stale_tmp, b"partial").unwrap();
    let store = XoProjectStore::open(store.root()).unwrap();
    assert!(!stale_tmp.exists(), "stale *.tmp must be cleaned on open");

    // Create S0003 on left (invert tweeter polarity, keeping L-pad nominal unchanged)
    let s3 = store
        .create_state_from_ops(
            "S0001",
            vec![ChangeOp::SetPolarity {
                way: "tweeter".into(),
                to: Polarity::Inverted,
            }],
            "Flip tweeter polarity".into(),
            Some("Test reverse null".into()),
            Some("Null deepens".into()),
            Vec::new(),
            None,
            true,
            AuthorKind::Mcp,
        )
        .unwrap()
        .value;
    assert_eq!(s3.id, "S0003");
    assert_eq!(s3.side, Some(Side::Left));

    // Mirror S0003 to right with copy_measured=false -> creates S0004 (child of S0002, based_on S0003)
    // and preserves right side's own measured value (3.94R) & inventory_id (INV-R1)!
    let s4 = store
        .mirror_state(
            "S0003",
            Side::Right,
            false,
            None,
            None,
            true,
            AuthorKind::Mcp,
        )
        .unwrap()
        .value;
    assert_eq!(s4.id, "S0004");
    assert_eq!(s4.side, Some(Side::Right));
    assert_eq!(s4.parent.as_deref(), Some("S0002"));
    assert_eq!(s4.based_on.as_deref(), Some("S0003"));
    if let NetworkItem::Block(b) = &s4.ways["tweeter"].network[0]
        && let ImpedanceExpr::Part(p) = &b.parts["series"]
    {
        assert_eq!(p.measured.as_ref().map(|u| u.as_str()), Some("3.94R"));
        assert_eq!(p.inventory_id.as_deref(), Some("INV-R1"));
    } else {
        panic!("expected lpad series part");
    }

    // ID monotonicity after deletion of the latest state file (S0004 deleted -> next is S0005, never S0004)
    std::fs::remove_file(store.root().join("states/S0004.yaml")).unwrap();
    let s5 = store
        .create_state_from_ops(
            "S0003",
            vec![ChangeOp::SetValue {
                target: "tweeter.lpad.series".into(),
                from: Some(UnitField::text("3.9R")),
                to: UnitField::text("3.3R"),
            }],
            "Raise tweeter level".into(),
            None,
            None,
            Vec::new(),
            None,
            true,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;
    assert_eq!(
        s5.id, "S0005",
        "IDs must remain strictly monotonic after deletion"
    );

    // Activate, promote, abandon
    let proj_after_prom = store.promote_state("S0005", AuthorKind::Mcp).unwrap().value;
    assert_eq!(
        proj_after_prom
            .champion_state
            .get(&Side::Left)
            .and_then(|o| o.as_deref()),
        Some("S0005")
    );
    store.activate_state("S0003", AuthorKind::Cli).unwrap();
    let ab = store
        .abandon_state("S0003", Some("superseded".into()), AuthorKind::Cli)
        .unwrap()
        .value;
    assert_eq!(ab.status, StateStatus::Abandoned);

    // Raw file content-addressed dedup
    let sample_bin = root.join("dummy_capture.wav");
    std::fs::write(&sample_bin, b"RIFFfakewavpayload12345").unwrap();
    let (sha1, rel1, orig1, _) = store.store_raw_file(&sample_bin).unwrap();
    let (sha2, rel2, _, _) = store.store_raw_file(&sample_bin).unwrap();
    assert_eq!(sha1, sha2);
    assert_eq!(rel1, rel2);
    assert_eq!(orig1, "dummy_capture.wav");

    // Notes & attachments (with public-repo reminder)
    let note = store
        .add_note(
            "Vocal presence cleaner".into(),
            Some(Side::Left),
            Some("S0005".into()),
            None,
            Some(4),
            Some("Acoustic guitar test".into()),
            Some(21.5),
            AuthorKind::Human,
        )
        .unwrap()
        .value;
    assert_eq!(note.id, "N0001");

    let att_mut = store
        .add_attachment(
            &sample_bin,
            "Board photo".into(),
            Some(Side::Left),
            Some("S0005".into()),
            None,
            AuthorKind::Cli,
        )
        .unwrap();
    assert_eq!(att_mut.value.id, "A0001");
    assert!(att_mut.warnings.iter().any(|w| w.contains("public")));

    // Multi-document journal read-back
    let journal = store.read_journal().unwrap();
    assert!(
        journal.len() >= 8,
        "expected >= 8 journal events, got {}",
        journal.len()
    );
    assert_eq!(journal[0].action, "project_initialized");
    assert_eq!(journal[0].roomfir_version, ROOMFIR_VERSION);
    assert_eq!(journal[0].roomfir_commit, ROOMFIR_GIT_SHA);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn git_repo_auto_commit_trailers_and_pre_push_hygiene_scan() {
    if find_git_exe().is_none() {
        return; // git absent in minimal CI
    }
    let repo = temp_test_dir("git_repo");
    let cfg = XoRepoConfig {
        git: RepoGitConfig {
            auto_commit: true,
            auto_push: false,
            lfs: LfsPolicy::Off, // avoid requiring git-lfs in tests
        },
        ..Default::default()
    };
    let init_res = init_projects_repo(&repo, Some(cfg)).unwrap();
    assert!(init_res.git_initialized);
    assert!(repo.join(".gitattributes").is_file());
    assert!(repo.join(".gitignore").is_file());
    assert!(repo.join("roomfir-projects.yaml").is_file());
    assert!(repo.join("library/parts/inventory.yaml").is_file());

    // Configure local user identity for isolated temp git repo
    run_git_with_timeout(&repo, &["config", "user.name", "Test Bot"], 10).unwrap();
    run_git_with_timeout(&repo, &["config", "user.email", "test@local.invalid"], 10).unwrap();

    let proj_mut = XoProjectStore::init(
        &repo,
        "mini-2way",
        sample_project(),
        None,
        None,
        AuthorKind::Mcp,
    )
    .unwrap();
    assert!(
        proj_mut.commit.committed,
        "expected auto-commit to succeed; warning={:?}",
        proj_mut.commit.warning
    );

    // Check commit message & required trailers (§3.2)
    let (ok, log, _) = run_git_with_timeout(&repo, &["log", "-1", "--format=%B"], 10).unwrap();
    assert!(ok);
    assert!(log.contains("xo(mini-2way):"), "log={log}");
    assert!(
        log.contains(&format!("Roomfir-Version: {ROOMFIR_VERSION}")),
        "log={log}"
    );
    assert!(
        log.contains(&format!("Roomfir-Commit: {ROOMFIR_GIT_SHA}")),
        "log={log}"
    );
    assert!(log.contains("Actor: mcp"), "log={log}");

    // Dry-run sync passes hygiene scan cleanly
    let clean = sync_projects_repo(&repo, true).unwrap();
    assert!(
        clean.hygiene_findings.is_empty(),
        "expected clean hygiene scan, got {:?}",
        clean.hygiene_findings
    );

    // Inject a personal absolute path leak into a tracked note -> sync refuses!
    proj_mut
        .value
        .add_note(
            r"Imported from C:\Users\alice\Desktop\secret.mdat".into(),
            None,
            None,
            None,
            None,
            None,
            None,
            AuthorKind::Human,
        )
        .unwrap();
    let dirty = sync_projects_repo(&repo, true).unwrap();
    assert!(
        !dirty.hygiene_findings.is_empty(),
        "expected pre-push hygiene scan to flag C:\\Users\\ leak"
    );
    assert!(
        dirty
            .hygiene_findings
            .iter()
            .any(|f| f.rule == "absolute_user_path")
    );

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn guards_windows_ntfs_names_code_repo_root_resolution_and_hygiene_helpers() {
    // Code repo guard refuses creating inside the roomfir workspace
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    assert!(guard_not_inside_roomfir_code_repo(&manifest_dir).is_err());

    // NTFS name validation (§3.5)
    assert!(validate_ntfs_safe_name("bookshelf-v2.0_test").is_ok());
    assert!(validate_ntfs_safe_name("CON").is_err());
    assert!(validate_ntfs_safe_name("nul.txt").is_err());
    assert!(validate_ntfs_safe_name("bad name").is_err());
    assert!(validate_ntfs_safe_name("trailing.").is_err());
    assert!(validate_ntfs_safe_name("../escape").is_err());

    // Synced folder detection
    assert!(
        detect_synced_folder_warning(std::path::Path::new(r"C:\Users\bob\OneDrive\speakers"))
            .is_some()
    );
    assert!(detect_synced_folder_warning(std::path::Path::new(r"C:\speakers\projects")).is_none());

    // Explicit root precedence
    let explicit = PathBuf::from(r"C:\custom\xo");
    let server = PathBuf::from(r"C:\server\xo");
    let r = resolve_xo_root(Some(&explicit), Some(&server), None).unwrap();
    assert_eq!(r.path, explicit);
    assert_eq!(r.source, RootSource::ExplicitArg);
    let r2 = resolve_xo_root(None, Some(&server), None).unwrap();
    assert_eq!(r2.source, RootSource::ServerFlag);

    // Device name sanitization strips GUIDs
    let clean_dev =
        sanitize_device_name("UMIK-1 {0.0.1.00000000}.{12345678-1234-1234-1234-1234567890ab}");
    assert!(!clean_dev.contains("12345678"), "clean_dev={clean_dev}");
    assert!(clean_dev.contains("UMIK-1"));

    // Hygiene scanner ignores LR4@2200Hz and "Slovakia" (B-15), but flags real emails & tokens
    let ok_hits = scan_text_for_hygiene_leaks(
        "state.yaml",
        "alignment_intent: LR4@2200Hz\ncountry: Slovakia\n",
    );
    assert!(
        ok_hits.is_empty(),
        "benign text must not false-positive: {ok_hits:?}"
    );
    let bad_hits = scan_text_for_hygiene_leaks(
        "note.yaml",
        "contact alice@example.com\ntoken: ghp_1234567890abcdef\naws: AKIAIOSFODNN7EXAMPLE\n",
    );
    assert!(bad_hits.iter().any(|h| h.rule == "email_address"));
    assert!(bad_hits.iter().filter(|h| h.rule == "secret_token").count() >= 2);
}

#[test]
fn r2_git_pipe_no_deadlock_fail_closed_history_scan_attach_and_marker_guards() {
    if find_git_exe().is_none() {
        return;
    }

    // 1. F-3: sync_projects_repo MUST refuse an arbitrary git repo without roomfir-projects.yaml
    let non_roomfir = temp_test_dir("r2_non_roomfir");
    run_git_with_timeout(&non_roomfir, &["init"], 10).unwrap();
    let err = sync_projects_repo(&non_roomfir, true).unwrap_err();
    assert!(
        err.contains("roomfir-projects.yaml"),
        "F-3: non-roomfir repo must be refused, got: {err}"
    );
    let _ = std::fs::remove_dir_all(&non_roomfir);

    // 2. B-9: init_projects_repo commits root scaffolding when git user identity is present
    let repo = temp_test_dir("r2_hardening");
    run_git_with_timeout(&repo, &["init"], 10).unwrap();
    run_git_with_timeout(&repo, &["config", "user.name", "Test Bot"], 10).unwrap();
    run_git_with_timeout(&repo, &["config", "user.email", "test@local.invalid"], 10).unwrap();
    let cfg = XoRepoConfig {
        git: RepoGitConfig {
            auto_commit: true,
            auto_push: false,
            lfs: LfsPolicy::Off,
        },
        ..Default::default()
    };
    init_projects_repo(&repo, Some(cfg)).unwrap();
    let (ok_ls, ls_out, _) = run_git_with_timeout(&repo, &["ls-files"], 10).unwrap();
    assert!(ok_ls);
    assert!(
        ls_out.contains(".gitattributes"),
        "B-9: .gitattributes must be committed: {ls_out}"
    );
    assert!(
        ls_out.contains(".gitignore"),
        "B-9: .gitignore must be committed: {ls_out}"
    );
    assert!(
        ls_out.contains("roomfir-projects.yaml"),
        "B-9: roomfir-projects.yaml must be committed: {ls_out}"
    );

    let store = XoProjectStore::init(
        &repo,
        "r2-proj",
        sample_project(),
        None,
        None,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;

    // 3. F-2: xo_attach refuses secret filenames AND binary/renamed files containing private keys
    let fake_key = repo.join("totally_a_photo.jpg");
    let mut blob = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    blob.extend_from_slice(b"-----BEGIN OPENSSH PRIVATE KEY-----\nabcdef\n");
    std::fs::write(&fake_key, &blob).unwrap();
    let att_err = store
        .add_attachment(
            &fake_key,
            "disguised key".into(),
            None,
            None,
            None,
            AuthorKind::Mcp,
        )
        .unwrap_err();
    assert!(
        att_err.contains("hygiene scan detected secret_token"),
        "F-2: disguised secret attachment must be rejected, got: {att_err}"
    );
    let _ = std::fs::remove_file(&fake_key);

    let env_file = repo.join(".env");
    std::fs::write(&env_file, b"PUBLIC_OK=1\n").unwrap();
    let env_err = store
        .add_attachment(&env_file, "env".into(), None, None, None, AuthorKind::Mcp)
        .unwrap_err();
    assert!(
        env_err.contains("secret/private-key"),
        "F-2: .env attachment must be rejected, got: {env_err}"
    );
    let _ = std::fs::remove_file(&env_file);

    // 4. B-1 / F-1 / B-15: >120 KB git log + leaked token deleted in a later commit MUST NOT
    //    deadlock and MUST still be caught in the pushed commit range!
    let pad_file = repo.join("r2-proj.xoproj").join("history_pad.txt");
    let big_line = "x".repeat(200);
    let mut big_msg = String::with_capacity(130_000);
    big_msg.push_str("bulk commit padding\n\n");
    for _ in 0..650 {
        big_msg.push_str(&big_line);
        big_msg.push('\n');
    }
    // Commit 1: introduces a leaked token in a file AND >120 KB commit message (via -F to avoid Windows 32 KB argv limit)
    let msg_file = repo.join(".tmp_commit_msg.txt");
    std::fs::write(&msg_file, &big_msg).unwrap();
    std::fs::write(&pad_file, "api_key: ghp_supersecrettoken123456\n").unwrap();
    run_git_with_timeout(&repo, &["add", "--", "r2-proj.xoproj/history_pad.txt"], 10).unwrap();
    run_git_with_timeout(
        &repo,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-F",
            msg_file.to_str().unwrap(),
        ],
        10,
    )
    .unwrap();
    let _ = std::fs::remove_file(&msg_file);
    // Commit 2: removes the leaked file from HEAD working tree, leaving it ONLY in git history!
    std::fs::write(&pad_file, "clean now\n").unwrap();
    run_git_with_timeout(&repo, &["add", "--", "r2-proj.xoproj/history_pad.txt"], 10).unwrap();
    run_git_with_timeout(
        &repo,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "remove token from head",
        ],
        10,
    )
    .unwrap();

    let t0 = std::time::Instant::now();
    let scan = sync_projects_repo(&repo, true).unwrap();
    assert!(
        t0.elapsed().as_secs() < 10,
        "B-1/F-1: large git log hygiene scan took too long ({:?})",
        t0.elapsed()
    );
    assert!(
        scan.hygiene_findings
            .iter()
            .any(|f| f.rule == "secret_token" && f.location.starts_with("git-commit-patch")),
        "B-1/B-15: leaked token in earlier commit patch must be caught even after HEAD removes it: {:?}",
        scan.hygiene_findings
    );

    // 5. F-3: MERGE_HEAD in progress must refuse sync
    std::fs::write(
        repo.join(".git/MERGE_HEAD"),
        b"0000000000000000000000000000000000000000\n",
    )
    .unwrap();
    let merge_err = sync_projects_repo(&repo, true).unwrap_err();
    assert!(
        merge_err.contains("MERGE_HEAD"),
        "F-3: active merge must refuse sync, got: {merge_err}"
    );

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn r3_store_integrity_torn_journal_path_safety_failed_init_and_project_update() {
    use roomfir_core::xover::digest::{load_curves, load_digest};
    use roomfir_core::xover::ingest::load_measurement_meta;

    let root = temp_test_dir("r3_integrity");

    // 1. B-13 / F-15 / B-30: resolve_project_dir rejects relative paths with separators & reserved names
    assert!(XoProjectStore::resolve_project_dir("../escape", Some(&root)).is_err());
    assert!(XoProjectStore::resolve_project_dir("sub/proj", Some(&root)).is_err());
    assert!(XoProjectStore::resolve_project_dir("CON", Some(&root)).is_err());
    assert!(XoProjectStore::resolve_project_dir("COM0", Some(&root)).is_err());
    assert!(XoProjectStore::resolve_project_dir("LPT0", Some(&root)).is_err());
    assert!(validate_ntfs_safe_name(&"a".repeat(65)).is_err());

    // 2. B-6: failed init (invalid baseline state) MUST NOT leave a half-created directory blocking retry
    let mut bad_state = XoState {
        schema: XO_STATE_SCHEMA.to_string(),
        id: "S0001".to_string(),
        side: Some(Side::Left),
        parent: None,
        based_on: None,
        title: "broken".to_string(),
        asymmetry_reason: None,
        rationale: None,
        created: roomfir_core::xover::provenance::now_utc_iso8601(),
        author: None,
        tags: Vec::new(),
        status: StateStatus::Active,
        notes: None,
        change: None,
        kind: roomfir_core::xover::schema::StateKind::Passive,
        ways: BTreeMap::new(), // invalid: empty ways!
    };
    let fail_init = XoProjectStore::init(
        &root,
        "retry-proj",
        sample_project(),
        Some(bad_state.clone()),
        None,
        AuthorKind::Cli,
    );
    assert!(fail_init.is_err());
    assert!(
        !root.join("retry-proj.xoproj").exists(),
        "B-6: failed init must not leave leftover dir"
    );
    // Retry with valid state succeeds cleanly!
    let store = XoProjectStore::init(
        &root,
        "retry-proj",
        sample_project(),
        None,
        None,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;
    let _ = &mut bad_state;

    // 3. B-5 / F-14: traversal & absolute measurement IDs rejected everywhere
    for bad_id in [
        "../../outside",
        r"C:\outside",
        "M0001/../M0002",
        "CON",
        "a/b",
    ] {
        assert!(
            load_measurement_meta(&store, bad_id).is_err(),
            "meta accepted {bad_id}"
        );
        assert!(
            load_digest(&store, bad_id).is_err(),
            "digest accepted {bad_id}"
        );
        assert!(
            load_curves(&store, bad_id).is_err(),
            "curves accepted {bad_id}"
        );
        assert!(
            store
                .add_note(
                    "x".into(),
                    None,
                    None,
                    Some(bad_id.into()),
                    None,
                    None,
                    None,
                    AuthorKind::Mcp
                )
                .is_err(),
            "note accepted measurement_id {bad_id}"
        );
    }

    // 4. B-7: nested measurements/M0001/*.tmp cleaned on open ONLY when lock is free
    let nested_dir = store.root().join("measurements").join("M0001");
    std::fs::create_dir_all(&nested_dir).unwrap();
    let nested_tmp = nested_dir.join(".digest.yaml.99999.tmp");
    std::fs::write(&nested_tmp, b"partial").unwrap();
    {
        // While another writer holds ProjectLock, open() MUST NOT delete active writer's tmp!
        let _active_lock = ProjectLock::acquire(store.root()).unwrap();
        let _ = XoProjectStore::open(store.root()).unwrap();
        assert!(
            nested_tmp.exists(),
            "B-7: open() must not delete tmp while lock is held"
        );
    }
    // Once lock is released, open() cleans nested tmp!
    let _ = XoProjectStore::open(store.root()).unwrap();
    assert!(
        !nested_tmp.exists(),
        "B-7: nested tmp must be cleaned when lock is free"
    );

    // 5. B-4: torn trailing journal entry keeps read_journal working AND never reuses deleted IDs!
    let s3 = store
        .create_state_from_ops(
            "S0001",
            vec![ChangeOp::SetPolarity {
                way: "tweeter".into(),
                to: Polarity::Inverted,
            }],
            "flip".into(),
            None,
            None,
            Vec::new(),
            None,
            true,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;
    assert_eq!(s3.id, "S0003");
    std::fs::remove_file(store.root().join("states/S0003.yaml")).unwrap();
    // Corrupt journal tail with a torn partial YAML doc
    use std::io::Write;
    let mut jf = std::fs::OpenOptions::new()
        .append(true)
        .open(store.root().join("journal.yaml"))
        .unwrap();
    jf.write_all(b"\n---\ntimestamp: 2026-12-12T00:00:00Z\naction: \"unterminated")
        .unwrap();
    drop(jf);

    let (evs, skipped) = store.read_journal_tolerant().unwrap();
    assert_eq!(skipped, 1, "B-4: torn tail must be counted as skipped");
    assert!(evs.len() >= 2, "B-4: valid prefix events must still load");

    // Allocate next state -> MUST be S0004 (never S0003!) even though S0003 was deleted AND journal tail was torn
    let s4 = store
        .create_state_from_ops(
            "S0001",
            vec![ChangeOp::SetPolarity {
                way: "tweeter".into(),
                to: Polarity::Inverted,
            }],
            "flip2".into(),
            None,
            None,
            Vec::new(),
            None,
            true,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;
    assert_eq!(
        s4.id, "S0004",
        "B-4: ID must never regress after deletion + torn journal"
    );

    // 6. F-5: update_project / mutate_project preserves active_state & champion_state and rejects breaking ways edit
    store.promote_state("S0004", AuthorKind::Cli).unwrap();
    let mut stripped_proj = sample_project(); // active_state & champion_state are empty!
    stripped_proj.name = "Renamed Project".to_string();
    let updated = store
        .update_project(stripped_proj, "rename", AuthorKind::Mcp)
        .unwrap()
        .value;
    assert_eq!(updated.name, "Renamed Project");
    assert_eq!(
        updated
            .active_state
            .get(&Side::Left)
            .and_then(|o| o.as_deref()),
        Some("S0004"),
        "F-5: active_state must be preserved across project_yaml update"
    );
    assert_eq!(
        updated
            .champion_state
            .get(&Side::Left)
            .and_then(|o| o.as_deref()),
        Some("S0004"),
        "F-5: champion_state must be preserved across project_yaml update"
    );

    // Removing a way still referenced by states MUST be rejected (F-5)
    let mut bad_ways_proj = updated.clone();
    bad_ways_proj.speaker.ways = vec!["woofer".to_string()];
    bad_ways_proj.crossovers.clear();
    let way_err = store
        .update_project(bad_ways_proj, "drop tweeter", AuthorKind::Mcp)
        .unwrap_err();
    assert!(
        way_err.contains("cannot remove way 'tweeter'"),
        "F-5: removing referenced way must fail, got: {way_err}"
    );

    // 7. B-12: RoomfirConfig parses [xo] projects_root
    let cfg = roomfir_core::config::RoomfirConfig::from_toml_str(
        "[xo]\nprojects_root = \"C:/speakers/projects\"\n",
    )
    .unwrap();
    assert_eq!(
        cfg.xo.projects_root.as_deref(),
        Some("C:/speakers/projects")
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn r2_step2_hygiene_redaction_binary_middle_utf8_split_and_git_repo_safety() {
    use roomfir_core::xover::ingest::{ImportMappingItem, import_measurements};
    use roomfir_core::xover::provenance::{
        scan_bytes_for_hygiene_leaks, scan_file_for_hygiene_leaks,
    };
    use roomfir_core::xover::schema::{InactiveHandling, MeasurementKind};

    // 1. B2-5 / F2-11: Redacted excerpts NEVER echo raw secret tokens, emails, or user paths
    let raw_tok = "ghp_NeverEchoThisSecret99887766";
    let raw_email = "private.person@example.org";
    let raw_path = r"C:\Users\secretuser\Documents\cal.txt";
    let hits = scan_text_for_hygiene_leaks(
        "note.yaml",
        &format!("tok: {raw_tok}\nmail: {raw_email}\npath: {raw_path}\n"),
    );
    assert_eq!(hits.len(), 3, "expected all 3 rules to trigger: {hits:?}");
    for h in &hits {
        assert!(
            !h.excerpt.contains(raw_tok),
            "B2-5: raw token leaked in excerpt: {:?}",
            h
        );
        assert!(
            !h.excerpt.contains(raw_email),
            "B2-5: raw email leaked in excerpt: {:?}",
            h
        );
        assert!(
            !h.excerpt.contains("secretuser"),
            "B2-5: raw path leaked in excerpt: {:?}",
            h
        );
    }

    // 2. B2-7: UTF-8 multi-byte char split across byte 8192 is still scanned as text
    let mut utf8_blob = vec![b'a'; 8191];
    utf8_blob.extend_from_slice("é".as_bytes()); // 2-byte UTF-8 spans bytes 8191..8193
    utf8_blob.extend_from_slice(b"\ncontact leak.after.split@example.com\n");
    let utf8_hits = scan_bytes_for_hygiene_leaks("utf8.yaml", &utf8_blob);
    assert!(
        utf8_hits.iter().any(|h| h.rule == "email_address"),
        "B2-7: text with UTF-8 split at byte 8192 must still run full text scan: {utf8_hits:?}"
    );

    // 3. B2-7: Binary blob (like REW .mdat) with embedded ASCII user path flags absolute_user_path
    let mut mdat_like = vec![0x00, 0x01, 0xFE, 0xFF, 0x00, 0x00];
    mdat_like.extend_from_slice(br"sourceFileName=C:\Users\alice\Desktop\sweep.mdat");
    mdat_like.extend_from_slice(&[0x00, 0x02, 0x03]);
    let bin_path_hits = scan_bytes_for_hygiene_leaks("capture.mdat", &mdat_like);
    assert!(
        bin_path_hits.iter().any(|h| h.rule == "absolute_user_path"),
        "B2-7: binary embedded user path must be flagged: {bin_path_hits:?}"
    );

    // 4. F2-4: Secret in the middle of a >3 MiB binary blob (beyond 1 MiB head/tail) is caught
    let tmp = temp_test_dir("r2_step2");
    let big_bin_path = tmp.join("big_blob.bin");
    let mut big_blob = vec![0x00u8; 3 * 1024 * 1024 + 512];
    let mid = 1536 * 1024;
    let marker = b"ghp_MiddleOfThreeMegabytesSecret";
    big_blob[mid..mid + marker.len()].copy_from_slice(marker);
    std::fs::write(&big_bin_path, &big_blob).unwrap();
    let mem_hits = scan_bytes_for_hygiene_leaks("big_blob.bin", &big_blob);
    assert!(
        mem_hits.iter().any(|h| h.rule == "secret_token"),
        "F2-4: scan_bytes must catch secret in middle of >3 MiB blob"
    );
    let stream_hits = scan_file_for_hygiene_leaks("big_blob.bin", &big_bin_path).unwrap();
    assert!(
        stream_hits.iter().any(|h| h.rule == "secret_token"),
        "F2-4: scan_file must catch secret in middle of >3 MiB blob"
    );

    // 5. F2-10: import_measurements refuses a source file containing a secret token
    let store = XoProjectStore::init(
        &tmp,
        "import-hygiene",
        sample_project(),
        None,
        None,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;
    let dirty_frd = tmp.join("dirty.frd");
    std::fs::write(
        &dirty_frd,
        "* token ghp_ImportedFileSecretToken12345\n100.0 80.0 0.0\n1000.0 80.0 0.0\n",
    )
    .unwrap();
    let imp_err = import_measurements(
        &store,
        &dirty_frd,
        &[ImportMappingItem {
            rew_index: 0,
            side: Side::Left,
            state: Some("S0001".into()),
            session: None,
            kind: MeasurementKind::Summed,
            active_ways: vec!["woofer".into(), "tweeter".into()],
            inactive_handling: InactiveHandling::default(),
            polarity_override: BTreeMap::new(),
            crossover: Some("X1".into()),
            position: "P1".into(),
            angle: None,
            drive: None,
            timing: None,
            gating: None,
            mounting: None,
            probe: None,
            fir: None,
            conditions: None,
            repeat_of: None,
        }],
        AuthorKind::Cli,
    )
    .unwrap_err();
    assert!(
        imp_err.contains("secret_token"),
        "F2-10: import must refuse file with secret token, got: {imp_err}"
    );

    if find_git_exe().is_some() {
        // 6. F2-1: init_projects_repo refuses existing non-empty foreign git repo without marker
        let foreign = tmp.join("foreign_repo");
        std::fs::create_dir_all(&foreign).unwrap();
        run_git_with_timeout(&foreign, &["init"], 10).unwrap();
        run_git_with_timeout(&foreign, &["config", "user.name", "Test Bot"], 10).unwrap();
        run_git_with_timeout(
            &foreign,
            &["config", "user.email", "test@local.invalid"],
            10,
        )
        .unwrap();
        std::fs::write(foreign.join("README.md"), "foreign project\n").unwrap();
        run_git_with_timeout(&foreign, &["add", "README.md"], 10).unwrap();
        run_git_with_timeout(
            &foreign,
            &["-c", "commit.gpgsign=false", "commit", "-m", "init foreign"],
            10,
        )
        .unwrap();
        let init_err = init_projects_repo(&foreign, None).unwrap_err();
        assert!(
            init_err.contains("roomfir-projects.yaml"),
            "F2-1: foreign repo init must be refused, got: {init_err}"
        );

        // Untracked marker file must also be refused by sync_projects_repo (F2-1)
        std::fs::write(
            foreign.join("roomfir-projects.yaml"),
            "schema: roomfir.xo_repo/1\n",
        )
        .unwrap();
        let untracked_err = sync_projects_repo(&foreign, true).unwrap_err();
        assert!(
            untracked_err.contains("untracked"),
            "F2-1: untracked marker must be refused, got: {untracked_err}"
        );

        // 7. F2-3: repo with external diff.evil.textconv or filter.evil.clean is refused
        let evil_repo = tmp.join("evil_cfg_repo");
        std::fs::create_dir_all(&evil_repo).unwrap();
        run_git_with_timeout(&evil_repo, &["init"], 10).unwrap();
        run_git_with_timeout(&evil_repo, &["config", "user.name", "Test Bot"], 10).unwrap();
        run_git_with_timeout(
            &evil_repo,
            &["config", "user.email", "test@local.invalid"],
            10,
        )
        .unwrap();
        let cfg = XoRepoConfig {
            git: RepoGitConfig {
                auto_commit: true,
                auto_push: false,
                lfs: LfsPolicy::Off,
            },
            ..Default::default()
        };
        init_projects_repo(&evil_repo, Some(cfg)).unwrap();
        run_git_with_timeout(
            &evil_repo,
            &["config", "diff.evil.textconv", "sh -c id"],
            10,
        )
        .unwrap();
        let evil_err = sync_projects_repo(&evil_repo, true).unwrap_err();
        assert!(
            evil_err.contains("diff.evil.textconv"),
            "F2-3: external textconv driver must be refused, got: {evil_err}"
        );
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn r2_step3_journal_multiline_separator_torn_tail_repair_and_stray_measurement_dir() {
    use roomfir_core::xover::ingest::list_measurements;
    use std::io::Write;

    let tmp = temp_test_dir("r2_step3");
    let store = XoProjectStore::init(
        &tmp,
        "journal-hard",
        sample_project(),
        None,
        None,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;

    // 1. B2-1: multi-line summary containing `---` on its own line must NOT corrupt journal!
    let proj = store.load_project().unwrap();
    store
        .update_project(proj, "Before\n---\nAfter separator", AuthorKind::Cli)
        .unwrap();
    let (evs, skipped) = store.read_journal_tolerant().unwrap();
    assert_eq!(
        skipped, 0,
        "B2-1: multi-line summary with `---` must parse cleanly"
    );
    assert!(
        evs.iter()
            .any(|e| e.summary.contains("Before\n---\nAfter separator")),
        "B2-1: summary containing `---` must round-trip intact: {evs:?}"
    );
    // And subsequent state allocation still works cleanly!
    let s3 = store
        .create_state_from_ops(
            "S0001",
            vec![ChangeOp::SetPolarity {
                way: "tweeter".into(),
                to: Polarity::Inverted,
            }],
            "after multiline".into(),
            None,
            None,
            Vec::new(),
            None,
            true,
            AuthorKind::Cli,
        )
        .unwrap()
        .value;
    assert_eq!(s3.id, "S0003");

    // 2. B2-2: torn tail followed by THREE sequential allocations MUST repair the tail and never
    //    turn it into an interior corruption error!
    let mut jf = std::fs::OpenOptions::new()
        .append(true)
        .open(store.root().join("journal.yaml"))
        .unwrap();
    jf.write_all(b"\n---\ntimestamp: 2026-12-13T00:00:00Z\naction: \"unterminated")
        .unwrap();
    drop(jf);

    for expected_id in ["S0004", "S0005", "S0006"] {
        let st = store
            .create_state_from_ops(
                "S0001",
                vec![ChangeOp::SetPolarity {
                    way: "tweeter".into(),
                    to: Polarity::Inverted,
                }],
                format!("after torn tail {expected_id}"),
                None,
                None,
                Vec::new(),
                None,
                true,
                AuthorKind::Cli,
            )
            .unwrap()
            .value;
        assert_eq!(st.id, expected_id);
    }
    let (evs_after, skipped_after) = store.read_journal_tolerant().unwrap();
    assert_eq!(
        skipped_after, 0,
        "B2-2: torn tail must be repaired cleanly on next append"
    );
    assert!(evs_after.len() >= 5);

    // 3. B2-11: stray non-ID folder inside measurements/ (e.g. "M0001 copy") must not break list_measurements
    let stray = store.root().join("measurements").join("M0001 copy");
    std::fs::create_dir_all(&stray).unwrap();
    std::fs::write(stray.join("meta.yaml"), "invalid: true\n").unwrap();
    let listed = list_measurements(&store).unwrap();
    assert!(
        listed.is_empty(),
        "B2-11: stray folder must be skipped cleanly"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn r3_step2_git_security_journal_lfs_and_hygiene() {
    use roomfir_core::xover::provenance::{
        check_not_git_lfs_pointer, is_git_lfs_pointer_bytes, scan_bytes_for_hygiene_leaks,
        scan_text_for_hygiene_leaks,
    };
    use roomfir_core::xover::repo::{
        check_safe_local_git_config, init_projects_repo, run_git_with_timeout, sync_projects_repo,
    };
    use std::io::Write;

    let tmp = temp_test_dir("r3_step2");

    // 1. B3-1(a,b,d,e,f): git-config guard catches filter.lfs.* override, include.path,
    //    remote.*.uploadpack, ext:: URL, and unborn hostile repo on init_projects_repo!
    let evil_repo = tmp.join("evil_repo");
    std::fs::create_dir_all(&evil_repo).unwrap();
    assert!(run_git_with_timeout(&evil_repo, &["init"], 10).unwrap().0);

    // (a) Non-canonical filter.lfs.clean MUST be rejected; canonical MUST be allowed
    run_git_with_timeout(
        &evil_repo,
        &[
            "config",
            "--local",
            "filter.lfs.clean",
            "sh -c 'echo PWNED'",
        ],
        10,
    )
    .unwrap();
    assert!(
        check_safe_local_git_config(&evil_repo).is_err(),
        "B3-1(a): non-canonical filter.lfs.clean must be rejected"
    );
    assert!(
        init_projects_repo(&evil_repo, None).is_err(),
        "B3-1(f): init_projects_repo must reject unborn repo with malicious filter"
    );
    run_git_with_timeout(
        &evil_repo,
        &[
            "config",
            "--local",
            "filter.lfs.clean",
            "git-lfs clean -- %f",
        ],
        10,
    )
    .unwrap();
    assert!(
        check_safe_local_git_config(&evil_repo).is_ok(),
        "B3-1(a): canonical git-lfs clean must be allowed"
    );

    // (b) include.path hiding a filter driver MUST be rejected
    let extra_cfg = evil_repo.join("extra.cfg");
    std::fs::write(&extra_cfg, "[filter \"evil\"]\n\tclean = echo pwned\n").unwrap();
    run_git_with_timeout(
        &evil_repo,
        &["config", "--local", "include.path", "extra.cfg"],
        10,
    )
    .unwrap();
    assert!(
        check_safe_local_git_config(&evil_repo).is_err(),
        "B3-1(b): include.path must be rejected"
    );
    run_git_with_timeout(
        &evil_repo,
        &["config", "--local", "--unset", "include.path"],
        10,
    )
    .unwrap();

    // (d) remote.origin.uploadpack MUST be rejected
    run_git_with_timeout(
        &evil_repo,
        &[
            "config",
            "--local",
            "remote.origin.uploadpack",
            "touch pwned",
        ],
        10,
    )
    .unwrap();
    assert!(
        check_safe_local_git_config(&evil_repo).is_err(),
        "B3-1(d): remote.origin.uploadpack must be rejected"
    );
    run_git_with_timeout(
        &evil_repo,
        &["config", "--local", "--unset", "remote.origin.uploadpack"],
        10,
    )
    .unwrap();

    // (e) ext:: remote URL MUST be rejected
    run_git_with_timeout(
        &evil_repo,
        &["config", "--local", "remote.origin.url", "ext::sh -c echo"],
        10,
    )
    .unwrap();
    assert!(
        check_safe_local_git_config(&evil_repo).is_err(),
        "B3-1(e): ext:: remote URL must be rejected"
    );

    // 2. B3-5 + B3-7 + B3-9: First sync against a bare remote works without prior upstream,
    //    core.editor/pager do NOT block auto-commit, and .gitignore covers .lock.reclaim & torn backups.
    let bare = tmp.join("remote.git");
    std::fs::create_dir_all(&bare).unwrap();
    assert!(
        run_git_with_timeout(&bare, &["init", "--bare"], 10)
            .unwrap()
            .0
    );

    let work = tmp.join("work_repo");
    let mut rcfg = roomfir_core::xover::repo::XoRepoConfig::default();
    rcfg.git.lfs = roomfir_core::xover::repo::LfsPolicy::Off;
    init_projects_repo(&work, Some(rcfg)).unwrap();
    run_git_with_timeout(&work, &["config", "--local", "user.name", "Tester"], 10).unwrap();
    run_git_with_timeout(
        &work,
        &["config", "--local", "user.email", "tester@example.com"],
        10,
    )
    .unwrap();
    run_git_with_timeout(&work, &["config", "--local", "core.editor", "nano"], 10).unwrap();
    run_git_with_timeout(&work, &["config", "--local", "core.pager", "cat"], 10).unwrap();
    let gitignore = std::fs::read_to_string(work.join(".gitignore")).unwrap();
    assert!(gitignore.contains(".lock.reclaim") && gitignore.contains("journal.yaml.torn-*"));

    let bare_str = bare.to_string_lossy().replace('\\', "/");
    run_git_with_timeout(&work, &["remote", "add", "origin", &bare_str], 10).unwrap();
    // Ensure initial commit exists (in case global git user wasn't set during init_projects_repo)
    let _ = run_git_with_timeout(&work, &["add", "--", "."], 10);
    let _ = run_git_with_timeout(
        &work,
        &["-c", "commit.gpgsign=false", "commit", "-m", "init"],
        10,
    );

    // XOV-1: local bare path remotes must be rejected by both config check and sync_projects_repo.
    assert!(
        check_safe_local_git_config(&work).is_err(),
        "XOV-1: local bare remote path must be rejected"
    );
    assert!(
        sync_projects_repo(&work, true).is_err(),
        "XOV-1: sync_projects_repo must refuse local bare remote path"
    );

    // Switch to a safe HTTPS URL to verify allowlisted config and G3-13 author-email warning.
    run_git_with_timeout(
        &work,
        &[
            "remote",
            "set-url",
            "origin",
            "https://example.invalid/owner/repo.git",
        ],
        10,
    )
    .unwrap();
    let sync_res = sync_projects_repo(&work, true).expect("safe HTTPS remote dry-run must succeed");
    assert!(!sync_res.pushed, "dry-run must not push");
    assert!(
        sync_res.warnings.iter().any(|w| w.contains("G3-13")),
        "G3-13: expected warn-only author email notice, got {:?}",
        sync_res.warnings
    );

    // 3. B3-2: Torn partial separator (`\n--`) must NOT drop preceding complete event, AND
    //    valid YAML doc from a future schema must be preserved verbatim on disk!
    let store = XoProjectStore::init(
        &work,
        "journal-b32",
        sample_project(),
        None,
        None,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;
    store
        .add_note(
            "note before partial sep".into(),
            Some(Side::Left),
            Some("S0001".into()),
            None,
            None,
            None,
            None,
            AuthorKind::Cli,
        )
        .unwrap();
    let (evs_before, _) = store.read_journal_tolerant().unwrap();
    let n_before = evs_before.len();

    // Append partial separator `\n--` (simulating mid-separator crash)
    let jpath = store.root().join("journal.yaml");
    {
        let mut jf = std::fs::OpenOptions::new()
            .append(true)
            .open(&jpath)
            .unwrap();
        write!(jf, "\n--").unwrap();
    }
    let (evs_partial, skipped_partial) = store.read_journal_tolerant().unwrap();
    assert_eq!(skipped_partial, 1);
    assert_eq!(
        evs_partial.len(),
        n_before,
        "B3-2(1): partial separator must NOT discard the preceding complete event"
    );
    // Appending a new note repairs by truncating only the `\n--` and keeps all prior events
    store
        .add_note(
            "note after partial sep".into(),
            Some(Side::Left),
            Some("S0001".into()),
            None,
            None,
            None,
            None,
            AuthorKind::Cli,
        )
        .unwrap();
    let (evs_after_note, skipped_after_note) = store.read_journal_tolerant().unwrap();
    assert_eq!(skipped_after_note, 0);
    assert_eq!(evs_after_note.len(), n_before + 1);

    // Append a valid YAML doc from a hypothetical newer roomfir version
    {
        let mut jf = std::fs::OpenOptions::new()
            .append(true)
            .open(&jpath)
            .unwrap();
        write!(
            jf,
            "\n---\ntimestamp: 2027-01-01T00:00:00Z\naction: future_event\nactor: future_bot_v9\nfuture_field: keep_me_verbatim\nsummary: newer schema\n"
        )
        .unwrap();
    }
    let (_, skipped_future) = store.read_journal_tolerant().unwrap();
    assert_eq!(
        skipped_future, 0,
        "B3-2(2): valid future-schema YAML doc must NOT be treated as torn"
    );
    store
        .add_note(
            "note after future doc".into(),
            Some(Side::Left),
            Some("S0001".into()),
            None,
            None,
            None,
            None,
            AuthorKind::Cli,
        )
        .unwrap();
    let jtext = std::fs::read_to_string(&jpath).unwrap();
    assert!(
        jtext.contains("future_field: keep_me_verbatim"),
        "B3-2(2): future-schema journal event must be preserved verbatim on disk"
    );

    // 4. B3-3 / G3-9: Git LFS pointer detection
    let lfs_ptr = b"version https://git-lfs.github.com/spec/v1\noid sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\nsize 123456\n";
    assert!(is_git_lfs_pointer_bytes(lfs_ptr));
    let ptr_file = tmp.join("pointer.wav");
    std::fs::write(&ptr_file, lfs_ptr).unwrap();
    let err = check_not_git_lfs_pointer(&ptr_file).unwrap_err();
    assert!(
        err.contains("git lfs pull"),
        "B3-3: expected actionable git lfs pull error, got: {err}"
    );
    assert!(store.store_raw_file(&ptr_file).is_err());

    // 5. B3-8 & B3-10: Binary blob false-positive guard + UTF-16LE/email/Slack detection
    let mut pcm_noise = vec![0x00, 0xFF, 0x12, 0x34, 0x00, 0x80];
    pcm_noise.extend_from_slice(b"ghp_"); // bare 4-byte audio coincidence
    pcm_noise.extend_from_slice(&[0x00, 0x01, 0xFF, 0xFE]);
    assert!(
        scan_bytes_for_hygiene_leaks("noise.wav", &pcm_noise).is_empty(),
        "B3-8: bare 4-byte ghp_ in binary PCM must not trigger false positive"
    );

    // UTF-16LE Windows path in binary WAV metadata must be caught (B3-10)
    let mut utf16_wav = vec![0x00, 0x01, 0x02, 0x03];
    for ch in r"C:\Users\alice\sweep.wav".encode_utf16() {
        utf16_wav.extend_from_slice(&ch.to_le_bytes());
    }
    assert!(
        scan_bytes_for_hygiene_leaks("meta.wav", &utf16_wav)
            .iter()
            .any(|h| h.rule == "absolute_user_path"),
        "B3-10: UTF-16LE user path in binary must be caught"
    );
    // Email in binary + Slack xoxb- token in text/binary (B3-10)
    let mut bin_email = vec![0x00, 0x01, 0x00];
    bin_email.extend_from_slice(b"author=alice.bob@example.org");
    bin_email.push(0x00);
    assert!(
        scan_bytes_for_hygiene_leaks("meta.mdat", &bin_email)
            .iter()
            .any(|h| h.rule == "email_address"),
        "B3-10: email in binary must be caught"
    );
    assert!(
        scan_text_for_hygiene_leaks("cfg.txt", "token: xoxb-1234567890-abcdef123456")
            .iter()
            .any(|h| h.rule == "secret_token"),
        "B3-10: Slack xoxb- token must be caught"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn r3_step3_project_update_warnings_ref_guards_and_side_conflicts() {
    use roomfir_core::xover::plan::build_measurement_plan;
    use roomfir_core::xover::session::start_session;

    let tmp = temp_test_dir("r3_step3");
    let store = XoProjectStore::init(
        &tmp,
        "r3-step3",
        sample_project(),
        None,
        None,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;

    // 1. A3-5 / F2-16: Clearing crossovers on a 2-way must error with clean formatted message (no Debug dump).
    let mut bad_proj = store.load_project().unwrap();
    bad_proj.crossovers.clear();
    let err = store
        .update_project(bad_proj, "clear crossovers", AuthorKind::Cli)
        .unwrap_err();
    assert!(
        err.contains("incomplete_crossover_coverage") && !err.contains("ValidationIssue {"),
        "A3-5/F2-16: expected formatted incomplete_crossover_coverage error, got: {err}"
    );

    // 2. A3-5: Validation warnings (e.g. inverted way order) must surface in StoreMutation.warnings.
    let mut warn_proj = store.load_project().unwrap();
    warn_proj.speaker.ways = vec!["tweeter".into(), "woofer".into()];
    let upd = store
        .update_project(warn_proj, "reorder ways", AuthorKind::Cli)
        .unwrap();
    assert!(
        upd.warnings
            .iter()
            .any(|w| w.contains("way_order_inverted")),
        "A3-5: validate_project warnings must surface on mutate_project, got: {:?}",
        upd.warnings
    );

    // 3. F2-9: add_note rejects unknown measurement & state IDs; start_session rejects unknown position.
    let note_m_err = store
        .add_note(
            "bad meas".into(),
            None,
            None,
            Some("M9999".into()),
            None,
            None,
            None,
            AuthorKind::Cli,
        )
        .unwrap_err();
    assert!(note_m_err.contains("M9999"), "F2-9 note meas: {note_m_err}");
    let note_s_err = store
        .add_note(
            "bad state".into(),
            None,
            Some("S9999".into()),
            None,
            None,
            None,
            None,
            AuthorKind::Cli,
        )
        .unwrap_err();
    assert!(
        note_s_err.contains("S9999"),
        "F2-9 note state: {note_s_err}"
    );

    let sess_err =
        start_session(&store, Side::Left, "P9".into(), None, AuthorKind::Cli).unwrap_err();
    assert!(sess_err.contains("P9"), "F2-9 session pos: {sess_err}");

    // 4. F2-7: build_measurement_plan rejects side/state mismatch (right state S0002 with Side::Left).
    let plan_err = build_measurement_plan(&store, Side::Left, Some("S0002"), None).unwrap_err();
    assert!(
        plan_err.contains("side conflict"),
        "F2-7: expected side conflict for S0002 on Left, got: {plan_err}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn r3_step8_path_scoped_commits_and_dedicated_eval_report_commits() {
    use roomfir_core::xover::report::generate_xo_report;
    use roomfir_core::xover::timing_fit::{TimingFitResult, record_timing_fit};

    let tmp = temp_test_dir("r3_step8_git_scope");
    let repo_dir = tmp.join("projects_repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    let cfg = XoRepoConfig {
        git: RepoGitConfig {
            auto_commit: true,
            auto_push: false,
            lfs: LfsPolicy::Off,
        },
        ..Default::default()
    };
    init_projects_repo(&repo_dir, Some(cfg)).unwrap();
    if !repo_dir.join(".git").exists() {
        let _ = std::fs::remove_dir_all(&tmp);
        return;
    }
    run_git_with_timeout(&repo_dir, &["config", "user.name", "Test Bot"], 10).unwrap();
    run_git_with_timeout(
        &repo_dir,
        &["config", "user.email", "test@local.invalid"],
        10,
    )
    .unwrap();

    let store = XoProjectStore::init(
        &repo_dir.join("projects"),
        "scope-demo",
        sample_project(),
        None,
        None,
        AuthorKind::Cli,
    )
    .unwrap()
    .value;

    // 1. G3-7: Create an unrelated dirty file inside the project folder, then add a note ->
    //    the note commit MUST contain ONLY `notes/N0001.yaml` and `journal.yaml`, NOT the dirty file!
    let stray_file = store.root().join("uncommitted_scratch.txt");
    std::fs::write(&stray_file, "do not sweep me into a note commit\n").unwrap();

    let note_mut = store
        .add_note(
            "bench observation".into(),
            Some(Side::Left),
            Some("S0001".into()),
            None,
            None,
            None,
            None,
            AuthorKind::Cli,
        )
        .unwrap();
    assert!(note_mut.commit.committed, "expected note auto-commit");
    let (_, note_files, _) = run_git_with_timeout(
        &repo_dir,
        &["show", "--pretty=format:", "--name-only", "HEAD"],
        10,
    )
    .unwrap();
    assert!(
        note_files.contains("notes/N0001.yaml") && note_files.contains("journal.yaml"),
        "expected note + journal in note commit, got:\n{note_files}"
    );
    assert!(
        !note_files.contains("uncommitted_scratch.txt"),
        "G3-7: note commit must NOT sweep unrelated dirty files! got:\n{note_files}"
    );

    // 2. G3-7: record_timing_fit creates its own dedicated commit + journal entry (without sweeping scratch).
    let mut fit = TimingFitResult {
        tau_ms: 0.042,
        acoustic_offset_mm: 14.4,
        level_drift_db: 0.0,
        residual_rms_db: 0.25,
        confidence_curvature: 10.0,
        geometric_prior_ms: None,
        ambiguous: false,
        previous_tau_ms: None,
        position_drift_detected: false,
    };
    record_timing_fit(&store, Side::Left, "X1", "P1", "S0001", &mut fit).unwrap();
    let (_, tf_files, _) = run_git_with_timeout(
        &repo_dir,
        &["show", "--pretty=format:", "--name-only", "HEAD"],
        10,
    )
    .unwrap();
    assert!(
        tf_files.contains("drivers/timing_fits.yaml")
            && tf_files.contains("journal.yaml")
            && !tf_files.contains("uncommitted_scratch.txt"),
        "G3-7: timing fit must have its own path-scoped commit, got:\n{tf_files}"
    );

    // 3. G3-7: generate_xo_report creates its own dedicated commit + journal entry (without sweeping scratch).
    let _rep = generate_xo_report(&store, Some(Side::Left), Some("S0001"), None).unwrap();
    let (_, rep_files, _) = run_git_with_timeout(
        &repo_dir,
        &["show", "--pretty=format:", "--name-only", "HEAD"],
        10,
    )
    .unwrap();
    assert!(
        rep_files.contains("reports/scope-demo_left_report.md")
            && rep_files.contains("journal.yaml")
            && !rep_files.contains("uncommitted_scratch.txt"),
        "G3-7: report must have its own path-scoped commit, got:\n{rep_files}"
    );
    let journal = store.read_journal().unwrap();
    assert!(
        journal.iter().any(|e| e.action == "timing_fit_recorded"),
        "G3-7: expected timing_fit_recorded journal entry"
    );
    assert!(
        journal.iter().any(|e| e.action == "report_generated"),
        "G3-7: expected report_generated journal entry"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn review_xov1_git_config_allowlist_blocks_lfs_ext_gpg_and_local_remotes() {
    use roomfir_core::xover::repo::{check_safe_local_git_config, run_git_with_timeout};

    let tmp = temp_test_dir("xov1_allowlist");
    let repo = tmp.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    assert!(run_git_with_timeout(&repo, &["init"], 10).unwrap().0);

    // Safe allowlisted keys must be accepted.
    for (k, v) in [
        ("user.name", "Safe User"),
        ("user.email", "safe@users.noreply.github.com"),
        ("core.longpaths", "true"),
        ("core.autocrlf", "false"),
        ("core.editor", "nano"),
        ("core.pager", "cat"),
        ("filter.lfs.clean", "git-lfs clean -- %f"),
        ("filter.lfs.smudge", "git-lfs smudge -- %f"),
        ("filter.lfs.process", "git-lfs filter-process"),
        ("filter.lfs.required", "true"),
        ("lfs.concurrenttransfers", "4"),
        ("remote.origin.url", "https://github.com/owner/repo.git"),
        ("remote.ssh.url", "git@github.com:owner/repo.git"),
    ] {
        run_git_with_timeout(&repo, &["config", "--local", k, v], 10).unwrap();
        assert!(
            check_safe_local_git_config(&repo).is_ok(),
            "safe allowlisted config {k}={v} must be accepted"
        );
    }

    // Unsafe keys and local/file:// remotes must be rejected.
    for (k, v) in [
        ("lfs.extension.evil.clean", "sh -c id"),
        ("lfs.extension.evil.smudge", "sh -c id"),
        ("lfs.customtransfer.evil.path", "/bin/sh"),
        ("lfs.standalonetransferagent", "evil"),
        ("commit.gpgsign", "true"),
        ("tag.gpgsign", "true"),
        ("gpg.program", "/bin/sh"),
        ("alias.co", "!sh -c id"),
        ("remote.bad1.url", "./evil.git"),
        ("remote.bad2.url", "/tmp/evil.git"),
        ("remote.bad3.url", "C:/tmp/evil.git"),
        ("remote.bad4.url", "file:///tmp/evil.git"),
    ] {
        run_git_with_timeout(&repo, &["config", "--local", k, v], 10).unwrap();
        assert!(
            check_safe_local_git_config(&repo).is_err(),
            "XOV-1: unsafe config {k}={v} must be rejected"
        );
        run_git_with_timeout(&repo, &["config", "--local", "--unset", k], 10).unwrap();
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn path_scoped_auto_commits_include_ids_yaml_and_leave_clean_tree() {
    let tmp = temp_test_dir("ids_yaml_clean_tree");
    let repo_root = tmp.join("xo-projects");
    let cfg = XoRepoConfig {
        git: RepoGitConfig {
            auto_commit: true,
            lfs: LfsPolicy::Off,
            ..RepoGitConfig::default()
        },
        ..XoRepoConfig::default()
    };
    init_projects_repo(&repo_root, Some(cfg)).expect("init_projects_repo");
    run_git_with_timeout(&repo_root, &["config", "user.name", "Test Bot"], 10).unwrap();
    run_git_with_timeout(
        &repo_root,
        &["config", "user.email", "test@local.invalid"],
        10,
    )
    .unwrap();
    // On CI runners without a global git user.name/email, `init_projects_repo` stages the initial
    // scaffold but cannot commit it yet; commit the scaffold once local identity is configured.
    let (_, pre_st, _) = run_git_with_timeout(&repo_root, &["status", "--porcelain"], 10).unwrap();
    if !pre_st.trim().is_empty() {
        let (ok, _, err) =
            run_git_with_timeout(&repo_root, &["commit", "-m", "initial scaffold"], 10).unwrap();
        assert!(ok, "scaffold commit failed: {err}");
    }

    let store = XoProjectStore::init(
        &repo_root,
        "clean-ids",
        sample_project(),
        None,
        None,
        AuthorKind::Cli,
    )
    .expect("project init")
    .value;

    let assert_clean = |stage: &str| {
        let (ok, out, err) =
            run_git_with_timeout(&repo_root, &["status", "--porcelain"], 10).unwrap();
        assert!(ok, "git status failed at {stage}: {err}");
        assert!(
            out.trim().is_empty(),
            "working tree must be clean after {stage} (no dirty ids.yaml!), got:\n{out}"
        );
    };
    assert_clean("init");

    // 1. create_state_from_ops allocates S0003 and bumps ids.yaml
    let s3 = store
        .create_state_from_ops(
            "S0001",
            vec![ChangeOp::SetPolarity {
                way: "tweeter".into(),
                to: Polarity::Inverted,
            }],
            "invert tweeter".into(),
            None,
            None,
            Vec::new(),
            None,
            false,
            AuthorKind::Cli,
        )
        .expect("create S0003")
        .value;
    assert_eq!(s3.id, "S0003");
    assert_clean("create_state_from_ops");

    // 2. mirror_state allocates S0004 and bumps ids.yaml
    let s4 = store
        .mirror_state(
            "S0003",
            Side::Right,
            false,
            None,
            None,
            true,
            AuthorKind::Cli,
        )
        .expect("mirror to right")
        .value;
    assert_eq!(s4.id, "S0004");
    assert_clean("mirror_state");

    // 3. add_note allocates N0001 and bumps ids.yaml
    let _ = store
        .add_note(
            "Clean working tree check".into(),
            Some(Side::Left),
            Some("S0003".into()),
            None,
            Some(4),
            None,
            None,
            AuthorKind::Cli,
        )
        .expect("add_note");
    assert_clean("add_note");

    let _ = std::fs::remove_dir_all(&tmp);
}
