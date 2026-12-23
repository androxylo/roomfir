// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Kirkeby-regularized magnitude inversion with C3 boost/cut caps, natural LF rolloff protection,
//! C4 null guard enforcement, and smooth unity transition at band edges.

use std::f64::consts::PI;

use crate::analysis::smoothing::smooth_db_hann;
use crate::analysis::{db_to_mag, mag_to_db};
use crate::config::FilterDesignConfig;
use crate::design::null_guard::NullGuardMap;
use crate::target::AdaptiveTarget;

/// Parameters controlling Kirkeby-regularized magnitude inversion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KirkebyConfig {
    /// Small in-band regularization `beta_0` (default `1e-4`, i.e. `-40 dB`).
    pub beta_inband: f64,
    /// Elevated regularization `beta_null` added at guarded nulls (default `1.0`).
    pub beta_null: f64,
    /// Raised-cosine transition width (in octaves) to unity at `[corr_min_hz, corr_max_hz]` (default `0.33`).
    pub edge_transition_oct: f64,
    /// Maximum positive boost allowed anywhere (dB, default `6.0`, C3).
    pub max_boost_db: f64,
    /// Maximum cut allowed anywhere (dB, default `20.0`).
    pub max_cut_db: f64,
    /// Lower edge of active correction band (Hz, default `20.0`).
    pub corr_min_hz: f64,
    /// Upper edge of active correction band (Hz, default `20_000.0`).
    pub corr_max_hz: f64,
    /// Light smoothing applied to the final dB correction curve (octaves, default `1/24`) to avoid sharp corners.
    pub gain_smoothing_oct: f64,
    /// Fraction in `[0.0, 1.0]` scaling positive dip boosts (cuts are never scaled, `FIR-14`).
    pub dip_fill: f64,
}

impl Default for KirkebyConfig {
    fn default() -> Self {
        Self {
            beta_inband: 1e-4,
            beta_null: 1.0,
            // 0.15-octave smooth raised-cosine edge taper keeps 22.2 Hz - 18.0 kHz at full 1.0 weight
            // while still transitioning smoothly to exact 0.0 dB unity at 20 Hz and 20 kHz (C7/RC13).
            edge_transition_oct: 0.15,
            max_boost_db: 6.0,
            max_cut_db: 20.0,
            corr_min_hz: 20.0,
            corr_max_hz: 20_000.0,
            gain_smoothing_oct: 1.0 / 24.0,
            dip_fill: 1.0,
        }
    }
}

impl From<&FilterDesignConfig> for KirkebyConfig {
    fn from(d: &FilterDesignConfig) -> Self {
        Self {
            max_boost_db: d.max_boost_db,
            max_cut_db: d.max_cut_db,
            corr_min_hz: d.corr_min_hz,
            corr_max_hz: d.corr_max_hz,
            dip_fill: d.dip_fill,
            ..Self::default()
        }
    }
}

/// Resulting magnitude-domain correction curve and predicted response on `LogFreqGrid`.
#[derive(Debug, Clone)]
pub struct CorrectionCurve {
    pub freqs_hz: Vec<f64>,
    /// Correction gain in dB (`0.0` = unity).
    pub correction_db: Vec<f64>,
    /// Linear correction magnitude `|C(f)| = 10^(correction_db / 20)`.
    pub correction_linear: Vec<f64>,
    /// Predicted corrected response (`measured_smooth_db + correction_db`, dB SPL).
    pub predicted_db: Vec<f64>,
    /// Effective per-bin positive boost ceiling enforced (combining C3, LF rolloff, penalties, and C4 null guard).
    pub effective_boost_cap_db: Vec<f64>,
    /// Peak positive boost in the final curve (`>= 0.0` dB).
    pub max_boost_db: f64,
    /// Deepest cut in the final curve (`<= 0.0` dB).
    pub max_cut_db: f64,
    /// Optional 4th-order Butterworth subsonic high-pass cutoff applied to this curve (`FIR-3`).
    pub subsonic_hpf_hz: Option<f64>,
}

/// Compute a Kirkeby-regularized magnitude correction curve `|C(f)|`:
///
/// `|C(f)| = |T_norm(f)| * |H_norm(f)| / (|H_norm(f)|^2 + beta(f))`
///
/// Enforces:
/// - **C3:** per-bin boost ceiling (hard `max_boost_db` cap, `0 dB` below speaker's `-6 dB` LF rolloff,
///   and `0 dB` at resonance/decay/harmonic-flagged bands).
/// - **C4:** `0 dB` boost (elevated `beta(f)` + boost lock) at non-minimum-phase and position-dependent nulls.
/// - **C7 prep:** smooth unity taper to `0.0 dB` outside `[corr_min_hz, min(corr_max_hz, 0.45 * meas_fs)]`.
pub fn design_kirkeby_magnitude(
    freqs_hz: &[f64],
    measured_smooth_db: &[f64],
    target: &AdaptiveTarget,
    null_guard: &NullGuardMap,
    meas_sample_rate_hz: u32,
    cfg: &KirkebyConfig,
) -> Result<CorrectionCurve, String> {
    let n = freqs_hz.len();
    if n < 2
        || measured_smooth_db.len() != n
        || target.target_db.len() != n
        || target.max_boost_cap_db.len() != n
        || null_guard.null_severity_01.len() != n
    {
        return Err("design_kirkeby_magnitude input array length mismatch".to_string());
    }
    if meas_sample_rate_hz == 0 {
        return Err("meas_sample_rate_hz must be > 0".to_string());
    }
    if !cfg.dip_fill.is_finite() || !(0.0..=1.0).contains(&cfg.dip_fill) {
        return Err(format!("dip_fill must be in [0, 1], got {}", cfg.dip_fill));
    }

    // Clamp effective correction edges strictly inside the log grid and <= 0.45 * meas_fs so the
    // raised-cosine band window always tapers smoothly to exact 0.0 dB at grid ends (C7 / DS5).
    let grid_min = freqs_hz[0];
    let grid_max = freqs_hz[n - 1];
    let meas_edge_hz = 0.45 * f64::from(meas_sample_rate_hz);
    let eff_high_hz = cfg.corr_max_hz.min(meas_edge_hz).min(grid_max);
    let eff_low_hz = cfg.corr_min_hz.max(grid_min).min(eff_high_hz * 0.5).max(1.0);
    let trans_oct = cfg.edge_transition_oct.max(0.05);

    let ref_db = target.midband_ref_db;
    let mut raw_corr_db = Vec::with_capacity(n);
    let mut effective_boost_cap_db = Vec::with_capacity(n);

    for i in 0..n {
        let f = freqs_hz[i];
        let h_lin = db_to_mag(measured_smooth_db[i] - ref_db);
        let t_lin = db_to_mag(target.target_db[i] - ref_db);

        // Band-edge window weight in [0, 1] (0 outside band -> pure unity, 1 inside band).
        let band_w = band_window_weight(f, eff_low_hz, eff_high_hz, trans_oct);

        // Kirkeby regularization beta(f): tiny in-band, raised at guarded nulls.
        let null_sev = null_guard.null_severity_01[i].clamp(0.0, 1.0);
        let beta = cfg.beta_inband + cfg.beta_null * null_sev * null_sev;

        // Kirkeby inverse magnitude: |T| * |H| / (|H|^2 + beta).
        let c_kirkeby = (t_lin * h_lin) / (h_lin * h_lin + beta).max(1e-30);
        let mut c_db = mag_to_db(c_kirkeby);

        let desired_db = target.target_db[i] - measured_smooth_db[i];
        if desired_db >= 0.0 {
            // D1 fix: at a dip (desired >= 0), regularization may ONLY back off positive boost
            // towards unity (0.0 dB), NEVER cut a guarded null deeper!
            c_db = c_db.max(0.0) * cfg.dip_fill;
        } else {
            // At a peak (desired < 0), apply exact cut without null-beta distortion.
            c_db = desired_db;
        }

        // D2 fix: strictly enforce 0.0 dB boost cap wherever a bin is flagged as a non-min-phase
        // or position-dependent null (C4), using smoothed `null_severity_01` for smooth shoulders.
        let base_cap = target.max_boost_cap_db[i].min(cfg.max_boost_db).max(0.0);
        let is_flagged_null =
            null_guard.is_non_min_phase_null[i] || null_guard.is_position_null[i];
        let eff_cap = if is_flagged_null {
            0.0
        } else {
            (base_cap * (1.0 - null_sev)).max(0.0)
        };
        effective_boost_cap_db.push(eff_cap);

        // Clamp to [-max_cut_db, eff_cap] and blend smoothly to unity (0 dB) at band edges.
        let clamped = c_db.clamp(-cfg.max_cut_db.abs(), eff_cap);
        raw_corr_db.push(clamped * band_w);
    }

    // Light 1/24-octave smoothing prevents sharp slope discontinuities in the frequency response,
    // followed by a final strict re-clamp to effective_boost_cap_db so smoothing NEVER leaks boost
    // into a guarded null or below the LF rolloff!
    let smoothed = smooth_db_hann(freqs_hz, &raw_corr_db, cfg.gain_smoothing_oct);
    let mut correction_db = Vec::with_capacity(n);
    let mut correction_linear = Vec::with_capacity(n);
    let mut predicted_db = Vec::with_capacity(n);
    let mut max_boost = 0.0_f64;
    let mut max_cut = 0.0_f64;

    for i in 0..n {
        let band_w = band_window_weight(freqs_hz[i], eff_low_hz, eff_high_hz, trans_oct);
        let g = (smoothed[i] * if band_w == 0.0 { 0.0 } else { 1.0 })
            .clamp(-cfg.max_cut_db.abs(), effective_boost_cap_db[i]);
        if g > max_boost {
            max_boost = g;
        }
        if g < max_cut {
            max_cut = g;
        }
        correction_db.push(g);
        correction_linear.push(db_to_mag(g));
        predicted_db.push(measured_smooth_db[i] + g);
    }

    Ok(CorrectionCurve {
        freqs_hz: freqs_hz.to_vec(),
        correction_db,
        correction_linear,
        predicted_db,
        effective_boost_cap_db,
        max_boost_db: max_boost,
        max_cut_db: max_cut,
        subsonic_hpf_hz: None,
    })
}

/// 4th-order Butterworth high-pass magnitude response in dB at frequency `f_hz` for cutoff `f_sub_hz`.
#[inline]
pub fn subsonic_hpf4_db(f_hz: f64, f_sub_hz: f64) -> f64 {
    if f_hz <= 1e-9 || f_sub_hz <= 0.0 {
        return -60.0;
    }
    let ratio = f_sub_hz / f_hz;
    (-10.0 * (1.0 + ratio.powi(8)).log10()).max(-60.0)
}

/// Apply an optional 4th-order Butterworth subsonic high-pass filter (`f_sub_hz`) to a designed
/// correction curve, updating `correction_db`, `correction_linear`, `predicted_db`, `max_boost_db`,
/// `max_cut_db`, and `subsonic_hpf_hz`.
pub fn apply_subsonic_hpf_4th_order(curve: &mut CorrectionCurve, f_sub_hz: f64) {
    let mut max_boost = 0.0_f64;
    let mut max_cut = 0.0_f64;
    for i in 0..curve.freqs_hz.len() {
        let hpf_db = subsonic_hpf4_db(curve.freqs_hz[i], f_sub_hz);
        let g = curve.correction_db[i] + hpf_db;
        curve.correction_db[i] = g;
        curve.correction_linear[i] = db_to_mag(g);
        curve.predicted_db[i] += hpf_db;
        if g > max_boost {
            max_boost = g;
        }
        if g < max_cut {
            max_cut = g;
        }
    }
    curve.max_boost_db = max_boost;
    curve.max_cut_db = max_cut;
    curve.subsonic_hpf_hz = Some(f_sub_hz);
}

/// Smooth raised-cosine passband window in log-frequency:
/// `0.0` outside `[f_lo, f_hi]`, smoothly rising to `1.0` over `trans_oct` inside each edge.
#[inline]
fn band_window_weight(f_hz: f64, f_lo: f64, f_hi: f64, trans_oct: f64) -> f64 {
    if f_hz <= f_lo || f_hz >= f_hi {
        return 0.0;
    }
    let lo_oct = (f_hz / f_lo).log2();
    let hi_oct = (f_hi / f_hz).log2();
    let w_lo = if lo_oct >= trans_oct {
        1.0
    } else {
        0.5 * (1.0 - (PI * lo_oct / trans_oct).cos())
    };
    let w_hi = if hi_oct >= trans_oct {
        1.0
    } else {
        0.5 * (1.0 - (PI * hi_oct / trans_oct).cos())
    };
    w_lo.min(w_hi)
}
