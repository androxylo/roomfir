// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Left/right pair match analysis and driver-vs-network decomposition (§7.7, D6, D12).
//!
//! Strictly informational during passive crossover development: never alters same-side
//! verdicts or champion promotion (D12). Produces a FIR handoff estimate for Step X12.

use serde::{Deserialize, Serialize};

use crate::xover::bands::derive_band_plan;
use crate::xover::digest::{compute_and_store_digest, load_curves};
use crate::xover::ingest::list_measurements;
use crate::xover::ops::{StateDiff, diff_states};
use crate::xover::problems::{DetectedProblem, reconcile_detected_problems};
use crate::xover::provenance::JournalEvent;
use crate::xover::repo::auto_commit_project;
use crate::xover::schema::{
    AuthorKind, BandDelta, ComparisonEndpoint, ComparisonType, ConfidenceLevel, CurvesTable,
    MeasurementKind, ProblemKind, ProblemSeverity, ProblemSide, ProblemStatus, ProblemsDelta, Side,
    VerdictKind, XO_COMPARISON_SCHEMA, XoComparison, XoMeasurementMeta,
};
use crate::xover::store::{ProjectLock, StoreMutation, XoProjectStore, atomic_write_str};

/// Per-band L/R difference and driver-vs-network decomposition (§7.7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairBandAnalysis {
    pub id: String,
    pub name: String,
    pub range_hz: [f64; 2],
    /// Normalized `L - R` mean difference in dB.
    pub delta_total_mean_db: f64,
    /// Normalized `L - R` RMS difference in dB.
    pub delta_total_rms_db: f64,
    /// Driver-unit contribution (`naked_L - naked_R`) if naked sweeps exist for both sides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_driver_rms_db: Option<f64>,
    /// Crossover-network contribution (`|T_L| - |T_R|`) if solo + naked exist for both sides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_network_rms_db: Option<f64>,
    pub tolerance_db: f64,
    pub exceeds_info_tolerance: bool,
    /// Estimated X12 FIR correction magnitude needed in this band (dB).
    pub fir_correction_est_db: f64,
}

/// Complete informational L/R pair match report (`xo_pair_match`, §7.7, D12).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairMatchReport {
    pub comparison_id: String,
    pub left_state: String,
    pub right_state: String,
    pub left_measurement: String,
    pub right_measurement: String,
    pub kind: MeasurementKind,
    pub position: String,
    /// Applied broadband level offset (`L - R` on `goals.target.ref_band_hz`) in dB.
    pub broadband_level_offset_db: f64,
    pub circuit_asymmetry: StateDiff,
    pub bands: Vec<PairBandAnalysis>,
    /// True when residual is smooth, <= 3 dB, and NOT predominantly a passive network fault (X12).
    pub fir_friendly: bool,
    /// True when `delta_network_rms_db` dominates (> 1.2 dB and > 1.5x driver variance), indicating
    /// a wrong/out-of-tolerance passive part that should be fixed before X12 FIR matching.
    pub suspected_network_fault: bool,
    pub summary: String,
}

/// Evaluate informational L/R pair match between `left_state` and `right_state` (defaulting to
/// each side's `active_state`), store a `type: pair` comparison record, and update informational
/// `side: pair` (`status: deferred_to_fir`) problems (§7.7, D12).
pub fn evaluate_pair_match(
    store: &XoProjectStore,
    kind: MeasurementKind,
    position: &str,
    left_state_override: Option<&str>,
    right_state_override: Option<&str>,
    actor: AuthorKind,
) -> Result<StoreMutation<PairMatchReport>, String> {
    let project = store.load_project()?;
    let bands = derive_band_plan(&project);

    let left_state_id = left_state_override
        .map(String::from)
        .or_else(|| project.active_state.get(&Side::Left).cloned().flatten())
        .ok_or_else(|| "no active state on left side".to_string())?;
    let right_state_id = right_state_override
        .map(String::from)
        .or_else(|| project.active_state.get(&Side::Right).cloned().flatten())
        .ok_or_else(|| "no active state on right side".to_string())?;

    let state_l = store.load_state(&left_state_id)?;
    let state_r = store.load_state(&right_state_id)?;
    let circuit_asymmetry = diff_states(&state_l, &state_r);

    let all = list_measurements(store)?;
    let find_latest = |side: Side, st: Option<&str>, k: MeasurementKind| -> Option<XoMeasurementMeta> {
        let mut m: Vec<XoMeasurementMeta> = all
            .iter()
            .filter(|x| {
                x.side == side
                    && x.position == position
                    && x.kind == k
                    && (st.is_none() || x.state.as_deref() == st)
            })
            .cloned()
            .collect();
        m.sort_by(|a, b| b.id.cmp(&a.id));
        m.into_iter().next()
    };

    let ml = find_latest(Side::Left, Some(&left_state_id), kind).ok_or_else(|| {
        format!("missing left {:?} measurement for state {left_state_id} at {position}", kind)
    })?;
    let mr = find_latest(Side::Right, Some(&right_state_id), kind).ok_or_else(|| {
        format!("missing right {:?} measurement for state {right_state_id} at {position}", kind)
    })?;

    let dl = compute_and_store_digest(store, &ml.id, false, actor)?.digest;
    let dr = compute_and_store_digest(store, &mr.id, false, actor)?.digest;
    let cl = load_curves(store, &ml.id)?;
    let cr = load_curves(store, &mr.id)?;

    // Optional naked & solo curves per way for Δtotal ≈ Δdriver + Δnetwork decomposition (§7.7)
    let mut naked_pairs: Vec<(CurvesTable, CurvesTable)> = Vec::new();
    let mut solo_pairs: Vec<(CurvesTable, CurvesTable, CurvesTable, CurvesTable)> = Vec::new();
    for way in &project.speaker.ways {
        let find_way = |side: Side, st: Option<&str>, k: MeasurementKind| {
            let mut v: Vec<XoMeasurementMeta> = all
                .iter()
                .filter(|x| {
                    x.side == side
                        && x.position == position
                        && x.kind == k
                        && x.active_ways.len() == 1
                        && &x.active_ways[0] == way
                        && (st.is_none() || x.state.as_deref() == st)
                })
                .cloned()
                .collect();
            v.sort_by(|a, b| b.id.cmp(&a.id));
            v.into_iter().next()
        };
        if let (Some(nl), Some(nr)) = (
            find_way(Side::Left, None, MeasurementKind::DriverNaked),
            find_way(Side::Right, None, MeasurementKind::DriverNaked),
        ) {
            let _ = compute_and_store_digest(store, &nl.id, false, actor);
            let _ = compute_and_store_digest(store, &nr.id, false, actor);
            if let (Ok(cnl), Ok(cnr)) = (load_curves(store, &nl.id), load_curves(store, &nr.id)) {
                naked_pairs.push((cnl.clone(), cnr.clone()));
                if let (Some(sl), Some(sr)) = (
                    find_way(Side::Left, Some(&left_state_id), MeasurementKind::DriverSolo),
                    find_way(Side::Right, Some(&right_state_id), MeasurementKind::DriverSolo),
                ) {
                    let _ = compute_and_store_digest(store, &sl.id, false, actor);
                    let _ = compute_and_store_digest(store, &sr.id, false, actor);
                    if let (Ok(csl), Ok(csr)) = (load_curves(store, &sl.id), load_curves(store, &sr.id)) {
                        solo_pairs.push((cnl, cnr, csl, csr));
                    }
                }
            }
        }
    }

    // Normalize broadband level on goals.target.ref_band_hz
    let ref_band = project.goals.target.ref_band_hz;
    let mut ref_diffs = Vec::new();
    for (rl, rr) in cl.rows.iter().zip(cr.rows.iter()) {
        if rl.valid && rr.valid && rl.freq_hz >= ref_band[0] && rl.freq_hz <= ref_band[1] {
            ref_diffs.push(rl.spl_db_s6 - rr.spl_db_s6);
        }
    }
    let broadband_offset = if ref_diffs.is_empty() {
        0.0
    } else {
        ref_diffs.iter().sum::<f64>() / ref_diffs.len() as f64
    };

    let mut band_reports = Vec::new();
    let mut comp_bands = Vec::new();
    let mut detected_pair_problems = Vec::new();
    let mut max_correction = 0.0_f64;
    let mut suspected_network_fault = false;

    for b in &bands {
        let mut diffs = Vec::new();
        for (rl, rr) in cl.rows.iter().zip(cr.rows.iter()) {
            if rl.valid && rr.valid && rl.freq_hz >= b.range_hz[0] && rl.freq_hz <= b.range_hz[1] {
                diffs.push((rl.spl_db_s6 - rr.spl_db_s6) - broadband_offset);
            }
        }
        if diffs.is_empty() {
            continue;
        }
        let mean_d = diffs.iter().sum::<f64>() / diffs.len() as f64;
        let rms_d = (diffs.iter().map(|d| d * d).sum::<f64>() / diffs.len() as f64).sqrt();
        let peak_abs = diffs.iter().map(|d| d.abs()).fold(0.0_f64, f64::max);
        max_correction = max_correction.max(peak_abs);

        // Driver variance Δdriver from naked pairs
        let delta_driver_rms = if !naked_pairs.is_empty() {
            let mut sq = Vec::new();
            for (cnl, cnr) in &naked_pairs {
                for (rl, rr) in cnl.rows.iter().zip(cnr.rows.iter()) {
                    if rl.valid && rr.valid && rl.freq_hz >= b.range_hz[0] && rl.freq_hz <= b.range_hz[1] {
                        let d = (rl.spl_db_s6 - rr.spl_db_s6) - broadband_offset;
                        sq.push(d * d);
                    }
                }
            }
            if !sq.is_empty() {
                Some((sq.iter().sum::<f64>() / sq.len() as f64).sqrt())
            } else {
                None
            }
        } else {
            None
        };

        // Network variance Δnetwork = |(solo_L - naked_L) - (solo_R - naked_R)|
        let delta_network_rms = if !solo_pairs.is_empty() {
            let mut sq = Vec::new();
            for (cnl, cnr, csl, csr) in &solo_pairs {
                for i in 0..cnl.rows.len() {
                    let f = cnl.rows[i].freq_hz;
                    if cnl.rows[i].valid
                        && cnr.rows[i].valid
                        && csl.rows[i].valid
                        && csr.rows[i].valid
                        && f >= b.range_hz[0]
                        && f <= b.range_hz[1]
                    {
                        let tl = csl.rows[i].spl_db_s6 - cnl.rows[i].spl_db_s6;
                        let tr = csr.rows[i].spl_db_s6 - cnr.rows[i].spl_db_s6;
                        let dn = tl - tr;
                        sq.push(dn * dn);
                    }
                }
            }
            if !sq.is_empty() {
                Some((sq.iter().sum::<f64>() / sq.len() as f64).sqrt())
            } else {
                None
            }
        } else {
            None
        };

        if let Some(dn) = delta_network_rms {
            let dd = delta_driver_rms.unwrap_or(0.0);
            if dn > 1.2 && dn > dd * 1.5 {
                suspected_network_fault = true;
            }
        }

        let tol = pair_tolerance_for_band(&project, b.range_hz);
        let exceeds = rms_d > tol;
        if exceeds {
            detected_pair_problems.push(DetectedProblem {
                side: ProblemSide::Pair,
                kind: ProblemKind::PairMismatch,
                crossover: None,
                band: Some(b.id.clone()),
                range_hz: b.range_hz,
                title: format!(
                    "Informational L/R difference in {} ({}): {:.2} dB RMS (deferred to X12 FIR)",
                    b.id, b.name, rms_d
                ),
                severity: if rms_d > 3.0 {
                    ProblemSeverity::Medium
                } else {
                    ProblemSeverity::Low
                },
                value: round2(rms_d),
                initial_status: ProblemStatus::DeferredToFir,
            });
        }

        band_reports.push(PairBandAnalysis {
            id: b.id.clone(),
            name: b.name.clone(),
            range_hz: b.range_hz,
            delta_total_mean_db: round2(mean_d),
            delta_total_rms_db: round2(rms_d),
            delta_driver_rms_db: delta_driver_rms.map(round2),
            delta_network_rms_db: delta_network_rms.map(round2),
            tolerance_db: tol,
            exceeds_info_tolerance: exceeds,
            fir_correction_est_db: round2(peak_abs),
        });

        comp_bands.push(BandDelta {
            id: b.id.clone(),
            metric: "pair_diff_rms_db".to_string(),
            a: 0.0,
            b: round2(rms_d),
            delta: round2(rms_d),
            threshold: tol,
            significant: exceeds,
            better: !exceeds,
        });
    }

    let fir_friendly = !suspected_network_fault && max_correction <= 3.0;
    let summary = if suspected_network_fault {
        format!(
            "Informational L/R pair check ({left_state_id} vs {right_state_id}, offset {broadband_offset:+.2} dB): suspected passive network fault (Δnetwork dominates); inspect parts before X12 FIR matching."
        )
    } else if fir_friendly {
        format!(
            "Informational L/R pair check ({left_state_id} vs {right_state_id}, offset {broadband_offset:+.2} dB): max residual {max_correction:.2} dB <= 3.0 dB; FIR-friendly for X12 handoff."
        )
    } else {
        format!(
            "Informational L/R pair check ({left_state_id} vs {right_state_id}, offset {broadband_offset:+.2} dB): max residual {max_correction:.2} dB (> 3.0 dB FIR cap)."
        )
    };

    // Update informational `side: pair` problems (never touches left/right speaker problems!)
    let _ = reconcile_detected_problems(
        store,
        ProblemSide::Pair,
        None,
        &format!("{}+{}", ml.id, mr.id),
        &detected_pair_problems,
        &[ProblemKind::PairMismatch],
        actor,
    )?;

    // Persist as `comparisons/Cxxxx.yaml` with `type: pair`
    let _lock = ProjectLock::acquire(store.root())?;
    let cid = store.allocate_id_unlocked("comparisons", 'C', 4)?;
    let comp = XoComparison {
        schema: XO_COMPARISON_SCHEMA.to_string(),
        id: cid.clone(),
        comparison_type: ComparisonType::Pair,
        side: None,
        a: ComparisonEndpoint {
            measurement: ml.id.clone(),
            state: Some(left_state_id.clone()),
            digest_version: Some(dl.analyzer.digest_version),
            config_sha: Some(dl.analyzer.config_sha.clone()),
        },
        b: ComparisonEndpoint {
            measurement: mr.id.clone(),
            state: Some(right_state_id.clone()),
            digest_version: Some(dr.analyzer.digest_version),
            config_sha: Some(dr.analyzer.config_sha.clone()),
        },
        kind,
        position: position.to_string(),
        rationale: Some("Informational L/R pair match (D12)".to_string()),
        state_diff: None,
        normalization: None,
        session_check: None,
        verdict: VerdictKind::NoSignificantChange, // informational only (D12)
        confidence: ConfidenceLevel::High,
        reasons: vec!["informational pair analysis only; does not affect crossover verdicts (D12)".to_string()],
        summary: summary.clone(),
        bands: comp_bands,
        hypothesis_check: Vec::new(),
        anomalies: Vec::new(),
        problems: ProblemsDelta::default(),
    };
    let yaml = serde_yaml::to_string(&comp)
        .map_err(|e| format!("serialize pair comparison {cid}: {e}"))?;
    atomic_write_str(&store.root().join("comparisons").join(format!("{cid}.yaml")), &yaml)?;
    store.append_journal_unlocked(&JournalEvent::new(
        "pair_comparison_created",
        actor,
        None,
        Some(cid.clone()),
        format!("{cid}: L({left_state_id}) vs R({right_state_id}) fir_friendly={fir_friendly}"),
    ))?;
    drop(_lock);

    let commit = auto_commit_project(
        store.root(),
        store.slug(),
        &format!("{cid} pair match ({left_state_id} vs {right_state_id})"),
        actor,
    );
    let warnings = commit.warning.clone().into_iter().collect();

    Ok(StoreMutation {
        value: PairMatchReport {
            comparison_id: cid,
            left_state: left_state_id,
            right_state: right_state_id,
            left_measurement: ml.id,
            right_measurement: mr.id,
            kind,
            position: position.to_string(),
            broadband_level_offset_db: round2(broadband_offset),
            circuit_asymmetry,
            bands: band_reports,
            fir_friendly,
            suspected_network_fault,
            summary,
        },
        commit,
        warnings,
    })
}

fn pair_tolerance_for_band(project: &crate::xover::schema::XoProject, range_hz: [f64; 2]) -> f64 {
    if let Some(pm) = &project.goals.pair_match {
        for (k, &v) in &pm.tolerance_db {
            if let Some((a, b)) = k.split_once('-')
                && let (Ok(lo), Ok(hi)) = (a.trim().parse::<f64>(), b.trim().parse::<f64>())
                && lo < range_hz[1]
                && hi > range_hz[0]
            {
                return v;
            }
        }
    }
    if range_hz[0] >= 5000.0 { 1.0 } else { 0.5 }
}

fn round2(v: f64) -> f64 {
    if !v.is_finite() {
        0.0
    } else {
        (v * 100.0).round() / 100.0
    }
}
