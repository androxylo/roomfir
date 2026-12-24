// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Theoretical rectangular (shoebox) room eigenfrequency and standing-wave pressure model
//! (Issue #8, Workstream A2).
//!
//! Coordinate convention (shared with [`RoomGeometryConfig`] and `analysis::reflections`):
//! - Origin `[0, 0, 0]` is the front-left-floor corner of the room.
//! - `x in [0, W]`: room width (`0` = left wall, `W` = right wall).
//! - `y in [0, D]`: room depth (`0` = front wall behind speakers, `D` = back wall behind listener).
//! - `z in [0, H]`: room height (`0` = floor, `H` = ceiling).

use std::f64::consts::PI;

use serde::{Deserialize, Serialize};

use crate::analysis::reflections::SPEED_OF_SOUND_M_S;
use crate::config::RoomGeometryConfig;
use crate::io::Channel;

/// Default upper frequency limit for shoebox eigenfrequency enumeration (Hz).
pub const DEFAULT_MODAL_FMAX_HZ: f64 = 300.0;

/// Physical standing-wave category of a shoebox room eigenmode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModeKind {
    /// One non-zero index (`1D` wave between two parallel walls — strongest energy & slowest decay).
    Axial,
    /// Two non-zero indices (`2D` wave across four boundaries).
    Tangential,
    /// Three non-zero indices (`3D` wave across all six boundaries).
    Oblique,
}

impl ModeKind {
    /// Relative acoustic energy weight of this mode class (axial > tangential > oblique).
    #[inline]
    pub fn energy_weight(self) -> f64 {
        match self {
            Self::Axial => 1.0,
            Self::Tangential => 0.65,
            Self::Oblique => 0.35,
        }
    }
}

/// One theoretical shoebox room eigenmode with speaker excitation and listener susceptibility.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModalPrediction {
    /// Theoretical eigenfrequency `f(nx,ny,nz) = (c/2) * sqrt((nx/Lx)^2 + (ny/Ly)^2 + (nz/Lz)^2)` (Hz).
    pub freq_hz: f64,
    /// Mode order indices `(nx, ny, nz)`.
    pub order: (u32, u32, u32),
    /// Axial, tangential, or oblique classification.
    pub kind: ModeKind,
    /// Normalized modal pressure `|p(speaker_L)|` in `0.0..=1.0` (1.0 = antinode / max excitation).
    pub speaker_l_excite_01: f64,
    /// Normalized modal pressure `|p(speaker_R)|` in `0.0..=1.0` (1.0 = antinode / max excitation).
    pub speaker_r_excite_01: f64,
    /// Normalized modal pressure `|p(listener)|` in `0.0..=1.0` (1.0 = peak antinode, 0.0 = deep null node).
    pub listener_level_01: f64,
    /// Dominant spatial axis index (`0=x/width, 1=y/depth, 2=z/height`) for axial modes (`None` otherwise).
    pub dominant_axis: Option<usize>,
}

impl ModalPrediction {
    /// Speaker excitation `|p(speaker)|` for the given stereo channel.
    #[inline]
    pub fn speaker_excite_01(&self, channel: Channel) -> f64 {
        match channel {
            Channel::Left => self.speaker_l_excite_01,
            Channel::Right => self.speaker_r_excite_01,
        }
    }

    /// Combined source-to-listener modal peak coupling (`0.0..=1.0`), weighted by mode class.
    #[inline]
    pub fn peak_coupling_01(&self, channel: Channel) -> f64 {
        self.kind.energy_weight() * self.speaker_excite_01(channel) * self.listener_level_01
    }

    /// Combined modal-null susceptibility at the listening position (`0.0..=1.0`):
    /// high when the speaker strongly excites the mode (`excite` high) while the listener sits
    /// near a pressure node (`listener_level_01` low).
    #[inline]
    pub fn listener_null_risk_01(&self, channel: Channel) -> f64 {
        self.kind.energy_weight() * self.speaker_excite_01(channel) * (1.0 - self.listener_level_01)
    }
}

/// Normalized standing-wave pressure magnitude `|cos(nx*pi*x/Lx) * cos(ny*pi*y/Ly) * cos(nz*pi*z/Lz)|`
/// in `[0.0, 1.0]` at any point inside a rectangular shoebox room.
#[inline]
pub fn modal_pressure_01(dims_m: [f64; 3], order: (u32, u32, u32), point_m: [f64; 3]) -> f64 {
    let ns = [order.0, order.1, order.2];
    let mut prod = 1.0_f64;
    for i in 0..3 {
        if ns[i] > 0 && dims_m[i] > 1e-9 {
            let phase = f64::from(ns[i]) * PI * (point_m[i] / dims_m[i]).clamp(0.0, 1.0);
            prod *= phase.cos().abs();
        }
    }
    prod.clamp(0.0, 1.0)
}

/// Maximum number of shoebox eigenmodes enumerated in a single `predict_modes` call (M4 DoS guard).
pub const MAX_ENUMERATED_MODES: usize = 20_000;

/// Compute exact shoebox room eigenfrequency `f(nx,ny,nz)` in Hz.
/// Returns `f64::NAN` if any room dimension with a non-zero modal index is non-positive or non-finite.
#[inline]
pub fn shoebox_eigenfreq_hz(dims_m: [f64; 3], order: (u32, u32, u32)) -> f64 {
    let mut sum_sq = 0.0_f64;
    for (n, d) in [
        (order.0, dims_m[0]),
        (order.1, dims_m[1]),
        (order.2, dims_m[2]),
    ] {
        if n > 0 {
            if !d.is_finite() || d <= 0.0 {
                return f64::NAN;
            }
            let term = f64::from(n) / d;
            sum_sq += term * term;
        }
    }
    0.5 * SPEED_OF_SOUND_M_S * sum_sq.sqrt()
}

/// Enumerate all rectangular shoebox eigenmodes up to `f_max_hz` (typically `300.0 Hz`), sorted by
/// ascending frequency, with speaker excitation and listener modal-pressure levels.
///
/// Pure deterministic function of [`RoomGeometryConfig`]; validates geometry first and enforces an
/// upper bound (`MAX_ENUMERATED_MODES`) so extreme room volumes + high `f_max_hz` return an error
/// cleanly instead of hanging (M4).
pub fn predict_modes(
    geom: &RoomGeometryConfig,
    f_max_hz: f64,
) -> Result<Vec<ModalPrediction>, String> {
    geom.validate()?;
    if !f_max_hz.is_finite() || f_max_hz <= 0.0 || f_max_hz > 2_000.0 {
        return Err(format!(
            "invalid modal f_max_hz={f_max_hz} (expected in (0, 2000])"
        ));
    }

    let [lx, ly, lz] = geom.dims_m;
    let k_max = (2.0 * f_max_hz) / SPEED_OF_SOUND_M_S;
    let k_max_sq = k_max * k_max;
    let max_nx = (k_max * lx).floor() as u32;
    let max_ny = (k_max * ly).floor() as u32;
    let max_nz = (k_max * lz).floor() as u32;

    // M4: O(1) Weyl octant volume check before iterating so e.g. 50 m cube @ 2000 Hz fails fast.
    let weyl_est = (PI / 6.0) * f64::from(max_nx) * f64::from(max_ny) * f64::from(max_nz);
    if weyl_est > (MAX_ENUMERATED_MODES as f64) * 1.25 {
        return Err(format!(
            "modal enumeration for {:.1}x{:.1}x{:.1} m up to {:.0} Hz exceeds safety limit of {MAX_ENUMERATED_MODES} modes (est ~{:.0}); reduce f_max_hz",
            lx, ly, lz, f_max_hz, weyl_est
        ));
    }

    let inv_lx = 1.0 / lx;
    let inv_ly = 1.0 / ly;

    let mut out = Vec::new();
    for nx in 0..=max_nx {
        let tx = f64::from(nx) * inv_lx;
        let tx2 = tx * tx;
        if tx2 > k_max_sq + 1e-12 {
            break;
        }
        for ny in 0..=max_ny {
            let ty = f64::from(ny) * inv_ly;
            let txy2 = tx2 + ty * ty;
            if txy2 > k_max_sq + 1e-12 {
                break;
            }
            let rem_z = (k_max_sq - txy2).max(0.0).sqrt();
            let nz_lim = ((rem_z * lz).floor() as u32).min(max_nz);
            for nz in 0..=nz_lim {
                if nx == 0 && ny == 0 && nz == 0 {
                    continue;
                }
                let f = shoebox_eigenfreq_hz(geom.dims_m, (nx, ny, nz));
                if !f.is_finite() || f > f_max_hz + 1e-9 {
                    break;
                }
                if out.len() >= MAX_ENUMERATED_MODES {
                    return Err(format!(
                        "modal enumeration exceeded safety limit of {MAX_ENUMERATED_MODES} modes; reduce f_max_hz"
                    ));
                }
                let nonzero = usize::from(nx > 0) + usize::from(ny > 0) + usize::from(nz > 0);
                let kind = match nonzero {
                    1 => ModeKind::Axial,
                    2 => ModeKind::Tangential,
                    _ => ModeKind::Oblique,
                };
                let dominant_axis = if kind == ModeKind::Axial {
                    if nx > 0 {
                        Some(0)
                    } else if ny > 0 {
                        Some(1)
                    } else {
                        Some(2)
                    }
                } else {
                    None
                };

                let speaker_l_excite_01 =
                    modal_pressure_01(geom.dims_m, (nx, ny, nz), geom.speaker_l_m);
                let speaker_r_excite_01 =
                    modal_pressure_01(geom.dims_m, (nx, ny, nz), geom.speaker_r_m);
                let listener_level_01 =
                    modal_pressure_01(geom.dims_m, (nx, ny, nz), geom.listener_m);

                out.push(ModalPrediction {
                    freq_hz: f,
                    order: (nx, ny, nz),
                    kind,
                    speaker_l_excite_01,
                    speaker_r_excite_01,
                    listener_level_01,
                    dominant_axis,
                });
            }
        }
    }

    out.sort_by(|a, b| {
        a.freq_hz
            .total_cmp(&b.freq_hz)
            .then_with(|| a.order.cmp(&b.order))
    });
    Ok(out)
}

/// Find the closest predicted eigenmode within relative tolerance `rel_tol` (e.g. `0.07` = ±7% for
/// approximate ±10 cm room dimensions), preferring stronger mode classes (axial > tangential) and
/// higher listener/speaker coupling when multiple modes lie within tolerance.
pub fn match_nearest_mode<'a>(
    modes: &'a [ModalPrediction],
    freq_hz: f64,
    channel: Option<Channel>,
    rel_tol: f64,
) -> Option<&'a ModalPrediction> {
    if !freq_hz.is_finite() || freq_hz <= 0.0 || rel_tol <= 0.0 {
        return None;
    }
    modes
        .iter()
        .filter(|m| ((m.freq_hz - freq_hz).abs() / freq_hz) <= rel_tol)
        .max_by(|a, b| {
            let score = |m: &ModalPrediction| -> f64 {
                let proximity = 1.0 - ((m.freq_hz - freq_hz).abs() / (freq_hz * rel_tol)).min(1.0);
                let excite = match channel {
                    Some(ch) => m.speaker_excite_01(ch),
                    None => m.speaker_l_excite_01.max(m.speaker_r_excite_01),
                };
                let coupling = 0.35 + 0.65 * (0.5 * excite + 0.5 * m.listener_level_01);
                m.kind.energy_weight() * coupling * (0.45 + 0.55 * proximity)
            };
            score(a).total_cmp(&score(b))
        })
}
