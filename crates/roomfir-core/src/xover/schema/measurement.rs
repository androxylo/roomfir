// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! `roomfir.xo_measurement/1` (`measurements/Mxxxx/meta.yaml`) and `capture.yaml` schema types
//! (§6.1, §6.7, D1, D4, D11).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::xover::schema::{Polarity, Side, TimingBasis};
use crate::xover::units::UnitField;

pub const XO_MEASUREMENT_SCHEMA: &str = "roomfir.xo_measurement/1";
pub const XO_CAPTURE_SCHEMA: &str = "roomfir.xo_capture/1";

/// Measurement classification (§6.1, §6.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeasurementKind {
    DriverSolo,
    PairSum,
    Summed,
    NullReverse,
    DriverNaked,
    NakedProbe,
    Impedance,
    Distortion,
    Nearfield,
    Port,
    OffAxis,
}

impl MeasurementKind {
    /// True when the measurement does not involve a crossover network (`state` must be None).
    pub fn is_networkless(self) -> bool {
        matches!(self, Self::DriverNaked | Self::NakedProbe)
    }

    /// True when the measurement is a single-driver measurement subject to D11 tweeter floor.
    pub fn is_single_driver_acoustic(self) -> bool {
        matches!(
            self,
            Self::DriverSolo | Self::DriverNaked | Self::NakedProbe
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InactiveHandling {
    Disconnected,
    Shorted,
}

impl Default for InactiveHandling {
    fn default() -> Self {
        Self::Disconnected
    }
}

/// Physical mounting context for `driver_naked` / `naked_probe` measurements (§6.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverMounting {
    InCabinet,
    Baffle,
    Bench,
}

impl Default for DriverMounting {
    fn default() -> Self {
        Self::InCabinet
    }
}

/// Series resistor specification for `naked_probe` (§6.7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeSpec {
    #[serde(rename = "R")]
    pub r: UnitField,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured: Option<UnitField>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AngleSpec {
    pub h_deg: f64,
    pub v_deg: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriveSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vrms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sweep_dbfs: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimingMeta {
    #[serde(default)]
    pub reference: TimingBasis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_speaker: Option<String>,
}

impl Default for TimingMeta {
    fn default() -> Self {
        Self {
            reference: TimingBasis::None,
            ref_speaker: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatingMeta {
    pub window_ms: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_hz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_hz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length_s: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceMeta {
    /// Relative path inside project (`raw/<sha256>.<ext>`).
    pub file: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rew_index: Option<usize>,
    /// Original base filename or REW entry name (never contains local directory paths, §3.6).
    pub original_name: String,
    pub format: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MicMeta {
    pub cal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cal_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub angle_deg: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionsMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_c: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grille: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// Complete `measurements/Mxxxx/meta.yaml` record (`roomfir.xo_measurement/1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct XoMeasurementMeta {
    pub schema: String,
    pub id: String,
    pub side: Side,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    pub taken: String,
    pub kind: MeasurementKind,
    pub active_ways: Vec<String>,
    #[serde(default)]
    pub inactive_handling: InactiveHandling,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub polarity_override: BTreeMap<String, Polarity>,
    /// Effective polarity per active way (`state.polarity XOR override`, §4.6).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effective_polarity: BTreeMap<String, Polarity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crossover: Option<String>,
    pub position: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub angle: Option<AngleSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive: Option<DriveSpec>,
    #[serde(default)]
    pub timing: TimingMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gating: Option<GatingMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sweep: Option<SweepMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mounting: Option<DriverMounting>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<ProbeSpec>,
    /// Optional FIR filter ID when measuring a matched pair through convolution (X12).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fir: Option<String>,
    pub source: SourceMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic: Option<MicMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<ConditionsMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_of: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Live-capture provenance record (`measurements/Mxxxx/capture.yaml`, §3.3, X9).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct XoCaptureMeta {
    pub schema: String,
    pub measurement_id: String,
    pub started_utc: String,
    pub finished_utc: String,
    pub dac_device: String,
    pub mic_device: String,
    pub playback_rate_hz: u32,
    pub capture_rate_hz: u32,
    pub sweep_start_hz: f64,
    pub sweep_end_hz: f64,
    pub sweep_duration_s: f64,
    pub sweep_level_dbfs: f64,
    pub playback_gain_db: f64,
    pub tweeter_floor_clamped: bool,
    pub clipped_samples: usize,
    pub snr_db: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_clock_drift_ppm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_recording_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_recording_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xo_detail_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xo_detail_start_hz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xo_detail_end_hz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xo_detail_duration_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xo_detail_snr_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xo_detail_agreement_rms_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xo_detail_median_offset_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xo_detail_align_shift_samples: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xo_detail_recording_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xo_detail_recording_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acoustic_ref_channel: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log: Vec<String>,
}
