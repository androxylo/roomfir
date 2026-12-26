// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Measurement source listing, name-pattern mapping helper, strict metadata validation,
//! D11 800 Hz tweeter floor & D10 LCR checks, and content-addressed import into
//! `measurements/Mxxxx/meta.yaml` (§6.1, §6.2, §6.7).

use std::collections::BTreeMap;
use std::path::Path;

use realfft::RealFftPlanner;
use serde::{Deserialize, Serialize};

use crate::io::fallback::{ImpedanceCurve, load_fr_txt, load_frd, load_ir_wav, load_zma};
use crate::io::mdat::load_mdat_entries;
use crate::io::{CalibrationState, Measurement};
use crate::xover::provenance::{
    JournalEvent, now_utc_iso8601, sanitize_basename, validate_rel_project_path, validate_xo_id,
};
use crate::xover::repo::{GitCommitOutcome, auto_commit_project_paths};
use crate::xover::schema::{
    AngleSpec, AuthorKind, ConditionsMeta, DriveSpec, DriverMounting, GatingMeta, InactiveHandling,
    MeasurementKind, MicMeta, Polarity, ProbeSpec, Side, SourceMeta, SweepMeta, TimingBasis,
    TimingMeta, XO_MEASUREMENT_SCHEMA, XoMeasurementMeta, XoProject, XoState,
};
use crate::xover::store::{ProjectLock, StoreMutation, XoProjectStore, atomic_write_str};
use crate::xover::units::QuantityKind;
use crate::xover::validate::validate_state;
use crate::xover::{TWEETER_MIN_SWEEP_HZ, is_tweeter_way};

type ValidatedImport<'a> = (
    &'a ImportMappingItem,
    &'a (usize, String, Option<String>, LoadedMeasurementData),
    BTreeMap<String, Polarity>,
    Vec<String>,
);

/// Heuristic mapping suggestion parsed from a measurement name (§6.2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposedMapping {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<Side>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<MeasurementKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_ways: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<String>,
}

/// Summary of one measurement entry inside a source file (`.mdat`, `.wav`, `.txt`, `.frd`, `.zma`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceEntrySummary {
    pub index: usize,
    pub name: String,
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate_hz: Option<u32>,
    pub has_ir: bool,
    pub has_fr: bool,
    pub has_impedance: bool,
    pub has_distortion: bool,
    pub has_timing_ref: bool,
    pub cal_state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freq_min_hz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freq_max_hz: Option<f64>,
    pub proposed: ProposedMapping,
}

/// One mapping specification submitted by the user/AI to import a source entry (§6.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportMappingItem {
    /// Entry index inside `.mdat` (defaults to 0 for single-entry files).
    #[serde(default, rename = "entry_index", alias = "rew_index")]
    pub rew_index: usize,
    pub side: Side,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    pub kind: MeasurementKind,
    pub active_ways: Vec<String>,
    #[serde(default)]
    pub inactive_handling: InactiveHandling,
    #[serde(default)]
    pub polarity_override: BTreeMap<String, Polarity>,
    #[serde(default)]
    pub crossover: Option<String>,
    pub position: String,
    #[serde(default)]
    pub angle: Option<AngleSpec>,
    #[serde(default)]
    pub drive: Option<DriveSpec>,
    #[serde(default)]
    pub timing: Option<TimingMeta>,
    #[serde(default)]
    pub gating: Option<GatingMeta>,
    #[serde(default)]
    pub mounting: Option<DriverMounting>,
    #[serde(default)]
    pub probe: Option<ProbeSpec>,
    #[serde(default)]
    pub fir: Option<String>,
    #[serde(default)]
    pub conditions: Option<ConditionsMeta>,
    #[serde(default)]
    pub repeat_of: Option<String>,
}

/// Loaded raw payload for one imported measurement (used by digest/crossover/simulation).
#[derive(Debug, Clone)]
pub enum LoadedMeasurementData {
    Acoustic(Box<Measurement>),
    Impedance(ImpedanceCurve),
}

fn format_cal_state(cs: CalibrationState) -> &'static str {
    match cs {
        CalibrationState::Embedded => "embedded",
        CalibrationState::ExternalApplied => "external_applied",
        CalibrationState::Uncalibrated => "uncalibrated",
        CalibrationState::Unknown => "unknown",
    }
}

fn detect_file_format(path: &Path) -> Result<&'static str, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mdat" => Ok("mdat"),
        "wav" => Ok("wav"),
        "txt" => Ok("txt"),
        "frd" => Ok("frd"),
        "zma" => Ok("zma"),
        other => Err(format!(
            "unsupported measurement file extension '.{other}' (expected .mdat, .wav, .txt, .frd, or .zma)"
        )),
    }
}

/// Inspect a source file without importing it, returning ordered entry summaries and
/// name-pattern mapping proposals (§6.2).
pub fn list_source_entries(
    path: &Path,
    project: Option<&XoProject>,
) -> Result<Vec<SourceEntrySummary>, String> {
    let fmt = detect_file_format(path)?;
    match fmt {
        "mdat" => {
            let entries = load_mdat_entries(path)?;
            Ok(entries
                .into_iter()
                .map(|e| {
                    let m = &e.measurement;
                    let (f_min, f_max) = fr_bounds(m);
                    SourceEntrySummary {
                        index: e.rew_index,
                        proposed: propose_mapping_from_name(&e.name, project),
                        name: e.name,
                        format: fmt.to_string(),
                        date: e.date,
                        sample_rate_hz: m.sample_rate_hz,
                        has_ir: m.ir.is_some(),
                        has_fr: m.fr.is_some(),
                        has_impedance: false,
                        has_distortion: m.distortion.is_some(),
                        has_timing_ref: m.used_timing_ref,
                        cal_state: format_cal_state(m.cal_state).to_string(),
                        freq_min_hz: f_min,
                        freq_max_hz: f_max,
                    }
                })
                .collect())
        }
        "wav" => {
            let m = load_ir_wav(path, None, false)?;
            let name = sanitize_basename(path);
            Ok(vec![SourceEntrySummary {
                index: 0,
                proposed: propose_mapping_from_name(&name, project),
                name,
                format: fmt.to_string(),
                date: None,
                sample_rate_hz: m.sample_rate_hz,
                has_ir: m.ir.is_some(),
                has_fr: false,
                has_impedance: false,
                has_distortion: false,
                has_timing_ref: m.used_timing_ref,
                cal_state: format_cal_state(m.cal_state).to_string(),
                freq_min_hz: None,
                freq_max_hz: None,
            }])
        }
        "txt" | "frd" => {
            let m = if fmt == "frd" {
                load_frd(path, None)?
            } else {
                load_fr_txt(path, None)?
            };
            let name = sanitize_basename(path);
            let (f_min, f_max) = fr_bounds(&m);
            Ok(vec![SourceEntrySummary {
                index: 0,
                proposed: propose_mapping_from_name(&name, project),
                name,
                format: fmt.to_string(),
                date: None,
                sample_rate_hz: None,
                has_ir: false,
                has_fr: true,
                has_impedance: false,
                has_distortion: false,
                has_timing_ref: false,
                cal_state: format_cal_state(m.cal_state).to_string(),
                freq_min_hz: f_min,
                freq_max_hz: f_max,
            }])
        }
        "zma" => {
            let z = load_zma(path)?;
            let name = sanitize_basename(path);
            let mut proposed = propose_mapping_from_name(&name, project);
            proposed.kind = Some(MeasurementKind::Impedance);
            Ok(vec![SourceEntrySummary {
                index: 0,
                proposed,
                name,
                format: fmt.to_string(),
                date: None,
                sample_rate_hz: None,
                has_ir: false,
                has_fr: false,
                has_impedance: true,
                has_distortion: false,
                has_timing_ref: false,
                cal_state: "uncalibrated".to_string(),
                freq_min_hz: z.freqs_hz.first().copied(),
                freq_max_hz: z.freqs_hz.last().copied(),
            }])
        }
        _ => unreachable!(),
    }
}

/// Propose side, state, kind, active_ways, and position from a REW entry label or filename (§6.2).
pub fn propose_mapping_from_name(name: &str, project: Option<&XoProject>) -> ProposedMapping {
    let lower = name.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();

    let mut out = ProposedMapping::default();

    // Side
    if tokens.iter().any(|&t| t == "left" || t == "l") {
        out.side = Some(Side::Left);
    } else if tokens.iter().any(|&t| t == "right" || t == "r") {
        out.side = Some(Side::Right);
    }

    // State ID: `S0004` or shorthand `S4`
    for tok in &tokens {
        if let Some(rest) = tok.strip_prefix('s')
            && !rest.is_empty()
            && rest.chars().all(|c| c.is_ascii_digit())
            && let Ok(num) = rest.parse::<u32>()
        {
            out.state = Some(format!("S{num:04}"));
            break;
        }
    }

    // Kind
    if tokens
        .iter()
        .any(|&t| t == "null" || t == "rev" || t == "reverse")
    {
        out.kind = Some(MeasurementKind::NullReverse);
    } else if tokens.contains(&"probe") {
        out.kind = Some(MeasurementKind::NakedProbe);
    } else if tokens.iter().any(|&t| t == "naked" || t == "raw") {
        out.kind = Some(MeasurementKind::DriverNaked);
    } else if tokens
        .iter()
        .any(|&t| t == "imp" || t == "impedance" || t == "zma")
    {
        out.kind = Some(MeasurementKind::Impedance);
    } else if tokens.contains(&"port") {
        out.kind = Some(MeasurementKind::Port);
    } else if tokens
        .iter()
        .any(|&t| t == "nf" || t == "nearfield" || t == "nfw")
    {
        out.kind = Some(MeasurementKind::Nearfield);
    } else if tokens.iter().any(|&t| t == "dist" || t == "distortion") {
        out.kind = Some(MeasurementKind::Distortion);
    } else if tokens.iter().any(|&t| t == "offaxis" || t == "off") {
        out.kind = Some(MeasurementKind::OffAxis);
    } else if tokens.contains(&"pair") {
        out.kind = Some(MeasurementKind::PairSum);
    } else if tokens
        .iter()
        .any(|&t| t == "sum" || t == "summed" || t == "all")
    {
        out.kind = Some(MeasurementKind::Summed);
    } else if tokens.contains(&"solo") {
        out.kind = Some(MeasurementKind::DriverSolo);
    }

    // Active ways
    let known_ways: Vec<String> = project
        .map(|p| p.speaker.ways.clone())
        .unwrap_or_else(|| vec!["woofer".into(), "mid".into(), "tweeter".into()]);
    for w in &known_ways {
        let wl = w.to_ascii_lowercase();
        let matched = tokens.iter().any(|&t| {
            t == wl
                || (wl.contains("woof") && (t == "wf" || t == "woof" || t == "w"))
                || (wl.contains("tweet") && (t == "tw" || t == "tweet" || t == "t"))
                || (wl == "mid" && (t == "mid" || t == "midrange" || t == "m"))
        });
        if matched {
            out.active_ways.push(w.clone());
        }
    }
    if out.active_ways.is_empty() && matches!(out.kind, Some(MeasurementKind::Summed)) {
        out.active_ways = known_ways;
    }

    // Position
    if let Some(proj) = project {
        for pos_id in proj.measurement.positions.keys() {
            let pl = pos_id.to_ascii_lowercase();
            if tokens.iter().any(|&t| t == pl) {
                out.position = Some(pos_id.clone());
                break;
            }
        }
        if out.position.is_none() {
            out.position = proj.measurement.default_position.clone();
        }
    }

    out
}

/// Import one or more mapped entries from a source file into the project store (§6.1–6.2, D10, D11).
pub fn import_measurements(
    store: &XoProjectStore,
    src_path: &Path,
    mappings: &[ImportMappingItem],
    actor: AuthorKind,
) -> Result<StoreMutation<Vec<XoMeasurementMeta>>, String> {
    import_measurements_with_commit(store, src_path, mappings, actor, true)
}

/// Variant of [`import_measurements`] allowing callers that immediately compute digests and
/// reconcile problems (e.g. MCP `xo_measurement_import`) to commit imported files + digests
/// together in one atomic path-scoped commit (G3-7).
pub fn import_measurements_with_commit(
    store: &XoProjectStore,
    src_path: &Path,
    mappings: &[ImportMappingItem],
    actor: AuthorKind,
    do_commit: bool,
) -> Result<StoreMutation<Vec<XoMeasurementMeta>>, String> {
    if mappings.is_empty() {
        return Err("import_measurements requires at least one mapping item".to_string());
    }
    let fmt = detect_file_format(src_path)?;
    let _lock = ProjectLock::acquire(store.root())?;
    let project = store.load_project()?;
    let all_states = store.load_all_states()?;

    // Pre-parse the source file once so invalid indices/files fail before writing anything
    let parsed_entries: Vec<(usize, String, Option<String>, LoadedMeasurementData)> = match fmt {
        "mdat" => load_mdat_entries(src_path)?
            .into_iter()
            .map(|e| {
                (
                    e.rew_index,
                    e.name,
                    e.date,
                    LoadedMeasurementData::Acoustic(Box::new(e.measurement)),
                )
            })
            .collect(),
        "wav" => vec![(
            0,
            sanitize_basename(src_path),
            None,
            LoadedMeasurementData::Acoustic(Box::new(load_ir_wav(src_path, None, false)?)),
        )],
        "txt" => vec![(
            0,
            sanitize_basename(src_path),
            None,
            LoadedMeasurementData::Acoustic(Box::new(load_fr_txt(src_path, None)?)),
        )],
        "frd" => vec![(
            0,
            sanitize_basename(src_path),
            None,
            LoadedMeasurementData::Acoustic(Box::new(load_frd(src_path, None)?)),
        )],
        "zma" => vec![(
            0,
            sanitize_basename(src_path),
            None,
            LoadedMeasurementData::Impedance(load_zma(src_path)?),
        )],
        _ => unreachable!(),
    };

    // Validate EVERY mapping item upfront (atomic batch behavior)
    let mut validated: Vec<ValidatedImport<'_>> = Vec::with_capacity(mappings.len());

    for (m_idx, item) in mappings.iter().enumerate() {
        let entry = parsed_entries
            .iter()
            .find(|(idx, _, _, _)| *idx == item.rew_index)
            .ok_or_else(|| {
                format!(
                    "mapping[{m_idx}]: rew_index {} not found in '{}' ({} entries available)",
                    item.rew_index,
                    sanitize_basename(src_path),
                    parsed_entries.len()
                )
            })?;

        let (eff_pol, warnings) =
            validate_import_item(store, item, &entry.3, &project, &all_states)
                .map_err(|e| format!("mapping[{m_idx}]: {e}"))?;
        validated.push((item, entry, eff_pol, warnings));
    }

    // F2-10: pre-commit hygiene check on imported raw measurement file (refuse embedded secrets;
    // redact matches so secrets are never echoed).
    let src_label = src_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("import");
    let raw_hits = crate::xover::provenance::scan_file_for_hygiene_leaks(src_label, src_path)?;
    if let Some(secret_hit) = raw_hits.iter().find(|h| h.rule == "secret_token") {
        return Err(format!(
            "refusing to import '{}': hygiene scan detected {} at {}",
            src_label, secret_hit.rule, secret_hit.location
        ));
    }

    // Store raw file once (content-addressed SHA-256 deduplication, §3.4)
    let (sha256, rel_raw, _orig_file_name, mut all_warnings) =
        store.store_raw_file_unlocked(src_path)?;
    for h in raw_hits {
        all_warnings.push(format!(
            "hygiene warning ({} at {}): strip machine-specific header before public sync",
            h.rule, h.location
        ));
    }

    let mut imported_metas = Vec::with_capacity(validated.len());
    let now = now_utc_iso8601();

    for (item, entry, eff_pol, mut item_warnings) in validated {
        let mid = store.allocate_id_unlocked("measurements", 'M', 4)?;
        let meas_dir = store.root().join("measurements").join(&mid);
        std::fs::create_dir_all(&meas_dir)
            .map_err(|e| format!("create measurement dir '{}': {e}", meas_dir.display()))?;

        let (sweep_meta, mic_meta, default_timing) = match &entry.3 {
            LoadedMeasurementData::Acoustic(m) => {
                let (f_min, f_max) = fr_bounds(m);
                let sweep = if f_min.is_some() || f_max.is_some() {
                    Some(SweepMeta {
                        start_hz: f_min,
                        end_hz: f_max,
                        length_s: None,
                    })
                } else {
                    None
                };
                let mic = Some(MicMeta {
                    cal: format_cal_state(m.cal_state).to_string(),
                    cal_sha256: None,
                    angle_deg: m.mic_angle_deg,
                });
                let tref = if m.used_timing_ref {
                    TimingBasis::Acoustic
                } else {
                    project.measurement.timing_default
                };
                (
                    sweep,
                    mic,
                    TimingMeta {
                        reference: tref,
                        ref_speaker: None,
                    },
                )
            }
            LoadedMeasurementData::Impedance(z) => (
                Some(SweepMeta {
                    start_hz: z.freqs_hz.first().copied(),
                    end_hz: z.freqs_hz.last().copied(),
                    length_s: None,
                }),
                None,
                TimingMeta::default(),
            ),
        };

        let meta = XoMeasurementMeta {
            schema: XO_MEASUREMENT_SCHEMA.to_string(),
            id: mid.clone(),
            side: item.side,
            state: item.state.clone(),
            session: item.session.clone(),
            taken: entry.2.clone().unwrap_or_else(|| now.clone()),
            kind: item.kind,
            active_ways: item.active_ways.clone(),
            inactive_handling: item.inactive_handling,
            polarity_override: item.polarity_override.clone(),
            effective_polarity: eff_pol,
            crossover: item.crossover.clone(),
            position: item.position.clone(),
            angle: item.angle,
            drive: item.drive.clone().or(Some(DriveSpec {
                vrms: Some(project.measurement.reference_drive_vrms),
                sweep_dbfs: None,
            })),
            timing: item.timing.clone().unwrap_or(default_timing),
            gating: item.gating.clone(),
            sweep: sweep_meta,
            mounting: if item.kind.is_networkless() {
                Some(item.mounting.unwrap_or_default())
            } else {
                item.mounting
            },
            probe: item.probe.clone(),
            fir: item.fir.clone(),
            source: SourceMeta {
                file: rel_raw.clone(),
                sha256: sha256.clone(),
                rew_index: if fmt == "mdat" { Some(entry.0) } else { None },
                original_name: entry.1.clone(),
                format: fmt.to_string(),
            },
            mic: mic_meta,
            conditions: item.conditions.clone(),
            repeat_of: item.repeat_of.clone(),
            warnings: item_warnings.clone(),
        };

        let yaml = serde_yaml::to_string(&meta)
            .map_err(|e| format!("serialize meta.yaml for {mid}: {e}"))?;
        atomic_write_str(&meas_dir.join("meta.yaml"), &yaml)?;

        store.append_journal_unlocked(&JournalEvent::new(
            "measurement_added",
            actor,
            Some(item.side),
            Some(mid.clone()),
            format!(
                "imported {mid} ({:?}, side={}, ways={:?}) from {}",
                item.kind,
                item.side.as_str(),
                item.active_ways,
                entry.1
            ),
        ))?;

        all_warnings.append(&mut item_warnings);
        imported_metas.push(meta);
    }

    let commit = if do_commit {
        let id_summary: Vec<String> = imported_metas.iter().map(|m| m.id.clone()).collect();
        let mut commit_paths: Vec<String> = Vec::with_capacity(imported_metas.len() * 2 + 2);
        for m in &imported_metas {
            commit_paths.push(format!("measurements/{}", m.id));
            commit_paths.push(m.source.file.clone());
        }
        commit_paths.push("ids.yaml".to_string());
        commit_paths.push("journal.yaml".to_string());
        let refs: Vec<&str> = commit_paths.iter().map(String::as_str).collect();
        auto_commit_project_paths(
            store.root(),
            store.slug(),
            &format!(
                "import {} ({})",
                id_summary.join(","),
                sanitize_basename(src_path)
            ),
            actor,
            &refs,
        )
    } else {
        GitCommitOutcome::default()
    };
    drop(_lock);
    if let Some(w) = &commit.warning {
        all_warnings.push(w.clone());
    }

    Ok(StoreMutation {
        value: imported_metas,
        commit,
        warnings: all_warnings,
    })
}

/// Load a measurement's `meta.yaml` by ID (validates ID against path traversal, B-5/F-14).
pub fn load_measurement_meta(
    store: &XoProjectStore,
    id: &str,
) -> Result<XoMeasurementMeta, String> {
    validate_xo_id(id)?;
    let p = store.root().join("measurements").join(id).join("meta.yaml");
    let text = std::fs::read_to_string(&p).map_err(|e| {
        format!(
            "measurement '{id}' meta.yaml not found ({}): {e}",
            p.display()
        )
    })?;
    serde_yaml::from_str(&text)
        .map_err(|e| format!("failed to parse measurement '{id}' meta.yaml: {e}"))
}

/// List all measurement metadata records in the project, sorted numerically by ID.
/// Stray non-ID folders (e.g. `M0001 copy` or OS metadata folders) are skipped rather than
/// aborting the whole project listing (B2-11).
pub fn list_measurements(store: &XoProjectStore) -> Result<Vec<XoMeasurementMeta>, String> {
    let dir = store.root().join("measurements");
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut ids: Vec<String> = std::fs::read_dir(&dir)
        .map_err(|e| format!("read_dir measurements: {e}"))?
        .flatten()
        .filter(|e| e.path().join("meta.yaml").is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| validate_xo_id(name).is_ok())
        .collect();
    ids.sort_by(|a, b| {
        fn sort_key(s: &str) -> (u8, u64, &str) {
            if let Some(rest) = s.strip_prefix('M')
                && let Ok(n) = rest.parse::<u64>()
            {
                return (0, n, s);
            }
            (1, 0, s)
        }
        sort_key(a).cmp(&sort_key(b))
    });
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        out.push(load_measurement_meta(store, &id)?);
    }
    Ok(out)
}

/// Reload the raw measurement waveform / FR / impedance payload referenced by `meta.source`.
pub fn load_measurement_data(
    store: &XoProjectStore,
    meta: &XoMeasurementMeta,
) -> Result<LoadedMeasurementData, String> {
    validate_rel_project_path(&meta.source.file)?;
    let raw_path = store.root().join(&meta.source.file);
    crate::xover::provenance::check_not_git_lfs_pointer(&raw_path)?;
    match meta.source.format.as_str() {
        "mdat" => {
            let entries = load_mdat_entries(&raw_path)?;
            let idx = meta.source.rew_index.unwrap_or(0);
            let entry = entries
                .into_iter()
                .find(|e| e.rew_index == idx)
                .ok_or_else(|| format!("rew_index {idx} missing in '{}'", meta.source.file))?;
            Ok(LoadedMeasurementData::Acoustic(Box::new(entry.measurement)))
        }
        "wav" => Ok(LoadedMeasurementData::Acoustic(Box::new(load_ir_wav(
            &raw_path,
            None,
            meta.timing.reference == TimingBasis::Acoustic,
        )?))),
        "txt" => Ok(LoadedMeasurementData::Acoustic(Box::new(load_fr_txt(
            &raw_path, None,
        )?))),
        "frd" => Ok(LoadedMeasurementData::Acoustic(Box::new(load_frd(
            &raw_path, None,
        )?))),
        "zma" => Ok(LoadedMeasurementData::Impedance(load_zma(&raw_path)?)),
        other => Err(format!("unknown measurement source format '{other}'")),
    }
}

fn validate_import_item(
    store: &XoProjectStore,
    item: &ImportMappingItem,
    data: &LoadedMeasurementData,
    project: &XoProject,
    all_states: &BTreeMap<String, XoState>,
) -> Result<(BTreeMap<String, Polarity>, Vec<String>), String> {
    let mut warnings = Vec::new();

    // 1. Position must exist in project.yaml
    if !project.measurement.positions.contains_key(&item.position) {
        return Err(format!(
            "unknown position '{}' (defined positions: {:?})",
            item.position,
            project.measurement.positions.keys().collect::<Vec<_>>()
        ));
    }

    // 1b. F2-12: Validate optional repeat_of (ID + must exist) and fir (valid ID)
    if let Some(ref rep_id) = item.repeat_of {
        validate_xo_id(rep_id)?;
        let rep_meta_path = store
            .root()
            .join("measurements")
            .join(rep_id)
            .join("meta.yaml");
        if !rep_meta_path.is_file() {
            return Err(format!(
                "repeat_of references unknown measurement '{rep_id}'"
            ));
        }
    }
    if let Some(ref fir_id) = item.fir {
        validate_xo_id(fir_id)?;
    }

    // 2. Active ways must be non-empty, unique, and defined in project.speaker.ways
    if item.active_ways.is_empty() {
        return Err("active_ways must be non-empty".to_string());
    }
    let mut seen_ways = std::collections::BTreeSet::new();
    for w in &item.active_ways {
        if !project.speaker.ways.contains(w) {
            return Err(format!(
                "active_ways references unknown way '{w}' (project ways: {:?})",
                project.speaker.ways
            ));
        }
        if !seen_ways.insert(w.clone()) {
            return Err(format!("duplicate way '{w}' in active_ways"));
        }
    }

    // 3. Kind <-> format check
    if item.kind == MeasurementKind::Impedance {
        // ZMA or REW impedance allowed
    } else if matches!(data, LoadedMeasurementData::Impedance(_)) {
        return Err(format!(
            "ZMA impedance file must be imported with kind 'impedance', got '{:?}'",
            item.kind
        ));
    }

    // 4. State consistency
    let state_ref: Option<&XoState> = if item.kind.is_networkless() {
        if item.state.is_some() {
            return Err(format!(
                "kind '{:?}' involves no crossover network; 'state' must be null/omitted (§6.7)",
                item.kind
            ));
        }
        None
    } else if matches!(
        item.kind,
        MeasurementKind::Impedance | MeasurementKind::Nearfield | MeasurementKind::Port
    ) {
        match &item.state {
            Some(sid) => {
                let st = all_states
                    .get(sid)
                    .ok_or_else(|| format!("state '{sid}' not found"))?;
                if st.side != Some(item.side) {
                    return Err(format!(
                        "state '{sid}' belongs to side {:?}, not {}",
                        st.side,
                        item.side.as_str()
                    ));
                }
                Some(st)
            }
            None => None,
        }
    } else {
        let sid = item
            .state
            .as_deref()
            .ok_or_else(|| format!("kind '{:?}' requires a state ID (e.g. S0001)", item.kind))?;
        let st = all_states
            .get(sid)
            .ok_or_else(|| format!("state '{sid}' not found"))?;
        if st.side != Some(item.side) {
            return Err(format!(
                "state '{sid}' belongs to side {:?}, not {}",
                st.side,
                item.side.as_str()
            ));
        }
        Some(st)
    };

    // 5. Kind <-> active_ways & crossover & probe consistency (§6.1, §6.7)
    match item.kind {
        MeasurementKind::DriverSolo
        | MeasurementKind::DriverNaked
        | MeasurementKind::NakedProbe
        | MeasurementKind::Nearfield
        | MeasurementKind::Port => {
            if item.active_ways.len() != 1 {
                return Err(format!(
                    "kind '{:?}' requires exactly 1 active way, got {:?}",
                    item.kind, item.active_ways
                ));
            }
        }
        MeasurementKind::PairSum => {
            if item.active_ways.len() != 2 {
                return Err(format!(
                    "kind 'pair_sum' requires exactly 2 active ways, got {:?}",
                    item.active_ways
                ));
            }
            validate_crossover_ref(item, project)?;
        }
        MeasurementKind::NullReverse => {
            if item.active_ways.len() != 2 {
                return Err(format!(
                    "kind 'null_reverse' requires 2 active ways (the crossover pair), got {:?}",
                    item.active_ways
                ));
            }
            validate_crossover_ref(item, project)?;
            if item.polarity_override.is_empty() {
                return Err(
                    "kind 'null_reverse' requires a polarity_override flipping one driver relative to the state (§6.1)"
                        .to_string(),
                );
            }
        }
        MeasurementKind::Summed => {
            if item.active_ways.len() != project.speaker.ways.len() {
                return Err(format!(
                    "kind 'summed' must include all {} project ways ({:?}), got {:?}",
                    project.speaker.ways.len(),
                    project.speaker.ways,
                    item.active_ways
                ));
            }
        }
        MeasurementKind::Impedance | MeasurementKind::Distortion | MeasurementKind::OffAxis => {}
    }

    if item.kind == MeasurementKind::NakedProbe {
        let probe = item
            .probe
            .as_ref()
            .ok_or_else(|| "kind 'naked_probe' requires probe: { R: ... } (§6.7)".to_string())?;
        probe
            .r
            .parse(QuantityKind::Resistance)
            .map_err(|e| format!("invalid probe.R: {e}"))?;
        if let Some(m) = &probe.measured {
            m.parse(QuantityKind::Resistance)
                .map_err(|e| format!("invalid probe.measured: {e}"))?;
        } else {
            warnings.push(
                "naked_probe has no LCR-measured probe resistance; nominal probe R will be used (D10)"
                    .to_string(),
            );
        }
    }

    // 6. Compute effective polarities (`state.polarity XOR override` or explicit override check, §4.6)
    let mut eff_pol = BTreeMap::new();
    let mut flipped_count = 0usize;
    for w in &item.active_ways {
        let base_pol = state_ref
            .and_then(|s| s.ways.get(w))
            .map(|ws| ws.polarity)
            .unwrap_or(Polarity::Normal);
        let eff = if let Some(&ov) = item.polarity_override.get(w) {
            // Note §6.1 example: `polarity_override: { tweeter: normal }` when state says `inverted`
            // -> effective normal (a flip relative to state), AND §4.6: `polarity_override: { tweeter: inverted }`
            // when state says `normal` -> effective inverted.
            // To support BOTH unambiguously: if `ov == Polarity::Inverted`, XOR flips base_pol;
            // if `ov == Polarity::Normal` and `base_pol == Polarity::Inverted`, it explicitly overrides to Normal (also a flip!).
            if ov == Polarity::Inverted {
                base_pol.xor(Polarity::Inverted)
            } else {
                Polarity::Normal
            }
        } else {
            base_pol
        };
        if eff != base_pol {
            flipped_count += 1;
        }
        eff_pol.insert(w.clone(), eff);
    }

    if item.kind == MeasurementKind::NullReverse && flipped_count != 1 {
        return Err(format!(
            "kind 'null_reverse' must flip exactly 1 driver's effective polarity relative to the state (got {flipped_count} flipped)"
        ));
    }

    // 7. D11 hardcoded 800 Hz tweeter floor check on import (§6.7)
    if is_tweeter_only_measurement(item, project)
        && let LoadedMeasurementData::Acoustic(m) = data
    {
        if has_sub_800hz_energy(m) {
            warnings.push(format!(
                "data_quality (D11): tweeter swept below the {TWEETER_MIN_SWEEP_HZ:.0} Hz floor; bins below {TWEETER_MIN_SWEEP_HZ:.0} Hz will be marked invalid_data"
            ));
        }
        if item.kind == MeasurementKind::DriverNaked {
            warnings.push(format!(
                "safety (D11): naked tweeter measurement imported without network protection; always keep live sweeps >= {TWEETER_MIN_SWEEP_HZ:.0} Hz"
            ));
        }
    }

    // 8. D10 LCR warning surface when referenced state has nominal-only parts
    if let Some(st) = state_ref {
        let rep = validate_state(st, Some(project));
        for w in rep.warnings {
            if w.code == "missing_lcr_measured" {
                warnings.push(w.message);
            }
        }
    }

    Ok((eff_pol, warnings))
}

fn validate_crossover_ref(item: &ImportMappingItem, project: &XoProject) -> Result<(), String> {
    let xo_id = item
        .crossover
        .as_deref()
        .ok_or_else(|| format!("kind '{:?}' requires 'crossover' ID (e.g. X1)", item.kind))?;
    let xo = project
        .crossovers
        .iter()
        .find(|x| x.id == xo_id)
        .ok_or_else(|| format!("unknown crossover '{xo_id}'"))?;
    let matches_pair = (item.active_ways.contains(&xo.between[0])
        && item.active_ways.contains(&xo.between[1]))
        && item.active_ways.len() == 2;
    if !matches_pair {
        return Err(format!(
            "crossover '{xo_id}' is between {:?}, which does not match active_ways {:?}",
            xo.between, item.active_ways
        ));
    }
    Ok(())
}

/// True when an acoustic measurement drives ONLY tweeter way(s) without any woofer/midrange
/// (subject to the D11 800 Hz floor across `driver_solo`, `driver_naked`, `naked_probe`,
/// `distortion`, `off_axis`, `nearfield`, `port`; B-2, E-3).
pub fn is_tweeter_only_ways(
    kind: MeasurementKind,
    active_ways: &[String],
    project: &XoProject,
) -> bool {
    if kind == MeasurementKind::Impedance || active_ways.is_empty() {
        return false;
    }
    active_ways.iter().all(|w| is_tweeter_way(project, w))
}

/// True when `item` drives only the tweeter(s) without any lower way (D11, B-2, E-3).
pub fn is_tweeter_only_measurement(item: &ImportMappingItem, project: &XoProject) -> bool {
    is_tweeter_only_ways(item.kind, &item.active_ways, project)
}

/// True when `meta` is a tweeter-only acoustic measurement subject to D11 800 Hz validity floor.
pub fn is_meta_tweeter_only(meta: &XoMeasurementMeta, project: &XoProject) -> bool {
    is_tweeter_only_ways(meta.kind, &meta.active_ways, project)
}

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NEG_INFINITY;
    }
    let idx = ((sorted.len() - 1) as f64 * p.clamp(0.0, 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Detect whether an acoustic measurement contains significant sweep/response energy well below
/// 800 Hz (D11, B-20).
///
/// Uses robust percentiles (90th percentile of 50–650 Hz vs median of 1500–10000 Hz) on FR
/// curves so single noisy REW bins don't false-trigger, and centers the FFT window around the
/// IR peak so long pre-delays don't miss the pulse.
fn has_sub_800hz_energy(m: &Measurement) -> bool {
    // Check FR curve first if present
    if let Some(fr) = &m.fr {
        let mut pb_vals = Vec::new();
        let mut lf_vals = Vec::new();
        for (&f, &spl) in fr.freqs_hz.iter().zip(fr.spl_db.iter()) {
            if !f.is_finite() || !spl.is_finite() {
                continue;
            }
            if (1500.0..=10_000.0).contains(&f) {
                pb_vals.push(spl);
            } else if (50.0..=650.0).contains(&f) {
                lf_vals.push(spl);
            }
        }
        if !pb_vals.is_empty() && !lf_vals.is_empty() {
            pb_vals.sort_by(|a, b| a.total_cmp(b));
            lf_vals.sort_by(|a, b| a.total_cmp(b));
            let pb_med = percentile_sorted(&pb_vals, 0.5);
            let lf_p90 = percentile_sorted(&lf_vals, 0.9);
            // Energy well below 800 Hz within 35 dB of passband indicates a sub-800 Hz sweep
            return lf_p90 > pb_med - 35.0;
        }
        if pb_vals.is_empty() && fr.freqs_hz.first().copied().unwrap_or(f64::INFINITY) < 700.0 {
            return true;
        }
    }

    // Check IR spectrum if FR absent, centering the FFT window on the IR peak (B-20)
    if let (Some(ir), Some(fs)) = (&m.ir, m.sample_rate_hz)
        && !ir.is_empty()
    {
        let peak_idx = ir
            .iter()
            .enumerate()
            .fold((0usize, -1.0_f64), |(bi, bv), (i, &v)| {
                let a = v.abs();
                if a > bv { (i, a) } else { (bi, bv) }
            })
            .0;
        let n = ir.len().next_power_of_two().clamp(512, 32768);
        let win_len = ir.len().min(n);
        let start = peak_idx
            .saturating_sub(win_len / 8)
            .min(ir.len().saturating_sub(win_len));
        let mut buf = vec![0.0; n];
        for (i, dst) in buf.iter_mut().take(win_len).enumerate() {
            let w = 0.5
                * (1.0
                    - (2.0 * std::f64::consts::PI * i as f64
                        / (win_len.saturating_sub(1).max(1) as f64))
                        .cos());
            *dst = ir[start + i] * w;
        }
        let mut planner = RealFftPlanner::<f64>::new();
        let r2c = planner.plan_fft_forward(n);
        let mut spec = r2c.make_output_vec();
        if r2c.process(&mut buf, &mut spec).is_ok() {
            let df = fs as f64 / n as f64;
            let mut pb_p = Vec::new();
            let mut lf_p = Vec::new();
            for (k, c) in spec.iter().enumerate().skip(1) {
                let f = k as f64 * df;
                let p_db = 10.0 * c.norm_sqr().max(1e-30).log10();
                if (1500.0..=10_000.0).contains(&f) {
                    pb_p.push(p_db);
                } else if (60.0..=650.0).contains(&f) {
                    lf_p.push(p_db);
                }
            }
            if !pb_p.is_empty() && !lf_p.is_empty() {
                pb_p.sort_by(|a, b| a.total_cmp(b));
                lf_p.sort_by(|a, b| a.total_cmp(b));
                let pb_med = percentile_sorted(&pb_p, 0.5);
                let lf_p90 = percentile_sorted(&lf_p, 0.9);
                return lf_p90 > pb_med - 30.0;
            }
        }
    }

    false
}

fn fr_bounds(m: &Measurement) -> (Option<f64>, Option<f64>) {
    if let Some(fr) = &m.fr
        && !fr.freqs_hz.is_empty()
    {
        return (fr.freqs_hz.first().copied(), fr.freqs_hz.last().copied());
    }
    (None, None)
}
