// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Measurement digest engine (facts + goal-dependent evaluation), `curves.csv` I/O,
//! versioned cache staleness, naked-driver characterization, and repeatability baseline
//! (§6.6, §6.7, §7.1–7.3).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::analysis::decay::{DecayConfig, analyze_decay};
use crate::analysis::fdw::{FdwConfig, compute_fdw_spectrum};
use crate::analysis::phase::{analyze_direct_phase, phase_to_group_delay_ms, unwrap_phase};
use crate::analysis::reflections::analyze_reflections;
use crate::analysis::smoothing::smooth_fractional_octave;
use crate::analysis::{LogFreqGrid, find_direct_arrival, interp_log_freq};
use crate::io::{CalibrationState, Measurement};
use crate::xover::TWEETER_MIN_SWEEP_HZ;
use crate::xover::bands::{band_plan_sha, derive_band_plan, goals_sha};
use crate::xover::ingest::{
    LoadedMeasurementData, is_meta_tweeter_only, list_measurements, load_measurement_data,
    load_measurement_meta,
};
use crate::xover::provenance::{
    JournalEvent, ROOMFIR_GIT_SHA, ROOMFIR_VERSION, sha256_bytes, validate_xo_id,
};
use crate::xover::schema::{
    AuthorKind, BandDistortionSummary, BandEvaluation, BandMetrics, BandSpec, BandVerdict,
    BandwidthSummary, ConfidenceLevel, CurveRow, CurvesTable, DIGEST_VERSION, DetailLevel,
    DigestAnalyzerMeta, DigestDistortion, DigestEvaluation, DigestFacts, DigestPhase,
    DigestQuality, DigestResonance, FeatureType, MaxDeviation, MeasurementKind, NakedDriverFacts,
    SpectralFeature, TargetGoalKind, TimingBasis, XO_DIGEST_SCHEMA, XoCaptureMeta, XoDigest,
    XoMeasurementMeta, XoProject, XoState,
};
use crate::xover::store::{ProjectLock, XoProjectStore, atomic_write_str};

/// Digest cache freshness status (§7.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DigestStaleness {
    Fresh,
    EvaluationStale,
    FactsStale,
    Missing,
}

/// Result of computing or refreshing a digest (reports which halves were recomputed).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DigestRunResult {
    pub digest: XoDigest,
    pub recomputed_facts: bool,
    pub recomputed_evaluation: bool,
}

/// Scope selector for `xo_digest_refresh` (§7.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshScope {
    Stale,
    All,
    One(String),
}

/// Per-band and broadband repeatability σ (`RMS_diff / sqrt(2)`) from repeated sweeps (§7.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepeatabilityReport {
    pub measurement_a: String,
    pub measurement_b: String,
    pub repositioned: bool,
    pub broadband_sigma_db: f64,
    pub by_band_sigma_db: BTreeMap<String, f64>,
}

/// Canonical 1/48-oct digest grid: 10 Hz – 24 kHz (~539 points, §7.2).
pub fn digest_freq_grid() -> LogFreqGrid {
    LogFreqGrid::new(10.0, 24_000.0, 48.0).expect("valid fixed 10..24000 Hz 48-PPO grid")
}

/// Deterministic analysis configuration hash for the facts cache key (§7.3).
pub fn analysis_config_sha(meta: &XoMeasurementMeta) -> String {
    let key = format!(
        "v={DIGEST_VERSION};grid=10..24000@48;gate={:?};timing={:?};tweeter_floor={TWEETER_MIN_SWEEP_HZ}",
        meta.gating.as_ref().map(|g| round2(g.window_ms)),
        meta.timing.reference
    );
    sha256_bytes(key.as_bytes())[..16].to_string()
}

/// Project-aware analysis config hash incorporating `goals.target.ref_band_hz`,
/// `is_meta_tweeter_only`, `speaker.ways`, `crossovers`, and driver datasheets (`fs_hz`, `qts`)
/// so ref-band, crossover target, or driver-spec changes invalidate cached facts (C-11, C2-5).
pub fn analysis_config_sha_for(meta: &XoMeasurementMeta, project: &XoProject) -> String {
    let rb = project.goals.target.ref_band_hz;
    let tw_only = is_meta_tweeter_only(meta, project);
    let ways_part = project.speaker.ways.join(",");
    let xos_part: String = project
        .crossovers
        .iter()
        .map(|x| {
            format!(
                "{}:{}-{}:{:.1}",
                x.id,
                x.between[0],
                x.between[1],
                round1(x.target_hz)
            )
        })
        .collect::<Vec<_>>()
        .join("|");
    let drv_part: String = project
        .drivers
        .iter()
        .map(|(w, d)| {
            let fs = d.datasheet.as_ref().and_then(|ds| ds.fs_hz).map(round1);
            let qts = d.datasheet.as_ref().and_then(|ds| ds.qts).map(round3);
            format!("{w}:{fs:?}:{qts:?}")
        })
        .collect::<Vec<_>>()
        .join("|");
    let key = format!(
        "v={DIGEST_VERSION};grid=10..24000@48;gate={:?};timing={:?};tweeter_floor={TWEETER_MIN_SWEEP_HZ};ref_band={:.2}..{:.2};tw_only={tw_only};ways={ways_part};xos={xos_part};drv={drv_part}",
        meta.gating.as_ref().map(|g| round2(g.window_ms)),
        meta.timing.reference,
        round2(rb[0]),
        round2(rb[1]),
    );
    sha256_bytes(key.as_bytes())[..16].to_string()
}

/// Deterministic alignment-intent hash for the evaluation cache key (§7.3).
pub fn alignment_intent_sha(state: Option<&XoState>, project: &XoProject) -> String {
    let mut parts = Vec::new();
    if let Some(st) = state {
        for (w, ws) in &st.ways {
            parts.push(format!("{w}:{:?}", ws.alignment_intent));
        }
    }
    for xo in &project.crossovers {
        parts.push(format!(
            "{}:{}:{:?}",
            xo.id, xo.target_hz, xo.alignment_intent
        ));
    }
    sha256_bytes(parts.join("|").as_bytes())[..16].to_string()
}

/// Load a cached `digest.yaml` from `measurements/<id>/digest.yaml`.
pub fn load_digest(store: &XoProjectStore, measurement_id: &str) -> Result<XoDigest, String> {
    validate_xo_id(measurement_id)?;
    let p = store
        .root()
        .join("measurements")
        .join(measurement_id)
        .join("digest.yaml");
    let text = std::fs::read_to_string(&p)
        .map_err(|e| format!("digest for '{measurement_id}' not found: {e}"))?;
    serde_yaml::from_str(&text)
        .map_err(|e| format!("failed to parse digest for '{measurement_id}': {e}"))
}

/// Save a digest atomically to `measurements/<id>/digest.yaml`.
pub fn save_digest(store: &XoProjectStore, digest: &XoDigest) -> Result<(), String> {
    validate_xo_id(&digest.measurement)?;
    let p = store
        .root()
        .join("measurements")
        .join(&digest.measurement)
        .join("digest.yaml");
    let yaml = serde_yaml::to_string(digest)
        .map_err(|e| format!("serialize digest {}: {e}", digest.measurement))?;
    atomic_write_str(&p, &yaml)
}

/// Load cached `measurements/<id>/curves.csv`.
pub fn load_curves(store: &XoProjectStore, measurement_id: &str) -> Result<CurvesTable, String> {
    validate_xo_id(measurement_id)?;
    let p = store
        .root()
        .join("measurements")
        .join(measurement_id)
        .join("curves.csv");
    let text = std::fs::read_to_string(&p)
        .map_err(|e| format!("curves.csv for '{measurement_id}' not found: {e}"))?;
    CurvesTable::from_csv(&text)
}

/// Save `curves.csv` atomically to `measurements/<id>/curves.csv`.
pub fn save_curves(
    store: &XoProjectStore,
    measurement_id: &str,
    curves: &CurvesTable,
) -> Result<(), String> {
    validate_xo_id(measurement_id)?;
    let p = store
        .root()
        .join("measurements")
        .join(measurement_id)
        .join("curves.csv");
    atomic_write_str(&p, &curves.to_csv())
}

/// Check whether a measurement's cached digest is fresh, evaluation-stale, facts-stale, or missing.
pub fn digest_staleness(
    store: &XoProjectStore,
    measurement_id: &str,
) -> Result<DigestStaleness, String> {
    validate_xo_id(measurement_id)?;
    let project = store.load_project()?;
    let meta = load_measurement_meta(store, measurement_id)?;
    let state = match &meta.state {
        Some(sid) => store.load_state(sid).ok(),
        None => None,
    };

    let Ok(existing) = load_digest(store, measurement_id) else {
        return Ok(DigestStaleness::Missing);
    };
    let curves_path = store
        .root()
        .join("measurements")
        .join(measurement_id)
        .join("curves.csv");
    if !curves_path.is_file() {
        return Ok(DigestStaleness::FactsStale);
    }

    let expected_cfg = analysis_config_sha_for(&meta, &project);
    if existing.analyzer.digest_version != DIGEST_VERSION
        || existing.analyzer.source_sha256 != meta.source.sha256
        || existing.analyzer.rew_index != meta.source.rew_index
        || existing.analyzer.config_sha != expected_cfg
    {
        return Ok(DigestStaleness::FactsStale);
    }

    let bands = derive_band_plan(&project);
    let g_sha = goals_sha(&project.goals);
    let bp_sha = band_plan_sha(&bands);
    let ai_sha = alignment_intent_sha(state.as_ref(), &project);
    if existing.evaluation.goals_sha != g_sha
        || existing.evaluation.band_plan_sha != bp_sha
        || existing.evaluation.alignment_intent_sha != ai_sha
    {
        return Ok(DigestStaleness::EvaluationStale);
    }

    Ok(DigestStaleness::Fresh)
}

/// Compute (or incrementally refresh) `digest.yaml` and `curves.csv` for one measurement (§7.1–7.3).
///
/// Honors P3 (Facts vs Evaluation): if raw facts and `curves.csv` are still valid and `force_facts`
/// is false, only `evaluation` is recomputed when goals or band plan change!
pub fn compute_and_store_digest(
    store: &XoProjectStore,
    measurement_id: &str,
    force_facts: bool,
    actor: AuthorKind,
) -> Result<DigestRunResult, String> {
    let _lock = ProjectLock::acquire(store.root())?;
    let project = store.load_project()?;
    let meta = load_measurement_meta(store, measurement_id)?;
    let state = match &meta.state {
        Some(sid) => Some(store.load_state(sid)?),
        None => None,
    };
    let bands = derive_band_plan(&project);
    let staleness = if force_facts {
        DigestStaleness::FactsStale
    } else {
        digest_staleness(store, measurement_id)?
    };

    if staleness == DigestStaleness::Fresh {
        let existing = load_digest(store, measurement_id)?;
        return Ok(DigestRunResult {
            digest: existing,
            recomputed_facts: false,
            recomputed_evaluation: false,
        });
    }

    let g_sha = goals_sha(&project.goals);
    let bp_sha = band_plan_sha(&bands);
    let ai_sha = alignment_intent_sha(state.as_ref(), &project);

    if staleness == DigestStaleness::EvaluationStale {
        let mut existing = load_digest(store, measurement_id)?;
        let curves = load_curves(store, measurement_id)?;
        existing.evaluation = compute_evaluation(
            &meta,
            &project,
            state.as_ref(),
            &bands,
            &curves,
            &existing.facts,
            existing.null_test.as_ref(),
            &g_sha,
            &bp_sha,
            &ai_sha,
        );
        save_digest(store, &existing)?;
        store.append_journal_unlocked(&JournalEvent::new(
            "digest_reevaluated",
            actor,
            Some(meta.side),
            Some(meta.id.clone()),
            format!("re-evaluated digest for {} (goals/bands changed)", meta.id),
        ))?;
        return Ok(DigestRunResult {
            digest: existing,
            recomputed_facts: false,
            recomputed_evaluation: true,
        });
    }

    // Full facts + curves + evaluation computation.
    // Preserve any existing null_test / crossover_eval across FactsStale / force refresh (C-7).
    let prev_digest = load_digest(store, measurement_id).ok();
    let prev_null_test = prev_digest.as_ref().and_then(|d| d.null_test.clone());
    let prev_crossover_eval = prev_digest.as_ref().and_then(|d| d.crossover_eval.clone());

    // Read ground-truth ADC clipped_samples from capture.yaml when available (C-10)
    let capture_clipped = load_capture_meta_clipped(store, measurement_id);

    let data = load_measurement_data(store, &meta)?;
    let (quality, facts, curves) = compute_facts_and_curves(
        &meta,
        &project,
        state.as_ref(),
        &bands,
        &data,
        capture_clipped,
    )?;

    // C3-6 / G3-8: For `null_reverse` measurements, automatically compute an authoritative
    // normalized `null_test` at digest time (paired with latest matching summed/pair_sum if its
    // curves exist, otherwise band-edge referenced and clearly labeled `"band_edges"`).
    let mut effective_null_test = prev_null_test;
    if meta.kind == MeasurementKind::NullReverse
        && effective_null_test.is_none()
        && let Some(xo_id) = meta.crossover.as_deref()
        && let Some(xo) = project.crossovers.iter().find(|x| x.id == xo_id)
    {
        let paired = crate::xover::null_test::find_paired_sum(store, &meta)
            .ok()
            .flatten();
        let paired_curves = paired
            .as_ref()
            .and_then(|sm| load_curves(store, &sm.id).ok());
        let paired_meta = if paired_curves.is_some() {
            paired.as_ref()
        } else {
            None
        };
        if let Ok(nt) = crate::xover::null_test::compute_null_metrics_with_state(
            &curves,
            paired_curves.as_ref(),
            xo,
            state.as_ref(),
            &meta,
            paired_meta,
            &project,
            quality.gate_valid_above_hz,
        ) {
            effective_null_test = Some(nt);
        }
    }

    let evaluation = compute_evaluation(
        &meta,
        &project,
        state.as_ref(),
        &bands,
        &curves,
        &facts,
        effective_null_test.as_ref(),
        &g_sha,
        &bp_sha,
        &ai_sha,
    );

    let digest = XoDigest {
        schema: XO_DIGEST_SCHEMA.to_string(),
        measurement: meta.id.clone(),
        side: meta.side,
        kind: meta.kind,
        state: meta.state.clone(),
        effective_polarity: meta.effective_polarity.clone(),
        analyzer: DigestAnalyzerMeta {
            roomfir: ROOMFIR_VERSION.to_string(),
            roomfir_commit: ROOMFIR_GIT_SHA.to_string(),
            digest_version: DIGEST_VERSION,
            config_sha: analysis_config_sha_for(&meta, &project),
            source_sha256: meta.source.sha256.clone(),
            rew_index: meta.source.rew_index,
        },
        quality,
        facts,
        null_test: effective_null_test,
        crossover_eval: prev_crossover_eval,
        evaluation,
    };

    save_curves(store, &meta.id, &curves)?;
    save_digest(store, &digest)?;

    // Auto-record repeatability baseline when `repeat_of` points to a fully comparable sweep (C-13, C2-4)
    if let Some(ref orig_id) = meta.repeat_of
        && orig_id != &meta.id
        && let (Ok(orig_meta), Ok(orig_curves)) = (
            load_measurement_meta(store, orig_id),
            load_curves(store, orig_id),
        )
    {
        let ways_a: std::collections::BTreeSet<&str> =
            orig_meta.active_ways.iter().map(String::as_str).collect();
        let ways_b: std::collections::BTreeSet<&str> =
            meta.active_ways.iter().map(String::as_str).collect();
        let drive_matches = match (
            orig_meta.drive.as_ref().and_then(|d| d.vrms),
            meta.drive.as_ref().and_then(|d| d.vrms),
        ) {
            (Some(va), Some(vb)) => (va - vb).abs() <= 0.05,
            (None, None) => true,
            _ => false,
        };
        let compatible = orig_meta.side == meta.side
            && orig_meta.position == meta.position
            && orig_meta.kind == meta.kind
            && orig_meta.state == meta.state
            && orig_meta.crossover == meta.crossover
            && orig_meta.inactive_handling == meta.inactive_handling
            && orig_meta.effective_polarity == meta.effective_polarity
            && ways_a == ways_b
            && drive_matches;

        if compatible {
            let repositioned = orig_meta.session != meta.session;
            if let Ok(rep) = compute_repeatability_sigma(
                orig_id,
                &orig_curves,
                &meta.id,
                &curves,
                &bands,
                repositioned,
            ) {
                let mut proj_mut = project.clone();
                let side_map = proj_mut
                    .measurement
                    .repeatability
                    .entry(meta.side)
                    .or_default();
                let entry = side_map.entry(meta.position.clone()).or_default();
                if repositioned {
                    entry.repositioned_sigma_db = Some(rep.broadband_sigma_db);
                } else {
                    entry.static_sigma_db = Some(rep.broadband_sigma_db);
                }
                store.write_project_unlocked(&proj_mut)?;
                store.append_journal_unlocked(&JournalEvent::new(
                    "repeatability_updated",
                    actor,
                    Some(meta.side),
                    Some(meta.id.clone()),
                    format!(
                        "auto-updated {} repeatability at {} ({}) from {} vs {}: sigma={:.2} dB",
                        if repositioned {
                            "repositioned"
                        } else {
                            "static"
                        },
                        meta.position,
                        meta.side.as_str(),
                        orig_id,
                        meta.id,
                        rep.broadband_sigma_db
                    ),
                ))?;
            }
        }
    }

    store.append_journal_unlocked(&JournalEvent::new(
        "digest_computed",
        actor,
        Some(meta.side),
        Some(meta.id.clone()),
        format!("computed digest v{DIGEST_VERSION} for {}", meta.id),
    ))?;

    Ok(DigestRunResult {
        digest,
        recomputed_facts: true,
        recomputed_evaluation: true,
    })
}

/// Refresh stale, all, or one measurement digest (`xo_digest_refresh`, §7.3).
pub fn refresh_digests(
    store: &XoProjectStore,
    scope: RefreshScope,
    actor: AuthorKind,
) -> Result<Vec<DigestRunResult>, String> {
    let targets: Vec<String> = match &scope {
        RefreshScope::One(id) => vec![id.clone()],
        RefreshScope::Stale | RefreshScope::All => list_measurements(store)?
            .into_iter()
            .map(|m| m.id)
            .collect(),
    };
    let force_facts = matches!(scope, RefreshScope::All);
    let mut results = Vec::new();
    let mut touched_paths: Vec<String> = Vec::new();
    for id in targets {
        let r = compute_and_store_digest(store, &id, force_facts, actor)?;
        if r.recomputed_facts || r.recomputed_evaluation || matches!(scope, RefreshScope::One(_)) {
            touched_paths.push(format!("measurements/{id}/digest.yaml"));
            touched_paths.push(format!("measurements/{id}/curves.csv"));
            results.push(r);
        }
    }
    if !touched_paths.is_empty() {
        touched_paths.push("project.yaml".to_string());
        touched_paths.push("journal.yaml".to_string());
        let refs: Vec<&str> = touched_paths.iter().map(String::as_str).collect();
        let _ = crate::xover::repo::auto_commit_project_paths(
            store.root(),
            store.slug(),
            &format!("refresh {} digest(s)", results.len()),
            actor,
            &refs,
        );
    }
    Ok(results)
}

/// Apply `detail` (`brief | normal | full`) and optional band ID/name filtering to a digest (G9).
pub fn format_digest_detail(
    digest: &XoDigest,
    detail: DetailLevel,
    bands_filter: Option<&[String]>,
) -> XoDigest {
    let mut out = digest.clone();
    match detail {
        DetailLevel::Brief => {
            out.facts.features.truncate(5);
            out.facts.resonances.truncate(3);
            if let Some(ref mut n) = out.facts.naked {
                n.breakup_peaks.truncate(3);
            }
        }
        DetailLevel::Normal => {
            out.facts.features.truncate(12);
            out.facts.resonances.truncate(6);
        }
        DetailLevel::Full => {}
    }

    if let Some(filter) = bands_filter
        && !filter.is_empty()
    {
        out.evaluation
            .bands
            .retain(|b| filter.iter().any(|f| f == &b.id || f == &b.name));
        if let Some(ref mut dist) = out.facts.distortion {
            dist.by_band.retain(|k, _| {
                filter.iter().any(|f| f == k) || out.evaluation.bands.iter().any(|b| &b.id == k)
            });
        }
        out.facts.phase.excess_gd_ms_by_band.retain(|k, _| {
            filter.iter().any(|f| f == k) || out.evaluation.bands.iter().any(|b| &b.id == k)
        });
    }

    out
}

/// Compute repeatability σ (`RMS_diff / sqrt(2)`) between two comparable measurements (§7.3).
pub fn compute_repeatability_sigma(
    meas_a_id: &str,
    curves_a: &CurvesTable,
    meas_b_id: &str,
    curves_b: &CurvesTable,
    bands: &[BandSpec],
    repositioned: bool,
) -> Result<RepeatabilityReport, String> {
    if curves_a.rows.len() != curves_b.rows.len() {
        return Err("repeatability comparison requires matching curve grids".to_string());
    }
    let mut all_sq = Vec::new();
    let mut by_band = BTreeMap::new();

    for (b_idx, band) in bands.iter().enumerate() {
        let is_lf = band.name.eq_ignore_ascii_case("lf");
        let is_last = b_idx + 1 == bands.len();
        let mut sq = Vec::new();
        for (ra, rb) in curves_a.rows.iter().zip(curves_b.rows.iter()) {
            if !ra.valid || !rb.valid {
                continue;
            }
            let in_band = if is_last {
                ra.freq_hz >= band.range_hz[0] && ra.freq_hz <= band.range_hz[1]
            } else {
                ra.freq_hz >= band.range_hz[0] && ra.freq_hz < band.range_hz[1]
            };
            if in_band {
                let d = ra.spl_db_s6 - rb.spl_db_s6;
                if d.is_finite() {
                    sq.push(d * d);
                    if !is_lf {
                        all_sq.push(d * d);
                    }
                }
            }
        }
        if !sq.is_empty() {
            let rms = (sq.iter().sum::<f64>() / sq.len() as f64).sqrt();
            by_band.insert(band.id.clone(), round2(rms / 2.0_f64.sqrt()));
        }
    }

    if all_sq.is_empty() {
        return Err(
            "no overlapping valid frequency bins for repeatability computation".to_string(),
        );
    }
    let broad_rms = (all_sq.iter().sum::<f64>() / all_sq.len() as f64).sqrt();
    Ok(RepeatabilityReport {
        measurement_a: meas_a_id.to_string(),
        measurement_b: meas_b_id.to_string(),
        repositioned,
        broadband_sigma_db: round2(broad_rms / 2.0_f64.sqrt()),
        by_band_sigma_db: by_band,
    })
}

/// Record a repeatability measurement result into `project.yaml measurement.repeatability` (§7.3).
pub fn record_repeatability_baseline(
    store: &XoProjectStore,
    side: crate::xover::schema::Side,
    position: &str,
    report: &RepeatabilityReport,
    actor: AuthorKind,
) -> Result<(), String> {
    let _lock = ProjectLock::acquire(store.root())?;
    let mut proj = store.load_project()?;
    let side_map = proj.measurement.repeatability.entry(side).or_default();
    let entry = side_map.entry(position.to_string()).or_default();
    if report.repositioned {
        entry.repositioned_sigma_db = Some(report.broadband_sigma_db);
    } else {
        entry.static_sigma_db = Some(report.broadband_sigma_db);
    }
    store.write_project_unlocked(&proj)?;
    store.append_journal_unlocked(&JournalEvent::new(
        "repeatability_updated",
        actor,
        Some(side),
        Some(report.measurement_b.clone()),
        format!(
            "updated {} repeatability at {position} ({}): sigma={:.2} dB",
            if report.repositioned {
                "repositioned"
            } else {
                "static"
            },
            side.as_str(),
            report.broadband_sigma_db
        ),
    ))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Internal facts & evaluation computation
// ---------------------------------------------------------------------------

fn load_capture_meta_clipped(store: &XoProjectStore, measurement_id: &str) -> Option<usize> {
    let p = store
        .root()
        .join("measurements")
        .join(measurement_id)
        .join("capture.yaml");
    let text = std::fs::read_to_string(&p).ok()?;
    let cap: XoCaptureMeta = serde_yaml::from_str(&text).ok()?;
    Some(cap.clipped_samples)
}

fn compute_facts_and_curves(
    meta: &XoMeasurementMeta,
    project: &XoProject,
    state: Option<&XoState>,
    bands: &[BandSpec],
    data: &LoadedMeasurementData,
    capture_clipped: Option<usize>,
) -> Result<(DigestQuality, DigestFacts, CurvesTable), String> {
    let grid = digest_freq_grid();
    let freqs = &grid.freqs_hz;
    let n = freqs.len();

    let tweeter_only = is_meta_tweeter_only(meta, project);
    let tweeter_floor_hz = if tweeter_only {
        Some(TWEETER_MIN_SWEEP_HZ)
    } else {
        None
    };

    match data {
        LoadedMeasurementData::Impedance(z) => {
            let mag_on_grid = interp_log_freq(&z.freqs_hz, &z.mag_ohm, freqs);
            let phase_on_grid = match &z.phase_deg {
                Some(p) => interp_log_freq(&z.freqs_hz, p, freqs),
                None => vec![0.0; n],
            };
            let f_lo = z.freqs_hz.first().copied().unwrap_or(20.0);
            let f_hi = z.freqs_hz.last().copied().unwrap_or(20_000.0);
            let rows: Vec<CurveRow> = (0..n)
                .map(|i| CurveRow {
                    freq_hz: round2(freqs[i]),
                    spl_db: round2(mag_on_grid[i]),
                    spl_db_s6: round2(mag_on_grid[i]),
                    phase_deg: round1(phase_on_grid[i]),
                    minphase_deg: round1(phase_on_grid[i]),
                    phase_unwrapped_deg: round1(phase_on_grid[i]),
                    excess_gd_ms: 0.0,
                    h2_dbc: None,
                    h3_dbc: None,
                    thd_pct: None,
                    noise_db: None,
                    valid: freqs[i] >= f_lo && freqs[i] <= f_hi,
                })
                .collect();
            let quality = DigestQuality {
                snr_db: None,
                clipped_samples: 0,
                timing: TimingBasis::None,
                phase_comparable: false,
                cal_state: "uncalibrated".to_string(),
                gate_ms: None,
                gate_valid_above_hz: round_freq(f_lo),
                tweeter_floor_hz: None,
                confidence: ConfidenceLevel::Medium,
                reasons: vec!["electrical impedance curve (weak prior only per D3)".to_string()],
            };
            let ref_z = mag_on_grid
                .iter()
                .zip(freqs.iter())
                .filter(|(_, f)| (300.0..=3000.0).contains(*f))
                .map(|(z, _)| *z)
                .fold((0.0, 0usize), |acc, v| (acc.0 + v, acc.1 + 1));
            let facts = DigestFacts {
                ref_level_db: round2(if ref_z.1 > 0 {
                    ref_z.0 / ref_z.1 as f64
                } else {
                    8.0
                }),
                bandwidth: BandwidthSummary {
                    f6_low_hz: Some(round_freq(f_lo)),
                    f6_high_hz: Some(round_freq(f_hi)),
                    note: Some("impedance magnitude in Ohms stored in spl_db column".to_string()),
                },
                features: Vec::new(),
                resonances: Vec::new(),
                distortion: None,
                phase: DigestPhase {
                    excess_gd_ms_by_band: BTreeMap::new(),
                    phase_ref: "impedance".to_string(),
                },
                naked: None,
                null_rel_ref_db: None,
            };
            Ok((
                quality,
                facts,
                CurvesTable {
                    phase_ref: "impedance".to_string(),
                    rows,
                },
            ))
        }
        LoadedMeasurementData::Acoustic(m) => compute_acoustic_facts_and_curves(
            meta,
            project,
            state,
            bands,
            m,
            &grid,
            tweeter_floor_hz,
            capture_clipped,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_acoustic_facts_and_curves(
    meta: &XoMeasurementMeta,
    project: &XoProject,
    state: Option<&XoState>,
    bands: &[BandSpec],
    m: &Measurement,
    grid: &LogFreqGrid,
    tweeter_floor_hz: Option<f64>,
    capture_clipped: Option<usize>,
) -> Result<(DigestQuality, DigestFacts, CurvesTable), String> {
    let freqs = &grid.freqs_hz;
    let n = freqs.len();

    let mut reasons: Vec<String> = Vec::new();
    let mut snr_db: Option<f64> = None;
    let mut clipped_samples = capture_clipped.unwrap_or(0);
    let mut gate_ms: Option<f64> = meta.gating.as_ref().map(|g| g.window_ms);
    let mut gate_valid_above_hz: f64;
    let mut resonances: Vec<DigestResonance> = Vec::new();

    let (spl_raw, measured_phase_opt, data_f_lo, data_f_hi) = if let (Some(ir), Some(fs)) =
        (&m.ir, m.sample_rate_hz)
    {
        let arrival = find_direct_arrival(ir, m.ir_peak_index)?;
        let peak_abs = ir.iter().fold(0.0_f64, |acc, &x| acc.max(x.abs()));
        // C-10: only apply IR flat-top clipping heuristic when capture.yaml wasn't present,
        // requiring >= 3 consecutive samples at >= 0.999 so normalized 1.0 peak IRs aren't
        // falsely flagged as clipped!
        if capture_clipped.is_none() && (0.999..=1.05).contains(&peak_abs) {
            let mut run = 0usize;
            let mut flat_top_samples = 0usize;
            for &x in ir {
                if x.abs() >= 0.999 {
                    run += 1;
                } else {
                    if run >= 3 {
                        flat_top_samples += run;
                    }
                    run = 0;
                }
            }
            if run >= 3 {
                flat_top_samples += run;
            }
            clipped_samples = flat_top_samples;
        }
        // C-22: estimate IR SNR from direct peak vs quieter half of the late tail
        let min_after_peak = arrival.peak_index + (fs as usize / 20);
        let late_start = (ir.len() * 3 / 4).max(min_after_peak);
        let tail_start = if late_start + 32 < ir.len() {
            late_start
        } else {
            min_after_peak.min(ir.len().saturating_sub(64))
        };
        if tail_start + 32 < ir.len() {
            let tail = &ir[tail_start..];
            let chunk_len = (tail.len() / 4).max(16);
            let mut chunk_rms: Vec<f64> = tail
                .chunks(chunk_len)
                .filter(|c| c.len() >= 16)
                .map(|c| (c.iter().map(|x| x * x).sum::<f64>() / c.len() as f64).sqrt())
                .collect();
            chunk_rms.sort_by(|a, b| a.total_cmp(b));
            let rms_noise = if chunk_rms.is_empty() {
                (tail.iter().map(|x| x * x).sum::<f64>() / tail.len() as f64).sqrt()
            } else {
                // Use the lower-median (2nd quietest of 4) chunk so a single reflection spike doesn't crush SNR
                chunk_rms[chunk_rms.len() / 4]
            };
            if peak_abs > 0.0 && rms_noise > 0.0 {
                snr_db = Some(round1(
                    (20.0 * (peak_abs / rms_noise).log10()).clamp(0.0, 120.0),
                ));
            } else if peak_abs > 0.0 {
                snr_db = Some(96.0);
            }
        }

        // Detect first reflection to infer gate window when gating not explicitly set
        if gate_ms.is_none()
            && let Ok(etc) = analyze_reflections(ir, fs)
            && let Some(first_ms) = etc.first_reflection_ms
            && first_ms >= 1.5
        {
            gate_ms = Some(round1((first_ms - 0.2).max(1.5)));
        }

        let fdw_cfg = if let Some(gms) = gate_ms {
            FdwConfig {
                cycles_hf: 15.0,
                max_window_s: (gms / 1000.0).max(0.002),
                ..FdwConfig::default()
            }
        } else {
            FdwConfig {
                cycles_hf: 15.0,
                ..FdwConfig::default()
            }
        };

        let spec = compute_fdw_spectrum(ir, fs, arrival.peak_index, grid, &fdw_cfg)?;
        let phase_an = analyze_direct_phase(ir, fs, arrival, grid)?;
        let mut measured_phase_rad = phase_an.measured_phase_rad;
        if meta.timing.reference == TimingBasis::Acoustic {
            // Preserve exact inter-measurement arrival timing relative to a shared origin
            // instead of zeroing each measurement on its own impulse peak (X9 / §6.3).
            let ref_sample = 2_048.0_f64;
            let delta_s = (arrival.fractional_peak_index - ref_sample) / f64::from(fs);
            for (i, &f) in grid.freqs_hz.iter().enumerate() {
                measured_phase_rad[i] -= 2.0 * std::f64::consts::PI * f * delta_s;
            }
        }

        let mut raw_decay_peaks: Vec<(f64, f64, f64)> = Vec::new();
        if let Ok(decay) = analyze_decay(ir, fs, arrival.peak_index, grid, &DecayConfig::default())
        {
            for pk in decay.peaks.into_iter().take(16) {
                if pk.freq_hz >= 100.0 && pk.excess_db >= 4.5 {
                    raw_decay_peaks.push((pk.freq_hz, pk.excess_db, pk.bandwidth_oct));
                }
            }
        }

        gate_valid_above_hz = match gate_ms {
            Some(gms) => round_freq((1500.0 / gms).clamp(20.0, 2000.0)),
            None => {
                let avail_ms =
                    ((ir.len().saturating_sub(arrival.peak_index)) as f64 / f64::from(fs)) * 1000.0;
                round_freq((1500.0 / avail_ms.max(2.0)).clamp(20.0, 2000.0))
            }
        };

        // G3-2: Respect `meta.sweep` start/end (with 5%/4% edge margin) so bins beyond the
        // actual swept excitation (e.g. 20480 Hz on a 20 kHz sweep) are marked invalid.
        let nyq_cap = (f64::from(fs) * 0.45).min(22_000.0);
        let ir_f_lo = meta
            .sweep
            .as_ref()
            .and_then(|s| s.start_hz)
            .filter(|f| f.is_finite() && *f > 0.0)
            .map(|f| (f * 1.05).max(20.0))
            .unwrap_or(20.0);
        let ir_f_hi = meta
            .sweep
            .as_ref()
            .and_then(|s| s.end_hz)
            .filter(|f| f.is_finite() && *f > 0.0)
            .map(|f| (f * 0.96).min(nyq_cap))
            .unwrap_or(nyq_cap)
            .max(ir_f_lo * 1.2);

        let eff_res_lo = gate_valid_above_hz
            .max(tweeter_floor_hz.unwrap_or(0.0))
            .max(ir_f_lo)
            .max(100.0);
        let eff_res_hi = ir_f_hi * 0.98;
        for (f_hz, excess_db, bw_oct) in raw_decay_peaks {
            if f_hz >= eff_res_lo && f_hz <= eff_res_hi {
                resonances.push(DigestResonance {
                    f_hz: round_freq(f_hz),
                    excess_db: round1(excess_db),
                    bandwidth_oct: round2(bw_oct),
                });
                if resonances.len() >= 8 {
                    break;
                }
            }
        }

        (spec.mag_db, Some(measured_phase_rad), ir_f_lo, ir_f_hi)
    } else if let Some(fr) = &m.fr {
        let f_lo = fr.freqs_hz.first().copied().unwrap_or(20.0);
        let f_hi = fr.freqs_hz.last().copied().unwrap_or(20_000.0);
        let spl = interp_log_freq(&fr.freqs_hz, &fr.spl_db, freqs);
        let meas_unw_opt = fr.phase_deg.as_ref().map(|ph_deg| {
            let raw_rad: Vec<f64> = ph_deg.iter().map(|d| d.to_radians()).collect();
            let unw_src = unwrap_phase(&raw_rad);
            interp_log_freq(&fr.freqs_hz, &unw_src, freqs)
        });
        gate_valid_above_hz = match gate_ms {
            Some(gms) => round_freq((1500.0 / gms).max(f_lo)),
            None => round_freq(f_lo.max(20.0)),
        };
        (spl, meas_unw_opt, f_lo, f_hi)
    } else {
        return Err(format!(
            "measurement '{}' contains neither an IR nor a frequency response curve",
            meta.id
        ));
    };

    if let Some(floor) = tweeter_floor_hz {
        gate_valid_above_hz = gate_valid_above_hz.max(floor);
    }

    // Validity mask per frequency bin (respects gate, data range, and D11 tweeter 800 Hz floor)
    let valid_mask: Vec<bool> = freqs
        .iter()
        .map(|&f| {
            let above_floor = tweeter_floor_hz.map(|fl| f >= fl).unwrap_or(true);
            above_floor
                && f >= data_f_lo * 0.999
                && f <= data_f_hi * 1.001
                && f >= gate_valid_above_hz
        })
        .collect();

    // C-15 / C3-8: reconstruct clean HF-extrapolated 384 kHz minimum phase for both IR and FR
    // paths, deriving qts = qms*qes/(qms+qes) when qts is omitted.
    let (single_way_fs, single_way_qts) = if meta.active_ways.len() == 1 {
        let ds = project
            .drivers
            .get(&meta.active_ways[0])
            .and_then(|d| d.datasheet.as_ref());
        (ds.and_then(|d| d.fs_hz), ds.and_then(effective_driver_qts))
    } else {
        (None, None)
    };
    let minphase_rad =
        crate::xover::timing_fit::reconstruct_band_min_phase_rad_from_arrays_with_qts(
            freqs,
            &spl_raw,
            &valid_mask,
            single_way_fs,
            single_way_qts,
        );
    let (phase_unwrapped_rad, excess_gd_ms) = match measured_phase_opt {
        Some(meas_unw) => {
            let excess: Vec<f64> = meas_unw
                .iter()
                .zip(minphase_rad.iter())
                .map(|(mp, mm)| mp - mm)
                .collect();
            let gd = phase_to_group_delay_ms(freqs, &excess);
            (meas_unw, gd)
        }
        None => (minphase_rad.clone(), vec![0.0; n]),
    };

    // Smooth curves reusing analysis::smoothing (`oct_fraction` is 1/N octaves)
    let spl_s6 = smooth_fractional_octave(freqs, &spl_raw, 1.0 / 6.0)?;
    let spl_s24 = smooth_fractional_octave(freqs, &spl_raw, 1.0 / 24.0)?;

    // Reference level: for multi-way measurements use project ref_band_hz; for single-driver
    // measurements (driver_solo, driver_naked, naked_probe, nearfield, port) anchor on that
    // way's own passband derived from project crossovers so tweeter solos aren't anchored on
    // their 300-3000 Hz stopband (C-1 / D-1).
    let ref_band = project.goals.target.ref_band_hz;
    let way_passband = if meta.active_ways.len() == 1
        && matches!(
            meta.kind,
            MeasurementKind::DriverSolo
                | MeasurementKind::DriverNaked
                | MeasurementKind::NakedProbe
                | MeasurementKind::Nearfield
                | MeasurementKind::Port
        ) {
        let w = &meta.active_ways[0];
        let xo_lo = project
            .crossovers
            .iter()
            .filter(|c| &c.between[1] == w)
            .map(|c| c.target_hz)
            .fold(None, |acc: Option<f64>, f| {
                Some(acc.map_or(f, |a| a.max(f)))
            });
        let xo_hi = project
            .crossovers
            .iter()
            .filter(|c| &c.between[0] == w)
            .map(|c| c.target_hz)
            .fold(None, |acc: Option<f64>, f| {
                Some(acc.map_or(f, |a| a.min(f)))
            });
        let pb_lo = xo_lo
            .map(|f| f * 1.5)
            .unwrap_or_else(|| {
                // Lowest way (woofer): anchor below its upper crossover even when xo_hi < ref_band[0]
                let default_lo = match xo_hi {
                    Some(hi) if hi / 1.5 <= ref_band[0] * 1.3 => {
                        (hi / 4.0).clamp(60.0, ref_band[0])
                    }
                    _ => ref_band[0],
                };
                default_lo
            })
            .max(gate_valid_above_hz);
        let pb_hi = xo_hi.map(|f| f / 1.5).unwrap_or(10_000.0);
        if pb_hi > pb_lo * 1.2 {
            Some([pb_lo, pb_hi])
        } else {
            None
        }
    } else {
        None
    };

    let ref_level_db = way_passband
        .and_then(|pb| mean_in_range(freqs, &spl_s6, &valid_mask, pb[0], pb[1]))
        .or_else(|| mean_in_range(freqs, &spl_s6, &valid_mask, ref_band[0], ref_band[1]))
        .or_else(|| mean_in_range(freqs, &spl_s6, &valid_mask, gate_valid_above_hz, 10_000.0))
        .unwrap_or(0.0);

    // Bandwidth (-6 dB points relative to ref_level_db within valid data)
    let (f6_low, f6_high, bw_note) = compute_bandwidth_f6(
        freqs,
        &spl_s6,
        &valid_mask,
        ref_level_db,
        gate_valid_above_hz,
    );

    // Peak/dip feature finder on 1/24-oct smoothed data
    let features = find_spectral_features(freqs, &spl_s24, &valid_mask);

    // Harmonic distortion interpolation + per-band summaries
    let (h2_grid, h3_grid, thd_grid, noise_grid, distortion_summary) =
        extract_distortion_grid_and_bands(m, meta, freqs, &valid_mask, bands);

    // Excess GD per band
    let mut excess_gd_by_band = BTreeMap::new();
    for b in bands {
        if let Some(med) = median_in_range(
            freqs,
            &excess_gd_ms,
            &valid_mask,
            b.range_hz[0],
            b.range_hz[1],
        ) {
            excess_gd_by_band.insert(b.id.clone(), round2(med));
        }
    }

    // Quality confidence
    if clipped_samples > 0 {
        reasons.push(format!("{clipped_samples} clipped sample(s) detected"));
    }
    if let Some(s) = snr_db
        && s < 25.0
    {
        reasons.push(format!("low SNR ({s:.1} dB)"));
    }
    // G3-10: Treat a concrete `meta.mic.cal` filename/label (not "uncalibrated"/"unknown") as
    // applied external calibration so live-captured WAVs with applied UMIK-1 cal do not get
    // downgraded to Medium with "mic calibration state is Unknown".
    let meta_cal_applied = meta.mic.as_ref().is_some_and(|mc| {
        let c = mc.cal.trim();
        !c.is_empty()
            && !c.eq_ignore_ascii_case("uncalibrated")
            && !c.eq_ignore_ascii_case("unknown")
    });
    if !meta_cal_applied
        && (m.cal_state == CalibrationState::Unknown
            || m.cal_state == CalibrationState::Uncalibrated)
    {
        reasons.push(format!("mic calibration state is {:?}", m.cal_state));
    }
    if tweeter_floor_hz.is_some() && meta.warnings.iter().any(|w| w.contains("swept below")) {
        reasons.push("tweeter swept below 800 Hz floor (D11); < 800 Hz masked invalid".to_string());
    }
    let confidence = if clipped_samples > 0 || snr_db.map(|s| s < 15.0).unwrap_or(false) {
        ConfidenceLevel::Low
    } else if !reasons.is_empty() {
        ConfidenceLevel::Medium
    } else {
        ConfidenceLevel::High
    };

    let phase_ref = match meta.timing.reference {
        TimingBasis::Acoustic => "acoustic".to_string(),
        TimingBasis::None | TimingBasis::Estimated => "own_peak".to_string(),
    };

    let quality = DigestQuality {
        snr_db,
        clipped_samples,
        timing: meta.timing.reference,
        phase_comparable: meta.timing.reference == TimingBasis::Acoustic,
        cal_state: meta
            .mic
            .as_ref()
            .map(|mc| mc.cal.clone())
            .unwrap_or_else(|| format!("{:?}", m.cal_state).to_ascii_lowercase()),
        gate_ms,
        gate_valid_above_hz: round_freq(gate_valid_above_hz),
        tweeter_floor_hz,
        confidence,
        reasons,
    };

    // Naked-driver facts (§6.7)
    let naked = if meta.kind == MeasurementKind::DriverNaked {
        Some(compute_naked_facts(
            meta,
            project,
            state,
            bands,
            freqs,
            &spl_s6,
            &valid_mask,
            ref_level_db,
            &features,
            f6_low,
            f6_high,
            &thd_grid,
        ))
    } else {
        None
    };

    let null_rel_ref_db = if meta.kind == MeasurementKind::NullReverse {
        let xo_range = meta
            .crossover
            .as_deref()
            .and_then(|cid| project.crossovers.iter().find(|x| x.id == cid))
            .map(|x| [x.target_hz * 0.35, x.target_hz * 2.5])
            .unwrap_or([200.0, 10_000.0]);
        let min_in_xo = freqs
            .iter()
            .zip(spl_s24.iter())
            .zip(valid_mask.iter())
            .filter(|&((&f, &v), &ok)| ok && f >= xo_range[0] && f <= xo_range[1] && v.is_finite())
            .map(|((_, &v), _)| v)
            .fold(f64::INFINITY, f64::min);
        if min_in_xo.is_finite() {
            Some(round1(min_in_xo - ref_level_db))
        } else {
            None
        }
    } else {
        None
    };

    let facts = DigestFacts {
        ref_level_db: round2(ref_level_db),
        bandwidth: BandwidthSummary {
            f6_low_hz: f6_low.map(round_freq),
            f6_high_hz: f6_high.map(round_freq),
            note: bw_note,
        },
        features,
        resonances,
        distortion: distortion_summary,
        phase: DigestPhase {
            excess_gd_ms_by_band: excess_gd_by_band,
            phase_ref: phase_ref.clone(),
        },
        naked,
        null_rel_ref_db,
    };

    let rows: Vec<CurveRow> = (0..n)
        .map(|i| {
            let wrapped = wrap_deg(phase_unwrapped_rad[i].to_degrees());
            CurveRow {
                freq_hz: round2(freqs[i]),
                spl_db: round2(spl_raw[i]),
                spl_db_s6: round2(spl_s6[i]),
                phase_deg: round1(wrapped),
                minphase_deg: round1(wrap_deg(minphase_rad[i].to_degrees())),
                phase_unwrapped_deg: round1(phase_unwrapped_rad[i].to_degrees()),
                excess_gd_ms: round3(excess_gd_ms[i]),
                h2_dbc: h2_grid[i].map(round2),
                h3_dbc: h3_grid[i].map(round2),
                thd_pct: thd_grid[i].map(round2),
                noise_db: noise_grid[i].map(round2),
                valid: valid_mask[i],
            }
        })
        .collect();

    Ok((quality, facts, CurvesTable { phase_ref, rows }))
}

#[allow(clippy::too_many_arguments)]
fn compute_evaluation(
    meta: &XoMeasurementMeta,
    project: &XoProject,
    state: Option<&XoState>,
    bands: &[BandSpec],
    curves: &CurvesTable,
    facts: &DigestFacts,
    null_test: Option<&crate::xover::schema::NullTestSummary>,
    g_sha: &str,
    bp_sha: &str,
    ai_sha: &str,
) -> DigestEvaluation {
    let freqs: Vec<f64> = curves.rows.iter().map(|r| r.freq_hz).collect();
    let spl_s6: Vec<f64> = curves.rows.iter().map(|r| r.spl_db_s6).collect();
    let valid: Vec<bool> = curves.rows.iter().map(|r| r.valid).collect();

    let target_curve = build_target_curve(meta, project, state, &freqs, facts.ref_level_db);
    let tol = project.goals.tolerance_db;

    let mut band_evals = Vec::with_capacity(bands.len());
    for band in bands {
        let mut total_in_band = 0usize;
        let mut idxs = Vec::new();
        for (i, &f) in freqs.iter().enumerate() {
            if f >= band.range_hz[0] && f <= band.range_hz[1] {
                total_in_band += 1;
                if valid[i] {
                    idxs.push(i);
                }
            }
        }

        if total_in_band == 0 || (idxs.len() as f64) < 0.30 * (total_in_band as f64) {
            let is_farfield_lf = band.name == "lf"
                && !is_meta_tweeter_only(meta, project)
                && !matches!(
                    meta.kind,
                    MeasurementKind::Nearfield | MeasurementKind::Port
                )
                && !project
                    .measurement
                    .positions
                    .get(&meta.position)
                    .map(|p| p.nearfield)
                    .unwrap_or(false);
            let (verdict, msg) = if is_farfield_lf {
                // C-21: 1m gated sweeps cannot resolve 20-200 Hz LF; mark NotApplicable rather than InvalidData
                (
                    BandVerdict::NotApplicable,
                    "LF below far-field gate validity; use nearfield/port measurement".to_string(),
                )
            } else {
                (
                    BandVerdict::InvalidData,
                    "insufficient valid bins (below gate validity or 800 Hz tweeter floor)"
                        .to_string(),
                )
            };
            band_evals.push(BandEvaluation {
                id: band.id.clone(),
                name: band.name.clone(),
                range_hz: band.range_hz,
                verdict,
                metrics: BandMetrics::default(),
                issues: vec![msg],
            });
            continue;
        }

        // Special handling for null_reverse: only the target xo band is evaluated
        if meta.kind == MeasurementKind::NullReverse {
            let is_target_xo = meta
                .crossover
                .as_deref()
                .map(|xo| band.name == format!("xo:{xo}"))
                .unwrap_or(false);
            if !is_target_xo {
                band_evals.push(BandEvaluation {
                    id: band.id.clone(),
                    name: band.name.clone(),
                    range_hz: band.range_hz,
                    verdict: BandVerdict::NotApplicable,
                    metrics: BandMetrics::default(),
                    issues: Vec::new(),
                });
                continue;
            }
            let (verdict, depth) = if let Some(nt) = null_test {
                let v = match nt.meets_target {
                    Some(true) => BandVerdict::Good,
                    Some(false) if nt.null_depth_db <= -12.0 => BandVerdict::NeedsWork,
                    Some(false) => BandVerdict::Bad,
                    None => BandVerdict::Acceptable,
                };
                (v, Some(nt.null_depth_db))
            } else {
                (BandVerdict::Acceptable, None)
            };
            band_evals.push(BandEvaluation {
                id: band.id.clone(),
                name: band.name.clone(),
                range_hz: band.range_hz,
                verdict,
                metrics: BandMetrics {
                    null_depth_db: depth,
                    ..Default::default()
                },
                issues: Vec::new(),
            });
            continue;
        }

        // Standard target-relative band evaluation (summed / pair_sum / driver_solo / naked)
        let mut dev_sum = 0.0;
        let mut dev_sq_sum = 0.0;
        let mut max_abs_dev = -1.0_f64;
        let mut max_dev_signed = 0.0;
        let mut max_dev_hz = freqs[idxs[0]];
        let mut within_tol = 0usize;

        for &i in &idxs {
            let d = spl_s6[i] - target_curve[i];
            dev_sum += d;
            dev_sq_sum += d * d;
            if d.abs() > max_abs_dev {
                max_abs_dev = d.abs();
                max_dev_signed = d;
                max_dev_hz = freqs[i];
            }
            if d.abs() <= tol {
                within_tol += 1;
            }
        }

        let cnt = idxs.len() as f64;
        let level_mean = dev_sum / cnt;
        let dev_rms = (dev_sq_sum / cnt).sqrt();
        let within_pct = 100.0 * (within_tol as f64) / cnt;
        let tilt = ols_slope_db_per_oct(&freqs, &spl_s6, &idxs);

        let thd_max = facts
            .distortion
            .as_ref()
            .and_then(|d| d.by_band.get(&band.id))
            .map(|b| b.thd_pct_max);

        let mut issues = Vec::new();
        if let Some(limits) = &project.goals.distortion_limits
            && let Some(t_max) = thd_max
        {
            for (range_str, &limit_pct) in &limits.thd_pct {
                if range_overlaps(range_str, band.range_hz) && t_max > limit_pct {
                    issues.push(format!("THD {t_max:.2}% exceeds {limit_pct:.2}% limit"));
                }
            }
        }

        let target_mean = idxs.iter().map(|&i| target_curve[i]).sum::<f64>() / cnt;
        let is_solo_deep_stopband =
            meta.kind == MeasurementKind::DriverSolo && target_mean < facts.ref_level_db - 22.0;

        let verdict = if meta.kind == MeasurementKind::Impedance
            || meta.kind == MeasurementKind::DriverNaked
            || meta.kind == MeasurementKind::NakedProbe
            || is_solo_deep_stopband
        {
            BandVerdict::NotApplicable
        } else if dev_rms <= tol * 0.65 && max_abs_dev <= tol * 1.2 && issues.is_empty() {
            BandVerdict::Good
        } else if dev_rms <= tol && max_abs_dev <= tol * 1.8 {
            BandVerdict::Acceptable
        } else if dev_rms <= tol * 1.8 {
            BandVerdict::NeedsWork
        } else {
            BandVerdict::Bad
        };

        band_evals.push(BandEvaluation {
            id: band.id.clone(),
            name: band.name.clone(),
            range_hz: band.range_hz,
            verdict,
            metrics: BandMetrics {
                level_mean_db: Some(round2(level_mean)),
                tilt_db_per_oct: Some(round2(tilt)),
                dev_rms_db: Some(round2(dev_rms)),
                max_dev_db: Some(MaxDeviation {
                    value_db: round2(max_dev_signed),
                    at_hz: round_freq(max_dev_hz),
                }),
                within_tolerance_pct: Some(round1(within_pct)),
                null_depth_db: None,
                thd_pct_max: thd_max,
            },
            issues,
        });
    }

    let summary = build_evaluation_summary(meta, facts, &band_evals);

    DigestEvaluation {
        goals_sha: g_sha.to_string(),
        band_plan_sha: bp_sha.to_string(),
        alignment_intent_sha: ai_sha.to_string(),
        summary,
        bands: band_evals,
        problems_touched: Vec::new(),
    }
}

fn build_target_curve(
    meta: &XoMeasurementMeta,
    project: &XoProject,
    state: Option<&XoState>,
    freqs: &[f64],
    ref_level_db: f64,
) -> Vec<f64> {
    // Base target curve (flat or tilt anchored at 1 kHz)
    let mut base: Vec<f64> = freqs
        .iter()
        .map(|&f| match project.goals.target.kind {
            TargetGoalKind::Tilt => {
                let slope = project.goals.target.tilt_db_per_oct.unwrap_or(0.0);
                ref_level_db + slope * (f / 1000.0).log2()
            }
            TargetGoalKind::Flat | TargetGoalKind::CurveFile => ref_level_db,
        })
        .collect();

    // For driver_solo, shape target by the way's intended acoustic crossover slope (§7.1, C-9)
    if meta.kind == MeasurementKind::DriverSolo
        && let Some(way_id) = meta.active_ways.first()
    {
        for xo in &project.crossovers {
            let way_intent = state
                .and_then(|s| s.ways.get(way_id))
                .and_then(|w| w.alignment_intent.as_deref());
            // C-9: if a 3-way mid's way-level intent specifies `@fc` targeting a different
            // crossover (> 0.7 oct away from `xo.target_hz`), use `xo.alignment_intent` / `xo.target_hz`.
            let effective_intent = match way_intent {
                Some(wi) => {
                    let (_, _, parsed_fc) = parse_alignment_intent(Some(wi), xo.target_hz);
                    if (parsed_fc / xo.target_hz).log2().abs() > 0.7 {
                        xo.alignment_intent.as_deref()
                    } else {
                        Some(wi)
                    }
                }
                None => xo.alignment_intent.as_deref(),
            };
            let (family, order, fc) = parse_alignment_intent(effective_intent, xo.target_hz);
            if &xo.between[0] == way_id {
                // Lower way -> low-pass rolloff
                for (i, &f) in freqs.iter().enumerate() {
                    base[i] += ideal_acoustic_slope_db(family, order, true, f / fc);
                }
            } else if &xo.between[1] == way_id {
                // Upper way -> high-pass rolloff
                for (i, &f) in freqs.iter().enumerate() {
                    base[i] += ideal_acoustic_slope_db(family, order, false, f / fc);
                }
            }
        }
    }

    base
}

fn parse_alignment_intent(intent: Option<&str>, fallback_fc: f64) -> (&'static str, u8, f64) {
    let Some(s) = intent else {
        return ("lr", 4, fallback_fc);
    };
    let lower = s.to_ascii_lowercase();
    let (head, fc) = if let Some((a, b)) = lower.split_once('@') {
        let parsed_fc = crate::xover::units::parse_frequency(b).unwrap_or(fallback_fc);
        (a.trim(), parsed_fc)
    } else {
        (lower.trim(), fallback_fc)
    };
    let family = if head.starts_with("bw") || head.contains("butter") {
        "bw"
    } else {
        "lr"
    };
    let order = head
        .chars()
        .find(|c| c.is_ascii_digit())
        .and_then(|c| c.to_digit(10))
        .map(|d| d as u8)
        .unwrap_or(4);
    (family, order, fc)
}

fn ideal_acoustic_slope_db(family: &str, order: u8, is_lp: bool, norm_f: f64) -> f64 {
    let u = norm_f.max(1e-6);
    let mag = match (family, order, is_lp) {
        ("lr", 2, true) => 1.0 / (1.0 + u * u),
        ("lr", 2, false) => (u * u) / (1.0 + u * u),
        ("lr", 4, true) => 1.0 / (1.0 + u.powi(4)),
        ("lr", 4, false) => u.powi(4) / (1.0 + u.powi(4)),
        ("bw", o, true) => 1.0 / (1.0 + u.powi(2 * i32::from(o))).sqrt(),
        ("bw", o, false) => u.powi(i32::from(o)) / (1.0 + u.powi(2 * i32::from(o))).sqrt(),
        (_, o, true) => 1.0 / (1.0 + u.powi(i32::from(o))),
        (_, o, false) => u.powi(i32::from(o)) / (1.0 + u.powi(i32::from(o))),
    };
    20.0 * mag.max(1e-6).log10()
}

/// Detect spectral peaks & dips with parabolic sub-bin frequency and exact half-power Q
/// on 1/24-oct smoothed magnitude (§7.1, X5 tests, C-2, C2-3).
///
/// Uses an iteratively reweighted penalized Whittaker spline (`(W + λ D₂ᵀ D₂) b = W y`,
/// exact O(n) pentadiagonal LDLᵀ solve) on the uniform 48-PPO log-frequency grid:
/// - `D₂ b = 0` on any straight stopband skirt (`-12/-24/-30 dB/oct`), giving zero bias and
///   zero 2× over-read on stopband cone breakup.
/// - Smooth LR4/BW4 crossover knees stay below the IRLS outlier threshold (~0.9 dB), producing
///   zero fake knee peaks with a single continuous C² baseline.
/// - IRLS Tukey biweight downweights resonant peaks & dips of any Q (including Q=1..2) so the
///   spline bridges across the full resonance width without mask truncation or W-splitting.
/// - Merges adjacent same-type extrema whose separating ridge is < 1.0 dB.
pub fn find_spectral_features(
    freqs: &[f64],
    spl_s24: &[f64],
    valid: &[bool],
) -> Vec<SpectralFeature> {
    let n = freqs.len();
    if n < 36 {
        return Vec::new();
    }

    let (diff_clean, ok2) = compute_whittaker_baseline_diff(freqs, spl_s24, valid);

    let mut raw_feats: Vec<(usize, SpectralFeature)> = Vec::new();
    for i in 2..n.saturating_sub(2) {
        if !ok2[i] || !valid[i - 1] || !valid[i + 1] {
            continue;
        }
        let d = diff_clean[i];
        let is_peak = d >= 1.5
            && d >= diff_clean[i - 1]
            && d >= diff_clean[i + 1]
            && d >= diff_clean[i - 2]
            && d >= diff_clean[i + 2];
        let is_dip = d <= -1.5
            && d <= diff_clean[i - 1]
            && d <= diff_clean[i + 1]
            && d <= diff_clean[i - 2]
            && d <= diff_clean[i + 2];

        if !is_peak && !is_dip {
            continue;
        }

        // Parabolic sub-bin refinement in log-frequency index
        let y0 = diff_clean[i - 1];
        let y1 = diff_clean[i];
        let y2 = diff_clean[i + 1];
        let denom = y0 - 2.0 * y1 + y2;
        let delta = if denom.abs() > 1e-12 {
            (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        let f0 = freqs[i] * 2.0_f64.powf(delta / 48.0);
        let mag_db = y1 - 0.25 * (y0 - y2) * delta;
        if mag_db.abs() < 1.5 {
            continue;
        }

        // Exact half-power threshold for peaking/dipping filter:
        // |H|^2 = (1 + G^2)/2 -> thresh_db = ±10*log10((1 + 10^(|mag_db|/10)) / 2)
        let g2 = 10.0_f64.powf(mag_db.abs() / 10.0);
        let half_thresh_abs = 10.0 * ((1.0 + g2) * 0.5).log10();

        let mut f_lo = freqs[i] * 0.5;
        for j in (1..=i).rev() {
            if !valid[j] {
                break;
            }
            let cur = if is_peak {
                diff_clean[j]
            } else {
                -diff_clean[j]
            };
            let prev = if is_peak {
                diff_clean[j - 1]
            } else {
                -diff_clean[j - 1]
            };
            if cur >= half_thresh_abs && prev < half_thresh_abs {
                let frac = ((half_thresh_abs - prev) / (cur - prev).max(1e-9)).clamp(0.0, 1.0);
                f_lo = freqs[j - 1] * (freqs[j] / freqs[j - 1]).powf(frac);
                break;
            }
        }
        let mut f_hi = freqs[i] * 2.0;
        for j in i..n - 1 {
            if !valid[j] {
                break;
            }
            let cur = if is_peak {
                diff_clean[j]
            } else {
                -diff_clean[j]
            };
            let next = if is_peak {
                diff_clean[j + 1]
            } else {
                -diff_clean[j + 1]
            };
            if cur >= half_thresh_abs && next < half_thresh_abs {
                let frac = ((cur - half_thresh_abs) / (cur - next).max(1e-9)).clamp(0.0, 1.0);
                f_hi = freqs[j] * (freqs[j + 1] / freqs[j]).powf(frac);
                break;
            }
        }
        let bw = (f_hi - f_lo).max(f0 * 0.02);
        let q = (f0 / bw).clamp(0.3, 40.0);

        raw_feats.push((
            i,
            SpectralFeature {
                feature_type: if is_peak {
                    FeatureType::Peak
                } else {
                    FeatureType::Dip
                },
                f_hz: round_freq(f0),
                magnitude_db: round1(mag_db),
                q: round1(q),
                note: None,
            },
        ));
    }

    // Merge adjacent same-type extrema whose separating ridge is < 1.0 dB (C2-3).
    raw_feats.sort_by_key(|(idx, _)| *idx);
    let mut merged: Vec<(usize, SpectralFeature)> = Vec::new();
    for (idx, feat) in raw_feats {
        if let Some((prev_idx, prev_feat)) = merged.last_mut()
            && prev_feat.feature_type == feat.feature_type
        {
            let lo = (*prev_idx).min(idx);
            let hi = (*prev_idx).max(idx);
            let valley = if feat.feature_type == FeatureType::Peak {
                diff_clean[lo..=hi]
                    .iter()
                    .copied()
                    .fold(f64::INFINITY, f64::min)
            } else {
                diff_clean[lo..=hi]
                    .iter()
                    .copied()
                    .fold(f64::NEG_INFINITY, f64::max)
            };
            let smaller_abs = prev_feat.magnitude_db.abs().min(feat.magnitude_db.abs());
            let ridge_depth = if feat.feature_type == FeatureType::Peak {
                smaller_abs - valley
            } else {
                smaller_abs - (-valley)
            };
            if ridge_depth < 1.0 {
                if feat.magnitude_db.abs() > prev_feat.magnitude_db.abs() {
                    *prev_idx = idx;
                    *prev_feat = feat;
                }
                continue;
            }
        }
        merged.push((idx, feat));
    }

    // Sort by |magnitude_db| descending and deduplicate features within 1/6 octave
    merged.sort_by(|a, b| b.1.magnitude_db.abs().total_cmp(&a.1.magnitude_db.abs()));
    let mut kept: Vec<SpectralFeature> = Vec::new();
    for (_, feat) in merged {
        let too_close = kept.iter().any(|k| {
            k.feature_type == feat.feature_type && (feat.f_hz / k.f_hz).log2().abs() < (1.0 / 6.0)
        });
        if !too_close {
            kept.push(feat);
        }
    }
    kept
}

/// Exact O(m) pentadiagonal LDLᵀ solver for `(diag(w) + lambda * D2^T D2) b = w * y`.
fn solve_whittaker_d2(y: &[f64], w: &[f64], lambda: f64) -> Vec<f64> {
    let m = y.len();
    if m < 3 {
        return y.to_vec();
    }
    let mut d0 = vec![0.0_f64; m];
    let mut d1 = vec![0.0_f64; m.saturating_sub(1)];
    let mut d2 = vec![0.0_f64; m.saturating_sub(2)];
    for i in 0..m {
        // Tiny ridge ensures SPD even across long masked spans (w[i] == 0).
        d0[i] = w[i] + 1e-9;
    }
    for k in 0..m - 2 {
        d0[k] += lambda;
        d0[k + 1] += 4.0 * lambda;
        d0[k + 2] += lambda;
        d1[k] -= 2.0 * lambda;
        d1[k + 1] -= 2.0 * lambda;
        d2[k] += lambda;
    }

    let mut diag = vec![0.0_f64; m];
    let mut l1 = vec![0.0_f64; m.saturating_sub(1)];
    let mut l2 = vec![0.0_f64; m.saturating_sub(2)];
    for i in 0..m {
        let mut v = d0[i];
        if i >= 1 {
            v -= l1[i - 1] * l1[i - 1] * diag[i - 1];
        }
        if i >= 2 {
            v -= l2[i - 2] * l2[i - 2] * diag[i - 2];
        }
        diag[i] = v.max(1e-18);
        if i + 1 < m {
            let mut s1 = d1[i];
            if i >= 1 {
                s1 -= l1[i - 1] * l2[i - 1] * diag[i - 1];
            }
            l1[i] = s1 / diag[i];
        }
        if i + 2 < m {
            l2[i] = d2[i] / diag[i];
        }
    }

    // Forward substitution L z = w * y
    let mut z = vec![0.0_f64; m];
    for i in 0..m {
        let mut s = w[i] * y[i];
        if i >= 1 {
            s -= l1[i - 1] * z[i - 1];
        }
        if i >= 2 {
            s -= l2[i - 2] * z[i - 2];
        }
        z[i] = s;
    }
    for i in 0..m {
        z[i] /= diag[i];
    }

    // Back substitution L^T b = z
    let mut b = vec![0.0_f64; m];
    for i in (0..m).rev() {
        let mut s = z[i];
        if i + 1 < m {
            s -= l1[i] * b[i + 1];
        }
        if i + 2 < m {
            s -= l2[i] * b[i + 2];
        }
        b[i] = s;
    }
    b
}

/// Derive effective `Qts` from a driver datasheet, falling back to `Qms * Qes / (Qms + Qes)`
/// when `qts` is not explicitly entered (C3-8).
pub fn effective_driver_qts(ds: &crate::xover::schema::DriverDatasheet) -> Option<f64> {
    if let Some(q) = ds.qts
        && q.is_finite()
        && q > 0.0
    {
        return Some(q);
    }
    if let (Some(qms), Some(qes)) = (ds.qms, ds.qes)
        && qms.is_finite()
        && qes.is_finite()
        && qms > 0.0
        && qes > 0.0
    {
        return Some((qms * qes) / (qms + qes));
    }
    None
}

/// Compute a smooth IRLS Whittaker baseline over each valid segment (breakup/notch outliers
/// downweighted, boundary-anchored, guaranteed stable on real room/driver curves) (C3-1, C3-2, C3-9).
pub(crate) fn compute_whittaker_smooth_baseline(spl: &[f64], valid: &[bool]) -> Vec<f64> {
    let n = spl.len();
    let mut out = spl.to_vec();
    let mut seg_start = 0usize;
    while seg_start < n {
        while seg_start < n && (!valid[seg_start] || !spl[seg_start].is_finite()) {
            seg_start += 1;
        }
        if seg_start >= n {
            break;
        }
        let mut seg_end = seg_start;
        while seg_end + 1 < n && valid[seg_end + 1] && spl[seg_end + 1].is_finite() {
            seg_end += 1;
        }
        let m = seg_end - seg_start + 1;
        if m >= 12 {
            let y = &spl[seg_start..=seg_end];
            let base = compute_irls_whittaker_segment(y, 35_000.0);
            out[seg_start..=seg_end].copy_from_slice(&base);
        }
        seg_start = seg_end + 1;
    }
    out
}

fn compute_irls_whittaker_segment(y: &[f64], lambda: f64) -> Vec<f64> {
    let m = y.len();
    if m < 3 {
        return y.to_vec();
    }
    let mut w = vec![1.0_f64; m];
    let mut base = solve_whittaker_d2(y, &w, lambda);

    // Compute robust MAD of initial residuals so real measured room/driver curves with natural
    // ±1–2 dB ripple never have >50% of their weights crushed to zero during IRLS (C3-1).
    let mut abs_r: Vec<f64> = (0..m).map(|k| (y[k] - base[k]).abs()).collect();
    abs_r.sort_by(|a, b| a.total_cmp(b));
    let mad = abs_r[m / 2];

    let anchor_bins = 4usize.min(m / 4);
    for iter in 0..4 {
        let nominal_scale = match iter {
            0 => 1.65_f64,
            1 => 1.45_f64,
            _ => 1.25_f64,
        };
        let scale = nominal_scale.max(2.5 * mad);
        for k in 0..m {
            if k < anchor_bins || k + anchor_bins >= m {
                w[k] = 1.0;
                continue;
            }
            let r = (y[k] - base[k]).abs() / scale;
            w[k] = if r >= 1.0 {
                0.0
            } else {
                let t = 1.0 - r * r;
                t * t
            };
        }
        base = solve_whittaker_d2(y, &w, lambda);
    }
    base
}

fn compute_whittaker_baseline_diff(
    _freqs: &[f64],
    spl: &[f64],
    valid: &[bool],
) -> (Vec<f64>, Vec<bool>) {
    let n = spl.len();
    let mut diff = vec![0.0_f64; n];
    let mut ok = vec![false; n];
    let edge_bins = 14usize;

    // Process each contiguous valid segment independently on the 48-PPO grid.
    let mut seg_start = 0usize;
    while seg_start < n {
        while seg_start < n && (!valid[seg_start] || !spl[seg_start].is_finite()) {
            seg_start += 1;
        }
        if seg_start >= n {
            break;
        }
        let mut seg_end = seg_start;
        while seg_end + 1 < n && valid[seg_end + 1] && spl[seg_end + 1].is_finite() {
            seg_end += 1;
        }
        let m = seg_end - seg_start + 1;
        if m >= 24 {
            let y = &spl[seg_start..=seg_end];
            // C3-1: Fixed lambda = 35_000 on 48-PPO grid (never switched to 4e5 globally),
            // robust MAD-guarded IRLS baseline, and bounded non-accumulating skirt masking
            // (<= 35% of segment, <= 0.75 oct half-width per peak, slope-reversal stop, boundary
            // bins always anchored) so real curves NEVER collapse into a straight line or ridge.
            let lambda = 35_000.0_f64;
            let base_irls = compute_irls_whittaker_segment(y, lambda);
            let mut base = base_irls.clone();

            // One broad reference curve (read-only!) solely to spot isolated strong low-Q (Q~1)
            // non-monotonic humps/dips without ever changing `lambda` globally (C3-1).
            let ones = vec![1.0_f64; m];
            let base_broad = solve_whittaker_d2(y, &ones, 4_000_000.0);
            let broad_span = 44usize; // ~0.92 oct

            let anchor_bins = 6usize.min(m / 4);
            let max_total_masked = (m * 38) / 100;
            let max_half_width = 56usize; // ~1.17 oct per side for primary peaks

            for pass in 0..2 {
                // Find local extrema of `y - base` inside the interior with |r| >= 1.35 dB,
                // plus genuine strong non-monotonic low-Q peaks/dips (detected via read-only
                // `base_broad` without ever changing `lambda` on curved knees).
                let mut extrema: Vec<(usize, f64, bool)> = Vec::new();
                for k in anchor_bins..m.saturating_sub(anchor_bins) {
                    let r = y[k] - base[k];
                    let is_peak =
                        r > 0.0 && r >= (y[k - 1] - base[k - 1]) && r >= (y[k + 1] - base[k + 1]);
                    let is_dip =
                        r < 0.0 && r <= (y[k - 1] - base[k - 1]) && r <= (y[k + 1] - base[k + 1]);
                    let is_broad_nm = k >= broad_span && k + broad_span < m && {
                        let rb = y[k] - base_broad[k];
                        let strong_non_mono = (y[k] > y[k - broad_span] + 2.0
                            && y[k] > y[k + broad_span] + 2.0)
                            || (y[k] < y[k - broad_span] - 2.0 && y[k] < y[k + broad_span] - 2.0);
                        rb.abs() >= 1.8 && strong_non_mono
                    };
                    if r.abs() >= 1.35 && (is_peak || is_dip) {
                        extrema.push((k, r, is_broad_nm));
                        continue;
                    }
                    if pass == 0 && is_broad_nm {
                        let rb = y[k] - base_broad[k];
                        let is_b_peak = rb > 0.0
                            && rb >= (y[k - 1] - base_broad[k - 1])
                            && rb >= (y[k + 1] - base_broad[k + 1]);
                        let is_b_dip = rb < 0.0
                            && rb <= (y[k - 1] - base_broad[k - 1])
                            && rb <= (y[k + 1] - base_broad[k + 1]);
                        if is_b_peak || is_b_dip {
                            extrema.push((k, rb, true));
                        }
                    }
                }
                if extrema.is_empty() {
                    break;
                }
                // Rank strongest features first so the 38% mask budget protects real peaks/dips.
                extrema.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()));

                // Rebuild skirt mask FROM SCRATCH every pass (C3-1: never OR-accumulate!).
                let mut skirt_mask = vec![false; m];
                let mut total_masked = 0usize;
                let mut any_broad_accepted = false;

                for (k, r_peak, from_broad) in extrema {
                    if total_masked >= max_total_masked {
                        break;
                    }
                    let ref_curve: &[f64] = if from_broad && pass == 0 {
                        &base_broad
                    } else {
                        &base
                    };
                    let sign = r_peak.signum();
                    let half_cap = if from_broad { 96usize } else { max_half_width };
                    let stop_thresh = if from_broad && pass == 0 { -1.50 } else { 0.05 };
                    let rev_tol = if from_broad && pass == 0 { 0.02 } else { 0.15 };
                    // Walk left & right stopping on threshold, slope reversal (valley),
                    // boundary anchor, or half_cap.
                    let peak_on_ref = (y[k] - ref_curve[k]) * sign;
                    let mut lo = k;
                    let mut prev_signed = peak_on_ref;
                    let left_limit = k.saturating_sub(half_cap).max(anchor_bins);
                    while lo > left_limit {
                        let cand = lo - 1;
                        let cur_signed = (y[cand] - ref_curve[cand]) * sign;
                        if cur_signed < stop_thresh || cur_signed > prev_signed + rev_tol {
                            break;
                        }
                        lo = cand;
                        prev_signed = prev_signed.min(cur_signed);
                    }
                    let mut hi = k;
                    prev_signed = peak_on_ref;
                    let right_limit = (k + half_cap).min(m.saturating_sub(anchor_bins + 1));
                    while hi < right_limit {
                        let cand = hi + 1;
                        let cur_signed = (y[cand] - ref_curve[cand]) * sign;
                        if cur_signed < stop_thresh || cur_signed > prev_signed + rev_tol {
                            break;
                        }
                        hi = cand;
                        prev_signed = prev_signed.min(cur_signed);
                    }
                    // Step 4 shoulder bins past the 0.05 dB crossing (bounded by limits) so the
                    // spline anchors on the true flat floor rather than the peak's 0.4 dB pedestal.
                    lo = lo.saturating_sub(4).max(left_limit);
                    hi = (hi + 4).min(right_limit);
                    let span_added = (lo..=hi).filter(|&j| !skirt_mask[j]).count();
                    if total_masked + span_added > max_total_masked {
                        continue;
                    }
                    if from_broad && span_added > 0 {
                        any_broad_accepted = true;
                    }
                    for j in lo..=hi {
                        if !skirt_mask[j] {
                            skirt_mask[j] = true;
                            total_masked += 1;
                        }
                    }
                }

                if total_masked == 0 {
                    break;
                }

                // Enforce max contiguous masked run so D2 never drifts wildly.
                let max_run = if any_broad_accepted {
                    200usize
                } else {
                    116usize
                };
                let mut run = 0usize;
                let mut exceeded_run = false;
                for &mk in &skirt_mask {
                    if mk {
                        run += 1;
                        if run > max_run {
                            exceeded_run = true;
                            break;
                        }
                    } else {
                        run = 0;
                    }
                }
                if exceeded_run {
                    base = base_irls.clone();
                    break;
                }

                let w: Vec<f64> = skirt_mask
                    .iter()
                    .map(|&masked| if masked { 0.0 } else { 1.0 })
                    .collect();
                let mut cand_base = solve_whittaker_d2(y, &w, lambda);
                // For a verified broad low-Q peak/dip, prevent the cubic spline's inward tangents
                // from arching into the masked span by linearly bridging masked runs (always
                // bounded by endpoint values, so it can never explode).
                if any_broad_accepted {
                    let mut j = 0usize;
                    while j < m {
                        if skirt_mask[j] {
                            let rs = j;
                            while j < m && skirt_mask[j] {
                                j += 1;
                            }
                            let re = j - 1;
                            if rs > 0 && re + 1 < m {
                                let y0 = cand_base[rs - 1];
                                let y1 = cand_base[re + 1];
                                let span = (re + 1 - (rs - 1)) as f64;
                                for idx in rs..=re {
                                    let t = (idx - (rs - 1)) as f64 / span;
                                    cand_base[idx] = y0 + t * (y1 - y0);
                                }
                            }
                        } else {
                            j += 1;
                        }
                    }
                }
                // Sanity check: never accept a pass whose baseline diverges catastrophically
                // (> 40 dB away from y anywhere in the segment).
                let max_dev = y
                    .iter()
                    .zip(cand_base.iter())
                    .map(|(&yv, &bv)| (yv - bv).abs())
                    .fold(0.0_f64, f64::max);
                if !max_dev.is_finite() || max_dev > 40.0 {
                    base = base_irls.clone();
                    break;
                }
                base = cand_base;
            }

            for k in 0..m {
                let i = seg_start + k;
                if k < edge_bins || k + edge_bins >= m {
                    let wl = k.saturating_sub(edge_bins / 2);
                    let wr = (k + edge_bins / 2).min(m - 1);
                    let yc = y[k];
                    let non_mono = (yc > y[wl] && yc > y[wr]) || (yc < y[wl] && yc < y[wr]);
                    if !non_mono {
                        continue;
                    }
                }
                diff[i] = y[k] - base[k];
                ok[i] = true;
            }
        }
        seg_start = seg_end + 1;
    }

    (diff, ok)
}

#[allow(clippy::type_complexity)]
fn extract_distortion_grid_and_bands(
    m: &Measurement,
    meta: &XoMeasurementMeta,
    freqs: &[f64],
    valid: &[bool],
    bands: &[BandSpec],
) -> (
    Vec<Option<f64>>,
    Vec<Option<f64>>,
    Vec<Option<f64>>,
    Vec<Option<f64>>,
    Option<DigestDistortion>,
) {
    let n = freqs.len();
    let Some(hd) = &m.distortion else {
        return (
            vec![None; n],
            vec![None; n],
            vec![None; n],
            vec![None; n],
            None,
        );
    };
    if hd.freqs_hz.len() < 2 {
        return (
            vec![None; n],
            vec![None; n],
            vec![None; n],
            vec![None; n],
            None,
        );
    }

    // C-12: interpolate each distortion metric only over its own valid finite source bins
    // without substituting -120 dBc or 0% for missing values!
    let interp_opt_series = |vals: Vec<(f64, f64)>| -> Vec<Option<f64>> {
        if vals.len() < 2 {
            return vec![None; n];
        }
        let src_f: Vec<f64> = vals.iter().map(|p| p.0).collect();
        let src_v: Vec<f64> = vals.iter().map(|p| p.1).collect();
        let lo = src_f[0];
        let hi = *src_f.last().unwrap();
        let interp = interp_log_freq(&src_f, &src_v, freqs);
        let mut out = vec![None; n];
        for i in 0..n {
            if valid[i] && freqs[i] >= lo && freqs[i] <= hi && interp[i].is_finite() {
                out[i] = Some(interp[i]);
            }
        }
        out
    };

    let mut pts_h2 = Vec::new();
    let mut pts_h3 = Vec::new();
    let mut pts_thd = Vec::new();
    let mut pts_noise = Vec::new();
    for i in 0..hd.freqs_hz.len() {
        let f = hd.freqs_hz[i];
        if !f.is_finite() || f <= 0.0 {
            continue;
        }
        if let Some(v) = hd.harmonic_dbc(2, i)
            && v.is_finite()
        {
            pts_h2.push((f, v));
        }
        if let Some(v) = hd.harmonic_dbc(3, i)
            && v.is_finite()
        {
            pts_h3.push((f, v));
        }
        if let Some(v) = hd.thd_percent(i)
            && v.is_finite()
        {
            pts_thd.push((f, v));
        }
        if let Some(&v) = hd.noise_floor_spl_db.get(i)
            && v.is_finite()
        {
            pts_noise.push((f, v));
        }
    }

    let h2_out = interp_opt_series(pts_h2);
    let h3_out = interp_opt_series(pts_h3);
    let thd_out = interp_opt_series(pts_thd);
    let noise_out = interp_opt_series(pts_noise);

    let mut by_band = BTreeMap::new();
    for b in bands {
        let mut thd_sum = 0.0;
        let mut thd_max = -1.0_f64;
        let mut at_hz = b.range_hz[0];
        let mut thd_cnt = 0usize;
        let mut h2_sum = 0.0;
        let mut h2_cnt = 0usize;
        let mut h3_sum = 0.0;
        let mut h3_cnt = 0usize;
        for i in 0..n {
            if freqs[i] >= b.range_hz[0] && freqs[i] <= b.range_hz[1] {
                if let Some(t) = thd_out[i] {
                    thd_sum += t;
                    thd_cnt += 1;
                    if t > thd_max {
                        thd_max = t;
                        at_hz = freqs[i];
                    }
                }
                if let Some(h2) = h2_out[i] {
                    h2_sum += h2;
                    h2_cnt += 1;
                }
                if let Some(h3) = h3_out[i] {
                    h3_sum += h3;
                    h3_cnt += 1;
                }
            }
        }
        if thd_cnt > 0 {
            by_band.insert(
                b.id.clone(),
                BandDistortionSummary {
                    thd_pct_mean: round2(thd_sum / thd_cnt as f64),
                    thd_pct_max: round2(thd_max),
                    at_hz: round_freq(at_hz),
                    h2_dbc_mean: if h2_cnt > 0 {
                        round1(h2_sum / h2_cnt as f64)
                    } else {
                        -120.0
                    },
                    h3_dbc_mean: if h3_cnt > 0 {
                        round1(h3_sum / h3_cnt as f64)
                    } else {
                        -120.0
                    },
                },
            );
        }
    }

    let summary = DigestDistortion {
        drive_vrms: meta.drive.as_ref().and_then(|d| d.vrms),
        by_band,
    };

    (h2_out, h3_out, thd_out, noise_out, Some(summary))
}

#[allow(clippy::too_many_arguments)]
fn compute_naked_facts(
    meta: &XoMeasurementMeta,
    project: &XoProject,
    state: Option<&XoState>,
    bands: &[BandSpec],
    freqs: &[f64],
    spl_s6: &[f64],
    valid: &[bool],
    ref_level_db: f64,
    features: &[SpectralFeature],
    f6_low: Option<f64>,
    f6_high: Option<f64>,
    thd_grid: &[Option<f64>],
) -> NakedDriverFacts {
    let driver = meta
        .active_ways
        .first()
        .cloned()
        .unwrap_or_else(|| "unknown".to_string());
    let usable_band_hz = match (f6_low, f6_high) {
        (Some(lo), Some(hi)) if hi > lo => Some([round_freq(lo), round_freq(hi)]),
        _ => None,
    };
    let breakup_peaks: Vec<SpectralFeature> = features
        .iter()
        .filter(|f| f.feature_type == FeatureType::Peak && f.magnitude_db >= 3.0 && f.q >= 2.0)
        .cloned()
        .collect();

    // Estimate fs-region max THD if datasheet fs is known and within valid range
    let fs_region_thd_max_pct = project
        .drivers
        .get(&driver)
        .and_then(|d| d.datasheet.as_ref())
        .and_then(|ds| ds.fs_hz)
        .and_then(|fs| {
            let mut max_t: Option<f64> = None;
            for (i, &f) in freqs.iter().enumerate() {
                if valid[i]
                    && f >= fs * 0.7
                    && f <= fs * 2.5
                    && let Some(t) = thd_grid[i]
                {
                    max_t = Some(max_t.map(|m| m.max(t)).unwrap_or(t));
                }
            }
            max_t.map(round2)
        });

    // Compute `required_network_db`: intended acoustic solo target minus naked SPL per band (§6.7)
    let mut solo_meta = meta.clone();
    solo_meta.kind = MeasurementKind::DriverSolo;
    let intended_target = build_target_curve(&solo_meta, project, state, freqs, ref_level_db);
    let mut required_network_db = BTreeMap::new();
    for b in bands {
        let mut sum = 0.0;
        let mut cnt = 0usize;
        for (i, &f) in freqs.iter().enumerate() {
            if valid[i] && f >= b.range_hz[0] && f <= b.range_hz[1] {
                sum += intended_target[i] - spl_s6[i];
                cnt += 1;
            }
        }
        if cnt > 0 {
            required_network_db.insert(b.id.clone(), round1(sum / cnt as f64));
        }
    }

    NakedDriverFacts {
        driver,
        usable_band_hz,
        breakup_peaks,
        fs_region_thd_max_pct,
        required_network_db,
    }
}

fn compute_bandwidth_f6(
    freqs: &[f64],
    spl_s6: &[f64],
    valid: &[bool],
    ref_level_db: f64,
    gate_valid_above_hz: f64,
) -> (Option<f64>, Option<f64>, Option<String>) {
    let thresh = ref_level_db - 6.0;
    let first_valid_idx = valid.iter().position(|&v| v);
    let last_valid_idx = valid.iter().rposition(|&v| v);
    let (Some(lo_v), Some(hi_v)) = (first_valid_idx, last_valid_idx) else {
        return (None, None, Some("no valid frequency range".to_string()));
    };

    let f6_low = if spl_s6[lo_v] >= thresh {
        None
    } else {
        (lo_v..=hi_v)
            .find(|&i| valid[i] && spl_s6[i] >= thresh)
            .map(|i| freqs[i])
    };

    // C-19: consistent with f6_low — if HF is still >= -6 dB at the upper valid bound,
    // return None rather than reporting the grid edge as the -6 dB rolloff frequency.
    let f6_high = if spl_s6[hi_v] >= thresh {
        None
    } else {
        (lo_v..=hi_v)
            .rev()
            .find(|&i| valid[i] && spl_s6[i] >= thresh)
            .map(|i| freqs[i])
    };

    let note = if f6_low.is_none() && gate_valid_above_hz > 60.0 {
        Some(format!(
            "LF below gate/floor validity ({gate_valid_above_hz:.0} Hz)"
        ))
    } else {
        None
    };

    (f6_low, f6_high, note)
}

fn build_evaluation_summary(
    meta: &XoMeasurementMeta,
    facts: &DigestFacts,
    bands: &[BandEvaluation],
) -> String {
    let valid_bands: Vec<&BandEvaluation> = bands
        .iter()
        .filter(|b| {
            !matches!(
                b.verdict,
                BandVerdict::InvalidData | BandVerdict::NotApplicable
            )
        })
        .collect();
    if valid_bands.is_empty() {
        return format!(
            "{} ({:?}, {}): ref {:.1} dB; {} detected feature(s).",
            meta.id,
            meta.kind,
            meta.side.as_str(),
            facts.ref_level_db,
            facts.features.len()
        );
    }
    let worst = valid_bands
        .iter()
        .max_by(|a, b| {
            let da = a.metrics.dev_rms_db.unwrap_or(0.0);
            let db = b.metrics.dev_rms_db.unwrap_or(0.0);
            da.total_cmp(&db)
        })
        .unwrap();
    let rms_str = worst
        .metrics
        .dev_rms_db
        .map(|v| format!("{v:.2} dB RMS"))
        .unwrap_or_else(|| "n/a".to_string());
    format!(
        "{} ({:?}, {}): ref {:.1} dB; worst band {} ({}, {:?}, {}); {} feature(s).",
        meta.id,
        meta.kind,
        meta.side.as_str(),
        facts.ref_level_db,
        worst.id,
        worst.name,
        worst.verdict,
        rms_str,
        facts.features.len()
    )
}

fn mean_in_range(freqs: &[f64], vals: &[f64], valid: &[bool], f_lo: f64, f_hi: f64) -> Option<f64> {
    let mut sum = 0.0;
    let mut cnt = 0usize;
    for i in 0..freqs.len() {
        if valid[i] && freqs[i] >= f_lo && freqs[i] <= f_hi && vals[i].is_finite() {
            sum += vals[i];
            cnt += 1;
        }
    }
    if cnt > 0 {
        Some(sum / cnt as f64)
    } else {
        None
    }
}

fn median_in_range(
    freqs: &[f64],
    vals: &[f64],
    valid: &[bool],
    f_lo: f64,
    f_hi: f64,
) -> Option<f64> {
    let mut buf = Vec::new();
    for i in 0..freqs.len() {
        if valid[i] && freqs[i] >= f_lo && freqs[i] <= f_hi && vals[i].is_finite() {
            buf.push(vals[i]);
        }
    }
    if buf.is_empty() {
        return None;
    }
    buf.sort_by(|a, b| a.total_cmp(b));
    Some(buf[buf.len() / 2])
}

fn ols_slope_db_per_oct(freqs: &[f64], vals: &[f64], idxs: &[usize]) -> f64 {
    if idxs.len() < 2 {
        return 0.0;
    }
    let xs: Vec<f64> = idxs.iter().map(|&i| freqs[i].log2()).collect();
    let ys: Vec<f64> = idxs.iter().map(|&i| vals[i]).collect();
    let mx = xs.iter().sum::<f64>() / xs.len() as f64;
    let my = ys.iter().sum::<f64>() / ys.len() as f64;
    let mut num = 0.0;
    let mut den = 0.0;
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        num += (x - mx) * (y - my);
        den += (x - mx) * (x - mx);
    }
    if den > 1e-12 { num / den } else { 0.0 }
}

fn range_overlaps(range_str: &str, band: [f64; 2]) -> bool {
    let Some((a, b)) = range_str.split_once('-') else {
        return false;
    };
    let (Ok(lo), Ok(hi)) = (a.trim().parse::<f64>(), b.trim().parse::<f64>()) else {
        return false;
    };
    lo < band[1] && hi > band[0]
}

fn wrap_deg(deg: f64) -> f64 {
    let mut r = (deg + 180.0).rem_euclid(360.0) - 180.0;
    if r == -180.0 {
        r = 180.0;
    }
    r
}

fn round1(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    (v * 1000.0).round() / 1000.0
}

fn round_freq(hz: f64) -> f64 {
    if !hz.is_finite() {
        return 0.0;
    }
    if hz >= 1000.0 {
        hz.round()
    } else {
        (hz * 10.0).round() / 10.0
    }
}
