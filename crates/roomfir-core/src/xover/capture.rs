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
use crate::xover::TWEETER_MIN_SWEEP_HZ;
use crate::xover::bands::derive_band_plan;
use crate::xover::digest::compute_and_store_digest;
use crate::xover::ingest::{ImportMappingItem, is_tweeter_only_measurement};
use crate::xover::problems::reconcile_problems_for_digest;
use crate::xover::provenance::{JournalEvent, now_utc_iso8601, sanitize_device_name};
use crate::xover::repo::auto_commit_project;
use crate::xover::schema::{
    AngleSpec, AuthorKind, ConditionsMeta, DriveSpec, DriverMounting, GatingMeta, InactiveHandling,
    MeasurementKind, MicMeta, Polarity, ProbeSpec, Side, SourceMeta, SweepMeta, TimingBasis,
    TimingMeta, XO_CAPTURE_SCHEMA, XO_MEASUREMENT_SCHEMA, XoCaptureMeta, XoMeasurementMeta,
    XoProject, XoState,
};
use crate::xover::store::{ProjectLock, StoreMutation, XoProjectStore, atomic_write_str};

/// Default crossover capture sweep parameters.
pub const DEFAULT_XO_CAPTURE_START_HZ: f64 = 20.0;
pub const DEFAULT_XO_CAPTURE_END_HZ: f64 = 20_000.0;
pub const DEFAULT_XO_CAPTURE_DURATION_S: f64 = 2.0;
pub const DEFAULT_XO_CAPTURE_LEVEL_DBFS: f64 = -12.0;
pub const DEFAULT_XO_MAX_LEVEL_DBFS: f64 = -6.0;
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

/// Build the explicit human wiring prompt and safety notice for a capture request.
pub fn build_capture_wiring_prompt(
    project: &XoProject,
    state: Option<&XoState>,
    req: &XoCaptureRequest,
) -> (String, Option<String>) {
    let is_tw = is_request_tweeter_only(req, project);
    let safety = if is_tw {
        Some(format!(
            "D11 HARD FLOOR: tweeter-only sweep automatically starts at >= {TWEETER_MIN_SWEEP_HZ:.0} Hz (no override)."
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

/// Live Windows WASAPI Exclusive + UMIK capture entrypoint. Enforces `confirm_playback == true`.
pub fn capture_xo_measurement_live(
    store: &XoProjectStore,
    req: &XoCaptureRequest,
    dac_filter: Option<&str>,
    mic_filter: Option<&str>,
    mic_cal: Option<&MicCalibration>,
    actor: AuthorKind,
) -> Result<StoreMutation<XoCaptureResult>, String> {
    if !req.confirm_playback {
        let project = store.load_project()?;
        let state = req
            .state
            .as_deref()
            .and_then(|sid| store.load_state(sid).ok());
        let (prompt, safety) = build_capture_wiring_prompt(&project, state.as_ref(), req);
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

    // 1. Validate request semantics & safety caps before generating any audio.
    validate_capture_request(&project, state.as_ref(), req)?;
    if !req.confirm_playback {
        let (prompt, _) = build_capture_wiring_prompt(&project, state.as_ref(), req);
        return Err(format!(
            "confirm_playback=true is required to run crossover capture (setup: {prompt})"
        ));
    }

    let mut warnings = Vec::new();
    let is_tw = is_request_tweeter_only(req, &project);
    let mut effective_start_hz = req.start_hz;
    let mut tweeter_floor_clamped = false;
    if is_tw && effective_start_hz < TWEETER_MIN_SWEEP_HZ {
        tweeter_floor_clamped = true;
        warnings.push(format!(
            "D11 HARD FLOOR: clamped tweeter-only sweep start from {:.1} Hz to {:.1} Hz (no override).",
            effective_start_hz, TWEETER_MIN_SWEEP_HZ
        ));
        effective_start_hz = TWEETER_MIN_SWEEP_HZ;
    }

    let (wiring_prompt, safety_note) = build_capture_wiring_prompt(&project, state.as_ref(), req);
    if let Some(s) = safety_note {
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

    let (ref_chirp, sweep_offset_samples, left_cap, right_cap) = if req.acoustic_timing_ref {
        let chirp = generate_ref_chirp(capture_rate_hz, chirp_len, db_to_mag(req.level_dbfs) * gain);
        let sweep_offset = chirp_len + gap_len;
        let total = sweep_offset + sweep_scaled.len() + tail_len;
        let mut l = vec![0.0_f64; total];
        let mut r = vec![0.0_f64; total];
        match meas_chan {
            ExcitationChannel::Left => {
                r[..chirp_len].copy_from_slice(&chirp);
                l[sweep_offset..sweep_offset + sweep_scaled.len()].copy_from_slice(&sweep_scaled);
            }
            ExcitationChannel::Right => {
                l[..chirp_len].copy_from_slice(&chirp);
                r[sweep_offset..sweep_offset + sweep_scaled.len()].copy_from_slice(&sweep_scaled);
            }
            ExcitationChannel::Both => unreachable!(),
        }
        (Some(chirp), sweep_offset, l, r)
    } else {
        let total = sweep_scaled.len() + tail_len;
        let mut l = vec![0.0_f64; total];
        let mut r = vec![0.0_f64; total];
        match meas_chan {
            ExcitationChannel::Left => l[..sweep_scaled.len()].copy_from_slice(&sweep_scaled),
            ExcitationChannel::Right => r[..sweep_scaled.len()].copy_from_slice(&sweep_scaled),
            ExcitationChannel::Both => unreachable!(),
        }
        (None, 0usize, l, r)
    };

    let left_render = if render_rate_hz == capture_rate_hz {
        left_cap
    } else {
        resample_linear(&left_cap, capture_rate_hz, render_rate_hz)
    };
    let right_render = if render_rate_hz == capture_rate_hz {
        right_cap
    } else {
        resample_linear(&right_cap, capture_rate_hz, render_rate_hz)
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

    // 4. Deconvolve IR (with fixed-reference alignment when acoustic_timing_ref is enabled).
    let mut capture_log = Vec::new();
    let ir_len = ((0.5 * f64::from(capture_rate_hz)).round() as usize).clamp(8_192, 32_768);
    let pre_delay_samples = 2_048usize;

    let (mut ir, deconv_snr_db, broadband_thd_pct, timing_basis, acoustic_ref_channel) =
        if let Some(ref chirp) = ref_chirp {
            let search_end = (captured.samples.len())
                .min(sweep_offset_samples + (0.5 * f64::from(capture_rate_hz)) as usize);
            let t_ref_exact = detect_chirp_arrival_samples(&captured.samples[..search_end], chirp)?;
            capture_log.push(format!(
                "acoustic timing reference chirp detected at {:.3} samples ({:.3} ms)",
                t_ref_exact,
                1000.0 * t_ref_exact / f64::from(capture_rate_hz)
            ));

            // Full linear deconvolution of the sweep segment so t=0 is strictly locked to t_ref_exact!
            let rec_sweep_start = (t_ref_exact.floor() as isize + sweep_offset_samples as isize)
                .saturating_sub(pre_delay_samples as isize)
                .max(0) as usize;
            let rec_slice = &captured.samples[rec_sweep_start..];
            let deconv = deconvolve_sweep(rec_slice, &sweep, 0.5)?;
            let full_conv = linear_convolve_f64(rec_slice, &sweep.inverse_filter)?;

            // In `full_conv`, a delta at `rec_slice[idx]` appears at `idx + (sweep.len() - 1)`.
            // The exact sweep start relative to `rec_slice[0]` is:
            // `delta_start = (t_ref_exact + sweep_offset_samples) - rec_sweep_start`.
            let origin_exact = (t_ref_exact + sweep_offset_samples as f64)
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
            // Remove the sub-sample residual (`frac_samples`) so phase matches to < 0.001 ms.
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
        angle: req.angle.clone(),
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
        estimated_clock_drift_ppm: None,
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

fn is_request_tweeter_only(req: &XoCaptureRequest, project: &XoProject) -> bool {
    let dummy = ImportMappingItem {
        rew_index: 0,
        side: req.side,
        state: req.state.clone(),
        session: req.session.clone(),
        kind: req.kind,
        active_ways: req.active_ways.clone(),
        inactive_handling: req.inactive_handling,
        polarity_override: req.polarity_override.clone(),
        crossover: req.crossover.clone(),
        position: req.position.clone(),
        angle: None,
        drive: None,
        timing: None,
        gating: None,
        mounting: req.mounting,
        probe: req.probe.clone(),
        fir: req.fir.clone(),
        conditions: None,
        repeat_of: None,
    };
    is_tweeter_only_measurement(&dummy, project)
}

fn validate_capture_request(
    project: &XoProject,
    state: Option<&XoState>,
    req: &XoCaptureRequest,
) -> Result<(), String> {
    if !project.measurement.positions.contains_key(&req.position) {
        return Err(format!("unknown measurement position '{}'", req.position));
    }
    if req.active_ways.is_empty() {
        return Err("capture requires at least one active way".to_string());
    }
    for w in &req.active_ways {
        if !project.speaker.ways.contains(w) {
            return Err(format!("unknown way '{w}' in active_ways"));
        }
    }
    if !req.level_dbfs.is_finite() || req.level_dbfs > req.max_level_dbfs {
        return Err(format!(
            "sweep level_dbfs ({:.1}) exceeds max_level_dbfs cap ({:.1})",
            req.level_dbfs, req.max_level_dbfs
        ));
    }
    if !req.playback_gain_db.is_finite() || req.playback_gain_db > 0.0 {
        return Err(format!(
            "playback_gain_db ({:.1}) must be <= 0.0 dB",
            req.playback_gain_db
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
        if req.crossover.is_none() {
            return Err("null_reverse capture requires 'crossover' ID".to_string());
        }
        if req.polarity_override.is_empty() {
            return Err("null_reverse capture requires 'polarity_override'".to_string());
        }
    }
    Ok(())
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

/// Generate a high-frequency logarithmic acoustic timing reference chirp (5 kHz -> 15 kHz, Hann tapered).
fn generate_ref_chirp(sample_rate_hz: u32, len: usize, amp: f64) -> Vec<f64> {
    let fs = f64::from(sample_rate_hz);
    let f1 = 5_000.0_f64.min(0.22 * fs);
    let f2 = 15_000.0_f64.min(0.42 * fs);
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

/// Locate the exact sub-sample arrival of `chirp` inside `recorded` via FFT matched filtering
/// and quadratic peak interpolation.
fn detect_chirp_arrival_samples(recorded: &[f64], chirp: &[f64]) -> Result<f64, String> {
    if recorded.len() < chirp.len() {
        return Err("recording too short to contain acoustic timing reference chirp".to_string());
    }
    let rev_chirp: Vec<f64> = chirp.iter().rev().copied().collect();
    let corr = linear_convolve_f64(recorded, &rev_chirp)?;
    let (mut best_idx, mut best_abs) = (0usize, -1.0_f64);
    for (i, &v) in corr.iter().enumerate() {
        let a = v.abs();
        if a > best_abs {
            best_abs = a;
            best_idx = i;
        }
    }
    if best_abs < 1e-9 {
        return Err("acoustic timing reference chirp not detected in microphone signal".to_string());
    }
    let mut frac = 0.0_f64;
    if best_idx > 0 && best_idx + 1 < corr.len() {
        let y0 = corr[best_idx - 1].abs();
        let y1 = corr[best_idx].abs();
        let y2 = corr[best_idx + 1].abs();
        let denom = y0 - 2.0 * y1 + y2;
        if denom.abs() > 1e-12 {
            frac = (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5);
        }
    }
    // Matched filter peak occurs at `arrival_sample + (chirp.len() - 1)`.
    Ok((best_idx as f64 + frac) - (chirp.len() as f64 - 1.0))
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

fn resample_linear(input: &[f64], from_rate: u32, to_rate: u32) -> Vec<f64> {
    if from_rate == to_rate || input.is_empty() {
        return input.to_vec();
    }
    let ratio = f64::from(to_rate) / f64::from(from_rate);
    let out_len = ((input.len() as f64) * ratio).round() as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = (i as f64) / ratio;
        let idx = (pos.floor() as usize).min(input.len() - 1);
        let frac = pos - (idx as f64);
        let a = input[idx];
        let b = input[(idx + 1).min(input.len() - 1)];
        out.push(a + frac * (b - a));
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
