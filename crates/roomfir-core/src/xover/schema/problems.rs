// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! `roomfir.xo_problems/1` (`problems.yaml`) schema types (§7.6).

use serde::{Deserialize, Serialize};

use crate::xover::schema::Side;

pub const XO_PROBLEMS_SCHEMA: &str = "roomfir.xo_problems/1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProblemSide {
    Left,
    Right,
    Pair,
}

impl From<Side> for ProblemSide {
    fn from(s: Side) -> Self {
        match s {
            Side::Left => Self::Left,
            Side::Right => Self::Right,
        }
    }
}

/// Complete catalog of tracked crossover problem kinds (§7.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProblemKind {
    Peak,
    Dip,
    Shelf,
    Tilt,
    ShallowNull,
    XoOffset,
    SlopeAsymmetry,
    PhaseTrackingNarrow,
    BreakupInsufficient,
    DistortionBand,
    DistortionLowXo,
    StoredEnergy,
    SummationMismatch,
    PairMismatch,
    PositionDrift,
    ModelMismatch,
    DataQuality,
}

impl ProblemKind {
    /// Non-speaker or informational kinds that must never pollute same-side acoustic verdicts (D12, §7.6).
    pub fn is_informational_or_quality(self) -> bool {
        matches!(
            self,
            Self::PairMismatch | Self::PositionDrift | Self::DataQuality
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProblemSeverity {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProblemStatus {
    Open,
    Improving,
    Resolved,
    Regressed,
    Accepted,
    Wontfix,
    DeferredToFir,
}

impl ProblemStatus {
    /// Human/AI-set statuses that automatic reconciliation never overwrites (§7.6).
    pub fn is_sticky(self) -> bool {
        matches!(self, Self::Accepted | Self::Wontfix)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProblemSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    pub measurement: String,
    pub value: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProblemHistoryEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    pub measurement: String,
    pub value: f64,
    pub trend: ProblemStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProblemEntry {
    pub id: String,
    pub side: ProblemSide,
    pub kind: ProblemKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crossover: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub band: Option<String>,
    pub range_hz: [f64; 2],
    pub title: String,
    pub severity: ProblemSeverity,
    pub status: ProblemStatus,
    pub opened: ProblemSnapshot,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<ProblemHistoryEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProblemsLedger {
    pub schema: String,
    #[serde(default)]
    pub problems: Vec<ProblemEntry>,
}

impl Default for ProblemsLedger {
    fn default() -> Self {
        Self {
            schema: XO_PROBLEMS_SCHEMA.to_string(),
            problems: Vec::new(),
        }
    }
}

/// Summary of problem-ledger updates produced by one digest or comparison.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProblemsDelta {
    #[serde(default)]
    pub resolved: Vec<String>,
    #[serde(default)]
    pub improved: Vec<String>,
    #[serde(default)]
    pub regressed: Vec<String>,
    #[serde(default)]
    pub new: Vec<String>,
}
