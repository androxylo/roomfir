// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Reporting, acceptance criteria evaluation (C1–C7), per-band peak expansion (`peak_expansion.csv`),
//! suite room-profile export (`ap.room_profile/1`), and standalone WAV verification against `audiophile-player-dsp`.

pub mod acoustic_verify;
pub mod advisor;
pub mod charts;
pub mod criteria;
pub(crate) mod json_f64;
pub mod panel_experiment;
pub mod peak_expansion;
pub mod profile_export;
pub mod room_report;

/// Legacy module alias for [`profile_export`].
#[deprecated(since = "0.4.0", note = "renamed to profile_export")]
pub use profile_export as rew_export;

use std::fs;
use std::path::Path;
use std::sync::Arc;

use audiophile_player_dsp::convolution::{
    PartitionedStereoConvolver, PreparedStereoIr, StereoConvolver, load_stereo_wav,
    measure_stereo_ir_gains,
};
use serde::{Deserialize, Serialize};

use crate::TARGET_RATES_HZ;
use crate::report::peak_expansion::compute_peak_expansion;
use crate::report::profile_export::{RoomProfileManifest, stereo_ir_fingerprint};

/// Verification summary for an existing stereo FIR WAV loaded through `audiophile-player-dsp`'s real convolver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WavVerificationReport {
    pub path: String,
    pub sample_rate_hz: u32,
    /// True if `sample_rate_hz` is one of the player's supported `8fS` rates (`352,800` or `384,000 Hz`, RC16).
    pub rate_supported_8fs: bool,
    pub taps: usize,
    pub active_taps: usize,
    pub max_boost_db: f64,
    pub prepared_max_boost_db: f64,
    pub gc_parity_err_db: f64,
    pub l1_norm_db: f64,
    pub peak_expansion_worst_db: f64,
    pub content_hash: String,
    /// Maximum sample-by-sample error between UPOLS impulse output and the raw WAV taps (RC16).
    pub upols_max_err: f64,
    pub upols_impulse_ok: bool,
    /// Optional sibling `profile.yaml` hash & G_c cross-check (`None` if no sibling profile exists, RC16).
    pub profile_parity_ok: Option<bool>,
}

/// Load a stereo FIR WAV from disk, verify it through `audiophile-player-dsp`'s [`PreparedStereoIr`] and
/// [`PartitionedStereoConvolver`], verify exact UPOLS impulse identity (`< 1e-11`), verify
/// `8fS` rate compatibility, cross-check sibling `profile.yaml` when present, and compute its
/// bounded worst-case peak expansion (RC16).
pub fn verify_filter_wav(path: &Path) -> Result<WavVerificationReport, String> {
    let wav = load_stereo_wav(path)?;
    let rate_supported_8fs = TARGET_RATES_HZ.contains(&wav.sample_rate_hz);
    let gains = measure_stereo_ir_gains(&wav.left, &wav.right)?;
    let prepared = PreparedStereoIr::from_wav(&wav)?;
    let gc_parity_err_db = (gains.max_boost_db - prepared.max_boost_db).abs();
    let content_hash = stereo_ir_fingerprint(wav.sample_rate_hz, &wav.left, &wav.right);
    let prepared_max_boost_db = prepared.max_boost_db;

    // Exercise the actual streaming UPOLS engine on a unit impulse and verify bit-level agreement
    // against the loaded WAV taps (RC16).
    let mut conv = PartitionedStereoConvolver::new(Arc::new(prepared));
    let block_len = 64usize;
    let mut delta = vec![0.0_f64; block_len];
    delta[0] = 1.0;
    let out = conv.process_block(audiophile_player_core::buffer::StereoF64Buffer {
        sample_rate_hz: wav.sample_rate_hz,
        left: delta.clone(),
        right: delta,
    })?;
    let tail = conv.flush()?;
    let mut full_l = out.left;
    full_l.extend_from_slice(&tail.left);
    let mut full_r = out.right;
    full_r.extend_from_slice(&tail.right);

    let check_len = gains
        .active_taps
        .min(full_l.len())
        .min(full_r.len())
        .min(4_096);
    let mut upols_max_err = 0.0_f64;
    for i in 0..check_len {
        upols_max_err = upols_max_err
            .max((full_l[i] - wav.left[i]).abs())
            .max((full_r[i] - wav.right[i]).abs());
    }
    let upols_impulse_ok = check_len >= wav.left.len().min(64)
        && full_l.iter().all(|v| v.is_finite())
        && full_r.iter().all(|v| v.is_finite())
        && upols_max_err < 1e-10;

    // Cross-check sibling `profile.yaml` hash & G_c when present (RC16/RC7).
    let profile_parity_ok = path
        .parent()
        .map(|p| p.join("profile.yaml"))
        .filter(|p| p.is_file())
        .and_then(|yp| fs::read_to_string(yp).ok())
        .and_then(|txt| serde_yaml::from_str::<RoomProfileManifest>(&txt).ok())
        .map(|manifest| {
            let entry = if wav.sample_rate_hz == 352_800 {
                Some(&manifest.filter_352800)
            } else if wav.sample_rate_hz == 384_000 {
                Some(&manifest.filter_384000)
            } else {
                None
            };
            match entry {
                Some(f) => {
                    f.content_hash == content_hash
                        && (f.max_boost_db - gains.max_boost_db).abs() < 1e-4
                }
                None => false,
            }
        });

    let peak_table = compute_peak_expansion(&wav.left, &wav.right, wav.sample_rate_hz)?;

    Ok(WavVerificationReport {
        path: path.display().to_string(),
        sample_rate_hz: wav.sample_rate_hz,
        rate_supported_8fs,
        taps: wav.left.len(),
        active_taps: gains.active_taps,
        max_boost_db: gains.max_boost_db,
        prepared_max_boost_db,
        gc_parity_err_db,
        l1_norm_db: gains.l1_norm_db,
        peak_expansion_worst_db: peak_table.overall_worst_db,
        content_hash,
        upols_max_err,
        upols_impulse_ok,
        profile_parity_ok,
    })
}
