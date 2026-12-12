// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! `roomfir.xo_state/1` (`states/Sxxxx.yaml`) schema types (§4.2–4.8, §5.2).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::xover::units::UnitField;

/// Physical speaker side (Decision D6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Left,
    Right,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    pub fn other(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }
}

/// Driver terminal polarity relative to network output (§4.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Polarity {
    Normal,
    Inverted,
}

impl Default for Polarity {
    fn default() -> Self {
        Self::Normal
    }
}

impl Polarity {
    pub fn xor(self, other: Self) -> Self {
        if self == other {
            Self::Normal
        } else {
            Self::Inverted
        }
    }

    pub fn sign(self) -> f64 {
        match self {
            Self::Normal => 1.0,
            Self::Inverted => -1.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateKind {
    Passive,
    Active,
}

impl Default for StateKind {
    fn default() -> Self {
        Self::Passive
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorKind {
    Mcp,
    Cli,
    Human,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateStatus {
    Active,
    Abandoned,
}

impl Default for StateStatus {
    fn default() -> Self {
        Self::Active
    }
}

/// Top-level `states/Sxxxx.yaml` snapshot (`roomfir.xo_state/1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct XoState {
    pub schema: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub side: Option<Side>,
    pub title: String,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub based_on: Option<String>,
    #[serde(default)]
    pub asymmetry_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
    pub created: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<AuthorKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "is_default_status")]
    pub status: StateStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<StateChange>,
    #[serde(default)]
    pub kind: StateKind,
    #[serde(default)]
    pub ways: BTreeMap<String, WaySpec>,
}

fn is_default_status(s: &StateStatus) -> bool {
    *s == StateStatus::Active
}

/// Change metadata describing how this state was derived from `parent` (§4.5, §5.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateChange {
    pub summary: String,
    #[serde(default)]
    pub ops: Vec<ChangeOp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hypothesis: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected: Vec<ExpectedOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpectedDirection {
    Up,
    Down,
    CloserToZero,
    NotWorse,
    Unchanged,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedOutcome {
    pub measurement_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub band_hz: Option<[f64; 2]>,
    pub metric: String,
    pub direction: ExpectedDirection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tolerance_db: Option<f64>,
}

/// Bypass mode for temporary experiments (§5.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BypassMode {
    Short,
    Open,
}

/// Structured state-mutation operations (§5.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChangeOp {
    SetValue {
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<UnitField>,
        to: UnitField,
    },
    ReplacePart {
        target: String,
        part: PartSpec,
    },
    SetPolarity {
        way: String,
        to: Polarity,
    },
    AddBlock {
        way: String,
        #[serde(default = "default_after_end")]
        after: String,
        block: NetworkItem,
    },
    RemoveBlock {
        way: String,
        block_id: String,
    },
    ReplaceBlock {
        way: String,
        block_id: String,
        block: NetworkItem,
    },
    Bypass {
        target: String,
        mode: BypassMode,
    },
    Unbypass {
        target: String,
    },
    SetParam {
        target: String,
        key: String,
        to: serde_yaml::Value,
    },
    MoveBlock {
        way: String,
        block_id: String,
        after: String,
    },
    SetIntent {
        target: String,
        alignment_intent: Option<String>,
    },
    AddWay {
        way: String,
        spec: WaySpec,
    },
    RemoveWay {
        way: String,
    },
    SetDriver {
        way: String,
        driver: String,
    },
}

fn default_after_end() -> String {
    "end".to_string()
}

/// One frequency way (e.g. `woofer`, `mid`, `tweeter`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaySpec {
    pub driver: String,
    #[serde(default)]
    pub polarity: Polarity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alignment_intent: Option<String>,
    #[serde(default)]
    pub network: Vec<NetworkItem>,
}

/// Ordered network element from amplifier terminals towards the driver (§4.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum NetworkItem {
    Block(BlockSpec),
    Netlist(NetlistWrapper),
    Series(SeriesElement),
    Shunt(ShuntElement),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetlistWrapper {
    pub netlist: NetlistSpec,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeriesElement {
    pub series: ImpedanceExpr,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypassed: Option<BypassMode>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShuntElement {
    pub shunt: ImpedanceExpr,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypassed: Option<BypassMode>,
}

/// High-level crossover block catalog (§4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    Lowpass,
    Highpass,
    SeriesResistor,
    ShuntResistor,
    Lpad,
    Notch,
    Zobel,
    ImpedanceComp,
    Bsc,
    Contour,
    BypassCap,
    Jumper,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResistorRole {
    PreFilter,
    PostFilter,
    Level,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JumperMode {
    Short,
    Open,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockSpec {
    pub block: BlockKind,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<ResistorRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_hz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<JumperMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alignment_intent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypassed: Option<BypassMode>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parts: BTreeMap<String, ImpedanceExpr>,
}

/// Arbitrary 2-port SPICE-like netlist escape hatch (§4.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetlistSpec {
    pub id: String,
    pub nodes: Vec<String>,
    pub parts: Vec<NetlistPart>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypassed: Option<BypassMode>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NetlistPart {
    pub id: String,
    pub between: [String; 2],
    #[serde(flatten)]
    pub spec: PartSpec,
}

impl<'de> serde::Deserialize<'de> for NetlistPart {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map: serde_yaml::Mapping = serde::Deserialize::deserialize(deserializer)?;
        let id_val = map
            .remove(serde_yaml::Value::String("id".to_string()))
            .ok_or_else(|| serde::de::Error::missing_field("id"))?;
        let id: String = serde_yaml::from_value(id_val).map_err(serde::de::Error::custom)?;
        let between_val = map
            .remove(serde_yaml::Value::String("between".to_string()))
            .ok_or_else(|| serde::de::Error::missing_field("between"))?;
        let between: [String; 2] =
            serde_yaml::from_value(between_val).map_err(serde::de::Error::custom)?;
        // Remaining fields MUST satisfy PartSpec (which has #[serde(deny_unknown_fields)], A-4).
        let spec: PartSpec = serde_yaml::from_value(serde_yaml::Value::Mapping(map))
            .map_err(serde::de::Error::custom)?;
        Ok(Self { id, between, spec })
    }
}

/// Composite two-terminal impedance expression (§4.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ImpedanceExpr {
    Series(SeriesComposite),
    Parallel(ParallelComposite),
    Part(PartSpec),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeriesComposite {
    pub series: Vec<ImpedanceExpr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParallelComposite {
    pub parallel: Vec<ImpedanceExpr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InductorCore {
    Air,
    Ferrite,
    Iron,
    Laminated,
}

/// Leaf two-terminal component specification (§4.2).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartSpec {
    #[serde(rename = "R", default, skip_serializing_if = "Option::is_none")]
    pub r: Option<UnitField>,
    #[serde(rename = "L", default, skip_serializing_if = "Option::is_none")]
    pub l: Option<UnitField>,
    #[serde(rename = "C", default, skip_serializing_if = "Option::is_none")]
    pub c: Option<UnitField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured: Option<UnitField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tolerance: Option<UnitField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub esr: Option<UnitField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dcr: Option<UnitField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voltage: Option<UnitField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_w: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core: Option<InductorCore>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_awg: Option<f64>,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub part_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypassed: Option<BypassMode>,
}

impl PartSpec {
    /// Count how many of `R`, `L`, `C` are specified.
    pub fn primary_count(&self) -> usize {
        usize::from(self.r.is_some())
            + usize::from(self.l.is_some())
            + usize::from(self.c.is_some())
    }
}
