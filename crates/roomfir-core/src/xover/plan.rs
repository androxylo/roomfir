// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Deterministic measurement planner (`xo_measurement_plan`), heuristic next-step advisor
//! (`xo_suggest_next`), and project status overview (`xo_project_status`) (§9.1).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::xover::digest::{DigestStaleness, digest_staleness};
use crate::xover::ingest::list_measurements;
use crate::xover::is_tweeter_way;
use crate::xover::problems::load_problems_ledger;
use crate::xover::repo::RootSource;
use crate::xover::schema::{
    ChangeOp, MeasurementKind, Polarity, ProblemKind, ProblemSeverity, ProblemSide, ProblemStatus,
    Side, XoComparison, XoProject, XoState,
};
use crate::xover::store::XoProjectStore;

/// One actionable step in a bench measurement plan (§9.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeasurementPlanItem {
    pub priority: u8,
    pub side: Side,
    pub kind: MeasurementKind,
    pub active_ways: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crossover: Option<String>,
    pub position: String,
    pub completed: bool,
    pub reason: String,
    pub wiring_instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safety_note: Option<String>,
}

/// Deterministic measurement plan for a side's active state (§9.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeasurementPlan {
    pub side: Side,
    pub state_id: String,
    pub position: String,
    pub missing_count: usize,
    pub items: Vec<MeasurementPlanItem>,
    pub summary: String,
}

/// One heuristic recommendation returned by `xo_suggest_next` (§9.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextStepItem {
    pub rank: usize,
    pub category: String,
    pub title: String,
    pub rationale: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem_id: Option<String>,
    pub suggested_action: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextStepSuggestions {
    pub side: Side,
    pub state_id: String,
    pub suggestions: Vec<NextStepItem>,
    pub summary: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenProblemCounts {
    pub high: usize,
    pub medium: usize,
    pub low: usize,
    pub pair_info: usize,
}

/// Compact project status overview (`xo_project_status`, §9.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectStatusReport {
    pub project_name: String,
    pub slug: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_source: Option<RootSource>,
    pub active_state: BTreeMap<Side, Option<String>>,
    pub champion_state: BTreeMap<Side, Option<String>>,
    pub state_count: usize,
    pub measurement_count: usize,
    pub stale_digest_count: usize,
    pub open_problems: BTreeMap<String, OpenProblemCounts>,
    pub missing_measurements: BTreeMap<Side, usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub latest_verdicts: Vec<String>,
    pub summary: String,
}

/// Build the deterministic measurement plan for `(side, state_id, position)` (§9.1 rules).
pub fn build_measurement_plan(
    store: &XoProjectStore,
    side: Side,
    state_id_override: Option<&str>,
    position_override: Option<&str>,
) -> Result<MeasurementPlan, String> {
    let project = store.load_project()?;
    let state_id = state_id_override
        .map(String::from)
        .or_else(|| project.active_state.get(&side).cloned().flatten())
        .ok_or_else(|| format!("no active state on side '{}'", side.as_str()))?;
    let state = store.load_state(&state_id)?;
    if let Some(st_side) = state.side
        && st_side != side
    {
        return Err(format!(
            "side conflict: state '{}' belongs to side '{}', not '{}'",
            state.id,
            st_side.as_str(),
            side.as_str()
        ));
    }
    let position = position_override
        .map(String::from)
        .or_else(|| project.measurement.default_position.clone())
        .or_else(|| project.measurement.positions.keys().next().cloned())
        .unwrap_or_else(|| "P1".to_string());

    let all = list_measurements(store)?;
    let has_meas =
        |kind: MeasurementKind, ways: &[String], xo: Option<&str>, require_state: bool| -> bool {
            all.iter().any(|m| {
                m.side == side
                    && m.position == position
                    && m.kind == kind
                    && (!require_state || m.state.as_deref() == Some(state_id.as_str()))
                    && (xo.is_none() || m.crossover.as_deref() == xo)
                    && ways.iter().all(|w| m.active_ways.contains(w))
                    && m.active_ways.len() == ways.len()
            })
        };

    let changed_ways = affected_ways(&state, &project);
    let mut items = Vec::new();

    // 1. Session naked control sweeps (D4)
    for w in &changed_ways {
        let ways = vec![w.clone()];
        let done = has_meas(MeasurementKind::DriverNaked, &ways, None, false);
        let is_tw = is_tweeter_way(&project, w);
        items.push(MeasurementPlanItem {
            priority: 1,
            side,
            kind: MeasurementKind::DriverNaked,
            active_ways: ways,
            crossover: None,
            position: position.clone(),
            completed: done,
            reason: format!("Session control & de-embedding anchor for {w} (D4)"),
            wiring_instructions: format!(
                "Side {}: wire {w} directly to amplifier (no crossover network); other drivers disconnected.",
                side.as_str()
            ),
            safety_note: if is_tw {
                Some("D11 HARD FLOOR: start tweeter-only sweep at >= 800 Hz (no override).".to_string())
            } else {
                None
            },
        });
    }

    // 2. Solo measurement for each changed way
    for w in &changed_ways {
        let ways = vec![w.clone()];
        let pol = state
            .ways
            .get(w)
            .map(|ws| ws.polarity)
            .unwrap_or(Polarity::Normal);
        let others: Vec<String> = project
            .speaker
            .ways
            .iter()
            .filter(|x| *x != w)
            .cloned()
            .collect();
        let is_tw = is_tweeter_way(&project, w);
        items.push(MeasurementPlanItem {
            priority: 2,
            side,
            kind: MeasurementKind::DriverSolo,
            active_ways: ways.clone(),
            crossover: None,
            position: position.clone(),
            completed: has_meas(MeasurementKind::DriverSolo, &ways, None, true),
            reason: format!("Measure acoustic slope and level of {w} through {state_id}"),
            wiring_instructions: format!(
                "Side {}: disconnect {} at binding posts; {w} connected through network, polarity as soldered ({:?}).",
                side.as_str(),
                if others.is_empty() { "other ways".to_string() } else { others.join(", ") },
                pol
            ),
            safety_note: if is_tw {
                Some("D11 HARD FLOOR: start tweeter-only sweep at >= 800 Hz.".to_string())
            } else {
                None
            },
        });
    }

    // 3. Mandatory design sum (`summed`) for active state (D1 phase evidence)
    let all_ways = project.speaker.ways.clone();
    items.push(MeasurementPlanItem {
        priority: 3,
        side,
        kind: MeasurementKind::Summed,
        active_ways: all_ways.clone(),
        crossover: None,
        position: position.clone(),
        completed: has_meas(MeasurementKind::Summed, &all_ways, None, true),
        reason: format!(
            "Full speaker summed response for {state_id} (required for verdict & timing fit, D1)"
        ),
        wiring_instructions: format!(
            "Side {}: connect all ways ({}) through network with polarities as soldered.",
            side.as_str(),
            all_ways.join(", ")
        ),
        safety_note: None,
    });

    // 4. Mandatory `null_reverse` for every crossover touching a changed way (D1 phase evidence)
    for xo in &project.crossovers {
        if !changed_ways.contains(&xo.between[0]) && !changed_ways.contains(&xo.between[1]) {
            continue;
        }
        let pair_ways = vec![xo.between[0].clone(), xo.between[1].clone()];
        let flip_way = &xo.between[1];
        let base_pol = state
            .ways
            .get(flip_way)
            .map(|w| w.polarity)
            .unwrap_or(Polarity::Normal);
        let flipped_pol = base_pol.xor(Polarity::Inverted);
        let third_note = if project.speaker.ways.len() == 3 {
            let third: Vec<&String> = project
                .speaker
                .ways
                .iter()
                .filter(|w| !pair_ways.contains(w))
                .collect();
            format!(
                " Disconnect {}.",
                third.into_iter().cloned().collect::<Vec<_>>().join(", ")
            )
        } else {
            String::new()
        };

        items.push(MeasurementPlanItem {
            priority: 4,
            side,
            kind: MeasurementKind::NullReverse,
            active_ways: pair_ways.clone(),
            crossover: Some(xo.id.clone()),
            position: position.clone(),
            completed: has_meas(MeasurementKind::NullReverse, &pair_ways, Some(&xo.id), true),
            reason: format!("Reverse-polarity null test for {} ({:.0} Hz) — primary phase evidence (D1)", xo.id, xo.target_hz),
            wiring_instructions: format!(
                "Side {}: swap {flip_way} wires at the driver ({:?} -> {:?}) for this measurement only; keep {} as soldered.{third_note}",
                side.as_str(),
                base_pol,
                flipped_pol,
                xo.between[0]
            ),
            safety_note: None,
        });
    }

    // 5. Repeatability sweep if position has no repeatability baseline yet (§7.3)
    let has_rep = project
        .measurement
        .repeatability
        .get(&side)
        .and_then(|m| m.get(&position))
        .map(|r| r.static_sigma_db.is_some() || r.repositioned_sigma_db.is_some())
        .unwrap_or(false);
    if !has_rep {
        let has_repeat_meas = all
            .iter()
            .any(|m| m.side == side && m.position == position && m.repeat_of.is_some());
        items.push(MeasurementPlanItem {
            priority: 5,
            side,
            kind: MeasurementKind::Summed,
            active_ways: all_ways.clone(),
            crossover: None,
            position: position.clone(),
            completed: has_repeat_meas,
            reason: format!("Establish repeatability baseline at {position} (raises verdict confidence to High, §7.3)"),
            wiring_instructions: format!(
                "Side {}: run a second identical summed sweep at {position} (tag repeat_of previous summed measurement).",
                side.as_str()
            ),
            safety_note: None,
        });
    }

    // 6. Distortion run if a part swap touched an inductor or tweeter-path capacitor (§9.1)
    if let Some(ch) = &state.change {
        let needs_dist = ch.ops.iter().any(|op| match op {
            ChangeOp::ReplacePart { target, part } => {
                part.l.is_some()
                    || (part.c.is_some() && target.to_ascii_lowercase().contains("tweet"))
            }
            _ => false,
        });
        if needs_dist {
            items.push(MeasurementPlanItem {
                priority: 6,
                side,
                kind: MeasurementKind::Distortion,
                active_ways: all_ways,
                crossover: None,
                position: position.clone(),
                completed: has_meas(MeasurementKind::Distortion, &project.speaker.ways, None, true),
                reason: "Check harmonic distortion after inductor/tweeter-capacitor part swap (§9.1)".to_string(),
                wiring_instructions: format!(
                    "Side {}: run elevated-drive distortion sweep at {position} with all ways connected.",
                    side.as_str()
                ),
                safety_note: None,
            });
        }
    }

    // 7. X10 (§8.2): Information-ranked naked_probe suggestion when impedance estimate is
    //    under-constrained for a changed way
    for w in &changed_ways {
        if let Ok(Some(est)) = crate::xover::impedance_fit::load_impedance_estimate(store, side, w)
            && !est.unconstrained_bands.is_empty()
            && let Some(top_probe) = est.probe_suggestions.first()
        {
            let ways = vec![w.clone()];
            let is_tw = is_tweeter_way(&project, w);
            items.push(MeasurementPlanItem {
                priority: 7,
                side,
                kind: MeasurementKind::NakedProbe,
                active_ways: ways.clone(),
                crossover: None,
                position: position.clone(),
                completed: has_meas(MeasurementKind::NakedProbe, &ways, None, false),
                reason: format!(
                    "Impedance unconstrained in {} band(s); {} reduces variance by ~{:.0}% (§8.2)",
                    est.unconstrained_bands.len(),
                    top_probe.rationale,
                    top_probe.expected_uncertainty_reduction_pct
                ),
                wiring_instructions: format!(
                    "Side {}: wire {w} directly through series probe resistor {} (measure exact R with DMM/LCR); disconnect other ways.",
                    side.as_str(),
                    top_probe.probe_label
                ),
                safety_note: if is_tw {
                    Some("D11 HARD FLOOR: start tweeter-only sweep at >= 800 Hz.".to_string())
                } else {
                    None
                },
            });
        }
    }

    let missing_count = items.iter().filter(|i| !i.completed).count();
    let summary = format!(
        "Plan for {} {state_id} at {position}: {missing_count}/{} measurement(s) remaining.",
        side.as_str(),
        items.len()
    );

    Ok(MeasurementPlan {
        side,
        state_id,
        position,
        missing_count,
        items,
        summary,
    })
}

/// Heuristic v1 next-step suggestions: missing data -> stale digests -> top open problems ->
/// left-to-right mirroring (never lets informational `pair_mismatch` override same-side work, D12).
pub fn suggest_next_steps(
    store: &XoProjectStore,
    side: Side,
) -> Result<NextStepSuggestions, String> {
    let project = store.load_project()?;
    let state_id = project
        .active_state
        .get(&side)
        .cloned()
        .flatten()
        .ok_or_else(|| format!("no active state on side '{}'", side.as_str()))?;

    let mut suggestions = Vec::new();
    let mut rank = 1usize;

    // 1. Missing measurements for active state
    let plan = build_measurement_plan(store, side, Some(&state_id), None)?;
    if plan.missing_count > 0 {
        let next_missing: Vec<String> = plan
            .items
            .iter()
            .filter(|i| !i.completed)
            .take(3)
            .map(|i| format!("{:?}({:?})", i.kind, i.active_ways))
            .collect();
        suggestions.push(NextStepItem {
            rank,
            category: "measure".to_string(),
            title: format!(
                "Complete {} missing measurement(s) for {state_id}",
                plan.missing_count
            ),
            rationale: "Measure the current soldered circuit before making further edits."
                .to_string(),
            problem_id: None,
            suggested_action: format!("Capture/import: {}", next_missing.join(", ")),
        });
        rank += 1;
    }

    // 2. Top open non-informational problems on this side (D12: ignore PairMismatch)
    let ledger = load_problems_ledger(store)?;
    let target_side = ProblemSide::from(side);
    let mut open_probs: Vec<_> = ledger
        .problems
        .iter()
        .filter(|p| {
            p.side == target_side
                && !p.kind.is_informational_or_quality()
                && matches!(
                    p.status,
                    ProblemStatus::Open | ProblemStatus::Improving | ProblemStatus::Regressed
                )
        })
        .collect();
    open_probs.sort_by(|a, b| b.severity.cmp(&a.severity));

    for prob in open_probs.into_iter().take(3) {
        let lever = match prob.kind {
            ProblemKind::ShallowNull => {
                "Test tweeter polarity flip or adjust high-pass/low-pass corner values to align phase at crossover."
            }
            ProblemKind::Shelf => {
                "Adjust tweeter L-pad / series resistor by ~0.5-1.0 dB (single `set_value` op) to flatten the shelf."
            }
            ProblemKind::Peak => {
                "Add or retune a `notch` block (`series_shunt` trap) targeting the peak frequency."
            }
            ProblemKind::Dip => {
                "Check crossover phase alignment and polarity; avoid adding passive boost into acoustic cancellations."
            }
            ProblemKind::XoOffset => {
                "Scale filter L/C values proportionally to shift the acoustic crossover back toward target_hz."
            }
            ProblemKind::SlopeAsymmetry => {
                "Inspect solo stopband slopes and consider adding/removing a filter stage or Zobel/impedance_comp."
            }
            ProblemKind::DistortionBand | ProblemKind::DistortionLowXo => {
                "Raise tweeter high-pass frequency or increase filter order to reduce excursion below xo."
            }
            _ => "Investigate with one isolated state op and verify via xo_iteration_verdict.",
        };
        suggestions.push(NextStepItem {
            rank,
            category: "iterate".to_string(),
            title: format!("Address {} ({:?}): {}", prob.id, prob.severity, prob.title),
            rationale: format!(
                "Open {:?} problem in {:.0}-{:.0} Hz.",
                prob.kind, prob.range_hz[0], prob.range_hz[1]
            ),
            problem_id: Some(prob.id.clone()),
            suggested_action: lever.to_string(),
        });
        rank += 1;
    }

    // 3. If left has a champion and right does not yet, suggest xo_state_mirror + informational pair match
    let left_champ = project
        .champion_state
        .get(&Side::Left)
        .and_then(|o| o.as_deref());
    let right_champ = project
        .champion_state
        .get(&Side::Right)
        .and_then(|o| o.as_deref());
    if left_champ.is_some() && right_champ.is_none() {
        suggestions.push(NextStepItem {
            rank,
            category: "mirror".to_string(),
            title: format!("Mirror champion {} to right speaker", left_champ.unwrap()),
            rationale: "Left speaker has a champion state; mirror its circuit to right preserving right-side LCR values (§5.7).".to_string(),
            problem_id: None,
            suggested_action: format!(
                "Run xo_state_mirror(from={}, to_side=right), measure right plan, then run informational xo_pair_match.",
                left_champ.unwrap()
            ),
        });
    } else if left_champ.is_some() && right_champ.is_some() && suggestions.is_empty() {
        suggestions.push(NextStepItem {
            rank,
            category: "fir_handoff".to_string(),
            title: "Both sides have champions — ready for X12 L/R FIR matching".to_string(),
            rationale: "No blocking same-side problems remain (D12).".to_string(),
            problem_id: None,
            suggested_action: "Run xo_pair_match to verify FIR-friendliness, then design final L/R matching FIR filters.".to_string(),
        });
    }

    let summary = if let Some(first) = suggestions.first() {
        format!(
            "Next for {} ({state_id}): {} — {}",
            side.as_str(),
            first.title,
            first.suggested_action
        )
    } else {
        format!(
            "No pending measurements or open problems on {} ({state_id}); ready to promote champion.",
            side.as_str()
        )
    };

    Ok(NextStepSuggestions {
        side,
        state_id,
        suggestions,
        summary,
    })
}

/// Build the compact project status report (`xo_project_status`, §9.1).
pub fn project_status(
    store: &XoProjectStore,
    root_source: Option<RootSource>,
) -> Result<ProjectStatusReport, String> {
    let project = store.load_project()?;
    let states = store.load_all_states()?;
    let measurements = list_measurements(store)?;
    let mut stale_digest_count = 0usize;
    for m in &measurements {
        if digest_staleness(store, &m.id).unwrap_or(DigestStaleness::Missing)
            != DigestStaleness::Fresh
        {
            stale_digest_count += 1;
        }
    }

    let ledger = load_problems_ledger(store)?;
    let mut open_problems: BTreeMap<String, OpenProblemCounts> = BTreeMap::new();
    for key in ["left", "right", "pair"] {
        open_problems.insert(key.to_string(), OpenProblemCounts::default());
    }
    for p in &ledger.problems {
        if matches!(
            p.status,
            ProblemStatus::Resolved | ProblemStatus::Accepted | ProblemStatus::Wontfix
        ) {
            continue;
        }
        let key = match p.side {
            ProblemSide::Left => "left",
            ProblemSide::Right => "right",
            ProblemSide::Pair => "pair",
        };
        let entry = open_problems.entry(key.to_string()).or_default();
        if p.kind == ProblemKind::PairMismatch {
            entry.pair_info += 1;
        } else {
            match p.severity {
                ProblemSeverity::High => entry.high += 1,
                ProblemSeverity::Medium => entry.medium += 1,
                ProblemSeverity::Low => entry.low += 1,
            }
        }
    }

    let mut missing_measurements = BTreeMap::new();
    for side in [Side::Left, Side::Right] {
        if let Ok(plan) = build_measurement_plan(store, side, None, None) {
            missing_measurements.insert(side, plan.missing_count);
        }
    }

    // Latest comparison verdicts (up to 5 most recent)
    let mut latest_verdicts = Vec::new();
    let comp_dir = store.root().join("comparisons");
    if comp_dir.is_dir() {
        let mut files: Vec<_> = std::fs::read_dir(&comp_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("yaml"))
            .collect();
        files.sort();
        for p in files.into_iter().rev().take(5) {
            if let Ok(txt) = std::fs::read_to_string(&p)
                && let Ok(c) = serde_yaml::from_str::<XoComparison>(&txt)
            {
                latest_verdicts.push(format!("{}: {:?}", c.id, c.verdict));
            }
        }
    }

    fn fmt_opt(o: Option<&str>) -> &str {
        o.unwrap_or("none")
    }
    let summary = format!(
        "Project '{}' ({} states, {} measurements, {} stale digests); active L={} R={}; champion L={} R={}.",
        project.name,
        states.len(),
        measurements.len(),
        stale_digest_count,
        fmt_opt(
            project
                .active_state
                .get(&Side::Left)
                .and_then(|o| o.as_deref())
        ),
        fmt_opt(
            project
                .active_state
                .get(&Side::Right)
                .and_then(|o| o.as_deref())
        ),
        fmt_opt(
            project
                .champion_state
                .get(&Side::Left)
                .and_then(|o| o.as_deref())
        ),
        fmt_opt(
            project
                .champion_state
                .get(&Side::Right)
                .and_then(|o| o.as_deref())
        ),
    );

    Ok(ProjectStatusReport {
        project_name: project.name,
        slug: store.slug().to_string(),
        root_source,
        active_state: project.active_state,
        champion_state: project.champion_state,
        state_count: states.len(),
        measurement_count: measurements.len(),
        stale_digest_count,
        open_problems,
        missing_measurements,
        latest_verdicts,
        summary,
    })
}

fn affected_ways(state: &XoState, project: &XoProject) -> BTreeSet<String> {
    let mut ways = BTreeSet::new();
    if let Some(ch) = &state.change {
        for op in &ch.ops {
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
            if let Some(id) = w
                && (state.ways.contains_key(&id) || project.speaker.ways.contains(&id))
            {
                ways.insert(id);
            }
        }
    }
    if ways.is_empty() {
        for w in &project.speaker.ways {
            ways.insert(w.clone());
        }
    }
    ways
}
