// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Interactive Acoustic-Panel Placement Experiment Loop (Issue #8, Workstream E).
//!
//! Closes the loop on Outcome-B treatment advice: given a physical acoustic panel, generates a
//! small ranked candidate set of placement spots (mirror points + modal antinodes), budgets exact
//! sweep passes per candidate, ingests measured before-vs-after IRs per candidate, and empirically
//! ranks placements by measured reflection attenuation, modal decay reduction, and band smoothness.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::analysis::LogFreqGrid;
use crate::analysis::decay::{DecayConfig, analyze_decay};
use crate::analysis::fdw::{FdwConfig, compute_fdw_spectrum};
use crate::analysis::find_direct_arrival;
use crate::analysis::reflections::{
    analyze_reflections, compare_etc_to_geometry, predict_shoebox_reflections,
};
use crate::config::RoomGeometryConfig;
use crate::measure::plan::{MeasurementPlan, MeasurementPlanGoal, build_measurement_plan};
use crate::report::advisor::{RoomAdvice, TreatmentKind};

/// One candidate physical location for testing an available acoustic panel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PanelCandidate {
    pub candidate_id: String,
    pub kind: TreatmentKind,
    pub surface: String,
    #[serde(with = "crate::report::json_f64::arr3")]
    pub location_m: [f64; 3],
    pub location_description: String,
    #[serde(with = "crate::report::json_f64")]
    pub target_freq_hz: f64,
    #[serde(with = "crate::report::json_f64")]
    pub predicted_improvement_db: f64,
    pub rationale: String,
}

/// Empirically measured improvement metrics for one panel placement relative to baseline (no panel).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PanelCandidateMetrics {
    /// Change in matched reflection level on `candidate.surface` (`candidate - baseline` dB; negative = quieter = better).
    #[serde(with = "crate::report::json_f64")]
    pub reflection_delta_db: f64,
    /// Change in CSD modal decay excess near `target_freq_hz` (`candidate - baseline` dB; negative = faster decay = better).
    #[serde(with = "crate::report::json_f64")]
    pub modal_decay_delta_db: f64,
    /// Change in spatial variance across measured positions (dB; negative = more uniform = better).
    #[serde(with = "crate::report::json_f64")]
    pub spatial_variance_delta_db: f64,
    /// Change in local magnitude ripple RMS around `target_freq_hz` (dB; negative = smoother = better).
    #[serde(with = "crate::report::json_f64")]
    pub target_band_rms_delta_db: f64,
    /// Higher-is-better composite empirical improvement score (0.0 = no change, > 0 = confirmed improvement).
    #[serde(with = "crate::report::json_f64")]
    pub composite_improvement_score: f64,
}

/// Recorded empirical trial result for one candidate panel spot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PanelCandidateResult {
    pub candidate: PanelCandidate,
    pub measured_positions: usize,
    pub metrics: PanelCandidateMetrics,
    /// True because metrics were measured acoustically (closing the prediction loop!).
    pub verified: bool,
    /// Empirical rank (`1` = best measured spot so far).
    pub rank: usize,
}

/// Archived summary of a completed earlier greedy panel-experiment round.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletedPanelRound {
    pub panel_round: usize,
    pub experiment_id: String,
    pub winner_candidate_id: Option<String>,
    pub results: Vec<PanelCandidateResult>,
}

/// Persistent state of a greedy, human-paced multi-round acoustic-panel placement experiment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PanelExperiment {
    pub experiment_id: String,
    /// 1-based greedy round (Round 1 places panel #1; Round 2 keeps panel #1 fixed and tests panel #2).
    pub panel_round: usize,
    #[serde(with = "crate::report::json_f64::arr3")]
    pub room_dims_m: [f64; 3],
    /// Exact playback pass budget per candidate (`2` capture sweeps or `6` verify passes per position).
    pub pass_budget_per_candidate: usize,
    pub total_budgeted_passes: usize,
    pub candidates: Vec<PanelCandidate>,
    pub measurement_plan_per_candidate: MeasurementPlan,
    pub results: Vec<PanelCandidateResult>,
    pub winner_candidate_id: Option<String>,
    /// Panels already permanently placed in earlier greedy rounds (excluded from new candidate spots).
    #[serde(default)]
    pub placed_panels: Vec<PanelCandidate>,
    /// Completed earlier greedy rounds preserved across sequential `--round N` transitions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub completed_rounds: Vec<CompletedPanelRound>,
    pub protocol_guidance: String,
}

/// Generate a focused, human-paced [`PanelExperiment`] plan from [`RoomAdvice`] (greedy round).
///
/// Keeps candidate count small (`max_candidates`, default `4`, clamped to `1..=6`), excludes spots
/// within `0.40 m` of already-`placed_panels`, and budgets exact sweep pass counts up front.
pub fn plan_panel_experiment(
    geom: &RoomGeometryConfig,
    advice: &RoomAdvice,
    panel_round: usize,
    max_candidates: usize,
    placed_panels: &[PanelCandidate],
) -> Result<PanelExperiment, String> {
    geom.validate()?;
    let cap = max_candidates.clamp(1, 6);
    let round = panel_round.max(1);

    let mut candidates = Vec::new();
    for (idx, t) in advice.treatment_suggestions.iter().enumerate() {
        let occupied = placed_panels.iter().any(|p| {
            let dx = p.location_m[0] - t.location_m[0];
            let dy = p.location_m[1] - t.location_m[1];
            let dz = p.location_m[2] - t.location_m[2];
            (dx * dx + dy * dy + dz * dz).sqrt() < 0.40
        });
        if occupied {
            continue;
        }
        candidates.push(PanelCandidate {
            candidate_id: format!("r{round}_c{}_{}", candidates.len() + 1, t.surface),
            kind: t.kind,
            surface: t.surface.clone(),
            location_m: t.location_m,
            location_description: t.location_description.clone(),
            target_freq_hz: t.freq_hz,
            predicted_improvement_db: t.expected_improvement_db,
            rationale: if t.rationale.is_empty() {
                format!("Candidate #{} from treatment advisor.", idx + 1)
            } else {
                t.rationale.clone()
            },
        });
        if candidates.len() >= cap {
            break;
        }
    }

    if candidates.is_empty() {
        return Err(
            "no unoccupied candidate panel locations available (all advised spots already placed)"
                .to_string(),
        );
    }

    // Choose a short, focused 2-position verification plan per candidate to avoid campaign fatigue.
    let has_reflection = candidates
        .iter()
        .any(|c| c.kind == TreatmentKind::BroadbandAbsorber);
    let goal = if has_reflection {
        MeasurementPlanGoal::ReflectionCheck
    } else {
        MeasurementPlanGoal::ModalMapping
    };
    let measurement_plan_per_candidate = build_measurement_plan(Some(geom), goal, &[], &[])?;
    let pass_budget_per_candidate = measurement_plan_per_candidate.estimated_passes_capture;
    let total_budgeted_passes = pass_budget_per_candidate * (candidates.len() + 1);

    Ok(PanelExperiment {
        experiment_id: format!("panel_exp_round_{round}"),
        panel_round: round,
        room_dims_m: geom.dims_m,
        pass_budget_per_candidate,
        total_budgeted_passes,
        candidates,
        measurement_plan_per_candidate,
        results: Vec::new(),
        winner_candidate_id: None,
        placed_panels: placed_panels.to_vec(),
        completed_rounds: Vec::new(),
        protocol_guidance: format!(
            "Round {round} greedy panel experiment: (1) capture baseline with panel parked ({pass_budget_per_candidate} sweeps), \
             (2) place panel at each candidate spot and re-measure ({pass_budget_per_candidate} sweeps each; confirm playback every step, stop anytime), \
             (3) call panel_experiment_record to rank empirically and select the confirmed winner."
        ),
    })
}

/// Measure exact acoustic improvement between baseline L/R IRs (panel parked) and candidate L/R IRs
/// (panel placed at `candidate.location_m`).
#[allow(clippy::too_many_arguments)]
pub fn evaluate_panel_candidate_from_irs(
    baseline_l_ir: &[f64],
    baseline_r_ir: &[f64],
    candidate_l_ir: &[f64],
    candidate_r_ir: &[f64],
    sample_rate_hz: u32,
    geom: &RoomGeometryConfig,
    candidate: &PanelCandidate,
    spatial_variance_delta_db: f64,
) -> Result<PanelCandidateMetrics, String> {
    geom.validate()?;
    let grid = LogFreqGrid::standard_audio();
    let fdw_cfg = FdwConfig::default();
    let pred_refl = predict_shoebox_reflections(geom)?;

    let measure_side = |ir: &[f64],
                        preds: &[crate::analysis::reflections::PredictedReflection]|
     -> Result<(f64, f64, f64), String> {
        let arr = find_direct_arrival(ir, None)?;
        let etc = analyze_reflections(ir, sample_rate_hz)?;
        let matches = compare_etc_to_geometry(&etc, preds, 2.0);
        // M2: Use the matched target surface level when present; when a wall/floor/ceiling panel
        // successfully absorbs its target reflection below ETC detection, fall back symmetrically
        // to a fixed detection floor (-45 dB) instead of jumping to a different untreated wall's
        // `etc.first_reflection_level_db`! Only fall back to `first_reflection_level_db` for
        // non-surface corner placements (e.g. `front_left_corner` bass traps) not in `matches`.
        const ETC_ABSORBED_FLOOR_DB: f64 = -45.0;
        let refl_db = match matches.iter().find(|m| m.surface == candidate.surface) {
            Some(m) => m.measured_level_db.unwrap_or(ETC_ABSORBED_FLOOR_DB),
            None => etc
                .first_reflection_level_db
                .unwrap_or(ETC_ABSORBED_FLOOR_DB),
        };

        let decay = analyze_decay(
            ir,
            sample_rate_hz,
            arr.peak_index,
            &grid,
            &DecayConfig::default(),
        )?;
        let f_tgt = candidate.target_freq_hz.clamp(25.0, 10_000.0);
        // Compare absolute late-window CSD residual energy (dB rel direct), NOT local-median excess,
        // so absorbing broadband reflections never artificially inflates relative excess!
        let decay_vals: Vec<f64> = grid
            .freqs_hz
            .iter()
            .zip(decay.residual_db.iter())
            .filter(|&(&f, _)| (f / f_tgt).log2().abs() <= 0.25)
            .map(|(_, &r)| r)
            .collect();
        let decay_res = if decay_vals.is_empty() {
            -60.0
        } else {
            decay_vals.iter().sum::<f64>() / (decay_vals.len() as f64)
        };

        let fdw = compute_fdw_spectrum(ir, sample_rate_hz, arr.peak_index, &grid, &fdw_cfg)?;
        let (band_lo, band_hi) = match candidate.kind {
            TreatmentKind::BroadbandAbsorber | TreatmentKind::Diffusor => {
                (f_tgt.max(120.0), 4_000.0_f64.max(f_tgt * 2.0))
            }
            TreatmentKind::BassTrap => (f_tgt * 2.0_f64.powf(-0.35), f_tgt * 2.0_f64.powf(0.35)),
        };
        let band_vals: Vec<f64> = grid
            .freqs_hz
            .iter()
            .zip(fdw.mag_db.iter())
            .filter(|&(&f, _)| f >= band_lo && f <= band_hi)
            .map(|(_, &v)| v)
            .collect();
        let band_rms = if band_vals.len() >= 2 {
            let mean = band_vals.iter().sum::<f64>() / (band_vals.len() as f64);
            (band_vals.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (band_vals.len() as f64))
                .sqrt()
        } else {
            0.0
        };
        Ok((refl_db, decay_res, band_rms))
    };

    let (bl_refl, bl_dec, bl_rms) = measure_side(baseline_l_ir, &pred_refl.left)?;
    let (br_refl, br_dec, br_rms) = measure_side(baseline_r_ir, &pred_refl.right)?;
    let (cl_refl, cl_dec, cl_rms) = measure_side(candidate_l_ir, &pred_refl.left)?;
    let (cr_refl, cr_dec, cr_rms) = measure_side(candidate_r_ir, &pred_refl.right)?;

    let reflection_delta_db = 0.5 * ((cl_refl - bl_refl) + (cr_refl - br_refl));
    let modal_decay_delta_db = 0.5 * ((cl_dec - bl_dec) + (cr_dec - br_dec));
    let target_band_rms_delta_db = 0.5 * ((cl_rms - bl_rms) + (cr_rms - br_rms));

    // Composite improvement score (positive = confirmed acoustic improvement):
    // weight reflection attenuation highest for BroadbandAbsorber, modal decay highest for BassTrap.
    let composite_improvement_score = match candidate.kind {
        TreatmentKind::BroadbandAbsorber | TreatmentKind::Diffusor => {
            -1.2 * reflection_delta_db
                - 0.6 * modal_decay_delta_db
                - 0.8 * target_band_rms_delta_db
                - 0.5 * spatial_variance_delta_db
        }
        TreatmentKind::BassTrap => {
            -1.3 * modal_decay_delta_db
                - 1.0 * target_band_rms_delta_db
                - 0.6 * spatial_variance_delta_db
                - 0.4 * reflection_delta_db
        }
    };

    Ok(PanelCandidateMetrics {
        reflection_delta_db,
        modal_decay_delta_db,
        spatial_variance_delta_db,
        target_band_rms_delta_db,
        composite_improvement_score,
    })
}

/// Record (or update) one empirically measured candidate result in `experiment`, re-rank all
/// measured candidates descending by `composite_improvement_score`, and update `winner_candidate_id`.
pub fn record_panel_candidate_result<'a>(
    experiment: &'a mut PanelExperiment,
    candidate_id: &str,
    metrics: PanelCandidateMetrics,
    measured_positions: usize,
) -> Result<&'a PanelCandidateResult, String> {
    let candidate = experiment
        .candidates
        .iter()
        .find(|c| c.candidate_id == candidate_id)
        .cloned()
        .ok_or_else(|| {
            format!(
                "unknown candidate_id '{candidate_id}' (expected one of: {})",
                experiment
                    .candidates
                    .iter()
                    .map(|c| c.candidate_id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;

    experiment
        .results
        .retain(|r| r.candidate.candidate_id != candidate_id);
    experiment.results.push(PanelCandidateResult {
        candidate,
        measured_positions: measured_positions.max(1),
        metrics,
        verified: true,
        rank: 0,
    });

    experiment.results.sort_by(|a, b| {
        b.metrics
            .composite_improvement_score
            .total_cmp(&a.metrics.composite_improvement_score)
            .then_with(|| a.candidate.candidate_id.cmp(&b.candidate.candidate_id))
    });
    for (i, r) in experiment.results.iter_mut().enumerate() {
        r.rank = i + 1;
    }
    experiment.winner_candidate_id = experiment
        .results
        .first()
        .filter(|r| r.metrics.composite_improvement_score > 0.0)
        .map(|r| r.candidate.candidate_id.clone());

    experiment
        .results
        .iter()
        .find(|r| r.candidate.candidate_id == candidate_id)
        .ok_or_else(|| "internal error locating recorded candidate result".to_string())
}

/// Persist [`PanelExperiment`] state atomically to JSON (tmp + fsync + rename) so an AI agent
/// can orchestrate across turns without risking torn or half-written state files.
pub fn save_panel_experiment(path: &Path, exp: &PanelExperiment) -> Result<(), String> {
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            fs::create_dir_all(p)
                .map_err(|e| format!("failed to create '{}': {e}", p.display()))?;
            p
        }
        _ => Path::new("."),
    };
    let json = serde_json::to_string_pretty(exp)
        .map_err(|e| format!("failed to serialize panel experiment: {e}"))?;
    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "panel_experiment.json".to_string());
    let tmp_name = format!(
        ".{fname}.{}.{:?}.tmp",
        std::process::id(),
        std::thread::current().id()
    )
    .replace(['(', ')', ' '], "_");
    let tmp_path = dir.join(tmp_name);
    {
        let mut f = fs::File::create(&tmp_path)
            .map_err(|e| format!("failed to create tmp '{}': {e}", tmp_path.display()))?;
        std::io::Write::write_all(&mut f, json.as_bytes())
            .map_err(|e| format!("failed to write tmp '{}': {e}", tmp_path.display()))?;
        f.sync_all()
            .map_err(|e| format!("failed to fsync tmp '{}': {e}", tmp_path.display()))?;
    }
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to atomically replace '{}': {e}",
            path.display()
        ));
    }
    Ok(())
}

/// Load a persisted [`PanelExperiment`] JSON state file.
pub fn load_panel_experiment(path: &Path) -> Result<PanelExperiment, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("failed to parse '{}': {e}", path.display()))
}
