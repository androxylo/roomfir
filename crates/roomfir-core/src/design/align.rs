// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! L/R level matching and conditional 8fS inter-channel delay computation (Criterion C6).
//!
//! Inter-channel arrival delay is folded ONLY when:
//! 1. an explicit user override (`override_lr_delay_us`) is configured, OR
//! 2. both Left and Right primary measurements carry `used_timing_ref == true`.
//!
//! When measurements lack an acoustic/loopback timing reference (e.g. unreferenced REW sweeps),
//! delay folding is explicitly skipped (`0.0 s`) so arbitrary sweep clock offsets are never folded.

use crate::analysis::ArrivalInfo;
use crate::io::Measurement;

/// Provenance of the inter-channel delay folded into the stereo FIR pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelaySource {
    /// Both L and R measurements carried REW's acoustic/loopback timing reference.
    TimingReference,
    /// User explicitly configured `design.override_lr_delay_us`.
    UserOverride,
    /// At least one channel lacked a timing reference and no override was given; delay skipped (`0 s`).
    UnreferencedSkipped,
}

/// Stereo L/R level-matching and time-alignment summary (C6 + H5 unit-level mismatch).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LrAlignment {
    /// Shared reference level (dB SPL) anchored to the quieter speaker (`min(ref_L, ref_R)`).
    pub common_midband_ref_db: f64,
    /// Global cut-preferring target offset (dB, `<= 0.0`) applied identically to both L and R (D6).
    pub headroom_shift_db: f64,
    /// Measured Left minus Right midband level mismatch in dB (`ref_L - ref_R`).
    pub lr_level_mismatch_db: f64,
    /// Delay to apply to the Left channel in seconds (`>= 0.0`).
    pub left_delay_s: f64,
    /// Delay to apply to the Right channel in seconds (`>= 0.0`).
    pub right_delay_s: f64,
    /// Signed raw arrival difference `t_L - t_R` in seconds (`> 0` means Left arrived later -> delay Right).
    pub arrival_diff_l_minus_r_s: f64,
    pub delay_source: DelaySource,
}

/// Compute L/R shared level anchor (cutting the louder channel rather than boosting the quieter)
/// and conditional inter-channel delay folding.
#[allow(clippy::too_many_arguments)]
pub fn compute_lr_alignment(
    left_ref_db: f64,
    right_ref_db: f64,
    headroom_shift_db: f64,
    left_meas: &Measurement,
    left_arrival: Option<ArrivalInfo>,
    right_meas: &Measurement,
    right_arrival: Option<ArrivalInfo>,
    override_lr_delay_us: Option<f64>,
) -> Result<LrAlignment, String> {
    let common_midband_ref_db = left_ref_db.min(right_ref_db);
    let lr_level_mismatch_db = left_ref_db - right_ref_db;
    let shift = headroom_shift_db.min(0.0);

    if let Some(us) = override_lr_delay_us {
        if !us.is_finite() || us.abs() > 50_000.0 {
            return Err(format!(
                "override_lr_delay_us={us} must be finite and within ±50000 us (±50 ms)"
            ));
        }
        let s = us * 1e-6;
        let (left_delay_s, right_delay_s) = if s >= 0.0 { (s, 0.0) } else { (0.0, -s) };
        return Ok(LrAlignment {
            common_midband_ref_db,
            headroom_shift_db: shift,
            lr_level_mismatch_db,
            left_delay_s,
            right_delay_s,
            arrival_diff_l_minus_r_s: -s,
            delay_source: DelaySource::UserOverride,
        });
    }

    if left_meas.used_timing_ref
        && right_meas.used_timing_ref
        && let (Some(arr_l), Some(arr_r), Some(sr_l), Some(sr_r)) = (
            left_arrival,
            right_arrival,
            left_meas.sample_rate_hz,
            right_meas.sample_rate_hz,
        )
    {
        let t_l = left_meas.ir_start_time_s
            + left_meas.timing_offset_s
            + arr_l.fractional_peak_index / f64::from(sr_l);
        let t_r = right_meas.ir_start_time_s
            + right_meas.timing_offset_s
            + arr_r.fractional_peak_index / f64::from(sr_r);
        let diff = t_l - t_r;
        // Guard obviously bogus > 30 ms (~10 m!) arrival differences.
        if diff.abs() > 0.030 {
            return Err(format!(
                "measured L/R arrival difference {:.2} ms exceeds 30 ms sanity limit",
                diff * 1e3
            ));
        }
        // Delay the earlier channel so both speakers arrive at the listening seat simultaneously.
        let (left_delay_s, right_delay_s) = if diff >= 0.0 {
            (0.0, diff)
        } else {
            (-diff, 0.0)
        };
        return Ok(LrAlignment {
            common_midband_ref_db,
            headroom_shift_db: shift,
            lr_level_mismatch_db,
            left_delay_s,
            right_delay_s,
            arrival_diff_l_minus_r_s: diff,
            delay_source: DelaySource::TimingReference,
        });
    }

    Ok(LrAlignment {
        common_midband_ref_db,
        headroom_shift_db: shift,
        lr_level_mismatch_db,
        left_delay_s: 0.0,
        right_delay_s: 0.0,
        arrival_diff_l_minus_r_s: 0.0,
        delay_source: DelaySource::UnreferencedSkipped,
    })
}
