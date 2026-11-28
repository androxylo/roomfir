// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! End-to-end FIR room-correction filter design pipeline:
//! analysis -> adaptive target -> C4 null guard -> C3 Kirkeby inversion -> C6 L/R alignment
//! -> independent direct `352.8 kHz` and `384 kHz` minimum-phase synthesis (C7) with realized
//! `ap-dsp` `G_c` / `L1` verification.

pub mod align;
pub mod kirkeby;
pub mod null_guard;
pub mod synthesize;

use crate::TARGET_RATES_HZ;
use crate::analysis::decay::{DecayAnalysis, DecayConfig, analyze_decay};
use crate::analysis::fdw::compute_fdw_spectrum;
use crate::analysis::harmonics::{HarmonicAnalysis, HarmonicConfig, analyze_harmonics};
use crate::analysis::resonance::{BassAnalysis, ResonanceConfig, analyze_bass};
use crate::analysis::smoothing::smooth_psychoacoustic;
use crate::analysis::spatial::{SpatialAverage, spatial_power_average};
use crate::analysis::{ArrivalInfo, LogFreqGrid, find_direct_arrival, interp_log_freq};
use crate::config::{RoomfirConfig, TargetAnchorMode};
use crate::design::align::{LrAlignment, compute_lr_alignment};
use crate::design::kirkeby::{CorrectionCurve, KirkebyConfig, design_kirkeby_magnitude};
use crate::design::null_guard::{
    NullGuardConfig, NullGuardMap, build_null_guard, compute_excess_group_delay_cycles,
};
use crate::design::synthesize::{SynthesizedStereoFilter, synthesize_stereo_filter};
use crate::io::{Channel, Measurement, MeasurementSet};
use crate::target::{AdaptiveTarget, build_adaptive_target};

/// Complete acoustic analysis snapshot for one channel (Left or Right).
#[derive(Debug, Clone)]
pub struct ChannelAnalysis {
    pub channel: Channel,
    pub sample_rate_hz: u32,
    pub primary_label: String,
    pub primary_arrival: Option<ArrivalInfo>,
    pub spatial: SpatialAverage,
    pub smoothed_mag_db: Vec<f64>,
    pub decay: Option<DecayAnalysis>,
    pub harmonics: Option<HarmonicAnalysis>,
    pub bass: BassAnalysis,
    pub null_guard: NullGuardMap,
}

/// Complete inspection report for a stereo [`MeasurementSet`] (consumed by `roomfir inspect` & `design`).
#[derive(Debug, Clone)]
pub struct InspectionResult {
    pub grid: LogFreqGrid,
    pub left: ChannelAnalysis,
    pub right: ChannelAnalysis,
    pub alignment: LrAlignment,
    pub left_target: AdaptiveTarget,
    pub right_target: AdaptiveTarget,
}

/// Full output of [`design_stereo_filters`]: inspection diagnostics, correction curves, and
/// independently synthesized stereo FIR filters at `352,800 Hz` and `384,000 Hz`.
#[derive(Debug, Clone)]
pub struct DesignResult {
    pub inspection: InspectionResult,
    pub left_correction: CorrectionCurve,
    pub right_correction: CorrectionCurve,
    pub filter_352800: SynthesizedStereoFilter,
    pub filter_384000: SynthesizedStereoFilter,
}

/// Inspect a stereo [`MeasurementSet`] and build measurement-driven L/R adaptive targets and alignment.
pub fn inspect_measurement_set(
    set: &MeasurementSet,
    cfg: &RoomfirConfig,
) -> Result<InspectionResult, String> {
    cfg.validate()?;
    if set.left.is_empty() || set.right.is_empty() {
        return Err(format!(
            "stereo design requires at least 1 Left and 1 Right measurement (got L={}, R={}, unassigned={})",
            set.left.len(),
            set.right.len(),
            set.unassigned.len()
        ));
    }

    let grid = LogFreqGrid::standard_audio();
    let mut left = analyze_channel(Channel::Left, &set.left, &grid, cfg)?;
    let mut right = analyze_channel(Channel::Right, &set.right, &grid, cfg)?;

    // D6 headroom-aware anchoring: in PreferCuts mode, shift both channels down together by
    // max(0, bass_bump_db) so a flat speaker with a +3 dB bass shelf needs 0 dB bass boost!
    let headroom_shift_db = match cfg.target.anchor_mode {
        TargetAnchorMode::PreferCuts => -(cfg.target.bass_bump_db.max(0.0)),
        TargetAnchorMode::Midband => 0.0,
    };

    let alignment = compute_lr_alignment(
        left.bass.midband_ref_db,
        right.bass.midband_ref_db,
        headroom_shift_db,
        &set.left[0],
        left.primary_arrival,
        &set.right[0],
        right.primary_arrival,
        cfg.design.override_lr_delay_us,
    )?;

    // Anchor BOTH channels to the shared L/R reference (`common_midband_ref_db`) so L and R are
    // matched to the exact same acoustic target level (C6: louder channel is cut to match quieter).
    left.bass.midband_ref_db = alignment.common_midband_ref_db;
    right.bass.midband_ref_db = alignment.common_midband_ref_db;

    let left_target = build_adaptive_target(
        &grid.freqs_hz,
        &left.bass,
        left.decay.as_ref(),
        left.harmonics.as_ref(),
        &cfg.target,
        &cfg.penalties,
        cfg.design.max_boost_db,
    )?;
    let right_target = build_adaptive_target(
        &grid.freqs_hz,
        &right.bass,
        right.decay.as_ref(),
        right.harmonics.as_ref(),
        &cfg.target,
        &cfg.penalties,
        cfg.design.max_boost_db,
    )?;

    Ok(InspectionResult {
        grid,
        left,
        right,
        alignment,
        left_target,
        right_target,
    })
}

/// Run the complete end-to-end room-correction filter design pipeline, synthesizing paired stereo
/// minimum-phase FIR filters independently at `352,800 Hz` and `384,000 Hz`.
pub fn design_stereo_filters(
    set: &MeasurementSet,
    cfg: &RoomfirConfig,
) -> Result<DesignResult, String> {
    let inspection = inspect_measurement_set(set, cfg)?;
    let k_cfg = KirkebyConfig::from(&cfg.design);
    let meas_sr = inspection.left.sample_rate_hz.min(inspection.right.sample_rate_hz);

    let left_correction = design_kirkeby_magnitude(
        &inspection.grid.freqs_hz,
        &inspection.left.smoothed_mag_db,
        &inspection.left_target,
        &inspection.left.null_guard,
        meas_sr,
        &k_cfg,
    )?;
    let right_correction = design_kirkeby_magnitude(
        &inspection.grid.freqs_hz,
        &inspection.right.smoothed_mag_db,
        &inspection.right_target,
        &inspection.right.null_guard,
        meas_sr,
        &k_cfg,
    )?;

    let filter_352800 = synthesize_stereo_filter(
        &left_correction,
        &right_correction,
        meas_sr,
        TARGET_RATES_HZ[0],
        cfg.design.taps,
        inspection.alignment.left_delay_s,
        inspection.alignment.right_delay_s,
        inspection.alignment.headroom_shift_db,
    )?;
    let filter_384000 = synthesize_stereo_filter(
        &left_correction,
        &right_correction,
        meas_sr,
        TARGET_RATES_HZ[1],
        cfg.design.taps,
        inspection.alignment.left_delay_s,
        inspection.alignment.right_delay_s,
        inspection.alignment.headroom_shift_db,
    )?;

    Ok(DesignResult {
        inspection,
        left_correction,
        right_correction,
        filter_352800,
        filter_384000,
    })
}

fn analyze_channel(
    channel: Channel,
    measurements: &[Measurement],
    grid: &LogFreqGrid,
    cfg: &RoomfirConfig,
) -> Result<ChannelAnalysis, String> {
    let fdw_cfg = cfg.fdw_config();
    let primary = &measurements[0];
    let sample_rate_hz = primary.sample_rate_hz.unwrap_or(48_000);

    let mut pos_curves: Vec<Vec<f64>> = Vec::with_capacity(measurements.len());
    let mut primary_arrival = None;
    let mut primary_decay = None;
    let mut primary_egd = None;

    for (idx, m) in measurements.iter().enumerate() {
        if let Some(ir) = m.ir.as_deref() {
            let sr = m.sample_rate_hz.ok_or_else(|| {
                format!("measurement '{}' has IR but no sample_rate_hz", m.label)
            })?;
            let arr = find_direct_arrival(ir, m.ir_peak_index)?;
            let fdw = compute_fdw_spectrum(ir, sr, arr.peak_index, grid, &fdw_cfg)?;
            pos_curves.push(fdw.mag_db);

            if idx == 0 {
                primary_arrival = Some(arr);
                primary_decay = analyze_decay(ir, sr, arr.peak_index, grid, &DecayConfig::default()).ok();
                primary_egd = Some(compute_excess_group_delay_cycles(ir, sr, arr.peak_index, grid)?);
            }
        } else if let Some(fr) = m.fr.as_ref() {
            pos_curves.push(interp_log_freq(&fr.freqs_hz, &fr.spl_db, &grid.freqs_hz));
        } else {
            return Err(format!(
                "measurement '{}' contains neither an impulse response nor a frequency response",
                m.label
            ));
        }
    }

    let curve_refs: Vec<&[f64]> = pos_curves.iter().map(Vec::as_slice).collect();
    let spatial = spatial_power_average(&grid.freqs_hz, &curve_refs, cfg.design.spatial_null_spread_db)?;
    let smoothed_mag_db = smooth_psychoacoustic(&grid.freqs_hz, &spatial.power_avg_db)?;
    let bass = analyze_bass(
        &grid.freqs_hz,
        &spatial.power_avg_db,
        primary_decay.as_ref(),
        &ResonanceConfig::default(),
    )?;
    let harmonics = primary
        .distortion
        .as_ref()
        .map(|d| analyze_harmonics(d, grid, &HarmonicConfig::default()))
        .transpose()?;
    let null_guard = build_null_guard(
        &grid.freqs_hz,
        &spatial.power_avg_db,
        primary_egd.as_deref(),
        Some(&spatial.position_dependent_mask),
        &NullGuardConfig::default(),
    )?;

    Ok(ChannelAnalysis {
        channel,
        sample_rate_hz,
        primary_label: primary.label.clone(),
        primary_arrival,
        spatial,
        smoothed_mag_db,
        decay: primary_decay,
        harmonics,
        bass,
        null_guard,
    })
}
