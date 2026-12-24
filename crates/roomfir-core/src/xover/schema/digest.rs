// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! `roomfir.xo_digest/1` (`digest.yaml`) and `curves.csv` schema types (§7.1–7.3).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::xover::schema::{MeasurementKind, Polarity, Side, TimingBasis};

pub const XO_DIGEST_SCHEMA: &str = "roomfir.xo_digest/1";
pub const DIGEST_VERSION: u32 = 2;

/// Response compactness control for MCP/CLI views (Goal G9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetailLevel {
    Brief,
    Normal,
    Full,
}

impl Default for DetailLevel {
    fn default() -> Self {
        Self::Normal
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfidenceLevel {
    High,
    Medium,
    Low,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BandVerdict {
    Good,
    Acceptable,
    NeedsWork,
    Bad,
    NotApplicable,
    InvalidData,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeatureType {
    Peak,
    Dip,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DigestAnalyzerMeta {
    pub roomfir: String,
    pub roomfir_commit: String,
    pub digest_version: u32,
    pub config_sha: String,
    pub source_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rew_index: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DigestQuality {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snr_db: Option<f64>,
    pub clipped_samples: usize,
    pub timing: TimingBasis,
    pub phase_comparable: bool,
    pub cal_state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_ms: Option<f64>,
    pub gate_valid_above_hz: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tweeter_floor_hz: Option<f64>,
    pub confidence: ConfidenceLevel,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BandwidthSummary {
    #[serde(default)]
    pub f6_low_hz: Option<f64>,
    #[serde(default)]
    pub f6_high_hz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpectralFeature {
    #[serde(rename = "type")]
    pub feature_type: FeatureType,
    pub f_hz: f64,
    pub magnitude_db: f64,
    pub q: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DigestResonance {
    pub f_hz: f64,
    pub excess_db: f64,
    pub bandwidth_oct: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BandDistortionSummary {
    pub thd_pct_mean: f64,
    pub thd_pct_max: f64,
    pub at_hz: f64,
    pub h2_dbc_mean: f64,
    pub h3_dbc_mean: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DigestDistortion {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_vrms: Option<f64>,
    #[serde(default)]
    pub by_band: BTreeMap<String, BandDistortionSummary>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DigestPhase {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub excess_gd_ms_by_band: BTreeMap<String, f64>,
    pub phase_ref: String,
}

/// Naked-driver characterization summary (§6.7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NakedDriverFacts {
    pub driver: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usable_band_hz: Option<[f64; 2]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub breakup_peaks: Vec<SpectralFeature>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fs_region_thd_max_pct: Option<f64>,
    /// Target acoustic slope minus naked response per band (what the network must do).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub required_network_db: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DigestFacts {
    pub ref_level_db: f64,
    pub bandwidth: BandwidthSummary,
    #[serde(default)]
    pub features: Vec<SpectralFeature>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resonances: Vec<DigestResonance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distortion: Option<DigestDistortion>,
    #[serde(default)]
    pub phase: DigestPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub naked: Option<NakedDriverFacts>,
    /// For `null_reverse` measurements: minimum smoothed level in the crossover band minus
    /// `ref_level_db` (relative dB, NOT raw dBFS) (C3-6, G3-8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub null_rel_ref_db: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReverseSumShape {
    DeepNarrow,
    DeepWide,
    Shallow,
    Double,
    Inverted,
    None,
}

/// Null-test metrics stored in the digest of `null_reverse` measurements (§6.4, X6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NullTestSummary {
    pub crossover: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired_sum: Option<String>,
    pub null_freq_hz: f64,
    pub null_depth_db: f64,
    pub null_width_oct: f64,
    pub null_offset_oct: f64,
    pub equiv_phase_error_deg: f64,
    pub shape: ReverseSumShape,
    pub quadrature_expected: bool,
    pub meets_target: Option<bool>,
    /// Sub-result: null depth meets `-min_null_depth_db` (and minimum not clipped at band edge) (C3-5, G3-3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth_ok: Option<bool>,
    /// Sub-result: `|null_offset_oct| <= tolerance_oct` (and minimum not clipped at band edge) (C3-5, G3-3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freq_ok: Option<bool>,
    /// Reference used for `null_depth_db`: `"paired_sum"` or `"band_edges"` (C3-6, G3-8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Crossover solo/sum analytics summary stored on involved digests (§6.5, X6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrossoverSummary {
    pub crossover: String,
    pub timing_basis: TimingBasis,
    pub acoustic_xo_hz: f64,
    pub level_at_xo_db: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slope_a_db_oct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slope_b_db_oct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slope_symmetry_db_oct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase_diff_at_xo_deg: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase_tracking_bw_oct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fitted_delay_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acoustic_offset_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summation_error_rms_db: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MaxDeviation {
    pub value_db: f64,
    pub at_hz: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BandMetrics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level_mean_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tilt_db_per_oct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev_rms_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_dev_db: Option<MaxDeviation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within_tolerance_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub null_depth_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thd_pct_max: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BandEvaluation {
    pub id: String,
    pub name: String,
    pub range_hz: [f64; 2],
    pub verdict: BandVerdict,
    #[serde(default)]
    pub metrics: BandMetrics,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DigestEvaluation {
    pub goals_sha: String,
    pub band_plan_sha: String,
    pub alignment_intent_sha: String,
    pub summary: String,
    #[serde(default)]
    pub bands: Vec<BandEvaluation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems_touched: Vec<String>,
}

/// Cached descriptive digest (`measurements/Mxxxx/digest.yaml`, §7.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct XoDigest {
    pub schema: String,
    pub measurement: String,
    pub side: Side,
    pub kind: MeasurementKind,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effective_polarity: BTreeMap<String, Polarity>,
    pub analyzer: DigestAnalyzerMeta,
    pub quality: DigestQuality,
    pub facts: DigestFacts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub null_test: Option<NullTestSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crossover_eval: Option<CrossoverSummary>,
    pub evaluation: DigestEvaluation,
}

/// One row of `measurements/Mxxxx/curves.csv` (1/48-oct grid, 10 Hz – 24 kHz, §7.2).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CurveRow {
    pub freq_hz: f64,
    pub spl_db: f64,
    pub spl_db_s6: f64,
    pub phase_deg: f64,
    pub minphase_deg: f64,
    pub phase_unwrapped_deg: f64,
    pub excess_gd_ms: f64,
    pub h2_dbc: Option<f64>,
    pub h3_dbc: Option<f64>,
    pub thd_pct: Option<f64>,
    pub noise_db: Option<f64>,
    pub valid: bool,
}

/// Compact resampled curves table stored alongside `digest.yaml` (§7.2).
#[derive(Debug, Clone, PartialEq)]
pub struct CurvesTable {
    pub phase_ref: String,
    pub rows: Vec<CurveRow>,
}

impl CurvesTable {
    /// Serialize to deterministic LF-only CSV with `# phase_ref:` metadata header.
    pub fn to_csv(&self) -> String {
        let mut out = String::with_capacity(self.rows.len() * 88 + 128);
        out.push_str(&format!("# phase_ref: {}\n", self.phase_ref));
        out.push_str("# spl_units: uncalibrated dBFS unless SPL-calibrated; use digest.null_test.null_depth_db (N-S) for null depth\n");
        out.push_str("freq_hz,spl_db,spl_db_s6,phase_deg,minphase_deg,phase_unwrapped_deg,excess_gd_ms,h2_dbc,h3_dbc,thd_pct,noise_db,valid\n");
        for r in &self.rows {
            let opt = |v: Option<f64>| -> String {
                match v {
                    Some(x) if x.is_finite() => format!("{x:.2}"),
                    _ => String::new(),
                }
            };
            out.push_str(&format!(
                "{:.2},{:.2},{:.2},{:.1},{:.1},{:.1},{:.3},{},{},{},{},{}\n",
                r.freq_hz,
                r.spl_db,
                r.spl_db_s6,
                r.phase_deg,
                r.minphase_deg,
                r.phase_unwrapped_deg,
                r.excess_gd_ms,
                opt(r.h2_dbc),
                opt(r.h3_dbc),
                opt(r.thd_pct),
                opt(r.noise_db),
                if r.valid { 1 } else { 0 }
            ));
        }
        out
    }

    /// Parse a `curves.csv` file back into a [`CurvesTable`].
    pub fn from_csv(text: &str) -> Result<Self, String> {
        let mut phase_ref = "own_peak".to_string();
        let mut rows = Vec::new();
        for (line_idx, raw_line) in text.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("# phase_ref:") {
                phase_ref = rest.trim().to_string();
                continue;
            }
            if line.starts_with('#') || line.starts_with("freq_hz,") {
                continue;
            }
            let cols: Vec<&str> = line.split(',').collect();
            if cols.len() != 12 {
                return Err(format!(
                    "curves.csv line {}: expected 12 columns, got {}",
                    line_idx + 1,
                    cols.len()
                ));
            }
            let pf = |idx: usize| -> Result<f64, String> {
                cols[idx]
                    .trim()
                    .parse::<f64>()
                    .map_err(|e| format!("curves.csv line {} col {idx}: {e}", line_idx + 1))
            };
            let p_opt = |idx: usize| -> Option<f64> {
                let s = cols[idx].trim();
                if s.is_empty() {
                    None
                } else {
                    s.parse::<f64>().ok()
                }
            };
            rows.push(CurveRow {
                freq_hz: pf(0)?,
                spl_db: pf(1)?,
                spl_db_s6: pf(2)?,
                phase_deg: pf(3)?,
                minphase_deg: pf(4)?,
                phase_unwrapped_deg: pf(5)?,
                excess_gd_ms: pf(6)?,
                h2_dbc: p_opt(7),
                h3_dbc: p_opt(8),
                thd_pct: p_opt(9),
                noise_db: p_opt(10),
                valid: cols[11].trim() == "1",
            });
        }
        Ok(Self { phase_ref, rows })
    }
}
