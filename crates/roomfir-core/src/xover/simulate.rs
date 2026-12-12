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
use crate::xover::timing_fit::{StoredTimingFits, load_stored_timing_fits, reconstruct_band_min_phase_rad};
use crate::xover::units::QuantityKind;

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

/// Evaluate one leaf [`ExpandedPart`] complex impedance at `freq_hz` (D10 effective value + DCR/ESR).
pub fn eval_expanded_part(part: &ExpandedPart, freq_hz: f64) -> Complex64 {
    let omega = 2.0 * PI * freq_hz.max(1e-6);
    match part.quantity {
        QuantityKind::Resistance => Complex64::new(part.effective.max(1e-9), 0.0),
        QuantityKind::Inductance => {
            let r_ser = part.dcr_ohm.unwrap_or(0.0).max(0.0);
            Complex64::new(r_ser, omega * part.effective.max(1e-15))
        }
        QuantityKind::Capacitance => {
            let r_ser = part.esr_ohm.unwrap_or(0.0).max(0.0);
            let c = part.effective.max(1e-15);
            Complex64::new(r_ser, -1.0 / (omega * c))
        }
        _ => Complex64::new(part.effective, 0.0),
    }
}

/// Recursively evaluate a composite [`ExpandedImpedance`] at `freq_hz`.
pub fn eval_expanded_impedance(imp: &ExpandedImpedance, freq_hz: f64) -> Complex64 {
    match imp {
        ExpandedImpedance::Leaf(p) => eval_expanded_part(p, freq_hz),
        ExpandedImpedance::Series { items } => {
            let mut sum = Complex64::new(0.0, 0.0);
            for it in items {
                sum += eval_expanded_impedance(it, freq_hz);
            }
            sum
        }
        ExpandedImpedance::Parallel { items } => {
            let mut y_sum = Complex64::new(0.0, 0.0);
            for it in items {
                let z = eval_expanded_impedance(it, freq_hz);
                if z.norm() < 1e-12 {
                    return Complex64::new(1e-12, 0.0);
                }
                y_sum += Complex64::new(1.0, 0.0) / z;
            }
            if y_sum.norm() < 1e-18 {
                Complex64::new(1e12, 0.0)
            } else {
                Complex64::new(1.0, 0.0) / y_sum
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
                let z = eval_expanded_impedance(impedance, freq_hz);
                chain = chain.mul(AbcdMatrix::series(z));
            }
            ExpandedElement::Shunt { impedance, .. } => {
                let z = eval_expanded_impedance(impedance, freq_hz);
                chain = chain.mul(AbcdMatrix::shunt(z));
            }
            ExpandedElement::ShortSeries { .. } => {}
            ExpandedElement::OpenSeries { .. } => {
                return Ok((Complex64::new(0.0, 0.0), Complex64::new(1e12, 0.0)));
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
        let z = eval_expanded_part(&p.part, freq_hz);
        let adm = if z.norm() > 1e-12 {
            Complex64::new(1.0, 0.0) / z
        } else {
            Complex64::new(1e12, 0.0)
        };
        let a = node_idx.get(p.between[0].as_str()).copied();
        let b = node_idx.get(p.between[1].as_str()).copied();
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
        let model = DriverImpedanceModel::from_driver_spec(drv, side);
        let src = if drv
            .units
            .get(&side)
            .and_then(|u| u.re_dmm_ohm)
            .is_some()
        {
            "dmm_re+datasheet".to_string()
        } else if drv.datasheet.is_some() {
            "datasheet".to_string()
        } else {
            "nominal_fallback".to_string()
        };
        return (model, src);
    }
    (DriverImpedanceModel::nominal_8ohm(), "nominal_8ohm".to_string())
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
        // EPDR proxy: |Z| * cos(phi) / (1 + sin(|phi|)) — decreases sharply under reactive phase!
        let epdr = z_mag / (1.0 + phi.abs().sin()).max(1.0);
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
        way_models.insert(w.clone(), resolve_driver_impedance(store, &project, side, w).0);
    }

    let timing_fits = load_stored_timing_fits(store).unwrap_or_default();
    let (sum_parent, sum_cand, null_cand, xo_hz_cand, mut warnings) = predict_acoustic_pair(
        store,
        &project,
        side,
        parent_state_id,
        &position,
        &exp_parent,
        &exp_cand,
        &way_models,
        &timing_fits,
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
        way_models.insert(w.clone(), resolve_driver_impedance(store, &project, side, w).0);
    }
    let timing_fits = load_stored_timing_fits(store).unwrap_or_default();

    let eval_metric = |cand_state: &XoState| -> Result<f64, String> {
        let exp_cand = expand_state(cand_state)?;
        let (_, sum_cand, null_cand, xo_hz, _) = predict_acoustic_pair(
            store,
            &project,
            side,
            state_id,
            &position,
            &exp_base,
            &exp_cand,
            &way_models,
            &timing_fits,
            &grid,
        )?;
        match target_metric {
            "null_freq_hz" => {
                let xo_target = project.crossovers.first().map(|c| c.target_hz).unwrap_or(2200.0);
                let (nf, _) = null_cand
                    .as_ref()
                    .map(|nv| find_predicted_null(&grid.freqs_hz, &sum_cand, nv, xo_target))
                    .unwrap_or((None, None));
                Ok(nf.unwrap_or(xo_target))
            }
            "null_depth_db" => {
                let xo_target = project.crossovers.first().map(|c| c.target_hz).unwrap_or(2200.0);
                let (_, nd) = null_cand
                    .as_ref()
                    .map(|nv| find_predicted_null(&grid.freqs_hz, &sum_cand, nv, xo_target))
                    .unwrap_or((None, None));
                Ok(nd.unwrap_or(0.0))
            }
            "xo_freq_hz" => Ok(xo_hz.unwrap_or(
                project.crossovers.first().map(|c| c.target_hz).unwrap_or(2200.0),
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

    for (way_id, way) in &state.ways {
        for item in &way.network {
            if let crate::xover::schema::NetworkItem::Block(block) = item {
                for (pname, expr) in &block.parts {
                    if let crate::xover::schema::ImpedanceExpr::Part(spec) = expr {
                        let (qty, cur_val, cur_str) =
                            if let Some(ref f) = spec.r {
                                (QuantityKind::Resistance, f.parse(QuantityKind::Resistance).ok(), f.as_str().to_string())
                            } else if let Some(ref f) = spec.l {
                                (QuantityKind::Inductance, f.parse(QuantityKind::Inductance).ok(), f.as_str().to_string())
                            } else if let Some(ref f) = spec.c {
                                (QuantityKind::Capacitance, f.parse(QuantityKind::Capacitance).ok(), f.as_str().to_string())
                            } else {
                                continue;
                            };
                        let Some(v0) = cur_val.filter(|v| *v > 0.0) else {
                            continue;
                        };
                        let target_path = format!("{way_id}.{}.{pname}", block.id);
                        let v_hi = crate::xover::units::canonical_string(qty, v0 * (1.0 + eps));
                        let v_lo = crate::xover::units::canonical_string(qty, v0 * (1.0 - eps));
                        let op_hi = ChangeOp::SetValue {
                            target: target_path.clone(),
                            from: None,
                            to: crate::xover::units::UnitField::text(v_hi),
                        };
                        let op_lo = ChangeOp::SetValue {
                            target: target_path,
                            from: None,
                            to: crate::xover::units::UnitField::text(v_lo),
                        };
                        if let (Ok(st_hi), Ok(st_lo)) =
                            (apply_ops(&state, &[op_hi]), apply_ops(&state, &[op_lo]))
                            && let (Ok(m_hi), Ok(m_lo)) = (eval_metric(&st_hi), eval_metric(&st_lo))
                        {
                            let d_ln = ((1.0 + eps) / (1.0 - eps)).ln();
                            let sens = (m_hi - m_lo) / d_ln;
                            entries.push(SensitivityEntry {
                                rank: 0,
                                way: way_id.clone(),
                                block_id: block.id.clone(),
                                part_name: pname.clone(),
                                current_value: cur_str,
                                sensitivity_per_ln: round2(sens),
                                delta_for_plus_10pct: round2(sens * 1.1_f64.ln()),
                            });
                        }
                    }
                }
            }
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
        .unwrap_or_else(|| "no tunable block parts".to_string());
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

    let mut residuals = Vec::new();
    let mut freqs = Vec::new();
    for (rs, rn) in c_solo.rows.iter().zip(c_naked.rows.iter()) {
        if !rs.valid || !rn.valid || rs.freq_hz < 120.0 || rs.freq_hz > 16_000.0 {
            continue;
        }
        let meas_ratio_db = rs.spl_db - rn.spl_db;
        let (t_sim, _) = eval_expanded_way_at_freq(&exp_way, rs.freq_hz, model.eval(rs.freq_hz))?;
        let sim_db = 20.0 * t_sim.norm().max(1e-9).log10();
        // Only evaluate within 20 dB of passband so stopband noise doesn't trigger false alarms
        if sim_db < -20.0 {
            continue;
        }
        residuals.push(meas_ratio_db - sim_db);
        freqs.push(rs.freq_hz);
    }
    if residuals.len() < 8 {
        return Ok(None);
    }
    // Remove mean broadband level offset (session gain drift) before checking shape residual
    let mean_off = residuals.iter().sum::<f64>() / residuals.len() as f64;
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

#[allow(clippy::too_many_arguments)]
fn predict_acoustic_pair(
    store: &XoProjectStore,
    project: &XoProject,
    side: Side,
    parent_state_id: &str,
    position: &str,
    exp_parent: &ExpandedNetwork,
    exp_cand: &ExpandedNetwork,
    way_models: &BTreeMap<String, DriverImpedanceModel>,
    timing_fits: &StoredTimingFits,
    grid: &LogFreqGrid,
) -> Result<
    (
        Vec<Complex64>,
        Vec<Complex64>,
        Option<Vec<Complex64>>,
        Option<f64>,
        Vec<String>,
    ),
    String,
> {
    let all_meas = list_measurements(store)?;
    let mut warnings = Vec::new();
    let mut way_parent_resp: BTreeMap<String, Vec<Complex64>> = BTreeMap::new();
    let mut way_cand_resp: BTreeMap<String, Vec<Complex64>> = BTreeMap::new();

    for way_id in &project.speaker.ways {
        let model = &way_models[way_id];
        let wp = exp_parent
            .ways
            .get(way_id)
            .ok_or_else(|| format!("parent missing way '{way_id}'"))?;
        let wc = exp_cand
            .ways
            .get(way_id)
            .ok_or_else(|| format!("candidate missing way '{way_id}'"))?;

        // Build complex raw driver response D_w(f) from driver_naked (preferred) or de-embedded driver_solo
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
            interp_complex_min_phase(&curves, &grid.freqs_hz)
        } else if let Some(sm) = solo_m {
            let curves = ensure_curves(store, &sm.id)?;
            let solo_c = interp_complex_min_phase(&curves, &grid.freqs_hz);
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

    // Apply stored relative acoustic delay tau from drivers/timing_fits.yaml for each crossover
    let mut way_delay_s: BTreeMap<String, f64> = BTreeMap::new();
    for w in &project.speaker.ways {
        way_delay_s.insert(w.clone(), 0.0);
    }
    for xo in &project.crossovers {
        let key = StoredTimingFits::key(side, &xo.id, position);
        if let Some(entry) = timing_fits.entries.get(&key) {
            let base_d = way_delay_s.get(&xo.between[0]).copied().unwrap_or(0.0);
            way_delay_s.insert(xo.between[1].clone(), base_d + entry.tau_ms * 1e-3);
        }
    }

    let mut sum_parent = vec![Complex64::new(0.0, 0.0); grid.len()];
    let mut sum_cand = vec![Complex64::new(0.0, 0.0); grid.len()];
    for w in &project.speaker.ways {
        let d_s = way_delay_s.get(w).copied().unwrap_or(0.0);
        for (i, &f) in grid.freqs_hz.iter().enumerate() {
            let delay = Complex64::from_polar(1.0, -2.0 * PI * f * d_s);
            sum_parent[i] += way_parent_resp[w][i] * delay;
            sum_cand[i] += way_cand_resp[w][i] * delay;
        }
    }

    let (null_cand, xo_hz_cand) = if let Some(xo) = project.crossovers.first() {
        let wa = &xo.between[0];
        let wb = &xo.between[1];
        let da = way_delay_s.get(wa).copied().unwrap_or(0.0);
        let db = way_delay_s.get(wb).copied().unwrap_or(0.0);
        let mut null_v = Vec::with_capacity(grid.len());
        let mut best_xo = None;
        let mut best_diff = f64::INFINITY;
        for (i, &f) in grid.freqs_hz.iter().enumerate() {
            let ha = way_cand_resp[wa][i] * Complex64::from_polar(1.0, -2.0 * PI * f * da);
            let hb = way_cand_resp[wb][i] * Complex64::from_polar(1.0, -2.0 * PI * f * db);
            null_v.push(ha - hb);
            if f >= xo.target_hz / 3.0 && f <= xo.target_hz * 3.0 {
                let diff = (20.0 * ha.norm().max(1e-9).log10()
                    - 20.0 * hb.norm().max(1e-9).log10())
                .abs();
                if diff < best_diff {
                    best_diff = diff;
                    best_xo = Some(f);
                }
            }
        }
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

fn interp_complex_min_phase(curves: &CurvesTable, target_freqs: &[f64]) -> Vec<Complex64> {
    let min_ph = reconstruct_band_min_phase_rad(curves);
    let src_f: Vec<f64> = curves.rows.iter().map(|r| r.freq_hz).collect();
    let src_spl: Vec<f64> = curves.rows.iter().map(|r| r.spl_db).collect();
    let mut out = Vec::with_capacity(target_freqs.len());
    for &f in target_freqs {
        let spl = interp_log_x(&src_f, &src_spl, f);
        let ph = interp_log_x(&src_f, &min_ph, f);
        let mag = 10.0_f64.powf(spl / 20.0);
        out.push(Complex64::from_polar(mag, ph));
    }
    out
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
    let idx = xs.partition_point(|&v| v < x).saturating_sub(1).min(last - 1);
    let t = ((x / xs[idx]).ln() / (xs[idx + 1] / xs[idx]).ln().max(1e-12)).clamp(0.0, 1.0);
    ys[idx] + t * (ys[idx + 1] - ys[idx])
}

fn find_predicted_null(
    freqs: &[f64],
    sum_vec: &[Complex64],
    null_vec: &[Complex64],
    xo_target_hz: f64,
) -> (Option<f64>, Option<f64>) {
    let f_lo = xo_target_hz / 2.0;
    let f_hi = xo_target_hz * 2.0;
    let mut best_depth = f64::INFINITY;
    let mut best_freq = None;
    for (i, &f) in freqs.iter().enumerate() {
        if f < f_lo || f > f_hi {
            continue;
        }
        let s_db = 20.0 * sum_vec[i].norm().max(1e-9).log10();
        let n_db = 20.0 * null_vec[i].norm().max(1e-9).log10();
        let d = n_db - s_db;
        if d < best_depth {
            best_depth = d;
            best_freq = Some(f);
        }
    }
    (best_freq, best_freq.map(|_| best_depth))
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
            let z_l = way_models[way_id].eval(f);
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

fn compute_way_element_stress(
    way_id: &str,
    exp_way: &ExpandedWay,
    way_spec: Option<&crate::xover::schema::WaySpec>,
    model: &DriverImpedanceModel,
    freqs: &[f64],
    drive_vrms: f64,
) -> Result<Vec<ElementStressReport>, String> {
    // Collect optional resistor power ratings from the source state blocks
    let mut rated_power: BTreeMap<String, f64> = BTreeMap::new();
    if let Some(ws) = way_spec {
        for item in &ws.network {
            if let crate::xover::schema::NetworkItem::Block(b) = item {
                for (pname, expr) in &b.parts {
                    if let crate::xover::schema::ImpedanceExpr::Part(spec) = expr
                        && let Some(pw) = spec.power_w
                    {
                        rated_power.insert(format!("{}.{pname}", b.id), pw);
                        rated_power.insert(b.id.clone(), pw);
                    }
                }
            }
        }
    }

    let n_el = exp_way.elements.len();
    let mut max_v = vec![0.0_f64; n_el];
    let mut max_i = vec![0.0_f64; n_el];
    let mut max_p = vec![0.0_f64; n_el];
    let mut worst_f = vec![20.0_f64; n_el];

    for &f in freqs {
        let z_load = model.eval(f);
        let (t, _) = eval_expanded_way_at_freq(exp_way, f, z_load)?;
        let mut v_right = Complex64::new(drive_vrms, 0.0) * t;
        let mut i_right = if z_load.norm() > 1e-12 {
            v_right / z_load
        } else {
            Complex64::new(0.0, 0.0)
        };

        // Walk backward from driver toward amplifier through each ladder element
        for idx in (0..n_el).rev() {
            match &exp_way.elements[idx] {
                ExpandedElement::Series { impedance, .. } => {
                    let z = eval_expanded_impedance(impedance, f);
                    let v_drop = i_right * z;
                    let p_diss = (i_right.norm_sqr() * z.re).max(0.0);
                    if v_drop.norm() > max_v[idx] {
                        max_v[idx] = v_drop.norm();
                    }
                    if i_right.norm() > max_i[idx] {
                        max_i[idx] = i_right.norm();
                    }
                    if p_diss > max_p[idx] {
                        max_p[idx] = p_diss;
                        worst_f[idx] = f;
                    }
                    v_right += v_drop;
                }
                ExpandedElement::Shunt { impedance, .. } => {
                    let z = eval_expanded_impedance(impedance, f);
                    let i_branch = if z.norm() > 1e-12 {
                        v_right / z
                    } else {
                        Complex64::new(0.0, 0.0)
                    };
                    let p_diss = (i_branch.norm_sqr() * z.re).max(0.0);
                    if v_right.norm() > max_v[idx] {
                        max_v[idx] = v_right.norm();
                    }
                    if i_branch.norm() > max_i[idx] {
                        max_i[idx] = i_branch.norm();
                    }
                    if p_diss > max_p[idx] {
                        max_p[idx] = p_diss;
                        worst_f[idx] = f;
                    }
                    i_right += i_branch;
                }
                ExpandedElement::ShortSeries { .. } | ExpandedElement::OpenSeries { .. } => {}
                ExpandedElement::Netlist { nodes, parts, .. } => {
                    let m = netlist_to_abcd(nodes, parts, f)?;
                    let v_in = m.a * v_right + m.b * i_right;
                    let i_in = m.c * v_right + m.d * i_right;
                    let p_in = (v_in * i_in.conj()).re;
                    let p_out = (v_right * i_right.conj()).re;
                    let p_diss = (p_in - p_out).max(0.0);
                    max_v[idx] = max_v[idx].max(v_in.norm());
                    max_i[idx] = max_i[idx].max(i_in.norm());
                    if p_diss > max_p[idx] {
                        max_p[idx] = p_diss;
                        worst_f[idx] = f;
                    }
                    v_right = v_in;
                    i_right = i_in;
                }
            }
        }
    }

    let mut out = Vec::with_capacity(n_el);
    for (idx, el) in exp_way.elements.iter().enumerate() {
        let src_id = match el {
            ExpandedElement::Series { source_id, .. }
            | ExpandedElement::Shunt { source_id, .. }
            | ExpandedElement::ShortSeries { source_id }
            | ExpandedElement::OpenSeries { source_id } => source_id.clone(),
            ExpandedElement::Netlist { id, .. } => id.clone(),
        };
        let rating = rated_power.get(&src_id).copied();
        let over = rating.is_some_and(|r| max_p[idx] > r);
        out.push(ElementStressReport {
            way: way_id.to_string(),
            source_id: src_id,
            max_voltage_vrms: round2(max_v[idx]),
            max_current_arms: round3(max_i[idx]),
            max_power_w: round3(max_p[idx]),
            worst_freq_hz: round1(worst_f[idx]),
            rated_power_w: rating,
            over_rating: over,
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
