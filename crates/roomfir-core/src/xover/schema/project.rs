// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! `roomfir.xo_project/1` (`project.yaml`) schema types (§4.10).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::state::Side;

/// Top-level `project.yaml` document (`roomfir.xo_project/1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct XoProject {
    pub schema: String,
    pub name: String,
    pub created: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub sides: Vec<Side>,
    #[serde(default)]
    pub active_state: BTreeMap<Side, Option<String>>,
    #[serde(default)]
    pub champion_state: BTreeMap<Side, Option<String>>,
    pub speaker: SpeakerSpec,
    #[serde(default)]
    pub drivers: BTreeMap<String, DriverSpec>,
    #[serde(default)]
    pub crossovers: Vec<CrossoverPoint>,
    pub goals: ProjectGoals,
    #[serde(default)]
    pub band_plan: BandPlanSpec,
    pub measurement: MeasurementDefaults,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeakerSpec {
    pub ways: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cabinet: Option<CabinetSpec>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CabinetType {
    Sealed,
    Vented,
    OpenBaffle,
    TransmissionLine,
    PassiveRadiator,
    Horn,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CabinetSpec {
    #[serde(rename = "type")]
    pub cabinet_type: CabinetType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_l: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tuning_hz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baffle_w_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baffle_h_mm: Option<f64>,
}

/// Explicit acoustic role of a speaker way used for D11 tweeter protection and band planning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WayRole {
    Woofer,
    Midrange,
    Tweeter,
    Fullrange,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriverSpec {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<WayRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nominal_impedance_ohm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datasheet: Option<DriverDatasheet>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baffle_position_mm: Option<Point2Mm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acoustic_depth_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub units: BTreeMap<Side, DriverUnit>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriverDatasheet {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub re_ohm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub le_mh: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fs_hz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qes: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qts: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitivity_db: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Point2Mm {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriverUnit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub re_dmm_ohm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrossoverPoint {
    pub id: String,
    pub between: [String; 2],
    pub target_hz: f64,
    #[serde(default = "default_tolerance_oct")]
    pub tolerance_oct: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alignment_intent: Option<String>,
    #[serde(default = "default_min_null_depth_db")]
    pub min_null_depth_db: f64,
}

fn default_tolerance_oct() -> f64 {
    0.2
}

fn default_min_null_depth_db() -> f64 {
    20.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectGoals {
    pub target: TargetGoal,
    #[serde(default = "default_tolerance_db")]
    pub tolerance_db: f64,
    #[serde(default = "default_priorities")]
    pub priorities: Vec<VerdictPriority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distortion_limits: Option<DistortionLimits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_match: Option<PairMatchConfig>,
}

fn default_tolerance_db() -> f64 {
    1.5
}

fn default_priorities() -> Vec<VerdictPriority> {
    vec![
        VerdictPriority::NullDepth,
        VerdictPriority::OnAxisFlatness,
        VerdictPriority::Distortion,
        VerdictPriority::PhaseTracking,
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetGoalKind {
    Flat,
    Tilt,
    CurveFile,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetGoal {
    pub kind: TargetGoalKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tilt_db_per_oct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curve_file: Option<String>,
    #[serde(default = "default_ref_band_hz")]
    pub ref_band_hz: [f64; 2],
}

fn default_ref_band_hz() -> [f64; 2] {
    [300.0, 3000.0]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictPriority {
    NullDepth,
    OnAxisFlatness,
    Distortion,
    PhaseTracking,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DistortionLimits {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub thd_pct: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h3_dbc_max: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairMatchConfig {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tolerance_db: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xo_tolerance_oct: Option<f64>,
}

/// Band plan configuration: either `"auto"` or an explicit list of frequency bands (§5.6).
#[derive(Debug, Clone, PartialEq)]
pub enum BandPlanSpec {
    Auto,
    Explicit(Vec<BandSpec>),
}

impl Default for BandPlanSpec {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BandSpec {
    pub id: String,
    pub name: String,
    pub range_hz: [f64; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
}

impl Serialize for BandPlanSpec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Auto => serializer.serialize_str("auto"),
            Self::Explicit(bands) => bands.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for BandPlanSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Helper {
            Tag(String),
            Bands(Vec<BandSpec>),
        }
        match Helper::deserialize(deserializer)? {
            Helper::Tag(s) if s == "auto" => Ok(Self::Auto),
            Helper::Tag(other) => Err(serde::de::Error::custom(format!(
                "invalid band_plan '{other}': expected 'auto' or an explicit band list"
            ))),
            Helper::Bands(b) => Ok(Self::Explicit(b)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimingBasis {
    None,
    Estimated,
    Acoustic,
}

impl Default for TimingBasis {
    fn default() -> Self {
        Self::None
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasurementDefaults {
    #[serde(default = "default_drive_vrms")]
    pub reference_drive_vrms: f64,
    #[serde(default)]
    pub timing_default: TimingBasis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_position: Option<String>,
    #[serde(default)]
    pub positions: BTreeMap<String, MicPosition>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub repeatability: BTreeMap<Side, BTreeMap<String, PositionRepeatability>>,
}

fn default_drive_vrms() -> f64 {
    2.83
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MicPosition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distance_m: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub axis: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h_deg: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v_deg: Option<f64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub nearfield: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PositionRepeatability {
    #[serde(rename = "static", default)]
    pub static_sigma_db: Option<f64>,
    #[serde(rename = "repositioned", default)]
    pub repositioned_sigma_db: Option<f64>,
}
