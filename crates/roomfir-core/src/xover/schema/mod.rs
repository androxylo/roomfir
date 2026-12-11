// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! YAML schema types and JSON Schema emitters for crossover projects and states.

pub mod json_schema;
pub mod project;
pub mod state;

pub use json_schema::{xo_project_json_schema, xo_state_json_schema};
pub use project::{
    BandPlanSpec, BandSpec, CabinetSpec, CabinetType, CrossoverPoint, DistortionLimits,
    DriverDatasheet, DriverSpec, DriverUnit, MeasurementDefaults, MicPosition, PairMatchConfig,
    Point2Mm, PositionRepeatability, ProjectGoals, SpeakerSpec, TargetGoal, TargetGoalKind,
    TimingBasis, VerdictPriority, XoProject,
};
pub use state::{
    AuthorKind, BlockKind, BlockSpec, BypassMode, ChangeOp, ExpectedDirection, ExpectedOutcome,
    ImpedanceExpr, InductorCore, JumperMode, NetlistPart, NetlistSpec, NetworkItem, PartSpec,
    Polarity, ResistorRole, Side, StateChange, StateKind, StateStatus, WaySpec, XoState,
};
