// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Left/right matching FIR convolution design from converged champion crossovers
//! (`xo_pair_fir`, Step X12, D12).
//!
//! After both sides have converged passive champion states, `design_pair_matching_fir` designs
//! a smooth **pair-matching** filter (NOT room correction) to remove residual driver/baffle
//! unit-to-unit spread:
//! - Defaults to matching toward the average of both sides (options: `average`, `left`, `right`).
//! - Averages multiple shared positions if present when `position` is omitted.
//! - Applies 1/6-oct smoothing to the normalized L/R difference (`smoothing_oct` configurable).
//! - Guards:
//!   1. Refuses on `suspected_network_fault` from the §7.7 decomposition (fix passively first!).
//!   2. Hard cap at `max_correction_db` (default `±3.0 dB`).
//!   3. No boost into acoustic nulls (narrow dips >= 6 dB below local shoulder clamped `<= 0 dB`).
//!   4. Tapered smoothly to `0 dB` below `max(gate_valid_above_hz, band_hz[0])` and above
//!      `band_hz[1]` (exact ultrasonic unity C7).
//! - Synthesizes minimum-phase (default, reusing `design::synthesize::synthesize_channel_min_phase`)
//!   or linear-phase FIRs, exports `fir/<id>/{left,right}.wav`, `stereo_384000.f64.wav`,
//!   `stereo_352800.f64.wav`, and `fir.yaml`, plus a predicted post-correction pair report and
//!   before-vs-after verification for `fir: <id>` summed imports.

use std::f64::consts::{PI, SQRT_2};
use std::fs;

use audiophile_player_dsp::convolution::{
    WavOutputFormat, measure_stereo_ir_gains, write_stereo_wav,
};
use realfft::RealFftPlanner;
use realfft::num_complex::Complex64;
use serde::{Deserialize, Serialize};

use crate::analysis::db_to_mag;
use crate::analysis::smoothing::smooth_fractional_octave;
use crate::design::kirkeby::CorrectionCurve;
use crate::design::synthesize::synthesize_channel_min_phase;
use crate::xover::bands::derive_band_plan;
use crate::xover::capture::encode_mono_f32_wav_bytes;
use crate::xover::digest::{compute_and_store_digest, load_curves, load_digest};
use crate::xover::ingest::list_measurements;
use crate::xover::pair::analyze_pair_match_readonly;
use crate::xover::provenance::{
    JournalEvent, ROOMFIR_GIT_SHA, now_utc_iso8601, sha256_bytes, validate_xo_id,
};
use crate::xover::repo::auto_commit_project;
use crate::xover::schema::{AuthorKind, CurvesTable, MeasurementKind, Side, XoDigest};
use crate::xover::store::{ProjectLock, StoreMutation, XoProjectStore, atomic_write_str};

pub const XO_PAIR_FIR_SCHEMA: &str = "roomfir.xo_pair_fir/1";

/// Which target response the pair-matching FIR converges toward (D12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairFirTargetMode {
    /// Correct both sides half-way toward their power average (default; smallest per-channel gain).
    #[default]
    Average,
    /// Match Right to Left (Left = unity).
    Left,
    /// Match Left to Right (Right = unity).
    Right,
}

/// Request parameters for `xo_pair_fir`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairFirRequest {
    #[serde(default)]
    pub left_state: Option<String>,
    #[serde(default)]
    pub right_state: Option<String>,
    /// Optional single position; if omitted, averages all shared positions present for both champions.
    #[serde(default)]
    pub position: Option<String>,
    /// Requested correction frequency band `[f_lo, f_hi]` in Hz (default `[150, 18000]`).
    #[serde(default = "default_band_hz")]
    pub band_hz: [f64; 2],
    /// Hard absolute gain cap per channel in dB (default `3.0` dB).
    #[serde(default = "default_max_corr_db")]
    pub max_correction_db: f64,
    /// Fractional-octave smoothing width applied to L/R diff (default `1/6` oct).
    #[serde(default = "default_smoothing_oct")]
    pub smoothing_oct: f64,
    #[serde(default)]
    pub target_mode: PairFirTargetMode,
    /// Minimum-phase default (`false`); set `true` for symmetric linear-phase matching FIR.
    #[serde(default)]
    pub linear_phase: bool,
    /// FIR tap count at 8fS (power of two in `[4096, 65536]`, default `16384`).
    #[serde(default = "default_taps")]
    pub taps: usize,
    /// Explicitly bypass the suspected-network-fault refusal guard (default `false`).
    #[serde(default)]
    pub force_ignore_network_fault: bool,
    /// Explicitly bypass the in-band FIR-friendliness refusal guard (default `false`, D3-6).
    #[serde(default)]
    pub force_ignore_fir_friendliness: bool,
}

fn default_band_hz() -> [f64; 2] {
    [150.0, 18_000.0]
}
fn default_max_corr_db() -> f64 {
    3.0
}
fn default_smoothing_oct() -> f64 {
    1.0 / 6.0
}
fn default_taps() -> usize {
    16_384
}

impl Default for PairFirRequest {
    fn default() -> Self {
        Self {
            left_state: None,
            right_state: None,
            position: None,
            band_hz: default_band_hz(),
            max_correction_db: default_max_corr_db(),
            smoothing_oct: default_smoothing_oct(),
            target_mode: PairFirTargetMode::Average,
            linear_phase: false,
            taps: default_taps(),
            force_ignore_network_fault: false,
            force_ignore_fir_friendliness: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairFirBandPrediction {
    pub id: String,
    pub range_hz: [f64; 2],
    pub before_rms_db: f64,
    pub after_rms_db: f64,
    pub max_applied_corr_db: f64,
}

/// Persisted `fir/<id>/fir.yaml` manifest + predicted post-correction report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairFirManifest {
    pub schema: String,
    pub id: String,
    pub created_utc: String,
    pub roomfir_commit: String,
    pub left_state: String,
    pub right_state: String,
    pub positions_used: Vec<String>,
    pub left_measurements: Vec<String>,
    pub right_measurements: Vec<String>,
    pub digest_versions: Vec<String>,
    pub target_mode: PairFirTargetMode,
    pub linear_phase: bool,
    pub taps: usize,
    pub requested_band_hz: [f64; 2],
    pub effective_band_hz: [f64; 2],
    pub max_correction_db: f64,
    pub smoothing_oct: f64,
    pub applied_max_boost_db: f64,
    pub applied_max_cut_db: f64,
    pub null_guarded_bins: usize,
    pub before_inband_rms_db: f64,
    pub predicted_after_inband_rms_db: f64,
    pub bands: Vec<PairFirBandPrediction>,
    pub gc_384k_db: f64,
    pub files: PairFirFiles,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairFirFiles {
    pub left_wav: String,
    pub right_wav: String,
    pub stereo_384000_wav: String,
    pub stereo_352800_wav: String,
    pub stereo_384000_sha256: String,
    pub stereo_352800_sha256: String,
}

/// Before-vs-after verification summary for `summed` measurements tagged `fir: <id>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairFirVerificationReport {
    pub fir_id: String,
    pub position: String,
    pub before_rms_db: f64,
    pub measured_after_rms_db: f64,
    pub left_verified_measurement: String,
    pub right_verified_measurement: String,
    pub improved: bool,
    pub summary: String,
}

/// Design, guard, synthesize, and export L/R pair-matching FIR filters into `fir/<id>/` (X12, D12).
pub fn design_pair_matching_fir(
    store: &XoProjectStore,
    req: &PairFirRequest,
    actor: AuthorKind,
) -> Result<StoreMutation<PairFirManifest>, String> {
    if !req.max_correction_db.is_finite()
        || req.max_correction_db <= 0.0
        || req.max_correction_db > 12.0
    {
        return Err(format!(
            "invalid max_correction_db {:.2} (must be in (0, 12.0])",
            req.max_correction_db
        ));
    }
    if !req.band_hz[0].is_finite()
        || !req.band_hz[1].is_finite()
        || req.band_hz[0] <= 0.0
        || req.band_hz[1] <= req.band_hz[0]
    {
        return Err(format!("invalid band_hz {:?}", req.band_hz));
    }
    if !req.smoothing_oct.is_finite() || req.smoothing_oct <= 0.0 || req.smoothing_oct > 4.0 {
        return Err(format!(
            "invalid smoothing_oct {} (must be finite and in (0, 4.0])",
            req.smoothing_oct
        ));
    }
    if req.taps < 4_096 || !req.taps.is_power_of_two() || req.taps > 65_536 {
        return Err(format!(
            "invalid taps {} (must be a power of two in [4096, 65536])",
            req.taps
        ));
    }

    let project = store.load_project()?;
    let left_state = req
        .left_state
        .clone()
        .or_else(|| project.champion_state.get(&Side::Left).cloned().flatten())
        .or_else(|| project.active_state.get(&Side::Left).cloned().flatten())
        .ok_or_else(|| "no champion or active state on left side".to_string())?;
    let right_state = req
        .right_state
        .clone()
        .or_else(|| project.champion_state.get(&Side::Right).cloned().flatten())
        .or_else(|| project.active_state.get(&Side::Right).cloned().flatten())
        .ok_or_else(|| "no champion or active state on right side".to_string())?;

    // Determine positions to average
    let all_meas = list_measurements(store)?;
    let positions: Vec<String> = if let Some(ref p) = req.position {
        vec![p.clone()]
    } else {
        let mut l_pos: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut r_pos: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for m in &all_meas {
            if m.kind == MeasurementKind::Summed && m.fir.is_none() {
                if m.side == Side::Left && m.state.as_deref() == Some(left_state.as_str()) {
                    l_pos.insert(m.position.clone());
                } else if m.side == Side::Right && m.state.as_deref() == Some(right_state.as_str())
                {
                    r_pos.insert(m.position.clone());
                }
            }
        }
        let shared: Vec<String> = l_pos.intersection(&r_pos).cloned().collect();
        if shared.is_empty() {
            vec![
                project
                    .measurement
                    .default_position
                    .clone()
                    .unwrap_or_else(|| "P1".to_string()),
            ]
        } else {
            shared
        }
    };

    // Guard 1: Check §7.7 network-fault decomposition AND FIR-friendliness across ALL selected
    // positions using read-only analysis so refused requests never leave side-effect commits (D-13, D-16, D2-6).
    let mut design_warnings: Vec<String> = Vec::new();
    for pos in &positions {
        let pair_check = analyze_pair_match_readonly(
            store,
            MeasurementKind::Summed,
            pos,
            Some(&left_state),
            Some(&right_state),
            actor,
        )?;
        if pair_check.suspected_network_fault && !req.force_ignore_network_fault {
            return Err(format!(
                "Refusing to design L/R matching FIR: suspected passive network fault detected at '{pos}' between {left_state} and {right_state} ({}). Fix the passive crossover discrepancy first, or pass force_ignore_network_fault=true to override.",
                pair_check.summary
            ));
        }
        let has_decomp = pair_check
            .bands
            .iter()
            .any(|b| b.delta_network_rms_db.is_some());
        if !has_decomp {
            design_warnings.push(format!(
                "network-fault decomposition could not run at '{pos}' (missing solo/naked driver measurements); verify passive crossover wiring manually"
            ));
        }
    }

    // Collect latest comparable non-FIR summed measurements across selected positions (numeric ID order, D-25)
    let mut left_meas_ids = Vec::new();
    let mut right_meas_ids = Vec::new();
    let mut left_curves_list: Vec<CurvesTable> = Vec::new();
    let mut right_curves_list: Vec<CurvesTable> = Vec::new();
    let mut digest_versions = Vec::new();
    let mut max_gate_valid_hz = 20.0_f64;
    let meas_num_key = |id: &str| -> u64 {
        id.strip_prefix('M')
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
    };

    for pos in &positions {
        let ml = all_meas
            .iter()
            .filter(|m| {
                m.side == Side::Left
                    && m.state.as_deref() == Some(left_state.as_str())
                    && m.kind == MeasurementKind::Summed
                    && m.position == *pos
                    && m.fir.is_none()
            })
            .max_by(|a, b| {
                meas_num_key(&a.id)
                    .cmp(&meas_num_key(&b.id))
                    .then_with(|| a.id.cmp(&b.id))
            })
            .ok_or_else(|| format!("no summed measurement for left {left_state} at '{pos}'"))?;
        let mr = all_meas
            .iter()
            .filter(|m| {
                m.side == Side::Right
                    && m.state.as_deref() == Some(right_state.as_str())
                    && m.kind == MeasurementKind::Summed
                    && m.position == *pos
                    && m.fir.is_none()
            })
            .max_by(|a, b| {
                meas_num_key(&a.id)
                    .cmp(&meas_num_key(&b.id))
                    .then_with(|| a.id.cmp(&b.id))
            })
            .ok_or_else(|| format!("no summed measurement for right {right_state} at '{pos}'"))?;

        let (dl, cl) = ensure_digest_and_curves(store, &ml.id, actor)?;
        let (dr, cr) = ensure_digest_and_curves(store, &mr.id, actor)?;
        max_gate_valid_hz = max_gate_valid_hz
            .max(dl.quality.gate_valid_above_hz)
            .max(dr.quality.gate_valid_above_hz);
        left_meas_ids.push(ml.id.clone());
        right_meas_ids.push(mr.id.clone());
        digest_versions.push(format!("{}:v{}", ml.id, dl.analyzer.digest_version));
        digest_versions.push(format!("{}:v{}", mr.id, dr.analyzer.digest_version));
        left_curves_list.push(cl);
        right_curves_list.push(cr);
    }

    // D-29: bound by minimum curve length across all positions so a shorter curve table never panics
    let n = left_curves_list
        .iter()
        .chain(right_curves_list.iter())
        .map(|c| c.rows.len())
        .min()
        .unwrap_or(0);
    if n == 0 {
        return Err("pair FIR design requires non-empty measurement curves".to_string());
    }
    let freqs: Vec<f64> = left_curves_list[0].rows[..n]
        .iter()
        .map(|r| r.freq_hz)
        .collect();
    let mut l_avg = vec![0.0_f64; n];
    let mut r_avg = vec![0.0_f64; n];
    let mut valid_mask = vec![true; n];
    let n_pos_f = left_curves_list.len() as f64;
    for i in 0..n {
        for k in 0..left_curves_list.len() {
            l_avg[i] += left_curves_list[k].rows[i].spl_db / n_pos_f;
            r_avg[i] += right_curves_list[k].rows[i].spl_db / n_pos_f;
            valid_mask[i] &=
                left_curves_list[k].rows[i].valid && right_curves_list[k].rows[i].valid;
        }
    }

    // Normalize broadband L-R offset on reference band
    let ref_band = project.goals.target.ref_band_hz;
    let mut ref_diffs = Vec::new();
    for i in 0..n {
        if valid_mask[i] && freqs[i] >= ref_band[0] && freqs[i] <= ref_band[1] {
            ref_diffs.push(l_avg[i] - r_avg[i]);
        }
    }
    let level_offset = if ref_diffs.is_empty() {
        0.0
    } else {
        ref_diffs.iter().sum::<f64>() / ref_diffs.len() as f64
    };
    let raw_diff: Vec<f64> = (0..n)
        .map(|i| (l_avg[i] - r_avg[i]) - level_offset)
        .collect();

    // Smooth L-R difference (default 1/6 oct)
    let smoothed_diff =
        smooth_fractional_octave(&freqs, &raw_diff, req.smoothing_oct.max(1.0 / 24.0))?;

    // Guard 2: Effective band respects gate_valid_above_hz floor
    let eff_lo = req.band_hz[0].max(max_gate_valid_hz);
    let eff_hi = req.band_hz[1].min(20_000.0);
    if eff_hi <= eff_lo * 1.1 {
        return Err(format!(
            "effective correction band [{eff_lo:.0}, {eff_hi:.0}] Hz is empty after gate-validity floor ({max_gate_valid_hz:.0} Hz)"
        ));
    }

    // Guard 2b (D3-6): Evaluate FIR-friendliness strictly INSIDE the effective correction band
    // `[eff_lo, eff_hi]` (not on out-of-band 19 kHz dispersion or sub-gate LF differences).
    let per_channel_scale = match req.target_mode {
        PairFirTargetMode::Average => 0.5,
        PairFirTargetMode::Left | PairFirTargetMode::Right => 1.0,
    };
    let inband_peak_needed_db = (0..n)
        .filter(|&i| valid_mask[i] && freqs[i] >= eff_lo && freqs[i] <= eff_hi)
        .map(|i| smoothed_diff[i].abs() * per_channel_scale)
        .fold(0.0_f64, f64::max);
    let max_needed_delta_db = (0..n)
        .filter(|&i| valid_mask[i] && freqs[i] >= eff_lo && freqs[i] <= eff_hi)
        .map(|i| smoothed_diff[i].abs())
        .fold(0.0_f64, f64::max);
    if max_needed_delta_db > req.max_correction_db.max(3.0)
        && inband_peak_needed_db > req.max_correction_db * 0.99
        && !req.force_ignore_fir_friendliness
        && !req.force_ignore_network_fault
    {
        return Err(format!(
            "Refusing to design L/R matching FIR: in-band [{eff_lo:.0}-{eff_hi:.0} Hz] L/R mismatch is NOT FIR-friendly (peak |L-R|={max_needed_delta_db:.2} dB requires {:.2} dB/ch > {:.2} dB FIR cap). Fix the underlying discrepancy first, or pass force_ignore_fir_friendliness=true to override.",
            inband_peak_needed_db, req.max_correction_db
        ));
    }

    // Guard 3: Detect deep narrow nulls (>= 6 dB below 1-oct local baseline) on either channel
    let l_base = smooth_fractional_octave(&freqs, &l_avg, 1.0)?;
    let r_base = smooth_fractional_octave(&freqs, &r_avg, 1.0)?;
    let l_is_null: Vec<bool> = (0..n).map(|i| l_avg[i] - l_base[i] <= -6.0).collect();
    let r_is_null: Vec<bool> = (0..n).map(|i| r_avg[i] - r_base[i] <= -6.0).collect();

    // Compute per-channel target correction curves with taper, no-boost-into-nulls, and ±cap guards
    let mut corr_l_db = vec![0.0_f64; n];
    let mut corr_r_db = vec![0.0_f64; n];
    let mut null_guarded_bins = 0usize;
    let mut max_boost = 0.0_f64;
    let mut max_cut = 0.0_f64;

    for i in 0..n {
        if !valid_mask[i] {
            continue;
        }
        let f = freqs[i];
        let win = band_taper_window(f, eff_lo, eff_hi);
        if win <= 0.0 {
            continue;
        }
        let d = smoothed_diff[i] * win; // L_norm - R_norm
        let (mut cl, mut cr) = match req.target_mode {
            PairFirTargetMode::Average => (-0.5 * d, 0.5 * d),
            PairFirTargetMode::Left => (0.0, d),
            PairFirTargetMode::Right => (-d, 0.0),
        };
        if cl > 0.0 && l_is_null[i] {
            cl = 0.0;
            null_guarded_bins += 1;
        }
        if cr > 0.0 && r_is_null[i] {
            cr = 0.0;
            null_guarded_bins += 1;
        }
        cl = cl.clamp(-req.max_correction_db, req.max_correction_db);
        cr = cr.clamp(-req.max_correction_db, req.max_correction_db);

        max_boost = max_boost.max(cl).max(cr);
        max_cut = max_cut.min(cl).min(cr);
        corr_l_db[i] = cl;
        corr_r_db[i] = cr;
    }

    // Build CorrectionCurve structs for synthesis (reusing roomfir's audited synthesizer!)
    let curve_l = CorrectionCurve {
        freqs_hz: freqs.clone(),
        correction_db: corr_l_db.clone(),
        correction_linear: corr_l_db.iter().map(|&d| db_to_mag(d)).collect(),
        predicted_db: (0..n).map(|i| l_avg[i] + corr_l_db[i]).collect(),
        effective_boost_cap_db: vec![req.max_correction_db; n],
        max_boost_db: max_boost,
        max_cut_db: max_cut,
        subsonic_hpf_hz: None,
        modal_notches: Vec::new(),
        modal_notches_db: vec![0.0; n],
    };
    let curve_r = CorrectionCurve {
        freqs_hz: freqs.clone(),
        correction_db: corr_r_db.clone(),
        correction_linear: corr_r_db.iter().map(|&d| db_to_mag(d)).collect(),
        predicted_db: (0..n).map(|i| r_avg[i] + corr_r_db[i]).collect(),
        effective_boost_cap_db: vec![req.max_correction_db; n],
        max_boost_db: max_boost,
        max_cut_db: max_cut,
        subsonic_hpf_hz: None,
        modal_notches: Vec::new(),
        modal_notches_db: vec![0.0; n],
    };

    // Headroom normalization so neither channel exceeds 0.0 dB peak digital gain
    let global_gain_db = -max_boost.max(0.0);

    let (ir_l_384, ir_r_384) = synthesize_pair_at_rate(
        &curve_l,
        &curve_r,
        384_000,
        req.taps,
        global_gain_db,
        req.linear_phase,
    )?;
    let (ir_l_352, ir_r_352) = synthesize_pair_at_rate(
        &curve_l,
        &curve_r,
        352_800,
        req.taps,
        global_gain_db,
        req.linear_phase,
    )?;
    let (ir_l_48, ir_r_48) = synthesize_pair_at_rate(
        &curve_l,
        &curve_r,
        48_000,
        (req.taps / 4).clamp(4_096, 16_384),
        global_gain_db,
        req.linear_phase,
    )?;

    let gains_384 = measure_stereo_ir_gains(&ir_l_384, &ir_r_384)
        .map_err(|e| format!("measure_stereo_ir_gains failed: {e}"))?;

    // Compute predicted before vs after L/R match error inside [eff_lo, eff_hi]
    let (before_rms, after_rms) = compute_before_after_rms(
        &freqs,
        &raw_diff,
        &corr_l_db,
        &corr_r_db,
        &valid_mask,
        eff_lo,
        eff_hi,
    );

    let bands_spec = derive_band_plan(&project);
    let mut band_preds = Vec::new();
    for b in &bands_spec {
        let lo = b.range_hz[0].max(eff_lo);
        let hi = b.range_hz[1].min(eff_hi);
        if hi <= lo {
            continue;
        }
        let (br, ar) = compute_before_after_rms(
            &freqs,
            &raw_diff,
            &corr_l_db,
            &corr_r_db,
            &valid_mask,
            lo,
            hi,
        );
        let mut max_c = 0.0_f64;
        for i in 0..n {
            if valid_mask[i] && freqs[i] >= lo && freqs[i] <= hi {
                max_c = max_c.max(corr_l_db[i].abs()).max(corr_r_db[i].abs());
            }
        }
        band_preds.push(PairFirBandPrediction {
            id: b.id.clone(),
            range_hz: [round1(lo), round1(hi)],
            before_rms_db: round2(br),
            after_rms_db: round2(ar),
            max_applied_corr_db: round2(max_c),
        });
    }

    // Write fir/<id>/{left,right}.wav, stereo_384000.f64.wav, stereo_352800.f64.wav, fir.yaml
    let lock = ProjectLock::acquire(store.root())?;
    let fir_id = store.allocate_id_unlocked("fir", 'F', 4)?;
    let fir_dir = store.root().join("fir").join(&fir_id);
    fs::create_dir_all(&fir_dir)
        .map_err(|e| format!("create fir dir '{}': {e}", fir_dir.display()))?;

    let left_wav_path = fir_dir.join("left.wav");
    let right_wav_path = fir_dir.join("right.wav");
    let st384_path = fir_dir.join("stereo_384000.f64.wav");
    let st352_path = fir_dir.join("stereo_352800.f64.wav");

    let left_wav_bytes =
        encode_mono_f32_wav_bytes(48_000, &ir_l_48).map_err(|e| format!("encode left.wav: {e}"))?;
    let right_wav_bytes = encode_mono_f32_wav_bytes(48_000, &ir_r_48)
        .map_err(|e| format!("encode right.wav: {e}"))?;
    fs::write(&left_wav_path, left_wav_bytes).map_err(|e| format!("write left.wav: {e}"))?;
    fs::write(&right_wav_path, right_wav_bytes).map_err(|e| format!("write right.wav: {e}"))?;
    write_stereo_wav(
        &st384_path,
        384_000,
        &ir_l_384,
        &ir_r_384,
        WavOutputFormat::Float64,
    )
    .map_err(|e| format!("write stereo_384000.f64.wav: {e}"))?;
    write_stereo_wav(
        &st352_path,
        352_800,
        &ir_l_352,
        &ir_r_352,
        WavOutputFormat::Float64,
    )
    .map_err(|e| format!("write stereo_352800.f64.wav: {e}"))?;

    let sha384 = sha256_bytes(&fs::read(&st384_path).map_err(|e| format!("read 384k wav: {e}"))?);
    let sha352 = sha256_bytes(&fs::read(&st352_path).map_err(|e| format!("read 352k wav: {e}"))?);

    let summary = format!(
        "Designed L/R matching FIR {fir_id} ({left_state} vs {right_state}, [{eff_lo:.0}-{eff_hi:.0}] Hz, cap +/-{:.1} dB): predicted in-band L/R RMS {:.2} dB -> {:.2} dB (max boost {:+.2} dB, max cut {:+.2} dB, {} null-guarded bin(s)).",
        req.max_correction_db, before_rms, after_rms, max_boost, max_cut, null_guarded_bins
    );

    let manifest = PairFirManifest {
        schema: XO_PAIR_FIR_SCHEMA.to_string(),
        id: fir_id.clone(),
        created_utc: now_utc_iso8601(),
        roomfir_commit: ROOMFIR_GIT_SHA.to_string(),
        left_state,
        right_state,
        positions_used: positions,
        left_measurements: left_meas_ids,
        right_measurements: right_meas_ids,
        digest_versions,
        target_mode: req.target_mode,
        linear_phase: req.linear_phase,
        taps: req.taps,
        requested_band_hz: req.band_hz,
        effective_band_hz: [round1(eff_lo), round1(eff_hi)],
        max_correction_db: req.max_correction_db,
        smoothing_oct: round3(req.smoothing_oct),
        applied_max_boost_db: round2(max_boost),
        applied_max_cut_db: round2(max_cut),
        null_guarded_bins,
        before_inband_rms_db: round2(before_rms),
        predicted_after_inband_rms_db: round2(after_rms),
        bands: band_preds,
        gc_384k_db: round3(gains_384.max_boost_db),
        files: PairFirFiles {
            left_wav: format!("fir/{fir_id}/left.wav"),
            right_wav: format!("fir/{fir_id}/right.wav"),
            stereo_384000_wav: format!("fir/{fir_id}/stereo_384000.f64.wav"),
            stereo_352800_wav: format!("fir/{fir_id}/stereo_352800.f64.wav"),
            stereo_384000_sha256: sha384,
            stereo_352800_sha256: sha352,
        },
        summary,
    };

    let yaml = serde_yaml::to_string(&manifest).map_err(|e| format!("serialize fir.yaml: {e}"))?;
    atomic_write_str(&fir_dir.join("fir.yaml"), &yaml)?;
    store.append_journal_unlocked(&JournalEvent::new(
        "pair_fir_designed",
        actor,
        None,
        Some(fir_id.clone()),
        manifest.summary.clone(),
    ))?;
    let commit = auto_commit_project(
        store.root(),
        store.slug(),
        &format!(
            "pair FIR {fir_id} ({:.2} -> {:.2} dB RMS)",
            before_rms, after_rms
        ),
        actor,
    );
    drop(lock);
    let mut warnings = design_warnings;
    if let Some(w) = commit.warning.clone() {
        warnings.push(w);
    }
    Ok(StoreMutation {
        value: manifest,
        commit,
        warnings,
    })
}

/// Verify a designed pair-matching FIR (`fir/<id>/fir.yaml`) against measured `summed` responses
/// imported with `fir: <id>` on both left and right sides (§11 X12).
pub fn verify_pair_fir(
    store: &XoProjectStore,
    fir_id: &str,
    position_override: Option<&str>,
    actor: AuthorKind,
) -> Result<PairFirVerificationReport, String> {
    validate_xo_id(fir_id)?;
    let project = store.load_project()?;
    let manifest_path = store.root().join("fir").join(fir_id).join("fir.yaml");
    let text = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("read '{}': {e}", manifest_path.display()))?;
    let manifest: PairFirManifest =
        serde_yaml::from_str(&text).map_err(|e| format!("parse fir.yaml: {e}"))?;
    let position = position_override
        .map(String::from)
        .or_else(|| manifest.positions_used.first().cloned())
        .unwrap_or_else(|| "P1".to_string());

    let all = list_measurements(store)?;
    let meas_num_key = |id: &str| -> u64 {
        id.strip_prefix('M')
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
    };
    let ml = all
        .iter()
        .filter(|m| {
            m.side == Side::Left
                && m.kind == MeasurementKind::Summed
                && m.position == position
                && m.fir.as_deref() == Some(fir_id)
        })
        .max_by(|a, b| {
            meas_num_key(&a.id)
                .cmp(&meas_num_key(&b.id))
                .then_with(|| a.id.cmp(&b.id))
        })
        .ok_or_else(|| {
            format!("no left summed measurement tagged fir='{fir_id}' at '{position}'")
        })?;
    let mr = all
        .iter()
        .filter(|m| {
            m.side == Side::Right
                && m.kind == MeasurementKind::Summed
                && m.position == position
                && m.fir.as_deref() == Some(fir_id)
        })
        .max_by(|a, b| {
            meas_num_key(&a.id)
                .cmp(&meas_num_key(&b.id))
                .then_with(|| a.id.cmp(&b.id))
        })
        .ok_or_else(|| {
            format!("no right summed measurement tagged fir='{fir_id}' at '{position}'")
        })?;

    let (_, cl) = ensure_digest_and_curves(store, &ml.id, actor)?;
    let (_, cr) = ensure_digest_and_curves(store, &mr.id, actor)?;

    // D-2: Use the EXACT same reference-band normalization convention as design_pair_matching_fir
    // (NOT mean-removed in-band std-dev!), and compute before_rms at the same position when available.
    let ref_band = project.goals.target.ref_band_hz;
    let after_rms =
        compute_ref_normalized_inband_rms(&cl, &cr, ref_band, manifest.effective_band_hz);

    // Recompute before_rms at the same `position` if pre-FIR measurements exist for this position.
    let before_rms = if let (Some(pos_idx), Some(l_id), Some(r_id)) = (
        manifest.positions_used.iter().position(|p| p == &position),
        manifest
            .positions_used
            .iter()
            .position(|p| p == &position)
            .and_then(|i| manifest.left_measurements.get(i)),
        manifest
            .positions_used
            .iter()
            .position(|p| p == &position)
            .and_then(|i| manifest.right_measurements.get(i)),
    ) {
        let _ = pos_idx;
        if let (Ok((_, bl)), Ok((_, br))) = (
            ensure_digest_and_curves(store, l_id, actor),
            ensure_digest_and_curves(store, r_id, actor),
        ) {
            compute_ref_normalized_inband_rms(&bl, &br, ref_band, manifest.effective_band_hz)
        } else {
            manifest.before_inband_rms_db
        }
    } else {
        manifest.before_inband_rms_db
    };

    // Require genuine reduction (>= 0.05 dB) so unchanged curves report improved=false (D-2).
    let improved = after_rms + 0.05 < before_rms;
    let summary = format!(
        "Verified pair FIR {fir_id} at {position} ({} vs {}): L/R in-band RMS {:.2} dB -> {:.2} dB (improved={improved}).",
        ml.id, mr.id, before_rms, after_rms
    );
    Ok(PairFirVerificationReport {
        fir_id: fir_id.to_string(),
        position,
        before_rms_db: round2(before_rms),
        measured_after_rms_db: round2(after_rms),
        left_verified_measurement: ml.id.clone(),
        right_verified_measurement: mr.id.clone(),
        improved,
        summary,
    })
}

fn compute_ref_normalized_inband_rms(
    cl: &CurvesTable,
    cr: &CurvesTable,
    ref_band: [f64; 2],
    eff_band: [f64; 2],
) -> f64 {
    let mut ref_diffs = Vec::new();
    for (a, b) in cl.rows.iter().zip(cr.rows.iter()) {
        if a.valid && b.valid && a.freq_hz >= ref_band[0] && a.freq_hz <= ref_band[1] {
            ref_diffs.push(a.spl_db - b.spl_db);
        }
    }
    let ref_off = if ref_diffs.is_empty() {
        0.0
    } else {
        ref_diffs.iter().sum::<f64>() / ref_diffs.len() as f64
    };
    let mut sq = 0.0_f64;
    let mut cnt = 0usize;
    for (a, b) in cl.rows.iter().zip(cr.rows.iter()) {
        if a.valid && b.valid && a.freq_hz >= eff_band[0] && a.freq_hz <= eff_band[1] {
            let d = (a.spl_db - b.spl_db) - ref_off;
            sq += d * d;
            cnt += 1;
        }
    }
    if cnt == 0 {
        0.0
    } else {
        (sq / cnt as f64).sqrt()
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn synthesize_pair_at_rate(
    curve_l: &CorrectionCurve,
    curve_r: &CorrectionCurve,
    target_rate_hz: u32,
    taps: usize,
    global_gain_db: f64,
    linear_phase: bool,
) -> Result<(Vec<f64>, Vec<f64>), String> {
    if !linear_phase {
        let (l, _, _) = synthesize_channel_min_phase(
            curve_l,
            48_000,
            target_rate_hz,
            taps,
            0.0,
            global_gain_db,
        )?;
        let (r, _, _) = synthesize_channel_min_phase(
            curve_r,
            48_000,
            target_rate_hz,
            taps,
            0.0,
            global_gain_db,
        )?;
        return Ok((l, r));
    }
    let l = synthesize_linear_phase_fir(curve_l, target_rate_hz, taps, global_gain_db)?;
    let r = synthesize_linear_phase_fir(curve_r, target_rate_hz, taps, global_gain_db)?;
    Ok((l, r))
}

fn synthesize_linear_phase_fir(
    corr: &CorrectionCurve,
    target_rate_hz: u32,
    taps: usize,
    global_gain_db: f64,
) -> Result<Vec<f64>, String> {
    let fs = f64::from(target_rate_hz);
    let half = taps / 2;
    let bin_hz = fs / (taps as f64);
    let mut spec = vec![Complex64::new(0.0, 0.0); half + 1];
    let g_lin = db_to_mag(global_gain_db);
    let f_min = corr.freqs_hz[0];
    let f_max = *corr.freqs_hz.last().unwrap_or(&20_000.0);

    for (k, slot) in spec.iter_mut().enumerate() {
        let f = (k as f64) * bin_hz;
        let db = if f <= f_min || f >= f_max {
            0.0
        } else {
            let idx = corr
                .freqs_hz
                .partition_point(|&v| v < f)
                .saturating_sub(1)
                .min(corr.freqs_hz.len() - 2);
            let t = ((f / corr.freqs_hz[idx]).ln()
                / (corr.freqs_hz[idx + 1] / corr.freqs_hz[idx])
                    .ln()
                    .max(1e-12))
            .clamp(0.0, 1.0);
            corr.correction_db[idx] + t * (corr.correction_db[idx + 1] - corr.correction_db[idx])
        };
        let mag = db_to_mag(db) * g_lin;
        // Linear phase centered at taps/2: exp(-j * pi * k) = (-1)^k
        let sign = if k % 2 == 0 { 1.0 } else { -1.0 };
        *slot = Complex64::new(mag * sign, 0.0);
    }
    let mut planner = RealFftPlanner::<f64>::new();
    let c2r = planner.plan_fft_inverse(taps);
    let mut ir = vec![0.0_f64; taps];
    c2r.process(&mut spec, &mut ir)
        .map_err(|e| format!("linear-phase IFFT failed: {e}"))?;
    let inv_n = 1.0 / (taps as f64);
    for (n, v) in ir.iter_mut().enumerate() {
        let w = 0.5 * (1.0 - (2.0 * PI * (n as f64) / ((taps - 1) as f64)).cos());
        *v *= inv_n * w;
    }
    Ok(ir)
}

/// Smooth cosine taper strictly INSIDE `[eff_lo, eff_hi]` so zero correction is applied below
/// `gate_valid_above_hz` (`eff_lo`) or above `eff_hi` (D-17).
fn band_taper_window(f: f64, eff_lo: f64, eff_hi: f64) -> f64 {
    if f <= eff_lo || f >= eff_hi {
        return 0.0;
    }
    let lo_full = (eff_lo * SQRT_2).min((eff_lo * eff_hi).sqrt());
    let hi_full = (eff_hi * 0.87).max(lo_full);
    let w_lo = if f < lo_full && lo_full > eff_lo {
        let t = ((f / eff_lo).ln() / (lo_full / eff_lo).ln()).clamp(0.0, 1.0);
        0.5 * (1.0 - (PI * t).cos())
    } else {
        1.0
    };
    let w_hi = if f > hi_full && eff_hi > hi_full {
        let t = ((eff_hi / f).ln() / (eff_hi / hi_full).ln()).clamp(0.0, 1.0);
        0.5 * (1.0 - (PI * t).cos())
    } else {
        1.0
    };
    w_lo * w_hi
}

fn compute_before_after_rms(
    freqs: &[f64],
    raw_diff: &[f64],
    corr_l: &[f64],
    corr_r: &[f64],
    valid: &[bool],
    f_lo: f64,
    f_hi: f64,
) -> (f64, f64) {
    let mut b_sq = 0.0_f64;
    let mut a_sq = 0.0_f64;
    let mut cnt = 0usize;
    for i in 0..freqs.len() {
        if valid[i] && freqs[i] >= f_lo && freqs[i] <= f_hi {
            let d_before = raw_diff[i];
            let d_after = d_before + corr_l[i] - corr_r[i];
            b_sq += d_before * d_before;
            a_sq += d_after * d_after;
            cnt += 1;
        }
    }
    if cnt == 0 {
        return (0.0, 0.0);
    }
    ((b_sq / cnt as f64).sqrt(), (a_sq / cnt as f64).sqrt())
}

fn ensure_digest_and_curves(
    store: &XoProjectStore,
    meas_id: &str,
    actor: AuthorKind,
) -> Result<(XoDigest, CurvesTable), String> {
    if let (Ok(d), Ok(c)) = (load_digest(store, meas_id), load_curves(store, meas_id)) {
        return Ok((d, c));
    }
    let run = compute_and_store_digest(store, meas_id, false, actor)?;
    let c = load_curves(store, meas_id)?;
    Ok((run.digest, c))
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}
fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}
fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}
