// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! `roomfir.xo_comparison/1` (`comparisons/Cxxxx.yaml`) schema types (§7.4–7.7).

use serde::{Deserialize, Serialize};

use crate::xover::schema::{
    ChangeOp, ConfidenceLevel, MeasurementKind, ProblemsDelta, Side,
};

pub const XO_COMPARISON_SCHEMA: &str = "roomfir.xo_comparison/1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonType {
    Iteration,
    Pair,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictKind {
    Improved,
    Regressed,
    Mixed,
    NoSignificantChange,
    NotComparable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionKind {
    SingleChange,
    MultiChangeAmbiguous,
    NoCircuitChange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HypothesisResult {
    Met,
    PartiallyMet,
    NotMet,
    Contradicted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparisonEndpoint {
    pub measurement: String,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_sha: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComparisonStateDiff {
    pub summary: String,
    #[serde(default)]
    pub ops: Vec<ChangeOp>,
    pub attribution: AttributionKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormalizationReport {
    pub band: String,
    pub offset_db: f64,
    pub control_band_residual_db: f64,
    pub threshold_db: f64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionDriftReport {
    pub session_a: String,
    pub session_b: String,
    pub control_a: String,
    pub control_b: String,
    pub max_band_drift_db: f64,
    pub threshold_db: f64,
    pub drifted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BandDelta {
    pub id: String,
    pub metric: String,
    pub a: f64,
    pub b: f64,
    pub delta: f64,
    pub threshold: f64,
    pub significant: bool,
    pub better: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HypothesisCheckItem {
    pub expectation: String,
    pub observed: String,
    pub result: HypothesisResult,
}

/// Stored A-vs-B comparison record (`comparisons/Cxxxx.yaml`, §7.4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct XoComparison {
    pub schema: String,
    pub id: String,
    #[serde(rename = "type")]
    pub comparison_type: ComparisonType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<Side>,
    pub a: ComparisonEndpoint,
    pub b: ComparisonEndpoint,
    pub kind: MeasurementKind,
    pub position: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_diff: Option<ComparisonStateDiff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalization: Option<NormalizationReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_check: Option<SessionDriftReport>,
    pub verdict: VerdictKind,
    pub confidence: ConfidenceLevel,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
    pub summary: String,
    #[serde(default)]
    pub bands: Vec<BandDelta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hypothesis_check: Vec<HypothesisCheckItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub anomalies: Vec<String>,
    #[serde(default)]
    pub problems: ProblemsDelta,
}

/// Aggregated iteration verdict across all comparable measurement kinds for `state_a -> state_b` (§11 X7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IterationVerdictReport {
    pub side: Side,
    pub state_a: String,
    pub state_b: String,
    pub position: String,
    pub verdict: VerdictKind,
    pub confidence: ConfidenceLevel,
    pub attribution: AttributionKind,
    pub summary: String,
    pub comparisons: Vec<XoComparison>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub anomalies: Vec<String>,
}
