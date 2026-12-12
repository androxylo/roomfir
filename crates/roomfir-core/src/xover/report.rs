// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Human-readable Markdown + vector SVG report generator for crossover projects (`xo_report`, Step X11).
//!
//! Emits a self-contained report with:
//! - Executive status (active & champion states per side, open problems, missing measurements)
//! - State tree table
//! - Current circuit description + ASCII ladder (`describe_state`)
//! - Vector SVG charts (`summed_and_null.svg` and `impedance_and_transfer.svg`)
//! - Persistent problems ledger table
//! - Comparison & verdict history table

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::xover::describe::describe_state;
use crate::xover::digest::load_curves;
use crate::xover::ingest::list_measurements;
use crate::xover::plan::project_status;
use crate::xover::problems::load_problems_ledger;
use crate::xover::schema::{MeasurementKind, Side, XoComparison};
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
    let side = side_override.unwrap_or(Side::Left);
    let state_id = state_override
        .map(String::from)
        .or_else(|| project.active_state.get(&side).cloned().flatten())
        .or_else(|| project.active_state.values().flatten().next().cloned())
        .ok_or_else(|| format!("no active state found for side '{}'", side.as_str()))?;
    let state = store.load_state(&state_id)?;
    let status = project_status(store, None)?;
    let states = store.list_states(None)?;
    let desc = describe_state(&state, Some(&project))?;
    let ledger = load_problems_ledger(store)?;
    let comparisons = load_all_comparisons(store)?;

    let out_dir = out_dir_override
        .map(PathBuf::from)
        .unwrap_or_else(|| store.root().join("reports"));
    let charts_dir = out_dir.join("charts");
    fs::create_dir_all(&charts_dir)
        .map_err(|e| format!("create report charts dir '{}': {e}", charts_dir.display()))?;

    let mut chart_paths = Vec::new();
    let mut chart_md_links = Vec::new();

    // Chart 1: Latest summed & reverse-null curves for (side, state_id)
    let all_meas = list_measurements(store)?;
    let latest_sum = all_meas.iter().rev().find(|m| {
        m.side == side && m.state.as_deref() == Some(state_id.as_str()) && m.kind == MeasurementKind::Summed
    });
    let latest_null = all_meas.iter().rev().find(|m| {
        m.side == side && m.state.as_deref() == Some(state_id.as_str()) && m.kind == MeasurementKind::NullReverse
    });

    if let Some(sum_m) = latest_sum
        && let Ok(sum_c) = load_curves(store, &sum_m.id)
    {
        let mut series: Vec<(&str, &str, Vec<(f64, f64)>)> = Vec::new();
        let sum_pts: Vec<(f64, f64)> = sum_c
            .rows
            .iter()
            .filter(|r| r.valid && r.freq_hz >= 20.0 && r.freq_hz <= 20_000.0)
            .map(|r| (r.freq_hz, r.spl_db))
            .collect();
        if !sum_pts.is_empty() {
            series.push(("Summed (SPL dB)", "#2563eb", sum_pts));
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
                series.push(("Reverse Null (SPL dB)", "#dc2626", null_pts));
            }
        }
        if !series.is_empty() {
            let xo_markers: Vec<f64> = project.crossovers.iter().map(|c| c.target_hz).collect();
            let svg = render_log_freq_svg(
                &format!("{} — {} ({}) Summed & Reverse Null", project.name, state_id, side.as_str()),
                "SPL (dB)",
                &series,
                &xo_markers,
            );
            let svg_path = charts_dir.join("summed_and_null.svg");
            atomic_write_str(&svg_path, &svg)?;
            chart_paths.push(svg_path.to_string_lossy().into_owned());
            chart_md_links.push(("Summed & Reverse-Null Response", "charts/summed_and_null.svg"));
        }
    }

    // Chart 2: Simulated transfer & speaker Z_in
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
            let xo_markers: Vec<f64> = project.crossovers.iter().map(|c| c.target_hz).collect();
            let svg = render_log_freq_svg(
                &format!("{} — {} Electrical Transfer (Z_min={:.1} Ohm)", project.name, state_id, sim.input_impedance.z_min_ohm),
                "Transfer (dB)",
                &refs,
                &xo_markers,
            );
            let svg_path = charts_dir.join("electrical_transfer.svg");
            atomic_write_str(&svg_path, &svg)?;
            chart_paths.push(svg_path.to_string_lossy().into_owned());
            chart_md_links.push(("Simulated Electrical Transfer", "charts/electrical_transfer.svg"));
        }
    }

    // Assemble Markdown document (all user text escaped for table/Markdown safety)
    let mut md = String::new();
    md.push_str(&format!("# Crossover Development Report — {}\n\n", escape_md(&project.name)));
    md.push_str(&format!("**Summary:** {}\n\n", escape_md(&status.summary)));
    md.push_str(&format!(
        "- **Project slug:** `{}`\n- **Focus side / state:** `{}` / `{}` ({})\n- **States:** {} | **Measurements:** {} | **Stale digests:** {}\n\n",
        escape_md(store.slug()),
        side.as_str(),
        escape_md(&state_id),
        escape_md(&state.title),
        status.state_count,
        status.measurement_count,
        status.stale_digest_count
    ));

    // Charts
    if !chart_md_links.is_empty() {
        md.push_str("## Acoustic & Electrical Curves\n\n");
        for (title, rel) in &chart_md_links {
            md.push_str(&format!("### {title}\n\n![{title}]({rel})\n\n"));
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

    // Current Circuit Description
    md.push_str(&format!("## Current Circuit Description (`{}`)\n\n", escape_md(&state_id)));
    md.push_str(&desc.text);
    md.push_str("\n\n");
    if !desc.ascii.is_empty() {
        md.push_str("### ASCII Ladders\n\n");
        for (way_id, ladder) in &desc.ascii {
            md.push_str(&format!("**Way `{}`:**\n```text\n{}\n```\n\n", escape_md(way_id), ladder));
        }
    }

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

fn escape_md(s: &str) -> String {
    s.replace('|', "\\|")
        .replace('\n', " ")
        .replace('\r', "")
}
