// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Natural-language circuit description, closed-form approximations, and optional ASCII
//! ladder rendering (§4.9).

use std::collections::BTreeMap;
use std::f64::consts::PI;

use realfft::num_complex::Complex64;
use serde::{Deserialize, Serialize};

use crate::xover::blocks::{
    ExpandedElement, ExpandedImpedance, ExpandedWay, expand_state, expand_way,
};
use crate::xover::schema::{
    BlockKind, BlockSpec, ImpedanceExpr, JumperMode, NetworkItem, Polarity, ResistorRole, WaySpec,
    XoProject, XoState,
};
use crate::xover::simulate::eval_expanded_way_at_freq;
use crate::xover::units::{QuantityKind, canonical_string};

/// Full natural-language + ASCII description of a crossover state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateDescription {
    pub state_id: String,
    pub ways: BTreeMap<String, String>,
    pub text: String,
    pub ascii: BTreeMap<String, String>,
}

/// Produce a deterministic natural-language description (with closed-form approximations
/// explicitly tagged) and ASCII ladder rendering for an [`XoState`].
pub fn describe_state(
    state: &XoState,
    project: Option<&XoProject>,
) -> Result<StateDescription, String> {
    let expanded = expand_state(state)?;
    let mut ways_desc = BTreeMap::new();
    let mut ascii_map = BTreeMap::new();
    let mut lines = Vec::new();

    for (way_id, way) in &state.ways {
        let re_ohm = resolve_reference_re(state, way, project);
        let desc = describe_way(way_id, way, re_ohm);
        lines.push(desc.clone());
        ways_desc.insert(way_id.clone(), desc);

        if let Some(ew) = expanded.ways.get(way_id) {
            ascii_map.insert(way_id.clone(), render_ascii(way_id, ew));
        }
    }

    Ok(StateDescription {
        state_id: state.id.clone(),
        ways: ways_desc,
        text: lines.join("\n"),
        ascii: ascii_map,
    })
}

fn resolve_reference_re(state: &XoState, way: &WaySpec, project: Option<&XoProject>) -> f64 {
    project
        .and_then(|p| p.drivers.get(&way.driver))
        .and_then(|d| {
            state
                .side
                .and_then(|s| d.units.get(&s))
                .and_then(|u| u.re_dmm_ohm)
                .or_else(|| d.datasheet.as_ref().and_then(|ds| ds.re_ohm))
                .or(d.nominal_impedance_ohm)
        })
        .unwrap_or(8.0)
}

fn describe_way(way_id: &str, way: &WaySpec, re_ohm: f64) -> String {
    let mut header = capitalize(way_id);
    let pol_str = match way.polarity {
        Polarity::Normal => "normal",
        Polarity::Inverted => "inverted",
    };
    if let Some(intent) = &way.alignment_intent {
        header.push_str(&format!(" ({pol_str}, intent {intent})"));
    } else {
        header.push_str(&format!(" ({pol_str})"));
    }

    let mut stage_strs = Vec::new();
    let mut approx_notes = Vec::new();

    for item in &way.network {
        match item {
            NetworkItem::Block(b) => {
                let (s, note) = describe_block(b, re_ohm);
                stage_strs.push(s);
                if let Some(n) = note {
                    approx_notes.push(n);
                }
            }
            NetworkItem::Series(s) => {
                let label = s.id.as_deref().unwrap_or("series");
                let byp = s
                    .bypassed
                    .map(|m| format!(" (bypassed {m:?})"))
                    .unwrap_or_default();
                stage_strs.push(format!("{label} series [{}]{byp}", fmt_expr(&s.series)));
            }
            NetworkItem::Shunt(s) => {
                let label = s.id.as_deref().unwrap_or("shunt");
                let byp = s
                    .bypassed
                    .map(|m| format!(" (bypassed {m:?})"))
                    .unwrap_or_default();
                stage_strs.push(format!("{label} shunt [{}]{byp}", fmt_expr(&s.shunt)));
            }
            NetworkItem::Netlist(n) => {
                let byp = n
                    .netlist
                    .bypassed
                    .map(|m| format!(", bypassed {m:?}"))
                    .unwrap_or_default();
                stage_strs.push(format!(
                    "netlist {} ({} parts, {} nodes{byp})",
                    n.netlist.id,
                    n.netlist.parts.len(),
                    n.netlist.nodes.len()
                ));
            }
        }
    }

    let chain = if stage_strs.is_empty() {
        "direct (no network)".to_string()
    } else {
        stage_strs.join(" -> ")
    };

    if approx_notes.is_empty() {
        format!("{header}: {chain}.")
    } else {
        format!("{header}: {chain}. {}", approx_notes.join(" "))
    }
}

fn describe_block(b: &BlockSpec, re_ohm: f64) -> (String, Option<String>) {
    if let Some(byp) = b.bypassed {
        return (
            format!("{} ({:?}, bypassed {:?})", b.id, b.block, byp),
            None,
        );
    }

    match b.block {
        BlockKind::Lowpass | BlockKind::Highpass => {
            let order = b.order.unwrap_or(1);
            let ord_txt = match order {
                1 => "1st-order",
                2 => "2nd-order",
                3 => "3rd-order",
                4 => "4th-order",
                _ => "N-order",
            };
            let kind_txt = if b.block == BlockKind::Lowpass {
                "low-pass"
            } else {
                "high-pass"
            };
            let parts_list = describe_filter_parts(b);
            let note = approx_filter_corner_hz(b, re_ohm).map(|fc| {
                format!(
                    "Nominal {} electrical -3 dB ~= {} into {:.1}R Re (approximation; X10 simulation uses impedance model).",
                    b.id,
                    fmt_freq(fc),
                    re_ohm
                )
            });
            (format!("{ord_txt} {kind_txt} [{parts_list}]"), note)
        }
        BlockKind::SeriesResistor => {
            let r = fmt_part_lookup(b, "R");
            let role = match b.role {
                Some(ResistorRole::PreFilter) => " (pre-filter)",
                Some(ResistorRole::PostFilter) => " (post-filter)",
                Some(ResistorRole::Level) => " (level)",
                None => "",
            };
            (format!("{r} series resistor{role}"), None)
        }
        BlockKind::ShuntResistor => (format!("{} shunt resistor", fmt_part_lookup(b, "R")), None),
        BlockKind::Lpad => {
            let rs_txt = fmt_part_lookup(b, "series");
            let rp_txt = fmt_part_lookup(b, "shunt");
            let atten = match (
                effective_part_value(b, "series", QuantityKind::Resistance),
                effective_part_value(b, "shunt", QuantityKind::Resistance),
            ) {
                (Some(rs), Some(rp)) => {
                    let z_load = (rp * re_ohm) / (rp + re_ohm);
                    let db = 20.0 * (z_load / (rs + z_load)).log10();
                    format!("; ~= {db:.1} dB into {re_ohm:.1}R Re (approximation)")
                }
                _ => String::new(),
            };
            (
                format!("L-pad [{rs_txt} series / {rp_txt} shunt{atten}]"),
                None,
            )
        }
        BlockKind::Notch => {
            let kind_txt = b.kind.as_deref().unwrap_or("notch");
            let r = fmt_part_lookup(b, "R");
            let l = fmt_part_lookup(b, "L");
            let c = fmt_part_lookup(b, "C");
            let f0_txt = match (
                effective_part_value(b, "L", QuantityKind::Inductance),
                effective_part_value(b, "C", QuantityKind::Capacitance),
            ) {
                (Some(lv), Some(cv)) => {
                    let f0 = 1.0 / (2.0 * PI * (lv * cv).sqrt());
                    format!("; f0 ~= {} (approximation)", fmt_freq(f0))
                }
                _ => String::new(),
            };
            (
                format!("notch {} ({kind_txt}) [{r}, {l}, {c}{f0_txt}]", b.id),
                None,
            )
        }
        BlockKind::Zobel => {
            let r = fmt_part_lookup(b, "R");
            let c = fmt_part_lookup(b, "C");
            let fz = match (
                effective_part_value(b, "R", QuantityKind::Resistance),
                effective_part_value(b, "C", QuantityKind::Capacitance),
            ) {
                (Some(rv), Some(cv)) => {
                    let f = 1.0 / (2.0 * PI * rv * cv);
                    format!("; corner ~= {} (approximation)", fmt_freq(f))
                }
                _ => String::new(),
            };
            (format!("Zobel [{r} + {c} shunt{fz}]"), None)
        }
        BlockKind::ImpedanceComp => {
            let tgt = b.target.as_deref().unwrap_or("?");
            let parts: Vec<String> = b
                .parts
                .iter()
                .map(|(k, v)| format!("{k}={}", fmt_expr(v)))
                .collect();
            let f0_txt = match (
                effective_part_value(b, "L", QuantityKind::Inductance),
                effective_part_value(b, "C", QuantityKind::Capacitance),
            ) {
                (Some(lv), Some(cv)) => {
                    let f0 = 1.0 / (2.0 * PI * (lv * cv).sqrt());
                    format!("; f0 ~= {} (approximation)", fmt_freq(f0))
                }
                _ => String::new(),
            };
            (
                format!("impedance_comp ({tgt}) [{}{f0_txt}]", parts.join(", ")),
                None,
            )
        }
        BlockKind::Bsc => {
            let l = fmt_part_lookup(b, "L");
            let r = fmt_part_lookup(b, "R");
            let fc_txt = match (
                effective_part_value(b, "L", QuantityKind::Inductance),
                effective_part_value(b, "R", QuantityKind::Resistance),
            ) {
                (Some(lv), Some(rv)) => {
                    let f = rv / (2.0 * PI * lv);
                    format!("; shelf ~= {} (approximation)", fmt_freq(f))
                }
                _ => String::new(),
            };
            (format!("BSC [{l} || {r} series{fc_txt}]"), None)
        }
        BlockKind::Contour => {
            let k = b.kind.as_deref().unwrap_or("contour");
            let parts: Vec<String> = b
                .parts
                .iter()
                .map(|(name, v)| format!("{name}={}", fmt_expr(v)))
                .collect();
            (format!("contour ({k}) [{}]", parts.join(" || ")), None)
        }
        BlockKind::BypassCap => (format!("bypass cap [{}]", fmt_part_lookup(b, "C")), None),
        BlockKind::Jumper => {
            let m = match b.mode {
                Some(JumperMode::Short) => "short",
                Some(JumperMode::Open) => "open",
                None => "?",
            };
            (format!("jumper {} ({m})", b.id), None)
        }
    }
}

fn describe_filter_parts(b: &BlockSpec) -> String {
    let order = b.order.unwrap_or(1) as usize;
    let tokens: Vec<char> = if let Some(topo) = &b.topology {
        topo.split_whitespace()
            .filter_map(|t| t.chars().next())
            .collect()
    } else {
        (0..order)
            .map(|i| match (b.block, i % 2) {
                (BlockKind::Lowpass, 0) | (BlockKind::Highpass, 1) => 'L',
                _ => 'C',
            })
            .collect()
    };
    let mut l_cnt = 0;
    let mut c_cnt = 0;
    let mut segs = Vec::new();
    for ch in tokens {
        let name = if ch == 'L' {
            l_cnt += 1;
            format!("L{l_cnt}")
        } else {
            c_cnt += 1;
            format!("C{c_cnt}")
        };
        let is_series = (b.block == BlockKind::Lowpass && ch == 'L')
            || (b.block == BlockKind::Highpass && ch == 'C');
        let role = if is_series { "series" } else { "shunt" };
        segs.push(format!("{} {role}", fmt_part_lookup(b, &name)));
    }
    segs.join(" -> ")
}

/// Compute the true electrical -3 dB corner frequency of a lowpass/highpass block into `re_ohm`
/// by evaluating its actual expanded ABCD ladder transfer function (A-16).
fn approx_filter_corner_hz(b: &BlockSpec, re_ohm: f64) -> Option<f64> {
    if !matches!(b.block, BlockKind::Lowpass | BlockKind::Highpass) || re_ohm <= 0.0 {
        return None;
    }
    let tmp_way = WaySpec {
        driver: "load".to_string(),
        polarity: Polarity::Normal,
        alignment_intent: None,
        network: vec![NetworkItem::Block(b.clone())],
    };
    let expanded = expand_way("tmp", &tmp_way).ok()?;
    let z_load = Complex64::new(re_ohm, 0.0);

    // Log sweep from 10 Hz to 100 kHz (400 points) to find passband ref and -3.01 dB crossing.
    let n = 400usize;
    let f_min = 10.0_f64;
    let f_max = 100_000.0_f64;
    let mut freqs = Vec::with_capacity(n);
    let mut db = Vec::with_capacity(n);
    for i in 0..n {
        let frac = (i as f64) / ((n - 1) as f64);
        let f = f_min * (f_max / f_min).powf(frac);
        let (t, _) = eval_expanded_way_at_freq(&expanded, f, z_load).ok()?;
        freqs.push(f);
        db.push(20.0 * t.norm().max(1e-12).log10());
    }

    let ref_db = if b.block == BlockKind::Lowpass {
        db[0]
    } else {
        db[n - 1]
    };
    let target = ref_db - 3.0103;
    if b.block == BlockKind::Lowpass {
        for i in 1..n {
            if db[i] <= target && db[i - 1] > target {
                let t = (target - db[i - 1]) / (db[i] - db[i - 1]).min(-1e-12);
                return Some(freqs[i - 1] * (freqs[i] / freqs[i - 1]).powf(t.clamp(0.0, 1.0)));
            }
        }
    } else {
        for i in (1..n).rev() {
            if db[i - 1] <= target && db[i] > target {
                let t = (target - db[i]) / (db[i - 1] - db[i]).min(-1e-12);
                return Some(freqs[i] * (freqs[i - 1] / freqs[i]).powf(t.clamp(0.0, 1.0)));
            }
        }
    }
    None
}

fn effective_part_value(b: &BlockSpec, name: &str, kind: QuantityKind) -> Option<f64> {
    let ImpedanceExpr::Part(spec) = b.parts.get(name)? else {
        return None;
    };
    if let Some(m) = &spec.measured
        && let Ok(v) = m.parse(kind)
    {
        return Some(v);
    }
    let primary = match kind {
        QuantityKind::Resistance => spec.r.as_ref()?,
        QuantityKind::Inductance => spec.l.as_ref()?,
        QuantityKind::Capacitance => spec.c.as_ref()?,
        _ => return None,
    };
    primary.parse(kind).ok()
}

fn fmt_part_lookup(b: &BlockSpec, name: &str) -> String {
    match b.parts.get(name) {
        Some(expr) => fmt_expr(expr),
        None => format!("?{name}"),
    }
}

fn fmt_expr(expr: &ImpedanceExpr) -> String {
    match expr {
        ImpedanceExpr::Part(p) => {
            let primary =
                p.r.as_ref()
                    .or(p.l.as_ref())
                    .or(p.c.as_ref())
                    .map(|u| u.as_str())
                    .unwrap_or("?");
            let mut extras = Vec::new();
            if let Some(m) = &p.measured {
                extras.push(format!("meas {}", m.as_str()));
            }
            if let Some(dcr) = &p.dcr {
                extras.push(format!("{} DCR", dcr.as_str()));
            }
            if let Some(esr) = &p.esr {
                extras.push(format!("{} ESR", esr.as_str()));
            }
            if let Some(byp) = p.bypassed {
                extras.push(format!("bypassed {byp:?}"));
            }
            if extras.is_empty() {
                primary.to_string()
            } else {
                format!("{primary} ({})", extras.join(", "))
            }
        }
        ImpedanceExpr::Series(s) => s
            .series
            .iter()
            .map(fmt_expr)
            .collect::<Vec<_>>()
            .join(" + "),
        ImpedanceExpr::Parallel(p) => p
            .parallel
            .iter()
            .map(fmt_expr)
            .collect::<Vec<_>>()
            .join(" || "),
    }
}

fn fmt_freq(hz: f64) -> String {
    if hz >= 1000.0 {
        format!("{:.2} kHz", hz / 1000.0)
    } else {
        format!("{hz:.0} Hz")
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Render a compact single-line ASCII ladder strip with shunt legs listed beneath (§4.9).
pub fn render_ascii(way_id: &str, way: &ExpandedWay) -> String {
    let mut rail = String::from("AMP+");
    let mut shunts: Vec<String> = Vec::new();

    for el in &way.elements {
        match el {
            ExpandedElement::Series { impedance, .. } => {
                rail.push_str(&format!("--[{}]", fmt_expanded_compact(impedance)));
            }
            ExpandedElement::Shunt {
                source_id,
                impedance,
            } => {
                let idx = shunts.len() + 1;
                rail.push_str(&format!("--T{idx}"));
                shunts.push(format!(
                    "  T{idx} ({source_id} -> GND): {}",
                    fmt_expanded_compact(impedance)
                ));
            }
            ExpandedElement::ShortSeries { .. } => {
                rail.push_str("--[SHORT]");
            }
            ExpandedElement::OpenSeries { .. } => {
                rail.push_str("--/OPEN/--");
            }
            ExpandedElement::Netlist { id, .. } => {
                rail.push_str(&format!("--<NETLIST:{id}>"));
            }
        }
    }

    let pol_sym = match way.polarity {
        Polarity::Normal => "+",
        Polarity::Inverted => "-",
    };
    rail.push_str(&format!("-- {}({pol_sym})", way_id.to_ascii_uppercase()));

    if shunts.is_empty() {
        rail
    } else {
        format!("{rail}\n{}", shunts.join("\n"))
    }
}

fn fmt_expanded_compact(imp: &ExpandedImpedance) -> String {
    match imp {
        ExpandedImpedance::Leaf(p) => canonical_string(p.quantity, p.effective),
        ExpandedImpedance::Series { items } => items
            .iter()
            .map(fmt_expanded_compact)
            .collect::<Vec<_>>()
            .join("+"),
        ExpandedImpedance::Parallel { items } => items
            .iter()
            .map(fmt_expanded_compact)
            .collect::<Vec<_>>()
            .join("||"),
    }
}
