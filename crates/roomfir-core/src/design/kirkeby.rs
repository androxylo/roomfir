// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Soft-limited, Lipschitz slope-limited magnitude correction shaping with frequency-dependent
//! cut/boost envelopes `C(f)` / `B(f)`, continuous C4 null-guard shoulders, optional parametric
//! modal notches, natural LF rolloff protection, and smooth unity tapering at band edges.
//!
//! Note: Legacy `KirkebyConfig` / `design_kirkeby_magnitude*` names are retained as
//! compatibility aliases/wrappers around [`MagnitudeShapingConfig`] and
//! [`design_magnitude_correction_with_modal`]. The pipeline no longer computes an inert
//! `H* / (|H|^2 + beta)` Kirkeby inverse term (`FIR-4`).

use std::f64::consts::PI;

use crate::analysis::db_to_mag;
use crate::config::FilterDesignConfig;
use crate::design::modal::{ModalEqResult, ModalNotch};
use crate::design::null_guard::NullGuardMap;
use crate::target::AdaptiveTarget;

/// Parameters controlling frequency-dependent soft-limited, Lipschitz slope-limited magnitude
/// correction shaping (`FIR-4`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MagnitudeShapingConfig {
    /// Raised-cosine transition width (in octaves) to unity at `[corr_min_hz, corr_max_hz]` (default `0.15`).
    pub edge_transition_oct: f64,
    /// Maximum positive boost allowed anywhere (dB, default `6.0`, C3).
    pub max_boost_db: f64,
    /// Maximum cut allowed anywhere (dB, default `20.0`).
    pub max_cut_db: f64,
    /// Lower edge of active correction band (Hz, default `20.0`).
    pub corr_min_hz: f64,
    /// Upper edge of active correction band (Hz, default `20_000.0`).
    pub corr_max_hz: f64,
    /// Fraction in `[0.0, 1.0]` scaling positive dip boosts (cuts are never scaled, `FIR-14`).
    pub dip_fill: f64,
}

/// Backward-compatible alias for [`MagnitudeShapingConfig`].
pub type KirkebyConfig = MagnitudeShapingConfig;

impl Default for MagnitudeShapingConfig {
    fn default() -> Self {
        Self {
            // 0.15-octave smooth raised-cosine edge taper keeps 22.2 Hz - 18.0 kHz at full 1.0 weight
            // while still transitioning smoothly to exact 0.0 dB unity at 20 Hz and 20 kHz (C7/RC13).
            edge_transition_oct: 0.15,
            max_boost_db: 6.0,
            max_cut_db: 20.0,
            corr_min_hz: 20.0,
            corr_max_hz: 20_000.0,
            dip_fill: 1.0,
        }
    }
}

impl From<&FilterDesignConfig> for MagnitudeShapingConfig {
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
    /// Designed Q-matched parametric modal notches (`FIR-1, FIR-7`).
    pub modal_notches: Vec<ModalNotch>,
    /// Band-windowed parametric modal notch contribution in dB (`<= 0.0`).
    pub modal_notches_db: Vec<f64>,
}

impl CorrectionCurve {
    /// Return the free-form residual correction curve with parametric modal notches removed.
    pub fn freeform_correction_db(&self) -> Vec<f64> {
        self.correction_db
            .iter()
            .enumerate()
            .map(|(i, &g)| g - self.modal_notches_db.get(i).copied().unwrap_or(0.0))
            .collect()
    }
}

/// Default exponent `p` for the C-infinity soft limiter and soft-min combiners (`FIR-1,5,6`).
pub const SOFT_LIMIT_POWER: f64 = 4.0;

const CUT_KNOTS: [(f64, f64); 6] = [
    (20.0, 15.0),
    (150.0, 15.0),
    (400.0, 8.0),
    (2_000.0, 5.0),
    (8_000.0, 3.0),
    (20_000.0, 3.0),
];

const BOOST_KNOTS: [(f64, f64); 5] = [
    (20.0, 6.0),
    (200.0, 6.0),
    (1_000.0, 3.0),
    (5_000.0, 2.0),
    (20_000.0, 1.5),
];

const SLOPE_KNOTS: [(f64, f64); 4] = [
    (20.0, 24.0),
    (200.0, 24.0),
    (2_000.0, 12.0),
    (20_000.0, 6.0),
];

fn interp_log2(f_hz: f64, knots: &[(f64, f64)]) -> f64 {
    let f = f_hz.max(1e-6);
    if f <= knots[0].0 {
        return knots[0].1;
    }
    let last = knots[knots.len() - 1];
    if f >= last.0 {
        return last.1;
    }
    let lf = f.log2();
    for pair in knots.windows(2) {
        let (f0, y0) = pair[0];
        let (f1, y1) = pair[1];
        if f <= f1 {
            let l0 = f0.log2();
            let l1 = f1.log2();
            let t = ((lf - l0) / (l1 - l0).max(1e-12)).clamp(0.0, 1.0);
            return y0 + t * (y1 - y0);
        }
    }
    last.1
}

/// Frequency-dependent maximum cut envelope `C(f)` (dB), capped by `cfg_max_cut_db` (`FIR-6`).
pub fn max_cut_envelope_db(f_hz: f64, cfg_max_cut_db: f64) -> f64 {
    if !cfg_max_cut_db.is_finite() || cfg_max_cut_db <= 0.0 {
        return 0.0;
    }
    interp_log2(f_hz, &CUT_KNOTS).min(cfg_max_cut_db.abs())
}

/// Frequency-dependent maximum boost envelope `B(f)` (dB), scaled by `cfg_max_boost_db / 6.0` (`FIR-6`).
pub fn max_boost_envelope_db(f_hz: f64, cfg_max_boost_db: f64) -> f64 {
    if !cfg_max_boost_db.is_finite() || cfg_max_boost_db <= 0.0 {
        return 0.0;
    }
    interp_log2(f_hz, &BOOST_KNOTS) * (cfg_max_boost_db / 6.0)
}

/// Frequency-dependent free-form Lipschitz slope limit `S(f)` (dB/oct, `FIR-2`).
pub fn slope_limit_db_per_oct(f_hz: f64) -> f64 {
    interp_log2(f_hz, &SLOPE_KNOTS)
}

/// Overflow-safe C-infinity soft knee limiter: linear for `|g| << lim`, smooth asymptote at `±lim`.
pub fn soft_limit(g: f64, lim: f64, p: f64) -> f64 {
    if !g.is_finite() || !lim.is_finite() || lim <= 1e-9 || g == 0.0 {
        return 0.0;
    }
    let p = p.max(1.0);
    let ag = g.abs();
    if ag <= lim {
        g / (1.0 + (ag / lim).powf(p)).powf(1.0 / p)
    } else {
        g.signum() * lim / (1.0 + (lim / ag).powf(p)).powf(1.0 / p)
    }
}

/// Broadband level-matching attenuation offset (dB, `>= 0.0`) derived from the median of
/// `target_db - measured_smooth_db` across `200..=4_000 Hz`, clamped to `[0, |cfg_max_cut_db|]`.
/// Keeps flat L/R sensitivity trimming and `PreferCuts` headroom shifts out of the spectral cut
/// envelope `C(f)` so treble stays matched instead of turning into a shelf (`FIR-6`).
pub fn broadband_cut_offset_db(
    freqs_hz: &[f64],
    target_db: &[f64],
    measured_smooth_db: &[f64],
    cfg_max_cut_db: f64,
) -> f64 {
    let mut diffs: Vec<f64> = freqs_hz
        .iter()
        .zip(target_db.iter().zip(measured_smooth_db.iter()))
        .filter_map(|(&f, (&t, &m))| {
            let d = t - m;
            if (200.0..=4_000.0).contains(&f) && d.is_finite() {
                Some(d)
            } else {
                None
            }
        })
        .collect();
    if diffs.is_empty() {
        return 0.0;
    }
    diffs.sort_by(f64::total_cmp);
    let mid = diffs.len() / 2;
    let med = if diffs.len() % 2 == 1 {
        diffs[mid]
    } else {
        0.5 * (diffs[mid - 1] + diffs[mid])
    };
    (-med).clamp(0.0, cfg_max_cut_db.abs())
}

/// Apply `soft_limit` only to spectral cut excess above `broadband_cut_db`, keeping pure broadband
/// attenuation exact and linear (`FIR-6`).
pub fn soft_limit_with_broadband_cut(
    raw_cut: f64,
    broadband_cut_db: f64,
    spectral_cut_cap_db: f64,
    p: f64,
) -> f64 {
    let c = raw_cut.max(0.0);
    let bb = broadband_cut_db.max(0.0);
    if c <= bb {
        c
    } else {
        bb + soft_limit(c - bb, spectral_cut_cap_db, p)
    }
}

/// Overflow-safe smooth minimum for non-negative caps `a`, `b`: `0 <= out <= min(a, b)`.
pub fn soft_min_nonneg(a: f64, b: f64, p: f64) -> f64 {
    if !a.is_finite() || !b.is_finite() || a <= 1e-9 || b <= 1e-9 {
        return 0.0;
    }
    let p = p.max(1.0);
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    lo / (1.0 + (lo / hi).powf(p)).powf(1.0 / p)
}

/// Exact `O(n)` two-pass cone envelope returning the largest non-negative curve `<= mag` satisfying
/// `|out[k+1] - out[k]| / (log2_f[k+1] - log2_f[k]) <= min(slope[k], slope[k+1])` (`FIR-2`).
pub fn lipschitz_envelope(mag: &[f64], log2_f: &[f64], slope: &[f64]) -> Vec<f64> {
    let n = mag.len();
    let mut out: Vec<f64> = mag
        .iter()
        .map(|&v| if v.is_finite() { v.max(0.0) } else { 0.0 })
        .collect();
    if n < 2 {
        return out;
    }
    for k in 0..(n - 1) {
        let dlf = (log2_f[k + 1] - log2_f[k]).max(0.0);
        let s_edge = slope[k].min(slope[k + 1]).max(0.0);
        out[k + 1] = out[k + 1].min(out[k] + s_edge * dlf);
    }
    for k in (0..(n - 1)).rev() {
        let dlf = (log2_f[k + 1] - log2_f[k]).max(0.0);
        let s_edge = slope[k].min(slope[k + 1]).max(0.0);
        out[k] = out[k].min(out[k + 1] + s_edge * dlf);
    }
    out
}

/// Enforce the exact Lipschitz slope bound on a signed curve `boost - cut` across all bins and
/// zero crossings without increasing magnitude, flipping sign, or lifting exact zeros (`FIR-2`).
pub fn lipschitz_limit_signed(
    boost: &[f64],
    cut: &[f64],
    log2_f: &[f64],
    slope: &[f64],
) -> (Vec<f64>, Vec<f64>) {
    let n = boost.len();
    let mut b = lipschitz_envelope(boost, log2_f, slope);
    let mut c = lipschitz_envelope(cut, log2_f, slope);

    // Enforce disjoint support defensively.
    for i in 0..n {
        if b[i] > 0.0 && c[i] > 0.0 {
            if b[i] >= c[i] {
                b[i] -= c[i];
                c[i] = 0.0;
            } else {
                c[i] -= b[i];
                b[i] = 0.0;
            }
        }
    }

    // Clamp zero-crossing edges where |b - (-c)| = b + c could otherwise exceed S * dlf.
    if n >= 2 {
        for k in 0..(n - 1) {
            let d_max = slope[k].min(slope[k + 1]).max(0.0) * (log2_f[k + 1] - log2_f[k]).max(0.0);
            if b[k] > 0.0 && c[k + 1] > 0.0 && b[k] + c[k + 1] > d_max {
                let scale = d_max / (b[k] + c[k + 1]);
                b[k] *= scale;
                c[k + 1] *= scale;
            }
            if c[k] > 0.0 && b[k + 1] > 0.0 && c[k] + b[k + 1] > d_max {
                let scale = d_max / (c[k] + b[k + 1]);
                c[k] *= scale;
                b[k + 1] *= scale;
            }
        }
    }

    let b = lipschitz_envelope(&b, log2_f, slope);
    let c = lipschitz_envelope(&c, log2_f, slope);
    (b, c)
}

/// Compute a frequency-dependent, soft-limited, Lipschitz slope-limited magnitude correction curve
/// without parametric modal notches (delegates to [`design_magnitude_correction_with_modal`]).
///
/// Enforces:
/// - **C3 / FIR-6:** frequency-dependent boost envelope `B(f)` and cut envelope `C(f)` with smooth
///   `soft_limit` knees, `0 dB` below speaker's LF protection corner, and smooth boost suppression
///   at resonance/decay/harmonic-flagged bands.
/// - **C4 / FIR-5:** `0 dB` boost at non-minimum-phase and position-dependent nulls via continuous
///   `null_severity_01` cosine shoulders with no boolean cliff or post-smooth re-clamp corners.
/// - **FIR-2:** exact `O(n)` two-pass Lipschitz slope limit `S(f)` on the signed free-form curve.
/// - **C7 prep:** smooth unity taper to `0.0 dB` outside `[corr_min_hz, min(corr_max_hz, 0.45 * meas_fs)]`.
pub fn design_magnitude_correction(
    freqs_hz: &[f64],
    measured_smooth_db: &[f64],
    target: &AdaptiveTarget,
    null_guard: &NullGuardMap,
    meas_sample_rate_hz: u32,
    cfg: &MagnitudeShapingConfig,
) -> Result<CorrectionCurve, String> {
    design_magnitude_correction_with_modal(
        freqs_hz,
        measured_smooth_db,
        target,
        null_guard,
        meas_sample_rate_hz,
        cfg,
        None,
        None,
    )
}

/// Backward-compatible wrapper for [`design_magnitude_correction`].
pub fn design_kirkeby_magnitude(
    freqs_hz: &[f64],
    measured_smooth_db: &[f64],
    target: &AdaptiveTarget,
    null_guard: &NullGuardMap,
    meas_sample_rate_hz: u32,
    cfg: &MagnitudeShapingConfig,
) -> Result<CorrectionCurve, String> {
    design_magnitude_correction(
        freqs_hz,
        measured_smooth_db,
        target,
        null_guard,
        meas_sample_rate_hz,
        cfg,
    )
}

/// Compute a frequency-dependent, soft-limited, Lipschitz slope-limited residual correction curve
/// combined with unclamped parametric modal notches (`FIR-1, FIR-2, FIR-5, FIR-6, FIR-7`).
///
/// When `post_modal_envelope_db` is supplied (re-smoothed on `raw + modal_notches_db` so a
/// nonlinear Hölder `p > 2` envelope does not leave ghost ears flanking a sharp modal notch), the
/// residual stage uses `target_db - post_modal_envelope_db` directly. Modal notches spend budget
/// from the residual cut envelope `C(f)`, suppress residual boost inside the notch via a
/// raised-cosine factor, and are added back strictly after `lipschitz_limit_signed` (before
/// band-edge windowing) so parametric pole-cancelling notches are never clamped or slope-limited.
#[allow(clippy::too_many_arguments)]
pub fn design_magnitude_correction_with_modal(
    freqs_hz: &[f64],
    measured_smooth_db: &[f64],
    target: &AdaptiveTarget,
    null_guard: &NullGuardMap,
    meas_sample_rate_hz: u32,
    cfg: &MagnitudeShapingConfig,
    modal: Option<&ModalEqResult>,
    post_modal_envelope_db: Option<&[f64]>,
) -> Result<CorrectionCurve, String> {
    let n = freqs_hz.len();
    if n < 2
        || measured_smooth_db.len() != n
        || target.target_db.len() != n
        || target.max_boost_cap_db.len() != n
        || null_guard.null_severity_01.len() != n
    {
        return Err("design_magnitude_correction input array length mismatch".to_string());
    }
    if let Some(m) = modal
        && m.notches_db.len() != n
    {
        return Err(format!(
            "design_magnitude_correction_with_modal notches_db length {} != freqs_hz length {n}",
            m.notches_db.len()
        ));
    }
    if let Some(pm) = post_modal_envelope_db
        && pm.len() != n
    {
        return Err(format!(
            "design_magnitude_correction_with_modal post_modal_envelope_db length {} != freqs_hz length {n}",
            pm.len()
        ));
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
    let eff_low_hz = cfg
        .corr_min_hz
        .max(grid_min)
        .min(eff_high_hz * 0.5)
        .max(1.0);
    let trans_oct = cfg.edge_transition_oct.max(0.05);

    let target_max_ref = target
        .max_boost_cap_db
        .iter()
        .copied()
        .fold(0.0_f64, f64::max)
        .max(cfg.max_boost_db);
    let log2_f: Vec<f64> = freqs_hz.iter().map(|&f| f.max(1e-6).log2()).collect();
    let slope_lim: Vec<f64> = freqs_hz
        .iter()
        .map(|&f| slope_limit_db_per_oct(f))
        .collect();

    let bb_cut = broadband_cut_offset_db(
        freqs_hz,
        &target.target_db,
        measured_smooth_db,
        cfg.max_cut_db,
    );
    let remaining_cut_room = (cfg.max_cut_db.abs() - bb_cut).max(0.0);

    let mut boost_pre = Vec::with_capacity(n);
    let mut cut_pre = Vec::with_capacity(n);
    let mut effective_boost_cap_db = Vec::with_capacity(n);

    for i in 0..n {
        let f = freqs_hz[i];
        let notch_i = modal.map_or(0.0, |m| m.notches_db[i].min(0.0));
        let b_env = max_boost_envelope_db(f, cfg.max_boost_db);
        let spectral_cut_cap = (max_cut_envelope_db(f, cfg.max_cut_db) + notch_i)
            .max(0.25)
            .min(remaining_cut_room);
        let target_factor = if target_max_ref > 1e-9 {
            (target.max_boost_cap_db[i] / target_max_ref).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let null_factor = 1.0 - null_guard.null_severity_01[i].clamp(0.0, 1.0);
        let modal_boost_factor = modal_notch_boost_factor(notch_i);
        let eff_cap = (b_env * target_factor * null_factor * modal_boost_factor).max(0.0);
        effective_boost_cap_db.push(eff_cap);

        let desired_db = if let Some(pm) = post_modal_envelope_db {
            target.target_db[i] - pm[i]
        } else {
            target.target_db[i] - (measured_smooth_db[i] + notch_i)
        };
        let raw_boost = desired_db.max(0.0) * cfg.dip_fill;
        let raw_cut = (-desired_db).max(0.0);
        boost_pre.push(soft_limit(raw_boost, eff_cap, SOFT_LIMIT_POWER));
        cut_pre.push(soft_limit_with_broadband_cut(
            raw_cut,
            bb_cut,
            spectral_cut_cap,
            SOFT_LIMIT_POWER,
        ));
    }

    let (boost, cut) = lipschitz_limit_signed(&boost_pre, &cut_pre, &log2_f, &slope_lim);
    let mut correction_db = Vec::with_capacity(n);
    let mut correction_linear = Vec::with_capacity(n);
    let mut predicted_db = Vec::with_capacity(n);
    let mut modal_notches_db = Vec::with_capacity(n);
    let mut max_boost = 0.0_f64;
    let mut max_cut = 0.0_f64;

    for i in 0..n {
        let band_w = band_window_weight(freqs_hz[i], eff_low_hz, eff_high_hz, trans_oct);
        let notch_i = modal.map_or(0.0, |m| m.notches_db[i].min(0.0));
        let modal_w = notch_i * band_w;
        let resid_w = (boost[i] - cut[i]) * band_w;
        let g = resid_w + modal_w;
        if g > max_boost {
            max_boost = g;
        }
        if g < max_cut {
            max_cut = g;
        }
        modal_notches_db.push(modal_w);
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
        modal_notches: modal.map(|m| m.notches.clone()).unwrap_or_default(),
        modal_notches_db,
    })
}

/// Backward-compatible wrapper for [`design_magnitude_correction_with_modal`].
#[allow(clippy::too_many_arguments)]
pub fn design_kirkeby_magnitude_with_modal(
    freqs_hz: &[f64],
    measured_smooth_db: &[f64],
    target: &AdaptiveTarget,
    null_guard: &NullGuardMap,
    meas_sample_rate_hz: u32,
    cfg: &MagnitudeShapingConfig,
    modal: Option<&ModalEqResult>,
    post_modal_envelope_db: Option<&[f64]>,
) -> Result<CorrectionCurve, String> {
    design_magnitude_correction_with_modal(
        freqs_hz,
        measured_smooth_db,
        target,
        null_guard,
        meas_sample_rate_hz,
        cfg,
        modal,
        post_modal_envelope_db,
    )
}

/// Smooth raised-cosine factor suppressing free-form residual boost inside a parametric modal
/// notch (`1.0` for `notch_db >= -0.5`, `0.0` for `notch_db <= -2.0`).
#[inline]
pub(crate) fn modal_notch_boost_factor(notch_db: f64) -> f64 {
    if notch_db >= -0.5 {
        1.0
    } else if notch_db <= -2.0 {
        0.0
    } else {
        let u = ((-notch_db - 0.5) / 1.5).clamp(0.0, 1.0);
        0.5 * (1.0 + (PI * u).cos())
    }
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
