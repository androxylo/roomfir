// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Validation engine for `roomfir.xo_project/1` and `roomfir.xo_state/1` (§4.8).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::f64::consts::PI;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::xover::blocks::expand_state;
use crate::xover::ops::{check_ops_consistency, count_acoustic_ops};
use crate::xover::schema::{
    BlockKind, BlockSpec, ImpedanceExpr, NetlistSpec, NetworkItem, PartSpec, ResistorRole,
    StateKind, TargetGoalKind, WayRole, WaySpec, XoProject, XoState,
};
use crate::xover::units::{QuantityKind, UnitError, UnitField};
use crate::xover::{
    XO_PROJECT_SCHEMA, XO_STATE_SCHEMA, has_explicit_tweeter_token, is_non_tweeter_name,
    is_tweeter_name, is_tweeter_way, is_way_explicitly_classified, project_has_positive_tweeter,
};

/// Severity of a validation finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationSeverity {
    Error,
    Warning,
}

/// One structured validation error or warning with a stable component/field path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationIssue {
    pub severity: ValidationSeverity,
    pub code: String,
    pub path: String,
    pub message: String,
}

/// Validation result separating hard errors (reject) from warnings (accept & report).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationReport {
    pub valid: bool,
    pub errors: Vec<ValidationIssue>,
    pub warnings: Vec<ValidationIssue>,
}

impl ValidationReport {
    fn new() -> Self {
        Self {
            valid: true,
            errors: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn error(&mut self, code: &str, path: impl Into<String>, message: impl Into<String>) {
        self.valid = false;
        self.errors.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            code: code.to_string(),
            path: path.into(),
            message: message.into(),
        });
    }

    fn warn(&mut self, code: &str, path: impl Into<String>, message: impl Into<String>) {
        self.warnings.push(ValidationIssue {
            severity: ValidationSeverity::Warning,
            code: code.to_string(),
            path: path.into(),
            message: message.into(),
        });
    }
}

/// Format validation issues as concise human-readable `code: message @ path` entries (A3-1, F2-16).
pub fn format_validation_issues(issues: &[ValidationIssue]) -> String {
    issues
        .iter()
        .map(|i| format!("{}: {} @ {}", i.code, i.message, i.path))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Validate a `project.yaml` document (`roomfir.xo_project/1`).
pub fn validate_project(project: &XoProject) -> ValidationReport {
    let mut r = ValidationReport::new();

    if project.schema != XO_PROJECT_SCHEMA {
        r.error(
            "unknown_schema",
            "schema",
            format!(
                "unsupported project schema '{}'; expected '{XO_PROJECT_SCHEMA}'",
                project.schema
            ),
        );
    }
    if project.name.trim().is_empty() {
        r.error("missing_name", "name", "project name must be non-empty");
    }
    if project.speaker.ways.is_empty() || project.speaker.ways.len() > 3 {
        r.error(
            "invalid_way_count",
            "speaker.ways",
            format!(
                "speaker must have 1 to 3 ways (D2), got {}",
                project.speaker.ways.len()
            ),
        );
    }

    let mut seen_ways = BTreeSet::new();
    for (idx, way) in project.speaker.ways.iter().enumerate() {
        if way.trim().is_empty() {
            r.error(
                "empty_way_id",
                format!("speaker.ways[{idx}]"),
                "way id must be non-empty",
            );
        } else if !seen_ways.insert(way.clone()) {
            r.error(
                "duplicate_way_id",
                format!("speaker.ways[{idx}]"),
                format!("duplicate way id '{way}'"),
            );
        }
        if !project.drivers.contains_key(way) {
            r.error(
                "missing_driver",
                format!("drivers.{way}"),
                format!("way '{way}' has no matching entry in drivers"),
            );
        }
    }

    for (drv_id, drv) in &project.drivers {
        if drv.model.trim().is_empty() {
            r.error(
                "empty_driver_model",
                format!("drivers.{drv_id}.model"),
                "driver model must be non-empty",
            );
        }
        if let Some(z) = drv.nominal_impedance_ohm
            && (!z.is_finite() || z <= 0.0)
        {
            r.error(
                "non_positive_value",
                format!("drivers.{drv_id}.nominal_impedance_ohm"),
                "nominal_impedance_ohm must be finite and > 0",
            );
        }
        if let Some(ds) = &drv.datasheet {
            for (field, val) in [
                ("re_ohm", ds.re_ohm),
                ("fs_hz", ds.fs_hz),
                ("qms", ds.qms),
                ("qes", ds.qes),
                ("qts", ds.qts),
            ] {
                if let Some(v) = val
                    && (!v.is_finite() || v <= 0.0)
                {
                    r.error(
                        "non_positive_value",
                        format!("drivers.{drv_id}.datasheet.{field}"),
                        format!("{field} must be finite and > 0"),
                    );
                }
            }
            if let Some(le) = ds.le_mh
                && (!le.is_finite() || le < 0.0)
            {
                r.error(
                    "invalid_value",
                    format!("drivers.{drv_id}.datasheet.le_mh"),
                    "le_mh must be finite and >= 0",
                );
            }
        }
        // E3-2: reject explicit role/name or role/fs contradictions that would disable D11.
        let way_lower = drv_id.to_ascii_lowercase();
        if let Some(role) = drv.role {
            if role != WayRole::Tweeter && has_explicit_tweeter_token(&way_lower) {
                r.error(
                    "role_name_contradiction",
                    format!("drivers.{drv_id}.role"),
                    format!(
                        "driver '{drv_id}' has role '{role:?}' contradicting explicit tweeter name '{drv_id}'; set role: tweeter or rename the way"
                    ),
                );
            } else if role != WayRole::Tweeter
                && role != WayRole::Midrange
                && drv
                    .datasheet
                    .as_ref()
                    .and_then(|ds| ds.fs_hz)
                    .is_some_and(|fs| fs > 400.0)
            {
                r.error(
                    "role_name_contradiction",
                    format!("drivers.{drv_id}.role"),
                    format!(
                        "driver '{drv_id}' has role '{role:?}' with tweeter-range datasheet fs > 400 Hz; set role: tweeter (or midrange)"
                    ),
                );
            } else if role == WayRole::Tweeter && is_non_tweeter_name(&way_lower) {
                r.error(
                    "role_name_contradiction",
                    format!("drivers.{drv_id}.role"),
                    format!(
                        "driver '{drv_id}' has role 'tweeter' contradicting non-tweeter name '{drv_id}'"
                    ),
                );
            } else if role != WayRole::Tweeter && is_tweeter_name(&way_lower) {
                // Allow physical transducer descriptors ("dome", "horn", "ribbon", "planar", "amt",
                // "esl") to be explicitly declared `role: midrange` in 3-way builds (A3-4), while
                // rejecting `woofer`/`fullrange` on any tweeter-like name and rejecting `midrange`
                // on strictly-HF tokens such as "hf", "high", "top", "tw", or "cd".
                let midrange_compatible_transducer = role == WayRole::Midrange
                    && (way_lower.contains("dome")
                        || way_lower.contains("horn")
                        || way_lower.contains("ribbon")
                        || way_lower.contains("planar")
                        || way_lower.contains("amt")
                        || way_lower.contains("esl"));
                if !midrange_compatible_transducer {
                    r.error(
                        "role_name_contradiction",
                        format!("drivers.{drv_id}.role"),
                        format!(
                            "driver '{drv_id}' has non-tweeter role '{role:?}' contradicting tweeter-like name '{drv_id}'; set role: tweeter or rename the way"
                        ),
                    );
                }
            }
        }
        for (side, unit) in &drv.units {
            if let Some(re) = unit.re_dmm_ohm
                && (!re.is_finite() || re <= 0.0)
            {
                r.error(
                    "non_positive_value",
                    format!("drivers.{drv_id}.units.{}.re_dmm_ohm", side.as_str()),
                    "re_dmm_ohm must be finite and > 0",
                );
            }
        }
    }

    // E3-1 / E3-2: multi-way projects must positively identify at least one tweeter way (or
    // explicitly classify ambiguous ways via drivers.<way>.role).
    if project.speaker.ways.len() >= 2 && !project_has_positive_tweeter(project) {
        let unclassified: Vec<&str> = project
            .speaker
            .ways
            .iter()
            .filter(|w| !is_way_explicitly_classified(project, w))
            .map(String::as_str)
            .collect();
        if !unclassified.is_empty() {
            r.error(
                "ambiguous_way_role",
                "drivers",
                format!(
                    "multi-way project has unclassified way(s) {:?} and no positively-identified tweeter; set drivers.<way>.role explicitly (or pass --roles to `xo init`) (D11)",
                    unclassified
                ),
            );
        } else {
            r.error(
                "missing_tweeter_way",
                "drivers",
                "multi-way project has no way classified as a tweeter; set drivers.<way>.role: tweeter on the HF way (D11)",
            );
        }
    }

    let mut xo_ids = BTreeSet::new();
    for (idx, xo) in project.crossovers.iter().enumerate() {
        let p = format!("crossovers[{idx}]");
        if xo.id.trim().is_empty() {
            r.error("missing_id", format!("{p}.id"), "crossover id is required");
        } else if !xo_ids.insert(xo.id.clone()) {
            r.error(
                "duplicate_crossover_id",
                format!("{p}.id"),
                format!("duplicate crossover id '{}'", xo.id),
            );
        }
        if xo.between[0] == xo.between[1] {
            r.error(
                "invalid_crossover_pair",
                format!("{p}.between"),
                "crossover between ways must be distinct",
            );
        }
        for (k, w) in xo.between.iter().enumerate() {
            if !seen_ways.contains(w) {
                r.error(
                    "unknown_way",
                    format!("{p}.between[{k}]"),
                    format!("crossover references unknown way '{w}'"),
                );
            }
        }
        if let (Some(i_lo), Some(i_hi)) = (
            project
                .speaker
                .ways
                .iter()
                .position(|w| w == &xo.between[0]),
            project
                .speaker
                .ways
                .iter()
                .position(|w| w == &xo.between[1]),
        ) && i_lo > i_hi
        {
            r.warn(
                "way_order_inverted",
                format!("{p}.between"),
                format!(
                    "crossover '{}' lists '{}' (index {i_lo}) below '{}' (index {i_hi}); order speaker.ways low->high or set drivers.<way>.role explicitly",
                    xo.id, xo.between[0], xo.between[1]
                ),
            );
        }
        let lo_role = project.drivers.get(&xo.between[0]).and_then(|d| d.role);
        let lo_lower = xo.between[0].to_ascii_lowercase();
        if lo_role == Some(WayRole::Tweeter)
            || (lo_role.is_none() && has_explicit_tweeter_token(&lo_lower))
        {
            r.error(
                "invalid_way_role_order",
                format!("{p}.between[0]"),
                format!(
                    "crossover '{}' has tweeter way '{}' on the low-frequency side",
                    xo.id, xo.between[0]
                ),
            );
        } else if lo_role.is_none() && is_tweeter_name(&lo_lower) {
            // A3-4: generic descriptors like "dome" or "horn" can be midranges in 3-way builds;
            // warn and ask for explicit `drivers.<way>.role` instead of hard-rejecting.
            r.warn(
                "ambiguous_way_role_order",
                format!("{p}.between[0]"),
                format!(
                    "crossover '{}' lists '{}' on the low-frequency side without an explicit role; set drivers.{}.role (e.g. 'midrange' or 'tweeter') explicitly",
                    xo.id, xo.between[0], xo.between[0]
                ),
            );
        }
        if !xo.target_hz.is_finite() || xo.target_hz <= 0.0 {
            r.error(
                "non_positive_value",
                format!("{p}.target_hz"),
                "target_hz must be finite and > 0",
            );
        }
        if !xo.tolerance_oct.is_finite() || xo.tolerance_oct <= 0.0 {
            r.error(
                "non_positive_value",
                format!("{p}.tolerance_oct"),
                "tolerance_oct must be finite and > 0",
            );
        }
        if !xo.min_null_depth_db.is_finite() || xo.min_null_depth_db <= 0.0 {
            r.error(
                "non_positive_value",
                format!("{p}.min_null_depth_db"),
                "min_null_depth_db must be finite and > 0",
            );
        }
    }

    if project.speaker.ways.len() >= 2 && project.crossovers.len() < project.speaker.ways.len() - 1
    {
        r.warn(
            "incomplete_crossover_coverage",
            "crossovers",
            format!(
                "{}-way speaker has only {} crossover point(s) defined (expected at least {})",
                project.speaker.ways.len(),
                project.crossovers.len(),
                project.speaker.ways.len() - 1
            ),
        );
    }

    if !project.goals.tolerance_db.is_finite() || project.goals.tolerance_db <= 0.0 {
        r.error(
            "non_positive_value",
            "goals.tolerance_db",
            "tolerance_db must be finite and > 0",
        );
    }
    let rb = project.goals.target.ref_band_hz;
    if !rb[0].is_finite() || !rb[1].is_finite() || rb[0] <= 0.0 || rb[0] >= rb[1] {
        r.error(
            "invalid_band",
            "goals.target.ref_band_hz",
            "ref_band_hz must satisfy 0 < lo < hi",
        );
    }
    if project.goals.target.kind == TargetGoalKind::CurveFile
        && project
            .goals
            .target
            .curve_file
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
    {
        r.error(
            "missing_curve_file",
            "goals.target.curve_file",
            "curve_file is required when target.kind is curve_file",
        );
    }

    if !project.measurement.reference_drive_vrms.is_finite()
        || project.measurement.reference_drive_vrms <= 0.0
    {
        r.error(
            "non_positive_value",
            "measurement.reference_drive_vrms",
            "reference_drive_vrms must be finite and > 0",
        );
    }
    if let Some(pos) = &project.measurement.default_position
        && !project.measurement.positions.contains_key(pos)
    {
        r.error(
            "unknown_position",
            "measurement.default_position",
            format!("default_position '{pos}' not found in measurement.positions"),
        );
    }

    r
}

/// Deserialize and validate a YAML file (`roomfir.xo_state/1` or `roomfir.xo_project/1`),
/// isolating YAML deserialization inside `roomfir-core`. When `project_path` is provided for a
/// state file, loads sibling `states/*.yaml` and checks full state history / ops consistency (A-13).
pub fn validate_yaml_file(
    file: &Path,
    project_path: Option<&Path>,
) -> Result<ValidationReport, String> {
    let text = std::fs::read_to_string(file)
        .map_err(|e| format!("failed to read '{}': {e}", file.display()))?;
    let project_text = match project_path {
        Some(p) => Some(
            std::fs::read_to_string(p)
                .map_err(|e| format!("failed to read project '{}': {e}", p.display()))?,
        ),
        None => None,
    };

    if let (Some(pp), Some(pt)) = (project_path, project_text.as_deref()) {
        let raw: serde_yaml::Value =
            serde_yaml::from_str(&text).map_err(|e| format!("failed to parse YAML: {e}"))?;
        let schema_tag = raw
            .get("schema")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if schema_tag == XO_STATE_SCHEMA || raw.get("ways").is_some() {
            let state: XoState = serde_yaml::from_str(&text)
                .map_err(|e| format!("failed to deserialize state YAML: {e}"))?;
            let project: XoProject = serde_yaml::from_str(pt)
                .map_err(|e| format!("failed to deserialize project YAML: {e}"))?;
            let mut all_states = BTreeMap::new();
            if let Some(proj_dir) = pp.parent() {
                let states_dir = proj_dir.join("states");
                if states_dir.is_dir()
                    && let Ok(entries) = std::fs::read_dir(&states_dir)
                {
                    for entry in entries.flatten() {
                        let sp = entry.path();
                        if sp.extension().and_then(|e| e.to_str()) == Some("yaml")
                            && let Ok(st_txt) = std::fs::read_to_string(&sp)
                            && let Ok(st) = serde_yaml::from_str::<XoState>(&st_txt)
                            && !st.id.is_empty()
                        {
                            all_states.insert(st.id.clone(), st);
                        }
                    }
                }
            }
            if !all_states.is_empty() {
                return Ok(validate_state_with_history(
                    &state,
                    Some(&project),
                    &all_states,
                ));
            }
            return Ok(validate_state(&state, Some(&project)));
        }
    }

    validate_yaml_str(&text, project_text.as_deref())
}

/// Deserialize and validate YAML text (`roomfir.xo_state/1` or `roomfir.xo_project/1`).
pub fn validate_yaml_str(
    yaml: &str,
    project_yaml: Option<&str>,
) -> Result<ValidationReport, String> {
    let raw: serde_yaml::Value =
        serde_yaml::from_str(yaml).map_err(|e| format!("failed to parse YAML: {e}"))?;
    let schema_tag = raw
        .get("schema")
        .and_then(|v| v.as_str())
        .unwrap_or_default();

    if schema_tag == XO_PROJECT_SCHEMA {
        let project: XoProject = serde_yaml::from_str(yaml)
            .map_err(|e| format!("failed to deserialize project YAML: {e}"))?;
        Ok(validate_project(&project))
    } else if schema_tag == XO_STATE_SCHEMA || raw.get("ways").is_some() {
        let state: XoState = serde_yaml::from_str(yaml)
            .map_err(|e| format!("failed to deserialize state YAML: {e}"))?;
        let project = match project_yaml {
            Some(pt) => Some(
                serde_yaml::from_str::<XoProject>(pt)
                    .map_err(|e| format!("failed to deserialize project YAML: {e}"))?,
            ),
            None => None,
        };
        Ok(validate_state(&state, project.as_ref()))
    } else {
        match serde_yaml::from_str::<XoState>(yaml) {
            Ok(state) => Ok(validate_state(&state, None)),
            Err(e) => Err(format!(
                "unrecognized crossover YAML (schema='{schema_tag}'): {e}"
            )),
        }
    }
}

/// Validate a standalone `states/Sxxxx.yaml` document against §4.8 rules.
pub fn validate_state(state: &XoState, project: Option<&XoProject>) -> ValidationReport {
    validate_state_with_history(state, project, &BTreeMap::new())
}

/// Validate a state with access to known prior states (for parent-existence, same-side,
/// and cycle checks). Op-reproduction consistency (`apply(parent, ops) == state`) is added
/// in Step X2 once `ops.rs` and `blocks.rs` exist.
pub fn validate_state_with_history(
    state: &XoState,
    project: Option<&XoProject>,
    known_states: &BTreeMap<String, XoState>,
) -> ValidationReport {
    let mut r = ValidationReport::new();

    if state.schema != XO_STATE_SCHEMA {
        r.error(
            "unknown_schema",
            "schema",
            format!(
                "unsupported state schema '{}'; expected '{XO_STATE_SCHEMA}'",
                state.schema
            ),
        );
    }
    if state.id.trim().is_empty() {
        r.error("missing_id", "id", "state id is required");
    }
    if state.side.is_none() {
        r.error(
            "missing_side",
            "side",
            "state side ('left' or 'right') is mandatory (D6)",
        );
    }
    if state.kind == StateKind::Active {
        r.error(
            "unsupported_kind",
            "kind",
            "kind 'active' is reserved for future versions; v1 supports only 'passive'",
        );
    }

    // Parent existence, same-side enforcement, and cycle detection
    if let Some(parent_id) = &state.parent {
        if parent_id == &state.id && !state.id.is_empty() {
            r.error(
                "parent_cycle",
                "parent",
                format!("state '{}' cannot be its own parent", state.id),
            );
        } else if !known_states.is_empty() {
            match known_states.get(parent_id) {
                None => r.error(
                    "parent_not_found",
                    "parent",
                    format!("parent state '{parent_id}' not found"),
                ),
                Some(parent_state) => {
                    if let (Some(s_side), Some(p_side)) = (state.side, parent_state.side)
                        && s_side != p_side
                    {
                        r.error(
                            "parent_side_mismatch",
                            "parent",
                            format!(
                                "parent '{parent_id}' is on side '{}' but state is on side '{}'; use based_on for cross-side derivation",
                                p_side.as_str(),
                                s_side.as_str()
                            ),
                        );
                    }
                    // Cycle walk
                    let mut visited = BTreeSet::new();
                    if !state.id.is_empty() {
                        visited.insert(state.id.clone());
                    }
                    let mut cursor = Some(parent_id.clone());
                    while let Some(cur) = cursor {
                        if !visited.insert(cur.clone()) {
                            r.error(
                                "parent_cycle",
                                "parent",
                                format!("cycle detected in parent chain at '{cur}'"),
                            );
                            break;
                        }
                        cursor = known_states.get(&cur).and_then(|s| s.parent.clone());
                    }

                    // §5.3 Consistency contract: apply(parent, change.ops) == state (expanded)
                    if let Some(change) = &state.change {
                        if let Err(msg) = check_ops_consistency(parent_state, state, &change.ops) {
                            r.error("ops_inconsistent", "change.ops", msg);
                        }
                    } else {
                        r.warn(
                            "missing_change",
                            "change",
                            format!("child state with parent '{parent_id}' has no change record"),
                        );
                    }
                }
            }
        }
    } else if state.change.as_ref().is_some_and(|c| !c.ops.is_empty()) {
        // A2-2: root state (parent=None) cannot carry non-empty change.ops
        r.error(
            "root_state_has_ops",
            "change.ops",
            "root state without a parent cannot declare non-empty change.ops",
        );
    }

    // Multi-change warning (G3-5: ignore pure annotation/metadata edits like DCR/LCR/inventory_id)
    let parent_for_ops = state
        .parent
        .as_deref()
        .and_then(|pid| known_states.get(pid));
    if let Some(change) = &state.change
        && count_acoustic_ops(parent_for_ops, &change.ops) > 1
        && change
            .batch_reason
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
    {
        let acoustic_n = count_acoustic_ops(parent_for_ops, &change.ops);
        r.warn(
            "multi_change_state",
            "change.ops",
            format!(
                "multi-change state ({acoustic_n} acoustic ops without batch_reason): attribution of effects will be ambiguous"
            ),
        );
    }

    // Ways count (1..=3, D2)
    if state.ways.is_empty() {
        r.error("empty_ways", "ways", "state must define at least 1 way");
    } else if state.ways.len() > 3 {
        r.error(
            "too_many_ways",
            "ways",
            format!(
                "at most 3 ways are supported (D2), got {}",
                state.ways.len()
            ),
        );
    }

    let mut used_drivers: BTreeMap<String, String> = BTreeMap::new();
    let mut missing_lcr_parts: Vec<String> = Vec::new();

    for (way_id, way) in &state.ways {
        let way_path = format!("ways.{way_id}");
        if !is_valid_circuit_id(way_id) {
            r.error(
                "invalid_way_id",
                way_path.clone(),
                format!(
                    "way id '{way_id}' must match ^[A-Za-z][A-Za-z0-9_-]*$ (no dots or whitespace, A-10)"
                ),
            );
        }
        // Cross-check state ways against project.speaker.ways when project is provided (A-12).
        if let Some(proj) = project
            && !proj.speaker.ways.contains(way_id)
        {
            r.error(
                "unknown_way",
                way_path.clone(),
                format!(
                    "way '{way_id}' is not declared in project.speaker.ways ({:?})",
                    proj.speaker.ways
                ),
            );
        }
        if way.driver.trim().is_empty() {
            r.error(
                "missing_driver",
                format!("{way_path}.driver"),
                "way driver reference must be non-empty",
            );
        } else {
            if let Some(prev_way) = used_drivers.insert(way.driver.clone(), way_id.clone()) {
                r.error(
                    "duplicate_driver",
                    format!("{way_path}.driver"),
                    format!(
                        "driver '{}' is already used by way '{prev_way}' (one driver per way, D2)",
                        way.driver
                    ),
                );
            }
            if let Some(proj) = project {
                if !proj.drivers.contains_key(&way.driver) {
                    r.error(
                        "unknown_driver",
                        format!("{way_path}.driver"),
                        format!("driver '{}' is not defined in project.yaml", way.driver),
                    );
                } else if way.driver != *way_id {
                    // E3-3: reject mapping a tweeter driver into a non-tweeter way (or vice versa)
                    // so state driver cross-mapping cannot silently bypass D11.
                    if is_tweeter_way(proj, &way.driver) != is_tweeter_way(proj, way_id) {
                        r.error(
                            "driver_way_role_mismatch",
                            format!("{way_path}.driver"),
                            format!(
                                "way '{way_id}' maps driver '{}' across tweeter/non-tweeter roles (D11 safety)",
                                way.driver
                            ),
                        );
                    } else if proj.drivers.contains_key(way_id) {
                        r.warn(
                            "driver_way_mismatch",
                            format!("{way_path}.driver"),
                            format!(
                                "way '{way_id}' references driver '{}' instead of '{way_id}'",
                                way.driver
                            ),
                        );
                    }
                }
            }
        }

        let driver_re_ohm = project
            .and_then(|p| p.drivers.get(&way.driver))
            .and_then(|d| {
                state
                    .side
                    .and_then(|s| d.units.get(&s))
                    .and_then(|u| u.re_dmm_ohm)
                    .or_else(|| d.datasheet.as_ref().and_then(|ds| ds.re_ohm))
                    .or(d.nominal_impedance_ohm)
            });

        validate_way(
            way_id,
            way,
            project,
            driver_re_ohm,
            &mut missing_lcr_parts,
            &mut r,
        );
    }

    // D10 aggregated LCR warning (one warning per state listing all nominal-only parts)
    if !missing_lcr_parts.is_empty() {
        r.warn(
            "missing_lcr_measured",
            "ways",
            format!(
                "no LCR value (measured) on {} part(s) [{}]; nominal ± tolerance used, impedance fit widened (D10)",
                missing_lcr_parts.len(),
                missing_lcr_parts.join(", ")
            ),
        );
    }

    // Alignment intent consistency across shared crossovers
    check_alignment_intent_consistency(state, project, &mut r);

    // Run canonical ladder expansion inside validation so expansion errors (e.g. bypass_cap with
    // no preceding series element, shunt short bypass, invalid topologies) are always caught (A-8).
    if r.valid
        && let Err(exp_err) = expand_state(state)
    {
        r.error("expansion_failed", "ways", exp_err);
    }

    r
}

fn is_valid_circuit_id(id: &str) -> bool {
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn is_valid_block_id(id: &str) -> bool {
    is_valid_circuit_id(id) && !matches!(id, "start" | "end") && !is_reserved_auto_element_id(id)
}

fn validate_way(
    way_id: &str,
    way: &WaySpec,
    project: Option<&XoProject>,
    driver_re_ohm: Option<f64>,
    missing_lcr_parts: &mut Vec<String>,
    r: &mut ValidationReport,
) {
    let lower = way_id.to_ascii_lowercase();
    let is_tweeter = project
        .map(|p| is_tweeter_way(p, way_id))
        .unwrap_or_else(|| is_tweeter_name(&lower));
    let is_woofer = project
        .and_then(|p| p.drivers.get(way_id))
        .and_then(|d| d.role)
        .map(|role| role == WayRole::Woofer)
        .unwrap_or_else(|| lower.contains("woof"));
    let mut seen_ids = BTreeSet::new();

    for (idx, item) in way.network.iter().enumerate() {
        let item_path = format!("ways.{way_id}.network[{idx}]");
        match item {
            NetworkItem::Block(block) => {
                if block.id.trim().is_empty() {
                    r.error(
                        "missing_block_id",
                        format!("{item_path}.id"),
                        "block id must be non-empty",
                    );
                } else if !is_valid_block_id(&block.id) {
                    r.error(
                        "invalid_block_id",
                        format!("{item_path}.id"),
                        format!(
                            "block id '{}' must match ^[A-Za-z][A-Za-z0-9_-]*$ and cannot be 'start', 'end', or reserved 'series_N'/'shunt_N' (A-10, A-11)",
                            block.id
                        ),
                    );
                } else if !seen_ids.insert(block.id.clone()) {
                    r.error(
                        "duplicate_block_id",
                        format!("{item_path}.id"),
                        format!("duplicate block id '{}' in way '{way_id}'", block.id),
                    );
                }
                validate_block(
                    way_id,
                    idx,
                    block,
                    is_tweeter,
                    is_woofer,
                    driver_re_ohm,
                    missing_lcr_parts,
                    r,
                );
            }
            NetworkItem::Series(el) => {
                if let Some(id) = &el.id
                    && !id.trim().is_empty()
                {
                    if !is_valid_block_id(id) {
                        r.error(
                            "invalid_element_id",
                            format!("{item_path}.id"),
                            format!(
                                "invalid raw element id '{id}': must match ^[A-Za-z][A-Za-z0-9_-]*$ and cannot be 'start', 'end', or reserved 'series_N'/'shunt_N' (A-10, A-11)"
                            ),
                        );
                    }
                    if !seen_ids.insert(id.clone()) {
                        r.error(
                            "duplicate_block_id",
                            format!("{item_path}.id"),
                            format!("duplicate element id '{id}' in way '{way_id}'"),
                        );
                    }
                }
                let ctx = PartContext {
                    in_signal_path: true,
                    is_tweeter,
                    is_woofer,
                    is_prefilter_resistor: false,
                    expected_kind: None,
                    logical_path: format!(
                        "{way_id}.{}",
                        el.id.as_deref().unwrap_or(&format!("series_{idx}"))
                    ),
                };
                validate_impedance_expr(
                    &el.series,
                    &format!("{item_path}.series"),
                    &ctx,
                    missing_lcr_parts,
                    r,
                );
            }
            NetworkItem::Shunt(el) => {
                if let Some(id) = &el.id
                    && !id.trim().is_empty()
                {
                    if !is_valid_block_id(id) {
                        r.error(
                            "invalid_element_id",
                            format!("{item_path}.id"),
                            format!(
                                "invalid raw element id '{id}': must match ^[A-Za-z][A-Za-z0-9_-]*$ and cannot be 'start', 'end', or reserved 'series_N'/'shunt_N' (A-10, A-11)"
                            ),
                        );
                    }
                    if !seen_ids.insert(id.clone()) {
                        r.error(
                            "duplicate_block_id",
                            format!("{item_path}.id"),
                            format!("duplicate element id '{id}' in way '{way_id}'"),
                        );
                    }
                }
                let ctx = PartContext {
                    in_signal_path: false,
                    is_tweeter,
                    is_woofer,
                    is_prefilter_resistor: false,
                    expected_kind: None,
                    logical_path: format!(
                        "{way_id}.{}",
                        el.id.as_deref().unwrap_or(&format!("shunt_{idx}"))
                    ),
                };
                validate_impedance_expr(
                    &el.shunt,
                    &format!("{item_path}.shunt"),
                    &ctx,
                    missing_lcr_parts,
                    r,
                );
            }
            NetworkItem::Netlist(wrapper) => {
                let nl = &wrapper.netlist;
                if nl.id.trim().is_empty() {
                    r.error(
                        "missing_block_id",
                        format!("{item_path}.netlist.id"),
                        "netlist id must be non-empty",
                    );
                } else if !is_valid_block_id(&nl.id) {
                    r.error(
                        "invalid_block_id",
                        format!("{item_path}.netlist.id"),
                        format!(
                            "netlist id '{}' must match ^[A-Za-z][A-Za-z0-9_-]*$ and cannot be 'start', 'end', or reserved 'series_N'/'shunt_N' (A-10, A-11)",
                            nl.id
                        ),
                    );
                } else if !seen_ids.insert(nl.id.clone()) {
                    r.error(
                        "duplicate_block_id",
                        format!("{item_path}.netlist.id"),
                        format!("duplicate block/netlist id '{}' in way '{way_id}'", nl.id),
                    );
                }
                validate_netlist(
                    way_id,
                    nl,
                    &format!("{item_path}.netlist"),
                    is_tweeter,
                    is_woofer,
                    missing_lcr_parts,
                    r,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_block(
    way_id: &str,
    idx: usize,
    block: &BlockSpec,
    is_tweeter: bool,
    is_woofer: bool,
    driver_re_ohm: Option<f64>,
    missing_lcr_parts: &mut Vec<String>,
    r: &mut ValidationReport,
) {
    let base = format!("ways.{way_id}.network[{idx}]");

    // Determine required and optional part specs: (part_name, expected QuantityKind, in_signal_path)
    let mut required: Vec<(String, QuantityKind, bool)> = Vec::new();
    let mut optional: Vec<(String, QuantityKind, bool)> = Vec::new();

    match block.block {
        BlockKind::Lowpass | BlockKind::Highpass => {
            let order = match block.order {
                Some(o @ 1..=4) => o as usize,
                Some(o) => {
                    r.error(
                        "invalid_order",
                        format!("{base}.order"),
                        format!("filter order must be in 1..=4 (use raw ladder for 5+), got {o}"),
                    );
                    return;
                }
                None => {
                    r.error(
                        "missing_order",
                        format!("{base}.order"),
                        "lowpass/highpass block requires 'order' in 1..=4",
                    );
                    return;
                }
            };
            let tokens: Vec<char> = if let Some(topo) = &block.topology {
                let raw_toks: Vec<&str> = topo.split_whitespace().collect();
                if raw_toks.len() != order {
                    r.error(
                        "topology_order_mismatch",
                        format!("{base}.topology"),
                        format!(
                            "topology '{topo}' has {} elements, expected order {order}",
                            raw_toks.len()
                        ),
                    );
                    return;
                }
                let mut parsed = Vec::with_capacity(order);
                for tok in raw_toks {
                    match tok {
                        "L" => parsed.push('L'),
                        "C" => parsed.push('C'),
                        other => {
                            r.error(
                                "invalid_topology_token",
                                format!("{base}.topology"),
                                format!("invalid topology token '{other}'; expected 'L' or 'C'"),
                            );
                            return;
                        }
                    }
                }
                for pair in parsed.windows(2) {
                    if pair[0] == pair[1] {
                        r.error(
                            "invalid_topology",
                            format!("{base}.topology"),
                            format!("topology '{topo}' must alternate 'L' and 'C' elements (A-2)"),
                        );
                        return;
                    }
                }
                parsed
            } else {
                // Default alternating ladder: lowpass starts L, C, L, C; highpass starts C, L, C, L
                (0..order)
                    .map(|i| match (block.block, i % 2) {
                        (BlockKind::Lowpass, 0) | (BlockKind::Highpass, 1) => 'L',
                        _ => 'C',
                    })
                    .collect()
            };

            let mut l_cnt = 0usize;
            let mut c_cnt = 0usize;
            for ch in tokens {
                // Element-type role mapping (A-2): LP L=series/C=shunt; HP C=series/L=shunt.
                let in_series = (block.block == BlockKind::Lowpass && ch == 'L')
                    || (block.block == BlockKind::Highpass && ch == 'C');
                if ch == 'L' {
                    l_cnt += 1;
                    required.push((format!("L{l_cnt}"), QuantityKind::Inductance, in_series));
                } else {
                    c_cnt += 1;
                    required.push((format!("C{c_cnt}"), QuantityKind::Capacitance, in_series));
                }
            }
        }
        BlockKind::SeriesResistor => {
            required.push(("R".to_string(), QuantityKind::Resistance, true));
        }
        BlockKind::ShuntResistor => {
            required.push(("R".to_string(), QuantityKind::Resistance, false));
        }
        BlockKind::Lpad => {
            required.push(("series".to_string(), QuantityKind::Resistance, true));
            required.push(("shunt".to_string(), QuantityKind::Resistance, false));
        }
        BlockKind::Notch => {
            let in_series = match block.kind.as_deref() {
                Some("series_shunt") => false,
                Some("parallel_series") => true,
                Some(other) => {
                    r.error(
                        "invalid_notch_kind",
                        format!("{base}.kind"),
                        format!("invalid notch kind '{other}'; expected 'series_shunt' or 'parallel_series'"),
                    );
                    false
                }
                None => {
                    r.error(
                        "missing_notch_kind",
                        format!("{base}.kind"),
                        "notch block requires kind: 'series_shunt' or 'parallel_series'",
                    );
                    false
                }
            };
            required.push(("R".to_string(), QuantityKind::Resistance, in_series));
            required.push(("L".to_string(), QuantityKind::Inductance, in_series));
            required.push(("C".to_string(), QuantityKind::Capacitance, in_series));
        }
        BlockKind::Zobel => {
            required.push(("R".to_string(), QuantityKind::Resistance, false));
            required.push(("C".to_string(), QuantityKind::Capacitance, false));
            optional.push(("R2".to_string(), QuantityKind::Resistance, false));
            optional.push(("L2".to_string(), QuantityKind::Inductance, false));
            let has_r2 = block.parts.contains_key("R2");
            let has_l2 = block.parts.contains_key("L2");
            if has_r2 != has_l2 {
                r.error(
                    "incomplete_extended_zobel",
                    format!("{base}.parts"),
                    "extended zobel requires both R2 and L2 when either is specified",
                );
            }
        }
        BlockKind::ImpedanceComp => match block.target.as_deref() {
            Some("fs") => {
                required.push(("R".to_string(), QuantityKind::Resistance, false));
                required.push(("L".to_string(), QuantityKind::Inductance, false));
                required.push(("C".to_string(), QuantityKind::Capacitance, false));
            }
            Some("le") => {
                required.push(("R".to_string(), QuantityKind::Resistance, false));
                required.push(("C".to_string(), QuantityKind::Capacitance, false));
            }
            Some(other) => {
                r.error(
                    "invalid_impedance_comp_target",
                    format!("{base}.target"),
                    format!("invalid impedance_comp target '{other}'; expected 'fs' or 'le'"),
                );
            }
            None => {
                r.error(
                    "missing_impedance_comp_target",
                    format!("{base}.target"),
                    "impedance_comp block requires target: 'fs' or 'le'",
                );
            }
        },
        BlockKind::Bsc => {
            required.push(("L".to_string(), QuantityKind::Inductance, true));
            required.push(("R".to_string(), QuantityKind::Resistance, true));
        }
        BlockKind::Contour => match block.kind.as_deref() {
            Some("series_rc") => {
                required.push(("R".to_string(), QuantityKind::Resistance, true));
                required.push(("C".to_string(), QuantityKind::Capacitance, true));
            }
            Some("series_rl") => {
                required.push(("R".to_string(), QuantityKind::Resistance, true));
                required.push(("L".to_string(), QuantityKind::Inductance, true));
            }
            Some(other) => {
                r.error(
                    "invalid_contour_kind",
                    format!("{base}.kind"),
                    format!("invalid contour kind '{other}'; expected 'series_rc' or 'series_rl'"),
                );
            }
            None => {
                r.error(
                    "missing_contour_kind",
                    format!("{base}.kind"),
                    "contour block requires kind: 'series_rc' or 'series_rl'",
                );
            }
        },
        BlockKind::BypassCap => {
            if idx == 0 {
                r.error(
                    "orphan_bypass_cap",
                    base.clone(),
                    "bypass_cap must follow a preceding series element in the network",
                );
            }
            required.push(("C".to_string(), QuantityKind::Capacitance, true));
        }
        BlockKind::Jumper => {
            if block.mode.is_none() {
                r.error(
                    "missing_jumper_mode",
                    format!("{base}.mode"),
                    "jumper block requires mode: 'short' or 'open'",
                );
            }
        }
    }

    let mut allowed: BTreeMap<String, (QuantityKind, bool)> = BTreeMap::new();
    for (name, kind, in_sig) in &required {
        allowed.insert(name.clone(), (*kind, *in_sig));
        if !block.parts.contains_key(name) {
            r.error(
                "missing_required_part",
                format!("{base}.parts.{name}"),
                format!(
                    "block '{}' ({:?}) is missing required part '{name}'",
                    block.id, block.block
                ),
            );
        }
    }
    for (name, kind, in_sig) in &optional {
        allowed.insert(name.clone(), (*kind, *in_sig));
    }

    let mut parsed_primary_values: BTreeMap<String, f64> = BTreeMap::new();

    for (part_name, expr) in &block.parts {
        let part_path = format!("{base}.parts.{part_name}");
        let Some(&(expected_kind, in_signal_path)) = allowed.get(part_name) else {
            r.error(
                "unknown_part_name",
                part_path,
                format!(
                    "unknown part '{part_name}' for block '{}' ({:?})",
                    block.id, block.block
                ),
            );
            continue;
        };

        let is_prefilter_resistor =
            block.block == BlockKind::SeriesResistor && block.role == Some(ResistorRole::PreFilter);

        let ctx = PartContext {
            in_signal_path,
            is_tweeter,
            is_woofer,
            is_prefilter_resistor,
            expected_kind: Some(expected_kind),
            logical_path: format!("{way_id}.{}.{part_name}", block.id),
        };
        if let Some(val) = validate_impedance_expr(expr, &part_path, &ctx, missing_lcr_parts, r) {
            parsed_primary_values.insert(part_name.clone(), val);
        }
    }

    // Block-level physical sanity warnings (§4.8)
    if block.block == BlockKind::Notch
        && let (Some(target_hz), Some(&l_h), Some(&c_f)) = (
            block.target_hz,
            parsed_primary_values.get("L"),
            parsed_primary_values.get("C"),
        )
        && target_hz.is_finite()
        && target_hz > 0.0
    {
        let f_res = 1.0 / (2.0 * PI * (l_h * c_f).sqrt());
        let oct_err = (f_res / target_hz).log2().abs();
        if oct_err > (1.0 / 3.0) {
            r.warn(
                "notch_target_mismatch",
                format!("{base}.target_hz"),
                format!(
                    "notch '{}' resonance 1/(2π√LC) = {f_res:.1} Hz differs from target_hz = {target_hz:.1} Hz by {oct_err:.2} oct (> 0.33 oct)",
                    block.id
                ),
            );
        }
    }

    if block.block == BlockKind::Zobel
        && let Some(&r_ohm) = parsed_primary_values.get("R")
    {
        let ref_re = driver_re_ohm.unwrap_or(4.0);
        if r_ohm < 0.5 * ref_re {
            r.warn(
                "implausible_value",
                format!("{base}.parts.R"),
                format!("zobel resistor {r_ohm:.2}R is < 0.5× reference Re ({ref_re:.2}R)"),
            );
        }
    }
}

struct PartContext {
    in_signal_path: bool,
    is_tweeter: bool,
    is_woofer: bool,
    is_prefilter_resistor: bool,
    expected_kind: Option<QuantityKind>,
    logical_path: String,
}

fn validate_impedance_expr(
    expr: &ImpedanceExpr,
    path: &str,
    ctx: &PartContext,
    missing_lcr_parts: &mut Vec<String>,
    r: &mut ValidationReport,
) -> Option<f64> {
    match expr {
        ImpedanceExpr::Part(spec) => validate_part(spec, path, ctx, missing_lcr_parts, r),
        ImpedanceExpr::Series(s) => {
            if s.series.is_empty() {
                r.error(
                    "empty_composite",
                    format!("{path}.series"),
                    "series composite must be non-empty",
                );
            }
            for (i, child) in s.series.iter().enumerate() {
                let child_ctx = PartContext {
                    expected_kind: None,
                    logical_path: format!("{}.series[{i}]", ctx.logical_path),
                    ..*ctx
                };
                validate_impedance_expr(
                    child,
                    &format!("{path}.series[{i}]"),
                    &child_ctx,
                    missing_lcr_parts,
                    r,
                );
            }
            None
        }
        ImpedanceExpr::Parallel(p) => {
            if p.parallel.is_empty() {
                r.error(
                    "empty_composite",
                    format!("{path}.parallel"),
                    "parallel composite must be non-empty",
                );
            }
            for (i, child) in p.parallel.iter().enumerate() {
                let child_ctx = PartContext {
                    expected_kind: None,
                    logical_path: format!("{}.parallel[{i}]", ctx.logical_path),
                    ..*ctx
                };
                validate_impedance_expr(
                    child,
                    &format!("{path}.parallel[{i}]"),
                    &child_ctx,
                    missing_lcr_parts,
                    r,
                );
            }
            None
        }
    }
}

fn validate_part(
    spec: &PartSpec,
    path: &str,
    ctx: &PartContext,
    missing_lcr_parts: &mut Vec<String>,
    r: &mut ValidationReport,
) -> Option<f64> {
    if spec.primary_count() != 1 {
        r.error(
            "invalid_part_spec",
            path,
            format!(
                "part must specify exactly one of R, L, or C (found {})",
                spec.primary_count()
            ),
        );
        return None;
    }

    let (actual_kind, field) = if let Some(f) = &spec.r {
        (QuantityKind::Resistance, f)
    } else if let Some(f) = &spec.l {
        (QuantityKind::Inductance, f)
    } else {
        (QuantityKind::Capacitance, spec.c.as_ref().unwrap())
    };

    if let Some(exp) = ctx.expected_kind
        && exp != actual_kind
    {
        r.error(
            "wrong_part_kind",
            path,
            format!(
                "expected {} part here, got {}",
                exp.label(),
                actual_kind.label()
            ),
        );
    }

    let primary_val = match parse_unit_field(field, actual_kind) {
        Ok(v) => Some(v),
        Err((code, msg)) => {
            r.error(code, path, msg);
            None
        }
    };

    // Optional measured value (must match primary kind; warn on large nominal/measured divergence, A-22)
    let measured_val = if let Some(m) = &spec.measured {
        match parse_unit_field(m, actual_kind) {
            Ok(v) => Some(v),
            Err((code, msg)) => {
                r.error(code, format!("{path}.measured"), msg);
                None
            }
        }
    } else {
        missing_lcr_parts.push(ctx.logical_path.clone());
        None
    };

    // Optional parasitic / rating fields
    if let Some(dcr) = &spec.dcr
        && let Err((code, msg)) = parse_unit_field(dcr, QuantityKind::Resistance)
    {
        r.error(code, format!("{path}.dcr"), msg);
    }
    if let Some(esr) = &spec.esr
        && let Err((code, msg)) = parse_unit_field(esr, QuantityKind::Resistance)
    {
        r.error(code, format!("{path}.esr"), msg);
    }
    let tol_frac = if let Some(tol) = &spec.tolerance {
        match parse_unit_field(tol, QuantityKind::Tolerance) {
            Ok(pct) => Some(pct / 100.0),
            Err((code, msg)) => {
                r.error(code, format!("{path}.tolerance"), msg);
                None
            }
        }
    } else {
        None
    };
    if let (Some(nom), Some(meas)) = (primary_val, measured_val)
        && nom > 0.0
    {
        let rel_diff = (meas - nom).abs() / nom;
        let threshold = tol_frac.map(|t| (3.0 * t).max(0.20)).unwrap_or(0.20);
        if rel_diff > threshold {
            r.warn(
                "measured_nominal_divergence",
                format!("{path}.measured"),
                format!(
                    "part '{}' measured value diverges {:.1}% from nominal (>{:.0}% threshold; check for stale LCR reading, A-22)",
                    ctx.logical_path,
                    rel_diff * 100.0,
                    threshold * 100.0
                ),
            );
        }
    }
    if let Some(volt) = &spec.voltage
        && let Err((code, msg)) = parse_unit_field(volt, QuantityKind::Voltage)
    {
        r.error(code, format!("{path}.voltage"), msg);
    }
    if let Some(pw) = spec.power_w
        && (!pw.is_finite() || pw <= 0.0)
    {
        r.error(
            "non_positive_value",
            format!("{path}.power_w"),
            "power_w must be finite and > 0",
        );
    }
    if let Some(awg) = spec.wire_awg
        && (!awg.is_finite() || awg <= 0.0)
    {
        r.error(
            "non_positive_value",
            format!("{path}.wire_awg"),
            "wire_awg must be finite and > 0",
        );
    }

    // Warnings (§4.8)
    if actual_kind == QuantityKind::Inductance && spec.dcr.is_none() {
        r.warn(
            "missing_inductor_dcr",
            format!("{path}.dcr"),
            format!("inductor '{}' has no dcr specified", ctx.logical_path),
        );
    }
    if actual_kind == QuantityKind::Capacitance
        && ctx.in_signal_path
        && spec.esr.is_none()
        && spec
            .part_type
            .as_deref()
            .map(|t| t.to_ascii_lowercase().contains("electrolytic"))
            .unwrap_or(false)
    {
        r.warn(
            "missing_electrolytic_esr",
            format!("{path}.esr"),
            format!(
                "electrolytic capacitor '{}' in signal path has no esr specified",
                ctx.logical_path
            ),
        );
    }
    if ctx.is_tweeter && ctx.is_prefilter_resistor && spec.power_w.is_none() {
        r.warn(
            "missing_prefilter_resistor_power",
            format!("{path}.power_w"),
            format!(
                "tweeter pre-filter resistor '{}' has no power_w rating specified",
                ctx.logical_path
            ),
        );
    }

    // Implausible value warnings
    if let Some(val) = primary_val {
        if ctx.is_tweeter
            && ctx.in_signal_path
            && actual_kind == QuantityKind::Capacitance
            && val > 100e-6
        {
            r.warn(
                "implausible_value",
                path,
                format!(
                    "tweeter series capacitor '{}' is {:.1} uF (> 100 uF)",
                    ctx.logical_path,
                    val * 1e6
                ),
            );
        }
        if ctx.is_woofer
            && ctx.in_signal_path
            && actual_kind == QuantityKind::Inductance
            && val > 10e-3
        {
            r.warn(
                "implausible_value",
                path,
                format!(
                    "woofer series inductor '{}' is {:.2} mH (> 10 mH)",
                    ctx.logical_path,
                    val * 1e3
                ),
            );
        }
    }

    primary_val
}

fn parse_unit_field(
    field: &UnitField,
    expected: QuantityKind,
) -> Result<f64, (&'static str, String)> {
    field.parse(expected).map_err(|e| {
        let code = match e {
            UnitError::BareNumber(_) => "bare_number",
            UnitError::WrongUnit { .. } => "wrong_unit",
            UnitError::NonFinite(_) => "non_finite_value",
            UnitError::NonPositive(_) => "non_positive_value",
            UnitError::Empty | UnitError::InvalidSyntax(_) => "invalid_unit",
        };
        (code, e.to_string())
    })
}

fn validate_netlist(
    way_id: &str,
    nl: &NetlistSpec,
    path: &str,
    is_tweeter: bool,
    is_woofer: bool,
    missing_lcr_parts: &mut Vec<String>,
    r: &mut ValidationReport,
) {
    let node_set: BTreeSet<&str> = nl.nodes.iter().map(String::as_str).collect();
    for port in ["in", "out", "gnd"] {
        if !node_set.contains(port) {
            r.error(
                "netlist_missing_port",
                format!("{path}.nodes"),
                format!("netlist '{}' must declare required node '{port}'", nl.id),
            );
        }
    }

    let mut degree: BTreeMap<&str, usize> = BTreeMap::new();
    let mut adj: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for &n in &node_set {
        degree.insert(n, 0);
        adj.insert(n, Vec::new());
    }

    let mut seen_parts = BTreeSet::new();
    for (p_idx, part) in nl.parts.iter().enumerate() {
        let p_path = format!("{path}.parts[{p_idx}]");
        if part.id.trim().is_empty() {
            r.error(
                "missing_part_id",
                format!("{p_path}.id"),
                "netlist part id must be non-empty",
            );
        } else if !is_valid_circuit_id(&part.id) {
            r.error(
                "invalid_part_id",
                format!("{p_path}.id"),
                format!(
                    "netlist part id '{}' must match ^[A-Za-z][A-Za-z0-9_-]*$ (no dots or whitespace, A-10)",
                    part.id
                ),
            );
        } else if !seen_parts.insert(part.id.clone()) {
            r.error(
                "duplicate_part_id",
                format!("{p_path}.id"),
                format!("duplicate part id '{}' in netlist '{}'", part.id, nl.id),
            );
        }

        let [a, b] = [&part.between[0], &part.between[1]];
        if a == b {
            r.error(
                "netlist_shorted_part",
                format!("{p_path}.between"),
                format!("part '{}' is shorted between identical node '{a}'", part.id),
            );
        }
        let mut nodes_ok = true;
        for (k, node) in [a, b].into_iter().enumerate() {
            if !node_set.contains(node.as_str()) {
                nodes_ok = false;
                r.error(
                    "netlist_unknown_node",
                    format!("{p_path}.between[{k}]"),
                    format!("part '{}' references undeclared node '{node}'", part.id),
                );
            }
        }
        if nodes_ok && a != b {
            *degree.entry(a.as_str()).or_insert(0) += 1;
            *degree.entry(b.as_str()).or_insert(0) += 1;
            adj.entry(a.as_str()).or_default().push(b.as_str());
            adj.entry(b.as_str()).or_default().push(a.as_str());
        }

        let ctx = PartContext {
            in_signal_path: true,
            is_tweeter,
            is_woofer,
            is_prefilter_resistor: false,
            expected_kind: None,
            logical_path: format!("{way_id}.{}.{}", nl.id, part.id),
        };
        validate_part(&part.spec, &p_path, &ctx, missing_lcr_parts, r);
    }

    // Floating node check: internal nodes need degree >= 2; port nodes need degree >= 1
    let mut visited = BTreeSet::new();
    let mut q = VecDeque::new();
    for port in ["in", "out", "gnd"] {
        if node_set.contains(port) {
            visited.insert(port);
            q.push_back(port);
        }
    }
    while let Some(u) = q.pop_front() {
        if let Some(nbrs) = adj.get(u) {
            for &v in nbrs {
                if visited.insert(v) {
                    q.push_back(v);
                }
            }
        }
    }

    for &node in &node_set {
        let deg = degree.get(node).copied().unwrap_or(0);
        let is_port = matches!(node, "in" | "out" | "gnd");
        if (is_port && deg == 0) || (!is_port && (deg < 2 || !visited.contains(node))) {
            r.error(
                "netlist_floating_node",
                format!("{path}.nodes"),
                format!(
                    "node '{node}' in netlist '{}' is floating or disconnected",
                    nl.id
                ),
            );
        }
    }
}

fn check_alignment_intent_consistency(
    state: &XoState,
    project: Option<&XoProject>,
    r: &mut ValidationReport,
) {
    let pairs: Vec<(String, String)> = if let Some(proj) = project {
        proj.crossovers
            .iter()
            .map(|xo| (xo.between[0].clone(), xo.between[1].clone()))
            .collect()
    } else if state.ways.len() == 2 {
        let keys: Vec<String> = state.ways.keys().cloned().collect();
        vec![(keys[0].clone(), keys[1].clone())]
    } else {
        Vec::new()
    };

    for (wa, wb) in pairs {
        let ia = state
            .ways
            .get(&wa)
            .and_then(|w| w.alignment_intent.as_deref());
        let ib = state
            .ways
            .get(&wb)
            .and_then(|w| w.alignment_intent.as_deref());
        if let (Some(a), Some(b)) = (ia, ib)
            && !a.eq_ignore_ascii_case(b)
        {
            r.warn(
                "inconsistent_alignment_intent",
                format!("ways.{wa}.alignment_intent"),
                format!(
                    "ways '{wa}' ('{a}') and '{wb}' ('{b}') declare different alignment_intent values"
                ),
            );
        }
    }
}

fn is_reserved_auto_element_id(id: &str) -> bool {
    let rest = id
        .strip_prefix("series_")
        .or_else(|| id.strip_prefix("shunt_"));
    matches!(rest, Some(r) if !r.is_empty() && r.chars().all(|c| c.is_ascii_digit()))
}
