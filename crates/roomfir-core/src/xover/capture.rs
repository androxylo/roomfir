// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Live crossover measurement capture (`xo_measurement_capture`, Step X9, §6.7, D5, D11).
//!
//! Reuses `measure::{sweep, deconv, session}` (`AcousticTransceiver`, `WasapiHardwareTransceiver`,
//! `SimulatedRoomTransceiver`) with zero duplicated hardware or DSP code:
//! - Single-channel excitation for the measured speaker side, with an optional REW-style
//!   **acoustic timing reference chirp** on the opposite channel so separate captures stay
//!   phase-comparable (`TimingBasis::Acoustic`) despite USB DAC/mic latency jitter.
//! - Hardcoded D11 tweeter-only sweep floor (`TWEETER_MIN_SWEEP_HZ = 800.0`, no override).
//! - Explicit `confirm_playback` safety gate + level cap + post-capture clip guard.
//! - Full raw microphone recording WAV + `capture.yaml` + `meta.yaml` + immediate digest (D5).

use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::sync::atomic::AtomicBool;

use realfft::RealFftPlanner;
use realfft::num_complex::Complex64;
use serde::{Deserialize, Serialize};

use crate::analysis::db_to_mag;
use crate::io::cal::MicCalibration;
use crate::measure::deconv::deconvolve_sweep;
use crate::measure::session::{
    AcousticTransceiver, ExcitationChannel, WasapiHardwareTransceiver,
    validate_hardware_capture_duration,
};
use crate::measure::sweep::{SweepConfig, generate_exponential_sweep};
use crate::xover::bands::derive_band_plan;
use crate::xover::blocks::expand_way;
use crate::xover::digest::compute_and_store_digest;
use crate::xover::impedance_fit::{DriverImpedanceModel, load_impedance_estimate};
use crate::xover::problems::reconcile_problems_for_digest;
use crate::xover::provenance::{
    JournalEvent, now_utc_iso8601, sanitize_device_name, validate_xo_id,
};
use crate::xover::repo::auto_commit_project_paths;
use crate::xover::schema::{
    AngleSpec, AuthorKind, ConditionsMeta, DriveSpec, DriverMounting, GatingMeta, InactiveHandling,
    MeasurementKind, MicMeta, Polarity, ProbeSpec, Side, SourceMeta, SweepMeta, TimingBasis,
    TimingMeta, XO_CAPTURE_SCHEMA, XO_MEASUREMENT_SCHEMA, XoCaptureMeta, XoMeasurementMeta,
    XoProject, XoState,
};
use crate::xover::simulate::eval_expanded_way_at_freq;
use crate::xover::store::{ProjectLock, StoreMutation, XoProjectStore, atomic_write_str};
use crate::xover::{TWEETER_MIN_SWEEP_HZ, is_tweeter_way_in_state};

/// Default crossover capture sweep parameters.
pub const DEFAULT_XO_CAPTURE_START_HZ: f64 = 20.0;
pub const DEFAULT_XO_CAPTURE_END_HZ: f64 = 20_000.0;
pub const DEFAULT_XO_CAPTURE_DURATION_S: f64 = 2.0;
pub const DEFAULT_XO_DETAIL_DURATION_S: f64 = 4.0;
pub const DEFAULT_XO_CAPTURE_LEVEL_DBFS: f64 = -12.0;
pub const DEFAULT_XO_MAX_LEVEL_DBFS: f64 = -6.0;
/// Hard non-overridable ceiling on sweep level in dBFS (E-7 / F-4).
pub const HARD_MAX_XO_LEVEL_DBFS: f64 = -6.0;
/// Minimum required high-pass attenuation at <= 400 Hz (vs tweeter passband) before allowing
/// a multi-way sweep below `TWEETER_MIN_SWEEP_HZ` (E-2, E2-4).
pub const TWEETER_HP_MIN_ATTEN_DB: f64 = 12.0;
/// Minimum required high-pass attenuation across 400..800 Hz (covering tweeter fs peak, E2-4).
pub const TWEETER_HP_MID_MIN_ATTEN_DB: f64 = 6.0;
/// Maximum tweeter-only detail pass duration in seconds to cap thermal dwell (E2-8).
pub const MAX_TWEETER_DETAIL_DURATION_S: f64 = 8.0;
/// Maximum per-pass sweep duration in seconds whenever any active way is a tweeter (LIVE-1 / LIVE-6).
pub const MAX_TWEETER_PASS_DURATION_S: f64 = MAX_TWEETER_DETAIL_DURATION_S;
pub const DEFAULT_XO_PLAYBACK_GAIN_DB: f64 = -3.0;

/// Parameters for one live or simulated crossover capture (`xo_measurement_capture`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XoCaptureRequest {
    pub side: Side,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    pub kind: MeasurementKind,
    pub active_ways: Vec<String>,
    #[serde(default)]
    pub inactive_handling: InactiveHandling,
    #[serde(default)]
    pub polarity_override: BTreeMap<String, Polarity>,
    #[serde(default)]
    pub crossover: Option<String>,
    pub position: String,
    #[serde(default)]
    pub angle: Option<AngleSpec>,
    #[serde(default)]
    pub mounting: Option<DriverMounting>,
    #[serde(default)]
    pub probe: Option<ProbeSpec>,
    #[serde(default)]
    pub fir: Option<String>,
    #[serde(default)]
    pub repeat_of: Option<String>,
    #[serde(default)]
    pub conditions: Option<ConditionsMeta>,
    /// Requested sweep start Hz (always clamped to >= 800 Hz for tweeter-only captures, D11).
    #[serde(default = "default_start_hz")]
    pub start_hz: f64,
    #[serde(default = "default_end_hz")]
    pub end_hz: f64,
    #[serde(default = "default_duration_s")]
    pub duration_s: f64,
    #[serde(default = "default_level_dbfs")]
    pub level_dbfs: f64,
    #[serde(default = "default_max_level_dbfs")]
    pub max_level_dbfs: f64,
    #[serde(default = "default_playback_gain_db")]
    pub playback_gain_db: f64,
    /// When `true`, prepend a high-frequency timing reference chirp on the opposite channel
    /// so separate captures share a locked phase reference (`TimingBasis::Acoustic`).
    #[serde(default)]
    pub acoustic_timing_ref: bool,
    /// Optional explicit excitation channel override (defaults to `side`).
    #[serde(default)]
    pub excitation_channel: Option<Side>,
    /// Explicit safety confirmation required before emitting sound to live hardware.
    #[serde(default)]
    pub confirm_playback: bool,
    /// Optional microphone calibration orientation angle (e.g. `0.0` for 1 m on-axis).
    #[serde(default)]
    pub mic_angle_deg: Option<f64>,
    /// When `true` (default), automatically follow the broadband sweep with a second high-density
    /// sweep spanning the crossover region (`[min_xo/4 .. max_xo*4]`, respecting D11 `>= 800 Hz`
    /// for tweeters) and seamlessly splice it into the composite IR for maximum accuracy.
    #[serde(default = "default_xo_detail_sweep")]
    pub xo_detail_sweep: bool,
    /// Duration in seconds of the detailed crossover-region sweep (default `4.0` s).
    #[serde(default = "default_xo_detail_duration_s")]
    pub xo_detail_duration_s: f64,
}

fn default_xo_detail_sweep() -> bool {
    true
}
fn default_xo_detail_duration_s() -> f64 {
    DEFAULT_XO_DETAIL_DURATION_S
}

fn default_start_hz() -> f64 {
    DEFAULT_XO_CAPTURE_START_HZ
}
fn default_end_hz() -> f64 {
    DEFAULT_XO_CAPTURE_END_HZ
}
fn default_duration_s() -> f64 {
    DEFAULT_XO_CAPTURE_DURATION_S
}
fn default_level_dbfs() -> f64 {
    DEFAULT_XO_CAPTURE_LEVEL_DBFS
}
fn default_max_level_dbfs() -> f64 {
    DEFAULT_XO_MAX_LEVEL_DBFS
}
fn default_playback_gain_db() -> f64 {
    DEFAULT_XO_PLAYBACK_GAIN_DB
}

/// Result returned by [`capture_xo_measurement`] / [`capture_xo_measurement_live`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XoCaptureResult {
    pub measurement: XoMeasurementMeta,
    pub capture: XoCaptureMeta,
    pub ref_level_db: f64,
    pub gate_valid_above_hz: f64,
    pub broadband_thd_percent: f64,
    pub wiring_prompt: String,
}

/// Outcome of [`validate_capture_request`] (D11 safety guard + effective sweep start/durations).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct XoCaptureSafetyCheck {
    pub tweeter_floor_required: bool,
    pub effective_start_hz: f64,
    pub tweeter_floor_clamped: bool,
    pub effective_duration_s: f64,
    pub effective_xo_detail_duration_s: f64,
    pub tweeter_duration_clamped: bool,
    pub safety_note: Option<String>,
}

/// Build the explicit human wiring prompt and safety notice for a capture request.
pub fn build_capture_wiring_prompt(
    project: &XoProject,
    state: Option<&XoState>,
    req: &XoCaptureRequest,
) -> (String, Option<String>) {
    let has_tw = request_includes_tweeter(req, project, state);
    let is_tw = is_request_tweeter_clamped(req, project, state);
    let eff_dur = if has_tw {
        req.duration_s.min(MAX_TWEETER_PASS_DURATION_S)
    } else {
        req.duration_s
    };
    let eff_detail_dur = if has_tw {
        req.xo_detail_duration_s.min(MAX_TWEETER_DETAIL_DURATION_S)
    } else {
        req.xo_detail_duration_s
    };
    let mut safety_parts = Vec::new();
    if is_tw {
        safety_parts.push(format!(
            "D11 HARD FLOOR: tweeter sweep automatically starts at >= {TWEETER_MIN_SWEEP_HZ:.0} Hz (no override)."
        ));
    }
    if has_tw
        && (eff_dur < req.duration_s
            || (req.xo_detail_sweep && eff_detail_dur < req.xo_detail_duration_s))
    {
        safety_parts.push(format!(
            "D11 THERMAL DWELL CAP: active tweeter sweep duration capped at {MAX_TWEETER_PASS_DURATION_S:.1} s per pass."
        ));
    }
    let safety = if safety_parts.is_empty() {
        None
    } else {
        Some(safety_parts.join(" "))
    };
    let side_str = req.side.as_str();
    let mut prompt = match req.kind {
        MeasurementKind::DriverNaked => format!(
            "Side {side_str}, pos {}: wire {} directly to amp (no crossover network); disconnect other drivers.",
            req.position,
            req.active_ways.join(", ")
        ),
        MeasurementKind::NakedProbe => {
            let r_str = req
                .probe
                .as_ref()
                .map(|p| p.r.as_str())
                .unwrap_or("probe R");
            format!(
                "Side {side_str}, pos {}: wire {} directly to amp through series probe resistor {r_str}; disconnect other drivers.",
                req.position,
                req.active_ways.join(", ")
            )
        }
        MeasurementKind::DriverSolo => {
            let w = req
                .active_ways
                .first()
                .map(String::as_str)
                .unwrap_or("driver");
            let pol = state
                .and_then(|s| s.ways.get(w))
                .map(|ws| ws.polarity)
                .unwrap_or(Polarity::Normal);
            format!(
                "Side {side_str}, pos {}: disconnect other ways; connect {w} through state {} (polarity {:?}).",
                req.position,
                req.state.as_deref().unwrap_or("-"),
                pol
            )
        }
        MeasurementKind::NullReverse => {
            let eff = compute_effective_polarity(state, req);
            let flipped: Vec<String> = req
                .active_ways
                .iter()
                .filter_map(|w| {
                    let base = state
                        .and_then(|s| s.ways.get(w))
                        .map(|ws| ws.polarity)
                        .unwrap_or(Polarity::Normal);
                    let eff_p = eff.get(w).copied().unwrap_or(base);
                    if eff_p != base {
                        Some(format!("{w}: soldered {base:?} -> wire {eff_p:?} (flip)"))
                    } else {
                        None
                    }
                })
                .collect();
            let desc = if flipped.is_empty() {
                req.polarity_override
                    .iter()
                    .map(|(w, p)| format!("{w} -> {p:?}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                flipped.join(", ")
            };
            format!(
                "Side {side_str}, pos {}: reverse-polarity null test for {} ({}): {}.",
                req.position,
                req.crossover.as_deref().unwrap_or("crossover"),
                req.active_ways.join("+"),
                desc
            )
        }
        _ => format!(
            "Side {side_str}, pos {}: connect {} through state {} with polarities as soldered.",
            req.position,
            req.active_ways.join(", "),
            req.state.as_deref().unwrap_or("-")
        ),
    };
    if req.xo_detail_sweep {
        let eff_start = if is_tw {
            req.start_hz.max(TWEETER_MIN_SWEEP_HZ)
        } else {
            req.start_hz
        };
        let preview_end = req.end_hz.min(0.45 * 48_000.0);
        if let Some((xo_lo, xo_hi)) = compute_xo_detail_band_for_ways(
            project,
            &req.active_ways,
            eff_start,
            preview_end,
            eff_dur,
            eff_detail_dur,
        ) {
            prompt.push_str(&format!(
                " Two-pass capture: Pass 1 broadband ({:.0}-{:.0} Hz, {:.1}s) + Pass 2 detailed XO sweep ({:.0}-{:.0} Hz, {:.1}s).",
                eff_start, preview_end, eff_dur, xo_lo, xo_hi, eff_detail_dur
            ));
        }
    }
    (prompt, safety)
}

/// Live Windows WASAPI Exclusive + UMIK capture entrypoint.
/// Validates the request and D11 safety guards BEFORE checking `confirm_playback` and BEFORE
/// opening any live audio hardware (F-9, E-1, E-2, E-3, E-7).
pub fn capture_xo_measurement_live(
    store: &XoProjectStore,
    req: &XoCaptureRequest,
    dac_filter: Option<&str>,
    mic_filter: Option<&str>,
    mic_cal: Option<&MicCalibration>,
    actor: AuthorKind,
) -> Result<StoreMutation<XoCaptureResult>, String> {
    let project = store.load_project()?;
    let state = match &req.state {
        Some(sid) => Some(store.load_state(sid)?),
        None => None,
    };
    let check = validate_capture_request_with_store(Some(store), &project, state.as_ref(), req)?;
    if !req.confirm_playback {
        let (prompt, prompt_safety) = build_capture_wiring_prompt(&project, state.as_ref(), req);
        let safety = check.safety_note.or(prompt_safety);
        return Err(format!(
            "Refusing to emit live audio without confirm_playback=true. Bench setup: {prompt}{}",
            safety.map(|s| format!(" [{s}]")).unwrap_or_default()
        ));
    }
    let mut transceiver = WasapiHardwareTransceiver::open(dac_filter, mic_filter, 48_000)?;
    let render_rate = transceiver.render_rate_hz();
    let stop_flag = AtomicBool::new(false);
    capture_xo_measurement(
        store,
        req,
        &mut transceiver,
        render_rate,
        mic_cal,
        &stop_flag,
        actor,
    )
}

/// Core hardware-abstracted capture engine used by both live WASAPI hardware and
/// `SimulatedRoomTransceiver` tests.
pub fn capture_xo_measurement<T: AcousticTransceiver>(
    store: &XoProjectStore,
    req: &XoCaptureRequest,
    transceiver: &mut T,
    render_rate_hz: u32,
    mic_cal: Option<&MicCalibration>,
    stop_flag: &AtomicBool,
    actor: AuthorKind,
) -> Result<StoreMutation<XoCaptureResult>, String> {
    let project = store.load_project()?;
    let state = match &req.state {
        Some(sid) => Some(store.load_state(sid)?),
        None => None,
    };

    // 1. Validate request semantics & D11 safety caps BEFORE confirm gate or audio generation.
    let safety = validate_capture_request_with_store(Some(store), &project, state.as_ref(), req)?;
    if !req.confirm_playback {
        let (prompt, _) = build_capture_wiring_prompt(&project, state.as_ref(), req);
        return Err(format!(
            "confirm_playback=true is required to run crossover capture (setup: {prompt})"
        ));
    }

    let mut warnings = Vec::new();
    let effective_start_hz = safety.effective_start_hz;
    let tweeter_floor_clamped = safety.tweeter_floor_clamped;
    if tweeter_floor_clamped {
        warnings.push(format!(
            "D11 HARD FLOOR: clamped tweeter sweep start from {:.1} Hz to {:.1} Hz (no override).",
            req.start_hz, TWEETER_MIN_SWEEP_HZ
        ));
    }

    let (wiring_prompt, prompt_safety) = build_capture_wiring_prompt(&project, state.as_ref(), req);
    if let Some(s) = safety.safety_note.or(prompt_safety) {
        warnings.push(s);
    }

    let capture_rate_hz = transceiver.capture_rate_hz();
    let effective_end_hz = req.end_hz.min(0.45 * f64::from(capture_rate_hz));
    let effective_duration_s = safety.effective_duration_s;
    if effective_duration_s < req.duration_s {
        warnings.push(format!(
            "D11 THERMAL DWELL CAP: clamped Pass 1 duration_s from {:.1}s to {:.1}s (active tweeter present).",
            req.duration_s, effective_duration_s
        ));
    }
    let sweep_cfg = SweepConfig {
        sample_rate_hz: capture_rate_hz,
        start_hz: effective_start_hz,
        end_hz: effective_end_hz,
        duration_s: effective_duration_s,
        level_dbfs: req.level_dbfs,
    };
    let meas_side = req.excitation_channel.unwrap_or(req.side);
    let meas_chan = match meas_side {
        Side::Left => ExcitationChannel::Left,
        Side::Right => ExcitationChannel::Right,
    };

    // Pass 1: full broadband capture & deconvolution.
    let started_utc = now_utc_iso8601();
    let pass1 = run_single_capture_pass(
        sweep_cfg,
        req.playback_gain_db,
        req.acoustic_timing_ref,
        meas_chan,
        transceiver,
        render_rate_hz,
        stop_flag,
        "pass1(broadband)",
    )?;
    let mut ir = pass1.ir;
    let deconv_snr_db = pass1.snr_db;
    let broadband_thd_pct = pass1.broadband_thd_percent;
    let timing_basis = pass1.timing_basis;
    let acoustic_ref_channel = pass1.acoustic_ref_channel;
    let estimated_clock_drift_ppm = pass1.estimated_clock_drift_ppm;
    let mut capture_log = pass1.log;
    let mut total_clipped = pass1.clipped_samples;

    // Pass 2 (optional, default on): detailed crossover-region sweep for maximum accuracy & SNR.
    // E2-5: Pass 2 failure or severe mismatch preserves Pass 1 IR cleanly rather than discarding it.
    // E2-8: Tweeter-only detail pass duration is capped at MAX_TWEETER_DETAIL_DURATION_S (8 s).
    // E3-4 / E3-5: Tight gated 1/6-oct median-offset gate (<= 0.5 dB or 3*rep_sigma) + explicit
    // `xo_detail_status` (`spliced` | `rejected: ...` | `failed: ...`) and `align_shift_samples`.
    #[derive(Default)]
    struct XoDetailCaptureRecord {
        status: Option<String>,
        start_hz: Option<f64>,
        end_hz: Option<f64>,
        duration_s: Option<f64>,
        snr_db: Option<f64>,
        agreement_rms_db: Option<f64>,
        median_offset_db: Option<f64>,
        align_shift_samples: Option<f64>,
        recording_file: Option<String>,
        recording_sha256: Option<String>,
    }
    let mut xo_detail_rec = XoDetailCaptureRecord::default();
    let eff_detail_dur = safety.effective_xo_detail_duration_s;
    if req.xo_detail_sweep && eff_detail_dur < req.xo_detail_duration_s {
        warnings.push(format!(
            "D11 THERMAL DWELL CAP: clamped Pass 2 xo_detail_duration_s from {:.1}s to {:.1}s (active tweeter present).",
            req.xo_detail_duration_s, eff_detail_dur
        ));
    }
    let rep_sigma_db = project
        .measurement
        .repeatability
        .get(&req.side)
        .and_then(|m| m.get(&req.position))
        .and_then(|r| r.static_sigma_db)
        .filter(|s| s.is_finite() && *s > 0.0);
    let max_offset_db = rep_sigma_db
        .map(|s| (3.0 * s).clamp(0.5, 1.0))
        .unwrap_or(0.5);
    let max_rms_db = rep_sigma_db
        .map(|s| (5.0 * s).clamp(1.2, 2.0))
        .unwrap_or(1.5);
    if req.xo_detail_sweep
        && let Some((xo_lo, xo_hi)) = compute_xo_detail_band_for_ways(
            &project,
            &req.active_ways,
            effective_start_hz,
            effective_end_hz,
            effective_duration_s,
            eff_detail_dur,
        )
    {
        xo_detail_rec.start_hz = Some(xo_lo);
        xo_detail_rec.end_hz = Some(xo_hi);
        xo_detail_rec.duration_s = Some(eff_detail_dur);
        let xo_cfg = SweepConfig {
            sample_rate_hz: capture_rate_hz,
            start_hz: xo_lo,
            end_hz: xo_hi,
            duration_s: eff_detail_dur,
            level_dbfs: req.level_dbfs,
        };
        match run_single_capture_pass(
            xo_cfg,
            req.playback_gain_db,
            req.acoustic_timing_ref,
            meas_chan,
            transceiver,
            render_rate_hz,
            stop_flag,
            "pass2(xo-detail)",
        ) {
            Ok(pass2) => {
                total_clipped += pass2.clipped_samples;
                capture_log.extend(pass2.log);

                let xo_rec_wav = encode_mono_f32_wav_bytes(capture_rate_hz, &pass2.raw_samples)?;
                let (xo_rec_sha, xo_rec_rel, mut lfs_wxo) =
                    store.store_raw_bytes(&xo_rec_wav, "wav")?;
                warnings.append(&mut lfs_wxo);
                xo_detail_rec.snr_db = Some(pass2.snr_db);
                xo_detail_rec.recording_file = Some(xo_rec_rel);
                xo_detail_rec.recording_sha256 = Some(xo_rec_sha);

                let locked_timing = timing_basis == TimingBasis::Acoustic;
                match splice_xo_detail_ir(
                    &ir,
                    &pass2.ir,
                    capture_rate_hz,
                    xo_lo,
                    xo_hi,
                    locked_timing,
                ) {
                    Ok(splice) => {
                        let agreement_rms_db = splice.agreement_rms_db;
                        let median_offset_db = splice.median_offset_db;
                        let align_shift_samples = splice.align_shift_samples;
                        xo_detail_rec.agreement_rms_db =
                            Some((agreement_rms_db * 100.0).round() / 100.0);
                        xo_detail_rec.median_offset_db =
                            Some((median_offset_db * 100.0).round() / 100.0);
                        xo_detail_rec.align_shift_samples =
                            Some((align_shift_samples * 1000.0).round() / 1000.0);

                        let snr_too_low = pass2.snr_db + 3.0 < deconv_snr_db;
                        let offset_too_high = median_offset_db.abs() > max_offset_db;
                        let mismatch_too_high = agreement_rms_db > max_rms_db;
                        if snr_too_low || offset_too_high || mismatch_too_high {
                            let reason = if offset_too_high {
                                format!(
                                    "pass1-vs-pass2 median offset {median_offset_db:+.2} dB exceeds +/-{max_offset_db:.2} dB"
                                )
                            } else if mismatch_too_high {
                                format!(
                                    "pass1-vs-pass2 smoothed mismatch {agreement_rms_db:.2} dB > {max_rms_db:.2} dB"
                                )
                            } else {
                                format!(
                                    "pass2 SNR {:.1} dB < pass1 SNR {:.1} dB - 3 dB",
                                    pass2.snr_db, deconv_snr_db
                                )
                            };
                            xo_detail_rec.status = Some(format!("rejected: {reason}"));
                            capture_log.push(format!(
                                "xo-detail rejected ({reason}); keeping clean pass1 broadband IR"
                            ));
                            warnings.push(format!(
                                "Pass 2 (xo-detail {xo_lo:.0}-{xo_hi:.0} Hz) rejected ({reason}); kept clean Pass 1 broadband IR."
                            ));
                        } else {
                            ir = splice.composite;
                            xo_detail_rec.status = Some("spliced".to_string());
                            capture_log.push(format!(
                                "xo-detail splice [{xo_lo:.0}-{xo_hi:.0} Hz, {:.1}s, {}]: pass2 snr={:.1} dB, offset={:+.2} dB, smoothed_rms={:.2} dB, align_shift={:+.3} samples",
                                eff_detail_dur,
                                if locked_timing { "coherent" } else { "mag-only-nonlocked" },
                                pass2.snr_db,
                                median_offset_db,
                                agreement_rms_db,
                                align_shift_samples
                            ));
                            if agreement_rms_db > 0.75 || median_offset_db.abs() > 0.3 {
                                warnings.push(format!(
                                    "Pass 1 (broadband) and Pass 2 (xo-detail {xo_lo:.0}-{xo_hi:.0} Hz) differed by {agreement_rms_db:.2} dB RMS (median {median_offset_db:+.2} dB); check bench stability or background noise"
                                ));
                            }
                        }
                    }
                    Err(e) => {
                        xo_detail_rec.status = Some(format!("failed: {e}"));
                        capture_log.push(format!(
                            "xo-detail splice failed ({e}); keeping clean pass1 broadband IR"
                        ));
                        warnings.push(format!(
                            "Pass 2 (xo-detail) splice failed ({e}); kept clean Pass 1 broadband IR."
                        ));
                    }
                }
            }
            Err(e) => {
                xo_detail_rec.status = Some(format!("failed: {e}"));
                capture_log.push(format!(
                    "pass2(xo-detail) failed ({e}); keeping clean pass1 broadband IR"
                ));
                warnings.push(format!(
                    "Pass 2 (xo-detail {xo_lo:.0}-{xo_hi:.0} Hz) failed ({e}); kept clean Pass 1 broadband IR."
                ));
            }
        }
    }
    let finished_utc = now_utc_iso8601();

    // Apply optional microphone calibration in the IR domain (zero double-cal).
    let cal_applied = if let Some(cal) = mic_cal {
        ir = cal.apply_to_ir(&ir, capture_rate_hz)?;
        true
    } else {
        false
    };

    // 5. Store full mic recording + deconvolved IR WAV in content-addressed raw/ (D5).
    let raw_rec_wav = encode_mono_f32_wav_bytes(capture_rate_hz, &pass1.raw_samples)?;
    let (raw_rec_sha, raw_rec_rel, mut lfs_w1) = store.store_raw_bytes(&raw_rec_wav, "wav")?;
    warnings.append(&mut lfs_w1);

    let ir_wav = encode_mono_f32_wav_bytes(capture_rate_hz, &ir)?;
    let (ir_sha, ir_rel, mut lfs_w2) = store.store_raw_bytes(&ir_wav, "wav")?;
    warnings.append(&mut lfs_w2);

    // 6. Allocate measurement ID, write meta.yaml & capture.yaml under lock.
    let (dac_raw, mic_raw) = transceiver.device_names();
    let dac_clean = sanitize_device_name(&dac_raw);
    let mic_clean = sanitize_device_name(&mic_raw);

    let effective_polarity = compute_effective_polarity(state.as_ref(), req);
    let lock = ProjectLock::acquire(store.root())?;
    let meas_id = store.allocate_id_unlocked("measurements", 'M', 4)?;
    let meas_dir = store.root().join("measurements").join(&meas_id);
    std::fs::create_dir_all(&meas_dir)
        .map_err(|e| format!("create measurement dir '{}': {e}", meas_dir.display()))?;

    let meta = XoMeasurementMeta {
        schema: XO_MEASUREMENT_SCHEMA.to_string(),
        id: meas_id.clone(),
        side: req.side,
        state: req.state.clone(),
        session: req.session.clone(),
        taken: finished_utc.clone(),
        kind: req.kind,
        active_ways: req.active_ways.clone(),
        inactive_handling: req.inactive_handling,
        polarity_override: req.polarity_override.clone(),
        effective_polarity,
        crossover: req.crossover.clone(),
        position: req.position.clone(),
        angle: req.angle,
        drive: Some(DriveSpec {
            vrms: None,
            sweep_dbfs: Some(req.level_dbfs),
        }),
        timing: TimingMeta {
            reference: timing_basis,
            ref_speaker: acoustic_ref_channel.clone(),
        },
        gating: Some(GatingMeta { window_ms: 4.5 }),
        sweep: Some(SweepMeta {
            start_hz: Some(sweep_cfg.start_hz),
            end_hz: Some(sweep_cfg.end_hz),
            length_s: Some(sweep_cfg.duration_s),
        }),
        mounting: req.mounting,
        probe: req.probe.clone(),
        fir: req.fir.clone(),
        source: SourceMeta {
            file: ir_rel,
            sha256: ir_sha,
            format: "wav".to_string(),
            rew_index: None,
            original_name: format!("{meas_id}_{:?}.wav", req.kind),
        },
        mic: Some(MicMeta {
            cal: mic_cal.map(|c| c.source_name.clone()).unwrap_or_else(|| {
                if cal_applied {
                    "applied".to_string()
                } else {
                    "uncalibrated".to_string()
                }
            }),
            cal_sha256: mic_cal.map(|c| {
                let mut buf = Vec::with_capacity(c.freqs_hz.len() * 16 + c.source_name.len());
                buf.extend_from_slice(c.source_name.as_bytes());
                for (&f, &db) in c.freqs_hz.iter().zip(c.gain_db.iter()) {
                    buf.extend_from_slice(&f.to_le_bytes());
                    buf.extend_from_slice(&db.to_le_bytes());
                }
                crate::xover::provenance::sha256_bytes(&buf)
            }),
            angle_deg: req.mic_angle_deg,
        }),
        conditions: req.conditions.clone(),
        repeat_of: req.repeat_of.clone(),
        warnings: warnings.clone(),
    };

    let capture_meta = XoCaptureMeta {
        schema: XO_CAPTURE_SCHEMA.to_string(),
        measurement_id: meas_id.clone(),
        started_utc,
        finished_utc,
        dac_device: dac_clean,
        mic_device: mic_clean,
        playback_rate_hz: render_rate_hz,
        capture_rate_hz,
        sweep_start_hz: sweep_cfg.start_hz,
        sweep_end_hz: sweep_cfg.end_hz,
        sweep_duration_s: sweep_cfg.duration_s,
        sweep_level_dbfs: sweep_cfg.level_dbfs,
        playback_gain_db: req.playback_gain_db,
        tweeter_floor_clamped,
        clipped_samples: total_clipped,
        snr_db: deconv_snr_db,
        estimated_clock_drift_ppm,
        full_recording_file: Some(raw_rec_rel.clone()),
        full_recording_sha256: Some(raw_rec_sha),
        xo_detail_status: xo_detail_rec.status,
        xo_detail_start_hz: xo_detail_rec.start_hz,
        xo_detail_end_hz: xo_detail_rec.end_hz,
        xo_detail_duration_s: xo_detail_rec.duration_s,
        xo_detail_snr_db: xo_detail_rec.snr_db,
        xo_detail_agreement_rms_db: xo_detail_rec.agreement_rms_db,
        xo_detail_median_offset_db: xo_detail_rec.median_offset_db,
        xo_detail_align_shift_samples: xo_detail_rec.align_shift_samples,
        xo_detail_recording_file: xo_detail_rec.recording_file.clone(),
        xo_detail_recording_sha256: xo_detail_rec.recording_sha256,
        acoustic_ref_channel,
        log: capture_log,
    };

    let meta_yaml =
        serde_yaml::to_string(&meta).map_err(|e| format!("serialize meta.yaml: {e}"))?;
    atomic_write_str(&meas_dir.join("meta.yaml"), &meta_yaml)?;

    let cap_yaml =
        serde_yaml::to_string(&capture_meta).map_err(|e| format!("serialize capture.yaml: {e}"))?;
    atomic_write_str(&meas_dir.join("capture.yaml"), &cap_yaml)?;

    store.append_journal_unlocked(&JournalEvent::new(
        "measurement_captured",
        actor,
        Some(req.side),
        Some(meas_id.clone()),
        format!(
            "captured {meas_id} ({}, {:?}, ways={}, pos={}, timing={:?}, start={:.0}Hz)",
            req.side.as_str(),
            req.kind,
            req.active_ways.join("+"),
            req.position,
            timing_basis,
            sweep_cfg.start_hz
        ),
    ))?;
    drop(lock);

    // 7. Compute digest & reconcile problems immediately.
    //    For `null_reverse` captures, also auto-run `evaluate_null_test` so an authoritative
    //    normalized null depth (paired sum or band-edge fallback) and its ledger problems are
    //    recorded immediately (C3-6, G3-8, D3-2).
    let dig_run = compute_and_store_digest(store, &meas_id, false, actor)?;
    if req.kind == MeasurementKind::NullReverse {
        let _ = crate::xover::null_test::evaluate_null_test(store, &meas_id, None, actor);
    }
    let bands = derive_band_plan(&project);
    let latest_dig =
        crate::xover::digest::load_digest(store, &meas_id).unwrap_or(dig_run.digest.clone());
    let _ = reconcile_problems_for_digest(store, &latest_dig, &project, &bands, actor);

    let meas_rel = format!("measurements/{meas_id}");
    let mut commit_paths: Vec<String> = vec![
        meas_rel,
        meta.source.file.clone(),
        raw_rec_rel,
        "ids.yaml".to_string(),
        "problems.yaml".to_string(),
        "journal.yaml".to_string(),
    ];
    if let Some(ref p2f) = capture_meta.xo_detail_recording_file {
        commit_paths.push(p2f.clone());
    }
    if req.repeat_of.is_some() {
        commit_paths.push("project.yaml".to_string());
    }
    let commit_refs: Vec<&str> = commit_paths.iter().map(String::as_str).collect();
    let commit = auto_commit_project_paths(
        store.root(),
        store.slug(),
        &format!("capture {meas_id} ({}, {:?})", req.side.as_str(), req.kind),
        actor,
        &commit_refs,
    );
    if let Some(w) = &commit.warning {
        warnings.push(w.clone());
    }

    Ok(StoreMutation {
        value: XoCaptureResult {
            measurement: meta,
            capture: capture_meta,
            ref_level_db: dig_run.digest.facts.ref_level_db,
            gate_valid_above_hz: dig_run.digest.quality.gate_valid_above_hz,
            broadband_thd_percent: broadband_thd_pct,
            wiring_prompt,
        },
        commit,
        warnings,
    })
}

fn request_includes_tweeter(
    req: &XoCaptureRequest,
    project: &XoProject,
    state: Option<&XoState>,
) -> bool {
    req.active_ways
        .iter()
        .any(|w| is_tweeter_way_in_state(project, state, w))
}

fn is_request_tweeter_clamped(
    req: &XoCaptureRequest,
    project: &XoProject,
    state: Option<&XoState>,
) -> bool {
    if req.active_ways.is_empty() {
        return false;
    }
    let has_tweeter = req
        .active_ways
        .iter()
        .any(|w| is_tweeter_way_in_state(project, state, w));
    if !has_tweeter {
        return false;
    }
    let has_non_tweeter = req
        .active_ways
        .iter()
        .any(|w| !is_tweeter_way_in_state(project, state, w));
    // Any sweep driving a tweeter without a lower way (or any networkless sweep including a tweeter)
    // is unconditionally subject to the D11 800 Hz hard floor (B-2, E-1, E-3, E3-3).
    !has_non_tweeter || req.kind.is_networkless()
}

/// Verify that `tweeter_way` in `state` has an active electrical high-pass network providing:
/// - at least `TWEETER_HP_MIN_ATTEN_DB` (12 dB) attenuation for `20..=400 Hz`, AND
/// - at least `TWEETER_HP_MID_MIN_ATTEN_DB` (6 dB) attenuation everywhere in `400..800 Hz`
///   (catching marginal 1st-order HPs that resonate near tweeter `fs`, E-2, E2-4).
///
/// Uses fitted `zest` impedance when available, else role-aware tweeter defaults (`fs = 850 Hz`).
fn check_tweeter_hp_protection(
    store: Option<&XoProjectStore>,
    project: &XoProject,
    state: &XoState,
    tweeter_way: &str,
    side: Side,
) -> Result<f64, String> {
    let way_spec = state.ways.get(tweeter_way).ok_or_else(|| {
        format!(
            "D11 SAFETY REFUSAL: tweeter way '{tweeter_way}' is missing from state '{}'",
            state.id
        )
    })?;
    if way_spec.network.is_empty() {
        return Err(format!(
            "D11 SAFETY REFUSAL: tweeter way '{tweeter_way}' in state '{}' has an empty network (no high-pass filter); refusing to sweep below {TWEETER_MIN_SWEEP_HZ:.0} Hz into an unprotected tweeter (add a high-pass filter or set start_hz >= {TWEETER_MIN_SWEEP_HZ:.0} Hz)",
            state.id
        ));
    }
    let expanded = expand_way(tweeter_way, way_spec).map_err(|e| {
        format!(
            "D11 SAFETY REFUSAL: could not expand tweeter network '{tweeter_way}' in state '{}': {e}",
            state.id
        )
    })?;
    // E3-3: look up fitted impedance & datasheet using the state-mapped driver first,
    // falling back to `tweeter_way` only when identical/missing.
    let drv_key = way_spec.driver.as_str();
    let drv_model = store
        .and_then(|s| {
            load_impedance_estimate(s, side, drv_key)
                .ok()
                .flatten()
                .or_else(|| load_impedance_estimate(s, side, tweeter_way).ok().flatten())
        })
        .map(|z| z.model)
        .or_else(|| {
            project
                .drivers
                .get(drv_key)
                .or_else(|| project.drivers.get(tweeter_way))
                .map(|d| DriverImpedanceModel::from_driver_spec_with_role(d, side, true))
        });

    let eval_mag = |f_hz: f64| -> Result<f64, String> {
        let z_load = drv_model
            .as_ref()
            .map(|m| m.eval(f_hz))
            .unwrap_or_else(|| Complex64::new(8.0, 0.0));
        let (t, _) = eval_expanded_way_at_freq(&expanded, f_hz, z_load).map_err(|e| {
            format!(
                "D11 SAFETY REFUSAL: tweeter network '{tweeter_way}' simulation failed at {f_hz:.0} Hz: {e}"
            )
        })?;
        Ok(t.norm())
    };

    let mut pb_vals = Vec::with_capacity(7);
    for f in [
        2_000.0, 2_800.0, 4_000.0, 5_600.0, 6_000.0, 8_000.0, 10_000.0,
    ] {
        pb_vals.push(eval_mag(f)?);
    }
    pb_vals.sort_by(|a, b| a.total_cmp(b));
    let pb_ref = pb_vals[pb_vals.len() / 2];
    // Disconnected / open-circuited tweeter (e.g. OpenSeries): silent, cannot be damaged.
    if pb_ref < 1e-4 {
        return Ok(f64::INFINITY);
    }

    // Dense 32-point log grid from 20 Hz to 790 Hz (E2-4)
    let mut worst_low_atten = f64::INFINITY;
    let mut worst_low_hz = 400.0;
    let mut worst_mid_atten = f64::INFINITY;
    let mut worst_mid_hz = 650.0;
    let steps = 32usize;
    let f_min = 20.0_f64;
    let f_max = 790.0_f64;
    for i in 0..=steps {
        let frac = i as f64 / steps as f64;
        let f_hz = f_min * (f_max / f_min).powf(frac);
        let mag = eval_mag(f_hz)?;
        let atten_db = 20.0 * (pb_ref / mag.max(1e-12)).log10();
        if f_hz <= 400.0 {
            if atten_db < worst_low_atten {
                worst_low_atten = atten_db;
                worst_low_hz = f_hz;
            }
        } else if atten_db < worst_mid_atten {
            worst_mid_atten = atten_db;
            worst_mid_hz = f_hz;
        }
    }

    if worst_low_atten < TWEETER_HP_MIN_ATTEN_DB {
        return Err(format!(
            "D11 SAFETY REFUSAL: tweeter way '{tweeter_way}' in state '{}' has insufficient high-pass protection ({worst_low_atten:.1} dB attenuation at {worst_low_hz:.0} Hz vs passband; >= {TWEETER_HP_MIN_ATTEN_DB:.1} dB required for <= 400 Hz) — check for empty or shorted/bypassed high-pass caps, or set start_hz >= {TWEETER_MIN_SWEEP_HZ:.0} Hz",
            state.id
        ));
    }
    if worst_mid_atten < TWEETER_HP_MID_MIN_ATTEN_DB {
        return Err(format!(
            "D11 SAFETY REFUSAL: tweeter way '{tweeter_way}' in state '{}' has insufficient high-pass protection near fs ({worst_mid_atten:.1} dB attenuation at {worst_mid_hz:.0} Hz vs passband; >= {TWEETER_HP_MID_MIN_ATTEN_DB:.1} dB required below {TWEETER_MIN_SWEEP_HZ:.0} Hz) — use a steeper/higher high-pass filter, or set start_hz >= {TWEETER_MIN_SWEEP_HZ:.0} Hz",
            state.id
        ));
    }
    Ok(worst_low_atten.min(worst_mid_atten))
}

/// Validate a crossover capture request (geometry, arity, state, level cap, sweep bounds, and D11
/// tweeter protection). Must be called BEFORE `confirm_playback`, BEFORE `plan_only` returns,
/// and BEFORE opening audio hardware (E-1, E-2, E-3, E-7, E-36, B-2, F-4, F-9, E2-4, E2-10, F2-6).
pub fn validate_capture_request(
    project: &XoProject,
    state: Option<&XoState>,
    req: &XoCaptureRequest,
) -> Result<XoCaptureSafetyCheck, String> {
    validate_capture_request_with_store(None, project, state, req)
}

/// Store-aware capture validation that also verifies `repeat_of`/`fir` existence and loads fitted
/// tweeter impedance estimates for D11 HP verification (E2-4, E2-10, F2-6).
pub fn validate_capture_request_with_store(
    store: Option<&XoProjectStore>,
    project: &XoProject,
    state: Option<&XoState>,
    req: &XoCaptureRequest,
) -> Result<XoCaptureSafetyCheck, String> {
    if !project.measurement.positions.contains_key(&req.position) {
        return Err(format!("unknown measurement position '{}'", req.position));
    }
    if req.active_ways.is_empty() {
        return Err("capture requires at least one active way".to_string());
    }
    let mut seen_ways = std::collections::BTreeSet::new();
    for w in &req.active_ways {
        if !project.speaker.ways.contains(w) {
            return Err(format!("unknown way '{w}' in active_ways"));
        }
        if !seen_ways.insert(w.as_str()) {
            return Err(format!("duplicate way '{w}' in active_ways"));
        }
    }

    // Enforce kind <-> active_ways arity (E-1: rejects multi-way driver_naked / naked_probe!).
    match req.kind {
        MeasurementKind::DriverNaked
        | MeasurementKind::NakedProbe
        | MeasurementKind::DriverSolo
        | MeasurementKind::Nearfield
        | MeasurementKind::Port => {
            if req.active_ways.len() != 1 {
                return Err(format!(
                    "measurement kind {:?} requires exactly 1 active way, got {:?}",
                    req.kind, req.active_ways
                ));
            }
        }
        MeasurementKind::PairSum | MeasurementKind::NullReverse => {
            if req.active_ways.len() != 2 {
                return Err(format!(
                    "measurement kind {:?} requires exactly 2 active ways, got {:?}",
                    req.kind, req.active_ways
                ));
            }
            let xo_id = req.crossover.as_deref().ok_or_else(|| {
                format!("measurement kind {:?} requires 'crossover' ID", req.kind)
            })?;
            let xo = project
                .crossovers
                .iter()
                .find(|x| x.id == xo_id)
                .ok_or_else(|| format!("unknown crossover '{xo_id}'"))?;
            let matches_pair = req.active_ways.contains(&xo.between[0])
                && req.active_ways.contains(&xo.between[1]);
            if !matches_pair {
                return Err(format!(
                    "crossover '{xo_id}' is between {:?}, which does not match active_ways {:?}",
                    xo.between, req.active_ways
                ));
            }
        }
        MeasurementKind::Summed => {
            if req.active_ways.len() != project.speaker.ways.len() {
                return Err(format!(
                    "measurement kind 'summed' must include all {} project ways ({:?}), got {:?}",
                    project.speaker.ways.len(),
                    project.speaker.ways,
                    req.active_ways
                ));
            }
        }
        MeasurementKind::Impedance | MeasurementKind::Distortion | MeasurementKind::OffAxis => {}
    }

    // Hard server-enforced level cap (E-7 / F-4)
    if !req.max_level_dbfs.is_finite() || req.max_level_dbfs > HARD_MAX_XO_LEVEL_DBFS {
        return Err(format!(
            "max_level_dbfs ({:.1}) exceeds hardcoded safety ceiling ({HARD_MAX_XO_LEVEL_DBFS:.1} dBFS)",
            req.max_level_dbfs
        ));
    }
    let effective_cap = req.max_level_dbfs.min(HARD_MAX_XO_LEVEL_DBFS);
    if !req.level_dbfs.is_finite() || req.level_dbfs > effective_cap {
        return Err(format!(
            "sweep level_dbfs ({:.1}) exceeds max_level_dbfs cap ({effective_cap:.1} dBFS)",
            req.level_dbfs
        ));
    }
    if !req.playback_gain_db.is_finite() || req.playback_gain_db > 0.0 {
        return Err(format!(
            "playback_gain_db ({:.1}) must be <= 0.0 dB",
            req.playback_gain_db
        ));
    }

    // Sweep range, duration & reference ID validation BEFORE hardware open (E-36, E2-10, F2-6)
    if !req.start_hz.is_finite() || req.start_hz <= 0.0 {
        return Err(format!(
            "sweep start_hz ({}) must be finite and > 0 Hz",
            req.start_hz
        ));
    }
    if !req.end_hz.is_finite() || req.end_hz <= 0.0 || req.end_hz > 96_000.0 {
        return Err(format!(
            "sweep end_hz ({}) must be finite and in (0, 96000] Hz",
            req.end_hz
        ));
    }
    if !req.duration_s.is_finite() || !(0.1..=60.0).contains(&req.duration_s) {
        return Err(format!(
            "sweep duration_s ({}) must be finite and in [0.1, 60.0] s",
            req.duration_s
        ));
    }
    if req.xo_detail_sweep
        && (!req.xo_detail_duration_s.is_finite()
            || !(0.2..=60.0).contains(&req.xo_detail_duration_s))
    {
        return Err(format!(
            "xo_detail_duration_s ({}) must be finite and in [0.2, 60.0] s",
            req.xo_detail_duration_s
        ));
    }
    // Check per-pass AND combined two-pass hardware capture duration (E2-10, F2-6).
    validate_hardware_capture_duration(req.duration_s + 2.5, 1.5)?;
    if req.xo_detail_sweep {
        validate_hardware_capture_duration(req.xo_detail_duration_s + 2.5, 1.5)?;
        if req.duration_s + req.xo_detail_duration_s > 60.0 {
            return Err(format!(
                "combined two-pass sweep duration ({:.1} s = {:.1} s + {:.1} s) exceeds 60.0 s safety cap",
                req.duration_s + req.xo_detail_duration_s,
                req.duration_s,
                req.xo_detail_duration_s
            ));
        }
    }
    if let Some(ref rep) = req.repeat_of {
        validate_xo_id(rep)?;
        if let Some(st) = store
            && !st
                .root()
                .join("measurements")
                .join(rep)
                .join("meta.yaml")
                .exists()
        {
            return Err(format!("repeat_of measurement '{rep}' does not exist"));
        }
    }
    if let Some(ref fir) = req.fir {
        validate_xo_id(fir)?;
        if let Some(st) = store
            && !st.root().join("fir").join(fir).exists()
        {
            return Err(format!("fir '{fir}' does not exist in project"));
        }
    }

    if !req.kind.is_networkless() {
        let Some(st) = state else {
            return Err(format!(
                "measurement kind {:?} requires a 'state' ID",
                req.kind
            ));
        };
        if st.side != Some(req.side) {
            return Err(format!(
                "state '{}' belongs to side {:?}, not {:?}",
                st.id, st.side, req.side
            ));
        }
    } else if req.state.is_some() {
        return Err(format!(
            "measurement kind {:?} must not specify a 'state' ID",
            req.kind
        ));
    }

    if req.kind == MeasurementKind::NakedProbe && req.probe.is_none() {
        return Err("naked_probe capture requires 'probe' resistor specification".to_string());
    }
    if req.kind == MeasurementKind::NullReverse {
        if req.polarity_override.is_empty() {
            return Err("null_reverse capture requires 'polarity_override'".to_string());
        }
        let eff = compute_effective_polarity(state, req);
        let flipped = req
            .active_ways
            .iter()
            .filter(|w| {
                let base = state
                    .and_then(|s| s.ways.get(w.as_str()))
                    .map(|ws| ws.polarity)
                    .unwrap_or(Polarity::Normal);
                eff.get(w.as_str()).copied().unwrap_or(base) != base
            })
            .count();
        if flipped != 1 {
            return Err(format!(
                "null_reverse capture must flip exactly 1 active driver's polarity relative to state (got {flipped} flipped)"
            ));
        }
    }

    // D11 tweeter protection (B-2, E-1, E-2, E-3, E-36, E3-1, E3-2, E3-3)
    let active_tweeters: Vec<&str> = req
        .active_ways
        .iter()
        .filter(|w| is_tweeter_way_in_state(project, state, w))
        .map(String::as_str)
        .collect();
    let has_non_tweeter = req
        .active_ways
        .iter()
        .any(|w| !is_tweeter_way_in_state(project, state, w));

    let mut effective_start_hz = req.start_hz;
    let mut tweeter_floor_required = false;
    let mut tweeter_floor_clamped = false;
    let mut effective_duration_s = req.duration_s;
    let mut effective_xo_detail_duration_s = req.xo_detail_duration_s;
    let mut tweeter_duration_clamped = false;
    let mut safety_note = None;

    if !active_tweeters.is_empty() {
        if !has_non_tweeter || req.kind.is_networkless() {
            tweeter_floor_required = true;
            if req.end_hz <= TWEETER_MIN_SWEEP_HZ {
                return Err(format!(
                    "D11 HARD FLOOR: tweeter sweep requires end_hz ({:.1} Hz) > {TWEETER_MIN_SWEEP_HZ:.0} Hz",
                    req.end_hz
                ));
            }
            if effective_start_hz < TWEETER_MIN_SWEEP_HZ {
                effective_start_hz = TWEETER_MIN_SWEEP_HZ;
                tweeter_floor_clamped = true;
            }
            safety_note = Some(format!(
                "D11 HARD FLOOR: tweeter sweep starts at >= {TWEETER_MIN_SWEEP_HZ:.0} Hz (no override)."
            ));
        } else if let Some(st) = state {
            // Multi-way networked capture including a tweeter: verify tweeter HP protection (E-2, E2-4).
            for &tw in &active_tweeters {
                if let Err(err) = check_tweeter_hp_protection(store, project, st, tw, req.side) {
                    if req.start_hz < TWEETER_MIN_SWEEP_HZ {
                        return Err(err);
                    }
                    safety_note = Some(format!(
                        "D11 WARNING: tweeter way '{tw}' has no verified HP protection in state '{}'; permitted only because start_hz ({:.0} Hz) >= {TWEETER_MIN_SWEEP_HZ:.0} Hz.",
                        st.id, req.start_hz
                    ));
                }
            }
        }
        // LIVE-1 / LIVE-6: cap both Pass 1 and Pass 2 duration whenever any active way is a tweeter.
        if effective_duration_s > MAX_TWEETER_PASS_DURATION_S {
            effective_duration_s = MAX_TWEETER_PASS_DURATION_S;
            tweeter_duration_clamped = true;
        }
        if req.xo_detail_sweep && effective_xo_detail_duration_s > MAX_TWEETER_DETAIL_DURATION_S {
            effective_xo_detail_duration_s = MAX_TWEETER_DETAIL_DURATION_S;
            tweeter_duration_clamped = true;
        }
        if tweeter_duration_clamped {
            let dwell_note = format!(
                "D11 THERMAL DWELL CAP: active tweeter sweep duration capped at {MAX_TWEETER_PASS_DURATION_S:.1} s per pass."
            );
            safety_note = Some(match safety_note {
                Some(existing) => format!("{existing} {dwell_note}"),
                None => dwell_note,
            });
        }
    } else if req.kind.is_single_driver_acoustic() || req.kind.is_networkless() {
        // N1: Conservative LF sweep floor for single-driver acoustic / naked captures of midrange
        // drivers or high-fs drivers (> 250 Hz) so a dome/compression midrange isn't swept from 20 Hz.
        let mut mid_floor = 0.0_f64;
        for w in &req.active_ways {
            let drv = project.drivers.get(w.as_str());
            let is_mid_role =
                drv.and_then(|d| d.role) == Some(crate::xover::schema::WayRole::Midrange);
            let high_fs = drv
                .and_then(|d| d.datasheet.as_ref())
                .and_then(|ds| ds.fs_hz)
                .filter(|&fs| fs.is_finite() && fs > 250.0);
            if is_mid_role || high_fs.is_some() {
                let lower_xo_hz = project
                    .crossovers
                    .iter()
                    .filter(|c| c.between[1] == *w)
                    .map(|c| c.target_hz)
                    .fold(0.0_f64, f64::max);
                let role_floor = if is_mid_role {
                    150.0_f64.max(0.5 * lower_xo_hz)
                } else {
                    0.0
                };
                let fs_floor = high_fs.map_or(0.0, |fs| 150.0_f64.max(0.75 * fs));
                mid_floor = mid_floor.max(role_floor).max(fs_floor);
            }
        }
        if mid_floor > 0.0 && effective_start_hz < mid_floor {
            effective_start_hz = mid_floor;
            let mid_note = format!(
                "MIDRANGE LF FLOOR: single-driver capture clamped to >= {mid_floor:.0} Hz."
            );
            safety_note = Some(match safety_note {
                Some(existing) => format!("{existing} {mid_note}"),
                None => mid_note,
            });
        }
    }

    if req.end_hz <= effective_start_hz {
        return Err(format!(
            "sweep end_hz ({:.1} Hz) must be greater than effective start_hz ({:.1} Hz)",
            req.end_hz, effective_start_hz
        ));
    }

    Ok(XoCaptureSafetyCheck {
        tweeter_floor_required,
        effective_start_hz,
        tweeter_floor_clamped,
        effective_duration_s,
        effective_xo_detail_duration_s,
        tweeter_duration_clamped,
        safety_note,
    })
}

fn compute_effective_polarity(
    state: Option<&XoState>,
    req: &XoCaptureRequest,
) -> BTreeMap<String, Polarity> {
    let mut out = BTreeMap::new();
    for w in &req.active_ways {
        let base = state
            .and_then(|s| s.ways.get(w))
            .map(|ws| ws.polarity)
            .unwrap_or(Polarity::Normal);
        let ov = req
            .polarity_override
            .get(w)
            .copied()
            .unwrap_or(Polarity::Normal);
        out.insert(w.clone(), base.xor(ov));
    }
    out
}

/// Generate a wide-band high-frequency logarithmic acoustic timing reference chirp
/// (2 kHz -> 12 kHz, Hann tapered) safely above the D11 800 Hz tweeter floor (E-4).
fn generate_ref_chirp(sample_rate_hz: u32, len: usize, amp: f64) -> Vec<f64> {
    let fs = f64::from(sample_rate_hz);
    let f1 = 2_000.0_f64.min(0.18 * fs);
    let f2 = 12_000.0_f64.min(0.40 * fs);
    let dur = (len as f64) / fs;
    let k = (f2 / f1).ln() / dur;
    let mut out = vec![0.0_f64; len];
    for (n, dst) in out.iter_mut().enumerate() {
        let t = (n as f64) / fs;
        let phase = 2.0 * PI * f1 * ((k * t).exp() - 1.0) / k;
        let win = 0.5 * (1.0 - (2.0 * PI * (n as f64) / ((len - 1).max(1) as f64)).cos());
        *dst = amp * win * phase.sin();
    }
    out
}

/// Locate the exact sub-sample arrival of `chirp` inside `recorded` via FFT analytic-signal
/// (Hilbert envelope) matched filtering, log-envelope parabolic vertex interpolation, and
/// peak/median SNR validation (E-4, E-5, E-12).
///
/// Using the Hilbert envelope `|corr + j*H{corr}|` eliminates carrier-lobe half-cycle jumps
/// on fractional arrivals and arbitrary reference-speaker phase rotations.
fn detect_chirp_arrival_samples(recorded: &[f64], chirp: &[f64]) -> Result<(f64, f64), String> {
    if recorded.len() < chirp.len() {
        return Err("recording too short to contain acoustic timing reference chirp".to_string());
    }
    let rev_chirp: Vec<f64> = chirp.iter().rev().copied().collect();
    let out_len = recorded.len() + rev_chirp.len() - 1;
    let fft_len = out_len.next_power_of_two().max(64);
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let c2r = planner.plan_fft_inverse(fft_len);

    let mut buf_a = vec![0.0_f64; fft_len];
    let mut buf_b = vec![0.0_f64; fft_len];
    buf_a[..recorded.len()].copy_from_slice(recorded);
    buf_b[..rev_chirp.len()].copy_from_slice(&rev_chirp);

    let mut spec_a = r2c.make_output_vec();
    let mut spec_b = r2c.make_output_vec();
    r2c.process(&mut buf_a, &mut spec_a)
        .map_err(|e| format!("chirp FFT forward a failed: {e}"))?;
    r2c.process(&mut buf_b, &mut spec_b)
        .map_err(|e| format!("chirp FFT forward b failed: {e}"))?;

    let mut prod_re = vec![Complex64::new(0.0, 0.0); spec_a.len()];
    let mut prod_im = vec![Complex64::new(0.0, 0.0); spec_a.len()];
    let last_k = spec_a.len() - 1;
    for k in 0..spec_a.len() {
        let p = spec_a[k] * spec_b[k];
        prod_re[k] = p;
        // Discrete Hilbert transform: multiply positive frequencies (1..N/2) by -j
        if k > 0 && k < last_k {
            prod_im[k] = Complex64::new(p.im, -p.re);
        }
    }
    prod_re[0].im = 0.0;
    prod_re[last_k].im = 0.0;

    let mut corr_re = vec![0.0_f64; fft_len];
    let mut corr_im = vec![0.0_f64; fft_len];
    c2r.process(&mut prod_re, &mut corr_re)
        .map_err(|e| format!("chirp FFT inverse re failed: {e}"))?;
    c2r.process(&mut prod_im, &mut corr_im)
        .map_err(|e| format!("chirp FFT inverse im failed: {e}"))?;

    let inv_n = 1.0 / (fft_len as f64);
    let mut env = Vec::with_capacity(out_len);
    let mut best_idx = 0usize;
    let mut best_env = -1.0_f64;
    for i in 0..out_len {
        let e = (corr_re[i] * inv_n).hypot(corr_im[i] * inv_n);
        env.push(e);
        if e > best_env {
            best_env = e;
            best_idx = i;
        }
    }
    let chirp_energy: f64 = chirp.iter().map(|x| x * x).sum::<f64>().max(1e-18);
    let min_coupling = 1e-3 * chirp_energy;
    if !best_env.is_finite() || best_env < min_coupling {
        return Err(
            "acoustic timing reference chirp not detected — is the opposite reference speaker connected and audible?".to_string(),
        );
    }

    // E-5: peak-to-median envelope SNR check (>= 18 dB)
    let mut env_sorted: Vec<f64> = env
        .iter()
        .step_by((out_len / 512).max(1))
        .copied()
        .collect();
    env_sorted.sort_by(|a, b| a.total_cmp(b));
    let med = env_sorted.get(env_sorted.len() / 2).copied().unwrap_or(0.0);
    let snr_db = if med > 1e-18 {
        20.0 * (best_env / med).log10()
    } else {
        120.0
    };
    if snr_db < 18.0 {
        return Err(format!(
            "acoustic timing reference chirp not detected (envelope peak/median SNR={snr_db:.1} dB < 18 dB) — is the opposite reference speaker connected and audible?"
        ));
    }

    // Log-envelope 3-point parabolic vertex refinement (exact for Gaussian-like Hann chirp envelope)
    let mut frac = 0.0_f64;
    if best_idx > 0 && best_idx + 1 < env.len() {
        let y0 = env[best_idx - 1].max(1e-18).ln();
        let y1 = env[best_idx].max(1e-18).ln();
        let y2 = env[best_idx + 1].max(1e-18).ln();
        let denom = y0 - 2.0 * y1 + y2;
        if denom < -1e-12 {
            frac = (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5);
        }
    }
    // Matched filter peak occurs at `arrival_sample + (chirp.len() - 1)`.
    Ok((
        (best_idx as f64 + frac) - (chirp.len() as f64 - 1.0),
        snr_db,
    ))
}

/// Exact linear convolution via RealFFT.
fn linear_convolve_f64(a: &[f64], b: &[f64]) -> Result<Vec<f64>, String> {
    if a.is_empty() || b.is_empty() {
        return Ok(Vec::new());
    }
    let out_len = a.len() + b.len() - 1;
    let fft_len = out_len.next_power_of_two().max(64);
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let c2r = planner.plan_fft_inverse(fft_len);

    let mut buf_a = vec![0.0_f64; fft_len];
    let mut buf_b = vec![0.0_f64; fft_len];
    buf_a[..a.len()].copy_from_slice(a);
    buf_b[..b.len()].copy_from_slice(b);

    let mut spec_a = r2c.make_output_vec();
    let mut spec_b = r2c.make_output_vec();
    r2c.process(&mut buf_a, &mut spec_a)
        .map_err(|e| format!("FFT forward a failed: {e}"))?;
    r2c.process(&mut buf_b, &mut spec_b)
        .map_err(|e| format!("FFT forward b failed: {e}"))?;

    for (sa, sb) in spec_a.iter_mut().zip(spec_b.iter()) {
        *sa *= *sb;
    }
    spec_a[0].im = 0.0;
    if let Some(nyq) = spec_a.last_mut() {
        nyq.im = 0.0;
    }
    let mut out = vec![0.0_f64; fft_len];
    c2r.process(&mut spec_a, &mut out)
        .map_err(|e| format!("FFT inverse failed: {e}"))?;
    let inv_n = 1.0 / (fft_len as f64);
    out.truncate(out_len);
    for v in &mut out {
        *v *= inv_n;
    }
    Ok(out)
}

/// Apply an exact sub-sample time shift (`shift_samples`, positive delays right) via FFT.
fn fractional_shift_ir(ir: &[f64], shift_samples: f64) -> Result<Vec<f64>, String> {
    if shift_samples.abs() < 1e-9 || ir.is_empty() {
        return Ok(ir.to_vec());
    }
    let fft_len = (ir.len() * 2).next_power_of_two().max(64);
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let c2r = planner.plan_fft_inverse(fft_len);

    let mut buf = vec![0.0_f64; fft_len];
    buf[..ir.len()].copy_from_slice(ir);
    let mut spec = r2c.make_output_vec();
    r2c.process(&mut buf, &mut spec)
        .map_err(|e| format!("FFT shift forward failed: {e}"))?;
    let n_f = fft_len as f64;
    for (k, bin) in spec.iter_mut().enumerate() {
        let angle = -2.0 * PI * (k as f64) * shift_samples / n_f;
        *bin *= Complex64::from_polar(1.0, angle);
    }
    spec[0].im = 0.0;
    if let Some(nyq) = spec.last_mut() {
        nyq.im = 0.0;
    }
    let mut out = vec![0.0_f64; fft_len];
    c2r.process(&mut spec, &mut out)
        .map_err(|e| format!("FFT shift inverse failed: {e}"))?;
    let inv_n = 1.0 / n_f;
    out.truncate(ir.len());
    for v in &mut out {
        *v *= inv_n;
    }
    Ok(out)
}

/// High-accuracy 64-tap Blackman-Harris windowed sinc resampler (`ratio = out_rate / in_rate`,
/// E-6, E-9, E2-7): flat to < 0.02 dB at 20 kHz with > 75 dB alias suppression.
fn resample_windowed_sinc(input: &[f64], ratio: f64) -> Vec<f64> {
    if input.is_empty() || !ratio.is_finite() || ratio <= 0.0 || (ratio - 1.0).abs() < 1e-12 {
        return input.to_vec();
    }
    let out_len = ((input.len() as f64) * ratio).round().max(1.0) as usize;
    let half_taps = 32isize;
    let cutoff = ratio.min(1.0);
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = (i as f64) / ratio;
        let center = pos.floor() as isize;
        let mut acc = 0.0_f64;
        let mut w_sum = 0.0_f64;
        for k in (center - half_taps + 1)..=(center + half_taps) {
            if k < 0 || (k as usize) >= input.len() {
                continue;
            }
            let dx = pos - (k as f64);
            let x = dx * cutoff;
            let sinc = if x.abs() < 1e-12 {
                1.0
            } else {
                (PI * x).sin() / (PI * x)
            };
            // 4-term Blackman-Harris window over [-half_taps, +half_taps]
            let u = (dx / (half_taps as f64) + 1.0) * 0.5;
            if !(0.0..=1.0).contains(&u) {
                continue;
            }
            let win = 0.35875 - 0.48829 * (2.0 * PI * u).cos() + 0.14128 * (4.0 * PI * u).cos()
                - 0.01168 * (6.0 * PI * u).cos();
            let w = sinc * win;
            acc += input[k as usize] * w;
            w_sum += w;
        }
        out.push(if w_sum.abs() > 1e-12 {
            acc / w_sum
        } else {
            0.0
        });
    }
    out
}

/// Encode mono 32-bit IEEE float WAV bytes in memory (used for D5 raw recording & IR archival).
/// Validates non-zero rate, non-empty samples, finite `f32`-representable values, and `u32` RIFF bounds.
pub fn encode_mono_f32_wav_bytes(sample_rate_hz: u32, samples: &[f64]) -> Result<Vec<u8>, String> {
    if sample_rate_hz == 0 {
        return Err("mono f32 WAV encode sample_rate_hz must be > 0".to_string());
    }
    if samples.is_empty() {
        return Err("mono f32 WAV encode cannot write 0 frames".to_string());
    }
    let byte_rate = sample_rate_hz
        .checked_mul(4)
        .ok_or_else(|| "mono f32 WAV encode byte_rate overflow".to_string())?;
    let data_bytes_u64 = (samples.len() as u64)
        .checked_mul(4)
        .ok_or_else(|| "mono f32 WAV encode data_bytes overflow".to_string())?;
    let data_bytes = u32::try_from(data_bytes_u64)
        .map_err(|_| "mono f32 WAV encode data chunk exceeds 4 GiB RIFF limit".to_string())?;
    let riff_size = 36u64
        .checked_add(data_bytes_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| "mono f32 WAV encode RIFF size exceeds 4 GiB limit".to_string())?;
    let mut buf = Vec::with_capacity(44 + data_bytes as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&riff_size.to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
    buf.extend_from_slice(&1u16.to_le_bytes()); // mono
    buf.extend_from_slice(&sample_rate_hz.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&4u16.to_le_bytes());
    buf.extend_from_slice(&32u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());
    for (i, &s) in samples.iter().enumerate() {
        if !s.is_finite() {
            return Err(format!(
                "mono f32 WAV encode non-finite sample at index {i}"
            ));
        }
        let sf = s as f32;
        if !sf.is_finite() {
            return Err(format!(
                "mono f32 WAV encode sample at index {i} ({s:e}) overflows f32 range"
            ));
        }
        buf.extend_from_slice(&sf.to_le_bytes());
    }
    Ok(buf)
}

struct SinglePassCapture {
    ir: Vec<f64>,
    raw_samples: Vec<f64>,
    clipped_samples: usize,
    snr_db: f64,
    broadband_thd_percent: f64,
    timing_basis: TimingBasis,
    acoustic_ref_channel: Option<String>,
    estimated_clock_drift_ppm: Option<f64>,
    log: Vec<String>,
}

/// Compute the detailed crossover-region sweep band `[xo_lo, xo_hi]` from the project's
/// crossover targets, respecting `effective_start_hz` (including the D11 800 Hz tweeter floor).
pub fn compute_xo_detail_band(
    project: &XoProject,
    effective_start_hz: f64,
    effective_end_hz: f64,
    broadband_duration_s: f64,
    detail_duration_s: f64,
) -> Option<(f64, f64)> {
    compute_xo_detail_band_for_ways(
        project,
        &[],
        effective_start_hz,
        effective_end_hz,
        broadband_duration_s,
        detail_duration_s,
    )
}

/// Active-way-aware crossover detail band calculation (E2-6): scopes to crossovers touching
/// `active_ways` (when non-empty) and removes the 300 Hz hard floor so low 3-way crossovers
/// (e.g. 300–400 Hz) sit squarely inside the full-weight pass-2 interior.
pub fn compute_xo_detail_band_for_ways(
    project: &XoProject,
    active_ways: &[String],
    effective_start_hz: f64,
    effective_end_hz: f64,
    broadband_duration_s: f64,
    detail_duration_s: f64,
) -> Option<(f64, f64)> {
    if project.crossovers.is_empty() {
        return None;
    }
    let relevant: Vec<f64> = if active_ways.is_empty() {
        project.crossovers.iter().map(|c| c.target_hz).collect()
    } else {
        let matched: Vec<f64> = project
            .crossovers
            .iter()
            .filter(|c| active_ways.contains(&c.between[0]) || active_ways.contains(&c.between[1]))
            .map(|c| c.target_hz)
            .collect();
        if matched.is_empty() {
            project.crossovers.iter().map(|c| c.target_hz).collect()
        } else {
            matched
        }
    };
    let min_xo = relevant.iter().copied().fold(f64::INFINITY, f64::min);
    let max_xo = relevant.iter().copied().fold(0.0_f64, f64::max);
    if !min_xo.is_finite() || !max_xo.is_finite() || max_xo <= 0.0 {
        return None;
    }
    // Keep xo_lo <= min_xo / 4.0 (down to 60 Hz) so even low 3-way crossovers (e.g. 300-400 Hz)
    // sit well inside the full-weight interior above the 1.10..1.35 * xo_lo crossfade (E2-6).
    let xo_lo = (min_xo / 4.0).clamp(60.0, 1_000.0).max(effective_start_hz);
    let xo_hi = (max_xo * 4.0)
        .clamp(4_000.0, 18_000.0)
        .min(effective_end_hz);
    if xo_hi < xo_lo * 2.0 {
        return None;
    }
    let already_focused = xo_lo <= effective_start_hz * 1.15
        && xo_hi >= effective_end_hz * 0.90
        && detail_duration_s <= broadband_duration_s;
    if already_focused {
        return None;
    }
    Some((xo_lo.round(), xo_hi.round()))
}

#[allow(clippy::too_many_arguments)]
fn run_single_capture_pass<T: AcousticTransceiver>(
    sweep_cfg: SweepConfig,
    playback_gain_db: f64,
    acoustic_timing_ref: bool,
    meas_chan: ExcitationChannel,
    transceiver: &mut T,
    render_rate_hz: u32,
    stop_flag: &AtomicBool,
    label: &str,
) -> Result<SinglePassCapture, String> {
    let capture_rate_hz = sweep_cfg.sample_rate_hz;
    let sweep = generate_exponential_sweep(sweep_cfg)?;
    let gain = db_to_mag(playback_gain_db);
    let sweep_scaled: Vec<f64> = sweep.samples.iter().map(|&s| s * gain).collect();

    let chirp_len = (0.080 * f64::from(capture_rate_hz)).round() as usize;
    let gap_len = (0.250 * f64::from(capture_rate_hz)).round() as usize;
    let tail_len = (0.600 * f64::from(capture_rate_hz)).round() as usize;
    let post_gap_len = (0.250 * f64::from(capture_rate_hz)).round() as usize;

    let (ref_chirp, sweep_offset_samples, post_chirp_offset_samples, left_cap, right_cap) =
        if acoustic_timing_ref {
            let chirp = generate_ref_chirp(
                capture_rate_hz,
                chirp_len,
                db_to_mag(sweep_cfg.level_dbfs) * gain,
            );
            let sweep_offset = chirp_len + gap_len;
            let post_chirp_offset = sweep_offset + sweep_scaled.len() + post_gap_len;
            let total = (post_chirp_offset + chirp_len + gap_len)
                .max(sweep_offset + sweep_scaled.len() + tail_len);
            let mut l = vec![0.0_f64; total];
            let mut r = vec![0.0_f64; total];
            match meas_chan {
                ExcitationChannel::Left => {
                    r[..chirp_len].copy_from_slice(&chirp);
                    r[post_chirp_offset..post_chirp_offset + chirp_len].copy_from_slice(&chirp);
                    l[sweep_offset..sweep_offset + sweep_scaled.len()]
                        .copy_from_slice(&sweep_scaled);
                }
                ExcitationChannel::Right => {
                    l[..chirp_len].copy_from_slice(&chirp);
                    l[post_chirp_offset..post_chirp_offset + chirp_len].copy_from_slice(&chirp);
                    r[sweep_offset..sweep_offset + sweep_scaled.len()]
                        .copy_from_slice(&sweep_scaled);
                }
                ExcitationChannel::Both => unreachable!(),
            }
            (Some(chirp), sweep_offset, Some(post_chirp_offset), l, r)
        } else {
            let total = sweep_scaled.len() + tail_len;
            let mut l = vec![0.0_f64; total];
            let mut r = vec![0.0_f64; total];
            match meas_chan {
                ExcitationChannel::Left => l[..sweep_scaled.len()].copy_from_slice(&sweep_scaled),
                ExcitationChannel::Right => r[..sweep_scaled.len()].copy_from_slice(&sweep_scaled),
                ExcitationChannel::Both => unreachable!(),
            }
            (None, 0usize, None, l, r)
        };

    let left_render = if render_rate_hz == capture_rate_hz {
        left_cap
    } else {
        resample_windowed_sinc(
            &left_cap,
            f64::from(render_rate_hz) / f64::from(capture_rate_hz),
        )
    };
    let right_render = if render_rate_hz == capture_rate_hz {
        right_cap
    } else {
        resample_windowed_sinc(
            &right_cap,
            f64::from(render_rate_hz) / f64::from(capture_rate_hz),
        )
    };

    let record_duration_s = (left_render.len() as f64 / f64::from(render_rate_hz)) + 0.5;
    let captured = transceiver.play_and_capture(
        &left_render,
        &right_render,
        render_rate_hz,
        record_duration_s,
        stop_flag,
    )?;

    if captured.sample_rate_hz != capture_rate_hz {
        return Err(format!(
            "{label}: captured sample rate mismatch ({} Hz vs expected {capture_rate_hz} Hz)",
            captured.sample_rate_hz
        ));
    }
    if captured.clipped_samples > 0 || captured.peak_abs >= 0.9999 {
        return Err(format!(
            "{label}: capture clipped ({} sample(s), peak_abs={:.4}); lower sweep level or mic gain and retry",
            captured.clipped_samples, captured.peak_abs
        ));
    }
    if captured.discontinuities > 0 {
        return Err(format!(
            "{label}: capture had {} audio buffer discontinuity/dropout(s); retry capture for clean IR/phase (E-8)",
            captured.discontinuities
        ));
    }

    let mut log = Vec::new();
    let ir_len = ((0.5 * f64::from(capture_rate_hz)).round() as usize).clamp(8_192, 32_768);
    let pre_delay_samples = 2_048usize;

    let (
        mut ir,
        snr_db,
        broadband_thd_percent,
        timing_basis,
        acoustic_ref_channel,
        estimated_clock_drift_ppm,
    ) = if let Some(ref chirp) = ref_chirp {
        // E2-2: account for hardware lead silence + capture pre-roll (e.g. 1.55 s on WASAPI)
        // plus bounded USB/OS jitter so the chirp search never terminates before the chirp arrives.
        let lead_s = transceiver.lead_offset_s().max(0.0);
        let jitter_s = if lead_s > 0.0 { 0.45 } else { 0.0 };
        let hw_lead_samples = ((lead_s + jitter_s) * f64::from(capture_rate_hz)).round() as usize;
        let search_end = captured
            .samples
            .len()
            .min(hw_lead_samples + sweep_offset_samples);
        let (t_ref_exact, chirp_snr_db) =
            detect_chirp_arrival_samples(&captured.samples[..search_end], chirp)?;
        log.push(format!(
                "{label}: acoustic timing reference chirp detected at {:.3} samples ({:.3} ms, envelope SNR={:.1} dB)",
                t_ref_exact,
                1000.0 * t_ref_exact / f64::from(capture_rate_hz),
                chirp_snr_db
            ));

        let mut drift_ppm_opt: Option<f64> = None;
        let mut rec_aligned_buf: Option<Vec<f64>> = None;
        if let Some(post_off) = post_chirp_offset_samples {
            let expected_post = t_ref_exact + post_off as f64;
            let margin = (0.08 * f64::from(capture_rate_hz)) as usize;
            let w_start = (expected_post.floor() as isize - margin as isize).max(0) as usize;
            let w_end =
                (expected_post.ceil() as usize + chirp.len() + margin).min(captured.samples.len());
            if w_end > w_start + chirp.len()
                && let Ok((rel_post, post_snr)) =
                    detect_chirp_arrival_samples(&captured.samples[w_start..w_end], chirp)
            {
                let t_ref_2 = w_start as f64 + rel_post;
                let obs_delta = t_ref_2 - t_ref_exact;
                let exp_delta = post_off as f64;
                let ppm = ((obs_delta - exp_delta) / exp_delta) * 1e6;
                if ppm.is_finite() && ppm.abs() <= 500.0 {
                    let ppm_round = (ppm * 100.0).round() / 100.0;
                    drift_ppm_opt = Some(ppm_round);
                    log.push(format!(
                            "{label}: post-sweep reference chirp detected (SNR={post_snr:.1} dB); estimated clock drift = {ppm_round:+.2} ppm"
                        ));
                    if ppm.abs() > 1.0 {
                        let ratio = exp_delta / obs_delta;
                        let start_idx = (t_ref_exact.floor() as isize)
                            .saturating_sub(pre_delay_samples as isize)
                            .max(0) as usize;
                        let slice_len = captured.samples.len() - start_idx;
                        let resampled = resample_windowed_sinc(
                            &captured.samples[start_idx..start_idx + slice_len],
                            ratio,
                        );
                        rec_aligned_buf = Some(resampled);
                    }
                }
            }
        }

        let (work_samples, work_t_ref): (&[f64], f64) =
            if let (Some(buf), Some(ppm)) = (&rec_aligned_buf, drift_ppm_opt) {
                let ratio = 1.0 / (1.0 + ppm * 1e-6);
                let start_idx = (t_ref_exact.floor() as isize)
                    .saturating_sub(pre_delay_samples as isize)
                    .max(0) as usize;
                (buf.as_slice(), (t_ref_exact - start_idx as f64) * ratio)
            } else {
                (captured.samples.as_slice(), t_ref_exact)
            };

        let rec_sweep_start = (work_t_ref.floor() as isize + sweep_offset_samples as isize)
            .saturating_sub(pre_delay_samples as isize)
            .max(0) as usize;
        let rec_sweep_end = post_chirp_offset_samples
            .map(|po| {
                let before_post = (work_t_ref.floor() as usize + po).saturating_sub(64);
                work_samples.len().min(before_post)
            })
            .unwrap_or(work_samples.len());
        let rec_slice = if rec_sweep_end > rec_sweep_start + sweep.samples.len() {
            &work_samples[rec_sweep_start..rec_sweep_end]
        } else {
            &work_samples[rec_sweep_start..]
        };
        let deconv = deconvolve_sweep(rec_slice, &sweep, 0.5)?;
        let full_conv = linear_convolve_f64(rec_slice, &sweep.inverse_filter)?;

        let origin_exact = (work_t_ref + sweep_offset_samples as f64) - (rec_sweep_start as f64)
            + (sweep.samples.len() as f64 - 1.0);
        let origin_int = origin_exact.round() as isize;
        let frac_samples = origin_exact - (origin_int as f64);

        let mut ir_locked = vec![0.0_f64; ir_len];
        for (k, dst) in ir_locked.iter_mut().enumerate() {
            let src_idx = origin_int - (pre_delay_samples as isize) + (k as isize);
            if src_idx >= 0 && (src_idx as usize) < full_conv.len() {
                *dst = full_conv[src_idx as usize];
            }
        }
        let ir_aligned = fractional_shift_ir(&ir_locked, -frac_samples)?;
        let ref_ch_name = match meas_chan {
            ExcitationChannel::Left => "right",
            ExcitationChannel::Right => "left",
            ExcitationChannel::Both => "none",
        };
        (
            ir_aligned,
            deconv.distortion.snr_db,
            deconv.distortion.broadband_thd_percent,
            TimingBasis::Acoustic,
            Some(ref_ch_name.to_string()),
            drift_ppm_opt,
        )
    } else {
        let deconv = deconvolve_sweep(&captured.samples, &sweep, 0.5)?;
        log.push(format!(
            "{label}: peak-aligned deconvolution (no timing ref): lag={:.2} ms, snr={:.1} dB",
            deconv.lag_ms, deconv.distortion.snr_db
        ));
        (
            deconv.ir,
            deconv.distortion.snr_db,
            deconv.distortion.broadband_thd_percent,
            TimingBasis::None,
            None,
            None,
        )
    };

    if gain > 0.0 {
        for s in &mut ir {
            *s /= gain;
        }
    }

    Ok(SinglePassCapture {
        ir,
        raw_samples: captured.samples,
        clipped_samples: captured.clipped_samples,
        snr_db,
        broadband_thd_percent,
        timing_basis,
        acoustic_ref_channel,
        estimated_clock_drift_ppm,
        log,
    })
}

struct SpliceXoDetailResult {
    composite: Vec<f64>,
    agreement_rms_db: f64,
    median_offset_db: f64,
    align_shift_samples: f64,
}

/// Apply a smooth acoustic gate around `center_idx` (`[-2.0 ms, +5.0 ms]`) so
/// pass1-vs-pass2 agreement & median-offset estimates ignore late room reflections while
/// preserving identical onset windows across both passes (E3-4).
fn gate_ir_for_splice_agreement(
    ir: &[f64],
    center_idx: usize,
    sample_rate_hz: u32,
    out_len: usize,
) -> Vec<f64> {
    let mut buf = vec![0.0_f64; out_len];
    if ir.is_empty() {
        return buf;
    }
    let pk = center_idx.min(ir.len().saturating_sub(1));
    let fs = f64::from(sample_rate_hz);
    let pre = (0.0020 * fs).round() as usize;
    let post = (0.0050 * fs).round() as usize;
    let lead_taper = ((0.0004 * fs).round() as usize).max(4);
    let tail_taper = ((0.0010 * fs).round() as usize).max(8);

    let lo = pk.saturating_sub(pre);
    let hi = (pk + post).min(ir.len().saturating_sub(1));
    let limit = hi.min(out_len.saturating_sub(1));
    for i in lo..=limit {
        let mut w = 1.0_f64;
        if i < lo + lead_taper && lo > 0 {
            let u = (i - lo) as f64 / lead_taper as f64;
            w *= 0.5 * (1.0 - (PI * u).cos());
        }
        if i + tail_taper > hi {
            let u = (hi.saturating_sub(i)) as f64 / tail_taper as f64;
            w *= 0.5 * (1.0 - (PI * u).cos());
        }
        buf[i] = ir[i] * w;
    }
    buf
}

/// Phase- and time-align Pass 2 (`ir_xo`, detailed crossover-region sweep) onto Pass 1 (`ir_wide`,
/// broadband sweep) and smoothly splice `ir_xo` across `[xo_lo .. xo_hi]` with raised-cosine
/// spectral crossfades.
/// - E3-4: Computes 1/6-oct smoothed gated Pass 1 vs Pass 2 `median_offset_db` and `agreement_rms_db`.
/// - E3-6: In non-locked mode, blends magnitudes only while preserving Pass 1's continuous phase
///   so DAC/mic clock drift produces zero phase step at the splice edges.
fn splice_xo_detail_ir(
    ir_wide: &[f64],
    ir_xo: &[f64],
    sample_rate_hz: u32,
    xo_lo: f64,
    xo_hi: f64,
    locked_timing: bool,
) -> Result<SpliceXoDetailResult, String> {
    let out_len = ir_wide.len().max(ir_xo.len());
    if out_len == 0 {
        return Err("cannot splice empty impulse responses".to_string());
    }
    let fft_len = (out_len * 2).next_power_of_two().max(1024);
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let c2r = planner.plan_fft_inverse(fft_len);

    let mut buf_w = vec![0.0_f64; fft_len];
    let mut buf_x = vec![0.0_f64; fft_len];
    buf_w[..ir_wide.len()].copy_from_slice(ir_wide);
    buf_x[..ir_xo.len()].copy_from_slice(ir_xo);

    let mut spec_w = r2c.make_output_vec();
    let mut spec_x = r2c.make_output_vec();
    r2c.process(&mut buf_w, &mut spec_w)
        .map_err(|e| format!("splice wide FFT failed: {e}"))?;
    r2c.process(&mut buf_x, &mut spec_x)
        .map_err(|e| format!("splice xo FFT failed: {e}"))?;

    let bin_hz = f64::from(sample_rate_hz) / (fft_len as f64);
    let f_in_lo = (xo_lo * 1.25).min(xo_hi * 0.6);
    let f_in_hi = (xo_hi * 0.80).max(f_in_lo * 1.1);

    // Sub-sample time alignment via band-limited cross-correlation when not already timing-locked.
    // E2-1: Non-locked passes from deconvolve_sweep have sweep-duration-dependent `pre_samples`
    // (e.g. ~2890 for a 1.0 s sweep vs 4800 for a 4.0 s detail sweep). Seed the search around the
    // known peak-index difference `pk_w - pk_x` so short broadband sweeps never splice 40-65 ms off!
    let align_shift_samples = if locked_timing {
        0.0
    } else {
        let pk_w = ir_wide
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
            .map(|(i, _)| i as isize)
            .unwrap_or(0);
        let pk_x = ir_xo
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
            .map(|(i, _)| i as isize)
            .unwrap_or(0);
        let seed_lag = pk_w - pk_x;

        let mut xspec = vec![Complex64::new(0.0, 0.0); spec_w.len()];
        for (k, dst) in xspec.iter_mut().enumerate() {
            let f = k as f64 * bin_hz;
            if f >= f_in_lo && f <= f_in_hi {
                *dst = spec_w[k] * spec_x[k].conj();
            }
        }
        xspec[0].im = 0.0;
        if let Some(last) = xspec.last_mut() {
            last.im = 0.0;
        }
        let mut xcorr = vec![0.0_f64; fft_len];
        c2r.process(&mut xspec, &mut xcorr)
            .map_err(|e| format!("splice xcorr IFFT failed: {e}"))?;

        let half_search =
            ((0.010 * f64::from(sample_rate_hz)).round() as isize).min((fft_len / 4) as isize);
        let lag_lo = (seed_lag - half_search).max(-((fft_len / 2 - 2) as isize));
        let lag_hi = (seed_lag + half_search).min((fft_len / 2 - 2) as isize);
        let mut best_lag: isize = seed_lag;
        let mut best_val = f64::NEG_INFINITY;
        for lag in lag_lo..=lag_hi {
            let idx = (lag.rem_euclid(fft_len as isize)) as usize;
            if xcorr[idx] > best_val {
                best_val = xcorr[idx];
                best_lag = lag;
            }
        }
        let idx_m = ((best_lag - 1).rem_euclid(fft_len as isize)) as usize;
        let idx_0 = (best_lag.rem_euclid(fft_len as isize)) as usize;
        let idx_p = ((best_lag + 1).rem_euclid(fft_len as isize)) as usize;
        let denom = xcorr[idx_m] - 2.0 * xcorr[idx_0] + xcorr[idx_p];
        let frac = if denom.abs() > 1e-18 {
            (0.5 * (xcorr[idx_m] - xcorr[idx_p]) / denom).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        best_lag as f64 + frac
    };

    if align_shift_samples.abs() > 1e-9 {
        let n_f = fft_len as f64;
        for (k, bin) in spec_x.iter_mut().enumerate() {
            let angle = -2.0 * PI * (k as f64) * align_shift_samples / n_f;
            let rot = Complex64::new(angle.cos(), angle.sin());
            *bin *= rot;
        }
        spec_x[0].im = 0.0;
        if let Some(last) = spec_x.last_mut() {
            last.im = 0.0;
        }
    }

    // E3-4: Measure Pass 1 vs Pass 2 agreement & median level offset on 1/6-octave-smoothed,
    // acoustically gated (~5 ms) responses across the interior band [f_in_lo, f_in_hi].
    // Center both gates at the same physical direct-arrival time (`pk_w` vs `pk_w - align_shift`).
    let pk_w_idx = ir_wide
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
        .map(|(i, _)| i)
        .unwrap_or(0);
    let pk_x_aligned = ((pk_w_idx as f64) - align_shift_samples)
        .round()
        .clamp(0.0, ir_xo.len().saturating_sub(1) as f64) as usize;
    let mut buf_w_g = gate_ir_for_splice_agreement(ir_wide, pk_w_idx, sample_rate_hz, fft_len);
    let mut buf_x_g = gate_ir_for_splice_agreement(ir_xo, pk_x_aligned, sample_rate_hz, fft_len);
    let mut spec_w_g = r2c.make_output_vec();
    let mut spec_x_g = r2c.make_output_vec();
    r2c.process(&mut buf_w_g, &mut spec_w_g)
        .map_err(|e| format!("splice gated wide FFT failed: {e}"))?;
    r2c.process(&mut buf_x_g, &mut spec_x_g)
        .map_err(|e| format!("splice gated xo FFT failed: {e}"))?;
    if align_shift_samples.abs() > 1e-9 {
        let n_f = fft_len as f64;
        for (k, bin) in spec_x_g.iter_mut().enumerate() {
            let angle = -2.0 * PI * (k as f64) * align_shift_samples / n_f;
            *bin *= Complex64::new(angle.cos(), angle.sin());
        }
        spec_x_g[0].im = 0.0;
        if let Some(last) = spec_x_g.last_mut() {
            last.im = 0.0;
        }
    }

    let peak_in = spec_w_g
        .iter()
        .enumerate()
        .filter(|(k, _)| {
            let f = *k as f64 * bin_hz;
            f >= f_in_lo && f <= f_in_hi
        })
        .map(|(_, c)| c.norm())
        .fold(0.0_f64, f64::max);
    let floor_pow = (peak_in * db_to_mag(-35.0)).powi(2);

    // 1/6-octave power smoothing across 24 pts/oct log grid in [f_in_lo, f_in_hi]
    let half_band_factor = 2.0_f64.powf(1.0 / 12.0);
    let oct_span = (f_in_hi / f_in_lo).log2().max(0.1);
    let n_grid = ((oct_span * 24.0).ceil() as usize).max(8);
    let mut diffs_db: Vec<f64> = Vec::with_capacity(n_grid + 1);
    for gi in 0..=n_grid {
        let fc = f_in_lo * (f_in_hi / f_in_lo).powf(gi as f64 / n_grid as f64);
        let k_lo =
            (((fc / half_band_factor) / bin_hz).floor() as usize).clamp(1, spec_w_g.len() - 2);
        let k_hi =
            (((fc * half_band_factor) / bin_hz).ceil() as usize).clamp(k_lo, spec_w_g.len() - 2);
        let mut pw = 0.0_f64;
        let mut px = 0.0_f64;
        let mut nb = 0usize;
        for k in k_lo..=k_hi {
            pw += spec_w_g[k].norm_sqr();
            px += spec_x_g[k].norm_sqr();
            nb += 1;
        }
        if nb > 0 {
            pw /= nb as f64;
            px /= nb as f64;
            if pw >= floor_pow && px >= floor_pow * 0.01 {
                let d = 10.0 * (px / pw).log10();
                if d.is_finite() {
                    diffs_db.push(d);
                }
            }
        }
    }
    let smoothed_rms_db = if !diffs_db.is_empty() {
        (diffs_db.iter().map(|d| d * d).sum::<f64>() / diffs_db.len() as f64).sqrt()
    } else {
        0.0
    };
    let median_offset_db = if !diffs_db.is_empty() {
        let mut sorted = diffs_db;
        sorted.sort_by(|a, b| a.total_cmp(b));
        let m = sorted.len();
        if m % 2 == 1 {
            sorted[m / 2]
        } else {
            0.5 * (sorted[m / 2 - 1] + sorted[m / 2])
        }
    } else {
        0.0
    };

    // In locked_timing mode, also check gated complex vector error to catch timing/phase
    // misalignment. (In non-locked mode, E3-6 preserves Pass 1's continuous phase.)
    let cplx_equiv_db = if locked_timing {
        let floor_mag = peak_in * db_to_mag(-35.0);
        let mut cplx_num = 0.0_f64;
        let mut cplx_den = 0.0_f64;
        for k in 1..spec_w_g.len() - 1 {
            let f = k as f64 * bin_hz;
            if f >= f_in_lo && f <= f_in_hi {
                let mw = spec_w_g[k].norm();
                let mx = spec_x_g[k].norm();
                if mw >= floor_mag && mx >= floor_mag * 0.1 {
                    cplx_num += (spec_w_g[k] - spec_x_g[k]).norm_sqr();
                    cplx_den += spec_w_g[k].norm_sqr();
                }
            }
        }
        let cplx_err_ratio = if cplx_den > 1e-24 {
            (cplx_num / cplx_den).sqrt()
        } else {
            0.0
        };
        if cplx_err_ratio > 0.5 {
            20.0 * (1.0 + cplx_err_ratio).log10()
        } else {
            0.0
        }
    } else {
        0.0
    };
    let agreement_rms_db = smoothed_rms_db.max(cplx_equiv_db);

    // Smooth raised-cosine spectral splice:
    //   f <= lo_a: 100% wide
    //   lo_a..lo_b: cosine fade wide -> xo
    //   lo_b..hi_a: 100% xo (detailed high-SNR crossover region)
    //   hi_a..hi_b: cosine fade xo -> wide
    //   f >= hi_b: 100% wide
    let lo_a = xo_lo * 1.10;
    let lo_b = (xo_lo * 1.35).min(xo_hi * 0.65);
    let hi_a = (xo_hi * 0.78).max(lo_b * 1.05);
    let hi_b = xo_hi * 0.92;

    let mut blended = vec![Complex64::new(0.0, 0.0); spec_w.len()];
    for k in 0..spec_w.len() {
        let f = k as f64 * bin_hz;
        let w_xo = if f <= lo_a || f >= hi_b {
            0.0
        } else if f < lo_b {
            let u = ((f - lo_a) / (lo_b - lo_a).max(1e-6)).clamp(0.0, 1.0);
            0.5 * (1.0 - (PI * u).cos())
        } else if f <= hi_a {
            1.0
        } else {
            let u = ((f - hi_a) / (hi_b - hi_a).max(1e-6)).clamp(0.0, 1.0);
            0.5 * (1.0 + (PI * u).cos())
        };
        if locked_timing {
            blended[k] = spec_w[k] * (1.0 - w_xo) + spec_x[k] * w_xo;
        } else {
            // E3-6: In non-locked mode (independent DAC & USB mic clocks), Pass 2's narrower
            // sweep has a different drift group-delay slope than Pass 1. Blending magnitudes only
            // while keeping Pass 1's continuous phase prevents 100-200 deg splice-edge steps.
            let mag_w = spec_w[k].norm();
            let mag_x = spec_x[k].norm();
            let mag_b = mag_w * (1.0 - w_xo) + mag_x * w_xo;
            if mag_w > 1e-30 {
                blended[k] = spec_w[k] * (mag_b / mag_w);
            } else {
                blended[k] = spec_x[k] * w_xo;
            }
        }
    }
    blended[0].im = 0.0;
    if let Some(last) = blended.last_mut() {
        last.im = 0.0;
    }

    let mut out_buf = vec![0.0_f64; fft_len];
    c2r.process(&mut blended, &mut out_buf)
        .map_err(|e| format!("splice composite IFFT failed: {e}"))?;
    let inv_n = 1.0 / (fft_len as f64);
    let composite: Vec<f64> = out_buf[..out_len].iter().map(|&v| v * inv_n).collect();
    Ok(SpliceXoDetailResult {
        composite,
        agreement_rms_db,
        median_offset_db,
        align_shift_samples,
    })
}
