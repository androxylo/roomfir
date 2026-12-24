// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Deterministic crossover block expansion into a canonical ordered ladder netlist (§4.4, §4.9).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::xover::schema::{
    BlockKind, BlockSpec, BypassMode, ImpedanceExpr, JumperMode, NetworkItem, PartSpec, Polarity,
    WaySpec, XoState,
};
use crate::xover::units::{QuantityKind, canonical_string};

/// Canonical expanded network for an entire crossover state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpandedNetwork {
    pub ways: BTreeMap<String, ExpandedWay>,
}

/// Canonical expanded ordered ladder for one way (from amplifier terminals towards the driver).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpandedWay {
    pub driver: String,
    pub polarity: Polarity,
    pub alignment_intent: Option<String>,
    pub elements: Vec<ExpandedElement>,
}

/// One element in the canonical expanded ladder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "element", rename_all = "snake_case")]
pub enum ExpandedElement {
    Series {
        source_id: String,
        impedance: ExpandedImpedance,
    },
    Shunt {
        source_id: String,
        impedance: ExpandedImpedance,
    },
    ShortSeries {
        source_id: String,
    },
    OpenSeries {
        source_id: String,
    },
    Netlist {
        id: String,
        nodes: Vec<String>,
        parts: Vec<ExpandedNetlistPart>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpandedNetlistPart {
    pub id: String,
    pub between: [String; 2],
    pub part: ExpandedPart,
}

/// Canonical composite impedance expression with resolved SI base values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExpandedImpedance {
    Leaf(ExpandedPart),
    Series { items: Vec<ExpandedImpedance> },
    Parallel { items: Vec<ExpandedImpedance> },
}

/// Resolved leaf component carrying its stable path and preferred effective value (D10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpandedPart {
    pub path: String,
    pub quantity: QuantityKind,
    pub nominal: f64,
    /// Preferred value for simulation/impedance fit: LCR `measured` if present, else `nominal` (D10).
    pub effective: f64,
    pub canonical_nominal: String,
    pub has_measured: bool,
    pub dcr_ohm: Option<f64>,
    pub esr_ohm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rated_power_w: Option<f64>,
    pub part_identity: Option<String>,
    pub inventory_id: Option<String>,
    pub bypassed: Option<BypassMode>,
}

/// Expand all ways of an [`XoState`] deterministically into a canonical [`ExpandedNetwork`].
pub fn expand_state(state: &XoState) -> Result<ExpandedNetwork, String> {
    let mut ways = BTreeMap::new();
    for (way_id, way) in &state.ways {
        ways.insert(way_id.clone(), expand_way(way_id, way)?);
    }
    Ok(ExpandedNetwork { ways })
}

/// Expand one [`WaySpec`] into its ordered canonical ladder elements.
pub fn expand_way(way_id: &str, way: &WaySpec) -> Result<ExpandedWay, String> {
    let mut elements: Vec<ExpandedElement> = Vec::new();
    for (idx, item) in way.network.iter().enumerate() {
        match item {
            NetworkItem::Block(block) => expand_block(way_id, block, &mut elements)?,
            NetworkItem::Series(el) => {
                let source_id = el.id.clone().unwrap_or_else(|| format!("series_{idx}"));
                match el.bypassed {
                    Some(BypassMode::Short) => {
                        elements.push(ExpandedElement::ShortSeries { source_id })
                    }
                    Some(BypassMode::Open) => {
                        elements.push(ExpandedElement::OpenSeries { source_id })
                    }
                    None => {
                        let resolved = resolve_impedance_expr(
                            &el.series,
                            &format!("{way_id}.{source_id}"),
                            None,
                        )?;
                        push_series_resolved(&mut elements, source_id, resolved);
                    }
                }
            }
            NetworkItem::Shunt(el) => {
                let source_id = el.id.clone().unwrap_or_else(|| format!("shunt_{idx}"));
                match el.bypassed {
                    Some(BypassMode::Open) => {
                        // Open shunt leg has no effect; omit from canonical ladder
                    }
                    Some(BypassMode::Short) => {
                        return Err(format!(
                            "way '{way_id}' shunt element '{source_id}' cannot be shorted directly to ground"
                        ));
                    }
                    None => {
                        let resolved = resolve_impedance_expr(
                            &el.shunt,
                            &format!("{way_id}.{source_id}"),
                            None,
                        )?;
                        push_shunt_resolved(&mut elements, source_id, resolved)?;
                    }
                }
            }
            NetworkItem::Netlist(wrapper) => {
                let nl = &wrapper.netlist;
                match nl.bypassed {
                    Some(BypassMode::Short) => {
                        elements.push(ExpandedElement::ShortSeries {
                            source_id: nl.id.clone(),
                        });
                    }
                    Some(BypassMode::Open) => {
                        elements.push(ExpandedElement::OpenSeries {
                            source_id: nl.id.clone(),
                        });
                    }
                    None => {
                        let mut parts = Vec::with_capacity(nl.parts.len());
                        for p in &nl.parts {
                            let ep = expand_part(
                                &p.spec,
                                &format!("{way_id}.{}.{}", nl.id, p.id),
                                None,
                            )?;
                            // Resolve part-level bypass in netlist (A-3): open drops the branch,
                            // short replaces it with a 1e-9 Ohm wire.
                            match ep.bypassed {
                                Some(BypassMode::Open) => continue,
                                Some(BypassMode::Short) => {
                                    parts.push(ExpandedNetlistPart {
                                        id: p.id.clone(),
                                        between: p.between.clone(),
                                        part: ExpandedPart {
                                            path: ep.path,
                                            quantity: QuantityKind::Resistance,
                                            nominal: 1e-9,
                                            effective: 1e-9,
                                            canonical_nominal: "0R".to_string(),
                                            has_measured: false,
                                            dcr_ohm: None,
                                            esr_ohm: None,
                                            rated_power_w: None,
                                            part_identity: ep.part_identity,
                                            inventory_id: ep.inventory_id,
                                            bypassed: Some(BypassMode::Short),
                                        },
                                    });
                                }
                                None => {
                                    parts.push(ExpandedNetlistPart {
                                        id: p.id.clone(),
                                        between: p.between.clone(),
                                        part: ep,
                                    });
                                }
                            }
                        }
                        elements.push(ExpandedElement::Netlist {
                            id: nl.id.clone(),
                            nodes: nl.nodes.clone(),
                            parts,
                        });
                    }
                }
            }
        }
    }

    Ok(ExpandedWay {
        driver: way.driver.clone(),
        polarity: way.polarity,
        alignment_intent: way.alignment_intent.clone(),
        elements,
    })
}

fn expand_block(
    way_id: &str,
    block: &BlockSpec,
    out: &mut Vec<ExpandedElement>,
) -> Result<(), String> {
    let source_id = block.id.clone();

    // Block-level bypass semantics (A-9: handle bypass_cap explicitly because it parallels the
    // immediately preceding series element rather than inserting a standalone series/shunt branch).
    if let Some(mode) = block.bypassed {
        if block.block == BlockKind::BypassCap {
            let Some(prev_series) = out
                .last_mut()
                .filter(|el| matches!(el, ExpandedElement::Series { .. }))
            else {
                return Err(format!(
                    "bypass_cap '{way_id}.{}' must immediately follow a series element to parallel with",
                    block.id
                ));
            };
            match mode {
                BypassMode::Open => {
                    // Open-bypassing a parallel bypass cap disconnects only the cap (no-op).
                    return Ok(());
                }
                BypassMode::Short => {
                    // Shorting a parallel bypass cap shorts the series element it parallels.
                    let sid = match prev_series {
                        ExpandedElement::Series { source_id, .. } => source_id.clone(),
                        _ => source_id,
                    };
                    *prev_series = ExpandedElement::ShortSeries { source_id: sid };
                    return Ok(());
                }
            }
        }
        match mode {
            BypassMode::Short => {
                if is_shunt_only_block(block) {
                    return Err(format!(
                        "shunt-only block '{way_id}.{}' cannot be bypassed with mode 'short'",
                        block.id
                    ));
                }
                out.push(ExpandedElement::ShortSeries { source_id });
                return Ok(());
            }
            BypassMode::Open => {
                if !is_shunt_only_block(block) {
                    out.push(ExpandedElement::OpenSeries { source_id });
                }
                // For shunt-only blocks (shunt_resistor, zobel, series_shunt notch, impedance_comp),
                // open bypass cleanly disconnects the shunt branch (no-op in canonical ladder).
                return Ok(());
            }
        }
    }

    let get_part = |name: &str, expected: QuantityKind| -> Result<ResolvedImp, String> {
        let expr = block.parts.get(name).ok_or_else(|| {
            format!(
                "block '{way_id}.{}' missing required part '{name}'",
                block.id
            )
        })?;
        resolve_impedance_expr(
            expr,
            &format!("{way_id}.{}.{name}", block.id),
            Some(expected),
        )
    };

    match block.block {
        BlockKind::Lowpass | BlockKind::Highpass => {
            let order = block
                .order
                .ok_or_else(|| format!("block '{way_id}.{}' missing filter order", block.id))?
                as usize;
            if !(1..=4).contains(&order) {
                return Err(format!(
                    "block '{way_id}.{}' order {order} out of range 1..=4",
                    block.id
                ));
            }
            let tokens: Vec<char> = if let Some(topo) = &block.topology {
                let raw: Vec<&str> = topo.split_whitespace().collect();
                if raw.len() != order {
                    return Err(format!(
                        "block '{way_id}.{}' topology '{topo}' length {} != order {order}",
                        block.id,
                        raw.len()
                    ));
                }
                let mut v = Vec::with_capacity(order);
                for tok in raw {
                    match tok {
                        "L" => v.push('L'),
                        "C" => v.push('C'),
                        other => {
                            return Err(format!(
                                "block '{way_id}.{}' invalid topology token '{other}'",
                                block.id
                            ));
                        }
                    }
                }
                for pair in v.windows(2) {
                    if pair[0] == pair[1] {
                        return Err(format!(
                            "block '{way_id}.{}' topology '{topo}' must alternate 'L' and 'C' elements (A-2)",
                            block.id
                        ));
                    }
                }
                v
            } else {
                (0..order)
                    .map(|i| match (block.block, i % 2) {
                        (BlockKind::Lowpass, 0) | (BlockKind::Highpass, 1) => 'L',
                        _ => 'C',
                    })
                    .collect()
            };

            let mut l_cnt = 0usize;
            let mut c_cnt = 0usize;
            for ch in tokens {
                let (name, kind) = if ch == 'L' {
                    l_cnt += 1;
                    (format!("L{l_cnt}"), QuantityKind::Inductance)
                } else {
                    c_cnt += 1;
                    (format!("C{c_cnt}"), QuantityKind::Capacitance)
                };
                let imp = get_part(&name, kind)?;
                // Map series vs shunt strictly by element type + filter kind (A-2):
                // Lowpass: L is series, C is shunt (supports T "L C L" AND Pi "C L C").
                // Highpass: C is series, L is shunt (supports T "C L C" AND Pi "L C L").
                let is_series = (block.block == BlockKind::Lowpass && ch == 'L')
                    || (block.block == BlockKind::Highpass && ch == 'C');
                if is_series {
                    push_series_resolved(out, source_id.clone(), imp);
                } else {
                    push_shunt_resolved(out, source_id.clone(), imp)?;
                }
            }
        }
        BlockKind::SeriesResistor => {
            let imp = get_part("R", QuantityKind::Resistance)?;
            push_series_resolved(out, source_id, imp);
        }
        BlockKind::ShuntResistor => {
            let imp = get_part("R", QuantityKind::Resistance)?;
            push_shunt_resolved(out, source_id, imp)?;
        }
        BlockKind::Lpad => {
            let ser = get_part("series", QuantityKind::Resistance)?;
            let sh = get_part("shunt", QuantityKind::Resistance)?;
            push_series_resolved(out, source_id.clone(), ser);
            push_shunt_resolved(out, source_id, sh)?;
        }
        BlockKind::Notch => {
            let r = get_part("R", QuantityKind::Resistance)?;
            let l = get_part("L", QuantityKind::Inductance)?;
            let c = get_part("C", QuantityKind::Capacitance)?;
            match block.kind.as_deref() {
                Some("series_shunt") => {
                    let combined = combine_series_resolved(vec![r, l, c]);
                    push_shunt_resolved(out, source_id, combined)?;
                }
                Some("parallel_series") => {
                    let combined = combine_parallel_resolved(vec![r, l, c]);
                    push_series_resolved(out, source_id, combined);
                }
                other => {
                    return Err(format!(
                        "notch block '{way_id}.{}' invalid kind '{other:?}'",
                        block.id
                    ));
                }
            }
        }
        BlockKind::Zobel => {
            let r = get_part("R", QuantityKind::Resistance)?;
            let c = get_part("C", QuantityKind::Capacitance)?;
            let primary = combine_series_resolved(vec![r, c]);
            let combined = if block.parts.contains_key("R2") || block.parts.contains_key("L2") {
                let r2 = get_part("R2", QuantityKind::Resistance)?;
                let l2 = get_part("L2", QuantityKind::Inductance)?;
                let sec = combine_series_resolved(vec![r2, l2]);
                combine_parallel_resolved(vec![primary, sec])
            } else {
                primary
            };
            push_shunt_resolved(out, source_id, combined)?;
        }
        BlockKind::ImpedanceComp => {
            let r = get_part("R", QuantityKind::Resistance)?;
            let c = get_part("C", QuantityKind::Capacitance)?;
            let items = match block.target.as_deref() {
                Some("fs") => {
                    let l = get_part("L", QuantityKind::Inductance)?;
                    vec![r, l, c]
                }
                Some("le") => vec![r, c],
                other => {
                    return Err(format!(
                        "impedance_comp block '{way_id}.{}' invalid target '{other:?}'",
                        block.id
                    ));
                }
            };
            let combined = combine_series_resolved(items);
            push_shunt_resolved(out, source_id, combined)?;
        }
        BlockKind::Bsc => {
            let l = get_part("L", QuantityKind::Inductance)?;
            let r = get_part("R", QuantityKind::Resistance)?;
            let combined = combine_parallel_resolved(vec![l, r]);
            push_series_resolved(out, source_id, combined);
        }
        BlockKind::Contour => {
            let r = get_part("R", QuantityKind::Resistance)?;
            let second = match block.kind.as_deref() {
                Some("series_rc") => get_part("C", QuantityKind::Capacitance)?,
                Some("series_rl") => get_part("L", QuantityKind::Inductance)?,
                other => {
                    return Err(format!(
                        "contour block '{way_id}.{}' invalid kind '{other:?}'",
                        block.id
                    ));
                }
            };
            let combined = combine_parallel_resolved(vec![r, second]);
            push_series_resolved(out, source_id, combined);
        }
        BlockKind::BypassCap => {
            let cap = get_part("C", QuantityKind::Capacitance)?;
            // A-9: BypassCap must parallel the IMMEDIATELY preceding series element (not skip
            // across intervening shunt/netlist elements).
            let Some(prev_series) = out
                .last_mut()
                .filter(|el| matches!(el, ExpandedElement::Series { .. }))
            else {
                return Err(format!(
                    "bypass_cap '{way_id}.{}' must immediately follow a series element to parallel with",
                    block.id
                ));
            };
            match cap {
                ResolvedImp::Open => {
                    // Open-bypassed bypass cap has no electrical effect (A-9).
                }
                ResolvedImp::Short => {
                    // Shorting a bypass cap shorts the series element it parallels (A-9).
                    let sid = match prev_series {
                        ExpandedElement::Series { source_id, .. } => source_id.clone(),
                        _ => source_id,
                    };
                    *prev_series = ExpandedElement::ShortSeries { source_id: sid };
                }
                ResolvedImp::Finite(cap_imp) => {
                    if let ExpandedElement::Series { impedance, .. } = prev_series {
                        match impedance {
                            ExpandedImpedance::Parallel { items } => items.push(cap_imp),
                            other => {
                                let existing = (*other).clone();
                                *other = ExpandedImpedance::Parallel {
                                    items: vec![existing, cap_imp],
                                };
                            }
                        }
                    }
                }
            }
        }
        BlockKind::Jumper => match block.mode {
            Some(JumperMode::Short) => out.push(ExpandedElement::ShortSeries { source_id }),
            Some(JumperMode::Open) => out.push(ExpandedElement::OpenSeries { source_id }),
            None => {
                return Err(format!("jumper block '{way_id}.{}' missing mode", block.id));
            }
        },
    }

    Ok(())
}

fn is_shunt_only_block(block: &BlockSpec) -> bool {
    matches!(
        block.block,
        BlockKind::ShuntResistor | BlockKind::Zobel | BlockKind::ImpedanceComp
    ) || (block.block == BlockKind::Notch && block.kind.as_deref() == Some("series_shunt"))
}

enum ResolvedImp {
    Finite(ExpandedImpedance),
    Short,
    Open,
}

fn push_series_resolved(out: &mut Vec<ExpandedElement>, source_id: String, resolved: ResolvedImp) {
    match resolved {
        ResolvedImp::Short => out.push(ExpandedElement::ShortSeries { source_id }),
        ResolvedImp::Open => out.push(ExpandedElement::OpenSeries { source_id }),
        ResolvedImp::Finite(impedance) => out.push(ExpandedElement::Series {
            source_id,
            impedance,
        }),
    }
}

fn push_shunt_resolved(
    out: &mut Vec<ExpandedElement>,
    source_id: String,
    resolved: ResolvedImp,
) -> Result<(), String> {
    match resolved {
        ResolvedImp::Open => Ok(()),
        ResolvedImp::Short => Err(format!(
            "shunt element '{source_id}' cannot be shorted directly to ground (part-level or composite short bypass)"
        )),
        ResolvedImp::Finite(impedance) => {
            out.push(ExpandedElement::Shunt {
                source_id,
                impedance,
            });
            Ok(())
        }
    }
}

fn combine_series_resolved(children: Vec<ResolvedImp>) -> ResolvedImp {
    let mut finite = Vec::with_capacity(children.len());
    for c in children {
        match c {
            ResolvedImp::Open => return ResolvedImp::Open,
            ResolvedImp::Short => {}
            ResolvedImp::Finite(imp) => finite.push(imp),
        }
    }
    match finite.len() {
        0 => ResolvedImp::Short,
        1 => ResolvedImp::Finite(finite.into_iter().next().unwrap()),
        _ => ResolvedImp::Finite(ExpandedImpedance::Series { items: finite }),
    }
}

fn combine_parallel_resolved(children: Vec<ResolvedImp>) -> ResolvedImp {
    let mut finite = Vec::with_capacity(children.len());
    for c in children {
        match c {
            ResolvedImp::Short => return ResolvedImp::Short,
            ResolvedImp::Open => {}
            ResolvedImp::Finite(imp) => finite.push(imp),
        }
    }
    match finite.len() {
        0 => ResolvedImp::Open,
        1 => ResolvedImp::Finite(finite.into_iter().next().unwrap()),
        _ => ResolvedImp::Finite(ExpandedImpedance::Parallel { items: finite }),
    }
}

/// Recursively expand and collapse part-level `bypassed` flags across leaf, series, and parallel
/// composite expressions (A-3).
fn resolve_impedance_expr(
    expr: &ImpedanceExpr,
    path: &str,
    expected_kind: Option<QuantityKind>,
) -> Result<ResolvedImp, String> {
    match expr {
        ImpedanceExpr::Part(spec) => {
            let ep = expand_part(spec, path, expected_kind)?;
            match ep.bypassed {
                Some(BypassMode::Short) => Ok(ResolvedImp::Short),
                Some(BypassMode::Open) => Ok(ResolvedImp::Open),
                None => Ok(ResolvedImp::Finite(ExpandedImpedance::Leaf(ep))),
            }
        }
        ImpedanceExpr::Series(s) => {
            let mut children = Vec::with_capacity(s.series.len());
            for (i, child) in s.series.iter().enumerate() {
                children.push(resolve_impedance_expr(
                    child,
                    &format!("{path}.series[{i}]"),
                    None,
                )?);
            }
            Ok(combine_series_resolved(children))
        }
        ImpedanceExpr::Parallel(p) => {
            let mut children = Vec::with_capacity(p.parallel.len());
            for (i, child) in p.parallel.iter().enumerate() {
                children.push(resolve_impedance_expr(
                    child,
                    &format!("{path}.parallel[{i}]"),
                    None,
                )?);
            }
            Ok(combine_parallel_resolved(children))
        }
    }
}

fn expand_part(
    spec: &PartSpec,
    path: &str,
    expected_kind: Option<QuantityKind>,
) -> Result<ExpandedPart, String> {
    if spec.primary_count() != 1 {
        return Err(format!(
            "part '{path}' must specify exactly one of R, L, or C"
        ));
    }
    let (quantity, field) = if let Some(f) = &spec.r {
        (QuantityKind::Resistance, f)
    } else if let Some(f) = &spec.l {
        (QuantityKind::Inductance, f)
    } else {
        (QuantityKind::Capacitance, spec.c.as_ref().unwrap())
    };
    if let Some(exp) = expected_kind
        && exp != quantity
    {
        return Err(format!(
            "part '{path}': expected {}, got {}",
            exp.label(),
            quantity.label()
        ));
    }
    let nominal = field
        .parse(quantity)
        .map_err(|e| format!("part '{path}': {e}"))?;
    let measured = match &spec.measured {
        Some(m) => Some(
            m.parse(quantity)
                .map_err(|e| format!("part '{path}.measured': {e}"))?,
        ),
        None => None,
    };
    let dcr_ohm = match &spec.dcr {
        Some(d) => Some(
            d.parse(QuantityKind::Resistance)
                .map_err(|e| format!("part '{path}.dcr': {e}"))?,
        ),
        None => None,
    };
    let esr_ohm = match &spec.esr {
        Some(e) => Some(
            e.parse(QuantityKind::Resistance)
                .map_err(|err| format!("part '{path}.esr': {err}"))?,
        ),
        None => None,
    };

    Ok(ExpandedPart {
        path: path.to_string(),
        quantity,
        nominal,
        effective: measured.unwrap_or(nominal),
        canonical_nominal: canonical_string(quantity, nominal),
        has_measured: measured.is_some(),
        dcr_ohm,
        esr_ohm,
        rated_power_w: spec.power_w,
        part_identity: spec.part.clone(),
        inventory_id: spec.inventory_id.clone(),
        bypassed: spec.bypassed,
    })
}
