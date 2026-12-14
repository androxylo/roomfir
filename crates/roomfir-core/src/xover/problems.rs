// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Problem detection rules and persistent `problems.yaml` ledger reconciliation (§7.6).

use crate::xover::provenance::JournalEvent;
use crate::xover::schema::{
    AuthorKind, BandSpec, BandVerdict, ConfidenceLevel, FeatureType, MeasurementKind,
    ProblemEntry, ProblemHistoryEntry, ProblemKind, ProblemSeverity, ProblemSide, ProblemSnapshot,
    ProblemStatus, ProblemsDelta, ProblemsLedger, XO_PROBLEMS_SCHEMA, XoDigest, XoProject,
};
use crate::xover::store::{ProjectLock, XoProjectStore, atomic_write_str};

/// Candidate problem detected from a single digest or pair report before ledger matching.
#[derive(Debug, Clone, PartialEq)]
pub struct DetectedProblem {
    pub side: ProblemSide,
    pub kind: ProblemKind,
    pub crossover: Option<String>,
    pub band: Option<String>,
    pub range_hz: [f64; 2],
    pub title: String,
    pub severity: ProblemSeverity,
    /// Scalar magnitude used to judge improvement/regression (lower absolute badness = better,
    /// except `ShallowNull` where more negative dB = deeper/better!).
    pub value: f64,
    pub initial_status: ProblemStatus,
}

/// Load `problems.yaml` (creating an empty ledger if absent).
pub fn load_problems_ledger(store: &XoProjectStore) -> Result<ProblemsLedger, String> {
    let p = store.root().join("problems.yaml");
    if !p.is_file() {
        return Ok(ProblemsLedger::default());
    }
    let text = std::fs::read_to_string(&p)
        .map_err(|e| format!("failed to read problems.yaml: {e}"))?;
    let mut ledger: ProblemsLedger = serde_yaml::from_str(&text)
        .map_err(|e| format!("failed to parse problems.yaml: {e}"))?;
    if ledger.schema.is_empty() {
        ledger.schema = XO_PROBLEMS_SCHEMA.to_string();
    }
    Ok(ledger)
}

/// Save `problems.yaml` atomically.
pub fn save_problems_ledger(store: &XoProjectStore, ledger: &ProblemsLedger) -> Result<(), String> {
    let yaml = serde_yaml::to_string(ledger)
        .map_err(|e| format!("serialize problems.yaml: {e}"))?;
    atomic_write_str(&store.root().join("problems.yaml"), &yaml)
}

/// Apply all §7.6 auto-detection rules to one measurement digest.
pub fn detect_problems_from_digest(
    digest: &XoDigest,
    project: &XoProject,
    bands: &[BandSpec],
) -> Vec<DetectedProblem> {
    let mut out = Vec::new();
    let side = ProblemSide::from(digest.side);
    let tol = project.goals.tolerance_db;

    // 1. Data quality issues (tracked separately so they never pollute speaker verdicts)
    if digest.quality.confidence == ConfidenceLevel::Low {
        out.push(DetectedProblem {
            side,
            kind: ProblemKind::DataQuality,
            crossover: None,
            band: None,
            range_hz: [20.0, 20_000.0],
            title: format!(
                "Low measurement quality on {}: {}",
                digest.measurement,
                digest.quality.reasons.join("; ")
            ),
            severity: ProblemSeverity::Medium,
            value: digest.quality.snr_db.unwrap_or(0.0),
            initial_status: ProblemStatus::Open,
        });
    }

    // 2. Null-test rules (`shallow_null`, `xo_offset`)
    if let Some(nt) = &digest.null_test {
        let xo = project.crossovers.iter().find(|x| x.id == nt.crossover);
        let target_hz = xo.map(|x| x.target_hz).unwrap_or(2200.0);
        let min_depth = xo.map(|x| x.min_null_depth_db).unwrap_or(20.0);
        let tol_oct = xo.map(|x| x.tolerance_oct).unwrap_or(0.2);
        let xo_range = [(target_hz * 0.5).round(), (target_hz * 2.0).round()];

        let depth_failed = nt
            .depth_ok
            .map(|ok| !ok)
            .unwrap_or_else(|| nt.null_depth_db > -min_depth);
        if !nt.quadrature_expected && depth_failed {
            let sev = if nt.null_depth_db > -12.0 {
                ProblemSeverity::High
            } else if nt.null_depth_db > -16.0 {
                ProblemSeverity::Medium
            } else {
                ProblemSeverity::Low
            };
            out.push(DetectedProblem {
                side,
                kind: ProblemKind::ShallowNull,
                crossover: Some(nt.crossover.clone()),
                band: Some(format!("xo:{}", nt.crossover)),
                range_hz: xo_range,
                title: format!(
                    "Reverse null only {:.1} dB at {:.0} Hz (target <= -{:.0} dB)",
                    nt.null_depth_db, nt.null_freq_hz, min_depth
                ),
                severity: sev,
                value: nt.null_depth_db,
                initial_status: ProblemStatus::Open,
            });
        }

        if nt.null_offset_oct.abs() > tol_oct && !nt.quadrature_expected {
            out.push(DetectedProblem {
                side,
                kind: ProblemKind::XoOffset,
                crossover: Some(nt.crossover.clone()),
                band: Some(format!("xo:{}", nt.crossover)),
                range_hz: xo_range,
                title: format!(
                    "Null frequency {:.0} Hz offset {:+.2} oct from {:.0} Hz target",
                    nt.null_freq_hz, nt.null_offset_oct, target_hz
                ),
                severity: if nt.null_offset_oct.abs() > 2.0 * tol_oct {
                    ProblemSeverity::High
                } else {
                    ProblemSeverity::Medium
                },
                value: nt.null_offset_oct.abs(),
                initial_status: ProblemStatus::Open,
            });
        }
    }

    // 3. Crossover solo/sum rules (`slope_asymmetry`, `phase_tracking_narrow`, `summation_mismatch`)
    if let Some(ce) = &digest.crossover_eval {
        let xo = project.crossovers.iter().find(|x| x.id == ce.crossover);
        let target_hz = xo.map(|x| x.target_hz).unwrap_or(ce.acoustic_xo_hz);
        let xo_range = [(target_hz * 0.5).round(), (target_hz * 2.0).round()];

        if let Some(sym) = ce.slope_symmetry_db_oct
            && sym.abs() > 6.0
        {
            let sa = ce
                .slope_a_db_oct
                .map(|v| format!("{v:.1}"))
                .unwrap_or_else(|| "n/a".to_string());
            let sb = ce
                .slope_b_db_oct
                .map(|v| format!("{v:.1}"))
                .unwrap_or_else(|| "n/a".to_string());
            out.push(DetectedProblem {
                side,
                kind: ProblemKind::SlopeAsymmetry,
                crossover: Some(ce.crossover.clone()),
                band: Some(format!("xo:{}", ce.crossover)),
                range_hz: xo_range,
                title: format!(
                    "Acoustic slope asymmetry {sym:.1} dB/oct ({sa} vs {sb} dB/oct)"
                ),
                severity: ProblemSeverity::Medium,
                value: sym.abs(),
                initial_status: ProblemStatus::Open,
            });
        }

        if let Some(bw) = ce.phase_tracking_bw_oct
            && bw < 1.0
        {
            out.push(DetectedProblem {
                side,
                kind: ProblemKind::PhaseTrackingNarrow,
                crossover: Some(ce.crossover.clone()),
                band: Some(format!("xo:{}", ce.crossover)),
                range_hz: xo_range,
                title: format!("Narrow phase-tracking bandwidth ({bw:.2} oct < 1.0 oct)"),
                severity: ProblemSeverity::Medium,
                value: 1.0 - bw,
                initial_status: ProblemStatus::Open,
            });
        }

        if let Some(err) = ce.summation_error_rms_db
            && err > 1.5
        {
            out.push(DetectedProblem {
                side,
                kind: ProblemKind::SummationMismatch,
                crossover: Some(ce.crossover.clone()),
                band: Some(format!("xo:{}", ce.crossover)),
                range_hz: xo_range,
                title: format!("Solo-to-sum prediction residual {err:.2} dB (> 1.5 dB)"),
                severity: ProblemSeverity::Medium,
                value: err,
                initial_status: ProblemStatus::Open,
            });
        }
    }

    // 4. Summed / pair_sum spectral rules (`peak`, `dip`, `shelf`, `tilt`, `distortion_band`, `stored_energy`)
    if matches!(
        digest.kind,
        MeasurementKind::Summed | MeasurementKind::PairSum
    ) {
        // Features -> peak / dip
        for feat in &digest.facts.features {
            if feat.magnitude_db.abs() <= tol {
                continue;
            }
            let band_match = bands
                .iter()
                .find(|b| feat.f_hz >= b.range_hz[0] && feat.f_hz <= b.range_hz[1]);
            // Q-aware severity: narrow high-Q dips (< 1/6 oct => Q > 8.6) are Low severity (§7.6)
            let is_narrow_dip = feat.feature_type == FeatureType::Dip && feat.q > 8.5;
            let severity = if is_narrow_dip {
                ProblemSeverity::Low
            } else if feat.magnitude_db.abs() > tol * 2.0 {
                ProblemSeverity::High
            } else {
                ProblemSeverity::Medium
            };
            let lo = (feat.f_hz / 2.0_f64.powf(0.25)).round();
            let hi = (feat.f_hz * 2.0_f64.powf(0.25)).round();
            let kind = match feat.feature_type {
                FeatureType::Peak => ProblemKind::Peak,
                FeatureType::Dip => ProblemKind::Dip,
            };
            out.push(DetectedProblem {
                side,
                kind,
                crossover: None,
                band: band_match.map(|b| b.id.clone()),
                range_hz: [lo, hi],
                title: format!(
                    "{:?} {:+.1} dB at {:.0} Hz (Q={:.1})",
                    kind, feat.magnitude_db, feat.f_hz, feat.q
                ),
                severity,
                value: feat.magnitude_db.abs(),
                initial_status: ProblemStatus::Open,
            });
        }

        // Band-level shelf & tilt & distortion
        let target_tilt = project.goals.target.tilt_db_per_oct.unwrap_or(0.0);
        for be in &digest.evaluation.bands {
            if matches!(
                be.verdict,
                BandVerdict::InvalidData | BandVerdict::NotApplicable
            ) {
                continue;
            }
            if let (Some(mean_db), Some(rms_db)) = (be.metrics.level_mean_db, be.metrics.dev_rms_db)
                && mean_db.abs() > tol
                && (rms_db - mean_db.abs()).abs() < tol
            {
                out.push(DetectedProblem {
                    side,
                    kind: ProblemKind::Shelf,
                    crossover: None,
                    band: Some(be.id.clone()),
                    range_hz: be.range_hz,
                    title: format!(
                        "Band {} ({}) shelf {:+.1} dB vs target",
                        be.id, be.name, mean_db
                    ),
                    severity: if mean_db.abs() > tol * 1.8 {
                        ProblemSeverity::High
                    } else {
                        ProblemSeverity::Medium
                    },
                    value: mean_db.abs(),
                    initial_status: ProblemStatus::Open,
                });
            }

            let oct_width = (be.range_hz[1] / be.range_hz[0].max(1.0)).log2();
            if oct_width >= 1.0
                && let Some(tilt) = be.metrics.tilt_db_per_oct
                && (tilt - target_tilt).abs() > 0.5
            {
                out.push(DetectedProblem {
                    side,
                    kind: ProblemKind::Tilt,
                    crossover: None,
                    band: Some(be.id.clone()),
                    range_hz: be.range_hz,
                    title: format!(
                        "Band {} ({}) tilt {:+.2} dB/oct (target {:+.2})",
                        be.id, be.name, tilt, target_tilt
                    ),
                    severity: ProblemSeverity::Low,
                    value: (tilt - target_tilt).abs(),
                    initial_status: ProblemStatus::Open,
                });
            }

            if !be.issues.is_empty()
                && be.issues.iter().any(|s| s.contains("THD"))
                && let Some(thd_max) = be.metrics.thd_pct_max
            {
                out.push(DetectedProblem {
                    side,
                    kind: ProblemKind::DistortionBand,
                    crossover: None,
                    band: Some(be.id.clone()),
                    range_hz: be.range_hz,
                    title: format!("Band {} ({}) max THD {:.2}%", be.id, be.name, thd_max),
                    severity: ProblemSeverity::Medium,
                    value: thd_max,
                    initial_status: ProblemStatus::Open,
                });
            }
        }

        // Stored energy (CSD resonances)
        for res in &digest.facts.resonances {
            if res.excess_db >= 6.0 {
                let lo = (res.f_hz / 1.15).round();
                let hi = (res.f_hz * 1.15).round();
                out.push(DetectedProblem {
                    side,
                    kind: ProblemKind::StoredEnergy,
                    crossover: None,
                    band: None,
                    range_hz: [lo, hi],
                    title: format!(
                        "Stored-energy resonance at {:.0} Hz (+{:.1} dB late residual)",
                        res.f_hz, res.excess_db
                    ),
                    severity: ProblemSeverity::Medium,
                    value: res.excess_db,
                    initial_status: ProblemStatus::Open,
                });
            }
        }
    }

    out
}

/// Reconcile newly detected problems from a digest against `problems.yaml` (§7.6 lifecycle).
///
/// Matches by `(side, kind, crossover, range overlap >= 50%)`, updates `improving` / `regressed` /
/// `resolved` statuses across states, preserves sticky `accepted` / `wontfix`, scopes crossover
/// resolution to the evaluated crossover (D-9), and is idempotent per measurement (D-10).
pub fn reconcile_problems_for_digest(
    store: &XoProjectStore,
    digest: &XoDigest,
    project: &XoProject,
    bands: &[BandSpec],
    actor: AuthorKind,
) -> Result<ProblemsDelta, String> {
    // Skip passive problem ledger mutation for FIR-verified measurements (D-9 / D-12).
    if let Ok(meta) = crate::xover::ingest::load_measurement_meta(store, &digest.measurement)
        && meta.fir.is_some()
    {
        return Ok(ProblemsDelta::default());
    }
    let detected = detect_problems_from_digest(digest, project, bands);
    let scope_kinds = kinds_observable_by_digest(digest);
    let observed_crossover = digest
        .null_test
        .as_ref()
        .map(|n| n.crossover.as_str())
        .or_else(|| digest.crossover_eval.as_ref().map(|c| c.crossover.as_str()));
    let curves = crate::xover::digest::load_curves(store, &digest.measurement).ok();
    let rep_sigma = project
        .measurement
        .repeatability
        .get(&digest.side)
        .and_then(|m| m.values().next())
        .and_then(|r| r.repositioned_sigma_db.or(r.static_sigma_db));
    reconcile_detected_problems_scoped(
        store,
        ProblemSide::from(digest.side),
        digest.state.as_deref(),
        &digest.measurement,
        &detected,
        &scope_kinds,
        observed_crossover,
        Some((digest, curves.as_ref())),
        rep_sigma,
        actor,
    )
}

/// Rebuild `problems.yaml` from scratch by replaying all measurement digests in numeric ID order
/// to repair legacy ledgers corrupted by pre-fix collision/duplicate bugs (G3-17).
pub fn rebuild_problems_ledger(
    store: &XoProjectStore,
    actor: AuthorKind,
) -> Result<ProblemsLedger, String> {
    let project = store.load_project()?;
    let bands = crate::xover::bands::derive_band_plan(&project);
    let mut all = crate::xover::ingest::list_measurements(store)?;
    all.sort_by(|a, b| {
        crate::xover::null_test::meas_id_num(&a.id)
            .cmp(&crate::xover::null_test::meas_id_num(&b.id))
            .then_with(|| a.id.cmp(&b.id))
    });
    // Reset problems.yaml to an empty ledger inside ProjectLock before replaying
    {
        let _lock = ProjectLock::acquire(store.root())?;
        let empty = ProblemsLedger::default();
        save_problems_ledger(store, &empty)?;
    }
    for m in &all {
        if m.fir.is_some() {
            continue;
        }
        if let Ok(dig) = crate::xover::digest::load_digest(store, &m.id) {
            let _ = reconcile_problems_for_digest(store, &dig, &project, &bands, actor);
        }
    }
    load_problems_ledger(store)
}

/// Reconcile ONLY null-test problems (`ShallowNull`, `XoOffset`) from a `null_reverse` digest
/// after `evaluate_null_test` updates `digest.null_test` (D3-2).
pub fn reconcile_null_problems(
    store: &XoProjectStore,
    digest: &XoDigest,
    project: &XoProject,
    bands: &[BandSpec],
    actor: AuthorKind,
) -> Result<ProblemsDelta, String> {
    let Some(ref nt) = digest.null_test else {
        return Ok(ProblemsDelta::default());
    };
    let scope_kinds = vec![ProblemKind::ShallowNull, ProblemKind::XoOffset];
    let detected: Vec<DetectedProblem> = detect_problems_from_digest(digest, project, bands)
        .into_iter()
        .filter(|d| scope_kinds.contains(&d.kind))
        .collect();
    reconcile_detected_problems_scoped(
        store,
        ProblemSide::from(digest.side),
        digest.state.as_deref(),
        &digest.measurement,
        &detected,
        &scope_kinds,
        Some(nt.crossover.as_str()),
        Some((digest, None)),
        None,
        actor,
    )
}

/// Reconcile ONLY crossover-evaluation problems (`SlopeAsymmetry`, `PhaseTrackingNarrow`,
/// `SummationMismatch`) after `evaluate_crossover` updates `digest.crossover_eval` (D3-2).
pub fn reconcile_crossover_problems(
    store: &XoProjectStore,
    digest: &XoDigest,
    project: &XoProject,
    bands: &[BandSpec],
    actor: AuthorKind,
) -> Result<ProblemsDelta, String> {
    let Some(ref ce) = digest.crossover_eval else {
        return Ok(ProblemsDelta::default());
    };
    let scope_kinds = vec![
        ProblemKind::SlopeAsymmetry,
        ProblemKind::PhaseTrackingNarrow,
        ProblemKind::SummationMismatch,
    ];
    let detected: Vec<DetectedProblem> = detect_problems_from_digest(digest, project, bands)
        .into_iter()
        .filter(|d| scope_kinds.contains(&d.kind))
        .collect();
    reconcile_detected_problems_scoped(
        store,
        ProblemSide::from(digest.side),
        digest.state.as_deref(),
        &digest.measurement,
        &detected,
        &scope_kinds,
        Some(ce.crossover.as_str()),
        Some((digest, None)),
        None,
        actor,
    )
}

/// Reconcile an explicit list of detected problems (used by both digest updates and pair/drift checks).
pub fn reconcile_detected_problems(
    store: &XoProjectStore,
    side: ProblemSide,
    state_id: Option<&str>,
    measurement_id: &str,
    detected: &[DetectedProblem],
    observable_kinds: &[ProblemKind],
    actor: AuthorKind,
) -> Result<ProblemsDelta, String> {
    reconcile_detected_problems_scoped(
        store,
        side,
        state_id,
        measurement_id,
        detected,
        observable_kinds,
        None,
        None,
        None,
        actor,
    )
}

#[allow(clippy::too_many_arguments)]
fn reconcile_detected_problems_scoped(
    store: &XoProjectStore,
    side: ProblemSide,
    state_id: Option<&str>,
    measurement_id: &str,
    detected: &[DetectedProblem],
    observable_kinds: &[ProblemKind],
    observed_crossover: Option<&str>,
    observing_digest: Option<(&XoDigest, Option<&crate::xover::schema::CurvesTable>)>,
    rep_sigma_db: Option<f64>,
    actor: AuthorKind,
) -> Result<ProblemsDelta, String> {
    let _lock = ProjectLock::acquire(store.root())?;
    let mut ledger = load_problems_ledger(store)?;
    let mut delta = ProblemsDelta::default();
    let mut matched_indices = std::collections::BTreeSet::new();
    let mut mutated = false;

    // D2-5 / D3-2: Skip stale-measurement reconciliation when `measurement_id` is strictly older
    // than the latest measurement already recorded for this side **within the same observable
    // kind scope (and crossover when scoped)**. Scoping by kind prevents a newer `summed` capture
    // (e.g. M0025) from permanently blocking `M0024`'s `ShallowNull`/`XoOffset` problems!
    let parse_meas_num = |id: &str| -> Option<u64> { id.strip_prefix('M')?.parse::<u64>().ok() };
    if let Some(cur_num) = parse_meas_num(measurement_id) {
        let max_seen = ledger
            .problems
            .iter()
            .filter(|p| {
                p.side == side
                    && observable_kinds.contains(&p.kind)
                    && match (observed_crossover, p.crossover.as_deref()) {
                        (Some(obs), Some(px)) => obs == px,
                        _ => true,
                    }
            })
            .flat_map(|p| {
                std::iter::once(p.opened.measurement.as_str())
                    .chain(p.history.iter().map(|h| h.measurement.as_str()))
            })
            .filter_map(parse_meas_num)
            .max();
        if let Some(latest) = max_seen
            && cur_num < latest
        {
            return Ok(ProblemsDelta::default());
        }
    }

    // 1. Match or open each detected problem (D2-3: skip indices already matched in this pass
    //    and choose the unmatched candidate with the highest range overlap so two features in
    //    one digest can never collapse into a single ledger entry!)
    for det in detected {
        let existing_idx = ledger
            .problems
            .iter()
            .enumerate()
            .filter(|(idx, p)| {
                !matched_indices.contains(idx)
                    && p.side == det.side
                    && p.kind == det.kind
                    && p.crossover == det.crossover
            })
            .map(|(idx, p)| (idx, range_overlap_ratio(p.range_hz, det.range_hz)))
            .filter(|&(_, ov)| ov >= 0.5)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(idx, _)| idx);

        if let Some(idx) = existing_idx {
            matched_indices.insert(idx);
            let entry = &mut ledger.problems[idx];
            if entry.status.is_sticky() {
                continue;
            }
            // Idempotence guard (D-10, D3-11): if this exact measurement already appears in the
            // entry's opened record or ANY history entry (not just `.last()`), skip so legacy
            // collapsed ledgers do not emit spurious duplicates/regressions on replay.
            let already_recorded = entry.opened.measurement == measurement_id
                || entry
                    .history
                    .iter()
                    .any(|h| h.measurement == measurement_id && h.trend != ProblemStatus::Resolved);
            if already_recorded {
                continue;
            }

            // D-6 / D2-11: A previously Resolved problem that recurs is ALWAYS Regressed (including
            // PairMismatch recurrence so delta is never silently empty).
            let eps = rep_sigma_db.map(|s| (2.0 * s).max(0.25)).unwrap_or(0.25);
            let trend = if entry.kind == ProblemKind::PairMismatch {
                if entry.status == ProblemStatus::Resolved {
                    delta.regressed.push(entry.id.clone());
                } else {
                    let prev_val = entry
                        .history
                        .iter()
                        .rev()
                        .find(|h| h.trend != ProblemStatus::Resolved)
                        .map(|h| h.value)
                        .unwrap_or(entry.opened.value);
                    let (is_better, is_worse) =
                        compare_problem_values_eps(entry.kind, prev_val, det.value, eps);
                    if is_better {
                        delta.improved.push(entry.id.clone());
                    } else if is_worse {
                        delta.regressed.push(entry.id.clone());
                    }
                }
                ProblemStatus::DeferredToFir
            } else if entry.status == ProblemStatus::Resolved {
                delta.regressed.push(entry.id.clone());
                ProblemStatus::Regressed
            } else {
                let prev_val = entry
                    .history
                    .iter()
                    .rev()
                    .find(|h| h.trend != ProblemStatus::Resolved)
                    .map(|h| h.value)
                    .unwrap_or(entry.opened.value);
                let (is_better, is_worse) =
                    compare_problem_values_eps(entry.kind, prev_val, det.value, eps);
                if is_better {
                    delta.improved.push(entry.id.clone());
                    ProblemStatus::Improving
                } else if is_worse {
                    delta.regressed.push(entry.id.clone());
                    ProblemStatus::Regressed
                } else {
                    entry.status
                }
            };
            entry.status = trend;
            entry.severity = det.severity;
            entry.title = det.title.clone();
            entry.resolved_by = None;
            entry.history.push(ProblemHistoryEntry {
                state: state_id.map(String::from),
                measurement: measurement_id.to_string(),
                value: det.value,
                trend,
            });
            mutated = true;
        } else {
            let next_num = next_problem_number(&ledger);
            let pid = format!("P{next_num:03}");
            let entry = ProblemEntry {
                id: pid.clone(),
                side: det.side,
                kind: det.kind,
                crossover: det.crossover.clone(),
                band: det.band.clone(),
                range_hz: det.range_hz,
                title: det.title.clone(),
                severity: det.severity,
                status: det.initial_status,
                opened: ProblemSnapshot {
                    state: state_id.map(String::from),
                    measurement: measurement_id.to_string(),
                    value: det.value,
                },
                history: Vec::new(),
                resolved_by: None,
                notes: Vec::new(),
            };
            ledger.problems.push(entry);
            matched_indices.insert(ledger.problems.len() - 1);
            delta.new.push(pid);
            mutated = true;
        }
    }

    // 2. Mark unmatched open/improving/regressed (and DeferredToFir pair_mismatch, D-8) problems
    //    of observable kinds on this side as resolved, scoped to `observed_crossover` (D-9).
    for (idx, entry) in ledger.problems.iter_mut().enumerate() {
        if matched_indices.contains(&idx) {
            continue;
        }
        if entry.side != side || !observable_kinds.contains(&entry.kind) {
            continue;
        }
        // Scope crossover-specific problems to the crossover actually evaluated (D-9).
        if entry.crossover.is_some()
            && let Some(obs_xo) = observed_crossover
            && entry.crossover.as_deref() != Some(obs_xo)
        {
            continue;
        }
        if entry.status.is_sticky() || entry.status == ProblemStatus::Resolved {
            continue;
        }
        if entry.status == ProblemStatus::DeferredToFir && entry.kind != ProblemKind::PairMismatch {
            continue;
        }
        // G3-1 / D3-7: NEVER resolve a problem whose frequency range or band is NOT observable
        // in the new digest (e.g. a 4.5 ms gated capture valid >= 333 Hz must NEVER mark
        // 40-300 Hz peaks, B1 tilt, or B2 shelf as "Resolved"!).
        if let Some((obs_dig, obs_curves)) = observing_digest
            && !is_problem_observable_in_digest(entry, obs_dig, obs_curves)
        {
            continue;
        }
        entry.status = ProblemStatus::Resolved;
        entry.resolved_by = state_id.map(String::from);
        entry.history.push(ProblemHistoryEntry {
            state: state_id.map(String::from),
            measurement: measurement_id.to_string(),
            value: 0.0,
            trend: ProblemStatus::Resolved,
        });
        delta.resolved.push(entry.id.clone());
        mutated = true;
    }

    if mutated {
        save_problems_ledger(store, &ledger)?;
    }
    if !delta.new.is_empty()
        || !delta.resolved.is_empty()
        || !delta.improved.is_empty()
        || !delta.regressed.is_empty()
    {
        store.append_journal_unlocked(&JournalEvent::new(
            "problem_updated",
            actor,
            match side {
                ProblemSide::Left => Some(crate::xover::schema::Side::Left),
                ProblemSide::Right => Some(crate::xover::schema::Side::Right),
                ProblemSide::Pair => None,
            },
            Some(measurement_id.to_string()),
            format!(
                "problems updated: new={:?} improved={:?} regressed={:?} resolved={:?}",
                delta.new, delta.improved, delta.regressed, delta.resolved
            ),
        ))?;
    }

    Ok(delta)
}

/// Manually update a problem's status (e.g. sticky `accepted`/`wontfix`) and optional note (§7.6).
pub fn update_problem_status(
    store: &XoProjectStore,
    problem_id: &str,
    status: ProblemStatus,
    note: Option<String>,
    actor: AuthorKind,
) -> Result<ProblemEntry, String> {
    let _lock = ProjectLock::acquire(store.root())?;
    let mut ledger = load_problems_ledger(store)?;
    let entry = ledger
        .problems
        .iter_mut()
        .find(|p| p.id == problem_id)
        .ok_or_else(|| format!("problem '{problem_id}' not found"))?;
    entry.status = status;
    if let Some(n) = note {
        entry.notes.push(n);
    }
    let updated = entry.clone();
    save_problems_ledger(store, &ledger)?;
    store.append_journal_unlocked(&JournalEvent::new(
        "problem_updated",
        actor,
        None,
        Some(problem_id.to_string()),
        format!("set {problem_id} status = {status:?}"),
    ))?;
    Ok(updated)
}

fn kinds_observable_by_digest(digest: &XoDigest) -> Vec<ProblemKind> {
    // Every digest observes DataQuality so a clean subsequent capture resolves it (D-8).
    let mut kinds = vec![ProblemKind::DataQuality];
    if digest.null_test.is_some() {
        kinds.push(ProblemKind::ShallowNull);
        kinds.push(ProblemKind::XoOffset);
    }
    if digest.crossover_eval.is_some() {
        kinds.push(ProblemKind::SlopeAsymmetry);
        kinds.push(ProblemKind::PhaseTrackingNarrow);
        kinds.push(ProblemKind::SummationMismatch);
    }
    if matches!(
        digest.kind,
        MeasurementKind::Summed | MeasurementKind::PairSum
    ) {
        kinds.push(ProblemKind::Peak);
        kinds.push(ProblemKind::Dip);
        kinds.push(ProblemKind::Shelf);
        kinds.push(ProblemKind::Tilt);
        kinds.push(ProblemKind::DistortionBand);
        kinds.push(ProblemKind::StoredEnergy);
    }
    kinds
}

fn is_problem_observable_in_digest(
    entry: &ProblemEntry,
    digest: &XoDigest,
    curves: Option<&crate::xover::schema::CurvesTable>,
) -> bool {
    // Non-frequency-range kinds (e.g. DataQuality) are always observable by any digest.
    if entry.kind == ProblemKind::DataQuality {
        return true;
    }
    // Band-level problems: if the band itself has InvalidData / NotApplicable verdict, unobservable!
    if let Some(ref b_name) = entry.band
        && let Some(be) = digest
            .evaluation
            .bands
            .iter()
            .find(|b| &b.name == b_name || &b.id == b_name)
        && matches!(be.verdict, BandVerdict::InvalidData | BandVerdict::NotApplicable)
    {
        return false;
    }
    let [lo, hi] = entry.range_hz;
    if let Some(ct) = curves {
        let mut total = 0usize;
        let mut valid_cnt = 0usize;
        for r in &ct.rows {
            if r.freq_hz >= lo && r.freq_hz <= hi {
                total += 1;
                if r.valid {
                    valid_cnt += 1;
                }
            }
        }
        if total > 0 && (valid_cnt as f64) < 0.70 * (total as f64) {
            return false;
        }
    } else if digest.quality.gate_valid_above_hz > 0.0
        && lo < digest.quality.gate_valid_above_hz
        && hi <= digest.quality.gate_valid_above_hz * 1.35
    {
        return false;
    }
    true
}

fn compare_problem_values_eps(kind: ProblemKind, prev: f64, curr: f64, eps: f64) -> (bool, bool) {
    match kind {
        // For shallow_null, values are negative dB (e.g. -12 -> -17 is DEEPER = BETTER!)
        ProblemKind::ShallowNull => (curr < prev - eps, curr > prev + eps),
        // For data_quality, value is SNR in dB (HIGHER = BETTER, D-7)
        ProblemKind::DataQuality => (curr > prev + eps, curr < prev - eps),
        // For all other positive badness magnitudes, smaller is better
        _ => (curr < prev - eps, curr > prev + eps),
    }
}

fn range_overlap_ratio(a: [f64; 2], b: [f64; 2]) -> f64 {
    let lo_a = a[0].max(1.0).log2();
    let hi_a = a[1].max(a[0] + 1.0).log2();
    let lo_b = b[0].max(1.0).log2();
    let hi_b = b[1].max(b[0] + 1.0).log2();
    let ov = (hi_a.min(hi_b) - lo_a.max(lo_b)).max(0.0);
    let min_span = (hi_a - lo_a).min(hi_b - lo_b).max(1e-6);
    ov / min_span
}

fn next_problem_number(ledger: &ProblemsLedger) -> u32 {
    ledger
        .problems
        .iter()
        .filter_map(|p| p.id.strip_prefix('P')?.parse::<u32>().ok())
        .max()
        .unwrap_or(0)
        + 1
}
