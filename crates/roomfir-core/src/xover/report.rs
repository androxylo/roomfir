// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Human-readable Markdown + vector SVG report generator for crossover projects (`xo_report`, Step X11).
//!
//! Emits a self-contained, forum-ready (e.g. diyAudio) build-thread report with:
//! - Current best schematic & circuit description + ASCII ladders pinned at the top (champion if promoted, else active)
//! - Project & driver overview (drivers, crossover targets, measurement rig & positions)
//! - Vector SVG charts (`<slug>_summed_and_null.svg`, `<slug>_naked_drivers.svg`,
//!   `<slug>_progression.svg`, `<slug>_electrical_transfer.svg`, `<slug>_impedance.svg`)
//! - Step-by-step build & design progression (rationale, hypothesis, ops, measurements, notes, photos, verdicts)
//! - Bench notes & listening impressions
//! - State tree table, persistent problems ledger, comparison/verdict history, and chronological project journal

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::xover::describe::describe_state;
use crate::xover::digest::{load_curves, load_digest};
use crate::xover::ingest::list_measurements;
use crate::xover::null_test::meas_id_num;
use crate::xover::plan::project_status;
use crate::xover::problems::load_problems_ledger;
use crate::xover::provenance::{AttachmentRecord, AttachmentsIndex, NoteEntry};
use crate::xover::schema::{MeasurementKind, Side, XoCaptureMeta, XoComparison};
use crate::xover::simulate::simulate_state;
use crate::xover::store::{XoProjectStore, atomic_write_str};

/// Result returned by [`generate_xo_report`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct XoReportOutput {
    pub markdown_path: String,
    pub chart_paths: Vec<String>,
    pub state_id: String,
    pub side: Side,
    pub summary: String,
}

/// Generate a complete Markdown report and vector SVG charts for `store`.
/// Writes `<out_dir>/<slug>_report.md` and `<out_dir>/charts/*.svg` (defaults to `<project>/reports`).
pub fn generate_xo_report(
    store: &XoProjectStore,
    side_override: Option<Side>,
    state_override: Option<&str>,
    out_dir_override: Option<&Path>,
) -> Result<XoReportOutput, String> {
    let project = store.load_project()?;
    // D-21: derive side from explicit state_override or fallback active_state when side_override is None,
    // and reject conflicting (side_override, state_override) pairs.
    let (side, state_id) = match (side_override, state_override) {
        (Some(s), Some(sid)) => {
            let st = store.load_state(sid)?;
            if let Some(st_side) = st.side
                && st_side != s
            {
                return Err(format!(
                    "report side conflict: state '{sid}' belongs to side '{}', not '{}'",
                    st_side.as_str(),
                    s.as_str()
                ));
            }
            (s, sid.to_string())
        }
        (None, Some(sid)) => {
            let st = store.load_state(sid)?;
            (st.side.unwrap_or(Side::Left), sid.to_string())
        }
        (Some(s), None) => {
            let sid = project
                .active_state
                .get(&s)
                .cloned()
                .flatten()
                .ok_or_else(|| format!("no active state found for side '{}'", s.as_str()))?;
            (s, sid)
        }
        (None, None) => {
            // Prefer a side that already has a promoted champion (Left first if both have champions),
            // falling back to Left active_state then any active_state.
            if let Some(cid) = project.champion_state.get(&Side::Left).cloned().flatten() {
                let sid = project
                    .active_state
                    .get(&Side::Left)
                    .cloned()
                    .flatten()
                    .unwrap_or(cid);
                (Side::Left, sid)
            } else if let Some((&s, Some(cid))) =
                project.champion_state.iter().find(|(_, v)| v.is_some())
            {
                let sid = project
                    .active_state
                    .get(&s)
                    .cloned()
                    .flatten()
                    .unwrap_or_else(|| cid.clone());
                (s, sid)
            } else if let Some(sid) = project.active_state.get(&Side::Left).cloned().flatten() {
                (Side::Left, sid)
            } else if let Some((&s, Some(sid))) =
                project.active_state.iter().find(|(_, v)| v.is_some())
            {
                (s, sid.clone())
            } else {
                return Err("no active state found in project".to_string());
            }
        }
    };
    let state = store.load_state(&state_id)?;
    let all_states = store.load_all_states()?;
    let status = project_status(store, None)?;
    let states = store.list_states(None)?;
    let desc = describe_state(&state, Some(&project))?;
    // Pin the current best schematic at the top of the report: use the promoted champion on this
    // side when no explicit state_override was given, otherwise fall back to the focused state.
    let champion_id = project
        .champion_state
        .get(&side)
        .and_then(|v| v.as_deref());
    let active_id = project.active_state.get(&side).and_then(|v| v.as_deref());
    let top_state = if state_override.is_none()
        && let Some(cid) = champion_id
        && cid != state_id
    {
        store.load_state(cid)?
    } else {
        state.clone()
    };
    let top_desc = if top_state.id == state.id {
        desc.clone()
    } else {
        describe_state(&top_state, Some(&project))?
    };
    let ledger = load_problems_ledger(store)?;
    let comparisons = load_all_comparisons(store)?;
    let notes = load_all_notes(store)?;
    let attachments = load_all_attachments(store)?;
    let journal = store.read_journal().unwrap_or_default();

    if let Some(ov) = out_dir_override {
        let s = ov.to_string_lossy();
        if s.contains('\0')
            || ov
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!(
                "invalid report out_dir '{}': parent traversal ('..') and NUL bytes are forbidden",
                ov.display()
            ));
        }
    }
    let out_dir = out_dir_override
        .map(PathBuf::from)
        .unwrap_or_else(|| store.root().join("reports"));
    let charts_dir = out_dir.join("charts");
    fs::create_dir_all(&charts_dir)
        .map_err(|e| format!("create report charts dir '{}': {e}", charts_dir.display()))?;

    let slug = store.slug();
    let sum_svg_name = format!("{slug}_summed_and_null.svg");
    let naked_svg_name = format!("{slug}_naked_drivers.svg");
    let prog_svg_name = format!("{slug}_progression.svg");
    let xfer_svg_name = format!("{slug}_electrical_transfer.svg");
    let imp_svg_name = format!("{slug}_impedance.svg");
    let xo_markers: Vec<f64> = project.crossovers.iter().map(|c| c.target_hz).collect();

    let mut chart_paths = Vec::new();
    let mut chart_md_links: Vec<(&str, String)> = Vec::new();

    // Chart 1: Latest PASSIVE (fir=None, D-12) summed, reverse-null, and active-way solo curves for (side, state_id) (D-25)
    let all_meas = list_measurements(store)?;
    let latest_sum = all_meas
        .iter()
        .filter(|m| {
            m.side == side
                && m.state.as_deref() == Some(state_id.as_str())
                && m.kind == MeasurementKind::Summed
                && m.fir.is_none()
        })
        .max_by(|a, b| meas_id_num(&a.id).cmp(&meas_id_num(&b.id)).then_with(|| a.id.cmp(&b.id)));
    let latest_null = all_meas
        .iter()
        .filter(|m| {
            m.side == side
                && m.state.as_deref() == Some(state_id.as_str())
                && m.kind == MeasurementKind::NullReverse
                && m.fir.is_none()
        })
        .max_by(|a, b| meas_id_num(&a.id).cmp(&meas_id_num(&b.id)).then_with(|| a.id.cmp(&b.id)));

    let sum_svg_path = charts_dir.join(&sum_svg_name);
    let mut wrote_sum_chart = false;
    if let Some(sum_m) = latest_sum
        && let Ok(sum_c) = load_curves(store, &sum_m.id)
    {
        let mut owned_series: Vec<(String, &'static str, Vec<(f64, f64)>)> = Vec::new();
        let sum_pts: Vec<(f64, f64)> = sum_c
            .rows
            .iter()
            .filter(|r| r.valid && r.freq_hz >= 20.0 && r.freq_hz <= 20_000.0)
            .map(|r| (r.freq_hz, r.spl_db))
            .collect();
        if !sum_pts.is_empty() {
            owned_series.push((format!("Summed {} (SPL dB)", sum_m.id), "#2563eb", sum_pts));
        }
        if let Some(null_m) = latest_null
            && let Ok(null_c) = load_curves(store, &null_m.id)
        {
            let null_pts: Vec<(f64, f64)> = null_c
                .rows
                .iter()
                .filter(|r| r.valid && r.freq_hz >= 20.0 && r.freq_hz <= 20_000.0)
                .map(|r| (r.freq_hz, r.spl_db))
                .collect();
            if !null_pts.is_empty() {
                owned_series.push((format!("Reverse Null {} (SPL dB)", null_m.id), "#dc2626", null_pts));
            }
        }
        let solo_palette = ["#059669", "#7c3aed", "#d97706", "#0284c7"];
        for (idx, way_id) in project.speaker.ways.iter().enumerate() {
            if let Some(solo_m) = all_meas
                .iter()
                .filter(|m| {
                    m.side == side
                        && m.state.as_deref() == Some(state_id.as_str())
                        && m.kind == MeasurementKind::DriverSolo
                        && m.fir.is_none()
                        && m.active_ways.len() == 1
                        && m.active_ways[0] == *way_id
                })
                .max_by(|a, b| meas_id_num(&a.id).cmp(&meas_id_num(&b.id)).then_with(|| a.id.cmp(&b.id)))
                && let Ok(solo_c) = load_curves(store, &solo_m.id)
            {
                let pts: Vec<(f64, f64)> = solo_c
                    .rows
                    .iter()
                    .filter(|r| r.valid && r.freq_hz >= 20.0 && r.freq_hz <= 20_000.0)
                    .map(|r| (r.freq_hz, r.spl_db))
                    .collect();
                if !pts.is_empty() {
                    owned_series.push((
                        format!("Solo {way_id} {} (SPL dB)", solo_m.id),
                        solo_palette[idx % solo_palette.len()],
                        pts,
                    ));
                }
            }
        }
        if !owned_series.is_empty() {
            let refs: Vec<(&str, &str, Vec<(f64, f64)>)> = owned_series
                .iter()
                .map(|(n, c, pts)| (n.as_str(), *c, pts.clone()))
                .collect();
            let svg = render_log_freq_svg(
                &format!("{} — {} ({}) Acoustic Response", project.name, state_id, side.as_str()),
                "SPL (dB)",
                &refs,
                &xo_markers,
            );
            atomic_write_str(&sum_svg_path, &svg)?;
            chart_paths.push(sum_svg_path.to_string_lossy().into_owned());
            chart_md_links.push(("Summed, Solo & Reverse-Null Response", format!("charts/{sum_svg_name}")));
            wrote_sum_chart = true;
        }
    }
    // D-21: remove any stale summed_and_null chart when the current state has no summed data
    if !wrote_sum_chart && sum_svg_path.is_file() {
        let _ = fs::remove_file(&sum_svg_path);
    }

    // Chart 2: Latest naked driver acoustic curves per way on focus side
    let naked_svg_path = charts_dir.join(&naked_svg_name);
    let mut wrote_naked_chart = false;
    {
        let mut owned_series: Vec<(String, &'static str, Vec<(f64, f64)>)> = Vec::new();
        let palette = ["#059669", "#7c3aed", "#d97706", "#0284c7"];
        for (idx, way_id) in project.speaker.ways.iter().enumerate() {
            if let Some(nk_m) = all_meas
                .iter()
                .filter(|m| {
                    m.side == side
                        && m.kind == MeasurementKind::DriverNaked
                        && m.active_ways.len() == 1
                        && m.active_ways[0] == *way_id
                })
                .max_by(|a, b| meas_id_num(&a.id).cmp(&meas_id_num(&b.id)).then_with(|| a.id.cmp(&b.id)))
                && let Ok(nk_c) = load_curves(store, &nk_m.id)
            {
                let pts: Vec<(f64, f64)> = nk_c
                    .rows
                    .iter()
                    .filter(|r| r.valid && r.freq_hz >= 20.0 && r.freq_hz <= 20_000.0)
                    .map(|r| (r.freq_hz, r.spl_db))
                    .collect();
                if !pts.is_empty() {
                    owned_series.push((
                        format!("Naked {way_id} {} (SPL dB)", nk_m.id),
                        palette[idx % palette.len()],
                        pts,
                    ));
                }
            }
        }
        if !owned_series.is_empty() {
            let refs: Vec<(&str, &str, Vec<(f64, f64)>)> = owned_series
                .iter()
                .map(|(n, c, pts)| (n.as_str(), *c, pts.clone()))
                .collect();
            let svg = render_log_freq_svg(
                &format!("{} — ({}) Naked Driver Responses", project.name, side.as_str()),
                "SPL (dB)",
                &refs,
                &xo_markers,
            );
            atomic_write_str(&naked_svg_path, &svg)?;
            chart_paths.push(naked_svg_path.to_string_lossy().into_owned());
            chart_md_links.push(("Naked Driver Responses (Unfiltered)", format!("charts/{naked_svg_name}")));
            wrote_naked_chart = true;
        }
    }
    if !wrote_naked_chart && naked_svg_path.is_file() {
        let _ = fs::remove_file(&naked_svg_path);
    }

    // Chart 3: Iteration progression (baseline -> intermediate -> latest summed response on focus side)
    let prog_svg_path = charts_dir.join(&prog_svg_name);
    let mut wrote_prog_chart = false;
    {
        let mut side_states: Vec<&String> = all_states
            .iter()
            .filter(|(_, s)| s.side == Some(side))
            .map(|(id, _)| id)
            .collect();
        side_states.sort_by(|a, b| meas_id_num(a).cmp(&meas_id_num(b)).then_with(|| a.cmp(b)));

        let mut measured_states: Vec<(String, String, Vec<(f64, f64)>)> = Vec::new();
        for sid in side_states {
            if let Some(m) = all_meas
                .iter()
                .filter(|m| {
                    m.side == side
                        && m.state.as_deref() == Some(sid.as_str())
                        && m.kind == MeasurementKind::Summed
                        && m.fir.is_none()
                })
                .max_by(|a, b| meas_id_num(&a.id).cmp(&meas_id_num(&b.id)).then_with(|| a.id.cmp(&b.id)))
                && let Ok(c) = load_curves(store, &m.id)
            {
                let pts: Vec<(f64, f64)> = c
                    .rows
                    .iter()
                    .filter(|r| r.valid && r.freq_hz >= 20.0 && r.freq_hz <= 20_000.0)
                    .map(|r| (r.freq_hz, r.spl_db))
                    .collect();
                if !pts.is_empty() {
                    measured_states.push((sid.clone(), m.id.clone(), pts));
                }
            }
        }
        if measured_states.len() >= 2 {
            // Keep first (baseline), up to 3 intermediate, and latest so the plot stays readable
            let selected: Vec<(String, String, Vec<(f64, f64)>)> = if measured_states.len() <= 5 {
                measured_states
            } else {
                let last_idx = measured_states.len() - 1;
                let mut picks = vec![0usize];
                for step in 1..4 {
                    let idx = (step * last_idx) / 4;
                    if !picks.contains(&idx) {
                        picks.push(idx);
                    }
                }
                if !picks.contains(&last_idx) {
                    picks.push(last_idx);
                }
                picks.into_iter().map(|i| measured_states[i].clone()).collect()
            };
            let palette = ["#94a3b8", "#f59e0b", "#059669", "#7c3aed", "#2563eb"];
            let owned_series: Vec<(String, &'static str, Vec<(f64, f64)>)> = selected
                .into_iter()
                .enumerate()
                .map(|(idx, (sid, mid, pts))| {
                    let color = if idx + 1 == 1 {
                        palette[0]
                    } else {
                        palette[1 + ((idx - 1) % (palette.len() - 1))]
                    };
                    (format!("{sid} ({mid})"), color, pts)
                })
                .collect();
            let refs: Vec<(&str, &str, Vec<(f64, f64)>)> = owned_series
                .iter()
                .map(|(n, c, pts)| (n.as_str(), *c, pts.clone()))
                .collect();
            let svg = render_log_freq_svg(
                &format!("{} — ({}) Iteration Progression (Summed SPL)", project.name, side.as_str()),
                "SPL (dB)",
                &refs,
                &xo_markers,
            );
            atomic_write_str(&prog_svg_path, &svg)?;
            chart_paths.push(prog_svg_path.to_string_lossy().into_owned());
            chart_md_links.push(("Iteration Progression (Baseline to Latest)", format!("charts/{prog_svg_name}")));
            wrote_prog_chart = true;
        }
    }
    if !wrote_prog_chart && prog_svg_path.is_file() {
        let _ = fs::remove_file(&prog_svg_path);
    }

    // Chart 4 & 5: Simulated electrical transfer & input impedance |Z_in(f)|
    let xfer_svg_path = charts_dir.join(&xfer_svg_name);
    let imp_svg_path = charts_dir.join(&imp_svg_name);
    let mut wrote_xfer_chart = false;
    let mut wrote_imp_chart = false;
    if let Ok(sim) = simulate_state(store, &state_id, None) {
        let mut series: Vec<(String, &'static str, Vec<(f64, f64)>)> = Vec::new();
        let palette = ["#059669", "#7c3aed", "#d97706", "#0284c7"];
        for (idx, (way_id, wsim)) in sim.ways.iter().enumerate() {
            let pts: Vec<(f64, f64)> = wsim
                .transfer_db_sample
                .iter()
                .map(|p| (p[0], p[1]))
                .collect();
            if !pts.is_empty() {
                series.push((
                    format!("Way {way_id} |T| (dB)"),
                    palette[idx % palette.len()],
                    pts,
                ));
            }
        }
        if !series.is_empty() {
            let refs: Vec<(&str, &str, Vec<(f64, f64)>)> = series
                .iter()
                .map(|(n, c, pts)| (n.as_str(), *c, pts.clone()))
                .collect();
            let svg = render_log_freq_svg(
                &format!(
                    "{} — {} Electrical Transfer (Z_min={:.2} Ohm, EPDR={:.2} Ohm)",
                    project.name, state_id, sim.input_impedance.z_min_ohm, sim.input_impedance.epdr_min_ohm
                ),
                "Transfer (dB)",
                &refs,
                &xo_markers,
            );
            atomic_write_str(&xfer_svg_path, &svg)?;
            chart_paths.push(xfer_svg_path.to_string_lossy().into_owned());
            chart_md_links.push(("Simulated Electrical Transfer", format!("charts/{xfer_svg_name}")));
            wrote_xfer_chart = true;
        }

        let z_pts: Vec<(f64, f64)> = sim
            .input_impedance
            .z_mag_sample
            .iter()
            .map(|p| (p[0], p[1]))
            .collect();
        if !z_pts.is_empty() {
            let z_series = vec![("|Z_in| (Ohm)", "#0284c7", z_pts)];
            let svg = render_log_freq_svg(
                &format!(
                    "{} — {} Input Impedance (Z_min={:.2} Ohm @ {:.0} Hz, EPDR={:.2} Ohm)",
                    project.name,
                    state_id,
                    sim.input_impedance.z_min_ohm,
                    sim.input_impedance.z_min_freq_hz,
                    sim.input_impedance.epdr_min_ohm
                ),
                "Impedance (Ohm)",
                &z_series,
                &xo_markers,
            );
            atomic_write_str(&imp_svg_path, &svg)?;
            chart_paths.push(imp_svg_path.to_string_lossy().into_owned());
            chart_md_links.push(("Simulated Input Impedance & EPDR", format!("charts/{imp_svg_name}")));
            wrote_imp_chart = true;
        }
    }
    if !wrote_xfer_chart && xfer_svg_path.is_file() {
        let _ = fs::remove_file(&xfer_svg_path);
    }
    if !wrote_imp_chart && imp_svg_path.is_file() {
        let _ = fs::remove_file(&imp_svg_path);
    }

    // Assemble Markdown document (all user text escaped for table/Markdown safety)
    let mut md = String::new();
    md.push_str(&format!("# Crossover Development Report — {}\n\n", escape_md(&project.name)));
    if let Some(ref pdesc) = project.description
        && !pdesc.trim().is_empty()
    {
        md.push_str(&format!("{}\n\n", escape_md_block(pdesc)));
    }

    // Pinned at the very top: Current Best Schematic & Circuit Description (champion if promoted,
    // else active/selected state). Automatically tracks the best schematic reached so far.
    let top_is_champ = champion_id == Some(top_state.id.as_str());
    let top_is_active = active_id == Some(top_state.id.as_str());
    let top_role = match (top_is_champ, top_is_active) {
        (true, true) => "Champion & Active",
        (true, false) => "Champion — Best So Far",
        (false, true) => "Active — Latest",
        (false, false) => "Selected",
    };
    md.push_str(&format!(
        "## Current Circuit Description & Best Schematic (`{}` — `{}`, {})\n\n",
        escape_md(&top_state.id),
        side.as_str(),
        top_role
    ));
    md.push_str(&format!(
        "**State:** `{}` — {}\n\n",
        escape_md(&top_state.id),
        escape_md(&top_state.title)
    ));
    if !top_desc.ascii.is_empty() {
        for (way_id, ladder) in &top_desc.ascii {
            let fence = safe_fence_for(ladder);
            md.push_str(&format!(
                "**Way `{}`:**\n{fence}text\n{}\n{fence}\n\n",
                escape_md(way_id),
                ladder
            ));
        }
    }
    md.push_str(&escape_md_block(&top_desc.text));
    md.push_str("\n\n");
    if top_state.id != state_id {
        md.push_str(&format!(
            "> _Active work-in-progress state on `{}` is `{}` ({}). Promote it once verified better to update the champion schematic above._\n\n",
            side.as_str(),
            escape_md(&state_id),
            escape_md(&state.title)
        ));
        md.push_str(&format!(
            "### Active Work-in-Progress Schematic (`{}`)\n\n",
            escape_md(&state_id)
        ));
        if !desc.ascii.is_empty() {
            for (way_id, ladder) in &desc.ascii {
                let fence = safe_fence_for(ladder);
                md.push_str(&format!(
                    "**Way `{}`:**\n{fence}text\n{}\n{fence}\n\n",
                    escape_md(way_id),
                    ladder
                ));
            }
        }
        md.push_str(&escape_md_block(&desc.text));
        md.push_str("\n\n");
    }

    md.push_str("## Project Overview\n\n");
    md.push_str(&format!("**Summary:** {}\n\n", escape_md(&status.summary)));
    md.push_str(&format!(
        "- **Project slug:** `{}`\n- **Focus side / state:** `{}` / `{}` ({})\n- **States:** {} | **Measurements:** {} | **Stale digests:** {}\n",
        escape_md(store.slug()),
        side.as_str(),
        escape_md(&state_id),
        escape_md(&state.title),
        status.state_count,
        status.measurement_count,
        status.stale_digest_count
    ));
    if let Some(ref mic) = project.measurement.mic {
        md.push_str(&format!("- **Measurement mic:** {}\n", escape_md(mic)));
    }
    if !project.crossovers.is_empty() {
        let xo_str: Vec<String> = project
            .crossovers
            .iter()
            .map(|c| {
                format!(
                    "`{}` ({} ↔ {} @ {:.0} Hz, min null {:.0} dB)",
                    escape_md(&c.id),
                    escape_md(&c.between[0]),
                    escape_md(&c.between[1]),
                    c.target_hz,
                    c.min_null_depth_db
                )
            })
            .collect();
        md.push_str(&format!("- **Target crossovers:** {}\n", xo_str.join("; ")));
    }
    if !project.drivers.is_empty() {
        md.push_str("- **Drivers:**\n");
        for (way_id, drv) in &project.drivers {
            let nom = drv
                .nominal_impedance_ohm
                .map(|z| format!("{z:.1} Ω nom"))
                .unwrap_or_else(|| "Z_nom unspecified".to_string());
            let ds_note = drv
                .datasheet
                .as_ref()
                .map(|d| {
                    let mut parts = Vec::new();
                    if let Some(re) = d.re_ohm {
                        parts.push(format!("Re={re:.2} Ω"));
                    }
                    if let Some(fs) = d.fs_hz {
                        parts.push(format!("fs={fs:.0} Hz"));
                    }
                    if let Some(sens) = d.sensitivity_db {
                        parts.push(format!("{sens:.1} dB"));
                    }
                    if parts.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", parts.join(", "))
                    }
                })
                .unwrap_or_default();
            md.push_str(&format!(
                "  - `{}`: {} — {}{}\n",
                escape_md(way_id),
                escape_md(&drv.model),
                nom,
                ds_note
            ));
        }
    }
    if !project.measurement.positions.is_empty() {
        md.push_str("- **Mic positions:**\n");
        for (pid, pos) in &project.measurement.positions {
            md.push_str(&format!(
                "  - `{}`: {}\n",
                escape_md(pid),
                escape_md(pos.description.as_deref().unwrap_or("reference position"))
            ));
        }
    }
    md.push('\n');

    // Charts
    if !chart_md_links.is_empty() {
        md.push_str("## Acoustic & Electrical Curves\n\n");
        for (title, rel) in &chart_md_links {
            md.push_str(&format!("### {title}\n\n![{title}]({rel})\n\n"));
        }
    }

    // Step-by-Step Build & Design Progression (DIYaudio build-log section)
    md.push_str(&format!(
        "## Step-by-Step Build & Design Log (`{}` side)\n\n",
        side.as_str()
    ));
    let mut side_states_sorted: Vec<&crate::xover::schema::XoState> = all_states
        .values()
        .filter(|s| s.side == Some(side))
        .collect();
    side_states_sorted.sort_by(|a, b| {
        meas_id_num(&a.id)
            .cmp(&meas_id_num(&b.id))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut shown_note_ids: BTreeSet<String> = BTreeSet::new();
    let mut shown_att_ids: BTreeSet<String> = BTreeSet::new();

    if side_states_sorted.is_empty() {
        md.push_str("_No states recorded for this side yet._\n\n");
    } else {
        for (step_idx, st) in side_states_sorted.iter().enumerate() {
            let mut badges = Vec::new();
            if project.active_state.get(&side).and_then(|v| v.as_deref()) == Some(st.id.as_str()) {
                badges.push("ACTIVE");
            }
            if project.champion_state.get(&side).and_then(|v| v.as_deref()) == Some(st.id.as_str())
            {
                badges.push("CHAMPION");
            }
            let badge_str = if badges.is_empty() {
                String::new()
            } else {
                format!(" [{}]", badges.join(", "))
            };
            let date_str = st.created.split('T').next().unwrap_or(&st.created);
            md.push_str(&format!(
                "### Step {} — `{}`: {}{} ({})\n\n",
                step_idx + 1,
                escape_md(&st.id),
                escape_md(&st.title),
                badge_str,
                escape_md(date_str)
            ));
            if let Some(ref parent_id) = st.parent {
                md.push_str(&format!("- **Parent state:** `{}`\n", escape_md(parent_id)));
            }
            if let Some(ref rat) = st.rationale
                && !rat.trim().is_empty()
            {
                md.push_str(&format!("- **Rationale:** {}\n", escape_md(rat)));
            }
            if let Some(ref ch) = st.change {
                if !ch.summary.trim().is_empty() {
                    md.push_str(&format!("- **Change:** {}\n", escape_md(&ch.summary)));
                }
                if let Some(ref hyp) = ch.hypothesis
                    && !hyp.trim().is_empty()
                {
                    md.push_str(&format!("- **Hypothesis:** {}\n", escape_md(hyp)));
                }
                if !ch.expected.is_empty() {
                    let exp_list: Vec<String> = ch
                        .expected
                        .iter()
                        .map(|e| {
                            let band_str = e
                                .band_hz
                                .map(|b| format!(" @ {:.0}–{:.0} Hz", b[0], b[1]))
                                .unwrap_or_default();
                            let amt_str = e
                                .amount_db
                                .map(|a| format!(" ({a:+.1} dB)"))
                                .unwrap_or_default();
                            format!(
                                "{} {:?}{}{}",
                                escape_md(&e.metric),
                                e.direction,
                                band_str,
                                amt_str
                            )
                        })
                        .collect();
                    md.push_str(&format!("- **Expected:** {}\n", exp_list.join("; ")));
                }
            }

            // Measurements taken on this state
            let mut st_meas: Vec<_> = all_meas
                .iter()
                .filter(|m| m.side == side && m.state.as_deref() == Some(st.id.as_str()))
                .collect();
            st_meas.sort_by(|a, b| {
                meas_id_num(&a.id)
                    .cmp(&meas_id_num(&b.id))
                    .then_with(|| a.id.cmp(&b.id))
            });
            if !st_meas.is_empty() {
                md.push_str("- **Measurements:**\n");
                for m in &st_meas {
                    let mut details = Vec::new();
                    if let Some(ref mic) = m.mic {
                        details.push(format!("cal=`{}`", escape_md(&mic.cal)));
                    }
                    if let Ok(cap) = load_capture_meta(store, &m.id) {
                        if let (Some(lo), Some(hi), Some(snr2)) = (
                            cap.xo_detail_start_hz,
                            cap.xo_detail_end_hz,
                            cap.xo_detail_snr_db,
                        ) {
                            details.push(format!(
                                "2-pass XO {lo:.0}–{hi:.0} Hz (SNR {snr2:.1} dB)"
                            ));
                        }
                    }
                    if let Ok(dig) = load_digest(store, &m.id) {
                        if let Some(snr) = dig.quality.snr_db {
                            details.push(format!("gated SNR {snr:.1} dB"));
                        }
                        if let Some(ref xo) = dig.crossover_eval {
                            let sa = xo
                                .slope_a_db_oct
                                .map(|v| format!("{v:.1}"))
                                .unwrap_or_else(|| "n/a".to_string());
                            let sb = xo
                                .slope_b_db_oct
                                .map(|v| format!("{v:.1}"))
                                .unwrap_or_else(|| "n/a".to_string());
                            details.push(format!(
                                "XO {:.0} Hz, slopes {sa}/{sb} dB/oct, phase {:?}°",
                                xo.acoustic_xo_hz,
                                xo.phase_diff_at_xo_deg
                            ));
                        }
                        if let Some(ref nt) = dig.null_test {
                            details.push(format!(
                                "null {:.1} dB @ {:.0} Hz",
                                nt.null_depth_db, nt.null_freq_hz
                            ));
                        }
                    }
                    let detail_suffix = if details.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", details.join(", "))
                    };
                    md.push_str(&format!(
                        "  - `{}` (`{:?}`, ways `[{}]`, pos `{}`){}\n",
                        escape_md(&m.id),
                        m.kind,
                        escape_md(&m.active_ways.join(", ")),
                        escape_md(&m.position),
                        detail_suffix
                    ));
                }
            }

            // Comparisons targeting this state
            let st_cmps: Vec<_> = comparisons
                .iter()
                .filter(|c| c.b.state.as_deref() == Some(st.id.as_str()))
                .collect();
            for c in st_cmps {
                md.push_str(&format!(
                    "- **Verdict (`{}` vs `{}`):** `{:?}` ({:?}) — {}\n",
                    escape_md(&c.id),
                    escape_md(c.a.state.as_deref().unwrap_or(&c.a.measurement)),
                    c.verdict,
                    c.confidence,
                    escape_md(&c.summary)
                ));
            }

            // Linked notes for this state
            let st_notes: Vec<_> = notes
                .iter()
                .filter(|n| n.state_id.as_deref() == Some(st.id.as_str()))
                .collect();
            if !st_notes.is_empty() {
                md.push_str("- **Bench notes & impressions:**\n");
                for n in st_notes {
                    shown_note_ids.insert(n.id.clone());
                    let rating = n
                        .rating_1_to_5
                        .map(|r| format!(" [{r}/5]"))
                        .unwrap_or_default();
                    let music = n
                        .music
                        .as_deref()
                        .map(|m| format!(" (track: {})", escape_md(m)))
                        .unwrap_or_default();
                    md.push_str(&format!(
                        "  - `{}` ({}){}{}: {}\n",
                        escape_md(&n.id),
                        escape_md(n.created.split('T').next().unwrap_or(&n.created)),
                        rating,
                        music,
                        escape_md(&n.text)
                    ));
                }
            }

            // Linked attachments for this state
            let st_atts: Vec<_> = attachments
                .iter()
                .filter(|a| a.state_id.as_deref() == Some(st.id.as_str()))
                .collect();
            if !st_atts.is_empty() {
                md.push_str("- **Attachments:**\n");
                for a in st_atts {
                    shown_att_ids.insert(a.id.clone());
                    md.push_str(&format!(
                        "  - `{}`: {} (`{}`)\n",
                        escape_md(&a.id),
                        escape_md(&a.caption),
                        escape_md(&a.rel_path)
                    ));
                }
            }
            md.push('\n');
        }
    }

    // Naked / Unlinked Measurements & General Bench Notes
    let unlinked_notes: Vec<_> = notes
        .iter()
        .filter(|n| !shown_note_ids.contains(&n.id))
        .collect();
    let unlinked_atts: Vec<_> = attachments
        .iter()
        .filter(|a| !shown_att_ids.contains(&a.id))
        .collect();
    let naked_meas: Vec<_> = all_meas
        .iter()
        .filter(|m| m.side == side && m.state.is_none())
        .collect();
    if !unlinked_notes.is_empty() || !unlinked_atts.is_empty() || !naked_meas.is_empty() {
        md.push_str("## Driver Characterization & Bench Notes\n\n");
        if !naked_meas.is_empty() {
            md.push_str("### Unfiltered Driver & Probe Measurements\n\n");
            for m in &naked_meas {
                let mut details = Vec::new();
                if let Some(ref mic) = m.mic {
                    details.push(format!("cal=`{}`", escape_md(&mic.cal)));
                }
                if let Ok(cap) = load_capture_meta(store, &m.id)
                    && let (Some(lo), Some(hi), Some(snr2)) = (
                        cap.xo_detail_start_hz,
                        cap.xo_detail_end_hz,
                        cap.xo_detail_snr_db,
                    )
                {
                    let rms_s = cap
                        .xo_detail_agreement_rms_db
                        .map(|r| format!(", pass1/2 RMS {r:.2} dB"))
                        .unwrap_or_default();
                    details.push(format!(
                        "2-pass XO {lo:.0}–{hi:.0} Hz (SNR {snr2:.1} dB{rms_s})"
                    ));
                }
                if let Ok(dig) = load_digest(store, &m.id) {
                    if let Some(snr) = dig.quality.snr_db {
                        details.push(format!("gated SNR {snr:.1} dB"));
                    }
                    if let Some(f6h) = dig.facts.bandwidth.f6_high_hz {
                        details.push(format!("f6_hi={f6h:.0} Hz"));
                    }
                }
                let detail_suffix = if details.is_empty() {
                    String::new()
                } else {
                    format!(" — {}", details.join(", "))
                };
                md.push_str(&format!(
                    "- `{}` (`{:?}`, ways `[{}]`, pos `{}`){}\n",
                    escape_md(&m.id),
                    m.kind,
                    escape_md(&m.active_ways.join(", ")),
                    escape_md(&m.position),
                    detail_suffix
                ));
            }
            md.push('\n');
        }
        if !unlinked_notes.is_empty() {
            md.push_str("### Bench Notes & Observations\n\n");
            for n in unlinked_notes {
                let ref_tag = n
                    .measurement_id
                    .as_deref()
                    .map(|id| format!(" [`{}`]", escape_md(id)))
                    .unwrap_or_default();
                let rating = n
                    .rating_1_to_5
                    .map(|r| format!(" [{r}/5]"))
                    .unwrap_or_default();
                md.push_str(&format!(
                    "- **`{}`** ({}){}{}: {}\n",
                    escape_md(&n.id),
                    escape_md(n.created.split('T').next().unwrap_or(&n.created)),
                    ref_tag,
                    rating,
                    escape_md(&n.text)
                ));
            }
            md.push('\n');
        }
        if !unlinked_atts.is_empty() {
            md.push_str("### Photos & Bench Attachments\n\n");
            for a in unlinked_atts {
                md.push_str(&format!(
                    "- `{}`: {} (`{}`)\n",
                    escape_md(&a.id),
                    escape_md(&a.caption),
                    escape_md(&a.rel_path)
                ));
            }
            md.push('\n');
        }
    }

    // State Tree
    md.push_str("## State Tree\n\n");
    md.push_str("| ID | Side | Parent | Status | Role | Title |\n");
    md.push_str("|---|---|---|---|---|---|\n");
    for s in &states {
        let mut role = Vec::new();
        if s.is_active {
            role.push("ACTIVE");
        }
        if s.is_champion {
            role.push("CHAMPION");
        }
        md.push_str(&format!(
            "| `{}` | {} | `{}` | {:?} | {} | {} |\n",
            escape_md(&s.id),
            s.side.as_str(),
            escape_md(s.parent.as_deref().unwrap_or("-")),
            s.status,
            if role.is_empty() { "-".to_string() } else { role.join(", ") },
            escape_md(&s.title)
        ));
    }
    md.push('\n');

    // Problems Table
    md.push_str("## Problems Ledger\n\n");
    if ledger.problems.is_empty() {
        md.push_str("_No problems recorded._\n\n");
    } else {
        md.push_str("| ID | Side | Severity | Kind | Range (Hz) | Status | Title |\n");
        md.push_str("|---|---|---|---|---|---|---|\n");
        for p in &ledger.problems {
            md.push_str(&format!(
                "| `{}` | {:?} | {:?} | {:?} | {:.0}–{:.0} | {:?} | {} |\n",
                escape_md(&p.id),
                p.side,
                p.severity,
                p.kind,
                p.range_hz[0],
                p.range_hz[1],
                p.status,
                escape_md(&p.title)
            ));
        }
        md.push('\n');
    }

    // Comparison History
    md.push_str("## Comparison & Verdict History\n\n");
    if comparisons.is_empty() {
        md.push_str("_No comparisons recorded yet._\n\n");
    } else {
        md.push_str("| ID | Type | A -> B | Verdict | Confidence | Summary |\n");
        md.push_str("|---|---|---|---|---|---|\n");
        for c in &comparisons {
            md.push_str(&format!(
                "| `{}` | {:?} | `{}` -> `{}` | {:?} | {:?} | {} |\n",
                escape_md(&c.id),
                c.comparison_type,
                escape_md(&c.a.measurement),
                escape_md(&c.b.measurement),
                c.verdict,
                c.confidence,
                escape_md(&c.summary)
            ));
        }
        md.push('\n');
    }

    // Chronological Project Journal (complete provenance timeline)
    md.push_str("## Chronological Project Journal\n\n");
    if journal.is_empty() {
        md.push_str("_No journal events recorded._\n\n");
    } else {
        md.push_str("| Timestamp (UTC) | Action | Side | Object | Summary |\n");
        md.push_str("|---|---|---|---|---|\n");
        for ev in &journal {
            md.push_str(&format!(
                "| `{}` | `{}` | {} | `{}` | {} |\n",
                escape_md(&ev.timestamp),
                escape_md(&ev.action),
                ev.side.map(|s| s.as_str()).unwrap_or("-"),
                escape_md(ev.object_id.as_deref().unwrap_or("-")),
                escape_md(&ev.summary)
            ));
        }
        md.push('\n');
    }

    let md_path = out_dir.join(format!("{}_report.md", store.slug()));
    atomic_write_str(&md_path, &md)?;

    let summary = format!(
        "Generated crossover report '{}' with {} SVG chart(s) ({} states, {} problems, {} comparisons).",
        md_path.display(),
        chart_paths.len(),
        states.len(),
        ledger.problems.len(),
        comparisons.len()
    );

    Ok(XoReportOutput {
        markdown_path: md_path.to_string_lossy().into_owned(),
        chart_paths,
        state_id,
        side,
        summary,
    })
}

fn load_all_comparisons(store: &XoProjectStore) -> Result<Vec<XoComparison>, String> {
    let dir = store.root().join("comparisons");
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .map_err(|e| format!("read_dir comparisons: {e}"))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("yaml"))
        .collect();
    files.sort();
    let mut out = Vec::new();
    for f in files {
        if let Ok(txt) = fs::read_to_string(&f)
            && let Ok(c) = serde_yaml::from_str::<XoComparison>(&txt)
        {
            out.push(c);
        }
    }
    Ok(out)
}

fn load_all_notes(store: &XoProjectStore) -> Result<Vec<NoteEntry>, String> {
    let dir = store.root().join("notes");
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .map_err(|e| format!("read_dir notes: {e}"))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("yaml"))
        .collect();
    files.sort();
    let mut out = Vec::new();
    for f in files {
        if let Ok(txt) = fs::read_to_string(&f)
            && let Ok(n) = serde_yaml::from_str::<NoteEntry>(&txt)
        {
            out.push(n);
        }
    }
    out.sort_by(|a, b| {
        meas_id_num(&a.id)
            .cmp(&meas_id_num(&b.id))
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(out)
}

fn load_all_attachments(store: &XoProjectStore) -> Result<Vec<AttachmentRecord>, String> {
    let path = store.root().join("attachments/attachments.yaml");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let txt = fs::read_to_string(&path)
        .map_err(|e| format!("read attachments.yaml: {e}"))?;
    let idx: AttachmentsIndex = serde_yaml::from_str(&txt)
        .map_err(|e| format!("parse attachments.yaml: {e}"))?;
    Ok(idx.attachments)
}

fn load_capture_meta(store: &XoProjectStore, meas_id: &str) -> Result<XoCaptureMeta, String> {
    let path = store
        .root()
        .join("measurements")
        .join(meas_id)
        .join("capture.yaml");
    let txt = fs::read_to_string(&path).map_err(|e| format!("read capture.yaml: {e}"))?;
    serde_yaml::from_str(&txt).map_err(|e| format!("parse capture.yaml: {e}"))
}

/// Render a clean, XML-valid, XSS-safe log-frequency (20 Hz - 20 kHz) SVG plot.
fn render_log_freq_svg(
    title: &str,
    y_label: &str,
    series: &[(&str, &str, Vec<(f64, f64)>)],
    xo_markers_hz: &[f64],
) -> String {
    let w = 860.0_f64;
    let h = 420.0_f64;
    let pad_l = 66.0_f64;
    let pad_r = 28.0_f64;
    let pad_t = 48.0_f64;
    let pad_b = 54.0_f64;
    let plot_w = w - pad_l - pad_r;
    let plot_h = h - pad_t - pad_b;

    let mut y_min = f64::INFINITY;
    let mut y_max = f64::NEG_INFINITY;
    for (_, _, pts) in series {
        for &(_, y) in pts {
            if y.is_finite() {
                y_min = y_min.min(y);
                y_max = y_max.max(y);
            }
        }
    }
    if !y_min.is_finite() || !y_max.is_finite() || (y_max - y_min) < 1.0 {
        y_min = -40.0;
        y_max = 10.0;
    } else {
        y_max = (y_max / 5.0).ceil() * 5.0 + 5.0;
        y_min = (y_min / 5.0).floor() * 5.0 - 5.0;
        if y_max - y_min > 60.0 {
            y_min = y_max - 60.0;
        }
    }

    let x_map = |f: f64| -> f64 {
        let fc = f.clamp(20.0, 20_000.0);
        let t = (fc / 20.0).ln() / (20_000.0_f64 / 20.0).ln();
        pad_l + t * plot_w
    };
    let y_map = |y: f64| -> f64 {
        let yc = y.clamp(y_min, y_max);
        let t = (yc - y_min) / (y_max - y_min).max(1e-6);
        pad_t + (1.0 - t) * plot_h
    };

    let mut svg = String::new();
    svg.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {w} {h}\" width=\"{w}\" height=\"{h}\">\n"
    ));
    svg.push_str("<rect width=\"100%\" height=\"100%\" fill=\"#ffffff\"/>\n");
    svg.push_str(&format!(
        "<text x=\"{}\" y=\"28\" font-family=\"sans-serif\" font-size=\"15\" font-weight=\"bold\" fill=\"#111827\">{}</text>\n",
        pad_l,
        escape_xml(title)
    ));

    // Gridlines (frequency)
    for f in [20.0, 50.0, 100.0, 200.0, 500.0, 1000.0, 2000.0, 5000.0, 10_000.0, 20_000.0] {
        let x = x_map(f);
        let lbl = if f >= 1000.0 {
            format!("{}k", (f / 1000.0) as u32)
        } else {
            format!("{}", f as u32)
        };
        svg.push_str(&format!(
            "<line x1=\"{x:.1}\" y1=\"{pad_t:.1}\" x2=\"{x:.1}\" y2=\"{:.1}\" stroke=\"#e5e7eb\" stroke-width=\"1\"/>\n",
            pad_t + plot_h
        ));
        svg.push_str(&format!(
            "<text x=\"{x:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-family=\"sans-serif\" font-size=\"11\" fill=\"#6b7280\">{lbl}</text>\n",
            pad_t + plot_h + 18.0
        ));
    }

    // Gridlines (Y)
    let step = if y_max - y_min > 35.0 { 10.0 } else { 5.0 };
    let mut yv = (y_min / step).ceil() * step;
    while yv <= y_max + 0.01 {
        let y = y_map(yv);
        svg.push_str(&format!(
            "<line x1=\"{pad_l:.1}\" y1=\"{y:.1}\" x2=\"{:.1}\" y2=\"{y:.1}\" stroke=\"#e5e7eb\" stroke-width=\"1\"/>\n",
            pad_l + plot_w
        ));
        svg.push_str(&format!(
            "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"end\" font-family=\"sans-serif\" font-size=\"11\" fill=\"#6b7280\">{yv:.0}</text>\n",
            pad_l - 8.0,
            y + 4.0
        ));
        yv += step;
    }

    // Crossover target vertical markers
    for &fx in xo_markers_hz {
        if (20.0..=20_000.0).contains(&fx) {
            let x = x_map(fx);
            svg.push_str(&format!(
                "<line x1=\"{x:.1}\" y1=\"{pad_t:.1}\" x2=\"{x:.1}\" y2=\"{:.1}\" stroke=\"#9ca3af\" stroke-width=\"1.2\" stroke-dasharray=\"4,4\"/>\n",
                pad_t + plot_h
            ));
        }
    }

    // Plot border
    svg.push_str(&format!(
        "<rect x=\"{pad_l:.1}\" y=\"{pad_t:.1}\" width=\"{plot_w:.1}\" height=\"{plot_h:.1}\" fill=\"none\" stroke=\"#9ca3af\" stroke-width=\"1\"/>\n"
    ));

    // Polylines
    for (_, color, pts) in series {
        let d: Vec<String> = pts
            .iter()
            .filter(|(f, y)| f.is_finite() && y.is_finite())
            .map(|&(f, y)| format!("{:.1},{:.1}", x_map(f), y_map(y)))
            .collect();
        if !d.is_empty() {
            svg.push_str(&format!(
                "<polyline fill=\"none\" stroke=\"{color}\" stroke-width=\"2\" points=\"{}\"/>\n",
                d.join(" ")
            ));
        }
    }

    // Legend
    let mut lx = pad_l + 8.0;
    let ly = h - 14.0;
    for (label, color, _) in series {
        svg.push_str(&format!(
            "<rect x=\"{lx:.1}\" y=\"{:.1}\" width=\"12\" height=\"4\" fill=\"{color}\"/>\n",
            ly - 6.0
        ));
        svg.push_str(&format!(
            "<text x=\"{:.1}\" y=\"{ly:.1}\" font-family=\"sans-serif\" font-size=\"11\" fill=\"#374151\">{}</text>\n",
            lx + 16.0,
            escape_xml(label)
        ));
        lx += 160.0;
    }

    // Axis labels
    svg.push_str(&format!(
        "<text x=\"16\" y=\"{:.1}\" transform=\"rotate(-90 16 {:.1})\" text-anchor=\"middle\" font-family=\"sans-serif\" font-size=\"11\" fill=\"#374151\">{}</text>\n",
        pad_t + plot_h / 2.0,
        pad_t + plot_h / 2.0,
        escape_xml(y_label)
    ));
    svg.push_str("</svg>\n");
    svg
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Escape user-controlled text for safe Markdown inline/table rendering (D-20, D2-7):
/// escapes `\` first so `\|` and `\[x\](javascript:...)` cannot break tables or inject links.
fn escape_md(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '|' => out.push_str("\\|"),
            '[' => out.push_str("\\["),
            ']' => out.push_str("\\]"),
            '`' => out.push_str("\\`"),
            '\n' => out.push(' '),
            '\r' => {}
            _ => out.push(ch),
        }
    }
    out
}

/// Escape multi-line prose blocks while preserving line breaks (D-20, D2-7).
fn escape_md_block(s: &str) -> String {
    s.lines()
        .map(|line| {
            let mut out = String::with_capacity(line.len());
            for ch in line.chars() {
                match ch {
                    '\\' => out.push_str("\\\\"),
                    '&' => out.push_str("&amp;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    '[' => out.push_str("\\["),
                    ']' => out.push_str("\\]"),
                    '`' => out.push_str("\\`"),
                    '\r' => {}
                    _ => out.push(ch),
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Choose a backtick fence strictly longer than any contiguous backtick run inside `body` (D-20).
fn safe_fence_for(body: &str) -> String {
    let mut max_run = 0usize;
    let mut cur = 0usize;
    for ch in body.chars() {
        if ch == '`' {
            cur += 1;
            if cur > max_run {
                max_run = cur;
            }
        } else {
            cur = 0;
        }
    }
    "`".repeat(max_run.max(2) + 1)
}
