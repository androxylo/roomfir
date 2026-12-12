// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! YAML schema types and JSON Schema emitters for crossover projects, states, measurements,
//! digests, comparisons, and problems ledger.

pub mod comparison;
pub mod digest;
pub mod json_schema;
pub mod measurement;
pub mod problems;
pub mod project;
pub mod state;

pub use comparison::{
    AttributionKind, BandDelta, ComparisonEndpoint, ComparisonStateDiff, ComparisonType,
    HypothesisCheckItem, HypothesisResult, IterationVerdictReport, NormalizationReport,
    SessionDriftReport, VerdictKind, XO_COMPARISON_SCHEMA, XoComparison,
};
pub use digest::{
    BandDistortionSummary, BandEvaluation, BandMetrics, BandVerdict, BandwidthSummary,
    ConfidenceLevel, CrossoverSummary, CurveRow, CurvesTable, DIGEST_VERSION, DetailLevel,
    DigestAnalyzerMeta, DigestDistortion, DigestEvaluation, DigestFacts, DigestPhase,
    DigestQuality, DigestResonance, FeatureType, MaxDeviation, NakedDriverFacts, NullTestSummary,
    ReverseSumShape, SpectralFeature, XO_DIGEST_SCHEMA, XoDigest,
};
pub use json_schema::{
    xo_measurement_json_schema, xo_project_json_schema, xo_state_json_schema,
};
pub use measurement::{
    AngleSpec, ConditionsMeta, DriveSpec, DriverMounting, GatingMeta, InactiveHandling,
    MeasurementKind, MicMeta, ProbeSpec, SourceMeta, SweepMeta, TimingMeta, XO_CAPTURE_SCHEMA,
    XO_MEASUREMENT_SCHEMA, XoCaptureMeta, XoMeasurementMeta,
};
pub use problems::{
    ProblemEntry, ProblemHistoryEntry, ProblemKind, ProblemSeverity, ProblemSide, ProblemSnapshot,
    ProblemStatus, ProblemsDelta, ProblemsLedger, XO_PROBLEMS_SCHEMA,
};
pub use project::{
    BandPlanSpec, BandSpec, CabinetSpec, CabinetType, CrossoverPoint, DistortionLimits,
    DriverDatasheet, DriverSpec, DriverUnit, MeasurementDefaults, MicPosition, PairMatchConfig,
    Point2Mm, PositionRepeatability, ProjectGoals, SpeakerSpec, TargetGoal, TargetGoalKind,
    TimingBasis, VerdictPriority, WayRole, XoProject,
};
pub use state::{
    AuthorKind, BlockKind, BlockSpec, BypassMode, ChangeOp, ExpectedDirection, ExpectedOutcome,
    ImpedanceExpr, InductorCore, JumperMode, NetlistPart, NetlistSpec, NetworkItem, PartSpec,
    Polarity, ResistorRole, Side, StateChange, StateKind, StateStatus, WaySpec, XoState,
};
