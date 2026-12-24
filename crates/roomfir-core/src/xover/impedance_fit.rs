// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Parametric driver impedance estimation from schematic values and repeated acoustic
//! measurements (`xo_impedance_estimate`, Step X10, §8.2, D3, D10, D11).
//!
//! Fits `Z(f) = Re + Z_Le(f) + Z_mot(f)` using Huber-weighted Levenberg–Marquardt over:
//! - `naked_probe` vs `driver_naked` ratios: `|M_probe / M_naked| = |Z / (Z + R_probe)|`
//! - `driver_solo(S)` vs `driver_naked` ratios: `|M_solo / M_naked| = |T_w(S; Z)|`
//! - `driver_solo(S1)` vs `driver_solo(S2)` ratios: `|M_solo(S1) / M_solo(S2)| = |T_w(S1; Z) / T_w(S2; Z)|`
//! - Strong DMM `Re` prior (`sigma = 2%`), loose datasheet T/S priors (`sigma = 20-30%`),
//!   and optional weak ZMA/impedance prior (D3).
//!
//! Persists to `drivers/<side>-<way>.zest.yaml` with parameter uncertainties, per-band `|Z|`
//! confidence intervals, information-ranked probe suggestions, and leave-one-out state residuals.

use std::collections::BTreeMap;
use std::f64::consts::PI;

use realfft::num_complex::Complex64;
use serde::{Deserialize, Serialize};

use crate::analysis::LogFreqGrid;
use crate::xover::blocks::{ExpandedWay, expand_way};
use crate::xover::digest::{compute_and_store_digest, load_curves};
use crate::xover::ingest::list_measurements;
use crate::xover::provenance::{JournalEvent, ROOMFIR_GIT_SHA, now_utc_iso8601};
use crate::xover::repo::auto_commit_project;
use crate::xover::schema::{AuthorKind, CurvesTable, DriverSpec, MeasurementKind, Side};
use crate::xover::simulate::eval_expanded_way_at_freq;
use crate::xover::store::{ProjectLock, StoreMutation, XoProjectStore, atomic_write_str};
use crate::xover::units::QuantityKind;
use crate::xover::{TWEETER_MIN_SWEEP_HZ, is_tweeter_way};

pub const XO_ZEST_SCHEMA: &str = "roomfir.xo_zest/1";

/// Parametric electro-mechanical driver impedance model (§8.2):
/// `Z(f) = Re + j*w*Le + (R2 || j*w*L2) + Res / (1 + j * Qms * (f/fs - fs/f))`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DriverImpedanceModel {
    pub re_ohm: f64,
    pub le_mh: f64,
    #[serde(default)]
    pub r2_ohm: f64,
    #[serde(default)]
    pub l2_mh: f64,
    pub res_ohm: f64,
    pub fs_hz: f64,
    pub qms: f64,
}

impl DriverImpedanceModel {
    pub fn nominal_8ohm() -> Self {
        Self {
            re_ohm: 6.4,
            le_mh: 0.45,
            r2_ohm: 0.0,
            l2_mh: 0.0,
            res_ohm: 24.0,
            fs_hz: 55.0,
            qms: 3.5,
        }
    }

    /// Construct a prior-initialized impedance model from `DriverSpec` (DMM `Re` + datasheet T/S).
    /// Uses role-aware defaults when datasheet parameters are missing (e.g., tweeter `fs = 850 Hz`,
    /// `Le = 0.04 mH` instead of woofer defaults, E2-4).
    pub fn from_driver_spec(spec: &DriverSpec, side: Side) -> Self {
        let is_tweeter = spec.role == Some(crate::xover::schema::WayRole::Tweeter);
        Self::from_driver_spec_with_role(spec, side, is_tweeter)
    }

    /// Construct a prior-initialized impedance model with explicit tweeter role flag (E2-4).
    pub fn from_driver_spec_with_role(spec: &DriverSpec, side: Side, is_tweeter: bool) -> Self {
        let nom = spec.nominal_impedance_ohm.unwrap_or(8.0);
        let dmm_re = spec.units.get(&side).and_then(|u| u.re_dmm_ohm);
        let ds = spec.datasheet.as_ref();
        let re = dmm_re
            .or_else(|| ds.and_then(|d| d.re_ohm))
            .unwrap_or(0.8 * nom)
            .max(1.0);
        let default_le = if is_tweeter { 0.04 } else { 0.35 };
        let default_fs = if is_tweeter { 850.0 } else { 65.0 };
        let default_qms = if is_tweeter { 2.5 } else { 3.2 };
        let default_qes = if is_tweeter { 0.85 } else { 0.55 };
        let le_mh = ds.and_then(|d| d.le_mh).unwrap_or(default_le).max(0.01);
        let fs_hz = ds.and_then(|d| d.fs_hz).unwrap_or(default_fs).max(15.0);
        let qms = ds.and_then(|d| d.qms).unwrap_or(default_qms).max(0.3);
        let qes = ds.and_then(|d| d.qes).unwrap_or(default_qes).max(0.1);
        let res_ohm = (re * qms / qes).clamp(1.0, 250.0);
        Self {
            re_ohm: re,
            le_mh,
            r2_ohm: 0.0,
            l2_mh: 0.0,
            res_ohm,
            fs_hz,
            qms,
        }
    }

    /// Evaluate complex driver impedance `Z(f)` in Ohms.
    pub fn eval(&self, freq_hz: f64) -> Complex64 {
        let f = freq_hz.max(1e-6);
        let omega = 2.0 * PI * f;
        let le_h = self.le_mh * 1e-3;
        let mut z = Complex64::new(self.re_ohm, omega * le_h);
        if self.r2_ohm > 1e-6 && self.l2_mh > 1e-6 {
            let z_l2 = Complex64::new(0.0, omega * self.l2_mh * 1e-3);
            let z_r2 = Complex64::new(self.r2_ohm, 0.0);
            z += (z_r2 * z_l2) / (z_r2 + z_l2);
        }
        let detune = f / self.fs_hz.max(1.0) - self.fs_hz.max(1.0) / f;
        let z_mot =
            Complex64::new(self.res_ohm.max(0.0), 0.0) / Complex64::new(1.0, self.qms * detune);
        z + z_mot
    }

    fn from_theta(theta: &[f64; N_PARAMS]) -> Self {
        let l2 = theta[3].exp();
        Self {
            re_ohm: theta[0].exp(),
            le_mh: theta[1].exp(),
            r2_ohm: if l2 > 0.002 { theta[2].exp() } else { 0.0 },
            l2_mh: if l2 > 0.002 { l2 } else { 0.0 },
            res_ohm: theta[4].exp(),
            fs_hz: theta[5].exp(),
            qms: theta[6].exp(),
        }
    }

    fn from_theta_raw(theta: &[f64; N_PARAMS]) -> Self {
        Self {
            re_ohm: theta[0].exp(),
            le_mh: theta[1].exp(),
            r2_ohm: theta[2].exp(),
            l2_mh: theta[3].exp(),
            res_ohm: theta[4].exp(),
            fs_hz: theta[5].exp(),
            qms: theta[6].exp(),
        }
    }

    fn to_theta(&self) -> [f64; N_PARAMS] {
        let r2 = if self.r2_ohm > 0.1 {
            self.r2_ohm
        } else {
            (0.8 * self.re_ohm).max(1.0)
        };
        let l2 = if self.l2_mh > 0.001 {
            self.l2_mh
        } else {
            (0.05 * self.le_mh.max(0.05)).clamp(0.005, 0.5)
        };
        [
            self.re_ohm.max(0.5).ln(),
            self.le_mh.max(0.005).ln(),
            r2.max(0.2).ln(),
            l2.max(0.0005).ln(),
            self.res_ohm.max(0.5).ln(),
            self.fs_hz.max(15.0).ln(),
            self.qms.max(0.2).ln(),
        ]
    }
}

const N_PARAMS: usize = 7;
const MAX_HISTORY_ENTRIES: usize = 50;
const MIN_OBS_TO_PERSIST: usize = 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParamUncertainty {
    pub name: String,
    pub value: f64,
    pub sigma: f64,
    pub rel_sigma_pct: f64,
    pub prior_dominated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ZCurvePoint {
    pub freq_hz: f64,
    pub z_mag_ohm: f64,
    pub z_phase_deg: f64,
    pub z_mag_ci_pct: f64,
    pub unconstrained: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeSuggestion {
    pub rank: usize,
    pub probe_r_ohm: f64,
    pub probe_label: String,
    pub expected_uncertainty_reduction_pct: f64,
    pub target_band_hz: [f64; 2],
    pub rationale: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateLooResidual {
    pub state_id: String,
    pub rms_residual_db: f64,
    pub max_residual_db: f64,
    pub flagged_mismatch: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImpedanceHistoryEntry {
    pub updated_utc: String,
    pub fit_rms_db: f64,
    pub observations_count: usize,
    pub re_ohm: f64,
    pub fs_hz: f64,
    pub le_mh: f64,
}

/// Persisted `drivers/<side>-<way>.zest.yaml` estimate (§8.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImpedanceEstimate {
    pub schema: String,
    pub side: Side,
    pub way: String,
    pub updated_utc: String,
    pub roomfir_commit: String,
    pub model: DriverImpedanceModel,
    pub params: Vec<ParamUncertainty>,
    pub derived_qts_est: f64,
    pub derived_z_min_ohm: f64,
    pub derived_z_min_freq_hz: f64,
    pub fit_rms_db: f64,
    pub measurements_used: Vec<String>,
    pub observations_count: usize,
    pub curve_12oct: Vec<ZCurvePoint>,
    pub unconstrained_bands: Vec<[f64; 2]>,
    pub probe_suggestions: Vec<ProbeSuggestion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub state_residuals: Vec<StateLooResidual>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<ImpedanceHistoryEntry>,
    pub summary: String,
}

/// One frequency-domain observation equation used by the LM impedance fitter.
#[derive(Debug, Clone)]
enum ObsKind {
    /// `|M_probe / M_naked| = |Z / (Z + R_probe)|`
    ProbeOverNaked { r_probe_ohm: f64 },
    /// `|M_solo(S) / M_naked| = |T_w(S; Z)|`
    SoloOverNaked { way: ExpandedWay },
    /// `|M_solo(S1) / M_solo(S2)| = |T_w(S1; Z) / T_w(S2; Z)|`
    SoloOverSolo {
        way_a: ExpandedWay,
        way_b: ExpandedWay,
    },
    /// Weak ZMA/impedance prior `20*log10(|Z(f)|)` (D3, E-13)
    WeakImpedance,
}

#[derive(Debug, Clone)]
struct ImpedanceObs {
    freq_hz: f64,
    measured_db: f64,
    sigma_db: f64,
    kind: ObsKind,
    state_tag: Option<String>,
    state_tag_b: Option<String>,
    /// Non-None for cross-session pairs so variable-projection absorbs session level offset (E-14).
    cross_session_group: Option<usize>,
}

impl ImpedanceObs {
    fn predict_db(&self, model: &DriverImpedanceModel) -> f64 {
        let z = model.eval(self.freq_hz);
        match &self.kind {
            ObsKind::ProbeOverNaked { r_probe_ohm } => {
                let r = Complex64::new(*r_probe_ohm, 0.0);
                let ratio = z / (z + r);
                20.0 * ratio.norm().max(1e-9).log10()
            }
            ObsKind::SoloOverNaked { way } => {
                let t = eval_expanded_way_at_freq(way, self.freq_hz, z)
                    .map(|(t, _)| t)
                    .unwrap_or(Complex64::new(1e-9, 0.0));
                20.0 * t.norm().max(1e-9).log10()
            }
            ObsKind::SoloOverSolo { way_a, way_b } => {
                let ta = eval_expanded_way_at_freq(way_a, self.freq_hz, z)
                    .map(|(t, _)| t.norm())
                    .unwrap_or(1e-9);
                let tb = eval_expanded_way_at_freq(way_b, self.freq_hz, z)
                    .map(|(t, _)| t.norm())
                    .unwrap_or(1e-9);
                20.0 * (ta / tb.max(1e-9)).max(1e-9).log10()
            }
            ObsKind::WeakImpedance => 20.0 * z.norm().max(1e-9).log10(),
        }
    }
}

/// Load `drivers/<side>-<way>.zest.yaml` if present.
pub fn load_impedance_estimate(
    store: &XoProjectStore,
    side: Side,
    way: &str,
) -> Result<Option<ImpedanceEstimate>, String> {
    let p = zest_path(store, side, way);
    if !p.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&p)
        .map_err(|e| format!("failed to read '{}': {e}", p.display()))?;
    let est: ImpedanceEstimate = serde_yaml::from_str(&text)
        .map_err(|e| format!("failed to parse '{}': {e}", p.display()))?;
    Ok(Some(est))
}

fn zest_path(store: &XoProjectStore, side: Side, way: &str) -> std::path::PathBuf {
    store
        .root()
        .join("drivers")
        .join(format!("{}-{way}.zest.yaml", side.as_str()))
}

/// Fit (or refit) a driver unit's parametric impedance model from all usable naked, probe, and
/// solo crossover measurements on `(side, way)`, persist `drivers/<side>-<way>.zest.yaml`,
/// and return the estimate with CIs and ranked probe recommendations (`xo_impedance_estimate`).
pub fn estimate_driver_impedance(
    store: &XoProjectStore,
    side: Side,
    way: &str,
    position_override: Option<&str>,
    actor: AuthorKind,
) -> Result<StoreMutation<ImpedanceEstimate>, String> {
    let project = store.load_project()?;
    let drv_spec = project
        .drivers
        .get(way)
        .ok_or_else(|| format!("unknown driver way '{way}'"))?;
    let position = position_override
        .map(String::from)
        .or_else(|| project.measurement.default_position.clone())
        .unwrap_or_else(|| "P1".to_string());

    let is_tweeter = is_tweeter_way(&project, way);
    let f_min_obs = if is_tweeter {
        TWEETER_MIN_SWEEP_HZ
    } else {
        25.0
    };

    let mut prior_model =
        DriverImpedanceModel::from_driver_spec_with_role(drv_spec, side, is_tweeter);
    // Optional vented-box tuning_hz hint when datasheet fs is absent on a woofer (E-13)
    let has_ds = drv_spec.datasheet.is_some();
    if !is_tweeter
        && drv_spec.datasheet.as_ref().and_then(|d| d.fs_hz).is_none()
        && let Some(fb) = project.speaker.cabinet.as_ref().and_then(|c| c.tuning_hz)
        && fb > 15.0
    {
        prior_model.fs_hz = fb;
    }
    let prior_theta = prior_model.to_theta();
    let has_dmm_re = drv_spec
        .units
        .get(&side)
        .and_then(|u| u.re_dmm_ohm)
        .is_some();

    // Prior standard deviations in log-parameter space (7 parameters: Re, Le, R2, L2, Res, fs, Qms)
    let prior_sigma = [
        if has_dmm_re { 0.025 } else { 0.15 }, // 0: Re (tight DMM anchor: ~2.5%)
        if has_ds { 0.45 } else { 0.85 },      // 1: Le
        1.40,                                  // 2: R2 (LR-2 lossy semi-inductance, E-13)
        2.20, // 3: L2 (can shrink to ~0 for lossless or grow for lossy)
        if has_ds { 0.40 } else { 0.85 }, // 4: Res
        if has_ds { 0.20 } else { 0.60 }, // 5: fs
        if has_ds { 0.30 } else { 0.70 }, // 6: Qms
    ];

    // Collect measurements for (side, way, position)
    let all = list_measurements(store)?;
    let naked_list: Vec<_> = all
        .iter()
        .filter(|m| {
            m.side == side
                && m.position == position
                && m.kind == MeasurementKind::DriverNaked
                && m.active_ways.len() == 1
                && m.active_ways[0] == way
        })
        .collect();
    let probe_list: Vec<_> = all
        .iter()
        .filter(|m| {
            m.side == side
                && m.position == position
                && m.kind == MeasurementKind::NakedProbe
                && m.active_ways.len() == 1
                && m.active_ways[0] == way
                && m.probe.is_some()
        })
        .collect();
    let solo_list: Vec<_> = all
        .iter()
        .filter(|m| {
            m.side == side
                && m.position == position
                && m.kind == MeasurementKind::DriverSolo
                && m.active_ways.len() == 1
                && m.active_ways[0] == way
                && m.state.is_some()
        })
        .collect();
    let zma_list: Vec<_> = all
        .iter()
        .filter(|m| {
            m.side == side
                && m.kind == MeasurementKind::Impedance
                && m.active_ways.len() == 1
                && m.active_ways[0] == way
        })
        .collect();

    let mut obs: Vec<ImpedanceObs> = Vec::new();
    let mut meas_used_set = std::collections::BTreeSet::new();
    let mut next_group_id = 0usize;

    // Load all naked curves so we can prefer same-session control sweeps before cross-session fallback (E-14)
    let mut loaded_nakeds: Vec<(&crate::xover::schema::XoMeasurementMeta, CurvesTable)> =
        Vec::new();
    for nm in &naked_list {
        if let Ok(c) = ensure_curves(store, &nm.id) {
            loaded_nakeds.push((nm, c));
        }
    }
    let find_naked_for = |session: Option<&str>| -> Option<(
        &crate::xover::schema::XoMeasurementMeta,
        &CurvesTable,
        bool,
    )> {
        if let Some(sess) = session
            && let Some((nm, c)) = loaded_nakeds
                .iter()
                .rev()
                .find(|(m, _)| m.session.as_deref() == Some(sess))
        {
            return Some((*nm, c, true));
        }
        loaded_nakeds.last().map(|(nm, c)| (*nm, c, false))
    };

    // 1. Probe / Naked observations (subsampled every 2nd bin on 48-PPO grid -> 24-PPO)
    for pm in &probe_list {
        let Some((nm, c_naked, same_sess)) = find_naked_for(pm.session.as_deref()) else {
            break;
        };
        let Some(ref pspec) = pm.probe else { continue };
        let r_probe = pspec
            .measured
            .as_ref()
            .and_then(|u| u.parse(QuantityKind::Resistance).ok())
            .or_else(|| pspec.r.parse(QuantityKind::Resistance).ok());
        let Some(r_ohm) = r_probe.filter(|r| *r > 0.05) else {
            continue;
        };
        let c_probe = ensure_curves(store, &pm.id)?;
        let sig = if same_sess { 0.15 } else { 0.30 };
        let group = if same_sess {
            None
        } else {
            let g = next_group_id;
            next_group_id += 1;
            Some(g)
        };
        meas_used_set.insert(nm.id.clone());
        meas_used_set.insert(pm.id.clone());
        for (idx, (rp, rn)) in c_probe.rows.iter().zip(c_naked.rows.iter()).enumerate() {
            if idx % 2 != 0 || !rp.valid || !rn.valid {
                continue;
            }
            if rp.freq_hz < f_min_obs || rp.freq_hz > 16_000.0 {
                continue;
            }
            let diff = rp.spl_db - rn.spl_db;
            if !diff.is_finite() {
                continue;
            }
            obs.push(ImpedanceObs {
                freq_hz: rp.freq_hz,
                measured_db: diff,
                sigma_db: sig,
                kind: ObsKind::ProbeOverNaked { r_probe_ohm: r_ohm },
                state_tag: None,
                state_tag_b: None,
                cross_session_group: group,
            });
        }
    }

    // Load expanded ways for all solo measurements
    let mut loaded_solos: Vec<(
        &crate::xover::schema::XoMeasurementMeta,
        CurvesTable,
        ExpandedWay,
    )> = Vec::new();
    for sm in &solo_list {
        let Some(ref sid) = sm.state else { continue };
        let Ok(st) = store.load_state(sid) else {
            continue;
        };
        let Some(ws) = st.ways.get(way) else {
            continue;
        };
        let Ok(exp_w) = expand_way(way, ws) else {
            continue;
        };
        let Ok(curves) = ensure_curves(store, &sm.id) else {
            continue;
        };
        loaded_solos.push((sm, curves, exp_w));
    }

    // 2. Solo / Naked observations (if naked exists)
    if !loaded_nakeds.is_empty() {
        for (sm, c_solo, exp_w) in &loaded_solos {
            let Some((nm, c_naked, same_sess)) = find_naked_for(sm.session.as_deref()) else {
                continue;
            };
            let sig = if same_sess { 0.22 } else { 0.38 };
            let group = if same_sess {
                None
            } else {
                let g = next_group_id;
                next_group_id += 1;
                Some(g)
            };
            meas_used_set.insert(nm.id.clone());
            meas_used_set.insert(sm.id.clone());
            let peak_solo = c_solo
                .rows
                .iter()
                .filter(|r| r.valid && r.freq_hz >= f_min_obs && r.spl_db.is_finite())
                .map(|r| r.spl_db)
                .fold(f64::NEG_INFINITY, f64::max);
            for (idx, (rs, rn)) in c_solo.rows.iter().zip(c_naked.rows.iter()).enumerate() {
                if idx % 2 != 0 || !rs.valid || !rn.valid {
                    continue;
                }
                if rs.freq_hz < f_min_obs || rs.freq_hz > 16_000.0 {
                    continue;
                }
                if rs.spl_db < peak_solo - 25.0 {
                    continue;
                }
                let diff = rs.spl_db - rn.spl_db;
                if !diff.is_finite() {
                    continue;
                }
                obs.push(ImpedanceObs {
                    freq_hz: rs.freq_hz,
                    measured_db: diff,
                    sigma_db: sig,
                    kind: ObsKind::SoloOverNaked { way: exp_w.clone() },
                    state_tag: sm.state.clone(),
                    state_tag_b: None,
                    cross_session_group: group,
                });
            }
        }
    } else if loaded_solos.len() >= 2 {
        // 3. States-only mode: pairwise Solo(S_i) / Solo(S_j) ratios across states!
        for i in 0..loaded_solos.len() {
            for j in (i + 1)..loaded_solos.len() {
                let (ma, ca, wa) = &loaded_solos[i];
                let (mb, cb, wb) = &loaded_solos[j];
                if ma.state == mb.state {
                    continue;
                }
                let same_sess = ma.session.is_some() && ma.session == mb.session;
                let group = if same_sess {
                    None
                } else {
                    let g = next_group_id;
                    next_group_id += 1;
                    Some(g)
                };
                meas_used_set.insert(ma.id.clone());
                meas_used_set.insert(mb.id.clone());
                let peak_a = ca
                    .rows
                    .iter()
                    .filter(|r| r.valid && r.spl_db.is_finite())
                    .map(|r| r.spl_db)
                    .fold(f64::NEG_INFINITY, f64::max);
                let peak_b = cb
                    .rows
                    .iter()
                    .filter(|r| r.valid && r.spl_db.is_finite())
                    .map(|r| r.spl_db)
                    .fold(f64::NEG_INFINITY, f64::max);
                for (idx, (ra, rb)) in ca.rows.iter().zip(cb.rows.iter()).enumerate() {
                    if idx % 2 != 0 || !ra.valid || !rb.valid {
                        continue;
                    }
                    if ra.freq_hz < f_min_obs || ra.freq_hz > 16_000.0 {
                        continue;
                    }
                    if ra.spl_db < peak_a - 25.0 || rb.spl_db < peak_b - 25.0 {
                        continue;
                    }
                    let diff = ra.spl_db - rb.spl_db;
                    if !diff.is_finite() {
                        continue;
                    }
                    obs.push(ImpedanceObs {
                        freq_hz: ra.freq_hz,
                        measured_db: diff,
                        sigma_db: if same_sess { 0.25 } else { 0.38 },
                        kind: ObsKind::SoloOverSolo {
                            way_a: wa.clone(),
                            way_b: wb.clone(),
                        },
                        state_tag: ma.state.clone(),
                        state_tag_b: mb.state.clone(),
                        cross_session_group: group,
                    });
                }
            }
        }
    }

    // 4. Optional weak ZMA/impedance prior (D3, E-13)
    if let Some(zm) = zma_list.last()
        && let Ok(cz) = ensure_curves(store, &zm.id)
    {
        meas_used_set.insert(zm.id.clone());
        for (idx, rz) in cz.rows.iter().enumerate() {
            if idx % 4 != 0 || !rz.valid || !rz.spl_db.is_finite() || rz.spl_db <= 0.1 {
                continue;
            }
            if rz.freq_hz < 20.0 || rz.freq_hz > 16_000.0 {
                continue;
            }
            obs.push(ImpedanceObs {
                freq_hz: rz.freq_hz,
                measured_db: 20.0 * rz.spl_db.log10(),
                sigma_db: 1.5, // weak prior only per D3
                kind: ObsKind::WeakImpedance,
                state_tag: None,
                state_tag_b: None,
                cross_session_group: None,
            });
        }
    }

    // Filter any residual non-finite observations upfront (E-18)
    obs.retain(|o| {
        o.freq_hz.is_finite()
            && o.measured_db.is_finite()
            && o.sigma_db.is_finite()
            && o.sigma_db > 0.0
    });

    // E-17: if fewer than MIN_OBS_TO_PERSIST observations exist, return an unpersisted prior-only
    // estimate without overwriting drivers/<side>-<way>.zest.yaml!
    if obs.len() < MIN_OBS_TO_PERSIST {
        let mut cov = [[0.0_f64; N_PARAMS]; N_PARAMS];
        for i in 0..N_PARAMS {
            cov[i][i] = prior_sigma[i] * prior_sigma[i];
        }
        let param_names = [
            "re_ohm", "le_mh", "r2_ohm", "l2_mh", "res_ohm", "fs_hz", "qms",
        ];
        let raw_m = DriverImpedanceModel::from_theta_raw(&prior_theta);
        let param_vals = [
            raw_m.re_ohm,
            raw_m.le_mh,
            raw_m.r2_ohm,
            raw_m.l2_mh,
            raw_m.res_ohm,
            raw_m.fs_hz,
            raw_m.qms,
        ];
        let params: Vec<ParamUncertainty> = (0..N_PARAMS)
            .map(|i| ParamUncertainty {
                name: param_names[i].to_string(),
                value: round3(param_vals[i]),
                sigma: round3(param_vals[i] * prior_sigma[i]),
                rel_sigma_pct: round1((prior_sigma[i] * 100.0).min(200.0)),
                prior_dominated: true,
            })
            .collect();
        let grid12 = LogFreqGrid::new(20.0, 20_000.0, 12.0)?;
        let mut curve_12oct = Vec::with_capacity(grid12.len());
        let mut z_min_ohm = f64::INFINITY;
        let mut z_min_freq = 20.0;
        for &f in &grid12.freqs_hz {
            let z = prior_model.eval(f);
            let zm = z.norm();
            if f >= 80.0 && zm < z_min_ohm {
                z_min_ohm = zm;
                z_min_freq = f;
            }
            curve_12oct.push(ZCurvePoint {
                freq_hz: round1(f),
                z_mag_ohm: round2(zm),
                z_phase_deg: round1(z.arg().to_degrees()),
                z_mag_ci_pct: round1((prior_sigma[0] * 100.0).max(25.0)),
                unconstrained: true,
            });
        }
        let derived_qes = prior_model.re_ohm * prior_model.qms / prior_model.res_ohm.max(1e-6);
        let derived_qts =
            (prior_model.qms * derived_qes) / (prior_model.qms + derived_qes).max(1e-6);
        let probe_suggestions = rank_next_probe_suggestions(&prior_model, &cov, f_min_obs);
        let summary = format!(
            "Prior-only impedance estimate for {} {} (unpersisted: only {} obs < {MIN_OBS_TO_PERSIST}; add naked + probe or solo sweeps).",
            side.as_str(),
            way,
            obs.len()
        );
        let est = ImpedanceEstimate {
            schema: XO_ZEST_SCHEMA.to_string(),
            side,
            way: way.to_string(),
            updated_utc: now_utc_iso8601(),
            roomfir_commit: ROOMFIR_GIT_SHA.to_string(),
            model: prior_model,
            params,
            derived_qts_est: round3(derived_qts),
            derived_z_min_ohm: round2(z_min_ohm),
            derived_z_min_freq_hz: round1(z_min_freq),
            fit_rms_db: 0.0,
            measurements_used: meas_used_set.into_iter().collect(),
            observations_count: obs.len(),
            curve_12oct,
            unconstrained_bands: vec![[20.0, 20_000.0]],
            probe_suggestions,
            state_residuals: Vec::new(),
            history: Vec::new(),
            summary,
        };
        return Ok(StoreMutation {
            value: est,
            commit: crate::xover::repo::GitCommitOutcome {
                committed: false,
                commit_sha: None,
                warning: None,
            },
            warnings: vec![format!(
                "insufficient acoustic observations ({} < {MIN_OBS_TO_PERSIST}); returned prior-only estimate without writing zest.yaml",
                obs.len()
            )],
        });
    }

    // Run Huber-weighted Levenberg–Marquardt optimization with variable-projection cross-session offsets
    let (theta_fit, cov, fit_rms_db) = fit_lm_huber(&obs, prior_theta, prior_sigma);
    if !fit_rms_db.is_finite() || theta_fit.iter().any(|v| !v.is_finite()) {
        return Err("impedance fit produced non-finite parameters".to_string());
    }
    let fitted_model = DriverImpedanceModel::from_theta(&theta_fit);

    let min_observed_hz = obs.iter().map(|o| o.freq_hz).fold(f64::INFINITY, f64::min);

    let param_names = [
        "re_ohm", "le_mh", "r2_ohm", "l2_mh", "res_ohm", "fs_hz", "qms",
    ];
    let raw_vals = DriverImpedanceModel::from_theta_raw(&theta_fit);
    let param_vals = [
        fitted_model.re_ohm,
        fitted_model.le_mh,
        fitted_model.r2_ohm,
        fitted_model.l2_mh,
        fitted_model.res_ohm,
        fitted_model.fs_hz,
        fitted_model.qms,
    ];
    let raw_param_vals = [
        raw_vals.re_ohm,
        raw_vals.le_mh,
        raw_vals.r2_ohm,
        raw_vals.l2_mh,
        raw_vals.res_ohm,
        raw_vals.fs_hz,
        raw_vals.qms,
    ];
    let mut params = Vec::with_capacity(N_PARAMS);
    for i in 0..N_PARAMS {
        let post_var = cov[i][i].max(0.0);
        let prior_var = prior_sigma[i] * prior_sigma[i];
        let log_sig = post_var.sqrt();
        let rel_pct = (log_sig * 100.0).min(200.0);
        // E-15: prior_dominated if data information share < 50% OR if motional resonance (fs/Qms/Res)
        // lies below the observed frequency range (e.g. tweeter swept >= 800 Hz with fs = 680 Hz)!
        let info_share = 1.0 - (post_var / prior_var.max(1e-12));
        let fs_unobserved =
            (i == 4 || i == 5 || i == 6) && min_observed_hz > 0.9 * fitted_model.fs_hz;
        let prior_dom = info_share < 0.50 || fs_unobserved;
        params.push(ParamUncertainty {
            name: param_names[i].to_string(),
            value: round3(param_vals[i]),
            sigma: round3(raw_param_vals[i] * log_sig),
            rel_sigma_pct: round1(rel_pct),
            prior_dominated: prior_dom,
        });
    }

    // E-13: check for model inadequacy (DMM Re prior tension > 3 sigma or high fit RMS)
    let mut extra_warnings = Vec::new();
    if has_dmm_re {
        let re_z = (theta_fit[0] - prior_theta[0]).abs() / prior_sigma[0];
        if re_z > 3.0 {
            extra_warnings.push(format!(
                "model_inadequate: fitted Re ({:.2} Ohm) deviates {:.1} sigma from DMM Re ({:.2} Ohm); check wiring, probe value, or unmodeled impedance behavior",
                fitted_model.re_ohm, re_z, prior_model.re_ohm
            ));
        }
    }
    if fit_rms_db > 0.6 {
        extra_warnings.push(format!(
            "model_inadequate: high impedance fit residual ({fit_rms_db:.2} dB RMS > 0.60 dB); check measurement repeatability or part values"
        ));
    }

    // Compute 1/12-oct |Z|/phase table with linearized CI propagation
    let grid12 = LogFreqGrid::new(20.0, 20_000.0, 12.0)?;
    let mut curve_12oct = Vec::with_capacity(grid12.len());
    let mut z_min_ohm = f64::INFINITY;
    let mut z_min_freq = 20.0;
    for &f in &grid12.freqs_hz {
        let z = fitted_model.eval(f);
        let z_mag = z.norm();
        if f >= 80.0 && z_mag < z_min_ohm {
            z_min_ohm = z_mag;
            z_min_freq = f;
        }
        let mut g = [0.0_f64; N_PARAMS];
        let step = 1e-4;
        for k in 0..N_PARAMS {
            let mut tp = theta_fit;
            let mut tm = theta_fit;
            tp[k] += step;
            tm[k] -= step;
            let zp = DriverImpedanceModel::from_theta_raw(&tp)
                .eval(f)
                .norm()
                .max(1e-9);
            let zm = DriverImpedanceModel::from_theta_raw(&tm)
                .eval(f)
                .norm()
                .max(1e-9);
            g[k] = (zp.ln() - zm.ln()) / (2.0 * step);
        }
        let mut var_ln_z = 0.0_f64;
        for r in 0..N_PARAMS {
            for c in 0..N_PARAMS {
                var_ln_z += g[r] * cov[r][c] * g[c];
            }
        }
        let ci_pct = (var_ln_z.max(0.0).sqrt() * 100.0).min(200.0);
        curve_12oct.push(ZCurvePoint {
            freq_hz: round1(f),
            z_mag_ohm: round2(z_mag),
            z_phase_deg: round1(z.arg().to_degrees()),
            z_mag_ci_pct: round1(ci_pct),
            unconstrained: ci_pct > 15.0,
        });
    }

    let unconstrained_bands = extract_unconstrained_bands(&curve_12oct);
    let probe_suggestions = rank_next_probe_suggestions(&fitted_model, &cov, f_min_obs);
    // E-16: true leave-one-out per-state residuals (refit excluding each state)
    let state_residuals =
        compute_state_residuals_loo(&obs, prior_theta, prior_sigma, &fitted_model);

    let derived_qes = fitted_model.re_ohm * fitted_model.qms / fitted_model.res_ohm.max(1e-6);
    let derived_qts = (fitted_model.qms * derived_qes) / (fitted_model.qms + derived_qes).max(1e-6);

    let now = now_utc_iso8601();
    let lr2_note = if fitted_model.l2_mh > 0.002 {
        format!(
            ", R2={:.1} Ohm || L2={:.2} mH",
            fitted_model.r2_ohm, fitted_model.l2_mh
        )
    } else {
        String::new()
    };
    let summary = format!(
        "Impedance estimate for {} {}: Re={:.2} Ohm, fs={:.1} Hz, Qms={:.2}, Le={:.2} mH{lr2_note} (fit RMS={:.2} dB from {} obs across {} measurement(s)).",
        side.as_str(),
        way,
        fitted_model.re_ohm,
        fitted_model.fs_hz,
        fitted_model.qms,
        fitted_model.le_mh,
        fit_rms_db,
        obs.len(),
        meas_used_set.len()
    );

    // E-19: read-modify-write history INSIDE ProjectLock and cap at MAX_HISTORY_ENTRIES
    let lock = ProjectLock::acquire(store.root())?;
    let prev = load_impedance_estimate(store, side, way)?;
    let mut history = prev.map(|p| p.history).unwrap_or_default();
    history.push(ImpedanceHistoryEntry {
        updated_utc: now.clone(),
        fit_rms_db: round2(fit_rms_db),
        observations_count: obs.len(),
        re_ohm: round3(fitted_model.re_ohm),
        fs_hz: round1(fitted_model.fs_hz),
        le_mh: round3(fitted_model.le_mh),
    });
    if history.len() > MAX_HISTORY_ENTRIES {
        let drop_n = history.len() - MAX_HISTORY_ENTRIES;
        history.drain(0..drop_n);
    }

    let est = ImpedanceEstimate {
        schema: XO_ZEST_SCHEMA.to_string(),
        side,
        way: way.to_string(),
        updated_utc: now,
        roomfir_commit: ROOMFIR_GIT_SHA.to_string(),
        model: fitted_model,
        params,
        derived_qts_est: round3(derived_qts),
        derived_z_min_ohm: round2(z_min_ohm),
        derived_z_min_freq_hz: round1(z_min_freq),
        fit_rms_db: round2(fit_rms_db),
        measurements_used: meas_used_set.into_iter().collect(),
        observations_count: obs.len(),
        curve_12oct,
        unconstrained_bands,
        probe_suggestions,
        state_residuals,
        history,
        summary,
    };

    let p = zest_path(store, side, way);
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let yaml = serde_yaml::to_string(&est).map_err(|e| format!("serialize zest.yaml: {e}"))?;
    atomic_write_str(&p, &yaml)?;
    store.append_journal_unlocked(&JournalEvent::new(
        "impedance_estimated",
        actor,
        Some(side),
        Some(way.to_string()),
        est.summary.clone(),
    ))?;
    drop(lock);

    let commit = auto_commit_project(
        store.root(),
        store.slug(),
        &format!("impedance fit {} {way}", side.as_str()),
        actor,
    );
    let mut warnings = extra_warnings;
    if let Some(w) = commit.warning.clone() {
        warnings.push(w);
    }
    Ok(StoreMutation {
        value: est,
        commit,
        warnings,
    })
}

/// Rank candidate series probe resistors (`2.2R`, `4.7R`, `10R`, `22R`) by expected
/// covariance-trace reduction (`xo_measurement_plan` integration, §8.2, E-20).
pub fn rank_next_probe_suggestions(
    model: &DriverImpedanceModel,
    current_cov: &[[f64; N_PARAMS]; N_PARAMS],
    f_min_hz: f64,
) -> Vec<ProbeSuggestion> {
    let cur_info = invert_nxn(current_cov).unwrap_or([[1.0; N_PARAMS]; N_PARAMS]);
    let cur_trace: f64 = (0..N_PARAMS)
        .map(|i| current_cov[i][i])
        .sum::<f64>()
        .max(1e-12);
    let theta = model.to_theta();

    let band_lo = |lo: f64, hi: f64| -> [f64; 2] {
        let a = lo.max(f_min_hz);
        let b = hi.max(a * 1.5);
        [round1(a), round1(b)]
    };
    let candidates = [
        (
            2.2,
            "2.2R",
            band_lo(2000.0, 12_000.0),
            "constrains Le / HF impedance rise",
        ),
        (
            4.7,
            "4.7R",
            band_lo(200.0, 6000.0),
            "constrains midband |Z| and inductance transition",
        ),
        (
            10.0,
            "10R",
            band_lo(f_min_hz, 4000.0),
            "balanced sensitivity across Re, fs skirt, and Le",
        ),
        (
            22.0,
            "22R",
            band_lo(f_min_hz, 1600.0),
            "maximizes sensitivity around fs motional impedance peak",
        ),
    ];
    let probe_freqs: Vec<f64> = (0..30)
        .map(|i| {
            let t = i as f64 / 29.0;
            f_min_hz * (12_000.0 / f_min_hz).powf(t)
        })
        .collect();

    let mut ranked = Vec::new();
    let step = 1e-4;
    let sigma_probe = 0.2_f64;
    // Match decorrelated information scale used in fit_lm_huber
    let w_probe = 0.25 / (sigma_probe * sigma_probe);

    for (r_ohm, label, band, why) in candidates {
        let mut info = cur_info;
        for &f in &probe_freqs {
            let mut g = [0.0_f64; N_PARAMS];
            let r_c = Complex64::new(r_ohm, 0.0);
            for k in 0..N_PARAMS {
                let mut tp = theta;
                let mut tm = theta;
                tp[k] += step;
                tm[k] -= step;
                let zp = DriverImpedanceModel::from_theta_raw(&tp).eval(f);
                let zm = DriverImpedanceModel::from_theta_raw(&tm).eval(f);
                let yp = 20.0 * (zp / (zp + r_c)).norm().max(1e-9).log10();
                let ym = 20.0 * (zm / (zm + r_c)).norm().max(1e-9).log10();
                g[k] = (yp - ym) / (2.0 * step);
            }
            for r in 0..N_PARAMS {
                for c in 0..N_PARAMS {
                    info[r][c] += w_probe * g[r] * g[c];
                }
            }
        }
        let new_trace = invert_nxn(&info)
            .map(|c| (0..N_PARAMS).map(|i| c[i][i]).sum::<f64>())
            .unwrap_or(cur_trace);
        let red_pct = ((1.0 - new_trace / cur_trace) * 100.0).clamp(0.0, 99.9);
        ranked.push(ProbeSuggestion {
            rank: 0,
            probe_r_ohm: r_ohm,
            probe_label: label.to_string(),
            expected_uncertainty_reduction_pct: round1(red_pct),
            target_band_hz: band,
            rationale: format!("naked_probe({label}) {why}"),
        });
    }
    ranked.sort_by(|a, b| {
        b.expected_uncertainty_reduction_pct
            .total_cmp(&a.expected_uncertainty_reduction_pct)
    });
    for (i, p) in ranked.iter_mut().enumerate() {
        p.rank = i + 1;
    }
    ranked
}

// ---------------------------------------------------------------------------
// Huber-weighted Levenberg-Marquardt solver (7 log-parameters + cross-session VarPro)
// ---------------------------------------------------------------------------

/// Compute optimal MAP cross-session dB level offsets `g_p` (prior sigma = 1.5 dB, E-14).
fn compute_group_offsets(
    obs: &[ImpedanceObs],
    model: &DriverImpedanceModel,
) -> BTreeMap<usize, f64> {
    let inv_var_g = 1.0 / (1.5_f64 * 1.5_f64);
    let mut num: BTreeMap<usize, f64> = BTreeMap::new();
    let mut den: BTreeMap<usize, f64> = BTreeMap::new();
    for o in obs {
        if let Some(g) = o.cross_session_group {
            let w = 1.0 / (o.sigma_db * o.sigma_db);
            let diff = o.measured_db - o.predict_db(model);
            *num.entry(g).or_insert(0.0) += w * diff;
            *den.entry(g).or_insert(inv_var_g) += w;
        }
    }
    num.into_iter()
        .map(|(g, n)| {
            let d = den.get(&g).copied().unwrap_or(inv_var_g).max(1e-12);
            (g, (n / d).clamp(-6.0, 6.0))
        })
        .collect()
}

fn fit_lm_huber(
    obs: &[ImpedanceObs],
    prior_theta: [f64; N_PARAMS],
    prior_sigma: [f64; N_PARAMS],
) -> ([f64; N_PARAMS], [[f64; N_PARAMS]; N_PARAMS], f64) {
    let mut theta = prior_theta;
    let mut lambda = 1e-2_f64;
    let huber_delta = 1.0_f64; // dB
    let step = 1e-4_f64;
    // Decorrelation factor for 24-PPO smoothed observations (prevents data from overwhelming
    // tight DMM Re prior and produces honest posterior covariance, E-13 / E-15).
    let decorr = 4.0_f64;
    let inv_var_g = 1.0 / (1.5_f64 * 1.5_f64);

    // Bounds in log-space to guarantee physical parameters: [Re, Le, R2, L2, Res, fs, Qms]
    let lo = [
        0.5_f64.ln(),
        0.005_f64.ln(),
        0.2_f64.ln(),
        0.0005_f64.ln(),
        0.5_f64.ln(),
        15.0_f64.ln(),
        0.2_f64.ln(),
    ];
    let hi = [
        32.0_f64.ln(),
        15.0_f64.ln(),
        200.0_f64.ln(),
        15.0_f64.ln(),
        300.0_f64.ln(),
        4000.0_f64.ln(),
        25.0_f64.ln(),
    ];

    let eval_cost = |th: &[f64; N_PARAMS]| -> f64 {
        let m = DriverImpedanceModel::from_theta_raw(th);
        let offsets = compute_group_offsets(obs, &m);
        let mut cost = 0.0_f64;
        for o in obs {
            let off = o
                .cross_session_group
                .and_then(|g| offsets.get(&g).copied())
                .unwrap_or(0.0);
            let r = (o.predict_db(&m) + off - o.measured_db) / o.sigma_db;
            let a = r.abs();
            let h = if a <= huber_delta {
                0.5 * a * a
            } else {
                huber_delta * (a - 0.5 * huber_delta)
            };
            cost += h / decorr;
        }
        for &off in offsets.values() {
            cost += 0.5 * off * off * inv_var_g / decorr;
        }
        for i in 0..N_PARAMS {
            let r = (th[i] - prior_theta[i]) / prior_sigma[i];
            cost += 0.5 * r * r;
        }
        cost
    };

    let build_normal_eqs =
        |th: &[f64; N_PARAMS]| -> ([[f64; N_PARAMS]; N_PARAMS], [f64; N_PARAMS]) {
            let model = DriverImpedanceModel::from_theta_raw(th);
            let offsets = compute_group_offsets(obs, &model);
            let mut jtj = [[0.0_f64; N_PARAMS]; N_PARAMS];
            let mut jtr = [0.0_f64; N_PARAMS];

            // Prior contribution
            for i in 0..N_PARAMS {
                let wp = 1.0 / (prior_sigma[i] * prior_sigma[i]);
                jtj[i][i] += wp;
                jtr[i] += wp * (th[i] - prior_theta[i]);
            }

            // Precompute Jacobians & Huber weights so we can apply exact Variable Projection for
            // cross-session level nuisance groups (E-14).
            let mut obs_j: Vec<[f64; N_PARAMS]> = Vec::with_capacity(obs.len());
            let mut obs_w: Vec<f64> = Vec::with_capacity(obs.len());
            let mut obs_res: Vec<f64> = Vec::with_capacity(obs.len());
            let mut grp_wj: BTreeMap<usize, [f64; N_PARAMS]> = BTreeMap::new();
            let mut grp_wsum: BTreeMap<usize, f64> = BTreeMap::new();

            for o in obs {
                let off = o
                    .cross_session_group
                    .and_then(|g| offsets.get(&g).copied())
                    .unwrap_or(0.0);
                let pred = o.predict_db(&model) + off;
                let res = pred - o.measured_db;
                let scaled_abs = (res / o.sigma_db).abs();
                let huber_w = if scaled_abs <= huber_delta {
                    1.0
                } else {
                    huber_delta / scaled_abs
                };
                let w = (huber_w / (o.sigma_db * o.sigma_db)) / decorr;

                let mut j = [0.0_f64; N_PARAMS];
                for k in 0..N_PARAMS {
                    let mut tp = *th;
                    let mut tm = *th;
                    tp[k] += step;
                    tm[k] -= step;
                    let fp = o.predict_db(&DriverImpedanceModel::from_theta_raw(&tp));
                    let fm = o.predict_db(&DriverImpedanceModel::from_theta_raw(&tm));
                    j[k] = (fp - fm) / (2.0 * step);
                }
                if let Some(g) = o.cross_session_group {
                    let acc = grp_wj.entry(g).or_insert([0.0; N_PARAMS]);
                    for k in 0..N_PARAMS {
                        acc[k] += w * j[k];
                    }
                    *grp_wsum.entry(g).or_insert(inv_var_g / decorr) += w;
                }
                obs_j.push(j);
                obs_w.push(w);
                obs_res.push(res);
            }

            for idx in 0..obs.len() {
                let w = obs_w[idx];
                let res = obs_res[idx];
                let mut j = obs_j[idx];
                if let Some(g) = obs[idx].cross_session_group
                    && let (Some(wj), Some(&ws)) = (grp_wj.get(&g), grp_wsum.get(&g))
                    && ws > 1e-12
                {
                    for k in 0..N_PARAMS {
                        j[k] -= wj[k] / ws;
                    }
                }
                for r in 0..N_PARAMS {
                    jtr[r] += w * j[r] * res;
                    for c in 0..N_PARAMS {
                        jtj[r][c] += w * j[r] * j[c];
                    }
                }
            }
            (jtj, jtr)
        };

    let mut cur_cost = eval_cost(&theta);

    for _iter in 0..50 {
        let (jtj, jtr) = build_normal_eqs(&theta);

        // Damped LM normal equations: (J^T W J + lambda * diag(J^T W J)) delta = -J^T W r
        let mut a = jtj;
        let mut rhs = [0.0_f64; N_PARAMS];
        for i in 0..N_PARAMS {
            a[i][i] += lambda * jtj[i][i].max(1e-6);
            rhs[i] = -jtr[i];
        }
        let Some(delta) = solve_nxn(&a, &rhs) else {
            lambda = (lambda * 10.0).min(1e6);
            if lambda >= 1e6 {
                break;
            }
            continue;
        };

        let mut cand = theta;
        let mut max_step = 0.0_f64;
        for i in 0..N_PARAMS {
            let d = delta[i].clamp(-0.6, 0.6);
            cand[i] = (theta[i] + d).clamp(lo[i], hi[i]);
            max_step = max_step.max((cand[i] - theta[i]).abs());
        }
        let cand_cost = eval_cost(&cand);
        if cand_cost.is_finite() && cand_cost < cur_cost {
            let rel_improv = (cur_cost - cand_cost) / cur_cost.max(1e-12);
            theta = cand;
            cur_cost = cand_cost;
            lambda = (lambda * 0.35).max(1e-7);
            if max_step < 1e-5 || rel_improv < 1e-9 {
                break;
            }
        } else {
            lambda = (lambda * 5.0).min(1e6);
            if lambda >= 1e6 || max_step < 1e-8 {
                break;
            }
        }
    }

    // E-15: recompute J^T W J at the FINAL converged theta and scale covariance by max(1, chi2_red)
    let (final_jtj, _) = build_normal_eqs(&theta);
    let final_m = DriverImpedanceModel::from_theta_raw(&theta);
    let final_offsets = compute_group_offsets(obs, &final_m);

    let (fit_rms_db, chi2_red) = if obs.is_empty() {
        (0.0, 1.0)
    } else {
        let mut sq = 0.0_f64;
        let mut chi2 = 0.0_f64;
        for o in obs {
            let off = o
                .cross_session_group
                .and_then(|g| final_offsets.get(&g).copied())
                .unwrap_or(0.0);
            let e = o.predict_db(&final_m) + off - o.measured_db;
            sq += e * e;
            chi2 += (e / o.sigma_db).powi(2) / decorr;
        }
        let n_eff = ((obs.len() as f64) / decorr).max(1.0);
        let dof = (n_eff - N_PARAMS as f64).max(1.0);
        ((sq / obs.len() as f64).sqrt(), (chi2 / dof).max(1.0))
    };

    let mut cov = invert_nxn(&final_jtj).unwrap_or_else(|| {
        let mut c = [[0.0_f64; N_PARAMS]; N_PARAMS];
        for i in 0..N_PARAMS {
            c[i][i] = prior_sigma[i] * prior_sigma[i];
        }
        c
    });
    for row in &mut cov {
        for v in row.iter_mut() {
            *v *= chi2_red;
        }
    }

    (theta, cov, fit_rms_db)
}

fn solve_nxn<const N: usize>(a_in: &[[f64; N]; N], b_in: &[f64; N]) -> Option<[f64; N]> {
    let mut a = *a_in;
    let mut b = *b_in;
    for col in 0..N {
        let mut piv = col;
        let mut best = a[col][col].abs();
        for (r, row) in a.iter().enumerate().skip(col + 1) {
            if row[col].abs() > best {
                best = row[col].abs();
                piv = r;
            }
        }
        if best < 1e-15 {
            return None;
        }
        if piv != col {
            a.swap(col, piv);
            b.swap(col, piv);
        }
        for r in (col + 1)..N {
            let f = a[r][col] / a[col][col];
            for c in col..N {
                a[r][c] -= f * a[col][c];
            }
            b[r] -= f * b[col];
        }
    }
    let mut x = [0.0_f64; N];
    for i in (0..N).rev() {
        let mut s = b[i];
        for j in (i + 1)..N {
            s -= a[i][j] * x[j];
        }
        x[i] = s / a[i][i];
    }
    Some(x)
}

fn invert_nxn<const N: usize>(a: &[[f64; N]; N]) -> Option<[[f64; N]; N]> {
    let mut inv = [[0.0_f64; N]; N];
    for col in 0..N {
        let mut e = [0.0_f64; N];
        e[col] = 1.0;
        let x = solve_nxn(a, &e)?;
        for r in 0..N {
            inv[r][col] = x[r];
        }
    }
    Some(inv)
}

/// True leave-one-out per-state residuals: for each tagged state, refit the impedance model
/// excluding all observations involving that state, then evaluate that state's held-out
/// residuals so a miswired state cannot mask itself by pulling the joint Z fit (E-16).
fn compute_state_residuals_loo(
    obs: &[ImpedanceObs],
    prior_theta: [f64; N_PARAMS],
    prior_sigma: [f64; N_PARAMS],
    joint_model: &DriverImpedanceModel,
) -> Vec<StateLooResidual> {
    let mut state_ids = std::collections::BTreeSet::new();
    for o in obs {
        if let Some(ref s) = o.state_tag {
            state_ids.insert(s.clone());
        }
        if let Some(ref s) = o.state_tag_b {
            state_ids.insert(s.clone());
        }
    }
    let mut out = Vec::with_capacity(state_ids.len());
    for sid in state_ids {
        let held_out: Vec<&ImpedanceObs> = obs
            .iter()
            .filter(|o| {
                o.state_tag.as_deref() == Some(sid.as_str())
                    || o.state_tag_b.as_deref() == Some(sid.as_str())
            })
            .collect();
        if held_out.is_empty() {
            continue;
        }
        let train: Vec<ImpedanceObs> = obs
            .iter()
            .filter(|o| {
                o.state_tag.as_deref() != Some(sid.as_str())
                    && o.state_tag_b.as_deref() != Some(sid.as_str())
            })
            .cloned()
            .collect();
        let eval_model = if train.len() >= 10 {
            let (th_loo, _, _) = fit_lm_huber(&train, prior_theta, prior_sigma);
            DriverImpedanceModel::from_theta(&th_loo)
        } else {
            joint_model.clone()
        };
        let offsets = compute_group_offsets(obs, &eval_model);
        let mut errs = Vec::with_capacity(held_out.len());
        for o in &held_out {
            let off = o
                .cross_session_group
                .and_then(|g| offsets.get(&g).copied())
                .unwrap_or(0.0);
            errs.push(o.predict_db(&eval_model) + off - o.measured_db);
        }
        let rms = (errs.iter().map(|e| e * e).sum::<f64>() / errs.len().max(1) as f64).sqrt();
        let max_e = errs.iter().fold(0.0_f64, |acc, &e| acc.max(e.abs()));
        out.push(StateLooResidual {
            state_id: sid,
            rms_residual_db: round2(rms),
            max_residual_db: round2(max_e),
            flagged_mismatch: rms > 1.0,
        });
    }
    out
}

fn extract_unconstrained_bands(curve: &[ZCurvePoint]) -> Vec<[f64; 2]> {
    let mut bands = Vec::new();
    let mut start: Option<f64> = None;
    let mut prev_f = 20.0;
    for pt in curve {
        if pt.unconstrained {
            if start.is_none() {
                start = Some(pt.freq_hz);
            }
            prev_f = pt.freq_hz;
        } else if let Some(s) = start.take() {
            bands.push([s, prev_f]);
        }
    }
    if let Some(s) = start {
        bands.push([s, prev_f]);
    }
    bands
}

fn ensure_curves(store: &XoProjectStore, meas_id: &str) -> Result<CurvesTable, String> {
    match load_curves(store, meas_id) {
        Ok(c) => Ok(c),
        Err(_) => {
            compute_and_store_digest(store, meas_id, false, AuthorKind::Cli)?;
            load_curves(store, meas_id)
        }
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}
fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}
fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}
