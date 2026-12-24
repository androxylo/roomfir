// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! `roomfir-core`: measurement-driven room-correction FIR filter generator in pure Rust.
//!
//! Reuses [`audiophile_player_dsp`] directly for WAV I/O, cepstral minimum-phase conversion, UPOLS convolution,
//! and exact `G_c` / `L1` headroom parity with `audiophile_player`.

pub mod analysis;
pub mod config;
pub mod design;
pub mod io;
pub mod measure;
pub mod report;
pub mod target;
pub mod xover;

pub use audiophile_player_dsp::convolution::{
    MAX_IR_TAPS, MonoImpulseWav, StereoImpulseWav, StereoIrGainMetrics, WavHeaderInfo,
    WavOutputFormat, load_mono_wav, load_stereo_wav, measure_stereo_ir_gains, probe_wav_header,
    write_stereo_wav,
};
pub use audiophile_player_dsp::phase::{
    min_phase_log_spectrum_from_log_mag, min_phase_spectrum_from_mag,
};

/// Standard 8fS output sample rates produced for `audiophile_player`.
pub const TARGET_RATES_HZ: [u32; 2] = [352_800, 384_000];
