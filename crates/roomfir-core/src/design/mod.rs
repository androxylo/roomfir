// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! End-to-end FIR room-correction filter design pipeline:
//! analysis -> adaptive target -> C4 null guard -> C3 soft-limited, slope-limited magnitude shaping -> C6 L/R alignment
//! -> independent direct `352.8 kHz` and `384 kHz` minimum-phase synthesis (C7) with realized
//! `audiophile-player-dsp` `G_c` / `L1` verification.

pub mod align;
pub mod distortion_budget;
pub mod kirkeby;
pub mod modal;
pub mod null_guard;
pub mod optimize;
pub mod synthesize;

use crate::TARGET_RATES_HZ;
use crate::analysis::decay::{DecayAnalysis, DecayConfig, analyze_decay};
use crate::analysis::fdw::compute_fdw_spectrum;
use crate::analysis::harmonics::{
    HarmonicAnalysis, HarmonicConfig, analyze_harmonics, merge_worst_seat,
};
use crate::analysis::modes::{
    DEFAULT_MODAL_FMAX_HZ, ModalPrediction, match_nearest_mode, predict_modes,
};
use crate::analysis::phase::{
    CrossoverPhaseConfig, PhaseAnalysis, aggregate_seat_phase_analyses, analyze_direct_phase,
    build_crossover_phase_correction, build_topology_phase_correction_with_options,
    detect_shared_crossover_hz,
};
use crate::analysis::reflections::{
    EtcAnalysis, GeometryReflectionMatch, analyze_reflections, compare_etc_to_geometry,
    predict_shoebox_reflections,
};
use crate::analysis::resonance::{
    BassAnalysis, LfCornerSource, ResonanceConfig, analyze_bass,
    estimate_lf_corner_with_f0_and_source,
};
use crate::analysis::sbir::{
    DEFAULT_SBIR_FMAX_HZ, SbirPrediction, predict_sbir_for_channel, sbir_null_severity_on_grid,
};
use crate::analysis::smoothing::{
    smooth_db_hann, smooth_fractional_octave, smooth_psychoacoustic, smooth_psychoacoustic_holder,
};
use crate::analysis::spatial::{
    SpatialAverage, spatial_power_average, spatial_power_average_weighted,
};
use crate::analysis::{ArrivalInfo, LogFreqGrid, find_direct_arrival, interp_log_freq};
use crate::config::{RoomfirConfig, TargetAnchorMode};
use crate::design::align::{LrAlignment, compute_lr_alignment};
use crate::design::distortion_budget::{
    WorstSeatDistortion, apply_distortion_boost_cap, apply_excursion_boost_cap,
    worst_seat_distortion,
};
use crate::design::kirkeby::{
    CorrectionCurve, KirkebyConfig, apply_subsonic_hpf_4th_order,
    design_kirkeby_magnitude_with_modal, soft_min_nonneg,
};
use crate::design::modal::{
    ModalCandidate, ModalEqConfig, build_modal_candidates, design_modal_eq,
};
use crate::design::null_guard::{
    NullGuardConfig, NullGuardMap, build_null_guard, compute_excess_group_delay_cycles,
};
use crate::design::synthesize::{
    SynthesizedStereoFilter, synthesize_stereo_filter_with_phase_cycles,
};
use crate::io::{Channel, Measurement, MeasurementMeta, MeasurementSet};
use crate::report::criteria::realized_response_db_on_grid;
use crate::target::{AdaptiveTarget, apply_asymmetric_sub100_targets, build_adaptive_target};

/// Compact time-domain seat impulse response retained on [`ChannelAnalysis`] for full-window
/// `filter ⊗ measured IR` pre-ringing verification across all seats (`FIR-9`).
#[derive(Debug, Clone)]
pub struct SeatIr {
    pub label: String,
    pub ir: Vec<f64>,
    pub peak_index: usize,
}

/// Complete acoustic analysis snapshot for one channel (Left or Right).
#[derive(Debug, Clone)]
pub struct ChannelAnalysis {
    pub channel: Channel,
    /// Measurement IR sample rate in Hz (`None` for FR-only `.txt` inputs, IO10).
    pub sample_rate_hz: Option<u32>,
    pub primary_label: String,
    pub primary_arrival: Option<ArrivalInfo>,
    /// Unsmoothed per-position magnitude curves (dB) for non-tautological C1/C2 evaluation (RC2/RC5).
    pub per_position_raw_db: Vec<Vec<f64>>,
    /// Compact time-domain per-position impulse responses for full-window C5 pre-ringing checks (`FIR-9`).
    pub per_position_irs: Vec<SeatIr>,
    /// Distinct mic angles (degrees) present in the input set for evidence-step tracking (AN3/RC17).
    pub mic_angles_deg: Vec<i32>,
    /// Serializable metadata (including 3D coordinates when supplied) of all input measurements.
    pub measurement_metas: Vec<MeasurementMeta>,
    pub spatial: SpatialAverage,
    pub smoothed_mag_db: Vec<f64>,
    /// Dip-tolerant Hölder-mean spectral envelope (`p = cfg.design.envelope_power`) fed into
    /// magnitude inversion (`FIR-14`). `smoothed_mag_db` remains the fine `p = 2.0` curve.
    pub envelope_mag_db: Vec<f64>,
    pub decay: Option<DecayAnalysis>,
    pub harmonics: Option<HarmonicAnalysis>,
    /// Worst-seat, optionally level-scaled per-order harmonic distortion curves (`FIR-8`).
    pub distortion: Option<WorstSeatDistortion>,
    /// Number of bins whose boost cap was reduced by `> 0.05 dB` due to `B_dist(f)` (`FIR-8`).
    pub distortion_capped_bins: usize,
    /// Number of bins whose boost cap was reduced by `> 0.05 dB` due to `B_exc(f)` (`FIR-8`).
    pub excursion_capped_bins: usize,
    pub phase: Option<PhaseAnalysis>,
    pub etc: Option<EtcAnalysis>,
    pub bass: BassAnalysis,
    /// Pre-refined `< 250 Hz` modal EQ candidates extracted from seat IRs (`FIR-1, FIR-7`).
    pub modal_candidates: Vec<ModalCandidate>,
    pub null_guard: NullGuardMap,
    /// Theoretical shoebox room eigenmodes when `cfg.geometry` is supplied (Issue #8 A2).
    pub modal_predictions: Vec<ModalPrediction>,
    /// Predicted SBIR quarter-wave cancellations for this speaker when `cfg.geometry` is supplied.
    pub sbir_predictions: Vec<SbirPrediction>,
    /// Number of low-frequency bins whose positive boost was capped due to an attributed SBIR null.
    pub sbir_guarded_bins: usize,
    /// Matched ETC early reflections vs image-source geometry predictions (when IR + geometry present).
    pub geometry_reflection_matches: Vec<GeometryReflectionMatch>,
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
    /// Shared speaker crossover frequency auto-detected from L+R direct-sound excess group delay (Hz).
    pub detected_crossover_hz: Option<f64>,
    /// Shared peak excess group delay at `detected_crossover_hz` (ms).
    pub detected_crossover_gd_ms: Option<f64>,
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

    // IO10: reject mixed L/R IR sample rates instead of silently taking min(L, R).
    if let (Some(sr_l), Some(sr_r)) = (left.sample_rate_hz, right.sample_rate_hz)
        && sr_l != sr_r
    {
        return Err(format!(
            "mixed L/R measurement sample rates ({sr_l} Hz vs {sr_r} Hz) are not supported"
        ));
    }

    let mut alignment = compute_lr_alignment(
        left.bass.midband_ref_db,
        right.bass.midband_ref_db,
        0.0,
        &set.left[0],
        left.primary_arrival,
        &set.right[0],
        right.primary_arrival,
        cfg.design.override_lr_delay_us,
    )?;

    // Anchor BOTH channels to the shared L/R reference (`common_midband_ref_db`) so L and R are
    // matched to the exact same acoustic target level (C6: louder channel is cut to match quieter).
    // Also re-estimate each channel's natural `-6 dB` LF rolloff against `common_midband_ref_db`
    // so a louder midband on one speaker never falsely inflates its apparent bass rolloff!
    left.bass.midband_ref_db = alignment.common_midband_ref_db;
    right.bass.midband_ref_db = alignment.common_midband_ref_db;
    let res_cfg = ResonanceConfig::default();
    let (lf_l, f0_l, src_l) = estimate_lf_corner_with_f0_and_source(
        &grid.freqs_hz,
        &left.spatial.power_avg_db,
        alignment.common_midband_ref_db,
        &res_cfg,
    )?;
    left.bass.lf_rolloff_hz = lf_l;
    left.bass.lf_f0_hz = f0_l;
    left.bass.lf_q = std::f64::consts::FRAC_1_SQRT_2;
    left.bass.lf_corner_source = src_l;
    let (lf_r, f0_r, src_r) = estimate_lf_corner_with_f0_and_source(
        &grid.freqs_hz,
        &right.spatial.power_avg_db,
        alignment.common_midband_ref_db,
        &res_cfg,
    )?;
    right.bass.lf_rolloff_hz = lf_r;
    right.bass.lf_f0_hz = f0_r;
    right.bass.lf_q = std::f64::consts::FRAC_1_SQRT_2;
    right.bass.lf_corner_source = src_r;

    for bass in [&mut left.bass, &mut right.bass] {
        if let Some(f_cfg) = cfg.target.speaker_lf_corner_hz {
            bass.lf_rolloff_hz = f_cfg.max(cfg.target.port_tuning_hz.unwrap_or(0.0));
            bass.lf_f0_hz = None;
            bass.lf_corner_source = LfCornerSource::Config;
        } else if let Some(f_port) = cfg.target.port_tuning_hz
            && f_port > bass.lf_rolloff_hz
        {
            bass.lf_rolloff_hz = f_port;
            bass.lf_f0_hz = None;
            bass.lf_corner_source = LfCornerSource::Config;
        }
    }

    // Open-baffle / dipole 3-way bass capability: when a channel is automatically detected as a
    // 3-way speaker (dedicated bass woofer) with a gentle dipole rolloff slope (<= 20 dB/oct
    // below its apparent -6 dB shelf, not a steep vented port cliff), unlock smooth dipole bass
    // EQ down to `cfg.target.open_baffle_lf_floor_hz` (safely above woofer mechanical f_s).
    let left_bass_for_target = apply_open_baffle_lf_floor(&grid.freqs_hz, &left, &cfg.target);
    let right_bass_for_target = apply_open_baffle_lf_floor(&grid.freqs_hz, &right, &cfg.target);

    // FIR-7: When the decay-driven parametric modal EQ stage is active, drop steady-state
    // bass-resonance and decay target penalties so the target stays the listening target.
    let mut eff_penalties = cfg.penalties.clone();
    if cfg.design.modal_eq_enabled {
        eff_penalties.max_bass_resonance_penalty_db = 0.0;
        eff_penalties.max_decay_penalty_db = 0.0;
    }

    let mut left_target = build_adaptive_target(
        &grid.freqs_hz,
        &left_bass_for_target,
        left.decay.as_ref(),
        left.harmonics.as_ref(),
        &cfg.target,
        &eff_penalties,
        cfg.design.max_boost_db,
    )?;
    let mut right_target = build_adaptive_target(
        &grid.freqs_hz,
        &right_bass_for_target,
        right.decay.as_ref(),
        right.harmonics.as_ref(),
        &cfg.target,
        &eff_penalties,
        cfg.design.max_boost_db,
    )?;

    // Workstream C (SBIR-aware low end): cap positive boost at attributed speaker-boundary
    // first-null dips ("fix deep SBIR cancellations by moving the speaker, not by boosting").
    left.sbir_guarded_bins = apply_sbir_boost_cap(&grid.freqs_hz, &left, &mut left_target);
    right.sbir_guarded_bins = apply_sbir_boost_cap(&grid.freqs_hz, &right, &mut right_target);

    // FIR-8: level-aware worst-seat distortion boost budget `B_dist(f)` and LF excursion proxy `B_exc(f)`.
    if cfg.design.distortion_boost_budget {
        let dl = left.distortion.as_ref().map_or(0, |w| {
            apply_distortion_boost_cap(&grid.freqs_hz, w, &mut left_target)
        });
        let dr = right.distortion.as_ref().map_or(0, |w| {
            apply_distortion_boost_cap(&grid.freqs_hz, w, &mut right_target)
        });
        left.distortion_capped_bins = dl;
        right.distortion_capped_bins = dr;
        if cfg.target.respect_lf_rolloff {
            left.excursion_capped_bins = apply_excursion_boost_cap(
                &grid.freqs_hz,
                &mut left_target,
                cfg.target.port_tuning_hz,
            );
            right.excursion_capped_bins = apply_excursion_boost_cap(
                &grid.freqs_hz,
                &mut right_target,
                cfg.target.port_tuning_hz,
            );
        }
    }

    // DS1 + AN6: In PreferCuts mode, shift ONLY the in-band target curves down by the actual peak
    // above common_midband_ref_db (works for both parametric bass shelves AND custom house curves),
    // leaving global synthesis gain at 0.0 dB so the ultrasonic band stays at EXACT 1.000 unity (C7)!
    if cfg.target.anchor_mode == TargetAnchorMode::PreferCuts {
        let mut max_above = 0.0_f64;
        for (i, &f) in grid.freqs_hz.iter().enumerate() {
            if f >= cfg.design.corr_min_hz && f <= cfg.design.corr_max_hz {
                max_above = max_above
                    .max(left_target.target_db[i] - alignment.common_midband_ref_db)
                    .max(right_target.target_db[i] - alignment.common_midband_ref_db);
            }
        }
        let shift = -max_above.max(0.0);
        alignment.headroom_shift_db = shift;
        for v in &mut left_target.target_db {
            *v += shift;
        }
        for v in &mut left_target.base_curve_db {
            *v += shift;
        }
        for v in &mut right_target.target_db {
            *v += shift;
        }
        for v in &mut right_target.base_curve_db {
            *v += shift;
        }
    }

    // Asymmetric sub-100 Hz omnidirectional bass targets: strictly below `omni_bass_max_hz`
    // (default 100 Hz), speakers radiate omnidirectionally, so each speaker gets its own
    // capability-adapted target curve (and smooth omnidirectional bass-sum compensation when
    // one speaker extends deeper than the other), while targets >= 100 Hz remain identical!
    apply_asymmetric_sub100_targets(
        &grid.freqs_hz,
        &left.smoothed_mag_db,
        &right.smoothed_mag_db,
        &mut left_target,
        &mut right_target,
        alignment.common_midband_ref_db,
        alignment.headroom_shift_db,
        &cfg.target,
        cfg.design.max_boost_db,
    )?;

    let shared_xo = detect_shared_crossover_hz(left.phase.as_ref(), right.phase.as_ref());

    Ok(InspectionResult {
        grid,
        left,
        right,
        alignment,
        left_target,
        right_target,
        detected_crossover_hz: shared_xo.map(|(f, _)| f),
        detected_crossover_gd_ms: shared_xo.map(|(_, gd)| gd),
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
    // For FR-only inputs (no IR sample rate), cap active band to standard audio upper edge (48 kHz Nyquist -> 21.6 kHz).
    let meas_sr = inspection
        .left
        .sample_rate_hz
        .or(inspection.right.sample_rate_hz)
        .unwrap_or(48_000);

    let modal_cfg = ModalEqConfig::from(&cfg.design);
    let left_modal = design_modal_eq(
        &inspection.grid.freqs_hz,
        &inspection.left.per_position_raw_db,
        &inspection.left_target.target_db,
        &inspection.left.modal_candidates,
        &modal_cfg,
    )?;
    let right_modal = design_modal_eq(
        &inspection.grid.freqs_hz,
        &inspection.right.per_position_raw_db,
        &inspection.right_target.target_db,
        &inspection.right.modal_candidates,
        &modal_cfg,
    )?;

    let left_post_env = if !left_modal.notches.is_empty() {
        let post_raw: Vec<f64> = inspection
            .left
            .spatial
            .power_avg_db
            .iter()
            .zip(left_modal.notches_db.iter())
            .map(|(&m, &n)| m + n.min(0.0))
            .collect();
        Some(smooth_psychoacoustic_holder(
            &inspection.grid.freqs_hz,
            &post_raw,
            cfg.design.envelope_power,
        )?)
    } else {
        None
    };
    let right_post_env = if !right_modal.notches.is_empty() {
        let post_raw: Vec<f64> = inspection
            .right
            .spatial
            .power_avg_db
            .iter()
            .zip(right_modal.notches_db.iter())
            .map(|(&m, &n)| m + n.min(0.0))
            .collect();
        Some(smooth_psychoacoustic_holder(
            &inspection.grid.freqs_hz,
            &post_raw,
            cfg.design.envelope_power,
        )?)
    } else {
        None
    };

    let mut left_correction = design_kirkeby_magnitude_with_modal(
        &inspection.grid.freqs_hz,
        &inspection.left.envelope_mag_db,
        &inspection.left_target,
        &inspection.left.null_guard,
        meas_sr,
        &k_cfg,
        Some(&left_modal),
        left_post_env.as_deref(),
    )?;
    let mut right_correction = design_kirkeby_magnitude_with_modal(
        &inspection.grid.freqs_hz,
        &inspection.right.envelope_mag_db,
        &inspection.right_target,
        &inspection.right.null_guard,
        meas_sr,
        &k_cfg,
        Some(&right_modal),
        right_post_env.as_deref(),
    )?;
    if cfg.target.subsonic_hpf_enabled {
        maybe_apply_subsonic_hpf(&mut left_correction, &inspection.left_target, &cfg.target);
        maybe_apply_subsonic_hpf(&mut right_correction, &inspection.right_target, &cfg.target);
    }

    // Optional smooth all-pass crossover phase linearization: uses explicit override if provided,
    // or per-channel auto-detected topology (linearizing BOTH crossovers on a 3-way speaker and
    // the single crossover on a 2-way speaker — handles asymmetric DIY pairs cleanly!).
    let (left_phase_corr, right_phase_corr, bulk_delay_s) = if cfg.design.crossover_phase_linearize
    {
        let fallback_xo = inspection.detected_crossover_hz.unwrap_or(2_500.0);
        let bulk_s = cfg.design.crossover_phase_bulk_delay_ms * 1e-3;
        let max_corr_hz = cfg.design.corr_max_hz.min(0.42 * f64::from(meas_sr));
        let build_for = |phase: &PhaseAnalysis| -> Result<Vec<f64>, String> {
            if let Some(f_xo) = cfg.design.crossover_hz_override {
                let xo_cfg = CrossoverPhaseConfig {
                    crossover_hz: f_xo,
                    window_oct: cfg.design.crossover_phase_window_oct,
                    strength: cfg.design.crossover_phase_strength,
                    bulk_delay_s: bulk_s,
                    max_corr_hz,
                    min_coherence: cfg.design.crossover_phase_min_coherence,
                    audibility_gate: cfg.design.crossover_phase_audibility_gate,
                    window_cycles: cfg.design.crossover_phase_window_cycles,
                };
                build_crossover_phase_correction(phase, &xo_cfg)
            } else {
                build_topology_phase_correction_with_options(
                    phase,
                    fallback_xo,
                    cfg.design.crossover_phase_window_oct,
                    cfg.design.crossover_phase_strength,
                    bulk_s,
                    max_corr_hz,
                    cfg.design.crossover_phase_min_coherence,
                    cfg.design.crossover_phase_audibility_gate,
                    cfg.design.crossover_phase_window_cycles,
                )
            }
        };
        let pc_l = inspection.left.phase.as_ref().map(build_for).transpose()?;
        let pc_r = inspection.right.phase.as_ref().map(build_for).transpose()?;
        (pc_l, pc_r, bulk_s)
    } else {
        (None, None, 0.0)
    };

    let filter_352800 = synthesize_stereo_filter_with_phase_cycles(
        &left_correction,
        &right_correction,
        left_phase_corr.as_deref(),
        right_phase_corr.as_deref(),
        bulk_delay_s,
        meas_sr,
        TARGET_RATES_HZ[0],
        cfg.design.taps,
        inspection.alignment.left_delay_s,
        inspection.alignment.right_delay_s,
        cfg.design.max_boost_db,
        cfg.design.crossover_phase_window_cycles,
    )?;
    let filter_384000 = synthesize_stereo_filter_with_phase_cycles(
        &left_correction,
        &right_correction,
        left_phase_corr.as_deref(),
        right_phase_corr.as_deref(),
        bulk_delay_s,
        meas_sr,
        TARGET_RATES_HZ[1],
        cfg.design.taps,
        inspection.alignment.left_delay_s,
        inspection.alignment.right_delay_s,
        cfg.design.max_boost_db,
        cfg.design.crossover_phase_window_cycles,
    )?;

    // FIR-10 (§7.2(4)): feed realized post-window/post-taper/post-truncation magnitude back
    // into predicted_db so predictions track the synthesized filter accurately.
    let real_l_db = realized_response_db_on_grid(
        &filter_384000.left,
        filter_384000.sample_rate_hz,
        &inspection.grid.freqs_hz,
    )?;
    let real_r_db = realized_response_db_on_grid(
        &filter_384000.right,
        filter_384000.sample_rate_hz,
        &inspection.grid.freqs_hz,
    )?;
    for i in 0..inspection.grid.freqs_hz.len() {
        left_correction.predicted_db[i] = inspection.left.envelope_mag_db[i] + real_l_db[i];
        right_correction.predicted_db[i] = inspection.right.envelope_mag_db[i] + real_r_db[i];
    }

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

    // AN3: track distinct mic angles and never blindly pool 0-deg vs 90-deg mic-angle sweeps into
    // spatial spread (which would misread mic-angle differences as room nulls).
    let mut mic_angles_deg: Vec<i32> = measurements
        .iter()
        .filter_map(|m| m.mic_angle_deg.map(|a| a.round() as i32))
        .collect();
    mic_angles_deg.sort_unstable();
    mic_angles_deg.dedup();

    let target_angle: Option<i32> = if mic_angles_deg.contains(&0) {
        Some(0)
    } else {
        measurements[0].mic_angle_deg.map(|a| a.round() as i32)
    };
    let active_measurements: Vec<&Measurement> = if mic_angles_deg.len() > 1 {
        measurements
            .iter()
            .filter(|m| m.mic_angle_deg.map(|a| a.round() as i32) == target_angle)
            .collect()
    } else {
        measurements.iter().collect()
    };

    let primary = active_measurements[0];
    let mut channel_ir_sr: Option<u32> = None;

    let mut pos_raw_curves: Vec<Vec<f64>> = Vec::with_capacity(active_measurements.len());
    let mut pos_smooth6_curves: Vec<Vec<f64>> = Vec::with_capacity(active_measurements.len());
    let mut pos_irs: Vec<SeatIr> = Vec::with_capacity(active_measurements.len());
    let mut per_seat_phases: Vec<PhaseAnalysis> = Vec::with_capacity(active_measurements.len());
    let mut primary_arrival = None;
    let mut primary_decay = None;
    let mut primary_etc = None;
    let mut primary_egd = None;
    let mut dists = Vec::new();
    let measurement_metas: Vec<MeasurementMeta> =
        active_measurements.iter().map(|m| m.meta()).collect();
    let positions_m: Vec<Option<[f64; 3]>> =
        active_measurements.iter().map(|m| m.position_m).collect();

    for m in &active_measurements {
        if let Some(d) = m.distortion.as_ref() {
            dists.push(d);
        }
        if let Some(ir) = m.ir.as_deref() {
            let sr = m
                .sample_rate_hz
                .ok_or_else(|| format!("measurement '{}' has IR but no sample_rate_hz", m.label))?;
            if let Some(prev_sr) = channel_ir_sr {
                if prev_sr != sr {
                    return Err(format!(
                        "mixed IR sample rates within {:?} channel ({prev_sr} Hz vs {sr} Hz in '{}')",
                        channel, m.label
                    ));
                }
            } else {
                channel_ir_sr = Some(sr);
            }
            let arr = find_direct_arrival(ir, m.ir_peak_index)?;
            let fs = f64::from(sr);
            let pre_keep = (0.5 * fs).round() as usize;
            let post_keep = (1.5 * fs).round() as usize;
            let start = arr.peak_index.saturating_sub(pre_keep);
            let end = (arr.peak_index + post_keep).min(ir.len());
            pos_irs.push(SeatIr {
                label: m.label.clone(),
                ir: ir[start..end].to_vec(),
                peak_index: arr.peak_index - start,
            });
            let fdw = compute_fdw_spectrum(ir, sr, arr.peak_index, grid, &fdw_cfg)?;
            let sm6 = smooth_fractional_octave(&grid.freqs_hz, &fdw.mag_db, 1.0 / 6.0)?;
            pos_raw_curves.push(fdw.mag_db);
            pos_smooth6_curves.push(sm6);

            if let Ok(seat_phase) = analyze_direct_phase(ir, sr, arr, grid) {
                per_seat_phases.push(seat_phase);
            }

            // DS4: take arrival, decay, ETC, and EGD from the first measurement that carries an IR.
            if primary_arrival.is_none() {
                primary_arrival = Some(arr);
                primary_decay =
                    analyze_decay(ir, sr, arr.peak_index, grid, &DecayConfig::default()).ok();
                primary_etc = analyze_reflections(ir, sr).ok();
                primary_egd = Some(compute_excess_group_delay_cycles(
                    ir,
                    sr,
                    arr.peak_index,
                    grid,
                )?);
            }
        } else if let Some(fr) = m.fr.as_ref() {
            let raw = interp_log_freq(&fr.freqs_hz, &fr.spl_db, &grid.freqs_hz);
            let sm6 = smooth_fractional_octave(&grid.freqs_hz, &raw, 1.0 / 6.0)?;
            pos_raw_curves.push(raw);
            pos_smooth6_curves.push(sm6);
        } else {
            return Err(format!(
                "measurement '{}' contains neither an impulse response nor a frequency response",
                m.label
            ));
        }
    }

    let raw_refs: Vec<&[f64]> = pos_raw_curves.iter().map(Vec::as_slice).collect();
    let sm6_refs: Vec<&[f64]> = pos_smooth6_curves.iter().map(Vec::as_slice).collect();
    let listener_m = cfg.geometry.as_ref().map(|g| g.listener_m);
    // Power average raw curves with optional distance-from-listener weighting (Workstream C),
    // while computing spatial spread & C4 position-dependent mask on 1/6-oct smoothed curves (AN3).
    let mut spatial = spatial_power_average_weighted(
        &grid.freqs_hz,
        &raw_refs,
        &positions_m,
        listener_m,
        cfg.design.spatial_null_spread_db,
    )?;
    let spatial_sm6 =
        spatial_power_average(&grid.freqs_hz, &sm6_refs, cfg.design.spatial_null_spread_db)?;
    spatial.spread_db = spatial_sm6.spread_db;
    spatial.std_db = spatial_sm6.std_db;
    spatial.position_dependent_mask = spatial_sm6.position_dependent_mask;

    let smoothed_mag_db = smooth_psychoacoustic(&grid.freqs_hz, &spatial.power_avg_db)?;
    let envelope_mag_db = smooth_psychoacoustic_holder(
        &grid.freqs_hz,
        &spatial.power_avg_db,
        cfg.design.envelope_power,
    )?;
    let res_cfg = ResonanceConfig {
        bass_max_hz: cfg.design.modal_max_freq_hz.max(200.0),
        ..ResonanceConfig::default()
    };
    let mut bass = analyze_bass(
        &grid.freqs_hz,
        &spatial.power_avg_db,
        primary_decay.as_ref(),
        &res_cfg,
    )?;
    let seat_irs: Vec<(&[f64], u32)> = active_measurements
        .iter()
        .filter_map(|m| Some((m.ir.as_deref()?, m.sample_rate_hz?)))
        .collect();
    let modal_candidates =
        build_modal_candidates(&bass, &seat_irs, &ModalEqConfig::from(&cfg.design));

    // Workstream A2/C: theoretical modal & SBIR predictions + ETC reflection matching when geometry exists.
    let (modal_predictions, sbir_predictions, geometry_reflection_matches) =
        if let Some(ref geom) = cfg.geometry {
            let modes = predict_modes(geom, DEFAULT_MODAL_FMAX_HZ).unwrap_or_default();
            let sbir =
                predict_sbir_for_channel(geom, channel, DEFAULT_SBIR_FMAX_HZ).unwrap_or_default();
            let etc_matches = primary_etc
                .as_ref()
                .and_then(|etc| {
                    let pred = predict_shoebox_reflections(geom).ok()?;
                    let side_preds = match channel {
                        Channel::Left => &pred.left,
                        Channel::Right => &pred.right,
                    };
                    Some(compare_etc_to_geometry(etc, side_preds, 1.5))
                })
                .unwrap_or_default();
            // Modal-informed target refinement: raise confidence/severity slightly on measured bass
            // peaks corroborated by a strongly excited theoretical eigenmode.
            for r in &mut bass.resonances {
                if let Some(m) = match_nearest_mode(&modes, r.freq_hz, Some(channel), 0.07)
                    && m.peak_coupling_01(channel) >= 0.25
                {
                    r.severity_01 = (r.severity_01 + 0.15 * m.kind.energy_weight()).min(1.0);
                }
            }
            if let Some(ref mut pr) = bass.primary_resonance
                && let Some(m) = match_nearest_mode(&modes, pr.freq_hz, Some(channel), 0.07)
                && m.peak_coupling_01(channel) >= 0.25
            {
                pr.severity_01 = (pr.severity_01 + 0.15 * m.kind.energy_weight()).min(1.0);
            }
            (modes, sbir, etc_matches)
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };

    let harm_cfg = HarmonicConfig::default();
    let mut per_seat_harm = Vec::with_capacity(dists.len());
    for d in &dists {
        per_seat_harm.push(analyze_harmonics(d, grid, &harm_cfg)?);
    }
    let harmonics = merge_worst_seat(&per_seat_harm);
    let distortion =
        worst_seat_distortion(&dists, grid, &harm_cfg, cfg.design.listening_level_db_spl)?;
    let aggregated_phase = aggregate_seat_phase_analyses(&per_seat_phases).ok();
    let null_guard = build_null_guard(
        &grid.freqs_hz,
        &spatial.power_avg_db,
        primary_egd.as_deref(),
        Some(&spatial.position_dependent_mask),
        &NullGuardConfig::default(),
    )?;

    Ok(ChannelAnalysis {
        channel,
        sample_rate_hz: channel_ir_sr,
        primary_label: primary.label.clone(),
        primary_arrival,
        per_position_raw_db: pos_raw_curves,
        per_position_irs: pos_irs,
        mic_angles_deg,
        measurement_metas,
        spatial,
        smoothed_mag_db,
        envelope_mag_db,
        decay: primary_decay,
        harmonics,
        distortion,
        distortion_capped_bins: 0,
        excursion_capped_bins: 0,
        phase: aggregated_phase,
        etc: primary_etc,
        bass,
        modal_candidates,
        null_guard,
        modal_predictions,
        sbir_predictions,
        sbir_guarded_bins: 0,
        geometry_reflection_matches,
    })
}

#[inline]
fn raised_cosine_ramp(x: f64, lo: f64, hi: f64) -> f64 {
    if x <= lo {
        0.0
    } else if x >= hi {
        1.0
    } else {
        let t = ((x - lo) / (hi - lo).max(1e-12)).clamp(0.0, 1.0);
        0.5 * (1.0 - (std::f64::consts::PI * t).cos())
    }
}

/// Cap positive boost at measured low-frequency dips that coincide with predicted SBIR
/// quarter-wave cancellations (`c / (4 * d)`), encouraging speaker-placement correction over
/// wasting amplifier headroom (Issue #8, Workstream C). Uses smooth raised-cosine ramps and
/// `soft_min_nonneg` so the cap curve stays C1-continuous (`FIR-5`).
fn apply_sbir_boost_cap(
    freqs_hz: &[f64],
    ch: &ChannelAnalysis,
    target: &mut AdaptiveTarget,
) -> usize {
    if ch.sbir_predictions.is_empty() {
        return 0;
    }
    let sbir_mask = sbir_null_severity_on_grid(freqs_hz, &ch.sbir_predictions);
    let dip_smooth = smooth_db_hann(freqs_hz, &ch.null_guard.dip_depth_db, 1.0 / 6.0);
    let mut guarded = 0usize;
    for i in 0..freqs_hz.len() {
        let sev = sbir_mask[i].clamp(0.0, 1.0);
        let w = raised_cosine_ramp(sev, 0.15, 0.55) * raised_cosine_ramp(dip_smooth[i], 1.5, 4.5);
        if w <= 1e-9 {
            continue;
        }
        let base_cap = target.max_boost_cap_db[i].max(0.0);
        let sbir_target = soft_min_nonneg(base_cap * (1.0 - 0.70 * sev), 2.0, 8.0);
        let new_cap = (base_cap * (1.0 - w) + sbir_target * w).max(0.0);
        if new_cap < base_cap - 0.05 {
            guarded += 1;
        }
        target.max_boost_cap_db[i] = new_cap;
    }
    guarded
}

fn maybe_apply_subsonic_hpf(
    corr: &mut CorrectionCurve,
    target: &AdaptiveTarget,
    target_cfg: &crate::config::AdaptiveTargetConfig,
) {
    let has_boost_below_2x = corr
        .freqs_hz
        .iter()
        .zip(corr.correction_db.iter())
        .any(|(&f, &g)| f < 2.0 * target.lf_rolloff_hz && g > 1e-3);
    if has_boost_below_2x
        || target_cfg.subsonic_hpf_hz.is_some()
        || target_cfg.port_tuning_hz.is_some()
    {
        let f_sub = target_cfg
            .subsonic_hpf_hz
            .unwrap_or(0.7 * target.lf_rolloff_hz)
            .max(target_cfg.port_tuning_hz.unwrap_or(0.0))
            .clamp(10.0, 100.0);
        apply_subsonic_hpf_4th_order(corr, f_sub);
    }
}

/// Detect whether a channel is a 3-way speaker with an open-baffle / dipole woofer whose apparent
/// `-6 dB` shelf (`~40–60 Hz`) is gentle dipole acoustic cancellation (`<= 22 dB/oct`) rather than
/// a steep vented port cliff, and compute its safe effective EQ low-frequency floor above woofer `f_s`.
fn apply_open_baffle_lf_floor(
    freqs_hz: &[f64],
    ch: &ChannelAnalysis,
    target_cfg: &crate::config::AdaptiveTargetConfig,
) -> BassAnalysis {
    let mut bass = ch.bass.clone();
    if !target_cfg.open_baffle_3way_eq
        || target_cfg.speaker_lf_corner_hz.is_some()
        || target_cfg.port_tuning_hz.is_some()
    {
        return bass;
    }
    let is_three_way = matches!(
        ch.phase.as_ref().map(|p| &p.topology),
        Some(crate::analysis::phase::SpeakerTopology::ThreeWay { .. })
    );
    if !is_three_way || bass.lf_rolloff_hz <= target_cfg.open_baffle_lf_floor_hz + 1.0 {
        return bass;
    }

    // Check low-frequency slope below `lf_rolloff_hz` across both 0.70*f6 and 0.50*f6 spans
    // using 1/3-oct smoothed magnitude so a single narrow sub-30 Hz room dip does not mask a
    // genuine open-baffle dipole (~6–18 dB/oct), whereas a vented box plunges >= 24 dB/oct
    // monotonically across both spans.
    let broad = smooth_fractional_octave(freqs_hz, &ch.spatial.power_avg_db, 1.0 / 3.0)
        .unwrap_or_else(|_| ch.smoothed_mag_db.clone());
    let f_hi = bass.lf_rolloff_hz;
    let f_min = freqs_hz.first().copied().unwrap_or(20.0);
    let slope_to = |factor: f64| -> Option<f64> {
        let f_lo = (f_hi * factor).max(f_min);
        let oct_span = (f_hi / f_lo).log2();
        if oct_span > 0.15 {
            let i_hi = freqs_hz
                .partition_point(|&f| f < f_hi)
                .min(freqs_hz.len() - 1);
            let i_lo = freqs_hz
                .partition_point(|&f| f < f_lo)
                .min(freqs_hz.len() - 1);
            Some((broad[i_hi] - broad[i_lo]) / oct_span)
        } else {
            None
        }
    };
    let gentle_dipole_slope = match (slope_to(0.70), slope_to(0.50)) {
        (Some(s1), Some(s2)) => s1.min(s2) <= 22.0,
        (Some(s), None) | (None, Some(s)) => s <= 22.0,
        (None, None) => true,
    };

    if gentle_dipole_slope {
        // Keep floor safely at or above both `open_baffle_lf_floor_hz` and any sub-40 Hz mechanical f_s.
        let fs_guard = bass
            .sub_50_resonance
            .filter(|r| (18.0..=36.0).contains(&r.freq_hz))
            .map(|r| r.freq_hz * 1.05)
            .unwrap_or(target_cfg.open_baffle_lf_floor_hz);
        let eff_floor = target_cfg
            .open_baffle_lf_floor_hz
            .max(fs_guard)
            .min(bass.lf_rolloff_hz);
        bass.lf_rolloff_hz = eff_floor;
        bass.lf_f0_hz = Some(eff_floor);
        bass.lf_corner_source = LfCornerSource::OpenBaffleFloor;
    }
    bass
}
