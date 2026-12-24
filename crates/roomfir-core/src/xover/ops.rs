// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Structured state change operations (`apply_ops`) and structural diff (`diff_states`) (§5.2–5.3).

use serde::{Deserialize, Serialize};

use crate::xover::blocks::expand_state;
use crate::xover::schema::{
    BlockSpec, BypassMode, ChangeOp, ImpedanceExpr, JumperMode, NetworkItem, PartSpec,
    ResistorRole, WaySpec, XoState,
};
use crate::xover::units::{QuantityKind, UnitField};

/// Result of computing a structural diff between two states.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateDiff {
    pub ops: Vec<ChangeOp>,
    pub summary: String,
}

/// Apply a sequence of [`ChangeOp`]s to a parent state, returning a new state clone.
pub fn apply_ops(parent: &XoState, ops: &[ChangeOp]) -> Result<XoState, String> {
    let mut next = parent.clone();
    for (idx, op) in ops.iter().enumerate() {
        apply_op(&mut next, op).map_err(|e| format!("op[{idx}]: {e}"))?;
    }
    Ok(next)
}

/// Apply one [`ChangeOp`] in-place on an [`XoState`].
pub fn apply_op(state: &mut XoState, op: &ChangeOp) -> Result<(), String> {
    match op {
        ChangeOp::SetValue { target, from, to } => {
            apply_set_value(state, target, from.as_ref(), to)
        }
        ChangeOp::ReplacePart { target, part } => apply_replace_part(state, target, part),
        ChangeOp::SetPolarity { way, to } => {
            let w = state
                .ways
                .get_mut(way)
                .ok_or_else(|| format!("unknown way '{way}'"))?;
            w.polarity = *to;
            Ok(())
        }
        ChangeOp::AddBlock { way, after, block } => {
            let w = state
                .ways
                .get_mut(way)
                .ok_or_else(|| format!("unknown way '{way}'"))?;
            // Reject duplicate block/netlist/element ID in the same way (A-27).
            if let Some(new_id) = network_item_id(block)
                && find_network_item_index(&w.network, &new_id).is_some()
            {
                return Err(format!(
                    "duplicate block id '{new_id}' already exists in way '{way}'"
                ));
            }
            let pos = resolve_insert_index(&w.network, after)?;
            w.network.insert(pos, block.clone());
            Ok(())
        }
        ChangeOp::RemoveBlock { way, block_id } => {
            let w = state
                .ways
                .get_mut(way)
                .ok_or_else(|| format!("unknown way '{way}'"))?;
            let idx = find_network_item_index(&w.network, block_id)
                .ok_or_else(|| format!("block '{block_id}' not found in way '{way}'"))?;
            w.network.remove(idx);
            Ok(())
        }
        ChangeOp::ReplaceBlock {
            way,
            block_id,
            block,
        } => {
            let w = state
                .ways
                .get_mut(way)
                .ok_or_else(|| format!("unknown way '{way}'"))?;
            let idx = find_network_item_index(&w.network, block_id)
                .ok_or_else(|| format!("block '{block_id}' not found in way '{way}'"))?;
            if let Some(new_id) = network_item_id(block)
                && new_id != *block_id
                && find_network_item_index(&w.network, &new_id).is_some()
            {
                return Err(format!(
                    "replacement block id '{new_id}' already exists in way '{way}'"
                ));
            }
            w.network[idx] = block.clone();
            Ok(())
        }
        ChangeOp::Bypass { target, mode } => apply_bypass(state, target, Some(*mode)),
        ChangeOp::Unbypass { target } => apply_bypass(state, target, None),
        ChangeOp::SetParam { target, key, to } => apply_set_param(state, target, key, to),
        ChangeOp::MoveBlock {
            way,
            block_id,
            after,
        } => {
            let w = state
                .ways
                .get_mut(way)
                .ok_or_else(|| format!("unknown way '{way}'"))?;
            let idx = find_network_item_index(&w.network, block_id)
                .ok_or_else(|| format!("block '{block_id}' not found in way '{way}'"))?;
            let item = w.network.remove(idx);
            let pos = resolve_insert_index(&w.network, after)?;
            w.network.insert(pos, item);
            Ok(())
        }
        ChangeOp::SetIntent {
            target,
            alignment_intent,
        } => {
            let segs: Vec<&str> = target.split('.').collect();
            match segs.as_slice() {
                [way_id] => {
                    let w = state
                        .ways
                        .get_mut(*way_id)
                        .ok_or_else(|| format!("unknown way '{way_id}'"))?;
                    w.alignment_intent = alignment_intent.clone();
                    Ok(())
                }
                [way_id, block_id] => {
                    let w = state
                        .ways
                        .get_mut(*way_id)
                        .ok_or_else(|| format!("unknown way '{way_id}'"))?;
                    let idx = find_network_item_index(&w.network, block_id)
                        .ok_or_else(|| format!("block '{block_id}' not found in way '{way_id}'"))?;
                    match &mut w.network[idx] {
                        NetworkItem::Block(b) => {
                            b.alignment_intent = alignment_intent.clone();
                            Ok(())
                        }
                        _ => Err(format!(
                            "target '{target}' is not a block and has no alignment_intent"
                        )),
                    }
                }
                _ => Err(format!(
                    "invalid set_intent target '{target}'; expected '<way>' or '<way>.<block_id>'"
                )),
            }
        }
        ChangeOp::AddWay { way, spec } => {
            if state.ways.contains_key(way) {
                return Err(format!("way '{way}' already exists in state"));
            }
            state.ways.insert(way.clone(), spec.clone());
            Ok(())
        }
        ChangeOp::RemoveWay { way } => {
            if state.ways.remove(way).is_none() {
                return Err(format!("unknown way '{way}'"));
            }
            Ok(())
        }
        ChangeOp::SetDriver { way, driver } => {
            let w = state
                .ways
                .get_mut(way)
                .ok_or_else(|| format!("unknown way '{way}'"))?;
            w.driver = driver.clone();
            Ok(())
        }
    }
}

/// Verify the §5.3 consistency contract: applying `ops` to `parent` yields the same
/// expanded network (ignoring metadata) as `child`.
pub fn check_ops_consistency(
    parent: &XoState,
    child: &XoState,
    ops: &[ChangeOp],
) -> Result<(), String> {
    let applied = apply_ops(parent, ops)?;
    let exp_applied = expand_state(&applied)?;
    let exp_child = expand_state(child)?;
    if exp_applied != exp_child {
        return Err(
            "change.ops applied to parent do not reproduce this state's expanded network (§5.3)"
                .to_string(),
        );
    }
    Ok(())
}

/// Compute a minimal, deterministic structural diff from `parent` to `child` such that
/// `apply_ops(parent, &diff.ops)` reproduces `child`'s circuit (ways, drivers, polarity, intent,
/// blocks, raw elements, parts) (A-5, A-6, A-7, A-15).
pub fn diff_states(parent: &XoState, child: &XoState) -> StateDiff {
    let mut ops = Vec::new();
    let mut summary_parts = Vec::new();

    // 1. Removed ways (A-6)
    for way_id in parent.ways.keys() {
        if !child.ways.contains_key(way_id) {
            ops.push(ChangeOp::RemoveWay {
                way: way_id.clone(),
            });
            summary_parts.push(format!("removed way {way_id}"));
        }
    }

    // 2. Added or modified ways (A-6, A-7)
    for (way_id, child_way) in &child.ways {
        let Some(parent_way) = parent.ways.get(way_id) else {
            ops.push(ChangeOp::AddWay {
                way: way_id.clone(),
                spec: child_way.clone(),
            });
            summary_parts.push(format!("added way {way_id}"));
            continue;
        };

        // If either way contains anonymous raw elements and networks differ, replace the way
        // cleanly via RemoveWay + AddWay so stale anonymous items never leak (A-5).
        let has_anon = parent_way
            .network
            .iter()
            .chain(child_way.network.iter())
            .any(|item| network_item_id(item).is_none());
        if has_anon && parent_way.network != child_way.network {
            ops.push(ChangeOp::RemoveWay {
                way: way_id.clone(),
            });
            ops.push(ChangeOp::AddWay {
                way: way_id.clone(),
                spec: child_way.clone(),
            });
            summary_parts.push(format!("replaced way {way_id} network (raw elements)"));
            continue;
        }

        if parent_way.driver != child_way.driver {
            ops.push(ChangeOp::SetDriver {
                way: way_id.clone(),
                driver: child_way.driver.clone(),
            });
            summary_parts.push(format!(
                "{way_id} driver {} -> {}",
                parent_way.driver, child_way.driver
            ));
        }

        if parent_way.polarity != child_way.polarity {
            ops.push(ChangeOp::SetPolarity {
                way: way_id.clone(),
                to: child_way.polarity,
            });
            summary_parts.push(format!(
                "{way_id} polarity {:?} -> {:?}",
                parent_way.polarity, child_way.polarity
            ));
        }

        if parent_way.alignment_intent != child_way.alignment_intent {
            ops.push(ChangeOp::SetIntent {
                target: way_id.clone(),
                alignment_intent: child_way.alignment_intent.clone(),
            });
            summary_parts.push(format!("{way_id} alignment_intent updated"));
        }

        diff_way_network(way_id, parent_way, child_way, &mut ops, &mut summary_parts);
    }

    let summary = if summary_parts.is_empty() {
        "no circuit changes".to_string()
    } else {
        summary_parts.join("; ")
    };

    StateDiff { ops, summary }
}

fn diff_way_network(
    way_id: &str,
    parent_way: &WaySpec,
    child_way: &WaySpec,
    ops: &mut Vec<ChangeOp>,
    summary: &mut Vec<String>,
) {
    // Work on a simulated mutable copy of parent_way's network so emitted ops are guaranteed
    // to replay sequentially in exact order!
    let mut sim_net = parent_way.network.clone();

    let child_ids: Vec<Option<String>> = child_way.network.iter().map(network_item_id).collect();
    let child_id_set: Vec<String> = child_ids.iter().filter_map(|o| o.clone()).collect();

    // 1. Remove blocks present in parent but absent in child (or unmatched anonymous items)
    let mut i = 0usize;
    while i < sim_net.len() {
        let pid = network_item_id(&sim_net[i]);
        let keep = match &pid {
            Some(id) => child_id_set.iter().any(|cid| cid == id),
            None => false,
        };
        if !keep {
            if let Some(id) = pid {
                ops.push(ChangeOp::RemoveBlock {
                    way: way_id.to_string(),
                    block_id: id.clone(),
                });
                summary.push(format!("removed {way_id}.{id}"));
                sim_net.remove(i);
                continue;
            }
        }
        i += 1;
    }

    // 2. Align ordering & add missing items in child's exact order
    for (target_idx, child_item) in child_way.network.iter().enumerate() {
        let after = if target_idx == 0 {
            "start".to_string()
        } else {
            network_item_id(&child_way.network[target_idx - 1]).unwrap_or_else(|| "end".to_string())
        };

        let Some(cid) = network_item_id(child_item) else {
            // Anonymous raw item: compare structurally; if differs, append via add_block
            if sim_net.get(target_idx) != Some(child_item) {
                ops.push(ChangeOp::AddBlock {
                    way: way_id.to_string(),
                    after: after.clone(),
                    block: child_item.clone(),
                });
                summary.push(format!("added raw element in {way_id}"));
                let pos = resolve_insert_index(&sim_net, &after).unwrap_or(sim_net.len());
                sim_net.insert(pos, child_item.clone());
            }
            continue;
        };

        match find_network_item_index(&sim_net, &cid) {
            None => {
                ops.push(ChangeOp::AddBlock {
                    way: way_id.to_string(),
                    after: after.clone(),
                    block: child_item.clone(),
                });
                summary.push(format!("added {way_id}.{cid}"));
                let pos = resolve_insert_index(&sim_net, &after).unwrap_or(sim_net.len());
                sim_net.insert(pos, child_item.clone());
            }
            Some(cur_idx) => {
                if cur_idx != target_idx {
                    ops.push(ChangeOp::MoveBlock {
                        way: way_id.to_string(),
                        block_id: cid.clone(),
                        after: after.clone(),
                    });
                    summary.push(format!("moved {way_id}.{cid} after {after}"));
                    let moved = sim_net.remove(cur_idx);
                    let pos = resolve_insert_index(&sim_net, &after).unwrap_or(sim_net.len());
                    sim_net.insert(pos, moved);
                }

                let sim_idx = find_network_item_index(&sim_net, &cid).unwrap();
                diff_same_id_item(
                    way_id,
                    &cid,
                    &mut sim_net[sim_idx],
                    child_item,
                    &after,
                    ops,
                    summary,
                );
            }
        }
    }
}

fn diff_same_id_item(
    way_id: &str,
    id: &str,
    sim_item: &mut NetworkItem,
    child_item: &NetworkItem,
    after: &str,
    ops: &mut Vec<ChangeOp>,
    summary: &mut Vec<String>,
) {
    if sim_item == child_item {
        return;
    }

    match (sim_item, child_item) {
        (NetworkItem::Block(pb), NetworkItem::Block(cb)) if pb.block == cb.block => {
            let block_target = format!("{way_id}.{id}");

            // G3-5 / A-15: Check part key sets FIRST (e.g. filter order changed 1->2 adding C1).
            // Emitting SetParam before ReplaceBlock created a phantom multi-change state!
            let p_keys: Vec<&String> = pb.parts.keys().collect();
            let c_keys: Vec<&String> = cb.parts.keys().collect();
            if p_keys != c_keys {
                ops.push(ChangeOp::ReplaceBlock {
                    way: way_id.to_string(),
                    block_id: id.to_string(),
                    block: NetworkItem::Block(cb.clone()),
                });
                let detail = if pb.order != cb.order {
                    format!(
                        "replaced {block_target} (order {:?} -> {:?})",
                        pb.order, cb.order
                    )
                } else {
                    format!("replaced {block_target}")
                };
                summary.push(detail);
                *pb = cb.clone();
                return;
            }

            // Parameter diffs
            diff_block_params(&block_target, pb, cb, ops, summary);

            // Bypass diff
            if pb.bypassed != cb.bypassed {
                match cb.bypassed {
                    Some(mode) => {
                        ops.push(ChangeOp::Bypass {
                            target: block_target.clone(),
                            mode,
                        });
                        summary.push(format!("bypassed {block_target} ({mode:?})"));
                    }
                    None => {
                        ops.push(ChangeOp::Unbypass {
                            target: block_target.clone(),
                        });
                        summary.push(format!("unbypassed {block_target}"));
                    }
                }
                pb.bypassed = cb.bypassed;
            }

            // Alignment intent diff
            if pb.alignment_intent != cb.alignment_intent {
                ops.push(ChangeOp::SetIntent {
                    target: block_target.clone(),
                    alignment_intent: cb.alignment_intent.clone(),
                });
                summary.push(format!("updated {block_target} intent"));
                pb.alignment_intent = cb.alignment_intent.clone();
            }

            // Per-part diffs
            for (part_name, c_expr) in &cb.parts {
                let p_expr = pb.parts.get_mut(part_name).unwrap();
                if p_expr == c_expr {
                    continue;
                }
                let part_target = format!("{block_target}.{part_name}");
                match (p_expr, c_expr) {
                    (ImpedanceExpr::Part(pp), ImpedanceExpr::Part(cp)) => {
                        diff_part_spec(&part_target, pp, cp, ops, summary);
                        *pp = cp.clone();
                    }
                    _ => {
                        // Composite structure changed: single ReplaceBlock op (A-15)
                        ops.push(ChangeOp::ReplaceBlock {
                            way: way_id.to_string(),
                            block_id: id.to_string(),
                            block: NetworkItem::Block(cb.clone()),
                        });
                        summary.push(format!("updated composite in {block_target}"));
                        *pb = cb.clone();
                        return;
                    }
                }
            }
        }
        (item_slot, new_item) => {
            // Different block kind or netlist/raw item changed: single ReplaceBlock op (A-15)
            let _ = after;
            ops.push(ChangeOp::ReplaceBlock {
                way: way_id.to_string(),
                block_id: id.to_string(),
                block: new_item.clone(),
            });
            summary.push(format!("replaced {way_id}.{id}"));
            *item_slot = new_item.clone();
        }
    }
}

fn diff_block_params(
    target: &str,
    pb: &mut BlockSpec,
    cb: &BlockSpec,
    ops: &mut Vec<ChangeOp>,
    summary: &mut Vec<String>,
) {
    macro_rules! check_param {
        ($field:ident, $key:expr) => {
            if pb.$field != cb.$field {
                let val = serde_yaml::to_value(&cb.$field).unwrap_or(serde_yaml::Value::Null);
                ops.push(ChangeOp::SetParam {
                    target: target.to_string(),
                    key: $key.to_string(),
                    to: val,
                });
                summary.push(format!("set {target}.{}", $key));
                pb.$field = cb.$field.clone();
            }
        };
    }

    check_param!(order, "order");
    check_param!(topology, "topology");
    check_param!(role, "role");
    check_param!(kind, "kind");
    check_param!(target, "target");
    check_param!(target_hz, "target_hz");
    check_param!(target_db, "target_db");
    check_param!(mode, "mode");
    check_param!(intent, "intent");
}

fn diff_part_spec(
    target: &str,
    pp: &PartSpec,
    cp: &PartSpec,
    ops: &mut Vec<ChangeOp>,
    summary: &mut Vec<String>,
) {
    // Check if primary value changed AND SetValue reproduces `cp` exactly (remembering that
    // primary SetValue clears stale `measured`, `inventory_id`, and `part`, A-1).
    let mut pp_after_clear = pp.clone();
    let mut cp_without_primary = cp.clone();
    pp_after_clear.r = None;
    pp_after_clear.l = None;
    pp_after_clear.c = None;
    pp_after_clear.measured = None;
    pp_after_clear.inventory_id = None;
    pp_after_clear.part = None;
    cp_without_primary.r = None;
    cp_without_primary.l = None;
    cp_without_primary.c = None;

    if pp_after_clear == cp_without_primary {
        let p_val = pp.r.as_ref().or(pp.l.as_ref()).or(pp.c.as_ref());
        let c_val = cp.r.as_ref().or(cp.l.as_ref()).or(cp.c.as_ref());
        let same_kind = pp.r.is_some() == cp.r.is_some()
            && pp.l.is_some() == cp.l.is_some()
            && pp.c.is_some() == cp.c.is_some();
        if same_kind
            && let (Some(fv), Some(tv)) = (p_val, c_val)
            && fv.as_str() != tv.as_str()
        {
            ops.push(ChangeOp::SetValue {
                target: target.to_string(),
                from: Some(fv.clone()),
                to: tv.clone(),
            });
            summary.push(format!("{target} {} -> {}", fv.as_str(), tv.as_str()));
            return;
        }
    }

    // Check if ONLY bypassed changed
    let mut pp_no_byp = pp.clone();
    let mut cp_no_byp = cp.clone();
    pp_no_byp.bypassed = None;
    cp_no_byp.bypassed = None;
    if pp_no_byp == cp_no_byp {
        match cp.bypassed {
            Some(mode) => {
                ops.push(ChangeOp::Bypass {
                    target: target.to_string(),
                    mode,
                });
                summary.push(format!("bypassed {target} ({mode:?})"));
            }
            None => {
                ops.push(ChangeOp::Unbypass {
                    target: target.to_string(),
                });
                summary.push(format!("unbypassed {target}"));
            }
        }
        return;
    }

    // Otherwise emit a clean ReplacePart op with field-by-field summary (G3-5)
    ops.push(ChangeOp::ReplacePart {
        target: target.to_string(),
        part: cp.clone(),
    });
    summary.push(format_part_diff_summary(target, pp, cp));
}

fn format_part_diff_summary(target: &str, pp: &PartSpec, cp: &PartSpec) -> String {
    let mut changes: Vec<String> = Vec::new();
    let p_val = pp.r.as_ref().or(pp.l.as_ref()).or(pp.c.as_ref());
    let c_val = cp.r.as_ref().or(cp.l.as_ref()).or(cp.c.as_ref());
    if p_val != c_val {
        changes.push(format!(
            "{} -> {}",
            p_val.map(|v| v.as_str()).unwrap_or("none"),
            c_val.map(|v| v.as_str()).unwrap_or("none")
        ));
    }
    if pp.dcr != cp.dcr {
        changes.push(format!(
            "dcr {} -> {}",
            pp.dcr.as_ref().map(|v| v.as_str()).unwrap_or("none"),
            cp.dcr.as_ref().map(|v| v.as_str()).unwrap_or("none")
        ));
    }
    if pp.esr != cp.esr {
        changes.push(format!(
            "esr {} -> {}",
            pp.esr.as_ref().map(|v| v.as_str()).unwrap_or("none"),
            cp.esr.as_ref().map(|v| v.as_str()).unwrap_or("none")
        ));
    }
    if pp.measured != cp.measured {
        changes.push(format!(
            "measured {} -> {}",
            pp.measured.as_ref().map(|v| v.as_str()).unwrap_or("none"),
            cp.measured.as_ref().map(|v| v.as_str()).unwrap_or("none")
        ));
    }
    if pp.bypassed != cp.bypassed {
        changes.push(format!("bypassed {:?} -> {:?}", pp.bypassed, cp.bypassed));
    }
    if pp.inventory_id != cp.inventory_id {
        changes.push(format!(
            "inventory_id {} -> {}",
            pp.inventory_id.as_deref().unwrap_or("none"),
            cp.inventory_id.as_deref().unwrap_or("none")
        ));
    }
    if pp.part != cp.part {
        changes.push(format!(
            "part {} -> {}",
            pp.part.as_deref().unwrap_or("none"),
            cp.part.as_deref().unwrap_or("none")
        ));
    }
    if changes.is_empty() {
        format!("updated metadata on {target}")
    } else {
        format!("{target}: {}", changes.join(", "))
    }
}

/// Returns `true` if `op` is a bench-annotation / metadata-only edit (recording DCR/ESR/LCR
/// `measured`, `inventory_id`, part label, tolerance, or alignment intent) that does NOT change
/// the physical circuit topology or primary R/L/C values (G3-5).
pub fn is_annotation_only_op(parent: Option<&XoState>, op: &ChangeOp) -> bool {
    match op {
        ChangeOp::SetIntent { .. } => true,
        ChangeOp::SetValue { target, .. } => {
            let segs: Vec<&str> = target.split('.').collect();
            matches!(
                segs.as_slice(),
                [
                    _,
                    _,
                    _,
                    "measured" | "dcr" | "esr" | "tolerance" | "voltage"
                ]
            )
        }
        ChangeOp::ReplacePart { target, part } => {
            let Some(p_state) = parent else {
                return false;
            };
            let segs: Vec<&str> = target.split('.').collect();
            let [way_id, block_id, part_name] = segs.as_slice() else {
                return false;
            };
            let Some(prev) = find_part_ref(p_state, way_id, block_id, part_name) else {
                return false;
            };
            // Primary R/L/C and bypass state unchanged => pure metadata/annotation edit (dcr,
            // esr, measured, inventory_id, tolerance, core, notes, ...).
            prev.r == part.r
                && prev.l == part.l
                && prev.c == part.c
                && prev.bypassed == part.bypassed
        }
        _ => false,
    }
}

/// Count the number of physical acoustic circuit-changing ops, excluding pure bench annotations
/// (e.g., recording measured DCR/LCR values or inventory IDs) (G3-5).
pub fn count_acoustic_ops(parent: Option<&XoState>, ops: &[ChangeOp]) -> usize {
    ops.iter()
        .filter(|op| !is_annotation_only_op(parent, op))
        .count()
}

fn find_part_ref<'a>(
    state: &'a XoState,
    way_id: &str,
    block_id: &str,
    part_name: &str,
) -> Option<&'a PartSpec> {
    let w = state.ways.get(way_id)?;
    let idx = find_network_item_index(&w.network, block_id)?;
    match &w.network[idx] {
        NetworkItem::Block(b) => match b.parts.get(part_name)? {
            ImpedanceExpr::Part(p) => Some(p),
            _ => None,
        },
        NetworkItem::Netlist(n) => n
            .netlist
            .parts
            .iter()
            .find(|p| p.id == part_name)
            .map(|p| &p.spec),
        NetworkItem::Series(s) => {
            if part_name == "series" {
                match &s.series {
                    ImpedanceExpr::Part(p) => Some(p),
                    _ => None,
                }
            } else {
                None
            }
        }
        NetworkItem::Shunt(s) => {
            if part_name == "shunt" {
                match &s.shunt {
                    ImpedanceExpr::Part(p) => Some(p),
                    _ => None,
                }
            } else {
                None
            }
        }
    }
}

fn apply_set_value(
    state: &mut XoState,
    target: &str,
    from: Option<&UnitField>,
    to: &UnitField,
) -> Result<(), String> {
    let segs: Vec<&str> = target.split('.').collect();
    let (way_id, block_id, part_name, sub_field) = match segs.as_slice() {
        [w, b, p] => (*w, *b, *p, None),
        [w, b, p, f] => (*w, *b, *p, Some(*f)),
        _ => {
            return Err(format!(
                "invalid set_value target '{target}'; expected '<way>.<block>.<part>[.<field>]'"
            ));
        }
    };

    let spec = find_part_mut(state, way_id, block_id, part_name)?;

    let (slot, expected_kind): (&mut Option<UnitField>, QuantityKind) = match sub_field {
        None => {
            if spec.r.is_some() {
                (&mut spec.r, QuantityKind::Resistance)
            } else if spec.l.is_some() {
                (&mut spec.l, QuantityKind::Inductance)
            } else if spec.c.is_some() {
                (&mut spec.c, QuantityKind::Capacitance)
            } else {
                return Err(format!("part '{target}' has no R/L/C primary value"));
            }
        }
        Some("measured") => {
            let k = if spec.r.is_some() {
                QuantityKind::Resistance
            } else if spec.l.is_some() {
                QuantityKind::Inductance
            } else {
                QuantityKind::Capacitance
            };
            (&mut spec.measured, k)
        }
        Some("dcr") => (&mut spec.dcr, QuantityKind::Resistance),
        Some("esr") => (&mut spec.esr, QuantityKind::Resistance),
        Some("tolerance") => (&mut spec.tolerance, QuantityKind::Tolerance),
        Some("voltage") => (&mut spec.voltage, QuantityKind::Voltage),
        Some(other) => {
            return Err(format!(
                "unsupported set_value sub-field '{other}' on '{target}'"
            ));
        }
    };

    // Validate new value unit early
    to.parse(expected_kind)
        .map_err(|e| format!("set_value '{target}' invalid 'to': {e}"))?;

    // Verify `from` against parent when supplied (§5.2)
    if let Some(expected_from) = from {
        let exp_val = expected_from
            .parse(expected_kind)
            .map_err(|e| format!("set_value '{target}' invalid 'from': {e}"))?;
        let cur_val = slot
            .as_ref()
            .ok_or_else(|| format!("set_value '{target}': parent has no current value"))?
            .parse(expected_kind)
            .map_err(|e| format!("set_value '{target}': parent value invalid: {e}"))?;
        let rel_err = (cur_val - exp_val).abs() / exp_val.abs().max(1e-18);
        if rel_err > 1e-6 {
            return Err(format!(
                "set_value '{target}' 'from' mismatch: expected {}, parent has {}",
                expected_from.as_str(),
                slot.as_ref().unwrap().as_str()
            ));
        }
    }

    *slot = Some(to.clone());
    // Changing a part's primary R/L/C value invalidates any prior LCR `measured`, `inventory_id`,
    // and `part` label so old part identity never shadows the new value (A-1).
    // Preserve `dcr` and `esr` so diff/apply remain strictly symmetric (A3-1) and what-if /
    // sensitivity do not evaluate coils at a 0-ohm DCR operating point (A3-2).
    if sub_field.is_none() {
        spec.measured = None;
        spec.inventory_id = None;
        spec.part = None;
    }
    Ok(())
}

fn apply_replace_part(
    state: &mut XoState,
    target: &str,
    new_part: &PartSpec,
) -> Result<(), String> {
    let segs: Vec<&str> = target.split('.').collect();
    let [way_id, block_id, part_name] = segs.as_slice() else {
        return Err(format!(
            "invalid replace_part target '{target}'; expected '<way>.<block>.<part>'"
        ));
    };
    let spec = find_part_mut(state, way_id, block_id, part_name)?;
    *spec = new_part.clone();
    Ok(())
}

fn apply_bypass(state: &mut XoState, target: &str, mode: Option<BypassMode>) -> Result<(), String> {
    let segs: Vec<&str> = target.split('.').collect();
    match segs.as_slice() {
        [way_id, block_id] => {
            let w = state
                .ways
                .get_mut(*way_id)
                .ok_or_else(|| format!("unknown way '{way_id}'"))?;
            let idx = find_network_item_index(&w.network, block_id)
                .ok_or_else(|| format!("block '{block_id}' not found in way '{way_id}'"))?;
            match &mut w.network[idx] {
                NetworkItem::Block(b) => b.bypassed = mode,
                NetworkItem::Series(s) => s.bypassed = mode,
                NetworkItem::Shunt(s) => s.bypassed = mode,
                NetworkItem::Netlist(n) => n.netlist.bypassed = mode,
            }
            Ok(())
        }
        [way_id, block_id, part_name] => {
            let spec = find_part_mut(state, way_id, block_id, part_name)?;
            spec.bypassed = mode;
            Ok(())
        }
        _ => Err(format!(
            "invalid bypass target '{target}'; expected '<way>.<block>' or '<way>.<block>.<part>'"
        )),
    }
}

fn apply_set_param(
    state: &mut XoState,
    target: &str,
    key: &str,
    to: &serde_yaml::Value,
) -> Result<(), String> {
    let segs: Vec<&str> = target.split('.').collect();
    let [way_id, block_id] = segs.as_slice() else {
        return Err(format!(
            "invalid set_param target '{target}'; expected '<way>.<block_id>'"
        ));
    };
    let w = state
        .ways
        .get_mut(*way_id)
        .ok_or_else(|| format!("unknown way '{way_id}'"))?;
    let idx = find_network_item_index(&w.network, block_id)
        .ok_or_else(|| format!("block '{block_id}' not found in way '{way_id}'"))?;
    let NetworkItem::Block(block) = &mut w.network[idx] else {
        return Err(format!("target '{target}' is not a block"));
    };

    match key {
        "order" => {
            block.order = serde_yaml::from_value(to.clone())
                .map_err(|e| format!("invalid order value: {e}"))?;
        }
        "topology" => {
            block.topology = serde_yaml::from_value(to.clone())
                .map_err(|e| format!("invalid topology value: {e}"))?;
        }
        "role" => {
            block.role = serde_yaml::from_value::<Option<ResistorRole>>(to.clone())
                .map_err(|e| format!("invalid role value: {e}"))?;
        }
        "kind" => {
            block.kind = serde_yaml::from_value(to.clone())
                .map_err(|e| format!("invalid kind value: {e}"))?;
        }
        "target" => {
            block.target = serde_yaml::from_value(to.clone())
                .map_err(|e| format!("invalid target value: {e}"))?;
        }
        "target_hz" => {
            block.target_hz = serde_yaml::from_value(to.clone())
                .map_err(|e| format!("invalid target_hz value: {e}"))?;
        }
        "target_db" => {
            block.target_db = serde_yaml::from_value(to.clone())
                .map_err(|e| format!("invalid target_db value: {e}"))?;
        }
        "mode" => {
            block.mode = serde_yaml::from_value::<Option<JumperMode>>(to.clone())
                .map_err(|e| format!("invalid mode value: {e}"))?;
        }
        "intent" => {
            block.intent = serde_yaml::from_value(to.clone())
                .map_err(|e| format!("invalid intent value: {e}"))?;
        }
        "alignment_intent" => {
            block.alignment_intent = serde_yaml::from_value(to.clone())
                .map_err(|e| format!("invalid alignment_intent value: {e}"))?;
        }
        other => {
            return Err(format!("unknown block parameter '{other}' on '{target}'"));
        }
    }
    Ok(())
}

fn find_part_mut<'a>(
    state: &'a mut XoState,
    way_id: &str,
    block_id: &str,
    part_name: &str,
) -> Result<&'a mut PartSpec, String> {
    let w = state
        .ways
        .get_mut(way_id)
        .ok_or_else(|| format!("unknown way '{way_id}'"))?;
    let idx = find_network_item_index(&w.network, block_id)
        .ok_or_else(|| format!("block/netlist '{block_id}' not found in way '{way_id}'"))?;
    match &mut w.network[idx] {
        NetworkItem::Block(b) => match b.parts.get_mut(part_name) {
            Some(ImpedanceExpr::Part(spec)) => Ok(spec),
            Some(_) => Err(format!(
                "part '{way_id}.{block_id}.{part_name}' is a composite impedance, not a leaf part"
            )),
            None => Err(format!(
                "part '{part_name}' not found in block '{way_id}.{block_id}'"
            )),
        },
        NetworkItem::Netlist(n) => n
            .netlist
            .parts
            .iter_mut()
            .find(|p| p.id == part_name)
            .map(|p| &mut p.spec)
            .ok_or_else(|| {
                format!("part '{part_name}' not found in netlist '{way_id}.{block_id}'")
            }),
        _ => Err(format!(
            "element '{way_id}.{block_id}' does not contain named part '{part_name}'"
        )),
    }
}

fn network_item_id(item: &NetworkItem) -> Option<String> {
    match item {
        NetworkItem::Block(b) => Some(b.id.clone()),
        NetworkItem::Netlist(n) => Some(n.netlist.id.clone()),
        NetworkItem::Series(s) => s.id.clone(),
        NetworkItem::Shunt(s) => s.id.clone(),
    }
}

fn find_network_item_index(network: &[NetworkItem], id: &str) -> Option<usize> {
    network
        .iter()
        .position(|item| network_item_id(item).as_deref() == Some(id))
}

fn resolve_insert_index(network: &[NetworkItem], after: &str) -> Result<usize, String> {
    if after == "start" {
        Ok(0)
    } else if after == "end" {
        Ok(network.len())
    } else {
        let idx = find_network_item_index(network, after)
            .ok_or_else(|| format!("insert anchor block '{after}' not found"))?;
        Ok(idx + 1)
    }
}
