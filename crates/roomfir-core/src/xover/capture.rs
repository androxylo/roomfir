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
use crate::measure::session::{AcousticTransceiver, ExcitationChannel, WasapiHardwareTransceiver};
use crate::measure::sweep::{SweepConfig, generate_exponential_sweep};
use crate::xover::{TWEETER_MIN_SWEEP_HZ, is_tweeter_way};
use crate::xover::bands::derive_band_plan;
use crate::xover::blocks::expand_way;
use crate::xover::digest::compute_and_store_digest;
use crate::xover::impedance_fit::DriverImpedanceModel;
use crate::xover::problems::reconcile_problems_for_digest;
use crate::xover::provenance::{JournalEvent, now_utc_iso8601, sanitize_device_name};
use crate::xover::repo::auto_commit_project;
use crate::xover::schema::{
    AngleSpec, AuthorKind, ConditionsMeta, DriveSpec, DriverMounting, GatingMeta, InactiveHandling,
    MeasurementKind, MicMeta, Polarity, ProbeSpec, Side, SourceMeta, SweepMeta, TimingBasis,
    TimingMeta, XO_CAPTURE_SCHEMA, XO_MEASUREMENT_SCHEMA, XoCaptureMeta, XoMeasurementMeta,
    XoProject, XoState,
};
use crate::xover::simulate::eval_expanded_way_at_freq;
use crate::xover::store::{ProjectLock, StoreMutation, XoProjectStore, atomic_write_str};

/// Default crossover capture sweep parameters.
pub const DEFAULT_XO_CAPTURE_START_HZ: f64 = 20.0;
pub const DEFAULT_XO_CAPTURE_END_HZ: f64 = 20_000.0;
pub const DEFAULT_XO_CAPTURE_DURATION_S: f64 = 2.0;
pub const DEFAULT_XO_CAPTURE_LEVEL_DBFS: f64 = -12.0;
pub const DEFAULT_XO_MAX_LEVEL_DBFS: f64 = -6.0;
/// Hard non-overridable ceiling on sweep level in dBFS (E-7 / F-4).
pub const HARD_MAX_XO_LEVEL_DBFS: f64 = -6.0;
/// Minimum required high-pass attenuation at 200–400 Hz (vs tweeter passband) before allowing
/// a multi-way sweep below `TWEETER_MIN_SWEEP_HZ` (E-2).
pub const TWEETER_HP_MIN_ATTEN_DB: f64 = 12.0;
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

/// Outcome of [`validate_capture_request`] (D11 safety guard + effective sweep start).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct XoCaptureSafetyCheck {
    pub tweeter_floor_required: bool,
    pub effective_start_hz: f64,
    pub tweeter_floor_clamped: bool,
    pub safety_note: Option<String>,
}

/// Build the explicit human wiring prompt and safety notice for a capture request.
pub fn build_capture_wiring_prompt(
    project: &XoProject,
    state: Option<&XoState>,
    req: &XoCaptureRequest,
) -> (String, Option<String>) {
    let is_tw = is_request_tweeter_clamped(req, project);
    let safety = if is_tw {
        Some(format!(
            "D11 HARD FLOOR: tweeter sweep automatically starts at >= {TWEETER_MIN_SWEEP_HZ:.0} Hz (no override)."
        ))
    } else {
        None
    };
    let side_str = req.side.as_str();
    let prompt = match req.kind {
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
            let w = req.active_ways.first().map(String::as_str).unwrap_or("driver");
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
            let flipped: Vec<String> = req
                .polarity_override
                .iter()
                .map(|(w, p)| format!("{w} -> {p:?}"))
                .collect();
            format!(
                "Side {side_str}, pos {}: reverse-polarity null test for {} ({}): {}.",
                req.position,
                req.crossover.as_deref().unwrap_or("crossover"),
                req.active_ways.join("+"),
                flipped.join(", ")
            )
        }
        _ => format!(
            "Side {side_str}, pos {}: connect {} through state {} with polarities as soldered.",
            req.position,
            req.active_ways.join(", "),
            req.state.as_deref().unwrap_or("-")
        ),
    };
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
    let check = validate_capture_request(&project, state.as_ref(), req)?;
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
    let safety = validate_capture_request(&project, state.as_ref(), req)?;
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
    let sweep_cfg = SweepConfig {
        sample_rate_hz: capture_rate_hz,
        start_hz: effective_start_hz,
        end_hz: req.end_hz.min(0.45 * f64::from(capture_rate_hz)),
        duration_s: req.duration_s,
        level_dbfs: req.level_dbfs,
    };
    let sweep = generate_exponential_sweep(sweep_cfg)?;
    let gain = db_to_mag(req.playback_gain_db);
    let sweep_scaled: Vec<f64> = sweep.samples.iter().map(|&s| s * gain).collect();

    // 2. Assemble stereo excitation buffers at capture_rate_hz (with optional opposite-channel
    //    acoustic timing reference chirp), then resample to render_rate_hz if needed.
    let meas_side = req.excitation_channel.unwrap_or(req.side);
    let meas_chan = match meas_side {
        Side::Left => ExcitationChannel::Left,
        Side::Right => ExcitationChannel::Right,
    };

    let chirp_len = (0.080 * f64::from(capture_rate_hz)).round() as usize;
    let gap_len = (0.250 * f64::from(capture_rate_hz)).round() as usize;
    let tail_len = (0.600 * f64::from(capture_rate_hz)).round() as usize;
    let post_gap_len = (0.250 * f64::from(capture_rate_hz)).round() as usize;

    let (ref_chirp, sweep_offset_samples, post_chirp_offset_samples, left_cap, right_cap) =
        if req.acoustic_timing_ref {
            let chirp = generate_ref_chirp(capture_rate_hz, chirp_len, db_to_mag(req.level_dbfs) * gain);
            let sweep_offset = chirp_len + gap_len;
            // Place a second identical reference chirp after the sweep + post_gap so USB mic / DAC
            // clock drift (ppm) can be measured and compensated before deconvolution (E-6).
            let post_chirp_offset = sweep_offset + sweep_scaled.len() + post_gap_len;
            let total = (post_chirp_offset + chirp_len + gap_len)
                .max(sweep_offset + sweep_scaled.len() + tail_len);
            let mut l = vec![0.0_f64; total];
            let mut r = vec![0.0_f64; total];
            match meas_chan {
                ExcitationChannel::Left => {
                    r[..chirp_len].copy_from_slice(&chirp);
                    r[post_chirp_offset..post_chirp_offset + chirp_len].copy_from_slice(&chirp);
                    l[sweep_offset..sweep_offset + sweep_scaled.len()].copy_from_slice(&sweep_scaled);
                }
                ExcitationChannel::Right => {
                    l[..chirp_len].copy_from_slice(&chirp);
                    l[post_chirp_offset..post_chirp_offset + chirp_len].copy_from_slice(&chirp);
                    r[sweep_offset..sweep_offset + sweep_scaled.len()].copy_from_slice(&sweep_scaled);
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
        resample_windowed_sinc(&left_cap, f64::from(render_rate_hz) / f64::from(capture_rate_hz))
    };
    let right_render = if render_rate_hz == capture_rate_hz {
        right_cap
    } else {
        resample_windowed_sinc(&right_cap, f64::from(render_rate_hz) / f64::from(capture_rate_hz))
    };

    // 3. Play & capture via transceiver.
    let started_utc = now_utc_iso8601();
    let record_duration_s = (left_render.len() as f64 / f64::from(render_rate_hz)) + 0.5;
    let captured = transceiver.play_and_capture(
        &left_render,
        &right_render,
        render_rate_hz,
        record_duration_s,
        stop_flag,
    )?;
    let finished_utc = now_utc_iso8601();

    if captured.clipped_samples > 0 || captured.peak_abs >= 0.9999 {
        return Err(format!(
            "capture clipped ({} sample(s), peak_abs={:.4}); lower sweep level or mic gain and retry",
            captured.clipped_samples, captured.peak_abs
        ));
    }
    if captured.discontinuities > 0 {
        return Err(format!(
            "capture had {} audio buffer discontinuity/dropout(s); retry capture for clean IR/phase (E-8)",
            captured.discontinuities
        ));
    }

    // 4. Deconvolve IR (with fixed-reference alignment when acoustic_timing_ref is enabled).
    let mut capture_log = Vec::new();
    let ir_len = ((0.5 * f64::from(capture_rate_hz)).round() as usize).clamp(8_192, 32_768);
    let pre_delay_samples = 2_048usize;

    let (
        mut ir,
        deconv_snr_db,
        broadband_thd_pct,
        timing_basis,
        acoustic_ref_channel,
        estimated_clock_drift_ppm,
    ) = if let Some(ref chirp) = ref_chirp {
        // E-10: search strictly within [0 .. sweep_offset_samples] (accommodates up to 250 ms
        // round-trip latency since chirp is 80 ms and gap is 250 ms, while guaranteeing zero
        // overlap with the measured sweep!).
        let search_end = captured.samples.len().min(sweep_offset_samples);
        let (t_ref_exact, chirp_snr_db) =
            detect_chirp_arrival_samples(&captured.samples[..search_end], chirp)?;
        capture_log.push(format!(
            "acoustic timing reference chirp detected at {:.3} samples ({:.3} ms, envelope SNR={:.1} dB)",
            t_ref_exact,
            1000.0 * t_ref_exact / f64::from(capture_rate_hz),
            chirp_snr_db
        ));

        // E-6: detect post-sweep second chirp to estimate & compensate USB mic / DAC clock drift (ppm)
        let mut drift_ppm_opt: Option<f64> = None;
        let mut rec_aligned_buf: Option<Vec<f64>> = None;
        if let Some(post_off) = post_chirp_offset_samples {
            let expected_post = t_ref_exact + post_off as f64;
            let margin = (0.08 * f64::from(capture_rate_hz)) as usize;
            let w_start = (expected_post.floor() as isize - margin as isize).max(0) as usize;
            let w_end = (expected_post.ceil() as usize + chirp.len() + margin)
                .min(captured.samples.len());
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
                    capture_log.push(format!(
                        "post-sweep reference chirp detected (SNR={post_snr:.1} dB); estimated clock drift = {ppm_round:+.2} ppm"
                    ));
                    if ppm.abs() > 1.0 {
                        // Resample recording from t_ref_exact onward by exp_delta / obs_delta so
                        // t_ref_1 stays at sample 0 and every sweep frequency aligns to the nominal clock!
                        let ratio = exp_delta / obs_delta;
                        let start_idx = (t_ref_exact.floor() as isize)
                            .saturating_sub(pre_delay_samples as isize)
                            .max(0) as usize;
                        let slice_len = captured.samples.len() - start_idx;
                        let resampled = resample_windowed_sinc(
                            &captured.samples[start_idx..start_idx + slice_len],
                            ratio,
                        );
                        // New t_ref inside resampled buffer is (t_ref_exact - start_idx) * ratio
                        let new_t_ref = (t_ref_exact - start_idx as f64) * ratio;
                        rec_aligned_buf = Some(resampled);
                        // Store new_t_ref via a local shadow below
                        let _ = new_t_ref;
                    }
                }
            }
        }

        let (work_samples, work_t_ref): (&[f64], f64) = if let (Some(buf), Some(ppm)) =
            (&rec_aligned_buf, drift_ppm_opt)
        {
            let ratio = 1.0 / (1.0 + ppm * 1e-6);
            let start_idx = (t_ref_exact.floor() as isize)
                .saturating_sub(pre_delay_samples as isize)
                .max(0) as usize;
            (buf.as_slice(), (t_ref_exact - start_idx as f64) * ratio)
        } else {
            (captured.samples.as_slice(), t_ref_exact)
        };

        // Full linear deconvolution of the sweep segment so t=0 is strictly locked to work_t_ref!
        let rec_sweep_start = (work_t_ref.floor() as isize + sweep_offset_samples as isize)
            .saturating_sub(pre_delay_samples as isize)
            .max(0) as usize;
        // Truncate right before the post-sweep chirp so it does not pollute the sweep tail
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

        // In `full_conv`, a delta at `rec_slice[idx]` appears at `idx + (sweep.len() - 1)`.
        let origin_exact = (work_t_ref + sweep_offset_samples as f64)
            - (rec_sweep_start as f64)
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
        // Remove the sub-sample residual (`frac_samples`) via exact FFT phase shift.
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
        capture_log.push(format!(
            "peak-aligned deconvolution (no timing ref): lag={:.2} ms, snr={:.1} dB",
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

    // Undo playback gain shift so captured IR level is normalized consistently across runs.
    if gain > 0.0 {
        for s in &mut ir {
            *s /= gain;
        }
    }

    // Apply optional microphone calibration in the IR domain (zero double-cal).
    let cal_applied = if let Some(cal) = mic_cal {
        ir = cal.apply_to_ir(&ir, capture_rate_hz)?;
        true
    } else {
        false
    };

    // 5. Store full mic recording + deconvolved IR WAV in content-addressed raw/ (D5).
    let raw_rec_wav = encode_mono_f32_wav_bytes(capture_rate_hz, &captured.samples);
    let (raw_rec_sha, raw_rec_rel, mut lfs_w1) = store.store_raw_bytes(&raw_rec_wav, "wav")?;
    warnings.append(&mut lfs_w1);

    let ir_wav = encode_mono_f32_wav_bytes(capture_rate_hz, &ir);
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
            cal: mic_cal
                .map(|c| c.source_name.clone())
                .unwrap_or_else(|| if cal_applied { "applied".to_string() } else { "uncalibrated".to_string() }),
            cal_sha256: None,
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
        clipped_samples: captured.clipped_samples,
        snr_db: deconv_snr_db,
        estimated_clock_drift_ppm,
        full_recording_file: Some(raw_rec_rel),
        full_recording_sha256: Some(raw_rec_sha),
        acoustic_ref_channel,
        log: capture_log,
    };

    let meta_yaml =
        serde_yaml::to_string(&meta).map_err(|e| format!("serialize meta.yaml: {e}"))?;
    atomic_write_str(&meas_dir.join("meta.yaml"), &meta_yaml)?;

    let cap_yaml = serde_yaml::to_string(&capture_meta)
        .map_err(|e| format!("serialize capture.yaml: {e}"))?;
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
    let dig_run = compute_and_store_digest(store, &meas_id, false, actor)?;
    let bands = derive_band_plan(&project);
    let _ = reconcile_problems_for_digest(store, &dig_run.digest, &project, &bands, actor);

    let commit = auto_commit_project(
        store.root(),
        store.slug(),
        &format!("capture {meas_id} ({}, {:?})", req.side.as_str(), req.kind),
        actor,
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

fn is_request_tweeter_clamped(req: &XoCaptureRequest, project: &XoProject) -> bool {
    if req.active_ways.is_empty() {
        return false;
    }
    let has_tweeter = req.active_ways.iter().any(|w| is_tweeter_way(project, w));
    if !has_tweeter {
        return false;
    }
    let has_non_tweeter = req.active_ways.iter().any(|w| !is_tweeter_way(project, w));
    // Any sweep driving a tweeter without a lower way (or any networkless sweep including a tweeter)
    // is unconditionally subject to the D11 800 Hz hard floor (B-2, E-1, E-3).
    !has_non_tweeter || req.kind.is_networkless()
}

/// Verify that `tweeter_way` in `state` has an active electrical high-pass network providing at
/// least `TWEETER_HP_MIN_ATTEN_DB` (12 dB) attenuation at 200–400 Hz relative to its passband
/// (E-2). Returns `Ok(atten_db)` on safe protection (or `f64::INFINITY` if open/disconnected),
/// or `Err(reason)` if unprotected.
fn check_tweeter_hp_protection(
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
    let drv_model = project
        .drivers
        .get(tweeter_way)
        .map(|d| DriverImpedanceModel::from_driver_spec(d, side));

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

    let mut pb_max = 0.0_f64;
    for f in [2_000.0, 4_000.0, 6_000.0, 10_000.0] {
        pb_max = pb_max.max(eval_mag(f)?);
    }
    // Disconnected / open-circuited tweeter (e.g. OpenSeries): silent, cannot be damaged.
    if pb_max < 1e-4 {
        return Ok(f64::INFINITY);
    }

    let mut lf_max = 0.0_f64;
    for f in [200.0, 400.0] {
        lf_max = lf_max.max(eval_mag(f)?);
    }
    let atten_db = 20.0 * (pb_max / lf_max.max(1e-12)).log10();
    if atten_db < TWEETER_HP_MIN_ATTEN_DB {
        return Err(format!(
            "D11 SAFETY REFUSAL: tweeter way '{tweeter_way}' in state '{}' has insufficient high-pass protection ({atten_db:.1} dB attenuation at 200-400 Hz vs passband; >= {TWEETER_HP_MIN_ATTEN_DB:.1} dB required) — check for empty or shorted/bypassed high-pass caps, or set start_hz >= {TWEETER_MIN_SWEEP_HZ:.0} Hz",
            state.id
        ));
    }
    Ok(atten_db)
}

/// Validate a crossover capture request (geometry, arity, state, level cap, sweep bounds, and D11
/// tweeter protection). Must be called BEFORE `confirm_playback`, BEFORE `plan_only` returns,
/// and BEFORE opening audio hardware (E-1, E-2, E-3, E-7, E-36, B-2, F-4, F-9).
pub fn validate_capture_request(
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
            let matches_pair =
                req.active_ways.contains(&xo.between[0]) && req.active_ways.contains(&xo.between[1]);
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

    // Sweep range & duration validation (E-36)
    if !req.start_hz.is_finite() || req.start_hz <= 0.0 {
        return Err(format!(
            "sweep start_hz ({}) must be finite and > 0 Hz",
            req.start_hz
        ));
    }
    if !req.end_hz.is_finite() || req.end_hz <= 0.0 {
        return Err(format!(
            "sweep end_hz ({}) must be finite and > 0 Hz",
            req.end_hz
        ));
    }
    if !req.duration_s.is_finite() || req.duration_s <= 0.0 {
        return Err(format!(
            "sweep duration_s ({}) must be finite and > 0 s",
            req.duration_s
        ));
    }

    if !req.kind.is_networkless() {
        let Some(st) = state else {
            return Err(format!("measurement kind {:?} requires a 'state' ID", req.kind));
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

    // D11 tweeter protection (B-2, E-1, E-2, E-3, E-36)
    let active_tweeters: Vec<&str> = req
        .active_ways
        .iter()
        .filter(|w| is_tweeter_way(project, w))
        .map(String::as_str)
        .collect();
    let has_non_tweeter = req.active_ways.iter().any(|w| !is_tweeter_way(project, w));

    let mut effective_start_hz = req.start_hz;
    let mut tweeter_floor_required = false;
    let mut tweeter_floor_clamped = false;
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
            // Multi-way networked capture including a tweeter: verify tweeter HP protection (E-2).
            for &tw in &active_tweeters {
                if let Err(err) = check_tweeter_hp_protection(project, st, tw, req.side) {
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
    let mut env_sorted: Vec<f64> = env.iter().step_by((out_len / 512).max(1)).copied().collect();
    env_sorted.sort_by(|a, b| a.total_cmp(b));
    let med = env_sorted
        .get(env_sorted.len() / 2)
        .copied()
        .unwrap_or(0.0);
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
    Ok(((best_idx as f64 + frac) - (chirp.len() as f64 - 1.0), snr_db))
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

/// High-accuracy 16-tap Blackman-windowed sinc resampler (`ratio = out_rate / in_rate`, E-6, E-9).
fn resample_windowed_sinc(input: &[f64], ratio: f64) -> Vec<f64> {
    if input.is_empty() || !ratio.is_finite() || ratio <= 0.0 || (ratio - 1.0).abs() < 1e-12 {
        return input.to_vec();
    }
    let out_len = ((input.len() as f64) * ratio).round().max(1.0) as usize;
    let half_taps = 8isize;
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
            // Blackman window over [-half_taps, +half_taps]
            let u = (dx / (half_taps as f64) + 1.0) * 0.5;
            if !(0.0..=1.0).contains(&u) {
                continue;
            }
            let win = 0.42 - 0.5 * (2.0 * PI * u).cos() + 0.08 * (4.0 * PI * u).cos();
            let w = sinc * win;
            acc += input[k as usize] * w;
            w_sum += w;
        }
        out.push(if w_sum.abs() > 1e-12 { acc / w_sum } else { 0.0 });
    }
    out
}

/// Encode mono 32-bit IEEE float WAV bytes in memory (used for D5 raw recording & IR archival).
pub fn encode_mono_f32_wav_bytes(sample_rate_hz: u32, samples: &[f64]) -> Vec<u8> {
    let data_bytes = (samples.len() * 4) as u32;
    let riff_size = 4 + 24 + 8 + data_bytes;
    let mut buf = Vec::with_capacity(44 + data_bytes as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&riff_size.to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
    buf.extend_from_slice(&1u16.to_le_bytes()); // mono
    buf.extend_from_slice(&sample_rate_hz.to_le_bytes());
    buf.extend_from_slice(&(sample_rate_hz * 4).to_le_bytes());
    buf.extend_from_slice(&4u16.to_le_bytes());
    buf.extend_from_slice(&32u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        buf.extend_from_slice(&(s as f32).to_le_bytes());
    }
    buf
}
