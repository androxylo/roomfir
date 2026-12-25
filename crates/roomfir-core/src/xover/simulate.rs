// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Frequency-domain complex passive crossover simulator (Step X10, §8.1):
//! - ABCD 2-port chain matrices for canonical expanded ladders (`blocks.rs`)
//! - Modified Nodal Analysis (MNA) dense complex linear solver for arbitrary `Netlist` blocks
//! - Whole-speaker input impedance `Z_in(f)`, minimum impedance, phase extremes, and EPDR
//! - Per-element electrical stress (voltage, current, resistor power dissipation)
//! - Acoustic de-embedding (`D_w = M_w / T_w(S)` or `driver_naked`), `xo_what_if`,
//!   `xo_sensitivity`, and `model_mismatch` detection.

use std::collections::BTreeMap;
use std::f64::consts::PI;

use realfft::num_complex::Complex64;
use serde::{Deserialize, Serialize};

use crate::analysis::LogFreqGrid;
use crate::xover::bands::derive_band_plan;
use crate::xover::blocks::{
    ExpandedElement, ExpandedImpedance, ExpandedNetwork, ExpandedPart, ExpandedWay, expand_state,
    expand_way,
};
use crate::xover::digest::{compute_and_store_digest, load_curves};
use crate::xover::impedance_fit::{DriverImpedanceModel, load_impedance_estimate};
use crate::xover::ingest::list_measurements;
use crate::xover::ops::apply_ops;
use crate::xover::schema::{
    AuthorKind, ChangeOp, CurvesTable, MeasurementKind, Polarity, Side, XoProject, XoState,
};
use crate::xover::store::XoProjectStore;
use crate::xover::timing_fit::{
    StoredTimingFits, load_stored_timing_fits, reconstruct_band_min_phase_rad_with_fs,
};
use crate::xover::units::QuantityKind;

type CompareStateResult = (
    Vec<Complex64>,
    Vec<Complex64>,
    Option<Vec<Complex64>>,
    Option<f64>,
    Vec<String>,
);

/// Complex 2-port ABCD chain matrix: `[V_in; I_in] = [[a, b], [c, d]] * [V_out; I_out]`.
#[derive(Debug, Clone, Copy)]
pub struct AbcdMatrix {
    pub a: Complex64,
    pub b: Complex64,
    pub c: Complex64,
    pub d: Complex64,
}

impl AbcdMatrix {
    pub fn identity() -> Self {
        Self {
            a: Complex64::new(1.0, 0.0),
            b: Complex64::new(0.0, 0.0),
            c: Complex64::new(0.0, 0.0),
            d: Complex64::new(1.0, 0.0),
        }
    }

    pub fn series(z: Complex64) -> Self {
        Self {
            a: Complex64::new(1.0, 0.0),
            b: z,
            c: Complex64::new(0.0, 0.0),
            d: Complex64::new(1.0, 0.0),
        }
    }

    pub fn shunt(z: Complex64) -> Self {
        let y = if z.norm() > 1e-12 {
            Complex64::new(1.0, 0.0) / z
        } else {
            Complex64::new(1e12, 0.0)
        };
        Self {
            a: Complex64::new(1.0, 0.0),
            b: Complex64::new(0.0, 0.0),
            c: y,
            d: Complex64::new(1.0, 0.0),
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn mul(self, rhs: Self) -> Self {
        Self {
            a: self.a * rhs.a + self.b * rhs.c,
            b: self.a * rhs.b + self.b * rhs.d,
            c: self.c * rhs.a + self.d * rhs.c,
            d: self.c * rhs.b + self.d * rhs.d,
        }
    }

    /// Voltage transfer `T = V_out / V_in` into load `z_load`.
    pub fn transfer(self, z_load: Complex64) -> Complex64 {
        let denom = self.a * z_load + self.b;
        if denom.norm() < 1e-18 {
            Complex64::new(0.0, 0.0)
        } else {
            z_load / denom
        }
    }

    /// Input impedance `Z_in = V_in / I_in` into load `z_load`.
    pub fn z_in(self, z_load: Complex64) -> Complex64 {
        let denom = self.c * z_load + self.d;
        if denom.norm() < 1e-18 {
            Complex64::new(1e12, 0.0)
        } else {
            (self.a * z_load + self.b) / denom
        }
    }
}

/// Evaluate one leaf [`ExpandedPart`] complex impedance at `freq_hz` (D10 effective value + DCR/ESR, E-34).
pub fn eval_expanded_part(part: &ExpandedPart, freq_hz: f64) -> Result<Complex64, String> {
    let omega = 2.0 * PI * freq_hz.max(1e-6);
    match part.quantity {
        QuantityKind::Resistance => Ok(Complex64::new(part.effective.max(1e-9), 0.0)),
        QuantityKind::Inductance => {
            let r_ser = part.dcr_ohm.unwrap_or(0.0).max(0.0);
            Ok(Complex64::new(r_ser, omega * part.effective.max(1e-15)))
        }
        QuantityKind::Capacitance => {
            let r_ser = part.esr_ohm.unwrap_or(0.0).max(0.0);
            let c = part.effective.max(1e-15);
            Ok(Complex64::new(r_ser, -1.0 / (omega * c)))
        }
        other => Err(format!(
            "part '{}' has non-impedance quantity {:?} (expected R, L, or C)",
            part.path, other
        )),
    }
}

/// Recursively evaluate a composite [`ExpandedImpedance`] at `freq_hz`.
pub fn eval_expanded_impedance(imp: &ExpandedImpedance, freq_hz: f64) -> Result<Complex64, String> {
    match imp {
        ExpandedImpedance::Leaf(p) => eval_expanded_part(p, freq_hz),
        ExpandedImpedance::Series { items } => {
            let mut sum = Complex64::new(0.0, 0.0);
            for it in items {
                sum += eval_expanded_impedance(it, freq_hz)?;
            }
            Ok(sum)
        }
        ExpandedImpedance::Parallel { items } => {
            let mut y_sum = Complex64::new(0.0, 0.0);
            for it in items {
                let z = eval_expanded_impedance(it, freq_hz)?;
                if z.norm() < 1e-12 {
                    return Ok(Complex64::new(1e-12, 0.0));
                }
                y_sum += Complex64::new(1.0, 0.0) / z;
            }
            if y_sum.norm() < 1e-18 {
                Ok(Complex64::new(1e12, 0.0))
            } else {
                Ok(Complex64::new(1.0, 0.0) / y_sum)
            }
        }
    }
}

/// Evaluate a [`ExpandedWay`] chain into `(transfer, z_in)` at `freq_hz` driving `z_load`.
/// Supports both canonical ladder elements AND arbitrary `Netlist` blocks via MNA!
pub fn eval_expanded_way_at_freq(
    way: &ExpandedWay,
    freq_hz: f64,
    z_load: Complex64,
) -> Result<(Complex64, Complex64), String> {
    let mut chain = AbcdMatrix::identity();
    for el in &way.elements {
        match el {
            ExpandedElement::Series { impedance, .. } => {
                let z = eval_expanded_impedance(impedance, freq_hz)?;
                chain = chain.mul(AbcdMatrix::series(z));
            }
            ExpandedElement::Shunt { impedance, .. } => {
                let z = eval_expanded_impedance(impedance, freq_hz)?;
                chain = chain.mul(AbcdMatrix::shunt(z));
            }
            ExpandedElement::ShortSeries { .. } => {}
            ExpandedElement::OpenSeries { .. } => {
                // E-22: preserve upstream shunt impedance seen by the amplifier!
                let z_open = Complex64::new(1e12, 0.0);
                return Ok((Complex64::new(0.0, 0.0), chain.z_in(z_open)));
            }
            ExpandedElement::Netlist { nodes, parts, .. } => {
                let m = netlist_to_abcd(nodes, parts, freq_hz)?;
                chain = chain.mul(m);
            }
        }
    }
    Ok((chain.transfer(z_load), chain.z_in(z_load)))
}

/// Convert an arbitrary 2-port `Netlist` block (`nodes` including `in`, `out`, `gnd`) into its
/// exact frequency-domain ABCD matrix via Modified Nodal Analysis (MNA).
pub fn netlist_to_abcd(
    nodes: &[String],
    parts: &[crate::xover::blocks::ExpandedNetlistPart],
    freq_hz: f64,
) -> Result<AbcdMatrix, String> {
    // Map non-gnd nodes to 0..n_nodes
    let mut node_idx: BTreeMap<&str, usize> = BTreeMap::new();
    let mut idx = 0usize;
    for n in nodes {
        if n != "gnd" && !node_idx.contains_key(n.as_str()) {
            node_idx.insert(n.as_str(), idx);
            idx += 1;
        }
    }
    let in_i = *node_idx
        .get("in")
        .ok_or_else(|| "netlist missing 'in' node".to_string())?;
    let out_i = *node_idx
        .get("out")
        .ok_or_else(|| "netlist missing 'out' node".to_string())?;
    let n = node_idx.len();

    // Build passive admittance matrix Y (n x n)
    let mut y = vec![vec![Complex64::new(0.0, 0.0); n]; n];
    // Tiny Gmin conductance to gnd prevents singular matrices on floating DC nodes
    let gmin = Complex64::new(1e-12, 0.0);
    for (i, row) in y.iter_mut().enumerate() {
        row[i] += gmin;
    }

    for p in parts {
        let z = eval_expanded_part(&p.part, freq_hz)?;
        let adm = if z.norm() > 1e-12 {
            Complex64::new(1.0, 0.0) / z
        } else {
            Complex64::new(1e12, 0.0)
        };
        // E-33: reject unknown node names instead of silently grounding them
        let resolve_node = |name: &str| -> Result<Option<usize>, String> {
            if name == "gnd" {
                Ok(None)
            } else if let Some(&i) = node_idx.get(name) {
                Ok(Some(i))
            } else {
                Err(format!(
                    "netlist part '{}' references undeclared node '{name}'",
                    p.id
                ))
            }
        };
        let a = resolve_node(&p.between[0])?;
        let b = resolve_node(&p.between[1])?;
        if let Some(ia) = a {
            y[ia][ia] += adm;
        }
        if let Some(ib) = b {
            y[ib][ib] += adm;
        }
        if let (Some(ia), Some(ib)) = (a, b) {
            y[ia][ib] -= adm;
            y[ib][ia] -= adm;
        }
    }

    // Solve 2-port open-circuit & short-circuit experiments via MNA:
    // Experiment 1: V_in = 1 V, I_out = 0 (out open) -> unknowns: [V_0..V_{n-1}, I_src_in]
    let m1 = n + 1;
    let mut a1 = vec![vec![Complex64::new(0.0, 0.0); m1]; m1];
    let mut rhs1 = vec![Complex64::new(0.0, 0.0); m1];
    for r in 0..n {
        for c in 0..n {
            a1[r][c] = y[r][c];
        }
    }
    // Current leaving source into node `in`: KCL sum_j Y[in,j] V_j - I_in = 0
    a1[in_i][n] = Complex64::new(-1.0, 0.0);
    a1[n][in_i] = Complex64::new(1.0, 0.0);
    rhs1[n] = Complex64::new(1.0, 0.0);
    let sol1 = solve_complex_linear_system(a1, rhs1)?;
    let v_out_open = sol1[out_i];
    let i_in_open = sol1[n];

    // Experiment 2: V_in = 1 V, V_out = 0 V (out shorted to gnd) -> unknowns: [V_0..V_{n-1}, I_src_in, I_out]
    // where I_out is current flowing OUT of node `out` into the short to gnd.
    let m2 = n + 2;
    let mut a2 = vec![vec![Complex64::new(0.0, 0.0); m2]; m2];
    let mut rhs2 = vec![Complex64::new(0.0, 0.0); m2];
    for r in 0..n {
        for c in 0..n {
            a2[r][c] = y[r][c];
        }
    }
    a2[in_i][n] = Complex64::new(-1.0, 0.0);
    a2[out_i][n + 1] = Complex64::new(1.0, 0.0);
    a2[n][in_i] = Complex64::new(1.0, 0.0);
    a2[n + 1][out_i] = Complex64::new(1.0, 0.0);
    rhs2[n] = Complex64::new(1.0, 0.0);
    rhs2[n + 1] = Complex64::new(0.0, 0.0);
    let sol2 = solve_complex_linear_system(a2, rhs2)?;
    let i_in_short = sol2[n];
    let i_out_short = sol2[n + 1];

    let eps = 1e-18;
    let a = if v_out_open.norm() > eps {
        Complex64::new(1.0, 0.0) / v_out_open
    } else {
        Complex64::new(1e12, 0.0)
    };
    let c = if v_out_open.norm() > eps {
        i_in_open / v_out_open
    } else {
        Complex64::new(0.0, 0.0)
    };
    let b = if i_out_short.norm() > eps {
        Complex64::new(1.0, 0.0) / i_out_short
    } else {
        Complex64::new(1e12, 0.0)
    };
    let d = if i_out_short.norm() > eps {
        i_in_short / i_out_short
    } else {
        Complex64::new(1.0, 0.0)
    };

    Ok(AbcdMatrix { a, b, c, d })
}

/// Dense complex Gaussian elimination with partial pivoting (`A x = b`).
pub(crate) fn solve_complex_linear_system(
    mut a: Vec<Vec<Complex64>>,
    mut b: Vec<Complex64>,
) -> Result<Vec<Complex64>, String> {
    let n = b.len();
    for col in 0..n {
        let mut pivot_row = col;
        let mut pivot_norm = a[col][col].norm();
        for (r, row) in a.iter().enumerate().skip(col + 1) {
            let v = row[col].norm();
            if v > pivot_norm {
                pivot_norm = v;
                pivot_row = r;
            }
        }
        if pivot_norm < 1e-18 {
            return Err("singular linear system in MNA netlist solve".to_string());
        }
        if pivot_row != col {
            a.swap(col, pivot_row);
            b.swap(col, pivot_row);
        }
        let piv = a[col][col];
        for r in (col + 1)..n {
            let factor = a[r][col] / piv;
            if factor.norm() < 1e-24 {
                continue;
            }
            for c in col..n {
                let v = a[col][c];
                a[r][c] -= factor * v;
            }
            let bv = b[col];
            b[r] -= factor * bv;
        }
    }
    let mut x = vec![Complex64::new(0.0, 0.0); n];
    for i in (0..n).rev() {
        let mut sum = b[i];
        for j in (i + 1)..n {
            sum -= a[i][j] * x[j];
        }
        x[i] = sum / a[i][i];
    }
    Ok(x)
}

// ---------------------------------------------------------------------------
// High-level simulation reports (`xo_simulate`, `xo_what_if`, `xo_sensitivity`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElementStressReport {
    pub way: String,
    pub source_id: String,
    pub max_voltage_vrms: f64,
    pub max_current_arms: f64,
    pub max_power_w: f64,
    pub worst_freq_hz: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rated_power_w: Option<f64>,
    pub over_rating: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaySimulationSummary {
    pub way: String,
    pub polarity: Polarity,
    pub impedance_source: String,
    pub passband_gain_db: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minus_3db_hz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minus_6db_hz: Option<f64>,
    pub transfer_db_sample: Vec<[f64; 2]>,
    pub phase_deg_sample: Vec<[f64; 2]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpeakerImpedanceSummary {
    pub z_min_ohm: f64,
    pub z_min_freq_hz: f64,
    pub worst_capacitive_phase_deg: f64,
    pub worst_inductive_phase_deg: f64,
    /// Equivalent Peak Dissipation Resistance minimum (Ohm; Benjamin 1994 proxy).
    pub epdr_min_ohm: f64,
    pub epdr_min_freq_hz: f64,
    pub z_mag_sample: Vec<[f64; 2]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SimulationReport {
    pub state_id: String,
    pub side: Side,
    pub drive_vrms: f64,
    pub ways: BTreeMap<String, WaySimulationSummary>,
    pub input_impedance: SpeakerImpedanceSummary,
    pub part_stress: Vec<ElementStressReport>,
    pub warnings: Vec<String>,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WhatIfBandDelta {
    pub id: String,
    pub range_hz: [f64; 2],
    pub delta_mean_db: f64,
    pub delta_rms_db: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WhatIfReport {
    pub parent_state: String,
    pub side: Side,
    pub ops_count: usize,
    pub predicted_bands: Vec<WhatIfBandDelta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_null_freq_hz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_null_depth_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_xo_hz: Option<f64>,
    pub z_min_before_ohm: f64,
    pub z_min_after_ohm: f64,
    pub warnings: Vec<String>,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SensitivityEntry {
    pub rank: usize,
    pub way: String,
    pub block_id: String,
    pub part_name: String,
    pub current_value: String,
    /// Sensitivity `d(metric) / d(ln(value))` (so a +10% value change shifts metric by `~0.1 * sensitivity`).
    pub sensitivity_per_ln: f64,
    pub delta_for_plus_10pct: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SensitivityReport {
    pub state_id: String,
    pub side: Side,
    pub target_metric: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub band: Option<String>,
    pub baseline_metric_value: f64,
    pub ranked: Vec<SensitivityEntry>,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelMismatchReport {
    pub way: String,
    pub state_id: String,
    pub measurement_id: String,
    pub rms_residual_db: f64,
    pub max_residual_db: f64,
    pub worst_freq_hz: f64,
    pub mismatch_detected: bool,
    pub message: String,
}

/// Resolve the best available driver impedance model for `(side, way)`:
/// 1. Persisted `drivers/<side>-<way>.zest.yaml` (§8.2 fitted model)
/// 2. `DriverSpec` DMM `Re` + datasheet T/S parameters
/// 3. Nominal impedance fallback (`8.0 Ohm`).
pub fn resolve_driver_impedance(
    store: &XoProjectStore,
    project: &XoProject,
    side: Side,
    way: &str,
) -> (DriverImpedanceModel, String) {
    if let Ok(Some(est)) = load_impedance_estimate(store, side, way) {
        return (est.model, format!("zest({})", est.updated_utc));
    }
    if let Some(drv) = project.drivers.get(way) {
        let is_tw = crate::xover::is_tweeter_way(project, way);
        let model = DriverImpedanceModel::from_driver_spec_with_role(drv, side, is_tw);
        let src = if drv.units.get(&side).and_then(|u| u.re_dmm_ohm).is_some() {
            "dmm_re+datasheet".to_string()
        } else if drv.datasheet.is_some() {
            "datasheet".to_string()
        } else {
            "nominal_fallback".to_string()
        };
        return (model, src);
    }
    (
        DriverImpedanceModel::nominal_8ohm(),
        "nominal_8ohm".to_string(),
    )
}

/// Compute exact Benjamin (1994) Equivalent Peak Dissipation Resistance (EPDR, Ohms) for a
/// class-B amplifier driving a complex load of magnitude `z_mag_ohm` and phase `phase_rad` (E-21).
///
/// Maximizes worst-case instantaneous output-device dissipation `(1 - a*sin(theta)) * a * sin(theta - |phi|)`
/// over normalized drive `a in (0, 1]` and phase angle `theta`, then returns `|Z| * 0.25 / P_max`.
pub fn benjamin_epdr_ohm(z_mag_ohm: f64, phase_rad: f64) -> f64 {
    let phi = phase_rad.abs().clamp(0.0, PI * 0.5);
    if phi < 1e-6 {
        return z_mag_ohm;
    }
    let eval_p = |theta: f64| -> f64 {
        let sin_tp = (theta - phi).sin();
        if sin_tp <= 0.0 {
            return 0.0;
        }
        let sin_t = theta.sin();
        // Maximize (1 - a*sin_t) * a over a in (0, 1]: vertex at a = 1 / (2*sin_t) if sin_t > 0.5 else a = 1
        let a = if sin_t > 0.5 { 0.5 / sin_t } else { 1.0 };
        (1.0 - a * sin_t) * a * sin_tp
    };
    // Coarse 1-deg scan over [phi, phi + pi], then 0.05-deg refinement around the peak
    let mut best_theta = phi + PI * 0.5;
    let mut best_p = 0.25_f64;
    let steps = 180usize;
    for k in 0..=steps {
        let th = phi + PI * (k as f64) / (steps as f64);
        let p = eval_p(th);
        if p > best_p {
            best_p = p;
            best_theta = th;
        }
    }
    let dth = PI / (steps as f64);
    for k in -20..=20 {
        let th = best_theta + (k as f64) * (dth / 20.0);
        let p = eval_p(th);
        if p > best_p {
            best_p = p;
        }
    }
    z_mag_ohm * (0.25 / best_p.max(0.25))
}
/// Simulate electrical transfer functions, whole-speaker `Z_in(f)` / EPDR, and per-part stress
/// for a crossover state (`xo_simulate`, §8.1).
pub fn simulate_state(
    store: &XoProjectStore,
    state_id: &str,
    drive_vrms_override: Option<f64>,
) -> Result<SimulationReport, String> {
    let project = store.load_project()?;
    let state = store.load_state(state_id)?;
    let side = state.side.unwrap_or(Side::Left);
    let drive_vrms = drive_vrms_override.unwrap_or(project.measurement.reference_drive_vrms);
    let expanded = expand_state(&state)?;

    let grid = LogFreqGrid::new(20.0, 20_000.0, 12.0)?;
    let mut warnings = Vec::new();
    let mut way_models: BTreeMap<String, (DriverImpedanceModel, String)> = BTreeMap::new();
    for way_id in expanded.ways.keys() {
        way_models.insert(
            way_id.clone(),
            resolve_driver_impedance(store, &project, side, way_id),
        );
    }

    let mut ways_out = BTreeMap::new();
    let mut total_y = vec![Complex64::new(0.0, 0.0); grid.len()];
    let mut part_stress = Vec::new();

    for (way_id, exp_way) in &expanded.ways {
        let (model, src_label) = &way_models[way_id];
        let mut mag_db = Vec::with_capacity(grid.len());
        let mut phase_deg = Vec::with_capacity(grid.len());
        for (i, &f) in grid.freqs_hz.iter().enumerate() {
            let z_load = model.eval(f);
            let (t, z_in) = eval_expanded_way_at_freq(exp_way, f, z_load)?;
            mag_db.push(20.0 * t.norm().max(1e-9).log10());
            phase_deg.push(t.arg().to_degrees());
            if z_in.norm() > 1e-12 {
                total_y[i] += Complex64::new(1.0, 0.0) / z_in;
            }
        }

        let passband_gain_db = mag_db
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max)
            .max(-60.0);
        let minus_3db_hz = find_corner_hz(&grid.freqs_hz, &mag_db, passband_gain_db - 3.0);
        let minus_6db_hz = find_corner_hz(&grid.freqs_hz, &mag_db, passband_gain_db - 6.0);

        let transfer_db_sample = decimate_xy(&grid.freqs_hz, &mag_db, 48);
        let phase_deg_sample = decimate_xy(&grid.freqs_hz, &phase_deg, 48);
        ways_out.insert(
            way_id.clone(),
            WaySimulationSummary {
                way: way_id.clone(),
                polarity: exp_way.polarity,
                impedance_source: src_label.clone(),
                passband_gain_db: round2(passband_gain_db),
                minus_3db_hz: minus_3db_hz.map(round1),
                minus_6db_hz: minus_6db_hz.map(round1),
                transfer_db_sample,
                phase_deg_sample,
            },
        );

        let mut st_items = compute_way_element_stress(
            way_id,
            exp_way,
            state.ways.get(way_id),
            model,
            &grid.freqs_hz,
            drive_vrms,
        )?;
        for s in &st_items {
            if s.over_rating {
                warnings.push(format!(
                    "Element {}.{} dissipates {:.2} W at {:.1} Vrms (exceeds rated {:?} W)",
                    s.way, s.source_id, s.max_power_w, drive_vrms, s.rated_power_w
                ));
            }
        }
        part_stress.append(&mut st_items);
    }

    let mut z_min_ohm = f64::INFINITY;
    let mut z_min_freq_hz = 20.0;
    let mut worst_cap = 0.0_f64;
    let mut worst_ind = 0.0_f64;
    let mut epdr_min_ohm = f64::INFINITY;
    let mut epdr_min_freq_hz = 20.0;
    let mut z_mags = Vec::with_capacity(grid.len());

    for (i, &f) in grid.freqs_hz.iter().enumerate() {
        let z_tot = if total_y[i].norm() > 1e-12 {
            Complex64::new(1.0, 0.0) / total_y[i]
        } else {
            Complex64::new(1e6, 0.0)
        };
        let z_mag = z_tot.norm();
        let phi = z_tot.arg();
        let phi_deg = phi.to_degrees();
        z_mags.push(z_mag);
        if z_mag < z_min_ohm {
            z_min_ohm = z_mag;
            z_min_freq_hz = f;
        }
        if phi_deg < worst_cap {
            worst_cap = phi_deg;
        }
        if phi_deg > worst_ind {
            worst_ind = phi_deg;
        }
        // Exact Benjamin (1994) EPDR (E-21, E-35)
        let epdr = benjamin_epdr_ohm(z_mag, phi);
        if epdr < epdr_min_ohm {
            epdr_min_ohm = epdr;
            epdr_min_freq_hz = f;
        }
    }
    if z_min_ohm < 3.2 {
        warnings.push(format!(
            "Low minimum speaker impedance {:.2} Ohm at {:.0} Hz (check amplifier stability).",
            z_min_ohm, z_min_freq_hz
        ));
    }

    let z_mag_sample = decimate_xy(&grid.freqs_hz, &z_mags, 48);
    let summary = format!(
        "Simulated {} ({}): Z_min={:.2} Ohm @ {:.0} Hz (EPDR min {:.2} Ohm), phase [{:+.1}..{:+.1}] deg, {} warning(s).",
        state_id,
        side.as_str(),
        z_min_ohm,
        z_min_freq_hz,
        epdr_min_ohm,
        worst_cap,
        worst_ind,
        warnings.len()
    );

    Ok(SimulationReport {
        state_id: state_id.to_string(),
        side,
        drive_vrms,
        ways: ways_out,
        input_impedance: SpeakerImpedanceSummary {
            z_min_ohm: round2(z_min_ohm),
            z_min_freq_hz: round1(z_min_freq_hz),
            worst_capacitive_phase_deg: round1(worst_cap),
            worst_inductive_phase_deg: round1(worst_ind),
            epdr_min_ohm: round2(epdr_min_ohm),
            epdr_min_freq_hz: round1(epdr_min_freq_hz),
            z_mag_sample,
        },
        part_stress,
        warnings,
        summary,
    })
}

/// Predict acoustic impact of applying candidate `ops` to `parent_state_id` BEFORE soldering
/// (`xo_what_if`, §8.1). Uses `driver_naked` (preferred) or de-embedded `driver_solo` + stored `τ`.
pub fn predict_what_if(
    store: &XoProjectStore,
    parent_state_id: &str,
    ops: &[ChangeOp],
    position_override: Option<&str>,
) -> Result<WhatIfReport, String> {
    let project = store.load_project()?;
    let parent = store.load_state(parent_state_id)?;
    let side = parent.side.unwrap_or(Side::Left);
    let candidate = apply_ops(&parent, ops)?;
    let position = position_override
        .map(String::from)
        .or_else(|| project.measurement.default_position.clone())
        .unwrap_or_else(|| "P1".to_string());

    let exp_parent = expand_state(&parent)?;
    let exp_cand = expand_state(&candidate)?;
    let grid = LogFreqGrid::new(20.0, 20_000.0, 24.0)?;

    let mut way_models: BTreeMap<String, DriverImpedanceModel> = BTreeMap::new();
    for w in &project.speaker.ways {
        way_models.insert(
            w.clone(),
            resolve_driver_impedance(store, &project, side, w).0,
        );
    }

    let timing_fits = load_stored_timing_fits(store).unwrap_or_default();
    let driver_cache = load_driver_cache(
        store,
        &project,
        side,
        parent_state_id,
        &position,
        &exp_parent,
        &way_models,
        &grid,
    )?;
    let (sum_parent, sum_cand, null_cand, xo_hz_cand, mut warnings) = predict_acoustic_pair_cached(
        &project,
        side,
        &position,
        &exp_parent,
        &exp_cand,
        &way_models,
        &timing_fits,
        &driver_cache,
        &grid,
    )?;

    let bands = derive_band_plan(&project);
    let mut predicted_bands = Vec::new();
    for b in &bands {
        let mut diffs = Vec::new();
        for (i, &f) in grid.freqs_hz.iter().enumerate() {
            if f >= b.range_hz[0] && f <= b.range_hz[1] {
                let d_before = 20.0 * sum_parent[i].norm().max(1e-9).log10();
                let d_after = 20.0 * sum_cand[i].norm().max(1e-9).log10();
                diffs.push(d_after - d_before);
            }
        }
        if !diffs.is_empty() {
            let mean = diffs.iter().sum::<f64>() / diffs.len() as f64;
            let rms = (diffs.iter().map(|d| d * d).sum::<f64>() / diffs.len() as f64).sqrt();
            predicted_bands.push(WhatIfBandDelta {
                id: b.id.clone(),
                range_hz: b.range_hz,
                delta_mean_db: round2(mean),
                delta_rms_db: round2(rms),
            });
        }
    }

    let (pred_null_freq, pred_null_depth) = if let Some(ref null_vec) = null_cand {
        let xo_target = project
            .crossovers
            .first()
            .map(|c| c.target_hz)
            .unwrap_or(2200.0);
        find_predicted_null(&grid.freqs_hz, &sum_cand, null_vec, xo_target)
    } else {
        (None, None)
    };

    let z_min_before = compute_min_z_in(&exp_parent, &way_models, &grid.freqs_hz)?;
    let z_min_after = compute_min_z_in(&exp_cand, &way_models, &grid.freqs_hz)?;
    if z_min_after < 3.2 {
        warnings.push(format!("Candidate drops Z_min to {:.2} Ohm.", z_min_after));
    }

    let summary = format!(
        "What-if on {} ({}, {} op(s)): Z_min {:.2} -> {:.2} Ohm, predicted null {:?} dB @ {:?} Hz.",
        parent_state_id,
        side.as_str(),
        ops.len(),
        z_min_before,
        z_min_after,
        pred_null_depth.map(round1),
        pred_null_freq.map(round1)
    );

    Ok(WhatIfReport {
        parent_state: parent_state_id.to_string(),
        side,
        ops_count: ops.len(),
        predicted_bands,
        predicted_null_freq_hz: pred_null_freq.map(round1),
        predicted_null_depth_db: pred_null_depth.map(round2),
        predicted_xo_hz: xo_hz_cand.map(round1),
        z_min_before_ohm: round2(z_min_before),
        z_min_after_ohm: round2(z_min_after),
        warnings,
        summary,
    })
}

/// Rank every passive part by its logarithmic sensitivity `d(metric) / d(ln(value))`
/// (`xo_sensitivity`, §8.1).
pub fn compute_sensitivity(
    store: &XoProjectStore,
    state_id: &str,
    target_metric: &str,
    band_id: Option<&str>,
    position_override: Option<&str>,
) -> Result<SensitivityReport, String> {
    let project = store.load_project()?;
    let state = store.load_state(state_id)?;
    let side = state.side.unwrap_or(Side::Left);
    let position = position_override
        .map(String::from)
        .or_else(|| project.measurement.default_position.clone())
        .unwrap_or_else(|| "P1".to_string());

    let exp_base = expand_state(&state)?;
    let grid = LogFreqGrid::new(20.0, 20_000.0, 24.0)?;
    let mut way_models = BTreeMap::new();
    for w in &project.speaker.ways {
        way_models.insert(
            w.clone(),
            resolve_driver_impedance(store, &project, side, w).0,
        );
    }
    let timing_fits = load_stored_timing_fits(store).unwrap_or_default();
    // E-26: hoist measurement I/O & Hilbert min-phase reconstructions outside the perturbation loop!
    let driver_cache = load_driver_cache(
        store,
        &project,
        side,
        state_id,
        &position,
        &exp_base,
        &way_models,
        &grid,
    )?;

    let eval_metric = |cand_state: &XoState| -> Result<f64, String> {
        let exp_cand = expand_state(cand_state)?;
        let (_, sum_cand, null_cand, xo_hz, _) = predict_acoustic_pair_cached(
            &project,
            side,
            &position,
            &exp_base,
            &exp_cand,
            &way_models,
            &timing_fits,
            &driver_cache,
            &grid,
        )?;
        match target_metric {
            "null_freq_hz" => {
                let xo_target = project
                    .crossovers
                    .first()
                    .map(|c| c.target_hz)
                    .unwrap_or(2200.0);
                let (nf, _) = null_cand
                    .as_ref()
                    .map(|nv| find_predicted_null(&grid.freqs_hz, &sum_cand, nv, xo_target))
                    .unwrap_or((None, None));
                Ok(nf.unwrap_or(xo_target))
            }
            "null_depth_db" => {
                let xo_target = project
                    .crossovers
                    .first()
                    .map(|c| c.target_hz)
                    .unwrap_or(2200.0);
                let (_, nd) = null_cand
                    .as_ref()
                    .map(|nv| find_predicted_null(&grid.freqs_hz, &sum_cand, nv, xo_target))
                    .unwrap_or((None, None));
                Ok(nd.unwrap_or(0.0))
            }
            "xo_freq_hz" => Ok(xo_hz.unwrap_or(
                project
                    .crossovers
                    .first()
                    .map(|c| c.target_hz)
                    .unwrap_or(2200.0),
            )),
            "band_mean_db" => {
                let bands = derive_band_plan(&project);
                let range = if let Some(bid) = band_id {
                    bands
                        .iter()
                        .find(|b| b.id == bid)
                        .map(|b| b.range_hz)
                        .ok_or_else(|| format!("unknown band id '{bid}'"))?
                } else {
                    project.goals.target.ref_band_hz
                };
                let mut vals = Vec::new();
                for (i, &f) in grid.freqs_hz.iter().enumerate() {
                    if f >= range[0] && f <= range[1] {
                        vals.push(20.0 * sum_cand[i].norm().max(1e-9).log10());
                    }
                }
                Ok(if vals.is_empty() {
                    0.0
                } else {
                    vals.iter().sum::<f64>() / vals.len() as f64
                })
            }
            other => Err(format!(
                "unknown target_metric '{other}' (expected null_freq_hz|null_depth_db|xo_freq_hz|band_mean_db)"
            )),
        }
    };

    let baseline_metric_value = eval_metric(&state)?;
    let mut entries = Vec::new();
    let eps = 0.05_f64; // +-5% perturbation

    #[derive(Clone)]
    enum ExprStep {
        Series(usize),
        Parallel(usize),
    }

    enum SensitivityLoc {
        BlockPart {
            way_id: String,
            item_idx: usize,
            pname: String,
            steps: Vec<ExprStep>,
        },
        SeriesElem {
            way_id: String,
            item_idx: usize,
            steps: Vec<ExprStep>,
        },
        ShuntElem {
            way_id: String,
            item_idx: usize,
            steps: Vec<ExprStep>,
        },
        NetlistPart {
            way_id: String,
            item_idx: usize,
            part_idx: usize,
        },
    }

    struct TunablePart {
        way: String,
        block_id: String,
        part_name: String,
        qty: QuantityKind,
        v0: f64,
        cur_str: String,
        loc: SensitivityLoc,
    }

    fn extract_primary(
        spec: &crate::xover::schema::PartSpec,
    ) -> Option<(QuantityKind, f64, String)> {
        if spec.bypassed.is_some() {
            return None;
        }
        let (qty, cur_val, cur_str) = if let Some(ref f) = spec.r {
            (
                QuantityKind::Resistance,
                f.parse(QuantityKind::Resistance).ok(),
                f.as_str().to_string(),
            )
        } else if let Some(ref f) = spec.l {
            (
                QuantityKind::Inductance,
                f.parse(QuantityKind::Inductance).ok(),
                f.as_str().to_string(),
            )
        } else {
            let f = spec.c.as_ref()?;
            (
                QuantityKind::Capacitance,
                f.parse(QuantityKind::Capacitance).ok(),
                f.as_str().to_string(),
            )
        };
        let v0 = cur_val.filter(|v| *v > 0.0)?;
        Some((qty, v0, cur_str))
    }

    fn collect_expr_leaves(
        expr: &crate::xover::schema::ImpedanceExpr,
        prefix: &str,
        steps: &mut Vec<ExprStep>,
        out: &mut Vec<(String, Vec<ExprStep>, QuantityKind, f64, String)>,
    ) {
        match expr {
            crate::xover::schema::ImpedanceExpr::Part(spec) => {
                if let Some((qty, v0, cur_str)) = extract_primary(spec) {
                    out.push((prefix.to_string(), steps.clone(), qty, v0, cur_str));
                }
            }
            crate::xover::schema::ImpedanceExpr::Series(comp) => {
                for (i, sub) in comp.series.iter().enumerate() {
                    steps.push(ExprStep::Series(i));
                    let name = if prefix.is_empty() {
                        format!("series[{i}]")
                    } else {
                        format!("{prefix}.series[{i}]")
                    };
                    collect_expr_leaves(sub, &name, steps, out);
                    steps.pop();
                }
            }
            crate::xover::schema::ImpedanceExpr::Parallel(comp) => {
                for (i, sub) in comp.parallel.iter().enumerate() {
                    steps.push(ExprStep::Parallel(i));
                    let name = if prefix.is_empty() {
                        format!("parallel[{i}]")
                    } else {
                        format!("{prefix}.parallel[{i}]")
                    };
                    collect_expr_leaves(sub, &name, steps, out);
                    steps.pop();
                }
            }
        }
    }

    fn part_mut_at_steps<'a>(
        mut expr: &'a mut crate::xover::schema::ImpedanceExpr,
        steps: &[ExprStep],
    ) -> Option<&'a mut crate::xover::schema::PartSpec> {
        for step in steps {
            expr = match (expr, step) {
                (crate::xover::schema::ImpedanceExpr::Series(comp), ExprStep::Series(i)) => {
                    comp.series.get_mut(*i)?
                }
                (crate::xover::schema::ImpedanceExpr::Parallel(comp), ExprStep::Parallel(i)) => {
                    comp.parallel.get_mut(*i)?
                }
                _ => return None,
            };
        }
        match expr {
            crate::xover::schema::ImpedanceExpr::Part(p) => Some(p),
            _ => None,
        }
    }

    fn scale_part_spec(
        p: &mut crate::xover::schema::PartSpec,
        qty: QuantityKind,
        v0: f64,
        scale: f64,
    ) {
        let scaled = crate::xover::units::UnitField::text(crate::xover::units::canonical_string(
            qty,
            v0 * scale,
        ));
        match qty {
            QuantityKind::Resistance => p.r = Some(scaled),
            QuantityKind::Inductance => p.l = Some(scaled),
            QuantityKind::Capacitance => p.c = Some(scaled),
            _ => {}
        }
        if let Some(ref m) = p.measured
            && let Ok(m0) = m.parse(qty)
            && m0 > 0.0
        {
            p.measured = Some(crate::xover::units::UnitField::text(
                crate::xover::units::canonical_string(qty, m0 * scale),
            ));
        }
    }

    let mut targets: Vec<TunablePart> = Vec::new();
    for (way_id, way) in &state.ways {
        for (item_idx, item) in way.network.iter().enumerate() {
            match item {
                crate::xover::schema::NetworkItem::Block(block) => {
                    if block.bypassed.is_some() {
                        continue;
                    }
                    for (pname, expr) in &block.parts {
                        let mut leaves = Vec::new();
                        let mut steps = Vec::new();
                        collect_expr_leaves(expr, pname, &mut steps, &mut leaves);
                        for (leaf_name, leaf_steps, qty, v0, cur_str) in leaves {
                            targets.push(TunablePart {
                                way: way_id.clone(),
                                block_id: block.id.clone(),
                                part_name: leaf_name,
                                qty,
                                v0,
                                cur_str,
                                loc: SensitivityLoc::BlockPart {
                                    way_id: way_id.clone(),
                                    item_idx,
                                    pname: pname.clone(),
                                    steps: leaf_steps,
                                },
                            });
                        }
                    }
                }
                crate::xover::schema::NetworkItem::Series(el) => {
                    if el.bypassed.is_some() {
                        continue;
                    }
                    let elem_id = el
                        .id
                        .clone()
                        .unwrap_or_else(|| format!("series_{item_idx}"));
                    let mut leaves = Vec::new();
                    let mut steps = Vec::new();
                    collect_expr_leaves(&el.series, "series", &mut steps, &mut leaves);
                    for (leaf_name, leaf_steps, qty, v0, cur_str) in leaves {
                        targets.push(TunablePart {
                            way: way_id.clone(),
                            block_id: elem_id.clone(),
                            part_name: leaf_name,
                            qty,
                            v0,
                            cur_str,
                            loc: SensitivityLoc::SeriesElem {
                                way_id: way_id.clone(),
                                item_idx,
                                steps: leaf_steps,
                            },
                        });
                    }
                }
                crate::xover::schema::NetworkItem::Shunt(el) => {
                    if el.bypassed.is_some() {
                        continue;
                    }
                    let elem_id = el.id.clone().unwrap_or_else(|| format!("shunt_{item_idx}"));
                    let mut leaves = Vec::new();
                    let mut steps = Vec::new();
                    collect_expr_leaves(&el.shunt, "shunt", &mut steps, &mut leaves);
                    for (leaf_name, leaf_steps, qty, v0, cur_str) in leaves {
                        targets.push(TunablePart {
                            way: way_id.clone(),
                            block_id: elem_id.clone(),
                            part_name: leaf_name,
                            qty,
                            v0,
                            cur_str,
                            loc: SensitivityLoc::ShuntElem {
                                way_id: way_id.clone(),
                                item_idx,
                                steps: leaf_steps,
                            },
                        });
                    }
                }
                crate::xover::schema::NetworkItem::Netlist(wrapper) => {
                    if wrapper.netlist.bypassed.is_some() {
                        continue;
                    }
                    for (part_idx, np) in wrapper.netlist.parts.iter().enumerate() {
                        if let Some((qty, v0, cur_str)) = extract_primary(&np.spec) {
                            targets.push(TunablePart {
                                way: way_id.clone(),
                                block_id: wrapper.netlist.id.clone(),
                                part_name: np.id.clone(),
                                qty,
                                v0,
                                cur_str,
                                loc: SensitivityLoc::NetlistPart {
                                    way_id: way_id.clone(),
                                    item_idx,
                                    part_idx,
                                },
                            });
                        }
                    }
                }
            }
        }
    }

    for target in targets {
        // A3-2: Perturb the primary value (and any LCR `measured` value proportionally) directly
        // on a cloned state, preserving `dcr`, `esr`, and all other parasitics so d(metric)/d(ln X)
        // is evaluated at the exact operating point of `state`.
        let perturb_state = |scale: f64| -> XoState {
            let mut st = state.clone();
            match &target.loc {
                SensitivityLoc::BlockPart {
                    way_id,
                    item_idx,
                    pname,
                    steps,
                } => {
                    if let Some(w) = st.ways.get_mut(way_id)
                        && let Some(crate::xover::schema::NetworkItem::Block(b)) =
                            w.network.get_mut(*item_idx)
                        && let Some(expr) = b.parts.get_mut(pname)
                        && let Some(p) = part_mut_at_steps(expr, steps)
                    {
                        scale_part_spec(p, target.qty, target.v0, scale);
                    }
                }
                SensitivityLoc::SeriesElem {
                    way_id,
                    item_idx,
                    steps,
                } => {
                    if let Some(w) = st.ways.get_mut(way_id)
                        && let Some(crate::xover::schema::NetworkItem::Series(el)) =
                            w.network.get_mut(*item_idx)
                        && let Some(p) = part_mut_at_steps(&mut el.series, steps)
                    {
                        scale_part_spec(p, target.qty, target.v0, scale);
                    }
                }
                SensitivityLoc::ShuntElem {
                    way_id,
                    item_idx,
                    steps,
                } => {
                    if let Some(w) = st.ways.get_mut(way_id)
                        && let Some(crate::xover::schema::NetworkItem::Shunt(el)) =
                            w.network.get_mut(*item_idx)
                        && let Some(p) = part_mut_at_steps(&mut el.shunt, steps)
                    {
                        scale_part_spec(p, target.qty, target.v0, scale);
                    }
                }
                SensitivityLoc::NetlistPart {
                    way_id,
                    item_idx,
                    part_idx,
                } => {
                    if let Some(w) = st.ways.get_mut(way_id)
                        && let Some(crate::xover::schema::NetworkItem::Netlist(wrapper)) =
                            w.network.get_mut(*item_idx)
                        && let Some(np) = wrapper.netlist.parts.get_mut(*part_idx)
                    {
                        scale_part_spec(&mut np.spec, target.qty, target.v0, scale);
                    }
                }
            }
            st
        };
        let st_hi = perturb_state(1.0 + eps);
        let st_lo = perturb_state(1.0 - eps);
        if let (Ok(m_hi), Ok(m_lo)) = (eval_metric(&st_hi), eval_metric(&st_lo)) {
            let d_ln = ((1.0 + eps) / (1.0 - eps)).ln();
            let sens = (m_hi - m_lo) / d_ln;
            entries.push(SensitivityEntry {
                rank: 0,
                way: target.way,
                block_id: target.block_id,
                part_name: target.part_name,
                current_value: target.cur_str,
                sensitivity_per_ln: round2(sens),
                delta_for_plus_10pct: round2(sens * 1.1_f64.ln()),
            });
        }
    }

    entries.sort_by(|a, b| {
        b.sensitivity_per_ln
            .abs()
            .total_cmp(&a.sensitivity_per_ln.abs())
    });
    for (i, e) in entries.iter_mut().enumerate() {
        e.rank = i + 1;
    }

    let top_note = entries
        .first()
        .map(|e| {
            format!(
                "top lever {}.{}.{} ({:+.2} per +10%)",
                e.way, e.block_id, e.part_name, e.delta_for_plus_10pct
            )
        })
        .unwrap_or_else(|| "no tunable passive parts".to_string());
    let summary = format!(
        "Sensitivity of {target_metric} on {state_id} (baseline={:.2}): {top_note} ({} part(s) ranked).",
        baseline_metric_value,
        entries.len()
    );

    Ok(SensitivityReport {
        state_id: state_id.to_string(),
        side,
        target_metric: target_metric.to_string(),
        band: band_id.map(str::to_string),
        baseline_metric_value: round2(baseline_metric_value),
        ranked: entries,
        summary,
    })
}

/// Check measured `|M_solo(S)| / |M_naked|` against simulated `|T_w(S)|` for model mismatch
/// (wrong part value, miswiring, or YAML drift > 1.0 dB RMS; §8.1).
pub fn check_model_mismatch(
    store: &XoProjectStore,
    state_id: &str,
    way_id: &str,
    position: &str,
) -> Result<Option<ModelMismatchReport>, String> {
    let project = store.load_project()?;
    let state = store.load_state(state_id)?;
    let side = state.side.unwrap_or(Side::Left);
    let way_spec = match state.ways.get(way_id) {
        Some(w) => w,
        None => return Ok(None),
    };
    let all = list_measurements(store)?;
    let solo = all.iter().rev().find(|m| {
        m.side == side
            && m.state.as_deref() == Some(state_id)
            && m.kind == MeasurementKind::DriverSolo
            && m.position == position
            && m.active_ways.len() == 1
            && m.active_ways[0] == way_id
    });
    let naked = all.iter().rev().find(|m| {
        m.side == side
            && m.kind == MeasurementKind::DriverNaked
            && m.position == position
            && m.active_ways.len() == 1
            && m.active_ways[0] == way_id
    });
    let (Some(solo_m), Some(naked_m)) = (solo, naked) else {
        return Ok(None);
    };

    let c_solo = ensure_curves(store, &solo_m.id)?;
    let c_naked = ensure_curves(store, &naked_m.id)?;
    let exp_way = expand_way(way_id, way_spec)?;
    let (model, _) = resolve_driver_impedance(store, &project, side, way_id);

    // E-32: compute passband maximum of simulated |T| first so attenuated tweeters (-10 dB L-pad)
    // still evaluate within 20 dB of THEIR passband rather than absolute -20 dB!
    let mut sim_pairs: Vec<(f64, f64, f64)> = Vec::new();
    let mut sim_passband_max = f64::NEG_INFINITY;
    for (rs, rn) in c_solo.rows.iter().zip(c_naked.rows.iter()) {
        if !rs.valid || !rn.valid || rs.freq_hz < 120.0 || rs.freq_hz > 16_000.0 {
            continue;
        }
        let meas_ratio_db = rs.spl_db - rn.spl_db;
        let (t_sim, _) = eval_expanded_way_at_freq(&exp_way, rs.freq_hz, model.eval(rs.freq_hz))?;
        let sim_db = 20.0 * t_sim.norm().max(1e-9).log10();
        if sim_db > sim_passband_max {
            sim_passband_max = sim_db;
        }
        sim_pairs.push((rs.freq_hz, meas_ratio_db, sim_db));
    }
    let gate_floor = sim_passband_max - 20.0;
    let mut residuals = Vec::new();
    let mut freqs = Vec::new();
    for (f, meas_ratio_db, sim_db) in sim_pairs {
        if sim_db < gate_floor {
            continue;
        }
        residuals.push(meas_ratio_db - sim_db);
        freqs.push(f);
    }
    if residuals.len() < 8 {
        return Ok(None);
    }
    // E-16: only strip broadband mean offset when solo & naked come from different sessions!
    // Same-session sweeps preserve absolute level so wrong L-pad / series R values are detected.
    let same_session = solo_m.session.is_some() && solo_m.session == naked_m.session;
    let mean_off = if same_session {
        0.0
    } else {
        residuals.iter().sum::<f64>() / residuals.len() as f64
    };
    let mut sq_sum = 0.0;
    let mut max_abs = 0.0_f64;
    let mut worst_f = freqs[0];
    for (&r, &f) in residuals.iter().zip(freqs.iter()) {
        let e = r - mean_off;
        sq_sum += e * e;
        if e.abs() > max_abs {
            max_abs = e.abs();
            worst_f = f;
        }
    }
    let rms = (sq_sum / residuals.len() as f64).sqrt();
    let mismatch = rms > 1.0;
    let msg = if mismatch {
        format!(
            "Model mismatch on {state_id}.{way_id}: measured |M_solo/M_naked| differs from simulated |T| by {:.2} dB RMS (max {:.2} dB @ {:.0} Hz) — check part values or wiring.",
            rms, max_abs, worst_f
        )
    } else {
        format!(
            "Simulated |T| agrees with measured |M_solo/M_naked| on {state_id}.{way_id} ({:.2} dB RMS).",
            rms
        )
    };
    Ok(Some(ModelMismatchReport {
        way: way_id.to_string(),
        state_id: state_id.to_string(),
        measurement_id: solo_m.id.clone(),
        rms_residual_db: round2(rms),
        max_residual_db: round2(max_abs),
        worst_freq_hz: round1(worst_f),
        mismatch_detected: mismatch,
        message: msg,
    }))
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

struct DriverCache {
    raw_drivers: BTreeMap<String, Vec<Complex64>>,
    warnings: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
fn load_driver_cache(
    store: &XoProjectStore,
    project: &XoProject,
    side: Side,
    parent_state_id: &str,
    position: &str,
    exp_parent: &ExpandedNetwork,
    way_models: &BTreeMap<String, DriverImpedanceModel>,
    grid: &LogFreqGrid,
) -> Result<DriverCache, String> {
    let all_meas = list_measurements(store)?;
    let mut raw_drivers = BTreeMap::new();
    let mut warnings = Vec::new();

    for way_id in &project.speaker.ways {
        let model = way_models
            .get(way_id)
            .ok_or_else(|| format!("missing impedance model for way '{way_id}'"))?;
        let wp = exp_parent
            .ways
            .get(way_id)
            .ok_or_else(|| format!("parent missing way '{way_id}'"))?;
        let driver_fs = project
            .drivers
            .get(way_id)
            .and_then(|d| d.datasheet.as_ref())
            .and_then(|ds| ds.fs_hz);

        let naked_m = all_meas.iter().rev().find(|m| {
            m.side == side
                && m.kind == MeasurementKind::DriverNaked
                && m.position == position
                && m.active_ways.len() == 1
                && m.active_ways[0] == *way_id
        });
        let solo_m = all_meas.iter().rev().find(|m| {
            m.side == side
                && m.state.as_deref() == Some(parent_state_id)
                && m.kind == MeasurementKind::DriverSolo
                && m.position == position
                && m.active_ways.len() == 1
                && m.active_ways[0] == *way_id
        });

        let raw_driver: Vec<Complex64> = if let Some(nm) = naked_m {
            let curves = ensure_curves(store, &nm.id)?;
            interp_complex_min_phase(&curves, &grid.freqs_hz, driver_fs)
        } else if let Some(sm) = solo_m {
            let curves = ensure_curves(store, &sm.id)?;
            let solo_c = interp_complex_min_phase(&curves, &grid.freqs_hz, driver_fs);
            let mut deemb = Vec::with_capacity(grid.len());
            for (i, &f) in grid.freqs_hz.iter().enumerate() {
                let (t_p, _) = eval_expanded_way_at_freq(wp, f, model.eval(f))?;
                if t_p.norm() > 1e-3 {
                    deemb.push(solo_c[i] / t_p);
                } else {
                    deemb.push(Complex64::new(0.0, 0.0));
                }
            }
            deemb
        } else {
            warnings.push(format!(
                "No naked or solo measurement for {way_id}; using flat 85 dB reference driver model."
            ));
            let lin = 10.0_f64.powf(85.0 / 20.0);
            vec![Complex64::new(lin, 0.0); grid.len()]
        };
        raw_drivers.insert(way_id.clone(), raw_driver);
    }

    Ok(DriverCache {
        raw_drivers,
        warnings,
    })
}

/// Order-independent crossover graph delay chaining (E-24): starts from the lowest root way
/// and relaxes edges in either direction until fixed point, rejecting inconsistent cycles.
pub(crate) fn resolve_way_delays_s(
    project: &XoProject,
    side: Side,
    position: &str,
    timing_fits: &StoredTimingFits,
) -> Result<BTreeMap<String, f64>, String> {
    let mut delays: BTreeMap<String, f64> = BTreeMap::new();
    let Some(root_way) = project.speaker.ways.first() else {
        return Ok(delays);
    };
    delays.insert(root_way.clone(), 0.0);

    // Collect directed edges (a -> b with +tau_s) from stored timing fits
    let mut edges: Vec<(&str, &str, f64)> = Vec::new();
    for xo in &project.crossovers {
        let key = StoredTimingFits::key(side, &xo.id, position);
        if let Some(entry) = timing_fits.entries.get(&key) {
            edges.push((&xo.between[0], &xo.between[1], entry.tau_ms * 1e-3));
        }
    }

    // Fixed-point relaxation independent of crossover declaration order
    let max_passes = edges.len().max(1) + 2;
    for _ in 0..max_passes {
        let mut changed = false;
        for &(a, b, tau) in &edges {
            match (delays.get(a).copied(), delays.get(b).copied()) {
                (Some(da), None) => {
                    delays.insert(b.to_string(), da + tau);
                    changed = true;
                }
                (None, Some(db)) => {
                    delays.insert(a.to_string(), db - tau);
                    changed = true;
                }
                (Some(da), Some(db)) => {
                    if ((db - da) - tau).abs() > 1e-4 {
                        return Err(format!(
                            "inconsistent timing_fit cycle between '{a}' and '{b}' (diff {:.4} ms vs edge {:.4} ms)",
                            (db - da) * 1000.0,
                            tau * 1000.0
                        ));
                    }
                }
                (None, None) => {}
            }
        }
        if !changed {
            break;
        }
    }
    for w in &project.speaker.ways {
        delays.entry(w.clone()).or_insert(0.0);
    }
    Ok(delays)
}

#[allow(clippy::too_many_arguments)]
fn predict_acoustic_pair_cached(
    project: &XoProject,
    side: Side,
    position: &str,
    exp_parent: &ExpandedNetwork,
    exp_cand: &ExpandedNetwork,
    way_models: &BTreeMap<String, DriverImpedanceModel>,
    timing_fits: &StoredTimingFits,
    cache: &DriverCache,
    grid: &LogFreqGrid,
) -> Result<CompareStateResult, String> {
    let warnings = cache.warnings.clone();
    let mut way_parent_resp: BTreeMap<String, Vec<Complex64>> = BTreeMap::new();
    let mut way_cand_resp: BTreeMap<String, Vec<Complex64>> = BTreeMap::new();

    for way_id in &project.speaker.ways {
        let model = way_models
            .get(way_id)
            .ok_or_else(|| format!("missing impedance model for way '{way_id}'"))?;
        let wp = exp_parent
            .ways
            .get(way_id)
            .ok_or_else(|| format!("parent missing way '{way_id}'"))?;
        let wc = exp_cand
            .ways
            .get(way_id)
            .ok_or_else(|| format!("candidate missing way '{way_id}'"))?;
        let raw_driver = cache
            .raw_drivers
            .get(way_id)
            .ok_or_else(|| format!("driver cache missing way '{way_id}'"))?;

        let mut resp_p = Vec::with_capacity(grid.len());
        let mut resp_c = Vec::with_capacity(grid.len());
        let pol_p = wp.polarity.sign();
        let pol_c = wc.polarity.sign();
        for (i, &f) in grid.freqs_hz.iter().enumerate() {
            let z_l = model.eval(f);
            let (tp, _) = eval_expanded_way_at_freq(wp, f, z_l)?;
            let (tc, _) = eval_expanded_way_at_freq(wc, f, z_l)?;
            resp_p.push(raw_driver[i] * tp * pol_p);
            resp_c.push(raw_driver[i] * tc * pol_c);
        }
        way_parent_resp.insert(way_id.clone(), resp_p);
        way_cand_resp.insert(way_id.clone(), resp_c);
    }

    // E-24: order-independent crossover graph tau chaining
    let way_delay_s = resolve_way_delays_s(project, side, position, timing_fits)?;

    let mut sum_parent = vec![Complex64::new(0.0, 0.0); grid.len()];
    let mut sum_cand = vec![Complex64::new(0.0, 0.0); grid.len()];
    for w in &project.speaker.ways {
        let d_s = way_delay_s.get(w).copied().unwrap_or(0.0);
        let rp = way_parent_resp
            .get(w)
            .ok_or_else(|| format!("missing parent response for way '{w}'"))?;
        let rc = way_cand_resp
            .get(w)
            .ok_or_else(|| format!("missing candidate response for way '{w}'"))?;
        for (i, &f) in grid.freqs_hz.iter().enumerate() {
            let delay = Complex64::from_polar(1.0, -2.0 * PI * f * d_s);
            sum_parent[i] += rp[i] * delay;
            sum_cand[i] += rc[i] * delay;
        }
    }

    let (null_cand, xo_hz_cand) = if let Some(xo) = project.crossovers.first() {
        let wa = &xo.between[0];
        let wb = &xo.between[1];
        let da = way_delay_s.get(wa).copied().unwrap_or(0.0);
        let db = way_delay_s.get(wb).copied().unwrap_or(0.0);
        let rca = way_cand_resp
            .get(wa)
            .ok_or_else(|| format!("crossover '{}' way '{wa}' not found", xo.id))?;
        let rcb = way_cand_resp
            .get(wb)
            .ok_or_else(|| format!("crossover '{}' way '{wb}' not found", xo.id))?;
        let mut null_v = Vec::with_capacity(grid.len());
        let mut diff_db = Vec::with_capacity(grid.len());
        for (i, &f) in grid.freqs_hz.iter().enumerate() {
            let ha = rca[i] * Complex64::from_polar(1.0, -2.0 * PI * f * da);
            let hb = rcb[i] * Complex64::from_polar(1.0, -2.0 * PI * f * db);
            null_v.push(ha - hb);
            diff_db.push(20.0 * ha.norm().max(1e-9).log10() - 20.0 * hb.norm().max(1e-9).log10());
        }
        // E-26: sub-grid linear log-f crossing interpolation for smooth sensitivity derivatives
        let lo = xo.target_hz / 3.0;
        let hi = xo.target_hz * 3.0;
        let mut crossings = Vec::new();
        for i in 0..grid.len().saturating_sub(1) {
            if grid.freqs_hz[i + 1] < lo || grid.freqs_hz[i] > hi {
                continue;
            }
            let d0 = diff_db[i];
            let d1 = diff_db[i + 1];
            if (d0 >= 0.0 && d1 <= 0.0) || (d0 <= 0.0 && d1 >= 0.0) {
                let frac = if (d0 - d1).abs() > 1e-12 {
                    (d0 / (d0 - d1)).clamp(0.0, 1.0)
                } else {
                    0.5
                };
                let fc = grid.freqs_hz[i] * (grid.freqs_hz[i + 1] / grid.freqs_hz[i]).powf(frac);
                crossings.push(fc);
            }
        }
        let best_xo = crossings
            .into_iter()
            .min_by(|a, b| {
                (*a / xo.target_hz)
                    .log2()
                    .abs()
                    .total_cmp(&(*b / xo.target_hz).log2().abs())
            })
            .or_else(|| {
                grid.freqs_hz
                    .iter()
                    .enumerate()
                    .filter(|&(_, &f)| f >= lo && f <= hi)
                    .min_by(|(ia, _), (ib, _)| diff_db[*ia].abs().total_cmp(&diff_db[*ib].abs()))
                    .map(|(_, &f)| f)
            });
        (Some(null_v), best_xo)
    } else {
        (None, None)
    };

    Ok((sum_parent, sum_cand, null_cand, xo_hz_cand, warnings))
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

/// Interpolate complex minimum-phase driver response on `target_freqs`, extrapolating magnitude
/// outside valid bins (e.g. tweeter < 800 Hz D11 floor) consistently with the Hilbert phase
/// reconstruction rather than reading invalid deconvolution-noise bins (E-25).
fn interp_complex_min_phase(
    curves: &CurvesTable,
    target_freqs: &[f64],
    driver_fs_hz: Option<f64>,
) -> Vec<Complex64> {
    let min_ph = reconstruct_band_min_phase_rad_with_fs(curves, driver_fs_hz);
    let src_f: Vec<f64> = curves.rows.iter().map(|r| r.freq_hz).collect();
    let src_spl: Vec<f64> = curves.rows.iter().map(|r| r.spl_db).collect();

    // Determine valid frequency bounds & boundary slopes so invalid sub-800 Hz bins are never read
    let peak_spl = curves
        .rows
        .iter()
        .filter(|r| r.valid && r.spl_db.is_finite())
        .map(|r| r.spl_db)
        .fold(f64::NEG_INFINITY, f64::max);
    let snr_floor = peak_spl - 48.0;
    let lo_idx = curves
        .rows
        .iter()
        .position(|r| r.valid && r.spl_db.is_finite() && r.spl_db >= snr_floor);
    let hi_idx = curves
        .rows
        .iter()
        .rposition(|r| r.valid && r.spl_db.is_finite() && r.spl_db >= snr_floor);

    let (f_lo_valid, spl_lo_valid, lo_slope) = if let Some(li) = lo_idx {
        let fl = src_f[li];
        let sl = src_spl[li];
        let pts: Vec<(f64, f64)> = curves.rows[li..]
            .iter()
            .filter(|r| r.valid && r.freq_hz <= fl * 1.4 && r.spl_db.is_finite())
            .map(|r| (r.freq_hz.log2(), r.spl_db))
            .collect();
        let slope = ols_slope_pts(&pts).clamp(-6.0, 48.0);
        (fl, sl, slope)
    } else {
        (
            src_f.first().copied().unwrap_or(20.0),
            src_spl.first().copied().unwrap_or(85.0),
            0.0,
        )
    };
    let (f_hi_valid, spl_hi_valid, hi_slope) = if let Some(hi) = hi_idx {
        let fh = src_f[hi];
        let sh = src_spl[hi];
        let pts: Vec<(f64, f64)> = curves.rows[..=hi]
            .iter()
            .rev()
            .filter(|r| r.valid && r.freq_hz >= fh / 1.4 && r.spl_db.is_finite())
            .map(|r| (r.freq_hz.log2(), r.spl_db))
            .collect();
        let slope = ols_slope_pts(&pts).clamp(-48.0, 6.0);
        (fh, sh, slope)
    } else {
        (
            src_f.last().copied().unwrap_or(20_000.0),
            src_spl.last().copied().unwrap_or(85.0),
            0.0,
        )
    };
    let abs_floor = if peak_spl.is_finite() {
        peak_spl - 120.0
    } else {
        -120.0
    };

    let mut out = Vec::with_capacity(target_freqs.len());
    for &f in target_freqs {
        let spl = if f < f_lo_valid {
            (spl_lo_valid + lo_slope * (f / f_lo_valid).log2()).max(abs_floor)
        } else if f > f_hi_valid {
            (spl_hi_valid + hi_slope * (f / f_hi_valid).log2()).max(abs_floor)
        } else {
            interp_log_x(&src_f, &src_spl, f)
        };
        let ph = interp_log_x(&src_f, &min_ph, f);
        let mag = 10.0_f64.powf(spl / 20.0);
        out.push(Complex64::from_polar(mag, ph));
    }
    out
}

fn ols_slope_pts(pts: &[(f64, f64)]) -> f64 {
    if pts.len() < 3 {
        return 0.0;
    }
    let mx = pts.iter().map(|p| p.0).sum::<f64>() / pts.len() as f64;
    let my = pts.iter().map(|p| p.1).sum::<f64>() / pts.len() as f64;
    let mut num = 0.0;
    let mut den = 0.0;
    for &(x, y) in pts {
        num += (x - mx) * (y - my);
        den += (x - mx) * (x - mx);
    }
    if den > 1e-12 { num / den } else { 0.0 }
}

fn interp_log_x(xs: &[f64], ys: &[f64], x: f64) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    if x <= xs[0] {
        return ys[0];
    }
    let last = xs.len() - 1;
    if x >= xs[last] {
        return ys[last];
    }
    let idx = xs
        .partition_point(|&v| v < x)
        .saturating_sub(1)
        .min(last - 1);
    let t = ((x / xs[idx]).ln() / (xs[idx + 1] / xs[idx]).ln().max(1e-12)).clamp(0.0, 1.0);
    ys[idx] + t * (ys[idx + 1] - ys[idx])
}

/// Locate predicted reverse-null minimum with parabolic log-f sub-bin interpolation (E-26).
fn find_predicted_null(
    freqs: &[f64],
    sum_vec: &[Complex64],
    null_vec: &[Complex64],
    xo_target_hz: f64,
) -> (Option<f64>, Option<f64>) {
    let f_lo = xo_target_hz / 2.0;
    let f_hi = xo_target_hz * 2.0;
    let mut diffs = vec![0.0_f64; freqs.len()];
    let mut best_depth = f64::INFINITY;
    let mut best_idx: Option<usize> = None;
    for (i, &f) in freqs.iter().enumerate() {
        let s_db = 20.0 * sum_vec[i].norm().max(1e-9).log10();
        let n_db = 20.0 * null_vec[i].norm().max(1e-9).log10();
        diffs[i] = n_db - s_db;
        if f >= f_lo && f <= f_hi && diffs[i] < best_depth {
            best_depth = diffs[i];
            best_idx = Some(i);
        }
    }
    let Some(i) = best_idx else {
        return (None, None);
    };
    if i > 0 && i + 1 < freqs.len() {
        let y0 = diffs[i - 1];
        let y1 = diffs[i];
        let y2 = diffs[i + 1];
        let denom = y0 - 2.0 * y1 + y2;
        if denom > 1e-12 {
            let delta = (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5);
            let step_ratio = if delta >= 0.0 {
                freqs[i + 1] / freqs[i]
            } else {
                freqs[i] / freqs[i - 1]
            };
            let f_ref = freqs[i] * step_ratio.powf(delta);
            let d_ref = y1 - 0.25 * (y0 - y2) * delta;
            return (Some(f_ref), Some(d_ref));
        }
    }
    (Some(freqs[i]), Some(best_depth))
}

fn compute_min_z_in(
    net: &ExpandedNetwork,
    way_models: &BTreeMap<String, DriverImpedanceModel>,
    freqs: &[f64],
) -> Result<f64, String> {
    let mut z_min = f64::INFINITY;
    for &f in freqs {
        let mut y_tot = Complex64::new(0.0, 0.0);
        for (way_id, exp_way) in &net.ways {
            let model = way_models
                .get(way_id)
                .ok_or_else(|| format!("missing impedance model for way '{way_id}'"))?;
            let z_l = model.eval(f);
            let (_, z_in) = eval_expanded_way_at_freq(exp_way, f, z_l)?;
            if z_in.norm() > 1e-12 {
                y_tot += Complex64::new(1.0, 0.0) / z_in;
            }
        }
        let z = if y_tot.norm() > 1e-12 {
            1.0 / y_tot.norm()
        } else {
            1e6
        };
        if z < z_min {
            z_min = z;
        }
    }
    Ok(z_min)
}

/// Accumulate exact voltage, current, and dissipation per leaf part inside a composite
/// [`ExpandedImpedance`] (E-23: ensures L-pad `series` vs `shunt` and composite resistors are
/// each checked against their own `rated_power_w`, never overwritten by sibling parts).
fn accumulate_leaf_stress(
    way_id: &str,
    imp: &ExpandedImpedance,
    v_across: Complex64,
    f: f64,
    stats: &mut BTreeMap<String, (f64, f64, f64, f64, Option<f64>)>,
) -> Result<(), String> {
    match imp {
        ExpandedImpedance::Leaf(p) => {
            let z = eval_expanded_part(p, f)?;
            let i_leaf = if z.norm() > 1e-12 {
                v_across / z
            } else {
                Complex64::new(0.0, 0.0)
            };
            let p_diss = (i_leaf.norm_sqr() * z.re).max(0.0);
            let key = p
                .path
                .strip_prefix(&format!("{way_id}."))
                .unwrap_or(&p.path)
                .to_string();
            let rating = if p.quantity == QuantityKind::Resistance {
                p.rated_power_w
            } else {
                None
            };
            let entry = stats.entry(key).or_insert((0.0, 0.0, 0.0, f, rating));
            if v_across.norm() > entry.0 {
                entry.0 = v_across.norm();
            }
            if i_leaf.norm() > entry.1 {
                entry.1 = i_leaf.norm();
            }
            if p_diss > entry.2 {
                entry.2 = p_diss;
                entry.3 = f;
            }
            Ok(())
        }
        ExpandedImpedance::Series { items } => {
            let z_tot = eval_expanded_impedance(imp, f)?;
            let i_ser = if z_tot.norm() > 1e-12 {
                v_across / z_tot
            } else {
                Complex64::new(0.0, 0.0)
            };
            for it in items {
                let z_it = eval_expanded_impedance(it, f)?;
                accumulate_leaf_stress(way_id, it, i_ser * z_it, f, stats)?;
            }
            Ok(())
        }
        ExpandedImpedance::Parallel { items } => {
            for it in items {
                accumulate_leaf_stress(way_id, it, v_across, f, stats)?;
            }
            Ok(())
        }
    }
}

fn compute_way_element_stress(
    way_id: &str,
    exp_way: &ExpandedWay,
    _way_spec: Option<&crate::xover::schema::WaySpec>,
    model: &DriverImpedanceModel,
    freqs: &[f64],
    drive_vrms: f64,
) -> Result<Vec<ElementStressReport>, String> {
    let n_el = exp_way.elements.len();
    let first_open = exp_way
        .elements
        .iter()
        .position(|e| matches!(e, ExpandedElement::OpenSeries { .. }));

    // Per-leaf stress stats keyed by stable part path (stripped of "{way_id}.") (E-23)
    let mut leaf_stats: BTreeMap<String, (f64, f64, f64, f64, Option<f64>)> = BTreeMap::new();
    let mut netlist_stats: BTreeMap<String, (f64, f64, f64, f64)> = BTreeMap::new();

    for &f in freqs {
        let z_load = model.eval(f);
        let (walk_end, mut v_right, mut i_right) = if let Some(open_idx) = first_open {
            // E-22: compute exact voltage at the open-circuit break so upstream shunts see real stress!
            let mut prefix = AbcdMatrix::identity();
            for el in &exp_way.elements[..open_idx] {
                match el {
                    ExpandedElement::Series { impedance, .. } => {
                        prefix =
                            prefix.mul(AbcdMatrix::series(eval_expanded_impedance(impedance, f)?));
                    }
                    ExpandedElement::Shunt { impedance, .. } => {
                        prefix =
                            prefix.mul(AbcdMatrix::shunt(eval_expanded_impedance(impedance, f)?));
                    }
                    ExpandedElement::ShortSeries { .. } | ExpandedElement::OpenSeries { .. } => {}
                    ExpandedElement::Netlist { nodes, parts, .. } => {
                        prefix = prefix.mul(netlist_to_abcd(nodes, parts, f)?);
                    }
                }
            }
            let z_open = Complex64::new(1e12, 0.0);
            let v_open = Complex64::new(drive_vrms, 0.0) * prefix.transfer(z_open);
            (open_idx, v_open, Complex64::new(0.0, 0.0))
        } else {
            let (t, _) = eval_expanded_way_at_freq(exp_way, f, z_load)?;
            let vr = Complex64::new(drive_vrms, 0.0) * t;
            let ir = if z_load.norm() > 1e-12 {
                vr / z_load
            } else {
                Complex64::new(0.0, 0.0)
            };
            (n_el, vr, ir)
        };

        // Walk backward from driver (or open break) toward amplifier
        for idx in (0..walk_end).rev() {
            match &exp_way.elements[idx] {
                ExpandedElement::Series { impedance, .. } => {
                    let z = eval_expanded_impedance(impedance, f)?;
                    let v_drop = i_right * z;
                    accumulate_leaf_stress(way_id, impedance, v_drop, f, &mut leaf_stats)?;
                    v_right += v_drop;
                }
                ExpandedElement::Shunt { impedance, .. } => {
                    let z = eval_expanded_impedance(impedance, f)?;
                    let i_branch = if z.norm() > 1e-12 {
                        v_right / z
                    } else {
                        Complex64::new(0.0, 0.0)
                    };
                    accumulate_leaf_stress(way_id, impedance, v_right, f, &mut leaf_stats)?;
                    i_right += i_branch;
                }
                ExpandedElement::ShortSeries { .. } | ExpandedElement::OpenSeries { .. } => {}
                ExpandedElement::Netlist { id, nodes, parts } => {
                    let m = netlist_to_abcd(nodes, parts, f)?;
                    let v_in = m.a * v_right + m.b * i_right;
                    let i_in = m.c * v_right + m.d * i_right;
                    let p_in = (v_in * i_in.conj()).re;
                    let p_out = (v_right * i_right.conj()).re;
                    let p_diss = (p_in - p_out).max(0.0);
                    let entry = netlist_stats
                        .entry(id.clone())
                        .or_insert((0.0, 0.0, 0.0, f));
                    entry.0 = entry.0.max(v_in.norm());
                    entry.1 = entry.1.max(i_in.norm());
                    if p_diss > entry.2 {
                        entry.2 = p_diss;
                        entry.3 = f;
                    }
                    v_right = v_in;
                    i_right = i_in;
                }
            }
        }
    }

    let mut out = Vec::with_capacity(leaf_stats.len() + netlist_stats.len());
    for (src_id, (mv, mi, mp, wf, rating)) in leaf_stats {
        let over = rating.is_some_and(|r| mp > r);
        out.push(ElementStressReport {
            way: way_id.to_string(),
            source_id: src_id,
            max_voltage_vrms: round2(mv),
            max_current_arms: round3(mi),
            max_power_w: round3(mp),
            worst_freq_hz: round1(wf),
            rated_power_w: rating,
            over_rating: over,
        });
    }
    for (src_id, (mv, mi, mp, wf)) in netlist_stats {
        out.push(ElementStressReport {
            way: way_id.to_string(),
            source_id: src_id,
            max_voltage_vrms: round2(mv),
            max_current_arms: round3(mi),
            max_power_w: round3(mp),
            worst_freq_hz: round1(wf),
            rated_power_w: None,
            over_rating: false,
        });
    }
    Ok(out)
}

fn find_corner_hz(freqs: &[f64], mag_db: &[f64], target_db: f64) -> Option<f64> {
    for i in 0..freqs.len().saturating_sub(1) {
        let a = mag_db[i] - target_db;
        let b = mag_db[i + 1] - target_db;
        if (a <= 0.0 && b >= 0.0) || (a >= 0.0 && b <= 0.0) {
            let frac = if (b - a).abs() > 1e-12 {
                (-a / (b - a)).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let f = freqs[i] * (freqs[i + 1] / freqs[i]).powf(frac);
            return Some(f);
        }
    }
    None
}

fn decimate_xy(xs: &[f64], ys: &[f64], max_pts: usize) -> Vec<[f64; 2]> {
    let n = xs.len().min(ys.len());
    if n <= max_pts {
        return (0..n).map(|i| [round1(xs[i]), round2(ys[i])]).collect();
    }
    let last = n - 1;
    (0..max_pts)
        .map(|i| {
            let idx = (i * last) / (max_pts - 1).max(1);
            [round1(xs[idx]), round2(ys[idx])]
        })
        .collect()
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
