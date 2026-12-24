// SPDX-License-Identifier: GPL-3.0-or-later
//! Review stage 3: roundtrip tests for the crossover project store (project/state YAML, notes,
//! sessions, multi-document journal) using generated edge-case strings and floats.

use std::path::{Path, PathBuf};

use roomfir_core::xover::provenance::NoteEntry;
use roomfir_core::xover::schema::{AuthorKind, MicPosition, Side, XoProject, XoState};
use roomfir_core::xover::session::{load_sessions, start_session};
use roomfir_core::xover::store::{XoProjectStore, parse_project_yaml, parse_state_yaml};

struct XorShift(u64);
impl XorShift {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

fn samples_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../samples/xo/example_2way.xoproj")
}

fn sample_project() -> XoProject {
    parse_project_yaml(&std::fs::read_to_string(samples_dir().join("project.yaml")).unwrap())
        .unwrap()
}

fn sample_state(id: &str) -> XoState {
    parse_state_yaml(
        &std::fs::read_to_string(samples_dir().join(format!("states/{id}.yaml"))).unwrap(),
    )
    .unwrap()
}

/// YAML-hostile strings: document markers, directives, flow/indicator characters, implicit typed
/// scalars, control and Unicode line-break characters, very long values.
fn yaml_nasty_strings() -> Vec<String> {
    vec![
        "---".into(),
        "...".into(),
        "a\n---\nb".into(),
        "a\n...\nb".into(),
        "%YAML 1.2".into(),
        "key: value".into(),
        "- item".into(),
        "# comment".into(),
        "&anchor *alias !tag".into(),
        "{flow: [1, 2]}".into(),
        "  leading and trailing spaces  ".into(),
        "trailing newline\n".into(),
        "\n\nleading newlines".into(),
        "crlf\r\nline".into(),
        "lone cr\rhere".into(),
        "tab\there".into(),
        "nul\u{0}byte".into(),
        "bell\u{7}esc\u{1b}del\u{7f}".into(),
        "nel\u{85}ls\u{2028}ps\u{2029}".into(),
        "\u{feff}bom first".into(),
        "null".into(),
        "~".into(),
        "yes".into(),
        "No".into(),
        "on".into(),
        "0x1F".into(),
        "0o17".into(),
        "1e3".into(),
        "-0".into(),
        ".nan".into(),
        "-.inf".into(),
        "2026-12-20".into(),
        "'single' \"double\" `back`".into(),
        "6.8µF Ω ü 🎧 𝄞".into(),
        "|".into(),
        ">".into(),
        "".into(),
        "x".repeat(20_000),
        format!("{}\n{}", "y".repeat(500), "z".repeat(500)),
    ]
}

fn assert_yaml_roundtrip<T>(v: &T, ctx: &str, parse: fn(&str) -> Result<T, String>)
where
    T: serde::Serialize + PartialEq + std::fmt::Debug,
{
    let y1 = serde_yaml::to_string(v).unwrap_or_else(|e| panic!("{ctx}: serialize: {e}"));
    let back = parse(&y1).unwrap_or_else(|e| panic!("{ctx}: parse: {e}\n{y1}"));
    assert_eq!(&back, v, "{ctx}: value changed\n{y1}");
    let y2 = serde_yaml::to_string(&back).unwrap();
    assert_eq!(y2, y1, "{ctx}: decode->encode not byte-equal");
}

#[test]
fn review_project_yaml_roundtrip_generated_strings_and_floats() {
    let strs = yaml_nasty_strings();
    let mut rng = XorShift::new(1);
    let floats = [
        0.0,
        -0.0,
        5e-324,
        f64::MIN_POSITIVE,
        1e300,
        f64::MAX,
        f64::MIN,
        0.1,
        1.0 / 3.0,
        2_200.000_000_000_1,
    ];
    for (i, s) in strs.iter().enumerate() {
        let mut p = sample_project();
        p.name = s.clone();
        p.description = Some(strs[rng.below(strs.len())].clone());
        p.crossovers[0].target_hz = floats[rng.below(floats.len())];
        p.goals.tolerance_db = floats[rng.below(floats.len())];
        p.measurement.reference_drive_vrms = floats[rng.below(floats.len())];
        // map keys with hostile content
        p.measurement.positions.insert(
            s.clone(),
            MicPosition {
                description: Some(s.clone()),
                distance_m: Some(floats[rng.below(floats.len())]),
                axis: Some(s.clone()),
                h_deg: Some(-0.0),
                v_deg: None,
                nearfield: true,
            },
        );
        let ctx = format!(
            "project case {i} ({:?})",
            s.chars().take(20).collect::<String>()
        );
        assert_yaml_roundtrip(&p, &ctx, parse_project_yaml);
        // -0.0 is preserved bit-exactly
        let y = serde_yaml::to_string(&p).unwrap();
        let back = parse_project_yaml(&y).unwrap();
        assert_eq!(
            back.measurement.positions[s].h_deg.map(f64::to_bits),
            Some((-0.0f64).to_bits()),
            "{ctx}: -0.0 sign lost"
        );
    }
}

#[test]
fn review_project_yaml_nonfinite_floats_roundtrip() {
    for v in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut p = sample_project();
        p.goals.tolerance_db = v;
        let y = serde_yaml::to_string(&p).unwrap();
        let back = parse_project_yaml(&y).unwrap_or_else(|e| panic!("{v}: {e}"));
        let b = back.goals.tolerance_db;
        assert!((v.is_nan() && b.is_nan()) || b == v, "{v} -> {b}");
    }
}

#[test]
fn review_state_yaml_roundtrip_generated_strings() {
    let strs = yaml_nasty_strings();
    let mut rng = XorShift::new(2);
    for (i, s) in strs.iter().enumerate() {
        let mut st = sample_state("S0001");
        st.title = s.clone();
        st.rationale = Some(strs[rng.below(strs.len())].clone());
        st.notes = Some(strs[rng.below(strs.len())].clone());
        st.tags = vec![s.clone(), String::new(), "baseline".into()];
        st.asymmetry_reason = Some(s.clone());
        let ctx = format!("state case {i}");
        assert_yaml_roundtrip(&st, &ctx, parse_state_yaml);
    }
    // The published sample states must decode->encode byte-stably too.
    for id in ["S0001", "S0002"] {
        let st = sample_state(id);
        assert_yaml_roundtrip(&st, id, parse_state_yaml);
    }
}

fn temp_root(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(
        format!(
            "roomfir_review_xo_{tag}_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        )
        .replace(['(', ')', ' '], "_"),
    );
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Strings accepted by the store (no path-like or hygiene-sensitive content) yet YAML-hostile.
fn store_safe_nasty() -> Vec<String> {
    vec![
        "a\n---\nb".into(),
        "...".into(),
        "%YAML 1.2".into(),
        "key: value # not a comment".into(),
        "  spaced  ".into(),
        "crlf\r\nline".into(),
        "nel\u{85}ls\u{2028}".into(),
        "\u{feff}bom".into(),
        "null".into(),
        "6.8µF Ω ü 🎧".into(),
        "x".repeat(5_000),
    ]
}

fn init_store(tag: &str, positions: &[String]) -> XoProjectStore {
    let root = temp_root(tag);
    let mut p = sample_project();
    for k in positions {
        p.measurement.positions.insert(
            k.clone(),
            MicPosition {
                description: Some(k.clone()),
                distance_m: Some(1.0),
                axis: None,
                h_deg: None,
                v_deg: None,
                nearfield: false,
            },
        );
    }
    XoProjectStore::init(
        &root,
        "review-rt",
        p,
        Some(sample_state("S0001")),
        Some(sample_state("S0002")),
        AuthorKind::Cli,
    )
    .unwrap_or_else(|e| panic!("init store: {e}"))
    .value
}

#[test]
fn review_store_notes_sessions_journal_roundtrip() {
    let nasty = store_safe_nasty();
    // Position keys with non-ASCII / YAML-hostile content (single-line only).
    let positions: Vec<String> = vec!["P-ü→seat".into(), "null".into(), "a: b".into(), "#1".into()];
    let store = init_store("notes", &positions);

    let mut expected_notes = Vec::new();
    for (i, text) in nasty.iter().enumerate() {
        let temp = [None, Some(-0.0), Some(5e-324), Some(f64::MAX), Some(23.5)][i % 5];
        let n = store
            .add_note(
                text.clone(),
                Some(Side::Left),
                Some("S0001".into()),
                None,
                Some(3),
                Some(text.clone()),
                temp,
                AuthorKind::Human,
            )
            .unwrap_or_else(|e| panic!("note {i}: {e}"))
            .value;
        expected_notes.push(n);
    }
    for n in &expected_notes {
        let y = std::fs::read_to_string(store.root().join("notes").join(format!("{}.yaml", n.id)))
            .unwrap();
        let back: NoteEntry = serde_yaml::from_str(&y).unwrap();
        assert_eq!(&back, n, "note {} roundtrip", n.id);
        assert_eq!(
            back.ambient_temp_c.map(f64::to_bits),
            n.ambient_temp_c.map(f64::to_bits)
        );
    }

    let mut sessions = Vec::new();
    for pos in &positions {
        sessions.push(
            start_session(
                &store,
                Side::Right,
                pos.clone(),
                Some(nasty[0].clone()),
                AuthorKind::Mcp,
            )
            .unwrap(),
        );
    }
    let idx = load_sessions(&store).unwrap();
    assert_eq!(idx.sessions, sessions, "sessions.yaml roundtrip");

    let (events, skipped) = store.read_journal_tolerant().unwrap();
    assert_eq!(skipped, 0);
    let notes_ev = events.iter().filter(|e| e.action == "note_added").count();
    let sess_ev: Vec<_> = events
        .iter()
        .filter(|e| e.action == "session_started")
        .collect();
    assert_eq!(
        notes_ev,
        nasty.len(),
        "every note_added event must read back"
    );
    assert_eq!(sess_ev.len(), positions.len());
    for (ev, pos) in sess_ev.iter().zip(positions.iter()) {
        assert!(
            ev.summary.contains(pos.as_str()),
            "session summary lost position {pos:?}: {:?}",
            ev.summary
        );
    }
}

#[test]
fn review_journal_torn_tail_repair_preserves_non_ascii_events() {
    // Torn-tail detection uses serde_yaml error byte offsets; make sure multi-byte UTF-8 in earlier
    // events neither panics nor truncates a complete event when the tail is repaired.
    let positions: Vec<String> = vec!["Sitz-ü→Ω🎧".into()];
    let store = init_store("torn", &positions);
    for _ in 0..3 {
        start_session(
            &store,
            Side::Left,
            positions[0].clone(),
            None,
            AuthorKind::Cli,
        )
        .unwrap();
    }
    let (before, skipped0) = store.read_journal_tolerant().unwrap();
    assert_eq!(skipped0, 0);
    let jp = store.root().join("journal.yaml");
    let mut text = std::fs::read_to_string(&jp).unwrap();
    text.push_str(
        "\n---\ntimestamp: '2026-12-20T00:00:00Z'\naction: [unterminated\nsummary: \"Ω🎧",
    );
    std::fs::write(&jp, &text).unwrap();
    let (torn, skipped) = store.read_journal_tolerant().unwrap();
    assert_eq!(skipped, 1, "torn tail must be detected");
    assert_eq!(torn, before, "complete events must all survive a torn tail");
    // Next append repairs the tail; all prior events + the new one must remain.
    store
        .add_note(
            "after repair ü".into(),
            None,
            None,
            None,
            None,
            None,
            None,
            AuthorKind::Cli,
        )
        .unwrap();
    let (after, skipped2) = store.read_journal_tolerant().unwrap();
    assert_eq!(skipped2, 0);
    assert_eq!(after.len(), before.len() + 1);
    assert_eq!(&after[..before.len()], &before[..]);
}
