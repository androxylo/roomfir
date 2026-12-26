// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Closed-loop acoustic verification session orchestrator (SV Phase 3).
//!
//! Coordinates simultaneous playback (`audiophile-player-output-win::WasapiExclusiveSink`) and microphone capture
//! (`audiophile-player-capture::WasapiCaptureSource`) — with zero duplicated hardware I/O — across all 6 passes
//! (`Left`, `Right`, `Both` × `Bypass`, `FilterActive`), deconvolves every pass via Farina ESS,
//! applies dual `0°`/`90°` microphone calibration in the IR domain, and populates `Measurement`
//! metadata (`mic_angle_deg`, `position_label`, `active_profile_hash`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub use audiophile_player_capture::CapturedAudio;
use audiophile_player_capture::{
    CaptureSource, WasapiCaptureSource, enumerate_wasapi_capture_devices,
};
use audiophile_player_core::buffer::{InterleavedInt32Buffer, StereoF64Buffer};
use audiophile_player_core::format::{DacWireFormat, StreamSpec};
use audiophile_player_core::headroom::TrackPeakMetadata;
use audiophile_player_dsp::convolution::{
    NullConvolverFactory, PartitionedStereoConvolver, PreparedStereoIr, StereoConvolver,
    StereoConvolverFactory,
};
use audiophile_player_dsp::delay::NullChannelDelayerFactory;
use audiophile_player_dsp::pipeline::AudioPipeline;
use audiophile_player_dsp::selector::UpsamplerPolicy;
use audiophile_player_output_win::hygiene::OptimizationLevel;
use audiophile_player_output_win::sink::ZeroMixerAudioSink;
use audiophile_player_output_win::wasapi_exclusive::{
    WasapiExclusiveSink, enumerate_wasapi_render_devices, probe_wasapi_device_capabilities,
};
use realfft::RealFftPlanner;

use crate::analysis::db_to_mag;
use crate::config::VerifyConfig;
use crate::io::cal::{DualMicCalibration, MicCalibration};
use crate::io::{CalibrationState, Channel, Measurement};
use crate::measure::deconv::{DeconvolvedSweep, SweepDistortionMetrics, deconvolve_sweep};
use crate::measure::sweep::{SweepConfig, generate_exponential_sweep};

/// Which speaker channel(s) are excited during a verification pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExcitationChannel {
    Left,
    Right,
    Both,
}

/// Whether the room correction FIR filter is bypassed or active during a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassMode {
    Bypass,
    FilterActive,
}

/// Verification playback chain fidelity tier (SV §4 & §11 SV-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaybackTier {
    /// **Tier A (default):** deterministic filter-isolation path using exact FFT upsampling +
    /// `audiophile-player-dsp` UPOLS `PartitionedStereoConvolver`.
    #[default]
    TierAFilterIsolation,
    /// **Tier B (`--through-player`):** authentic full-chain path routing the capture-rate sweep
    /// through `audiophile_player`'s real `audiophile_player_dsp::pipeline::AudioPipeline` (headroom, polyphase
    /// upsampler, UPOLS stereo convolver, and TPDF/noise-shaped final `f64 -> i32` quantizer).
    TierBFullPlayerPipeline,
}

/// Configuration for a 6-pass closed-loop acoustic verification session.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub verify: VerifyConfig,
    /// Microphone orientation angle (`90.0` = vertical listening position, `0.0` = direct on-axis).
    pub mic_angle_deg: f64,
    pub position_label: String,
    /// Optional 3D microphone coordinates `[x, y, z]` in meters in the room-corner frame (Issue #8 B1).
    pub position_m: Option<[f64; 3]>,
    /// Optional 0-based pass offset inside a multi-position campaign (for progress reporting, B4).
    pub campaign_pass_offset: usize,
    /// Optional total planned passes across the multi-position campaign (e.g. `18` for 3 positions).
    pub campaign_total_passes: Option<usize>,
    /// Content hash of the room filter profile active during `FilterActive` passes (ULTIMATE §12.3).
    pub active_profile_hash: Option<String>,
    /// Playback gain shift (dB, `<= 0.0`, default `-3.0` matching `audiophile_player` headroom)
    /// applied identically to BOTH Bypass and FilterActive passes and recorded in the report.
    pub playback_gain_db: f64,
    /// Post-sweep acoustic decay capture tail in seconds (default `0.75` s).
    pub tail_s: f64,
    /// Playback rendering tier (Tier A filter isolation vs Tier B full `AudioPipeline`).
    pub playback_tier: PlaybackTier,
    /// Post-capture clip guard (H2, default `true`): reject any pass whose recorded microphone
    /// stream clips (`clipped_samples > 0 || peak_abs >= 0.9999`) so overloaded captures never
    /// feed into filter design or pass verification.
    pub reject_clipped_capture: bool,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            verify: VerifyConfig::default(),
            mic_angle_deg: 90.0,
            position_label: "listening_position".to_string(),
            position_m: None,
            campaign_pass_offset: 0,
            campaign_total_passes: None,
            active_profile_hash: None,
            playback_gain_db: -3.0,
            tail_s: 0.75,
            playback_tier: PlaybackTier::TierAFilterIsolation,
            reject_clipped_capture: true,
        }
    }
}

/// One completed, deconvolved, and calibrated measurement pass.
#[derive(Debug, Clone)]
pub struct CapturedPass {
    pub excitation: ExcitationChannel,
    pub mode: PassMode,
    pub measurement: Measurement,
    pub lag_samples: isize,
    pub lag_ms: f64,
    pub distortion: SweepDistortionMetrics,
    /// Peak absolute digital playback sample sent to the DAC during this pass (`<= 1.0`).
    pub playback_peak_abs: f64,
    pub playback_clipped_samples: usize,
}

/// Complete 6-pass acoustic self-verification session output.
#[derive(Debug, Clone)]
pub struct CapturedSession {
    pub dac_name: String,
    pub mic_name: String,
    pub playback_tier: PlaybackTier,
    pub render_rate_hz: u32,
    pub capture_rate_hz: u32,
    pub mic_angle_deg: f64,
    pub cal_source_name: Option<String>,
    pub cal_content_hash: Option<String>,
    pub playback_gain_db: f64,
    pub active_profile_hash: Option<String>,
    pub left_bypass: CapturedPass,
    pub right_bypass: CapturedPass,
    pub both_bypass: CapturedPass,
    pub left_active: CapturedPass,
    pub right_active: CapturedPass,
    pub both_active: CapturedPass,
}

/// One physical microphone position's complete 6-pass verification capture paired with its
/// recorded coordinates (Issue #8, Workstream B2).
#[derive(Debug, Clone)]
pub struct PositionCapture {
    pub position_label: String,
    /// Actual confirmed 3D microphone coordinates `[x, y, z]` in meters in the room-corner frame.
    pub position_m: Option<[f64; 3]>,
    pub session: CapturedSession,
}

/// Multi-position measurement campaign container generalizing a single 6-pass [`CapturedSession`]
/// to `1..N` physical microphone positions (Issue #8, Workstream B2).
#[derive(Debug, Clone, Default)]
pub struct CaptureCampaign {
    pub positions: Vec<PositionCapture>,
}

impl CaptureCampaign {
    /// Wrap a single-position [`CapturedSession`] as a backward-compatible length-1 campaign.
    pub fn single(session: CapturedSession) -> Self {
        let label = session
            .left_bypass
            .measurement
            .position_label
            .clone()
            .unwrap_or_else(|| "listening_position".to_string());
        let pos_m = session.left_bypass.measurement.position_m;
        Self {
            positions: vec![PositionCapture {
                position_label: label,
                position_m: pos_m,
                session,
            }],
        }
    }

    /// Append one confirmed position capture to the campaign.
    pub fn push_position(&mut self, capture: PositionCapture) {
        self.positions.push(capture);
    }

    /// Total number of 6-pass sweeps captured across all positions (`positions.len() * 6`).
    pub fn total_passes(&self) -> usize {
        self.positions.len() * 6
    }

    /// Collect all bypass-mode L/R measurements across every captured position into a [`crate::io::MeasurementSet`]
    /// so `design_stereo_filters` can perform coordinate-weighted multi-position averaging.
    pub fn to_bypass_measurement_set(&self) -> crate::io::MeasurementSet {
        let mut left = Vec::with_capacity(self.positions.len());
        let mut right = Vec::with_capacity(self.positions.len());
        for p in &self.positions {
            let mut l = p.session.left_bypass.measurement.clone();
            l.position_label = Some(p.position_label.clone());
            l.position_m = p.position_m.or(l.position_m);
            left.push(l);
            let mut r = p.session.right_bypass.measurement.clone();
            r.position_label = Some(p.position_label.clone());
            r.position_m = p.position_m.or(r.position_m);
            right.push(r);
        }
        crate::io::MeasurementSet {
            left,
            right,
            unassigned: Vec::new(),
        }
    }

    /// Collect all active-filter L/R measurements across every captured position.
    pub fn to_active_measurement_set(&self) -> crate::io::MeasurementSet {
        let mut left = Vec::with_capacity(self.positions.len());
        let mut right = Vec::with_capacity(self.positions.len());
        for p in &self.positions {
            let mut l = p.session.left_active.measurement.clone();
            l.position_label = Some(p.position_label.clone());
            l.position_m = p.position_m.or(l.position_m);
            left.push(l);
            let mut r = p.session.right_active.measurement.clone();
            r.position_label = Some(p.position_label.clone());
            r.position_m = p.position_m.or(r.position_m);
            right.push(r);
        }
        crate::io::MeasurementSet {
            left,
            right,
            unassigned: Vec::new(),
        }
    }
}

/// Enumerate active WASAPI Exclusive playback DAC endpoints via `audiophile-player-output-win`.
pub fn list_render_devices() -> Result<Vec<String>, String> {
    enumerate_wasapi_render_devices()
        .map(|devs| devs.into_iter().map(|d| d.friendly_name).collect())
        .map_err(|e| format!("failed to enumerate WASAPI render devices: {e}"))
}

/// Enumerate active WASAPI capture microphone endpoints via `audiophile-player-capture`.
pub fn list_capture_devices() -> Result<Vec<String>, String> {
    enumerate_wasapi_capture_devices()
        .map(|devs| devs.into_iter().map(|d| d.friendly_name).collect())
        .map_err(|e| format!("failed to enumerate WASAPI capture devices: {e}"))
}

/// Hardware-abstracted simultaneous stereo playback + mono capture transceiver.
pub trait AcousticTransceiver {
    fn device_names(&self) -> (String, String);
    fn capture_rate_hz(&self) -> u32;
    fn play_and_capture(
        &mut self,
        left_at_render: &[f64],
        right_at_render: &[f64],
        render_rate_hz: u32,
        record_duration_s: f64,
        stop_flag: &AtomicBool,
    ) -> Result<CapturedAudio, String>;

    /// Optional single-stream continuous capture across all 6 passes so live hardware DACs open
    /// once (avoiding inter-pass USB unmute/clock-lock transients) and preserve a shared clock
    /// across L/R passes for accurate T6 inter-channel arrival timing.
    ///
    /// Returns `Ok(Some((full_capture, pass_start_s)))` when supported, or `Ok(None)` to fall back
    /// to independent per-pass [`Self::play_and_capture`] calls.
    fn play_and_capture_continuous(
        &mut self,
        _passes: &[(&[f64], &[f64])],
        _render_rate_hz: u32,
        _gap_s: f64,
        _stop_flag: &AtomicBool,
    ) -> Result<Option<(CapturedAudio, Vec<f64>)>, String> {
        Ok(None)
    }

    /// Whether per-pass [`Self::play_and_capture`] preserves a deterministic sample-locked clock
    /// across independent passes (true for simulators, false for per-pass OS hardware sleep).
    fn has_locked_per_pass_clock(&self) -> bool {
        false
    }

    /// Expected leading silence + capture pre-roll offset in seconds before playback sample 0
    /// reaches the microphone stream (e.g., 1.55 s for `WasapiHardwareTransceiver`, E2-2, E3-9).
    /// Required (no silent 0.0 default) so wrapper transceivers cannot forget to forward it.
    fn lead_offset_s(&self) -> f64;

    /// Negotiated hardware render sample rate in Hz, when the transceiver locks to a fixed
    /// playback rate (such as WASAPI Exclusive). `None` means the transceiver adapts to any rate.
    fn negotiated_render_rate_hz(&self) -> Option<u32> {
        None
    }
}

/// Refuse live convolution when the DAC's negotiated exclusive rate differs from the FIR's
/// designed sample rate (otherwise every correction feature shifts in frequency).
pub fn ensure_render_rate_matches_fir(render_rate_hz: u32, fir_rate_hz: u32) -> Result<(), String> {
    if render_rate_hz != fir_rate_hz {
        return Err(format!(
            "negotiated DAC exclusive rate ({render_rate_hz} Hz) does not match profile FIR rate ({fir_rate_hz} Hz); \
             choose a DAC/driver that supports {fir_rate_hz} Hz in Exclusive mode or check Windows Sound settings / the DAC driver control panel"
        ));
    }
    Ok(())
}

/// Refuse live optimization when the DAC's negotiated exclusive rate is not one of the two
/// native 8fS FIR rates (`352_800` or `384_000` Hz).
pub fn ensure_render_rate_is_8fs(render_rate_hz: u32) -> Result<(), String> {
    if !crate::TARGET_RATES_HZ.contains(&render_rate_hz) {
        return Err(format!(
            "negotiated DAC exclusive rate ({render_rate_hz} Hz) is not a supported 8fS FIR rate ({} or {} Hz); \
             choose a DAC/driver that supports 352.8/384 kHz in Exclusive mode or check Windows Sound settings / the DAC driver control panel",
            crate::TARGET_RATES_HZ[0],
            crate::TARGET_RATES_HZ[1]
        ));
    }
    Ok(())
}

/// Validate that a hardware capture duration fits cleanly within `audiophile-player-capture`'s 120 s hard limit
/// instead of silently truncating tail passes (SES2).
pub fn validate_hardware_capture_duration(total_play_s: f64, margin_s: f64) -> Result<f64, String> {
    let cap_dur = total_play_s + margin_s;
    if !cap_dur.is_finite() || cap_dur <= 0.0 {
        return Err(format!("invalid capture duration {cap_dur:.2} s"));
    }
    if cap_dur > 120.0 {
        return Err(format!(
            "hardware capture duration ({cap_dur:.1} s = {total_play_s:.1} s playback + {margin_s:.1} s margin) exceeds 120.0 s capture limit; shorten sweep_duration_s or tail_s"
        ));
    }
    Ok(cap_dur)
}

/// Live Windows hardware transceiver reusing `audiophile-player-output-win::WasapiExclusiveSink` (DAC render)
/// and `audiophile-player-capture::WasapiCaptureSource` (UMIK-1 / microphone capture) with zero duplicated COM.
pub struct WasapiHardwareTransceiver {
    sink: WasapiExclusiveSink,
    capture: WasapiCaptureSource,
    dac_name: String,
    wire_format: DacWireFormat,
    render_rate_hz: u32,
}

impl WasapiHardwareTransceiver {
    /// Open both the exclusive-mode DAC and native-rate capture microphone.
    pub fn open(
        dac_filter: Option<&str>,
        mic_filter: Option<&str>,
        preferred_render_rate_hz: u32,
    ) -> Result<Self, String> {
        let sink = WasapiExclusiveSink::open_best(dac_filter, OptimizationLevel::High)
            .map_err(|e| format!("failed to open WASAPI Exclusive DAC: {e}"))?;
        let dac_name = sink.device().friendly_name.clone();
        let caps = probe_wasapi_device_capabilities(sink.device(), Some(preferred_render_rate_hz))
            .map_err(|e| format!("failed to probe DAC capabilities for '{dac_name}': {e}"))?;
        let target = if preferred_render_rate_hz == 352_800 {
            caps.target_for_352800
                .or(caps.target_for_384000)
                .ok_or_else(|| {
                    format!("DAC '{dac_name}' supports no compatible exclusive PCM format")
                })?
        } else {
            caps.target_for_384000
                .or(caps.target_for_352800)
                .ok_or_else(|| {
                    format!("DAC '{dac_name}' supports no compatible exclusive PCM format")
                })?
        };
        let render_rate_hz = target.sample_rate_hz;
        let wire_format = target.wire_format;
        let capture = WasapiCaptureSource::open(mic_filter)
            .map_err(|e| format!("failed to open WASAPI capture microphone: {e}"))?;

        Ok(Self {
            sink,
            capture,
            dac_name,
            wire_format,
            render_rate_hz,
        })
    }

    pub fn render_rate_hz(&self) -> u32 {
        self.render_rate_hz
    }

    pub fn dac_stop_handle(&self) -> Arc<AtomicBool> {
        self.sink.stop_handle()
    }
}

impl AcousticTransceiver for WasapiHardwareTransceiver {
    fn device_names(&self) -> (String, String) {
        (
            self.dac_name.clone(),
            self.capture.device_name().to_string(),
        )
    }

    fn capture_rate_hz(&self) -> u32 {
        self.capture.sample_rate_hz()
    }

    fn negotiated_render_rate_hz(&self) -> Option<u32> {
        Some(self.render_rate_hz)
    }

    fn lead_offset_s(&self) -> f64 {
        // 1.20 s DAC warm-up lead silence + 0.35 s capture pre-roll (E2-2).
        1.55
    }

    fn play_and_capture(
        &mut self,
        left_at_render: &[f64],
        right_at_render: &[f64],
        render_rate_hz: u32,
        record_duration_s: f64,
        stop_flag: &AtomicBool,
    ) -> Result<CapturedAudio, String> {
        if render_rate_hz != self.render_rate_hz {
            return Err(format!(
                "render rate mismatch: pass expects {render_rate_hz} Hz, DAC negotiated {} Hz",
                self.render_rate_hz
            ));
        }
        // Prepend 1.2 s leading silence (USB DAC clock-lock / relay unmute warm-up) + 0.4 s trailing silence.
        let lead_frames = ((1.2 * f64::from(render_rate_hz)).round() as usize).max(1);
        let trail_frames = ((0.4 * f64::from(render_rate_hz)).round() as usize).max(1);
        let n = left_at_render.len().min(right_at_render.len());
        let mut frames = Vec::with_capacity(lead_frames + n + trail_frames);
        frames.resize(lead_frames, [0_i32, 0_i32]);
        let scale = 2_147_483_647.0_f64;
        for i in 0..n {
            let l = (left_at_render[i].clamp(-1.0, 1.0) * scale).round() as i32;
            let r = (right_at_render[i].clamp(-1.0, 1.0) * scale).round() as i32;
            frames.push([l, r]);
        }
        frames.resize(frames.len() + trail_frames, [0_i32, 0_i32]);
        let actual_play_s = (frames.len() as f64) / f64::from(render_rate_hz);
        let pcm = InterleavedInt32Buffer {
            sample_rate_hz: render_rate_hz,
            frames,
        };

        // Start capture well ahead (350 ms pre-roll) and record past the full playback duration + room tail.
        let cap_dur =
            validate_hardware_capture_duration(actual_play_s.max(record_duration_s + 1.2), 0.8)?;
        let wire_fmt = self.wire_format;
        let dac_stop = self.sink.stop_handle();
        let sink = &mut self.sink;
        let capture = &mut self.capture;
        let watchdog_dur = Duration::from_secs_f64(actual_play_s + 6.0);

        let done = AtomicBool::new(false);
        let done_ref = &done;
        let res = thread::scope(|s| {
            let dac_stop_watch = Arc::clone(&dac_stop);
            // SES1 + SES7: mirror session stop_flag + bounded playback watchdog into WASAPI sink.
            let watch_handle = s.spawn(move || {
                let start = Instant::now();
                while !done_ref.load(Ordering::Acquire) {
                    if stop_flag.load(Ordering::Relaxed) || start.elapsed() > watchdog_dur {
                        dac_stop_watch.store(true, Ordering::SeqCst);
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            });
            let cap_handle = s.spawn(move || capture.record(cap_dur, stop_flag));
            thread::sleep(Duration::from_millis(350));
            let play_res: Result<(), String> = if stop_flag.load(Ordering::Relaxed) {
                Err("WASAPI exclusive playback aborted by stop_flag".to_string())
            } else {
                sink.arm();
                sink.play_full_memory(&pcm, wire_fmt)
                    .map(|_| ())
                    .map_err(|e| format!("WASAPI exclusive playback failed: {e}"))
            };
            done.store(true, Ordering::Release);
            let _ = watch_handle.join();
            let cap_res = cap_handle
                .join()
                .map_err(|_| "capture thread panicked".to_string())?;
            play_res?;
            cap_res.map_err(|e| format!("WASAPI microphone capture failed: {e}"))
        });
        thread::sleep(Duration::from_millis(250));
        res
    }

    fn play_and_capture_continuous(
        &mut self,
        passes: &[(&[f64], &[f64])],
        render_rate_hz: u32,
        gap_s: f64,
        stop_flag: &AtomicBool,
    ) -> Result<Option<(CapturedAudio, Vec<f64>)>, String> {
        if render_rate_hz != self.render_rate_hz {
            return Err(format!(
                "render rate mismatch: passes expect {render_rate_hz} Hz, DAC negotiated {} Hz",
                self.render_rate_hz
            ));
        }
        let sr_f = f64::from(render_rate_hz);
        // 1.5 s leading silence ensures USB DAC (e.g. Schiit Unison 384) completes clock-lock & unmute
        // before Pass 0 begins; single open eliminates inter-pass relay clicks and locks L/R timing!
        let lead_frames = (1.5 * sr_f).round() as usize;
        let gap_frames = (gap_s.max(0.5) * sr_f).round() as usize;
        let trail_frames = (1.0 * sr_f).round() as usize;

        let total_audio_frames: usize = passes.iter().map(|(l, r)| l.len().min(r.len())).sum();
        let total_frames = lead_frames
            + total_audio_frames
            + gap_frames * passes.len().saturating_sub(1)
            + trail_frames;
        let total_play_s = (total_frames as f64) / sr_f;
        // SES2: validate upfront instead of silently truncating at 119 s!
        let cap_dur = validate_hardware_capture_duration(total_play_s, 1.2)?;

        let mut frames = Vec::with_capacity(total_frames);
        frames.resize(lead_frames, [0_i32, 0_i32]);

        let mut pass_start_s = Vec::with_capacity(passes.len());
        let scale = 2_147_483_647.0_f64;
        for (idx, (left, right)) in passes.iter().enumerate() {
            pass_start_s.push((frames.len() as f64) / sr_f);
            let n = left.len().min(right.len());
            for i in 0..n {
                let l = (left[i].clamp(-1.0, 1.0) * scale).round() as i32;
                let r = (right[i].clamp(-1.0, 1.0) * scale).round() as i32;
                frames.push([l, r]);
            }
            if idx + 1 < passes.len() {
                frames.resize(frames.len() + gap_frames, [0_i32, 0_i32]);
            }
        }
        frames.resize(frames.len() + trail_frames, [0_i32, 0_i32]);

        let pcm = InterleavedInt32Buffer {
            sample_rate_hz: render_rate_hz,
            frames,
        };
        let wire_fmt = self.wire_format;
        let dac_stop = self.sink.stop_handle();
        let sink = &mut self.sink;
        let capture = &mut self.capture;
        let watchdog_dur = Duration::from_secs_f64(total_play_s + 8.0);

        let done = AtomicBool::new(false);
        let done_ref = &done;
        let captured = thread::scope(|s| {
            let dac_stop_watch = Arc::clone(&dac_stop);
            // SES1 + SES7: mirror session stop_flag + bounded watchdog into the DAC sink.
            let watch_handle = s.spawn(move || {
                let start = Instant::now();
                while !done_ref.load(Ordering::Acquire) {
                    if stop_flag.load(Ordering::Relaxed) || start.elapsed() > watchdog_dur {
                        dac_stop_watch.store(true, Ordering::SeqCst);
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            });
            let cap_handle = s.spawn(move || capture.record(cap_dur, stop_flag));
            thread::sleep(Duration::from_millis(350));
            let play_res: Result<(), String> = if stop_flag.load(Ordering::Relaxed) {
                Err("WASAPI exclusive continuous playback aborted by stop_flag".to_string())
            } else {
                sink.arm();
                sink.play_full_memory(&pcm, wire_fmt)
                    .map(|_| ())
                    .map_err(|e| format!("WASAPI exclusive playback failed: {e}"))
            };
            done.store(true, Ordering::Release);
            let _ = watch_handle.join();
            let cap_res = cap_handle
                .join()
                .map_err(|_| "capture thread panicked".to_string())?;
            play_res?;
            cap_res.map_err(|e| format!("WASAPI microphone capture failed: {e}"))
        })?;

        Ok(Some((captured, pass_start_s)))
    }
}

/// Deterministic hardware-free room simulator implementing [`AcousticTransceiver`] for automated
/// TDD verification and offline `--simulate-mdat` dry-runs.
#[derive(Debug, Clone)]
pub struct SimulatedRoomTransceiver {
    pub sample_rate_hz: u32,
    pub room_ir_left: Vec<f64>,
    pub room_ir_right: Vec<f64>,
    /// Optional simulated microphone response error (baked into capture so cal must remove it).
    pub mic_error_cal: Option<MicCalibration>,
    /// Simulated unknown loop latency in capture-rate samples.
    pub loop_latency_samples: usize,
    /// Optional simulated hardware lead silence + capture pre-roll in seconds (mirrors WASAPI's
    /// 1.55 s warm-up/pre-roll for acoustic timing-ref regression tests, E2-2).
    pub lead_silence_s: f64,
    /// Optional simulated quadratic (H2) and cubic (H3) distortion coefficients.
    pub h2_coeff: f64,
    pub h3_coeff: f64,
    /// Optional artificial clipping multiplier (`> 1.0` forces overs in capture).
    pub capture_gain: f64,
    /// Optional fixed negotiated DAC render rate in Hz (for simulating non-8fS or rate-mismatched
    /// hardware DACs in automated tests). `None` adapts to any requested render rate.
    pub negotiated_render_rate_hz: Option<u32>,
    /// When `true` (used by `--simulate-seed`), auto-scales simulated captures to peak `0.85` so
    /// peak-normalized synthetic IRs do not trip the real-microphone clip guard.
    pub auto_scale_sim: bool,
}

impl SimulatedRoomTransceiver {
    pub fn new(sample_rate_hz: u32, room_ir_left: Vec<f64>, room_ir_right: Vec<f64>) -> Self {
        Self {
            sample_rate_hz,
            room_ir_left,
            room_ir_right,
            mic_error_cal: None,
            loop_latency_samples: 512,
            lead_silence_s: 0.0,
            h2_coeff: 0.0,
            h3_coeff: 0.0,
            capture_gain: 1.0,
            negotiated_render_rate_hz: None,
            auto_scale_sim: false,
        }
    }

    /// Enable opt-in auto-scaling for `--simulate-seed` offline simulations.
    pub fn with_auto_scale_sim(mut self, enabled: bool) -> Self {
        self.auto_scale_sim = enabled;
        self
    }

    /// Lock this simulated transceiver to a fixed negotiated DAC render rate (e.g. `192_000` Hz)
    /// to test rate-mismatch rejection without live hardware.
    pub fn with_negotiated_render_rate(mut self, rate_hz: u32) -> Self {
        self.negotiated_render_rate_hz = Some(rate_hz);
        self
    }
}

impl AcousticTransceiver for SimulatedRoomTransceiver {
    fn device_names(&self) -> (String, String) {
        (
            "Simulated DAC (loopback)".to_string(),
            "Simulated measurement mic (loopback)".to_string(),
        )
    }

    fn capture_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    fn negotiated_render_rate_hz(&self) -> Option<u32> {
        self.negotiated_render_rate_hz
    }

    fn play_and_capture(
        &mut self,
        left_at_render: &[f64],
        right_at_render: &[f64],
        render_rate_hz: u32,
        record_duration_s: f64,
        stop_flag: &AtomicBool,
    ) -> Result<CapturedAudio, String> {
        if stop_flag.load(Ordering::Relaxed) {
            return Err("measurement session aborted by stop_flag".to_string());
        }
        // Resample render-rate stereo buffers cleanly down to capture_rate_hz via exact FFT rate conversion.
        let l_cap = resample_fft_exact(left_at_render, render_rate_hz, self.sample_rate_hz)?;
        let r_cap = resample_fft_exact(right_at_render, render_rate_hz, self.sample_rate_hz)?;

        let yl = linear_convolve_f64(&l_cap, &self.room_ir_left)?;
        let yr = linear_convolve_f64(&r_cap, &self.room_ir_right)?;
        let sum_len = yl.len().max(yr.len());
        let mut mono = vec![0.0_f64; sum_len];
        for (i, slot) in mono.iter_mut().enumerate() {
            let s = yl.get(i).copied().unwrap_or(0.0) + yr.get(i).copied().unwrap_or(0.0);
            let nl = s + self.h2_coeff * s * s + self.h3_coeff * s * s * s;
            *slot = nl * self.capture_gain;
        }

        if let Some(ref mic_err) = self.mic_error_cal {
            // Invert the sign so applying `mic_err` later cancels this simulated mic coloration!
            let baked = MicCalibration {
                source_name: mic_err.source_name.clone(),
                sensitivity_db: mic_err.sensitivity_db,
                freqs_hz: mic_err.freqs_hz.clone(),
                gain_db: mic_err.gain_db.iter().map(|g| -*g).collect(),
                phase_deg: mic_err
                    .phase_deg
                    .as_ref()
                    .map(|p| p.iter().map(|v| -*v).collect()),
            };
            mono = baked.apply_to_ir(&mono, self.sample_rate_hz)?;
        }

        let lead_samples =
            (self.lead_silence_s.max(0.0) * f64::from(self.sample_rate_hz)).round() as usize;
        let total_offset = self.loop_latency_samples + lead_samples;
        let target_len = ((record_duration_s * f64::from(self.sample_rate_hz)).ceil() as usize
            + lead_samples)
            .max(total_offset + mono.len());
        let mut rec = vec![0.0_f64; target_len];
        let copy_len = mono.len().min(target_len.saturating_sub(total_offset));
        rec[total_offset..total_offset + copy_len].copy_from_slice(&mono[..copy_len]);

        let mut peak_abs = rec.iter().map(|s| s.abs()).fold(0.0_f64, f64::max);
        let mut clipped_samples = 0usize;
        if self.auto_scale_sim {
            if peak_abs >= 0.9 {
                let scale = 0.85 / peak_abs;
                for s in &mut rec {
                    *s *= scale;
                }
                peak_abs = 0.85;
            }
        } else {
            for &s in &rec {
                if s.abs() >= 0.9999 {
                    clipped_samples += 1;
                }
            }
        }

        Ok(CapturedAudio {
            device_name: "Simulated measurement mic (loopback)".to_string(),
            sample_rate_hz: self.sample_rate_hz,
            source_channels: 1,
            samples: rec,
            peak_abs,
            clipped_samples,
            discontinuities: 0,
            position_label: None,
            position_m: None,
        })
    }

    fn has_locked_per_pass_clock(&self) -> bool {
        true
    }

    fn lead_offset_s(&self) -> f64 {
        self.lead_silence_s.max(0.0)
    }
}

struct PreparedIrFactory {
    ir: Arc<PreparedStereoIr>,
}

impl StereoConvolverFactory for PreparedIrFactory {
    fn create_for_rate(&self, target_rate_hz: u32) -> Result<Box<dyn StereoConvolver>, String> {
        if target_rate_hz != self.ir.sample_rate_hz {
            return Err(format!(
                "Tier B AudioPipeline rate mismatch: pipeline target {target_rate_hz} Hz != FIR {} Hz",
                self.ir.sample_rate_hz
            ));
        }
        Ok(Box::new(PartitionedStereoConvolver::new(Arc::clone(
            &self.ir,
        ))))
    }
}

/// Run a complete 6-pass (`L`, `R`, `Both` × `Bypass`, `FilterActive`) closed-loop acoustic
/// verification session using either Tier A UPOLS filter isolation (`audiophile-player-dsp`) or Tier B full-chain
/// `audiophile_player` rendering (`audiophile_player_dsp::pipeline::AudioPipeline`).
pub fn run_verification_session<T: AcousticTransceiver>(
    transceiver: &mut T,
    filter_left_8fs: &[f64],
    filter_right_8fs: &[f64],
    render_rate_hz: u32,
    dual_cal: &DualMicCalibration,
    cfg: &SessionConfig,
    stop_flag: &AtomicBool,
) -> Result<CapturedSession, String> {
    cfg.verify.validate()?;
    if let Some(neg_rate) = transceiver.negotiated_render_rate_hz() {
        ensure_render_rate_matches_fir(neg_rate, render_rate_hz)?;
    }
    if !cfg.playback_gain_db.is_finite()
        || cfg.playback_gain_db > 0.0
        || cfg.playback_gain_db < -40.0
    {
        return Err(format!(
            "invalid session playback_gain_db={} (must be in [-40, 0])",
            cfg.playback_gain_db
        ));
    }

    let capture_rate_hz = transceiver.capture_rate_hz();
    let (dac_name, mut mic_name) = transceiver.device_names();
    let prepared_ir = Arc::new(PreparedStereoIr::from_stereo_ir(
        "verify-active-fir",
        render_rate_hz,
        filter_left_8fs,
        filter_right_8fs,
    )?);

    // Generate ESS starting 25% below `sweep_start_hz` (floor 15 Hz) so the fade-in taper never
    // rolls off the lowest analyzed bin at `sweep_start_hz` (T1 Fresnel-free down to 20 Hz!).
    let start_hz = (cfg.verify.sweep_start_hz * 0.75).max(15.0);
    let end_hz = cfg
        .verify
        .sweep_end_hz
        .min(0.45 * f64::from(capture_rate_hz));
    let sweep = generate_exponential_sweep(SweepConfig {
        sample_rate_hz: capture_rate_hz,
        start_hz,
        end_hz,
        duration_s: cfg.verify.sweep_duration_s,
        level_dbfs: cfg.verify.sweep_level_dbfs,
    })?;

    // Tier B full-chain setup: build real `AudioPipeline` (upsampler + headroom + UPOLS + quantizer)
    // and lock both Bypass and FilterActive to the exact same `HeadroomDecision` (SV §3 & §4).
    let tier_b_state = if cfg.playback_tier == PlaybackTier::TierBFullPlayerPipeline {
        let active_pipe = AudioPipeline::with_factories(
            UpsamplerPolicy::default(),
            Box::new(PreparedIrFactory {
                ir: Arc::clone(&prepared_ir),
            }),
            Box::new(NullChannelDelayerFactory),
        )?;
        let bypass_pipe = AudioPipeline::with_factories(
            UpsamplerPolicy::default(),
            Box::new(NullConvolverFactory),
            Box::new(NullChannelDelayerFactory),
        )?;
        let spec = StreamSpec {
            sample_rate_hz: capture_rate_hz,
            channels: 2,
            bits_per_sample: 24,
        };
        let probe = active_pipe.start_track(spec, &TrackPeakMetadata::default(), false)?;
        let out_rate = probe.report().output_rate_hz;
        if out_rate != render_rate_hz {
            return Err(format!(
                "Tier B AudioPipeline output rate ({out_rate} Hz) != render rate ({render_rate_hz} Hz)"
            ));
        }
        let locked_headroom = probe.report().headroom.clone();
        let extra_lat_s = (probe.report().upsampler_latency_samples as f64) / f64::from(out_rate);
        Some((active_pipe, bypass_pipe, spec, locked_headroom, extra_lat_s))
    } else {
        None
    };

    let effective_playback_gain_db = match tier_b_state.as_ref() {
        Some((_, _, _, hr, _)) => hr.total_gain_db(),
        None => cfg.playback_gain_db,
    };
    let gain_lin = db_to_mag(effective_playback_gain_db);

    // Tier A pre-upsamples excitation sweep once to render_rate_hz with recorded playback headroom gain.
    let sweep_render = if tier_b_state.is_none() {
        let mut s = resample_fft_exact(&sweep.samples, capture_rate_hz, render_rate_hz)?;
        for v in &mut s {
            *v *= gain_lin;
        }
        s
    } else {
        Vec::new()
    };
    let extra_tier_b_s = tier_b_state.as_ref().map(|t| t.4).unwrap_or(0.0);
    let record_duration_s = cfg.verify.sweep_duration_s + cfg.tail_s + extra_tier_b_s;

    let selected_cal = dual_cal.select_for_angle(Some(cfg.mic_angle_deg)).cloned();
    let cal_source_name = selected_cal.as_ref().map(|c| c.source_name.clone());
    let cal_content_hash = selected_cal.as_ref().map(MicCalibration::content_hash);

    let pass_specs: [(ExcitationChannel, PassMode); 6] = [
        (ExcitationChannel::Left, PassMode::Bypass),
        (ExcitationChannel::Right, PassMode::Bypass),
        (ExcitationChannel::Both, PassMode::Bypass),
        (ExcitationChannel::Left, PassMode::FilterActive),
        (ExcitationChannel::Right, PassMode::FilterActive),
        (ExcitationChannel::Both, PassMode::FilterActive),
    ];

    // Pre-render all 6 stereo excitation buffers so live hardware can stream them in one continuous
    // WASAPI Exclusive open (zero inter-pass USB DAC unmute transients, sample-locked L/R timing).
    let mut rendered: Vec<(Vec<f64>, Vec<f64>, f64, usize)> = Vec::with_capacity(6);
    for &(excitation, mode) in &pass_specs {
        if stop_flag.load(Ordering::Relaxed) {
            return Err("verification session stopped by user".to_string());
        }
        let (buf_l, buf_r) = if let Some((
            ref active_pipe,
            ref bypass_pipe,
            spec,
            ref locked_hr,
            _,
        )) = tier_b_state
        {
            let n_c = sweep.samples.len();
            let in_l = match excitation {
                ExcitationChannel::Left | ExcitationChannel::Both => sweep.samples.clone(),
                ExcitationChannel::Right => vec![0.0_f64; n_c],
            };
            let in_r = match excitation {
                ExcitationChannel::Right | ExcitationChannel::Both => sweep.samples.clone(),
                ExcitationChannel::Left => vec![0.0_f64; n_c],
            };
            let pipe = match mode {
                PassMode::FilterActive => active_pipe,
                PassMode::Bypass => bypass_pipe,
            };
            let mut sess = pipe.start_track(spec, &TrackPeakMetadata::default(), false)?;
            sess.set_fixed_headroom(locked_hr.clone());
            let mut pcm = sess.process_block(StereoF64Buffer {
                sample_rate_hz: capture_rate_hz,
                left: in_l,
                right: in_r,
            })?;
            let tail_pcm = sess.flush()?;
            pcm.frames.extend_from_slice(&tail_pcm.frames);
            let inv_i32 = 1.0 / 2_147_483_647.0_f64;
            let mut out_l = Vec::with_capacity(pcm.frames.len());
            let mut out_r = Vec::with_capacity(pcm.frames.len());
            for [li, ri] in pcm.frames {
                out_l.push((f64::from(li) * inv_i32).clamp(-1.0, 1.0));
                out_r.push((f64::from(ri) * inv_i32).clamp(-1.0, 1.0));
            }
            (out_l, out_r)
        } else {
            let n_r = sweep_render.len();
            let mut bl = match excitation {
                ExcitationChannel::Left | ExcitationChannel::Both => sweep_render.clone(),
                ExcitationChannel::Right => vec![0.0_f64; n_r],
            };
            let mut br = match excitation {
                ExcitationChannel::Right | ExcitationChannel::Both => sweep_render.clone(),
                ExcitationChannel::Left => vec![0.0_f64; n_r],
            };

            if mode == PassMode::FilterActive {
                let mut conv = PartitionedStereoConvolver::new(Arc::clone(&prepared_ir));
                let out = conv.process_block(StereoF64Buffer {
                    sample_rate_hz: render_rate_hz,
                    left: bl,
                    right: br,
                })?;
                let tail = conv.flush()?;
                bl = out.left;
                bl.extend_from_slice(&tail.left);
                br = out.right;
                br.extend_from_slice(&tail.right);
            }
            (bl, br)
        };

        let mut playback_peak_abs = 0.0_f64;
        let mut playback_clipped_samples = 0usize;
        for (&l, &r) in buf_l.iter().zip(buf_r.iter()) {
            let p = l.abs().max(r.abs());
            if p > playback_peak_abs {
                playback_peak_abs = p;
            }
            if p >= 0.9999 {
                playback_clipped_samples += 1;
            }
        }
        // SES3 + SES8: refuse to play a pass that would digitally clip the DAC!
        if playback_peak_abs > 1.0 || playback_clipped_samples > 0 {
            return Err(format!(
                "pre-playback clip guard tripped on {:?}/{:?}: peak={playback_peak_abs:.4} ({playback_clipped_samples} clipped samples); lower sweep_level_dbfs or playback_gain_db before playback",
                excitation, mode
            ));
        }
        rendered.push((buf_l, buf_r, playback_peak_abs, playback_clipped_samples));
    }

    let inv_gain = 1.0 / gain_lin;
    let cap_sr_f = f64::from(capture_rate_hz);
    let pass_refs: Vec<(&[f64], &[f64])> = rendered
        .iter()
        .map(|(l, r, _, _)| (l.as_slice(), r.as_slice()))
        .collect();

    // Capture either via a single continuous hardware stream (preferred on live WASAPI) or per-pass fallback.
    let gap_s = cfg.tail_s.max(1.0);
    let continuous =
        transceiver.play_and_capture_continuous(&pass_refs, render_rate_hz, gap_s, stop_flag)?;

    let mut per_pass_captures: Vec<(CapturedAudio, Option<isize>)> = Vec::with_capacity(6);
    if let Some((full_cap, pass_start_s)) = continuous {
        mic_name = full_cap.device_name.clone();
        if pass_start_s.len() != 6 {
            return Err(format!(
                "continuous transceiver returned {} pass offsets, expected 6",
                pass_start_s.len()
            ));
        }
        // H2: verify continuous recording was not truncated before the last pass + decay tail.
        let last_pass_dur_s = (rendered[5].0.len() as f64) / f64::from(render_rate_hz);
        let expected_total_s = pass_start_s[5] + last_pass_dur_s + cfg.tail_s;
        let min_total_samples = ((expected_total_s - 0.15).max(0.0) * cap_sr_f).round() as usize;
        if full_cap.samples.len() < min_total_samples {
            return Err(format!(
                "continuous capture truncated: got {} samples ({:.2} s), expected >= {} samples ({:.2} s)",
                full_cap.samples.len(),
                (full_cap.samples.len() as f64) / cap_sr_f,
                min_total_samples,
                (min_total_samples as f64) / cap_sr_f
            ));
        }
        // Anchor Pass 0 arrival inside the pre-Pass-1 segment of the continuous recording.
        let p0_end_s = pass_start_s[1] + 0.15;
        let p0_end_idx = ((p0_end_s * cap_sr_f).round() as usize).min(full_cap.samples.len());
        let p0_scaled: Vec<f64> = full_cap.samples[..p0_end_idx]
            .iter()
            .map(|&s| s * inv_gain)
            .collect();
        let anchor_dec = deconvolve_sweep(&p0_scaled, &sweep, cfg.tail_s)?;
        let anchor_lag = anchor_dec.lag_samples;

        for k in 0..6 {
            let expected_start =
                anchor_lag + (((pass_start_s[k] - pass_start_s[0]) * cap_sr_f).round() as isize);
            let pre_margin = (0.20 * cap_sr_f).round() as isize;
            let pass_dur_s = (rendered[k].0.len() as f64) / f64::from(render_rate_hz);
            let post_margin = ((pass_dur_s + cfg.tail_s + 0.20) * cap_sr_f).round() as isize;
            let slice_start = (expected_start - pre_margin)
                .clamp(0, full_cap.samples.len().saturating_sub(1) as isize)
                as usize;
            let slice_end = (expected_start + post_margin)
                .clamp((slice_start + 1) as isize, full_cap.samples.len() as isize)
                as usize;
            let slice = full_cap.samples[slice_start..slice_end].to_vec();
            let mut peak_abs = 0.0_f64;
            let mut clipped = 0usize;
            for &s in &slice {
                let a = s.abs();
                if a > peak_abs {
                    peak_abs = a;
                }
                if a >= 0.9999 {
                    clipped += 1;
                }
            }
            let cap_k = CapturedAudio {
                device_name: full_cap.device_name.clone(),
                sample_rate_hz: full_cap.sample_rate_hz,
                source_channels: full_cap.source_channels,
                samples: slice,
                peak_abs,
                clipped_samples: clipped,
                discontinuities: full_cap.discontinuities,
                position_label: Some(cfg.position_label.clone()),
                position_m: cfg.position_m,
            };
            // Store (slice_start - expected_start) so pass lag becomes true clock-locked arrival offset!
            per_pass_captures.push((cap_k, Some((slice_start as isize) - expected_start)));
        }
    } else {
        for (pass_idx, (buf_l, buf_r, _, _)) in rendered.iter().enumerate() {
            let pass_dur_s = (buf_l.len() as f64) / f64::from(render_rate_hz);
            let req_dur_s = record_duration_s.max(pass_dur_s + cfg.tail_s);
            let captured =
                transceiver.play_and_capture(buf_l, buf_r, render_rate_hz, req_dur_s, stop_flag)?;
            // H2: reject truncated captures shorter than the sweep + tail (allowing small driver slack).
            let min_expected_samples = ((pass_dur_s + cfg.tail_s * 0.5) * 0.95 * cap_sr_f)
                .round()
                .max(sweep.samples.len() as f64) as usize;
            if captured.samples.len() < min_expected_samples {
                return Err(format!(
                    "capture pass {pass_idx} truncated: got {} samples, expected >= {min_expected_samples} samples",
                    captured.samples.len()
                ));
            }
            per_pass_captures.push((captured, None));
        }
    }

    let locked_per_pass = transceiver.has_locked_per_pass_clock();
    let mut completed: Vec<CapturedPass> = Vec::with_capacity(6);
    for (idx, ((captured, rel_offset), &(_, _, playback_peak_abs, playback_clipped_samples))) in
        per_pass_captures
            .into_iter()
            .zip(rendered.iter())
            .enumerate()
    {
        if captured.discontinuities > 0 {
            return Err(format!(
                "capture pass {idx} suffered {} discontinuity event(s); measurement rejected",
                captured.discontinuities
            ));
        }
        let (excitation, mode) = pass_specs[idx];
        // H2: symmetric post-capture clip guard rejecting overloaded mic recordings before deconv.
        if cfg.reject_clipped_capture
            && (captured.clipped_samples > 0 || captured.peak_abs >= 0.9999)
        {
            return Err(format!(
                "post-capture clip guard tripped on pass {idx} ({:?}/{:?}): peak={:.4} ({} clipped samples); lower sweep_level_dbfs or microphone gain",
                excitation, mode, captured.peak_abs, captured.clipped_samples
            ));
        }
        let scaled_rec: Vec<f64> = captured.samples.iter().map(|&s| s * inv_gain).collect();
        let dec: DeconvolvedSweep = deconvolve_sweep(&scaled_rec, &sweep, cfg.tail_s)?;
        let (effective_lag_samples, effective_lag_ms) = match rel_offset {
            Some(off) => {
                let rel = off + dec.lag_samples;
                (rel, (rel as f64) / cap_sr_f * 1_000.0)
            }
            None => (dec.lag_samples, dec.lag_ms),
        };
        // SES4: only mark timing_ref valid when passes share a sample-locked clock!
        let has_valid_timing = rel_offset.is_some() || locked_per_pass;

        let channel = match excitation {
            ExcitationChannel::Left => Some(Channel::Left),
            ExcitationChannel::Right => Some(Channel::Right),
            ExcitationChannel::Both => None,
        };
        let label = format!("{:?}_{:?}", excitation, mode);
        let mut meas = Measurement {
            label,
            channel,
            sample_rate_hz: Some(capture_rate_hz),
            ir: Some(dec.ir),
            ir_peak_index: Some(dec.ir_peak_index),
            ir_start_time_s: 0.0,
            used_timing_ref: has_valid_timing,
            timing_offset_s: if has_valid_timing {
                effective_lag_ms * 1e-3
            } else {
                0.0
            },
            uses_embedded_cal: false,
            cal_state: CalibrationState::Uncalibrated,
            applied_cal: None,
            spl_offset_db: 0.0,
            output_name: Some(dac_name.clone()),
            input_source_name: Some(mic_name.clone()),
            active_profile_hash: if mode == PassMode::FilterActive {
                cfg.active_profile_hash.clone()
            } else {
                None
            },
            mic_angle_deg: Some(cfg.mic_angle_deg),
            position_label: Some(cfg.position_label.clone()),
            position_m: cfg.position_m,
            fr: None,
            distortion: dec.harmonic_spectrum,
        };

        if let Some(ref cal) = selected_cal {
            let _ = meas.apply_calibration(cal, false)?;
        }

        let mut dist = dec.distortion;
        dist.capture_peak_abs = captured.peak_abs;
        dist.capture_clipped_samples = captured.clipped_samples;

        completed.push(CapturedPass {
            excitation,
            mode,
            measurement: meas,
            lag_samples: effective_lag_samples,
            lag_ms: effective_lag_ms,
            distortion: dist,
            playback_peak_abs,
            playback_clipped_samples,
        });
    }

    let mut iter = completed.into_iter();
    let left_bypass = iter.next().unwrap();
    let right_bypass = iter.next().unwrap();
    let both_bypass = iter.next().unwrap();
    let left_active = iter.next().unwrap();
    let right_active = iter.next().unwrap();
    let both_active = iter.next().unwrap();

    Ok(CapturedSession {
        dac_name,
        mic_name,
        playback_tier: cfg.playback_tier,
        render_rate_hz,
        capture_rate_hz,
        mic_angle_deg: cfg.mic_angle_deg,
        cal_source_name,
        cal_content_hash,
        playback_gain_db: effective_playback_gain_db,
        active_profile_hash: cfg.active_profile_hash.clone(),
        left_bypass,
        right_bypass,
        both_bypass,
        left_active,
        right_active,
        both_active,
    })
}

/// Exact FFT-domain band-limited rational sample-rate conversion (`src_rate -> dst_rate`) for
/// offline/session sweep preparation (zero aliasing, exact gain preservation).
pub fn resample_fft_exact(
    input: &[f64],
    src_rate_hz: u32,
    dst_rate_hz: u32,
) -> Result<Vec<f64>, String> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    if src_rate_hz == dst_rate_hz {
        return Ok(input.to_vec());
    }
    if src_rate_hz == 0 || dst_rate_hz == 0 {
        return Err("resample sample rates must be > 0".to_string());
    }
    // Use even FFT lengths proportional to rates for clean frequency bin mapping.
    let in_fft = input.len().next_power_of_two().max(256);
    let ratio = f64::from(dst_rate_hz) / f64::from(src_rate_hz);
    let out_fft = (((in_fft as f64) * ratio).round() as usize).max(2);
    let out_fft = if out_fft % 2 == 1 {
        out_fft + 1
    } else {
        out_fft
    };
    let out_len = (((input.len() as f64) * ratio).round() as usize).max(1);

    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(in_fft);
    let c2r = planner.plan_fft_inverse(out_fft);
    let mut r2c_scratch = r2c.make_scratch_vec();
    let mut c2r_scratch = c2r.make_scratch_vec();

    let mut in_buf = vec![0.0_f64; in_fft];
    in_buf[..input.len()].copy_from_slice(input);
    let mut in_spec = r2c.make_output_vec();
    r2c.process_with_scratch(&mut in_buf, &mut in_spec, &mut r2c_scratch)
        .map_err(|e| format!("resample forward FFT failed: {e}"))?;

    let mut out_spec = vec![realfft::num_complex::Complex::new(0.0, 0.0); out_fft / 2 + 1];
    let copy_bins = in_spec.len().min(out_spec.len());
    let scale = 1.0 / (in_fft as f64);
    for k in 0..copy_bins {
        out_spec[k].re = in_spec[k].re * scale;
        out_spec[k].im = in_spec[k].im * scale;
    }
    out_spec[0].im = 0.0;
    let last = out_spec.len() - 1;
    out_spec[last].im = 0.0;

    let mut out_buf = vec![0.0_f64; out_fft];
    c2r.process_with_scratch(&mut out_spec, &mut out_buf, &mut c2r_scratch)
        .map_err(|e| format!("resample inverse FFT failed: {e}"))?;
    out_buf.truncate(out_len);
    Ok(out_buf)
}

fn linear_convolve_f64(x: &[f64], h: &[f64]) -> Result<Vec<f64>, String> {
    if x.is_empty() || h.is_empty() {
        return Ok(Vec::new());
    }
    let out_len = x.len() + h.len() - 1;
    let fft_len = out_len.next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let c2r = planner.plan_fft_inverse(fft_len);
    let mut r2c_s = r2c.make_scratch_vec();
    let mut c2r_s = c2r.make_scratch_vec();

    let mut buf = vec![0.0_f64; fft_len];
    buf[..x.len()].copy_from_slice(x);
    let mut sx = r2c.make_output_vec();
    r2c.process_with_scratch(&mut buf, &mut sx, &mut r2c_s)
        .map_err(|e| format!("sim conv X FFT failed: {e}"))?;

    buf.fill(0.0);
    buf[..h.len()].copy_from_slice(h);
    let mut sh = r2c.make_output_vec();
    r2c.process_with_scratch(&mut buf, &mut sh, &mut r2c_s)
        .map_err(|e| format!("sim conv H FFT failed: {e}"))?;

    let inv_n = 1.0 / (fft_len as f64);
    for (a, &b) in sx.iter_mut().zip(sh.iter()) {
        let p = *a * b;
        a.re = p.re * inv_n;
        a.im = p.im * inv_n;
    }
    sx[0].im = 0.0;
    let last = sx.len() - 1;
    sx[last].im = 0.0;

    let mut out = vec![0.0_f64; fft_len];
    c2r.process_with_scratch(&mut sx, &mut out, &mut c2r_s)
        .map_err(|e| format!("sim conv IFFT failed: {e}"))?;
    out.truncate(out_len);
    Ok(out)
}
