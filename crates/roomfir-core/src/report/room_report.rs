// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Comprehensive AI-driven Speakers & Room Report Generator.
//!
//! Combines multi-method room resonance fusion, final corrected vs raw speaker frequency responses,
//! dampened frequency audit, Farina ESS / REW 2nd & 3rd harmonic distortion analysis, room CSD
//! waterfall decay matrices, and crossover excess group delay into a self-contained Markdown report
//! with embedded publication-grade SVG charts plus a complete structured JSON payload for AI agents.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::analysis::decay::{
    DecayAnalysis, DecayConfig, WaterfallMatrix, analyze_decay, compute_csd_waterfall,
};
use crate::analysis::harmonics::{HarmonicAnalysis, HarmonicConfig, analyze_harmonics};
use crate::analysis::phase::{PhaseAnalysis, SpeakerTopology, analyze_direct_phase};
use crate::analysis::resonance::{
    BassResonance, FusedRoomResonance, LfCornerSource, Sub100ResonancePair,
    detect_room_resonances_with_geometry,
};
use crate::analysis::smoothing::smooth_fractional_octave;
use crate::analysis::{LogFreqGrid, find_direct_arrival};
use crate::config::RoomGeometryConfig;
use crate::design::InspectionResult;
use crate::design::optimize::ExperimentLogSummary;
use crate::io::{Channel, HarmonicDistortion, Measurement};
use crate::measure::session::CapturedSession;
use crate::report::acoustic_verify::AcousticVerificationReport;
use crate::report::advisor::{MoveBoundsConfig, RoomAdvice, build_room_advice};
use crate::report::charts::{
    render_correction_dampening_svg, render_crossover_phase_gd_svg, render_csd_waterfall_svg,
    render_distortion_h2_h3_svg, render_frequency_response_svg,
};
use crate::report::criteria::{CriterionCheck, realized_response_db_on_grid};
use crate::report::rew_export::format_advice_markdown;

/// One room resonance / peak frequency actively dampened by the FIR room correction filter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DampenedFrequencyEntry {
    pub channel: String,
    #[serde(with = "crate::report::json_f64")]
    pub freq_hz: f64,
    #[serde(with = "crate::report::json_f64")]
    pub fir_cut_db: f64,
    pub measured_reduction_db: Option<f64>,
    #[serde(with = "crate::report::json_f64")]
    pub raw_prominence_db: f64,
    #[serde(with = "crate::report::json_f64")]
    pub decay_excess_db: f64,
    pub decay_improvement_db: Option<f64>,
    pub detection_methods: Vec<String>,
}

/// Summary of harmonic distortion (2nd harmonic H2, 3rd harmonic H3, THD) for one channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelDistortionSummary {
    pub broadband_thd_percent: Option<f64>,
    pub broadband_h2_percent: Option<f64>,
    pub broadband_h3_percent: Option<f64>,
    /// Median 2nd harmonic distortion across `100 Hz – 5 kHz` passband (dBc / %).
    pub midband_h2_dbc: Option<f64>,
    pub midband_h2_percent: Option<f64>,
    /// Median 3rd harmonic distortion across `100 Hz – 5 kHz` passband (dBc / %).
    pub midband_h3_dbc: Option<f64>,
    pub midband_h3_percent: Option<f64>,
    pub peak_h2_hz: Option<f64>,
    pub peak_h2_dbc: Option<f64>,
    pub peak_h2_percent: Option<f64>,
    pub peak_h3_hz: Option<f64>,
    pub peak_h3_dbc: Option<f64>,
    pub peak_h3_percent: Option<f64>,
    pub worst_thd_hz: Option<f64>,
    pub worst_thd_percent: Option<f64>,
}

/// Summary of room decay & CSD waterfall behavior for one channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelWaterfallSummary {
    pub edt_ms: Option<f64>,
    pub t20_ms: Option<f64>,
    #[serde(with = "crate::report::json_f64::vec")]
    pub top_raw_decay_ridges_hz: Vec<f64>,
    #[serde(with = "crate::report::json_f64::vec")]
    pub top_corrected_decay_ridges_hz: Vec<f64>,
}

/// Generated SVG chart file paths (both relative for Markdown links and absolute for agents).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomReportCharts {
    pub speakers_response_svg: String,
    pub correction_dampening_svg: String,
    pub distortion_h2_h3_svg: String,
    pub room_waterfall_svg: String,
    pub crossover_phase_gd_svg: String,
}

/// Snapshot of Left vs Right omnidirectional sub-100 Hz asymmetric target levels at a band center.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Sub100TargetPoint {
    #[serde(with = "crate::report::json_f64")]
    pub freq_hz: f64,
    #[serde(with = "crate::report::json_f64")]
    pub left_target_rel_db: f64,
    #[serde(with = "crate::report::json_f64")]
    pub right_target_rel_db: f64,
    #[serde(with = "crate::report::json_f64")]
    pub left_omni_comp_db: f64,
    #[serde(with = "crate::report::json_f64")]
    pub right_omni_comp_db: f64,
    #[serde(with = "crate::report::json_f64")]
    pub left_corr_db: f64,
    #[serde(with = "crate::report::json_f64")]
    pub right_corr_db: f64,
}

/// Complete machine-readable speakers & room acoustic report (exported to `speakers_room_report.json`
/// and rendered to `speakers_room_report.md` with embedded SVG charts).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomReportData {
    pub title: String,
    pub dac_name: String,
    pub mic_name: String,
    #[serde(with = "crate::report::json_f64")]
    pub mic_angle_deg: f64,
    pub cal_source_name: Option<String>,
    pub playback_tier: String,
    pub active_profile_hash: Option<String>,
    pub left_topology: Option<SpeakerTopology>,
    pub right_topology: Option<SpeakerTopology>,
    #[serde(with = "crate::report::json_f64")]
    pub left_lf_rolloff_hz: f64,
    #[serde(with = "crate::report::json_f64")]
    pub right_lf_rolloff_hz: f64,
    #[serde(default, with = "crate::report::json_f64")]
    pub left_eq_lf_floor_hz: f64,
    #[serde(default, with = "crate::report::json_f64")]
    pub right_eq_lf_floor_hz: f64,
    #[serde(default, skip_serializing_if = "LfCornerSource::is_fallback")]
    pub left_lf_corner_source: LfCornerSource,
    #[serde(default, skip_serializing_if = "LfCornerSource::is_fallback")]
    pub right_lf_corner_source: LfCornerSource,
    /// Per-band Left vs Right omnidirectional sub-100 Hz target & compensation summary.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sub100_target_profile: Vec<Sub100TargetPoint>,
    pub left_sub100_pair: Option<Sub100ResonancePair>,
    pub right_sub100_pair: Option<Sub100ResonancePair>,
    pub left_sub50_resonance: Option<BassResonance>,
    pub right_sub50_resonance: Option<BassResonance>,
    pub left_resonances: Vec<FusedRoomResonance>,
    pub right_resonances: Vec<FusedRoomResonance>,
    pub dampened_frequencies: Vec<DampenedFrequencyEntry>,
    pub distortion_left: ChannelDistortionSummary,
    pub distortion_right: ChannelDistortionSummary,
    pub waterfall_left: ChannelWaterfallSummary,
    pub waterfall_right: ChannelWaterfallSummary,
    pub lr_balance_1_3_oct_db: Option<f64>,
    pub lr_arrival_delay_us: Option<f64>,
    pub t3_delta_rms_db: Option<f64>,
    pub t4_prering_db: Option<f64>,
    #[serde(with = "crate::report::json_f64")]
    pub max_boost_db: f64,
    pub c8_passed: Option<bool>,
    pub c9_passed: Option<bool>,
    pub verification_checks: Vec<CriterionCheck>,
    pub experiment_summary: Option<ExperimentLogSummary>,
    /// Optional predicted position-move and acoustic-treatment advice when geometry is provided (D4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice: Option<RoomAdvice>,
    pub charts: RoomReportCharts,
    pub markdown_path: String,
    pub json_path: String,
}

/// Inputs required to build a complete AI-driven speakers & room report.
pub struct RoomReportInput<'a> {
    pub title: String,
    pub inspection: &'a InspectionResult,
    pub fir_left_8fs: &'a [f64],
    pub fir_right_8fs: &'a [f64],
    pub fir_sample_rate_hz: u32,
    pub max_boost_cap_db: f64,
    pub session: Option<&'a CapturedSession>,
    pub seed_left: Option<&'a Measurement>,
    pub seed_right: Option<&'a Measurement>,
    pub verify_report: Option<&'a AcousticVerificationReport>,
    pub experiment_summary: Option<&'a ExperimentLogSummary>,
    /// Optional shoebox room geometry enabling 5-method modal attribution & Outcome-B advice.
    pub geometry: Option<&'a RoomGeometryConfig>,
    pub mic_angle_deg: f64,
    pub cal_source_name: Option<String>,
}

/// Generate a complete self-contained Speakers & Room Report (`speakers_room_report.md`,
/// `speakers_room_report.json`, and 5 vector SVG charts under `out_dir/charts/`).
pub fn generate_room_report(
    out_dir: &Path,
    input: &RoomReportInput<'_>,
) -> Result<RoomReportData, String> {
    let charts_dir = out_dir.join("charts");
    fs::create_dir_all(&charts_dir)
        .map_err(|e| format!("failed to create '{}': {e}", charts_dir.display()))?;

    let grid = &input.inspection.grid;
    let freqs = &grid.freqs_hz;
    let fir_l_db =
        realized_response_db_on_grid(input.fir_left_8fs, input.fir_sample_rate_hz, freqs)?;
    let fir_r_db =
        realized_response_db_on_grid(input.fir_right_8fs, input.fir_sample_rate_hz, freqs)?;
    let max_boost_db = fir_l_db
        .iter()
        .chain(fir_r_db.iter())
        .copied()
        .fold(0.0_f64, f64::max);

    // 1. Align frequency response curves to 0 dB midband reference (300-2000 Hz) for crisp plotting.
    let target_ref = median_in_band(
        freqs,
        &input.inspection.left_target.target_db,
        300.0,
        2_000.0,
    );
    let left_target_rel: Vec<f64> = input
        .inspection
        .left_target
        .target_db
        .iter()
        .map(|&v| v - target_ref)
        .collect();
    let right_target_rel: Vec<f64> = input
        .inspection
        .right_target
        .target_db
        .iter()
        .map(|&v| v - target_ref)
        .collect();
    let sub100_target_profile: Vec<Sub100TargetPoint> = [31.5, 40.0, 50.0, 63.0, 80.0, 100.0]
        .iter()
        .map(|&f_band| {
            let idx = grid.nearest_index(f_band);
            Sub100TargetPoint {
                freq_hz: f_band,
                left_target_rel_db: left_target_rel[idx],
                right_target_rel_db: right_target_rel[idx],
                left_omni_comp_db: input
                    .inspection
                    .left_target
                    .omni_bass_compensation_db
                    .get(idx)
                    .copied()
                    .unwrap_or(0.0),
                right_omni_comp_db: input
                    .inspection
                    .right_target
                    .omni_bass_compensation_db
                    .get(idx)
                    .copied()
                    .unwrap_or(0.0),
                left_corr_db: fir_l_db[idx],
                right_corr_db: fir_r_db[idx],
            }
        })
        .collect();

    let (lb_rel, rb_rel, la_rel, ra_rel, delta_l_opt, delta_r_opt) =
        if let Some(vr) = input.verify_report {
            let off_l = median_in_band(freqs, &vr.left_active_db, 300.0, 2_000.0);
            let off_r = median_in_band(freqs, &vr.right_active_db, 300.0, 2_000.0);
            let lb: Vec<f64> = vr.left_bypass_db.iter().map(|&v| v - off_l).collect();
            let rb: Vec<f64> = vr.right_bypass_db.iter().map(|&v| v - off_r).collect();
            let la: Vec<f64> = vr.left_active_db.iter().map(|&v| v - off_l).collect();
            let ra: Vec<f64> = vr.right_active_db.iter().map(|&v| v - off_r).collect();
            let dl: Vec<f64> = vr
                .left_active_db
                .iter()
                .zip(vr.left_bypass_db.iter())
                .map(|(&a, &b)| a - b)
                .collect();
            let dr: Vec<f64> = vr
                .right_active_db
                .iter()
                .zip(vr.right_bypass_db.iter())
                .map(|(&a, &b)| a - b)
                .collect();
            (lb, rb, la, ra, Some(dl), Some(dr))
        } else {
            // Predicted curves when no live verification session was run.
            let lb_sm = smooth_fractional_octave(
                freqs,
                &input.inspection.left.spatial.power_avg_db,
                1.0 / 6.0,
            )?;
            let rb_sm = smooth_fractional_octave(
                freqs,
                &input.inspection.right.spatial.power_avg_db,
                1.0 / 6.0,
            )?;
            let la_raw: Vec<f64> = lb_sm
                .iter()
                .zip(fir_l_db.iter())
                .map(|(&m, &c)| m + c)
                .collect();
            let ra_raw: Vec<f64> = rb_sm
                .iter()
                .zip(fir_r_db.iter())
                .map(|(&m, &c)| m + c)
                .collect();
            let off_l = median_in_band(freqs, &la_raw, 300.0, 2_000.0);
            let off_r = median_in_band(freqs, &ra_raw, 300.0, 2_000.0);
            (
                lb_sm.iter().map(|&v| v - off_l).collect(),
                rb_sm.iter().map(|&v| v - off_r).collect(),
                la_raw.iter().map(|&v| v - off_l).collect(),
                ra_raw.iter().map(|&v| v - off_r).collect(),
                None,
                None,
            )
        };

    // 2. Analyze active IRs for post-correction phase, decay, distortion, and CSD waterfalls!
    let (active_phase_l, active_phase_r) = match input.session {
        Some(sess) => (
            extract_phase(&sess.left_active.measurement, grid),
            extract_phase(&sess.right_active.measurement, grid),
        ),
        None => (None, None),
    };
    let (active_decay_l, active_decay_r) = match input.session {
        Some(sess) => (
            extract_decay(&sess.left_active.measurement, grid),
            extract_decay(&sess.right_active.measurement, grid),
        ),
        None => (None, None),
    };

    // Prefer live Farina ESS distortion spectrum from FilterActive pass (falls back to Bypass or seed REW .mdat).
    let dist_spec_l: Option<&HarmonicDistortion> = input
        .session
        .and_then(|s| {
            s.left_active.measurement.distortion.as_ref().or(s
                .left_bypass
                .measurement
                .distortion
                .as_ref())
        })
        .or_else(|| input.seed_left.and_then(|m| m.distortion.as_ref()));
    let dist_spec_r: Option<&HarmonicDistortion> = input
        .session
        .and_then(|s| {
            s.right_active.measurement.distortion.as_ref().or(s
                .right_bypass
                .measurement
                .distortion
                .as_ref())
        })
        .or_else(|| input.seed_right.and_then(|m| m.distortion.as_ref()));

    let harm_l: Option<HarmonicAnalysis> = dist_spec_l
        .and_then(|d| analyze_harmonics(d, grid, &HarmonicConfig::default()).ok())
        .or_else(|| input.inspection.left.harmonics.clone());
    let harm_r: Option<HarmonicAnalysis> = dist_spec_r
        .and_then(|d| analyze_harmonics(d, grid, &HarmonicConfig::default()).ok())
        .or_else(|| input.inspection.right.harmonics.clone());

    // 3. Multi-method room resonance fusion (Magnitude + CSD Decay + Excess GD + Harmonics +
    //    optional theoretical shoebox modal/SBIR/ETC attribution).
    let left_etc_matches = input
        .verify_report
        .and_then(|v| v.t5_geometry_matches_left.as_deref())
        .or_else(|| {
            let m = &input.inspection.left.geometry_reflection_matches;
            (!m.is_empty()).then_some(m.as_slice())
        });
    let right_etc_matches = input
        .verify_report
        .and_then(|v| v.t5_geometry_matches_right.as_deref())
        .or_else(|| {
            let m = &input.inspection.right.geometry_reflection_matches;
            (!m.is_empty()).then_some(m.as_slice())
        });

    let left_resonances = detect_room_resonances_with_geometry(
        freqs,
        &input.inspection.left.bass,
        input.inspection.left.decay.as_ref(),
        input.inspection.left.phase.as_ref(),
        harm_l.as_ref(),
        Some(&fir_l_db),
        delta_l_opt.as_deref(),
        input.geometry,
        Some(Channel::Left),
        left_etc_matches,
    );
    let right_resonances = detect_room_resonances_with_geometry(
        freqs,
        &input.inspection.right.bass,
        input.inspection.right.decay.as_ref(),
        input.inspection.right.phase.as_ref(),
        harm_r.as_ref(),
        Some(&fir_r_db),
        delta_r_opt.as_deref(),
        input.geometry,
        Some(Channel::Right),
        right_etc_matches,
    );

    let advice = input.geometry.and_then(|geom| {
        let pos_labels: Vec<String> = input
            .inspection
            .left
            .measurement_metas
            .iter()
            .filter_map(|m| m.position_label.clone())
            .collect();
        build_room_advice(
            geom,
            &left_resonances,
            &right_resonances,
            left_etc_matches.unwrap_or(&[]),
            right_etc_matches.unwrap_or(&[]),
            &pos_labels,
            &MoveBoundsConfig::default(),
        )
        .ok()
    });

    // 4. Build explicit Dampened Frequencies table (every room mode / peak cut by >= 1.5 dB!).
    let dampened_frequencies = collect_dampened_frequencies(
        freqs,
        &left_resonances,
        &right_resonances,
        &fir_l_db,
        &fir_r_db,
        delta_l_opt.as_deref(),
        delta_r_opt.as_deref(),
        input.inspection.left.decay.as_ref(),
        active_decay_l.as_ref(),
        input.inspection.right.decay.as_ref(),
        active_decay_r.as_ref(),
    );

    // 5. Compute CSD Waterfalls (20-500 Hz, 0..350 ms) for Left & Right (using FilterActive if live,
    //    or Bypass/seed when offline — plus if live, render Left Active vs Right Active or Bypass vs Active).
    let wf_times = [
        0.0, 25.0, 50.0, 75.0, 100.0, 130.0, 165.0, 200.0, 240.0, 280.0, 320.0, 350.0,
    ];
    let wf_l_raw = input
        .session
        .and_then(|s| compute_wf_for_meas(&s.left_bypass.measurement, &wf_times));
    let wf_r_raw = input
        .session
        .and_then(|s| compute_wf_for_meas(&s.right_bypass.measurement, &wf_times));
    let wf_l = input
        .session
        .and_then(|s| compute_wf_for_meas(&s.left_active.measurement, &wf_times))
        .or_else(|| wf_l_raw.clone())
        .or_else(|| {
            input
                .seed_left
                .and_then(|m| compute_wf_for_meas(m, &wf_times))
        })
        .unwrap_or_else(|| flat_fallback_waterfall(&wf_times));
    let wf_r = input
        .session
        .and_then(|s| compute_wf_for_meas(&s.right_active.measurement, &wf_times))
        .or_else(|| wf_r_raw.clone())
        .or_else(|| {
            input
                .seed_right
                .and_then(|m| compute_wf_for_meas(m, &wf_times))
        })
        .unwrap_or_else(|| flat_fallback_waterfall(&wf_times));

    // 6. Render all 5 crisp vector SVG charts!
    let mut xo_markers = Vec::new();
    if let Some(ref p) = input.inspection.left.phase {
        match &p.topology {
            SpeakerTopology::ThreeWay {
                low_mid_crossover_hz,
                mid_high_crossover_hz,
                ..
            } => {
                xo_markers.push((
                    *low_mid_crossover_hz,
                    format!("L 3-way Low/Mid {:.0}Hz", low_mid_crossover_hz),
                ));
                xo_markers.push((
                    *mid_high_crossover_hz,
                    format!("Mid/High XO {:.0}Hz", mid_high_crossover_hz),
                ));
            }
            SpeakerTopology::TwoWay { crossover_hz, .. } => {
                xo_markers.push((*crossover_hz, format!("XO {:.0}Hz", crossover_hz)));
            }
            SpeakerTopology::FullRangeOrUnknown => {}
        }
    }

    let mic_sub = format!(
        "Mic angle: {:.0}° | Cal: {} | Filter rate: {} Hz | G_c: {:.2} dB",
        input.mic_angle_deg,
        input.cal_source_name.as_deref().unwrap_or("none"),
        input.fir_sample_rate_hz,
        max_boost_db
    );
    let svg_resp = render_frequency_response_svg(
        freqs,
        &lb_rel,
        &rb_rel,
        &la_rel,
        &ra_rel,
        &left_target_rel,
        Some(&right_target_rel),
        &xo_markers,
        &mic_sub,
    );

    let damp_markers: Vec<(f64, f64, String)> = dampened_frequencies
        .iter()
        .take(14)
        .map(|d| {
            (
                d.freq_hz,
                d.fir_cut_db,
                format!(
                    "{} {:.0}Hz ({:.1}dB)",
                    &d.channel[..1],
                    d.freq_hz,
                    d.fir_cut_db
                ),
            )
        })
        .collect();
    let svg_corr = render_correction_dampening_svg(
        freqs,
        &fir_l_db,
        &fir_r_db,
        &input.inspection.left_target.inter_resonance_lift_db,
        input.max_boost_cap_db,
        &damp_markers,
        "Dampened room modes marked in red; inter-resonance valley lift shaded in green",
    );

    let svg_dist = render_distortion_h2_h3_svg(
        dist_spec_l,
        dist_spec_r,
        "Farina ESS / REW frequency-resolved 2nd (H2) and 3rd (H3) harmonic distortion in dBc (and %)",
    );

    let wf_l_title = if input.session.is_some() {
        "Left Speaker — Corrected Room (Filter Active)"
    } else {
        "Left Speaker (Room CSD Waterfall)"
    };
    let wf_r_title = if input.session.is_some() {
        "Right Speaker — Corrected Room (Filter Active)"
    } else {
        "Right Speaker (Room CSD Waterfall)"
    };
    let svg_wf = render_csd_waterfall_svg(
        &wf_l,
        &wf_r,
        wf_l_raw.as_ref(),
        wf_r_raw.as_ref(),
        wf_l_title,
        wf_r_title,
        &left_resonances,
        &right_resonances,
        "Left column = Raw Room (Bypass), Right column = Corrected Room (Filter Active); Back = 0 ms (blue), Front = 350 ms (red)",
    );

    let zeros = vec![0.0_f64; freqs.len()];
    let gd_l_before = input
        .inspection
        .left
        .phase
        .as_ref()
        .map(|p| p.excess_gd_ms.as_slice())
        .unwrap_or(&zeros);
    let gd_r_before = input
        .inspection
        .right
        .phase
        .as_ref()
        .map(|p| p.excess_gd_ms.as_slice())
        .unwrap_or(&zeros);
    let gd_l_after = active_phase_l
        .as_ref()
        .map(|p| p.excess_gd_ms.as_slice())
        .unwrap_or(gd_l_before);
    let gd_r_after = active_phase_r
        .as_ref()
        .map(|p| p.excess_gd_ms.as_slice())
        .unwrap_or(gd_r_before);
    let svg_gd = render_crossover_phase_gd_svg(
        freqs,
        gd_l_before,
        gd_r_before,
        gd_l_after,
        gd_r_after,
        &xo_markers,
        "Direct-sound 8-cycle FDW excess group delay before (dashed) vs after (solid) all-pass linearization",
    );

    let write_svg = |name: &str, body: &str| -> Result<String, String> {
        let p = charts_dir.join(name);
        fs::write(&p, body).map_err(|e| format!("failed to write '{}': {e}", p.display()))?;
        Ok(format!("charts/{name}"))
    };
    let charts = RoomReportCharts {
        speakers_response_svg: write_svg("speakers_response.svg", &svg_resp)?,
        correction_dampening_svg: write_svg("correction_and_dampening.svg", &svg_corr)?,
        distortion_h2_h3_svg: write_svg("distortion_h2_h3.svg", &svg_dist)?,
        room_waterfall_svg: write_svg("room_waterfall.svg", &svg_wf)?,
        crossover_phase_gd_svg: write_svg("crossover_phase_gd.svg", &svg_gd)?,
    };

    // 7. Summaries for JSON & Markdown tables.
    let distortion_left = summarize_distortion(
        dist_spec_l,
        input.session.map(|s| &s.left_active.distortion),
    );
    let distortion_right = summarize_distortion(
        dist_spec_r,
        input.session.map(|s| &s.right_active.distortion),
    );
    let waterfall_left = ChannelWaterfallSummary {
        edt_ms: input.verify_report.map(|v| v.t5_etc_left.edt_ms),
        t20_ms: input.verify_report.map(|v| v.t5_etc_left.t20_ms),
        top_raw_decay_ridges_hz: top_decay_freqs(input.inspection.left.decay.as_ref()),
        top_corrected_decay_ridges_hz: top_decay_freqs(active_decay_l.as_ref()),
    };
    let waterfall_right = ChannelWaterfallSummary {
        edt_ms: input.verify_report.map(|v| v.t5_etc_right.edt_ms),
        t20_ms: input.verify_report.map(|v| v.t5_etc_right.t20_ms),
        top_raw_decay_ridges_hz: top_decay_freqs(input.inspection.right.decay.as_ref()),
        top_corrected_decay_ridges_hz: top_decay_freqs(active_decay_r.as_ref()),
    };

    let md_path = out_dir.join("speakers_room_report.md");
    let json_path = out_dir.join("speakers_room_report.json");
    let abs_md = fs::canonicalize(out_dir)
        .unwrap_or_else(|_| out_dir.to_path_buf())
        .join("speakers_room_report.md");
    let abs_json = fs::canonicalize(out_dir)
        .unwrap_or_else(|_| out_dir.to_path_buf())
        .join("speakers_room_report.json");

    let report_data = RoomReportData {
        title: input.title.clone(),
        dac_name: input
            .verify_report
            .map(|v| v.dac_name.clone())
            .unwrap_or_else(|| "Offline / Seed Analysis".to_string()),
        mic_name: input
            .verify_report
            .map(|v| v.mic_name.clone())
            .unwrap_or_else(|| "Seed Measurement".to_string()),
        mic_angle_deg: input.mic_angle_deg,
        cal_source_name: input.cal_source_name.clone(),
        playback_tier: input
            .verify_report
            .map(|v| v.playback_tier.clone())
            .unwrap_or_else(|| "Offline".to_string()),
        active_profile_hash: input
            .verify_report
            .and_then(|v| v.active_profile_hash.clone()),
        left_topology: input
            .inspection
            .left
            .phase
            .as_ref()
            .map(|p| p.topology.clone()),
        right_topology: input
            .inspection
            .right
            .phase
            .as_ref()
            .map(|p| p.topology.clone()),
        left_lf_rolloff_hz: input.inspection.left.bass.lf_rolloff_hz,
        right_lf_rolloff_hz: input.inspection.right.bass.lf_rolloff_hz,
        left_eq_lf_floor_hz: input.inspection.left_target.lf_rolloff_hz,
        right_eq_lf_floor_hz: input.inspection.right_target.lf_rolloff_hz,
        left_lf_corner_source: input.inspection.left_target.lf_corner_source,
        right_lf_corner_source: input.inspection.right_target.lf_corner_source,
        sub100_target_profile,
        left_sub100_pair: input.inspection.left.bass.sub_100_pair,
        right_sub100_pair: input.inspection.right.bass.sub_100_pair,
        left_sub50_resonance: input.inspection.left.bass.sub_50_resonance,
        right_sub50_resonance: input.inspection.right.bass.sub_50_resonance,
        left_resonances,
        right_resonances,
        dampened_frequencies,
        distortion_left,
        distortion_right,
        waterfall_left,
        waterfall_right,
        lr_balance_1_3_oct_db: input.verify_report.map(|v| v.t6_lr_level_max_diff_db),
        lr_arrival_delay_us: input.verify_report.map(|v| v.t6_lr_delay_diff_us),
        t3_delta_rms_db: input.verify_report.map(|v| v.t3_delta_rms_err_db),
        t4_prering_db: input.verify_report.map(|v| v.t4_pre_ringing_db),
        max_boost_db,
        c8_passed: input.verify_report.map(|v| v.c8_passed),
        c9_passed: input.verify_report.map(|v| v.c9_passed),
        verification_checks: input
            .verify_report
            .map(|v| v.checks.clone())
            .unwrap_or_default(),
        experiment_summary: input.experiment_summary.cloned(),
        advice,
        charts,
        markdown_path: abs_md.display().to_string(),
        json_path: abs_json.display().to_string(),
    };

    let md = format_room_report_markdown(&report_data);
    fs::write(&md_path, md).map_err(|e| format!("failed to write '{}': {e}", md_path.display()))?;
    let json_text = serde_json::to_string_pretty(&report_data)
        .map_err(|e| format!("failed to serialize speakers_room_report.json: {e}"))?;
    fs::write(&json_path, json_text)
        .map_err(|e| format!("failed to write '{}': {e}", json_path.display()))?;

    Ok(report_data)
}

fn format_room_report_markdown(r: &RoomReportData) -> String {
    let md_esc = crate::report::rew_export::sanitize_markdown_inline;
    let mut md = String::with_capacity(8_192);
    let _ = writeln!(md, "# {}\n", md_esc(&r.title));
    let _ = writeln!(
        md,
        "> **Measurement Setup:** DAC `{}` · Mic `{}` ({:.0}° listening position, cal `{}`) · Path `{}` · Max Boost `G_c = {:.2} dB`",
        md_esc(&r.dac_name),
        md_esc(&r.mic_name),
        r.mic_angle_deg,
        md_esc(r.cal_source_name.as_deref().unwrap_or("none")),
        md_esc(&r.playback_tier),
        r.max_boost_db
    );
    if let Some(ref hash) = r.active_profile_hash {
        let _ = writeln!(md, "> **Active FIR Profile Hash:** `{}`", md_esc(hash));
    }
    let _ = writeln!(md);

    // 1. Detected Speaker Architecture
    let _ = writeln!(
        md,
        "## 1. Detected Speaker Topology & Low-Frequency Capabilities\n"
    );
    for (name, topo, f6, eq_f6, corner_src, pair, sub50) in [
        (
            "Left",
            &r.left_topology,
            r.left_lf_rolloff_hz,
            r.left_eq_lf_floor_hz,
            r.left_lf_corner_source,
            r.left_sub100_pair,
            r.left_sub50_resonance,
        ),
        (
            "Right",
            &r.right_topology,
            r.right_lf_rolloff_hz,
            r.right_eq_lf_floor_hz,
            r.right_lf_corner_source,
            r.right_sub100_pair,
            r.right_sub50_resonance,
        ),
    ] {
        let topo_str = match topo {
            Some(SpeakerTopology::ThreeWay {
                low_mid_crossover_hz,
                mid_high_crossover_hz,
                low_mid_excess_gd_ms,
                mid_high_excess_gd_ms,
            }) => format!(
                "**3-Way** (low/mid `{:.0} Hz` [`{:.2} ms`], mid/high `{:.0} Hz` [`{:.2} ms`])",
                low_mid_crossover_hz,
                low_mid_excess_gd_ms,
                mid_high_crossover_hz,
                mid_high_excess_gd_ms
            ),
            Some(SpeakerTopology::TwoWay {
                crossover_hz,
                excess_gd_ms,
            }) => format!(
                "**2-Way** (mid/high `{:.0} Hz` [`{:.2} ms`])",
                crossover_hz, excess_gd_ms
            ),
            _ => "Full-Range / Unknown".to_string(),
        };
        let eq_note = if eq_f6 > 0.0 && eq_f6 < f6 - 0.5 {
            format!(" → Open-Baffle 3-Way dipole EQ floor: **`{eq_f6:.1} Hz`**")
        } else {
            String::new()
        };
        let _ = writeln!(
            md,
            "- **{name} Speaker:** {topo_str} · LF protection corner: **`{f6:.1} Hz`** (`{}`){eq_note}",
            corner_src.label()
        );
        if let Some(p) = pair {
            let _ = writeln!(
                md,
                "  - Dual `< 100 Hz` resonances: **`{:.1} Hz`** (+{:.1} dB) & **`{:.1} Hz`** (+{:.1} dB) → valley at **`{:.1} Hz`** (depth `{:.1} dB`, lifted smoothly by target curve)",
                p.low_res.freq_hz,
                p.low_res.prominence_db,
                p.high_res.freq_hz,
                p.high_res.prominence_db,
                p.valley_hz,
                p.valley_depth_db
            );
        }
        if let Some(s50) = sub50 {
            let _ = writeln!(
                md,
                "  - Sub-50 Hz secondary resonance (below penalized ~50 Hz mode): **`{:.1} Hz`** (+{:.1} dB)",
                s50.freq_hz, s50.prominence_db
            );
        }
    }
    let _ = writeln!(md);

    if !r.sub100_target_profile.is_empty() {
        let _ = writeln!(
            md,
            "### Asymmetric Sub-100 Hz Omnidirectional Bass Targets\n"
        );
        let _ = writeln!(
            md,
            "Below `100 Hz`, bass radiation is strictly omnidirectional; each speaker uses its own capability-adapted target curve (with smooth power-sum compensation when one speaker extends deeper than the other), while targets `>= 100 Hz` remain matched for stereo imaging.\n"
        );
        let _ = writeln!(
            md,
            "| Band (Hz) | Left Target (rel mid) | Right Target (rel mid) | L−R Target Δ | Left Omni Comp | Right Omni Comp | Left FIR | Right FIR |"
        );
        let _ = writeln!(md, "|---:|---:|---:|---:|---:|---:|---:|---:|");
        for pt in &r.sub100_target_profile {
            let _ = writeln!(
                md,
                "| {:.1} | {:+.1} dB | {:+.1} dB | {:+.1} dB | {:+.1} dB | {:+.1} dB | {:+.1} dB | {:+.1} dB |",
                pt.freq_hz,
                pt.left_target_rel_db,
                pt.right_target_rel_db,
                pt.left_target_rel_db - pt.right_target_rel_db,
                pt.left_omni_comp_db,
                pt.right_omni_comp_db,
                pt.left_corr_db,
                pt.right_corr_db
            );
        }
        let _ = writeln!(md);
    }

    // 2. Final Speakers Response Curves
    let _ = writeln!(md, "## 2. Final Speakers Frequency Response\n");
    let _ = writeln!(
        md,
        "![Final Speakers Frequency Response]({})\n",
        r.charts.speakers_response_svg
    );
    if let (Some(lr_db), Some(lr_us)) = (r.lr_balance_1_3_oct_db, r.lr_arrival_delay_us) {
        let _ = writeln!(
            md,
            "- **Acoustic L/R 1/3-Octave Balance:** `{lr_db:.2} dB` · **L/R Arrival Time Alignment:** `{lr_us:.1} µs`"
        );
    }
    if let (Some(t3), Some(t4)) = (r.t3_delta_rms_db, r.t4_prering_db) {
        let _ = writeln!(
            md,
            "- **Realized FIR Transfer Fidelity (`T3`):** `{t3:.2} dB RMS` · **Acoustic Pre-Ringing (`T4`):** `{t4:.1} dB`\n"
        );
    }

    // 3. Multi-Method Room Resonances & Dampened Frequencies
    let _ = writeln!(
        md,
        "## 3. Multi-Method Room Resonances & Dampened Frequencies\n"
    );
    let _ = writeln!(
        md,
        "Room resonances are cross-validated across **four independent acoustic methods**: `magnitude_prominence` (1/12-oct + sub-100 Hz dual/sub-50 Hz scan), `csd_slow_decay` (8-cycle waterfall lingering energy), `excess_group_delay` (phase/GD anomaly), and `harmonic_excitation` (H2/H3 cabinet/driver stress).\n"
    );
    let _ = writeln!(
        md,
        "![FIR Correction and Dampened Room Resonances]({})\n",
        r.charts.correction_dampening_svg
    );

    let _ = writeln!(md, "### Frequencies Dampened to Fix the Room\n");
    if r.dampened_frequencies.is_empty() {
        let _ = writeln!(md, "_No frequencies required > 1.5 dB attenuation._\n");
    } else {
        let _ = writeln!(
            md,
            "| Channel | Freq (Hz) | FIR Dampening (dB) | Measured Acoustic Δ (dB) | Raw Peak (dB) | CSD Decay Excess (dB) | Detection Methods |"
        );
        let _ = writeln!(md, "|---|---:|---:|---:|---:|---:|---|");
        for d in r.dampened_frequencies.iter().take(16) {
            let meas_str = d
                .measured_reduction_db
                .map(|v| format!("{v:+.1}"))
                .unwrap_or_else(|| "—".to_string());
            let _ = writeln!(
                md,
                "| {} | **{:.1}** | `{:+.1}` | {} | +{:.1} | {:.1} | `{}` |",
                d.channel,
                d.freq_hz,
                d.fir_cut_db,
                meas_str,
                d.raw_prominence_db,
                d.decay_excess_db,
                d.detection_methods.join("`, `")
            );
        }
        let _ = writeln!(md);
    }

    if let Some(ref adv) = r.advice {
        let _ = writeln!(md, "{}", format_advice_markdown(adv));
    }

    // 4. Harmonic Distortion (H2 & H3)
    let _ = writeln!(
        md,
        "## 4. Harmonic Distortion Analysis (2nd & 3rd Harmonics)\n"
    );
    let _ = writeln!(
        md,
        "![Harmonic Distortion H2 and H3]({})\n",
        r.charts.distortion_h2_h3_svg
    );
    let _ = writeln!(
        md,
        "| Channel | Broadband THD | Midband H2 (100Hz–5kHz) | Midband H3 (100Hz–5kHz) | Peak H2 (Freq / Level) | Peak H3 (Freq / Level) |"
    );
    let _ = writeln!(md, "|---|---:|---:|---:|---:|---:|");
    for (name, ds) in [("Left", &r.distortion_left), ("Right", &r.distortion_right)] {
        let fmt_opt_pct = |o: Option<f64>| {
            o.map(|v| format!("{v:.2}%"))
                .unwrap_or_else(|| "—".to_string())
        };
        let fmt_mid = |dbc: Option<f64>, pct: Option<f64>| match (dbc, pct) {
            (Some(d), Some(p)) => format!("{d:.1} dBc ({p:.2}%)"),
            _ => "—".to_string(),
        };
        let fmt_peak = |f: Option<f64>, dbc: Option<f64>, pct: Option<f64>| match (f, dbc, pct) {
            (Some(hz), Some(d), Some(p)) => format!("{hz:.0} Hz ({d:.1} dBc / {p:.2}%)"),
            _ => "—".to_string(),
        };
        let _ = writeln!(
            md,
            "| {name} | {} | {} | {} | {} | {} |",
            fmt_opt_pct(ds.broadband_thd_percent),
            fmt_mid(ds.midband_h2_dbc, ds.midband_h2_percent),
            fmt_mid(ds.midband_h3_dbc, ds.midband_h3_percent),
            fmt_peak(ds.peak_h2_hz, ds.peak_h2_dbc, ds.peak_h2_percent),
            fmt_peak(ds.peak_h3_hz, ds.peak_h3_dbc, ds.peak_h3_percent),
        );
    }
    let _ = writeln!(md);

    // 5. Room CSD Waterfall & Decay
    let _ = writeln!(md, "## 5. Room Cumulative Spectral Decay (CSD) Waterfall\n");
    let _ = writeln!(
        md,
        "![Room CSD Waterfall]({})\n",
        r.charts.room_waterfall_svg
    );
    for (name, wf) in [("Left", &r.waterfall_left), ("Right", &r.waterfall_right)] {
        let edt = wf
            .edt_ms
            .map(|v| format!("{v:.1} ms"))
            .unwrap_or_else(|| "—".to_string());
        let t20 = wf
            .t20_ms
            .map(|v| format!("{v:.1} ms"))
            .unwrap_or_else(|| "—".to_string());
        let _ = writeln!(
            md,
            "- **{name} Room Decay:** EDT = `{edt}` · T20 = `{t20}` · Raw decay ridges: `{:?}` Hz · Corrected ridges: `{:?}` Hz",
            wf.top_raw_decay_ridges_hz, wf.top_corrected_decay_ridges_hz
        );
    }
    let _ = writeln!(md);

    // 6. Crossover Phase & Excess Group Delay
    let _ = writeln!(md, "## 6. Crossover Phase & Excess Group Delay\n");
    let _ = writeln!(
        md,
        "![Crossover Excess Group Delay]({})\n",
        r.charts.crossover_phase_gd_svg
    );

    // 7. Recursive Self-Improving Optimization Convergence (when experiment_log.json is present)
    if let Some(ref exp) = r.experiment_summary {
        let _ = writeln!(
            md,
            "## 7. Recursive Self-Improving Optimization Convergence (Selected: Iteration {})\n",
            exp.best_iteration
        );
        let _ = writeln!(
            md,
            "| Iter | Score | Mag RMS L/R (dB) | Inter-Res Err L/R (dB) | L/R Match (dB) | XO GD L/R (ms) | T3 Delta (dB) | T4 Pre-Ring (dB) | `G_c` (dB) |"
        );
        let _ = writeln!(md, "|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
        for it in &exp.iterations {
            let best_tag = if it.iteration == exp.best_iteration {
                " (BEST)"
            } else {
                ""
            };
            let _ = writeln!(
                md,
                "| {}{} | {:.3} | {:.2} / {:.2} | {:.2} / {:.2} | {:.2} | {:.3} / {:.3} | {:.2} | {:.1} | {:.2} |",
                it.iteration,
                best_tag,
                it.score,
                it.mag_rms_err_l_db,
                it.mag_rms_err_r_db,
                it.inter_res_err_l_db.unwrap_or(0.0),
                it.inter_res_err_r_db.unwrap_or(0.0),
                it.lr_match_rms_db,
                it.xo_excess_gd_l_ms,
                it.xo_excess_gd_r_ms,
                it.t3_delta_rms_db,
                it.t4_prering_db,
                it.max_boost_db
            );
        }
        let _ = writeln!(md);
    }

    // 8. Closed-Loop Acoustic Verification Scorecard (if live/simulated session present)
    if !r.verification_checks.is_empty() {
        let sec = if r.experiment_summary.is_some() { 8 } else { 7 };
        let _ = writeln!(
            md,
            "## {sec}. Closed-Loop Acoustic Verification Scorecard\n"
        );
        let _ = writeln!(md, "| Check | Status | Summary |");
        let _ = writeln!(md, "|---|:---:|---|");
        for c in &r.verification_checks {
            let _ = writeln!(
                md,
                "| `{}` | {} | {} |",
                c.id,
                if c.passed { "PASS" } else { "FAIL" },
                c.summary
            );
        }
        let _ = writeln!(md);
    }

    md
}

fn median_in_band(freqs: &[f64], vals: &[f64], lo: f64, hi: f64) -> f64 {
    let mut v: Vec<f64> = freqs
        .iter()
        .zip(vals.iter())
        .filter(|&(&f, _)| f >= lo && f <= hi)
        .map(|(_, &y)| y)
        .filter(|y| y.is_finite())
        .collect();
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn extract_phase(m: &Measurement, grid: &LogFreqGrid) -> Option<PhaseAnalysis> {
    let ir = m.ir.as_deref()?;
    let sr = m.sample_rate_hz?;
    let arr = find_direct_arrival(ir, m.ir_peak_index).ok()?;
    analyze_direct_phase(ir, sr, arr, grid).ok()
}

fn extract_decay(m: &Measurement, grid: &LogFreqGrid) -> Option<DecayAnalysis> {
    let ir = m.ir.as_deref()?;
    let sr = m.sample_rate_hz?;
    let arr = find_direct_arrival(ir, m.ir_peak_index).ok()?;
    analyze_decay(ir, sr, arr.peak_index, grid, &DecayConfig::default()).ok()
}

fn compute_wf_for_meas(m: &Measurement, times_ms: &[f64]) -> Option<WaterfallMatrix> {
    let ir = m.ir.as_deref()?;
    let sr = m.sample_rate_hz?;
    let arr = find_direct_arrival(ir, m.ir_peak_index).ok()?;
    compute_csd_waterfall(ir, sr, arr.peak_index, 20.0, 500.0, times_ms).ok()
}

fn flat_fallback_waterfall(times_ms: &[f64]) -> WaterfallMatrix {
    let grid = LogFreqGrid::new(20.0, 500.0, 24.0).unwrap();
    let slices_db = times_ms
        .iter()
        .map(|&t| vec![(-t * 0.12).clamp(-48.0, 0.0); grid.len()])
        .collect();
    WaterfallMatrix {
        freqs_hz: grid.freqs_hz,
        times_ms: times_ms.to_vec(),
        slices_db,
        peak_ref_db: 0.0,
    }
}

fn top_decay_freqs(d: Option<&DecayAnalysis>) -> Vec<f64> {
    d.map(|da| {
        da.peaks
            .iter()
            .filter(|p| p.freq_hz <= 600.0)
            .take(5)
            .map(|p| (p.freq_hz * 10.0).round() / 10.0)
            .collect()
    })
    .unwrap_or_default()
}

fn summarize_distortion(
    spec: Option<&HarmonicDistortion>,
    broadband: Option<&crate::measure::deconv::SweepDistortionMetrics>,
) -> ChannelDistortionSummary {
    let bb_thd = broadband.map(|b| b.broadband_thd_percent);
    let bb_h2 = broadband.and_then(|b| {
        b.harmonic_orders_dbc
            .iter()
            .find(|(k, _)| *k == 2)
            .map(|(_, dbc)| 100.0 * 10.0_f64.powf(dbc / 20.0))
    });
    let bb_h3 = broadband.and_then(|b| {
        b.harmonic_orders_dbc
            .iter()
            .find(|(k, _)| *k == 3)
            .map(|(_, dbc)| 100.0 * 10.0_f64.powf(dbc / 20.0))
    });

    let mut peak_h2: Option<(f64, f64)> = None;
    let mut peak_h3: Option<(f64, f64)> = None;
    let mut worst_thd: Option<(f64, f64)> = None;
    let mut mid_h2_vals: Vec<f64> = Vec::new();
    let mut mid_h3_vals: Vec<f64> = Vec::new();

    if let Some(d) = spec {
        for (i, &f) in d.freqs_hz.iter().enumerate() {
            if !(40.0..=6_000.0).contains(&f) {
                continue;
            }
            let fund = d.fundamental_spl_db.get(i).copied().unwrap_or(-200.0);
            let nf = d.noise_floor_spl_db.get(i).copied().unwrap_or(-200.0);
            if !fund.is_finite() || !nf.is_finite() || fund - nf < 12.0 {
                continue;
            }
            if let Some(h2) = d.harmonic_dbc(2, i)
                && h2 > -90.0
            {
                if (100.0..=5_000.0).contains(&f) {
                    mid_h2_vals.push(h2);
                }
                if peak_h2.is_none_or(|(_, v)| h2 > v) {
                    peak_h2 = Some((f, h2));
                }
            }
            if let Some(h3) = d.harmonic_dbc(3, i)
                && h3 > -90.0
            {
                if (100.0..=5_000.0).contains(&f) {
                    mid_h3_vals.push(h3);
                }
                if peak_h3.is_none_or(|(_, v)| h3 > v) {
                    peak_h3 = Some((f, h3));
                }
            }
            if let Some(tp) = d.thd_percent(i)
                && tp.is_finite()
                && worst_thd.is_none_or(|(_, v)| tp > v)
            {
                worst_thd = Some((f, tp));
            }
        }
    }
    mid_h2_vals.sort_by(f64::total_cmp);
    mid_h3_vals.sort_by(f64::total_cmp);
    let midband_h2_dbc = mid_h2_vals.get(mid_h2_vals.len() / 2).copied();
    let midband_h3_dbc = mid_h3_vals.get(mid_h3_vals.len() / 2).copied();

    ChannelDistortionSummary {
        broadband_thd_percent: bb_thd,
        broadband_h2_percent: bb_h2,
        broadband_h3_percent: bb_h3,
        midband_h2_dbc,
        midband_h2_percent: midband_h2_dbc.map(|d| 100.0 * 10.0_f64.powf(d / 20.0)),
        midband_h3_dbc,
        midband_h3_percent: midband_h3_dbc.map(|d| 100.0 * 10.0_f64.powf(d / 20.0)),
        peak_h2_hz: peak_h2.map(|(f, _)| f),
        peak_h2_dbc: peak_h2.map(|(_, d)| d),
        peak_h2_percent: peak_h2.map(|(_, d)| 100.0 * 10.0_f64.powf(d / 20.0)),
        peak_h3_hz: peak_h3.map(|(f, _)| f),
        peak_h3_dbc: peak_h3.map(|(_, d)| d),
        peak_h3_percent: peak_h3.map(|(_, d)| 100.0 * 10.0_f64.powf(d / 20.0)),
        worst_thd_hz: worst_thd.map(|(f, _)| f),
        worst_thd_percent: worst_thd.map(|(_, p)| p),
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_dampened_frequencies(
    freqs: &[f64],
    left_res: &[FusedRoomResonance],
    right_res: &[FusedRoomResonance],
    fir_l_db: &[f64],
    fir_r_db: &[f64],
    delta_l: Option<&[f64]>,
    delta_r: Option<&[f64]>,
    raw_dec_l: Option<&DecayAnalysis>,
    act_dec_l: Option<&DecayAnalysis>,
    raw_dec_r: Option<&DecayAnalysis>,
    act_dec_r: Option<&DecayAnalysis>,
) -> Vec<DampenedFrequencyEntry> {
    let mut out = Vec::new();
    let nearest = |f_target: f64| -> usize {
        let p = freqs.partition_point(|&f| f < f_target);
        if p == 0 {
            0
        } else if p >= freqs.len() {
            freqs.len() - 1
        } else if (freqs[p] - f_target).abs() < (freqs[p - 1] - f_target).abs() {
            p
        } else {
            p - 1
        }
    };

    for (ch_name, res_list, fir_db, delta_opt, raw_dec, act_dec) in [
        ("Left", left_res, fir_l_db, delta_l, raw_dec_l, act_dec_l),
        ("Right", right_res, fir_r_db, delta_r, raw_dec_r, act_dec_r),
    ] {
        // 1. Add every fused room resonance that received meaningful FIR attenuation (<= -1.5 dB).
        for r in res_list {
            let idx = nearest(r.freq_hz);
            let cut = fir_db[idx];
            if cut <= -1.5 {
                let dec_imp = match (raw_dec, act_dec) {
                    (Some(rd), Some(ad)) => Some(rd.excess_db[idx] - ad.excess_db[idx]),
                    _ => None,
                };
                out.push(DampenedFrequencyEntry {
                    channel: ch_name.to_string(),
                    freq_hz: r.freq_hz,
                    fir_cut_db: cut,
                    measured_reduction_db: delta_opt.and_then(|d| d.get(idx).copied()),
                    raw_prominence_db: r.prominence_db,
                    decay_excess_db: r.decay_excess_db,
                    decay_improvement_db: dec_imp,
                    detection_methods: r.methods.clone(),
                });
            }
        }

        // 2. Also capture any deep local FIR cut troughs (<= -4.0 dB in 25..1000 Hz) not already listed!
        for i in 1..freqs.len().saturating_sub(1) {
            let f = freqs[i];
            if !(25.0..=1_000.0).contains(&f) {
                continue;
            }
            if fir_db[i] <= fir_db[i - 1] && fir_db[i] <= fir_db[i + 1] && fir_db[i] <= -4.0 {
                let already = out
                    .iter()
                    .any(|e| e.channel == ch_name && (e.freq_hz / f).log2().abs() < 0.20);
                if !already {
                    out.push(DampenedFrequencyEntry {
                        channel: ch_name.to_string(),
                        freq_hz: f,
                        fir_cut_db: fir_db[i],
                        measured_reduction_db: delta_opt.and_then(|d| d.get(i).copied()),
                        raw_prominence_db: -fir_db[i],
                        decay_excess_db: raw_dec.map(|d| d.excess_db[i]).unwrap_or(0.0),
                        decay_improvement_db: match (raw_dec, act_dec) {
                            (Some(rd), Some(ad)) => Some(rd.excess_db[i] - ad.excess_db[i]),
                            _ => None,
                        },
                        detection_methods: vec!["fir_peak_cut".to_string()],
                    });
                }
            }
        }
    }

    // Sort by deepest FIR dampening first so the most critical room fixes sit at the top!
    out.sort_by(|a, b| a.fir_cut_db.total_cmp(&b.fir_cut_db));
    out
}

/// Return the absolute directory path of the default `roomfir` report folder if present.
pub fn default_report_dir(profile_dir: &Path) -> PathBuf {
    profile_dir.join("room_report")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarize_distortion_skips_nan_noise_floor_bins() {
        let hd = HarmonicDistortion {
            freqs_hz: vec![100.0, 200.0],
            fundamental_spl_db: vec![80.0, 80.0],
            harmonics_spl_db: vec![vec![60.0, 30.0], vec![50.0, 25.0]],
            noise_floor_spl_db: vec![f64::NAN, 40.0],
        };
        let s = summarize_distortion(Some(&hd), None);
        assert_eq!(
            s.peak_h2_hz,
            Some(200.0),
            "NaN noise-floor bin at 100 Hz must be ignored, got {s:?}"
        );
        assert_eq!(s.peak_h3_hz, Some(200.0));
    }
}
