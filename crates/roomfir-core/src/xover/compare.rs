// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Same-side A-vs-B comparison engine (`xo_compare`), hypothesis check, anomaly detection,
//! and multi-kind iteration verdict aggregation (`xo_iteration_verdict`) (§7.4–7.5, D12).

use std::collections::{BTreeMap, BTreeSet};

use crate::xover::bands::derive_band_plan;
use crate::xover::digest::{compute_and_store_digest, load_curves};
use crate::xover::ingest::{list_measurements, load_measurement_meta};
use crate::xover::ops::{count_acoustic_ops, diff_states};
use crate::xover::problems::{
    DetectedProblem, reconcile_detected_problems, reconcile_problems_for_digest,
};
use crate::xover::provenance::JournalEvent;
use crate::xover::repo::auto_commit_project_paths;
use crate::xover::schema::{
    AttributionKind, AuthorKind, BandDelta, BandSpec, ChangeOp, ComparisonEndpoint,
    ComparisonStateDiff, ComparisonType, ConfidenceLevel, CurvesTable, ExpectedDirection,
    ExpectedOutcome, HypothesisCheckItem, HypothesisResult, IterationVerdictReport,
    MeasurementKind, NormalizationReport, ProblemKind, ProblemSeverity, ProblemSide, ProblemStatus,
    ProblemsDelta, Side, VerdictKind, VerdictPriority, XO_COMPARISON_SCHEMA, XoComparison,
    XoDigest, XoMeasurementMeta, XoProject,
};
use crate::xover::session::check_session_control_drift;
use crate::xover::store::{ProjectLock, StoreMutation, XoProjectStore, atomic_write_str};

/// Compare two same-side measurements (`A` = before, `B` = after), evaluate significance,
/// priority-weighted verdict, hypothesis expectations, anomalies, and persist `comparisons/Cxxxx.yaml`
/// + update `problems.yaml` (§7.4–7.5).
///
/// Strictly same-side; left/right pair mismatch NEVER influences this verdict (D12).
pub fn compare_measurements(
    store: &XoProjectStore,
    meas_a_id: &str,
    meas_b_id: &str,
    force: bool,
    rationale: Option<String>,
    actor: AuthorKind,
) -> Result<StoreMutation<XoComparison>, String> {
    let project = store.load_project()?;
    let bands = derive_band_plan(&project);
    let meta_a = load_measurement_meta(store, meas_a_id)?;
    let meta_b = load_measurement_meta(store, meas_b_id)?;

    // Ensure digests & curves exist
    let mut dig_a = compute_and_store_digest(store, meas_a_id, false, actor)?.digest;
    let mut dig_b = compute_and_store_digest(store, meas_b_id, false, actor)?.digest;
    // D3-5: For `null_reverse` comparisons, auto-evaluate null_test on demand if missing.
    if meta_a.kind == MeasurementKind::NullReverse && dig_a.null_test.is_none() {
        let _ = crate::xover::null_test::evaluate_null_test(store, meas_a_id, None, actor);
        if let Ok(d) = crate::xover::digest::load_digest(store, meas_a_id) {
            dig_a = d;
        }
    }
    if meta_b.kind == MeasurementKind::NullReverse && dig_b.null_test.is_none() {
        let _ = crate::xover::null_test::evaluate_null_test(store, meas_b_id, None, actor);
        if let Ok(d) = crate::xover::digest::load_digest(store, meas_b_id) {
            dig_b = d;
        }
    }
    let curves_a = load_curves(store, meas_a_id)?;
    let curves_b = load_curves(store, meas_b_id)?;

    let state_a = meta_a
        .state
        .as_deref()
        .and_then(|sid| store.load_state(sid).ok());
    let state_b = meta_b
        .state
        .as_deref()
        .and_then(|sid| store.load_state(sid).ok());

    let state_diff = match (&state_a, &state_b) {
        (Some(sa), Some(sb)) => {
            let d = diff_states(sa, sb);
            // G3-5: Count only physical acoustic circuit changes toward attribution; bench
            // annotations (DCR/ESR/LCR measured, inventory_id, intent) do not make a single
            // physical edit "multi_change_ambiguous".
            let acoustic_n = count_acoustic_ops(Some(sa), &d.ops);
            let attribution = if acoustic_n == 0 {
                AttributionKind::NoCircuitChange
            } else if acoustic_n == 1 {
                AttributionKind::SingleChange
            } else {
                AttributionKind::MultiChangeAmbiguous
            };
            Some(ComparisonStateDiff {
                summary: d.summary,
                ops: d.ops,
                attribution,
            })
        }
        _ => None,
    };

    // 1. Comparability guard (§7.4 step 1; D-27: cross-side mismatch is ALWAYS a hard error even with force=true)
    if meta_a.side != meta_b.side {
        return Err(format!(
            "cannot compare measurements from different sides ({} vs {}); use xo_pair_match for cross-side comparison (§7.7, D12)",
            meta_a.side.as_str(),
            meta_b.side.as_str()
        ));
    }
    let comparability_issues =
        check_comparability(&meta_a, &meta_b, &dig_a, &dig_b, state_diff.as_ref());
    let mut reasons = comparability_issues.clone();
    if !reasons.is_empty() && !force {
        let comp = build_not_comparable(
            store, &meta_a, &meta_b, &dig_a, &dig_b, state_diff, rationale, reasons, actor,
        )?;
        return Ok(comp);
    }

    // D3-9: Restrict band scoring to frequencies valid in BOTH measurements (above max gate floor)
    // so forced gated-vs-ungated comparisons never manufacture fake LF/mid improvements.
    let min_common_valid_hz = dig_a
        .quality
        .gate_valid_above_hz
        .max(dig_b.quality.gate_valid_above_hz);

    // Determine repeatability threshold per band (§7.3, D3-8: always keep the frequency-dependent
    // HF floor even when a static repeatability sigma is present so 0.19 dB woofer sigma cannot
    // turn minor 10-20 kHz air-band drift into a significant verdict!).
    let has_rep_baseline = project
        .measurement
        .repeatability
        .get(&meta_a.side)
        .and_then(|m| m.get(&meta_a.position))
        .map(|r| r.static_sigma_db.is_some() || r.repositioned_sigma_db.is_some())
        .unwrap_or(false);
    let rep_sigma = project
        .measurement
        .repeatability
        .get(&meta_a.side)
        .and_then(|m| m.get(&meta_a.position))
        .and_then(|r| r.repositioned_sigma_db.or(r.static_sigma_db));

    let threshold_for_band = |b: &BandSpec| -> f64 {
        let f_center = (b.range_hz[0] * b.range_hz[1]).sqrt();
        let tier_floor = if f_center >= 5000.0 { 0.8 } else { 0.3 };
        if let Some(sig) = rep_sigma {
            (2.0 * sig).max(tier_floor)
        } else {
            tier_floor
        }
    };

    // 2. Choose normalization band unaffected by the changed way (§7.4 step 2, G3-6)
    //    For single-driver measurements, null_reverse, or multi-way edits where BOTH/ALL ways
    //    changed (so no unaffected passband exists), skip normalization rather than normalizing
    //    on 300-3000 Hz across the changed crossover and labeling it "unaffected".
    let changed_ways = changed_ways_from_diff(state_diff.as_ref());
    let is_single_driver = matches!(
        meta_a.kind,
        MeasurementKind::DriverSolo | MeasurementKind::DriverNaked | MeasurementKind::NakedProbe
    );
    let skip_norm = is_single_driver || meta_a.kind == MeasurementKind::NullReverse;
    let (norm_report, offset_db) = if skip_norm {
        (None, 0.0)
    } else if let Some(norm_band) = choose_normalization_band(
        &project,
        &bands,
        &changed_ways,
        meta_a.kind,
        &meta_a.active_ways,
    ) {
        let norm_thresh = threshold_for_band(&norm_band);
        let (off, resid) = compute_normalization(&curves_a, &curves_b, &norm_band);
        let ok = resid <= norm_thresh;
        let warning = if !ok {
            Some(format!(
                "unaffected band {} ({}) changed by {resid:.2} dB (> {norm_thresh:.2} dB): mic moved, level changed, or unexpected circuit effect",
                norm_band.id, norm_band.name
            ))
        } else {
            None
        };
        (
            Some(NormalizationReport {
                band: norm_band.id.clone(),
                offset_db: round2(off),
                control_band_residual_db: round2(resid),
                threshold_db: round2(norm_thresh),
                ok,
                warning,
            }),
            off,
        )
    } else {
        reasons.push(
            "multiple ways changed: no unaffected passband available for level normalization (comparing un-normalized curves)".to_string(),
        );
        (None, 0.0)
    };

    // 3b. Session naked-control drift check (§7.4 step 3b)
    let base_thresh = rep_sigma.map(|s| (2.0 * s).max(0.25)).unwrap_or(0.35);
    let session_check =
        check_session_control_drift(store, &meta_a, &meta_b, &bands, base_thresh, actor)?;

    // 4 & 5. Per-band deltas & significance
    let mut band_deltas = Vec::new();
    let mut anomalies = Vec::new();
    let mut better_score = 0.0_f64;
    let mut worse_score = 0.0_f64;

    let priority_weight = |prio: VerdictPriority| -> f64 {
        const WEIGHTS: [f64; 4] = [1.0, 0.7, 0.5, 0.35];
        project
            .goals
            .priorities
            .iter()
            .position(|&p| p == prio)
            .and_then(|idx| WEIGHTS.get(idx).copied())
            .unwrap_or(0.35)
    };

    if meta_a.kind == MeasurementKind::NullReverse {
        if let (Some(na), Some(nb)) = (&dig_a.null_test, &dig_b.null_test) {
            let delta = nb.null_depth_db - na.null_depth_db; // negative = deeper = better!
            let thresh = 1.5_f64;
            let sig = delta.abs() >= thresh;
            let better = delta < 0.0;
            let xo_band_id = bands
                .iter()
                .find(|b| b.name == format!("xo:{}", na.crossover))
                .map(|b| b.id.clone())
                .unwrap_or_else(|| na.crossover.clone());
            band_deltas.push(BandDelta {
                id: xo_band_id,
                metric: "null_depth_db".to_string(),
                a: round2(na.null_depth_db),
                b: round2(nb.null_depth_db),
                delta: round2(delta),
                threshold: thresh,
                significant: sig,
                better,
            });
            if sig {
                let w = priority_weight(VerdictPriority::NullDepth);
                let mag = (delta.abs() / thresh).min(5.0) * w;
                if better {
                    better_score += mag;
                } else {
                    worse_score += mag;
                }
            }
        } else {
            // D3-5: Never silently report NoSignificantChange with 0 bands when null_test is absent!
            let mut missing = Vec::new();
            if dig_a.null_test.is_none() {
                missing.push(format!("null_test not evaluated for {}", meta_a.id));
            }
            if dig_b.null_test.is_none() {
                missing.push(format!("null_test not evaluated for {}", meta_b.id));
            }
            return build_not_comparable(
                store, &meta_a, &meta_b, &dig_a, &dig_b, state_diff, rationale, missing, actor,
            );
        }
    } else {
        // Acoustic response deltas (with normalization offset applied to B).
        // D2-1 / D3-3: for single-driver kinds, score shape-only dev_rms_db (each measurement
        // relative to its own passband ref_level_db) in `<way>_passband` AND any adjacent `xo:*`
        // band touching that way (falling back to non-LF bands on custom band plans) so pure
        // L-pad shifts stay NoSignificantChange while Zobel/breakup fixes in the crossover region
        // are scored accurately!
        let solo_way = if is_single_driver && meta_a.active_ways.len() == 1 {
            Some(meta_a.active_ways[0].as_str())
        } else {
            None
        };
        let solo_passband_name = solo_way.map(|w| format!("{w}_passband"));
        let solo_touching_xos: BTreeSet<String> = solo_way
            .map(|w| {
                project
                    .crossovers
                    .iter()
                    .filter(|x| x.between[0] == w || x.between[1] == w)
                    .map(|x| format!("xo:{}", x.id))
                    .collect()
            })
            .unwrap_or_default();
        let has_named_solo_band = solo_passband_name
            .as_deref()
            .is_some_and(|pb| bands.iter().any(|b| b.name == pb))
            || bands.iter().any(|b| solo_touching_xos.contains(&b.name));

        // D3-8: When a single way changed on a summed measurement, identify bands far into that
        // way's stopband (where a circuit change on that way cannot physically reach) so minor
        // drift there is flagged rather than driving the verdict.
        let single_changed_way = if !is_single_driver && changed_ways.len() == 1 {
            changed_ways.iter().next().map(String::as_str)
        } else {
            None
        };
        let is_far_stopband_of_changed = |band: &BandSpec| -> bool {
            let Some(cw) = single_changed_way else {
                return false;
            };
            let max_upper_xo = project
                .crossovers
                .iter()
                .filter(|x| x.between[0] == cw)
                .map(|x| x.target_hz)
                .fold(None, |acc: Option<f64>, f| {
                    Some(acc.map_or(f, |a| a.max(f)))
                });
            let min_lower_xo = project
                .crossovers
                .iter()
                .filter(|x| x.between[1] == cw)
                .map(|x| x.target_hz)
                .fold(None, |acc: Option<f64>, f| {
                    Some(acc.map_or(f, |a| a.min(f)))
                });
            if let Some(hi_xo) = max_upper_xo
                && band.range_hz[0] >= hi_xo * 2.5
            {
                return true;
            }
            if let Some(lo_xo) = min_lower_xo
                && band.range_hz[1] <= lo_xo * 0.4
            {
                return true;
            }
            false
        };

        let mut scored_band_count = 0usize;
        for band in &bands {
            // D3-9: Skip bands whose range lies entirely below the common gate validity floor
            if band.range_hz[1] <= min_common_valid_hz {
                continue;
            }
            let eff_band = BandSpec {
                range_hz: [band.range_hz[0].max(min_common_valid_hz), band.range_hz[1]],
                ..band.clone()
            };
            let thresh = threshold_for_band(&eff_band);
            let Some(stats_a) = band_target_stats(
                &curves_a,
                &eff_band,
                &project,
                dig_a.facts.ref_level_db,
                0.0,
            ) else {
                continue;
            };
            let Some(stats_b_raw) = band_target_stats(
                &curves_b,
                &eff_band,
                &project,
                dig_a.facts.ref_level_db,
                offset_db,
            ) else {
                continue;
            };
            let stats_b_shape = if is_single_driver {
                band_target_stats(
                    &curves_b,
                    &eff_band,
                    &project,
                    dig_b.facts.ref_level_db,
                    0.0,
                )
                .unwrap_or_else(|| stats_b_raw.clone())
            } else {
                stats_b_raw.clone()
            };

            let d_rms = stats_b_shape.dev_rms_db - stats_a.dev_rms_db;
            let sig_rms = d_rms.abs() >= thresh;
            let better_rms = d_rms < 0.0;
            let in_solo_scope = if !is_single_driver {
                true
            } else if has_named_solo_band {
                solo_passband_name.as_deref() == Some(band.name.as_str())
                    || solo_touching_xos.contains(&band.name)
            } else {
                band.range_hz[1] > 200.0
            };
            let far_stopband = is_far_stopband_of_changed(band);
            if in_solo_scope {
                scored_band_count += 1;
                band_deltas.push(BandDelta {
                    id: band.id.clone(),
                    metric: "dev_rms_db".to_string(),
                    a: round2(stats_a.dev_rms_db),
                    b: round2(stats_b_shape.dev_rms_db),
                    delta: round2(d_rms),
                    threshold: round2(thresh),
                    significant: sig_rms,
                    better: better_rms,
                });
                if sig_rms {
                    if far_stopband {
                        reasons.push(format!(
                            "drift in far stopband {} ({}) ({:+.2} dB) excluded from verdict for single-way '{}' edit (D3-8)",
                            band.id,
                            band.name,
                            d_rms,
                            single_changed_way.unwrap_or("?")
                        ));
                    } else {
                        let w = priority_weight(VerdictPriority::OnAxisFlatness);
                        let mag = (d_rms.abs() / thresh).min(5.0) * w;
                        if better_rms {
                            better_score += mag;
                        } else {
                            worse_score += mag;
                        }
                    }
                }
            }

            let d_lvl = stats_b_raw.level_mean_db - stats_a.level_mean_db;
            let sig_lvl = d_lvl.abs() >= thresh;
            let better_lvl = stats_b_raw.level_mean_db.abs() < stats_a.level_mean_db.abs();
            band_deltas.push(BandDelta {
                id: band.id.clone(),
                metric: "level_mean_db".to_string(),
                a: round2(stats_a.level_mean_db),
                b: round2(stats_b_raw.level_mean_db),
                delta: round2(d_lvl),
                threshold: round2(thresh),
                significant: sig_lvl,
                better: better_lvl,
            });

            // Distortion delta when drive-matched
            if let (Some(da), Some(db)) = (&dig_a.facts.distortion, &dig_b.facts.distortion)
                && let (Some(ba), Some(bb)) = (da.by_band.get(&band.id), db.by_band.get(&band.id))
            {
                let d_thd = bb.thd_pct_max - ba.thd_pct_max;
                let thd_thresh = 0.15_f64;
                let sig_thd = d_thd.abs() >= thd_thresh;
                let better_thd = d_thd < 0.0;
                band_deltas.push(BandDelta {
                    id: band.id.clone(),
                    metric: "thd_pct_max".to_string(),
                    a: round2(ba.thd_pct_max),
                    b: round2(bb.thd_pct_max),
                    delta: round2(d_thd),
                    threshold: thd_thresh,
                    significant: sig_thd,
                    better: better_thd,
                });
                if sig_thd {
                    let w = priority_weight(VerdictPriority::Distortion);
                    let mag = (d_thd.abs() / thd_thresh).min(4.0) * w;
                    if better_thd {
                        better_score += mag;
                    } else {
                        worse_score += mag;
                    }
                }
            }
        }
        if is_single_driver && scored_band_count == 0 {
            reasons.push(
                "informational: no band scored for single-driver comparison (D3-3)".to_string(),
            );
        }
    }

    // 6. Verdict determination (§7.4 step 6)
    let verdict = if better_score == 0.0 && worse_score == 0.0 {
        VerdictKind::NoSignificantChange
    } else if better_score >= 2.0 * worse_score {
        VerdictKind::Improved
    } else if worse_score >= 2.0 * better_score {
        VerdictKind::Regressed
    } else {
        VerdictKind::Mixed
    };

    // 7. Hypothesis evaluation & anomaly detection (§7.5)
    let mut hypothesis_check = Vec::new();
    if let Some(sb) = &state_b
        && let Some(change) = &sb.change
    {
        for exp in &change.expected {
            if let Some(item) = evaluate_expectation(
                exp,
                &meta_a,
                &curves_a,
                &curves_b,
                offset_db,
                &dig_a,
                &dig_b,
                base_thresh,
            ) {
                if item.result == HypothesisResult::Contradicted {
                    anomalies.push(format!(
                        "anomaly: observed effect ({}) is opposite to expected ({}). Check wiring/polarity, part value, or soldered state.",
                        item.observed, item.expectation
                    ));
                }
                hypothesis_check.push(item);
            }
        }
    }

    // Polarity-change sanity check (§7.5)
    if let Some(ref sd) = state_diff
        && sd
            .ops
            .iter()
            .any(|op| matches!(op, ChangeOp::SetPolarity { .. }))
        && meta_a.kind == MeasurementKind::Summed
    {
        let xo_changed = band_deltas
            .iter()
            .any(|d| d.metric == "dev_rms_db" && d.significant);
        if !xo_changed {
            anomalies.push(
                "polarity_bookkeeping_anomaly: state declares set_polarity but summed response showed no significant change in crossover region".to_string(),
            );
        }
    }

    // X10 (§8.1): Model-mismatch check on solo measurements (measured |M_solo/M_naked| vs simulated |T|)
    if meta_b.kind == MeasurementKind::DriverSolo
        && let (Some(sb_id), Some(way_id)) = (meta_b.state.as_deref(), meta_b.active_ways.first())
        && let Ok(Some(mm)) =
            crate::xover::simulate::check_model_mismatch(store, sb_id, way_id, &meta_b.position)
        && mm.mismatch_detected
    {
        anomalies.push(format!("model_mismatch: {}", mm.message));
    }

    // Control-band and session drift warnings affect confidence
    if let Some(ref nr) = norm_report
        && let Some(w) = &nr.warning
    {
        reasons.push(w.clone());
    }
    if let Some(ref sc) = session_check {
        if let Some(w) = &sc.warning {
            reasons.push(w.clone());
            // Track position_drift problem (§7.6)
            let _ = reconcile_detected_problems(
                store,
                ProblemSide::from(meta_a.side),
                meta_b.state.as_deref(),
                &meta_b.id,
                &[DetectedProblem {
                    side: ProblemSide::from(meta_a.side),
                    kind: ProblemKind::PositionDrift,
                    crossover: None,
                    band: None,
                    range_hz: [20.0, 20_000.0],
                    title: w.clone(),
                    severity: ProblemSeverity::Medium,
                    value: sc.max_band_drift_db,
                    initial_status: ProblemStatus::Open,
                }],
                &[ProblemKind::PositionDrift],
                actor,
            );
        } else if !sc.drifted {
            // Auto-resolve any prior PositionDrift when control sweeps now agree (D-8).
            let _ = reconcile_detected_problems(
                store,
                ProblemSide::from(meta_a.side),
                meta_b.state.as_deref(),
                &meta_b.id,
                &[],
                &[ProblemKind::PositionDrift],
                actor,
            );
        }
    }
    if !has_rep_baseline {
        reasons.push("no repeatability baseline (using default thresholds)".to_string());
    }
    if let Some(ref sd) = state_diff
        && sd.attribution == AttributionKind::MultiChangeAmbiguous
    {
        reasons.push("multi-change state: attribution is ambiguous".to_string());
    }

    let confidence = if (force && !comparability_issues.is_empty())
        || norm_report.as_ref().is_some_and(|n| !n.ok)
        || session_check.as_ref().is_some_and(|s| s.drifted)
    {
        ConfidenceLevel::Low
    } else if !has_rep_baseline
        || dig_a.quality.confidence != ConfidenceLevel::High
        || dig_b.quality.confidence != ConfidenceLevel::High
    {
        ConfidenceLevel::Medium
    } else {
        ConfidenceLevel::High
    };

    // 8. Reconcile problems ledger for B's digest
    let problems = reconcile_problems_for_digest(store, &dig_b, &project, &bands, actor)?;

    let summary = format!(
        "{} ({}) -> {} ({}) [{:?}, {}]: verdict={:?}, confidence={:?}; {} significant delta(s), {} anomaly(ies).",
        meta_a.id,
        meta_a.state.as_deref().unwrap_or("naked"),
        meta_b.id,
        meta_b.state.as_deref().unwrap_or("naked"),
        meta_a.kind,
        meta_a.position,
        verdict,
        confidence,
        band_deltas.iter().filter(|d| d.significant).count(),
        anomalies.len()
    );

    let _lock = ProjectLock::acquire(store.root())?;
    let cid = store.allocate_id_unlocked("comparisons", 'C', 4)?;
    let comp = XoComparison {
        schema: XO_COMPARISON_SCHEMA.to_string(),
        id: cid.clone(),
        comparison_type: ComparisonType::Iteration,
        side: Some(meta_a.side),
        a: ComparisonEndpoint {
            measurement: meta_a.id.clone(),
            state: meta_a.state.clone(),
            digest_version: Some(dig_a.analyzer.digest_version),
            config_sha: Some(dig_a.analyzer.config_sha.clone()),
        },
        b: ComparisonEndpoint {
            measurement: meta_b.id.clone(),
            state: meta_b.state.clone(),
            digest_version: Some(dig_b.analyzer.digest_version),
            config_sha: Some(dig_b.analyzer.config_sha.clone()),
        },
        kind: meta_a.kind,
        position: meta_a.position.clone(),
        rationale,
        state_diff,
        normalization: norm_report,
        session_check,
        verdict,
        confidence,
        reasons,
        summary,
        bands: band_deltas,
        hypothesis_check,
        anomalies,
        problems,
    };

    let yaml =
        serde_yaml::to_string(&comp).map_err(|e| format!("serialize comparison {cid}: {e}"))?;
    atomic_write_str(
        &store.root().join("comparisons").join(format!("{cid}.yaml")),
        &yaml,
    )?;

    store.append_journal_unlocked(&JournalEvent::new(
        "comparison_created",
        actor,
        Some(meta_a.side),
        Some(cid.clone()),
        format!(
            "{cid}: {} vs {} -> {:?}",
            meta_a.id, meta_b.id, comp.verdict
        ),
    ))?;

    let cmp_rel = format!("comparisons/{cid}.yaml");
    let commit = auto_commit_project_paths(
        store.root(),
        store.slug(),
        &format!("{cid} {} ({:?})", meta_a.side.as_str(), comp.verdict),
        actor,
        &[
            cmp_rel.as_str(),
            "ids.yaml",
            "problems.yaml",
            "journal.yaml",
        ],
    );
    drop(_lock);
    let warnings = commit.warning.clone().into_iter().collect();

    Ok(StoreMutation {
        value: comp,
        commit,
        warnings,
    })
}

/// Aggregate comparisons across all available comparable measurement kinds for `(side, state_a, state_b, position)`
/// (`xo_iteration_verdict`, §11 X7).
///
/// Rule: any significant regression in a top-priority metric makes the combined verdict at best `mixed`.
/// Left/right pair mismatch NEVER affects this verdict (D12).
pub fn evaluate_iteration_verdict(
    store: &XoProjectStore,
    side: Side,
    state_a: &str,
    state_b: &str,
    position: &str,
    actor: AuthorKind,
) -> Result<IterationVerdictReport, String> {
    let project = store.load_project()?;
    let all = list_measurements(store)?;

    // D2-4 / D3-1: group measurements by `(kind_rank, crossover_for_kind, canonical active_ways)`.
    // For `Summed`, `crossover` is optional metadata so normalize it to `None` (never drop summed
    // pairs when one measurement carries `crossover: X1` and the other has `None`!).
    type GroupKey = (u8, Option<String>, Vec<String>);
    let group_key_of = |x: &XoMeasurementMeta| -> GroupKey {
        let kind_rank = match x.kind {
            MeasurementKind::Summed => 0,
            MeasurementKind::NullReverse => 1,
            MeasurementKind::PairSum => 2,
            _ => 9,
        };
        let xo_key = match x.kind {
            MeasurementKind::NullReverse | MeasurementKind::PairSum => x.crossover.clone(),
            _ => None,
        };
        let mut ways = x.active_ways.clone();
        ways.sort();
        ways.dedup();
        (kind_rank, xo_key, ways)
    };
    let latest_by_group = |st: &str| -> BTreeMap<GroupKey, XoMeasurementMeta> {
        let mut groups: BTreeMap<GroupKey, XoMeasurementMeta> = BTreeMap::new();
        for x in all.iter().filter(|x| {
            x.side == side
                && x.state.as_deref() == Some(st)
                && x.position == position
                && matches!(
                    x.kind,
                    MeasurementKind::Summed
                        | MeasurementKind::NullReverse
                        | MeasurementKind::PairSum
                )
                && x.fir.is_none() // D-12: exclude post-FIR measurements from passive verdicts
        }) {
            let key = group_key_of(x);
            let replace = groups.get(&key).is_none_or(|cur| {
                id_numeric_key(&x.id)
                    .cmp(&id_numeric_key(&cur.id))
                    .then_with(|| x.id.cmp(&cur.id))
                    .is_gt()
            });
            if replace {
                groups.insert(key, x.clone());
            }
        }
        groups
    };

    let groups_a = latest_by_group(state_a);
    let groups_b = latest_by_group(state_b);
    let mut comps = Vec::new();
    let mut unmatched_anomalies: Vec<String> = Vec::new();
    for (key, ma) in &groups_a {
        if let Some(mb) = groups_b.get(key) {
            let c = compare_measurements(store, &ma.id, &mb.id, false, None, actor)?.value;
            comps.push(c);
        } else {
            unmatched_anomalies.push(format!(
                "no counterpart in {state_b} for {:?} ({}, ways={:?}) from {state_a}",
                ma.kind,
                ma.crossover.as_deref().unwrap_or("none"),
                ma.active_ways
            ));
        }
    }
    for (key, mb) in &groups_b {
        if !groups_a.contains_key(key) {
            unmatched_anomalies.push(format!(
                "no counterpart in {state_a} for {:?} ({}, ways={:?}) from {state_b}",
                mb.kind,
                mb.crossover.as_deref().unwrap_or("none"),
                mb.active_ways
            ));
        }
    }

    if comps.is_empty() {
        return Err(format!(
            "no comparable measurement pairs found for {} ({state_a} -> {state_b}) at position '{position}'",
            side.as_str()
        ));
    }

    let top_priority = project
        .goals
        .priorities
        .first()
        .copied()
        .unwrap_or(VerdictPriority::NullDepth);

    let mut any_improved = false;
    let mut any_regressed = false;
    let mut top_priority_regressed = false;
    let mut min_conf = ConfidenceLevel::High;
    let mut anomalies = unmatched_anomalies;

    let mut not_comparable_count = 0usize;
    for c in &comps {
        match c.verdict {
            VerdictKind::Improved => any_improved = true,
            VerdictKind::Regressed => any_regressed = true,
            VerdictKind::Mixed => {
                any_improved = true;
                any_regressed = true;
            }
            VerdictKind::NoSignificantChange => {}
            VerdictKind::NotComparable => {
                not_comparable_count += 1;
                // D2-10 / D-4: surface partial NotComparable reasons instead of dropping silently.
                if !c.reasons.is_empty() {
                    anomalies.push(format!(
                        "{} vs {} ({:?}) skipped as NotComparable: {}",
                        c.a.measurement,
                        c.b.measurement,
                        c.kind,
                        c.reasons.join("; ")
                    ));
                }
            }
        }
        if matches!(c.confidence, ConfidenceLevel::Low) {
            min_conf = ConfidenceLevel::Low;
        } else if matches!(c.confidence, ConfidenceLevel::Medium)
            && matches!(min_conf, ConfidenceLevel::High)
        {
            min_conf = ConfidenceLevel::Medium;
        }
        anomalies.extend(c.anomalies.clone());

        // Check top-priority regression gate (§11 X7)
        for bd in &c.bands {
            if bd.significant && !bd.better {
                let is_top = match top_priority {
                    VerdictPriority::NullDepth => bd.metric == "null_depth_db",
                    VerdictPriority::OnAxisFlatness => bd.metric == "dev_rms_db",
                    VerdictPriority::Distortion => bd.metric == "thd_pct_max",
                    VerdictPriority::PhaseTracking => bd.metric.contains("phase"),
                };
                if is_top {
                    top_priority_regressed = true;
                }
            }
        }
    }

    let all_not_comparable = comps
        .iter()
        .all(|c| c.verdict == VerdictKind::NotComparable);

    let combined_verdict = if all_not_comparable {
        // D-4: Never turn all-NotComparable comparisons into NoSignificantChange!
        VerdictKind::NotComparable
    } else if !any_improved && !any_regressed {
        VerdictKind::NoSignificantChange
    } else if any_improved && !any_regressed && !top_priority_regressed {
        VerdictKind::Improved
    } else if any_regressed && !any_improved {
        VerdictKind::Regressed
    } else {
        VerdictKind::Mixed
    };

    let attribution = comps
        .first()
        .and_then(|c| c.state_diff.as_ref())
        .map(|sd| sd.attribution)
        .unwrap_or(AttributionKind::SingleChange);

    let evaluated_count = comps.len().saturating_sub(not_comparable_count);
    let summary = if not_comparable_count > 0 {
        format!(
            "Iteration {state_a} -> {state_b} ({}, {position}): combined verdict = {:?} across {evaluated_count} evaluated comparison(s) ({not_comparable_count} NotComparable skipped).",
            side.as_str(),
            combined_verdict,
        )
    } else {
        format!(
            "Iteration {state_a} -> {state_b} ({}, {position}): combined verdict = {:?} across {evaluated_count} comparison(s).",
            side.as_str(),
            combined_verdict,
        )
    };

    Ok(IterationVerdictReport {
        side,
        state_a: state_a.to_string(),
        state_b: state_b.to_string(),
        position: position.to_string(),
        verdict: combined_verdict,
        confidence: min_conf,
        attribution,
        summary,
        comparisons: comps,
        anomalies,
    })
}

fn check_comparability(
    a: &XoMeasurementMeta,
    b: &XoMeasurementMeta,
    dig_a: &XoDigest,
    dig_b: &XoDigest,
    state_diff: Option<&ComparisonStateDiff>,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if a.side != b.side {
        reasons.push(format!(
            "different sides ({} vs {}); use xo_pair_match for cross-side comparison (§7.7)",
            a.side.as_str(),
            b.side.as_str()
        ));
    }
    if a.kind != b.kind {
        reasons.push(format!("different kinds ({:?} vs {:?})", a.kind, b.kind));
    }
    if a.position != b.position {
        reasons.push(format!(
            "different positions ('{}' vs '{}')",
            a.position, b.position
        ));
    }
    // D-5: compare active_ways as canonical sets, not ordered lists.
    let ways_a: BTreeSet<&str> = a.active_ways.iter().map(String::as_str).collect();
    let ways_b: BTreeSet<&str> = b.active_ways.iter().map(String::as_str).collect();
    if ways_a != ways_b {
        reasons.push(format!(
            "different active_ways ({:?} vs {:?})",
            a.active_ways, b.active_ways
        ));
    }
    // D2-4 / D3-1: reject crossover mismatch ONLY for crossover-specific kinds (NullReverse, PairSum).
    // For Summed/single-driver kinds, `crossover` is optional metadata and must not block comparison.
    if matches!(
        a.kind,
        MeasurementKind::NullReverse | MeasurementKind::PairSum
    ) && a.crossover != b.crossover
        && (a.crossover.is_some() || b.crossover.is_some())
    {
        reasons.push(format!(
            "different crossovers ({:?} vs {:?})",
            a.crossover, b.crossover
        ));
    }
    // D-12: reject comparing passive (fir=None) against FIR-processed (fir=Some) measurements
    if a.fir != b.fir {
        reasons.push(format!(
            "different FIR tags ({:?} vs {:?}); passive vs post-FIR comparisons require force=true",
            a.fir, b.fir
        ));
    }
    // G3-4 / D3-9: Reject cross-rig / cross-gate / cross-timing / cross-config comparisons unless forced.
    match (&a.gating, &b.gating) {
        (Some(ga), Some(gb)) => {
            let ratio =
                (ga.window_ms - gb.window_ms).abs() / ga.window_ms.max(gb.window_ms).max(0.1);
            if ratio > 0.15 {
                reasons.push(format!(
                    "different gating windows ({:.2} ms vs {:.2} ms)",
                    ga.window_ms, gb.window_ms
                ));
            }
        }
        (Some(ga), None) => {
            reasons.push(format!(
                "gating mismatch (gated {:.2} ms vs ungated)",
                ga.window_ms
            ));
        }
        (None, Some(gb)) => {
            reasons.push(format!(
                "gating mismatch (ungated vs gated {:.2} ms)",
                gb.window_ms
            ));
        }
        (None, None) => {}
    }
    let ga_hz = dig_a.quality.gate_valid_above_hz;
    let gb_hz = dig_b.quality.gate_valid_above_hz;
    if ga_hz > 0.0
        && gb_hz > 0.0
        && (ga_hz - gb_hz).abs() / ga_hz.max(gb_hz) > 0.25
        && !reasons.iter().any(|r| r.contains("gating"))
    {
        reasons.push(format!(
            "different gate validity floors ({ga_hz:.0} Hz vs {gb_hz:.0} Hz)"
        ));
    }
    if a.timing.reference != b.timing.reference {
        reasons.push(format!(
            "different timing bases ({:?} vs {:?})",
            a.timing.reference, b.timing.reference
        ));
    }
    if !a.source.format.is_empty()
        && !b.source.format.is_empty()
        && !a.source.format.eq_ignore_ascii_case(&b.source.format)
    {
        reasons.push(format!(
            "different source formats ('{}' vs '{}')",
            a.source.format, b.source.format
        ));
    }
    if let (Some(ma), Some(mb)) = (&a.mic, &b.mic)
        && !ma.cal.is_empty()
        && !mb.cal.is_empty()
        && ma.cal != mb.cal
    {
        reasons.push(format!(
            "different mic calibrations ('{}' vs '{}')",
            ma.cal, mb.cal
        ));
    }
    if dig_a.analyzer.config_sha != dig_b.analyzer.config_sha {
        reasons.push(format!(
            "different analyzer config_sha ({} vs {}); refresh digests before comparing",
            dig_a.analyzer.config_sha, dig_b.analyzer.config_sha
        ));
    }
    if let (Some(aa), Some(ab)) = (a.angle, b.angle)
        && ((aa.h_deg - ab.h_deg).abs() > 2.0 || (aa.v_deg - ab.v_deg).abs() > 2.0)
    {
        reasons.push(format!(
            "different angles (({:.0},{:.0}) vs ({:.0},{:.0}))",
            aa.h_deg, aa.v_deg, ab.h_deg, ab.v_deg
        ));
    }
    if let (Some(da), Some(db)) = (&a.drive, &b.drive)
        && let (Some(va), Some(vb)) = (da.vrms, db.vrms)
        && va > 0.0
        && vb > 0.0
    {
        let diff_db = (20.0 * (vb / va).log10()).abs();
        if diff_db > 0.5 {
            reasons.push(format!(
                "drive voltage mismatch ({va:.2} vs {vb:.2} Vrms = {diff_db:.2} dB > 0.5 dB)"
            ));
        }
    }
    let diff_has_polarity = state_diff
        .map(|sd| {
            sd.ops
                .iter()
                .any(|op| matches!(op, ChangeOp::SetPolarity { .. }))
        })
        .unwrap_or(false);
    if a.effective_polarity != b.effective_polarity && !diff_has_polarity {
        reasons
            .push("effective polarity pattern differs without a set_polarity state op".to_string());
    }
    reasons
}

#[allow(clippy::too_many_arguments)]
fn build_not_comparable(
    store: &XoProjectStore,
    meta_a: &XoMeasurementMeta,
    meta_b: &XoMeasurementMeta,
    dig_a: &XoDigest,
    dig_b: &XoDigest,
    state_diff: Option<ComparisonStateDiff>,
    rationale: Option<String>,
    reasons: Vec<String>,
    actor: AuthorKind,
) -> Result<StoreMutation<XoComparison>, String> {
    let _lock = ProjectLock::acquire(store.root())?;
    let cid = store.allocate_id_unlocked("comparisons", 'C', 4)?;
    let comp = XoComparison {
        schema: XO_COMPARISON_SCHEMA.to_string(),
        id: cid.clone(),
        comparison_type: ComparisonType::Iteration,
        side: Some(meta_a.side),
        a: ComparisonEndpoint {
            measurement: meta_a.id.clone(),
            state: meta_a.state.clone(),
            digest_version: Some(dig_a.analyzer.digest_version),
            config_sha: Some(dig_a.analyzer.config_sha.clone()),
        },
        b: ComparisonEndpoint {
            measurement: meta_b.id.clone(),
            state: meta_b.state.clone(),
            digest_version: Some(dig_b.analyzer.digest_version),
            config_sha: Some(dig_b.analyzer.config_sha.clone()),
        },
        kind: meta_a.kind,
        position: meta_a.position.clone(),
        rationale,
        state_diff,
        normalization: None,
        session_check: None,
        verdict: VerdictKind::NotComparable,
        confidence: ConfidenceLevel::Low,
        summary: format!(
            "Measurements {} and {} are not comparable: {}",
            meta_a.id,
            meta_b.id,
            reasons.join("; ")
        ),
        reasons,
        bands: Vec::new(),
        hypothesis_check: Vec::new(),
        anomalies: Vec::new(),
        problems: ProblemsDelta::default(),
    };
    let yaml =
        serde_yaml::to_string(&comp).map_err(|e| format!("serialize comparison {cid}: {e}"))?;
    atomic_write_str(
        &store.root().join("comparisons").join(format!("{cid}.yaml")),
        &yaml,
    )?;
    let cmp_rel = format!("comparisons/{cid}.yaml");
    let commit = auto_commit_project_paths(
        store.root(),
        store.slug(),
        &format!("{cid} not_comparable"),
        actor,
        &[cmp_rel.as_str(), "ids.yaml", "journal.yaml"],
    );
    drop(_lock);
    Ok(StoreMutation {
        value: comp,
        commit,
        warnings: Vec::new(),
    })
}

fn changed_ways_from_diff(diff: Option<&ComparisonStateDiff>) -> BTreeSet<String> {
    let mut ways = BTreeSet::new();
    let Some(sd) = diff else {
        return ways;
    };
    for op in &sd.ops {
        let w = match op {
            ChangeOp::SetValue { target, .. }
            | ChangeOp::ReplacePart { target, .. }
            | ChangeOp::Bypass { target, .. }
            | ChangeOp::Unbypass { target }
            | ChangeOp::SetParam { target, .. }
            | ChangeOp::SetIntent { target, .. } => target.split('.').next().map(String::from),
            ChangeOp::SetPolarity { way, .. }
            | ChangeOp::AddBlock { way, .. }
            | ChangeOp::RemoveBlock { way, .. }
            | ChangeOp::ReplaceBlock { way, .. }
            | ChangeOp::MoveBlock { way, .. }
            | ChangeOp::AddWay { way, .. }
            | ChangeOp::RemoveWay { way }
            | ChangeOp::SetDriver { way, .. } => Some(way.clone()),
        };
        if let Some(way_id) = w {
            ways.insert(way_id);
        }
    }
    ways
}

fn choose_normalization_band(
    project: &XoProject,
    bands: &[BandSpec],
    changed_ways: &BTreeSet<String>,
    kind: MeasurementKind,
    active_ways: &[String],
) -> Option<BandSpec> {
    let ref_fallback = BandSpec {
        id: "ref".to_string(),
        name: "ref_band".to_string(),
        range_hz: project.goals.target.ref_band_hz,
        rationale: None,
    };
    if kind == MeasurementKind::DriverSolo {
        return None;
    }
    if changed_ways.is_empty() {
        return Some(ref_fallback);
    }
    if changed_ways.len() != 1 {
        // G3-6: When multiple ways changed, NO passband is unaffected; do not normalize on
        // 300-3000 Hz (which straddles the changed crossover) and mislabel it "unaffected".
        return None;
    }
    let changed = changed_ways.iter().next().unwrap();
    let active_set: BTreeSet<&str> = active_ways.iter().map(String::as_str).collect();
    // Way-name-agnostic passband selection (D-14, D2-4): match bands named `<way>_passband`
    // that belong to an ACTIVE way in `active_ways` and do NOT belong to `changed`, preferring
    // the passband farthest from `changed` in way order.
    let changed_idx = project.speaker.ways.iter().position(|w| w == changed);
    let mut best_band: Option<(usize, &BandSpec)> = None;
    for b in bands {
        let Some(way_prefix) = b.name.strip_suffix("_passband") else {
            continue;
        };
        if way_prefix == changed || !active_set.contains(way_prefix) {
            continue;
        }
        let dist = match (
            changed_idx,
            project.speaker.ways.iter().position(|w| w == way_prefix),
        ) {
            (Some(ci), Some(bi)) => ci.abs_diff(bi),
            _ => 1,
        };
        if best_band.is_none_or(|(bd, _)| dist > bd) {
            best_band = Some((dist, b));
        }
    }
    if let Some((_, b)) = best_band {
        return Some(b.clone());
    }
    Some(ref_fallback)
}

fn compute_normalization(a: &CurvesTable, b: &CurvesTable, band: &BandSpec) -> (f64, f64) {
    let mut diffs = Vec::new();
    for (ra, rb) in a.rows.iter().zip(b.rows.iter()) {
        if ra.valid && rb.valid && ra.freq_hz >= band.range_hz[0] && ra.freq_hz <= band.range_hz[1]
        {
            let d = ra.spl_db_s6 - rb.spl_db_s6;
            if d.is_finite() {
                diffs.push(d);
            }
        }
    }
    if diffs.is_empty() {
        return (0.0, 0.0);
    }
    let offset = diffs.iter().sum::<f64>() / diffs.len() as f64;
    let resid_sq: f64 = diffs.iter().map(|d| (d - offset).powi(2)).sum();
    let resid_rms = (resid_sq / diffs.len() as f64).sqrt();
    (offset, resid_rms)
}

#[derive(Clone)]
struct BandTargetStats {
    level_mean_db: f64,
    dev_rms_db: f64,
}

fn band_target_stats(
    curves: &CurvesTable,
    band: &BandSpec,
    project: &XoProject,
    ref_level_db: f64,
    offset_db: f64,
) -> Option<BandTargetStats> {
    let tilt = project.goals.target.tilt_db_per_oct.unwrap_or(0.0);
    let mut sum = 0.0;
    let mut sq = 0.0;
    let mut cnt = 0usize;
    for r in &curves.rows {
        if r.valid && r.freq_hz >= band.range_hz[0] && r.freq_hz <= band.range_hz[1] {
            let target = match project.goals.target.kind {
                crate::xover::schema::TargetGoalKind::Tilt => {
                    ref_level_db + tilt * (r.freq_hz / 1000.0).log2()
                }
                _ => ref_level_db,
            };
            let dev = (r.spl_db_s6 + offset_db) - target;
            sum += dev;
            sq += dev * dev;
            cnt += 1;
        }
    }
    if cnt < 3 {
        return None;
    }
    Some(BandTargetStats {
        level_mean_db: sum / cnt as f64,
        dev_rms_db: (sq / cnt as f64).sqrt(),
    })
}

#[allow(clippy::too_many_arguments)]
fn evaluate_expectation(
    exp: &ExpectedOutcome,
    meta: &XoMeasurementMeta,
    curves_a: &CurvesTable,
    curves_b: &CurvesTable,
    offset_db: f64,
    dig_a: &XoDigest,
    dig_b: &XoDigest,
    sig_thresh: f64,
) -> Option<HypothesisCheckItem> {
    let kind_str = serde_yaml::to_string(&meta.kind)
        .unwrap_or_default()
        .trim()
        .to_string();
    if exp.measurement_kind != kind_str {
        return None;
    }

    if exp.metric == "null_depth_db" {
        let (Some(na), Some(nb)) = (&dig_a.null_test, &dig_b.null_test) else {
            return None;
        };
        let delta = nb.null_depth_db - na.null_depth_db; // negative = deeper
        let res = match exp.direction {
            ExpectedDirection::NotWorse => {
                if delta <= 1.5 {
                    HypothesisResult::Met
                } else {
                    HypothesisResult::Contradicted
                }
            }
            ExpectedDirection::Down => {
                if delta <= -1.5 {
                    HypothesisResult::Met
                } else if delta >= 1.5 {
                    HypothesisResult::Contradicted
                } else {
                    HypothesisResult::NotMet
                }
            }
            ExpectedDirection::Up => {
                if delta >= 1.5 {
                    HypothesisResult::Met
                } else if delta <= -1.5 {
                    HypothesisResult::Contradicted
                } else {
                    HypothesisResult::NotMet
                }
            }
            ExpectedDirection::Unchanged => {
                if delta.abs() <= exp.tolerance_db.unwrap_or(1.5) {
                    HypothesisResult::Met
                } else {
                    HypothesisResult::Contradicted
                }
            }
            ExpectedDirection::CloserToZero => {
                if nb.null_depth_db.abs() <= na.null_depth_db.abs() - 1.5 {
                    HypothesisResult::Met
                } else if nb.null_depth_db.abs() >= na.null_depth_db.abs() + 1.5 {
                    HypothesisResult::Contradicted
                } else {
                    HypothesisResult::NotMet
                }
            }
        };
        return Some(HypothesisCheckItem {
            expectation: format!("null_depth_db {:?}", exp.direction),
            observed: format!(
                "{delta:+.1} dB ({:.1} -> {:.1} dB)",
                na.null_depth_db, nb.null_depth_db
            ),
            result: res,
        });
    }

    // D-11: Reject unknown metric names explicitly instead of silently evaluating as Met.
    let known_response_metric = matches!(
        exp.metric.as_str(),
        "level_mean_db" | "dev_rms_db" | "spl_db" | "level_db"
    );
    if !known_response_metric {
        return Some(HypothesisCheckItem {
            expectation: format!(
                "{} {} {:?}",
                exp.measurement_kind, exp.metric, exp.direction
            ),
            observed: format!("unsupported expectation metric '{}'", exp.metric),
            result: HypothesisResult::NotMet,
        });
    }

    // Level mean delta & target deviation in specified band_hz (D3-4: for single-driver kinds,
    // compute shape-only dev_b relative to dig_b.facts.ref_level_db so L-pad level edits do not
    // falsify a `dev_rms_db Unchanged` hypothesis!).
    let is_single_driver_hyp = matches!(
        meta.kind,
        MeasurementKind::DriverSolo | MeasurementKind::DriverNaked | MeasurementKind::NakedProbe
    );
    let range = exp.band_hz.unwrap_or([300.0, 3000.0]);
    let mut diffs = Vec::new();
    let mut dev_a = Vec::new();
    let mut dev_b = Vec::new();
    for (ra, rb) in curves_a.rows.iter().zip(curves_b.rows.iter()) {
        if ra.valid && rb.valid && ra.freq_hz >= range[0] && ra.freq_hz <= range[1] {
            diffs.push((rb.spl_db_s6 + offset_db) - ra.spl_db_s6);
            dev_a.push(ra.spl_db_s6 - dig_a.facts.ref_level_db);
            if is_single_driver_hyp {
                dev_b.push(rb.spl_db_s6 - dig_b.facts.ref_level_db);
            } else {
                dev_b.push((rb.spl_db_s6 + offset_db) - dig_a.facts.ref_level_db);
            }
        }
    }
    if diffs.is_empty() {
        return None;
    }
    let obs_level = diffs.iter().sum::<f64>() / diffs.len() as f64;
    let rms_a = (dev_a.iter().map(|v| v * v).sum::<f64>() / dev_a.len() as f64).sqrt();
    let rms_b = (dev_b.iter().map(|v| v * v).sum::<f64>() / dev_b.len() as f64).sqrt();
    let rms_delta = rms_b - rms_a;
    let mean_a_abs = (dev_a.iter().sum::<f64>() / dev_a.len() as f64).abs();
    let mean_b_abs = (dev_b.iter().sum::<f64>() / dev_b.len() as f64).abs();
    let tol = exp.tolerance_db.unwrap_or(0.5);

    // D2-2: for `dev_rms_db`, Up/Down/Unchanged MUST evaluate against `rms_b - rms_a`, NOT level-mean!
    let obs = if exp.metric == "dev_rms_db" {
        rms_delta
    } else {
        obs_level
    };

    let res = match exp.direction {
        ExpectedDirection::Up => {
            if obs <= -sig_thresh {
                HypothesisResult::Contradicted
            } else if obs < sig_thresh {
                HypothesisResult::NotMet
            } else if let Some(amt) = exp.amount_db {
                if (obs - amt).abs() <= tol {
                    HypothesisResult::Met
                } else {
                    HypothesisResult::PartiallyMet
                }
            } else {
                HypothesisResult::Met
            }
        }
        ExpectedDirection::Down => {
            if obs >= sig_thresh {
                HypothesisResult::Contradicted
            } else if obs > -sig_thresh {
                HypothesisResult::NotMet
            } else if let Some(amt) = exp.amount_db {
                if (obs.abs() - amt.abs()).abs() <= tol {
                    HypothesisResult::Met
                } else {
                    HypothesisResult::PartiallyMet
                }
            } else {
                HypothesisResult::Met
            }
        }
        ExpectedDirection::Unchanged => {
            if obs.abs() <= tol.max(sig_thresh) {
                HypothesisResult::Met
            } else {
                HypothesisResult::Contradicted
            }
        }
        ExpectedDirection::CloserToZero => {
            let (before, after) = if exp.metric == "dev_rms_db" {
                (rms_a, rms_b)
            } else {
                (mean_a_abs, mean_b_abs)
            };
            if after <= before - sig_thresh {
                HypothesisResult::Met
            } else if after >= before + sig_thresh {
                HypothesisResult::Contradicted
            } else {
                HypothesisResult::NotMet
            }
        }
        ExpectedDirection::NotWorse => {
            let (before, after) = if exp.metric == "dev_rms_db" {
                (rms_a, rms_b)
            } else {
                (mean_a_abs, mean_b_abs)
            };
            if after <= before + tol.max(sig_thresh) {
                HypothesisResult::Met
            } else {
                HypothesisResult::Contradicted
            }
        }
    };

    Some(HypothesisCheckItem {
        expectation: format!(
            "{} {:.0}-{:.0} Hz {} {:?}{}",
            exp.measurement_kind,
            range[0],
            range[1],
            exp.metric,
            exp.direction,
            exp.amount_db
                .map(|a| format!(" {a:.1}±{tol:.1} dB"))
                .unwrap_or_default()
        ),
        observed: format!("{obs:+.2} dB"),
        result: res,
    })
}

fn id_numeric_key(id: &str) -> u32 {
    id.trim_start_matches(|c: char| !c.is_ascii_digit())
        .parse::<u32>()
        .unwrap_or(0)
}

fn round2(v: f64) -> f64 {
    if !v.is_finite() {
        0.0
    } else {
        (v * 100.0).round() / 100.0
    }
}
