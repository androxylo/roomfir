// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Reporting, acceptance criteria evaluation (C1–C7), per-band peak expansion (`peak_expansion.csv`),
//! suite room-profile export (`ap.room_profile/1`), and standalone WAV verification against `ap-dsp`.

pub mod criteria;
pub mod peak_expansion;
pub mod rew_export;

use std::path::Path;
use std::sync::Arc;

use ap_dsp::convolution::{
    PartitionedStereoConvolver, PreparedStereoIr, StereoConvolver, load_stereo_wav,
    measure_stereo_ir_gains,
};
use serde::{Deserialize, Serialize};

use crate::report::peak_expansion::compute_peak_expansion;
use crate::report::rew_export::stereo_ir_fingerprint;

/// Verification summary for an existing stereo FIR WAV loaded through `ap-dsp`'s real convolver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WavVerificationReport {
    pub path: String,
    pub sample_rate_hz: u32,
    pub taps: usize,
    pub active_taps: usize,
    pub max_boost_db: f64,
    pub prepared_max_boost_db: f64,
    pub gc_parity_err_db: f64,
    pub l1_norm_db: f64,
    pub peak_expansion_worst_db: f64,
    pub content_hash: String,
    pub upols_impulse_ok: bool,
}

/// Load a stereo FIR WAV from disk, verify it through `ap-dsp`'s [`PreparedStereoIr`] and
/// [`PartitionedStereoConvolver`], check exact `G_c` parity, and compute its worst peak expansion.
pub fn verify_filter_wav(path: &Path) -> Result<WavVerificationReport, String> {
    let wav = load_stereo_wav(path)?;
    let gains = measure_stereo_ir_gains(&wav.left, &wav.right)?;
    let prepared = PreparedStereoIr::from_wav(&wav)?;
    let gc_parity_err_db = (gains.max_boost_db - prepared.max_boost_db).abs();
    let content_hash = stereo_ir_fingerprint(wav.sample_rate_hz, &wav.left, &wav.right);
    let prepared_max_boost_db = prepared.max_boost_db;

    // Exercise the actual streaming UPOLS engine on a short impulse to verify finite output.
    let mut conv = PartitionedStereoConvolver::new(Arc::new(prepared));
    let mut delta = vec![0.0_f64; 64];
    delta[0] = 1.0;
    let out = conv.process_block(ap_core::buffer::StereoF64Buffer {
        sample_rate_hz: wav.sample_rate_hz,
        left: delta.clone(),
        right: delta,
    })?;
    let tail = conv.flush()?;
    let upols_impulse_ok = out.left.iter().all(|v| v.is_finite())
        && out.right.iter().all(|v| v.is_finite())
        && tail.left.iter().all(|v| v.is_finite())
        && tail.right.iter().all(|v| v.is_finite())
        && (out.left.len() + tail.left.len()) >= wav.left.len().min(64);

    let peak_table = compute_peak_expansion(&wav.left, &wav.right, wav.sample_rate_hz)?;

    Ok(WavVerificationReport {
        path: path.display().to_string(),
        sample_rate_hz: wav.sample_rate_hz,
        taps: wav.left.len(),
        active_taps: gains.active_taps,
        max_boost_db: gains.max_boost_db,
        prepared_max_boost_db,
        gc_parity_err_db,
        l1_norm_db: gains.l1_norm_db,
        peak_expansion_worst_db: peak_table.overall_worst_db,
        content_hash,
        upols_impulse_ok,
    })
}
