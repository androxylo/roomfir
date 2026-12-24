// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Pure-Rust, zero-dependency publication-grade SVG chart renderer for AI-driven speakers & room
//! acoustic reports:
//! 1. Final Speakers Frequency Response Curves (Bypass vs Corrected vs Adaptive Target)
//! 2. Room Correction & Dampened Frequencies (highlighting dampened modes & inter-resonance lift)
//! 3. Harmonic Distortion Plot (2nd Harmonic H2, 3rd Harmonic H3, THD & Noise Floor)
//! 4. 3D Isometric Room CSD Waterfall Plot (Before vs After, 20–500 Hz × 0–350 ms)
//! 5. Crossover Excess Group Delay (3-Way / 2-Way Before vs After)

use std::fmt::Write as _;

use crate::analysis::decay::WaterfallMatrix;
use crate::analysis::resonance::FusedRoomResonance;
use crate::io::HarmonicDistortion;

const BG: &str = "#0d1117";
const CANVAS: &str = "#161b22";
const GRID: &str = "#2b323b";
const AXIS: &str = "#6e7681";
const TEXT: &str = "#e6edf3";
const MUTED: &str = "#8b949e";
const CYAN: &str = "#58a6ff";
const ORANGE: &str = "#f78166";
const GREEN: &str = "#3fb950";
const PURPLE: &str = "#d2a8ff";
const YELLOW: &str = "#e3b341";
const RED: &str = "#ff7b72";

fn svg_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn log_x(f: f64, f_min: f64, f_max: f64, x0: f64, w: f64) -> f64 {
    if !f.is_finite() || !f_min.is_finite() || !f_max.is_finite() || f_min <= 0.0 || f_max <= f_min
    {
        return x0;
    }
    let denom = (f_max / f_min).ln();
    if !denom.is_finite() || denom <= 1e-12 {
        return x0;
    }
    let t = ((f.clamp(f_min, f_max) / f_min).ln() / denom).clamp(0.0, 1.0);
    x0 + t * w
}

fn lin_y(val: f64, y_min: f64, y_max: f64, y0: f64, h: f64) -> f64 {
    if !val.is_finite() || !y_min.is_finite() || !y_max.is_finite() {
        return y0 + 0.5 * h;
    }
    let span = (y_max - y_min).max(1e-9);
    let t = ((val - y_min) / span).clamp(0.0, 1.0);
    y0 + h * (1.0 - t)
}

#[allow(clippy::too_many_arguments)]
fn polyline_points(
    freqs: &[f64],
    vals: &[f64],
    f_min: f64,
    f_max: f64,
    y_min: f64,
    y_max: f64,
    x0: f64,
    y0: f64,
    w: f64,
    h: f64,
) -> String {
    let mut pts = String::new();
    let n = freqs.len().min(vals.len());
    // Decimate slightly if > 320 bins to keep SVG compact while remaining razor-sharp.
    let stride = (n / 300).max(1);
    for i in (0..n).step_by(stride) {
        let f = freqs[i];
        let v = vals[i];
        if f < f_min || f > f_max || !v.is_finite() {
            continue;
        }
        let x = log_x(f, f_min, f_max, x0, w);
        let y = lin_y(v, y_min, y_max, y0, h);
        let _ = write!(pts, "{x:.1},{y:.1} ");
    }
    pts
}

#[allow(clippy::too_many_arguments)]
fn draw_log_freq_grid(
    svg: &mut String,
    f_min: f64,
    f_max: f64,
    x0: f64,
    y0: f64,
    w: f64,
    h: f64,
    ticks: &[(f64, &str)],
) {
    for &(f, lbl) in ticks {
        if f < f_min * 0.99 || f > f_max * 1.01 {
            continue;
        }
        let x = log_x(f, f_min, f_max, x0, w);
        let _ = writeln!(
            svg,
            r#"  <line x1="{x:.1}" y1="{y0:.1}" x2="{x:.1}" y2="{:.1}" stroke="{GRID}" stroke-width="1"/>"#,
            y0 + h
        );
        let _ = writeln!(
            svg,
            r#"  <text x="{x:.1}" y="{:.1}" fill="{MUTED}" font-size="11" text-anchor="middle">{lbl}</text>"#,
            y0 + h + 16.0
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_y_grid(
    svg: &mut String,
    y_min: f64,
    y_max: f64,
    step: f64,
    unit: &str,
    x0: f64,
    y0: f64,
    w: f64,
    h: f64,
) {
    let fractional = (step - step.round()).abs() > 1e-6;
    let mut v = (y_min / step).ceil() * step;
    while v <= y_max + 1e-6 {
        let v_clean = if v.abs() < 1e-6 { 0.0 } else { v };
        let y = lin_y(v_clean, y_min, y_max, y0, h);
        let zero_line = v_clean.abs() < 1e-6;
        let stroke = if zero_line { AXIS } else { GRID };
        let sw = if zero_line { "1.2" } else { "1" };
        let _ = writeln!(
            svg,
            r#"  <line x1="{x0:.1}" y1="{y:.1}" x2="{:.1}" y2="{y:.1}" stroke="{stroke}" stroke-width="{sw}"/>"#,
            x0 + w
        );
        let lbl = if fractional {
            format!("{v_clean:.1}{unit}")
        } else {
            format!("{v_clean:.0}{unit}")
        };
        let _ = writeln!(
            svg,
            r#"  <text x="{:.1}" y="{:.1}" fill="{MUTED}" font-size="11" text-anchor="end">{lbl}</text>"#,
            x0 - 8.0,
            y + 4.0
        );
        v += step;
    }
}

fn svg_header(w: usize, h: usize, title: &str, subtitle: &str) -> String {
    let mut s = String::with_capacity(8_192);
    let _ = writeln!(
        s,
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w} {h}" width="{w}" height="{h}" font-family="ui-sans-serif, system-ui, -apple-system, Segoe UI, Roboto, sans-serif">"#
    );
    let _ = writeln!(
        s,
        r#"  <rect width="{w}" height="{h}" fill="{BG}" rx="10"/>"#
    );
    let _ = writeln!(
        s,
        r#"  <text x="24" y="30" fill="{TEXT}" font-size="17" font-weight="700">{}</text>"#,
        svg_escape(title)
    );
    let _ = writeln!(
        s,
        r#"  <text x="24" y="49" fill="{MUTED}" font-size="12">{}</text>"#,
        svg_escape(subtitle)
    );
    s
}

/// 1. Final Speakers Frequency Response Curves (Bypass vs Final Corrected vs Adaptive Targets).
///
/// When `right_target_rel_db` is supplied and diverges from `left_target_rel_db` (e.g. asymmetric
/// omnidirectional sub-100 Hz bass targets), BOTH Left and Right target curves are rendered with
/// distinct dashes and a `100 Hz omni bass` vertical boundary line.
#[allow(clippy::too_many_arguments)]
pub fn render_frequency_response_svg(
    freqs_hz: &[f64],
    left_bypass_rel_db: &[f64],
    right_bypass_rel_db: &[f64],
    left_active_rel_db: &[f64],
    right_active_rel_db: &[f64],
    left_target_rel_db: &[f64],
    right_target_rel_db: Option<&[f64]>,
    crossover_markers_hz: &[(f64, String)],
    subtitle: &str,
) -> String {
    let (w, h) = (1040usize, 460usize);
    let (x0, y0, pw, ph) = (68.0, 74.0, 940.0, 326.0);
    let (f_min, f_max) = (20.0, 20_000.0);
    let (y_min, y_max) = (-24.0, 18.0);

    let mut svg = svg_header(
        w,
        h,
        "Final Speakers Frequency Response (Before vs After Room Correction)",
        subtitle,
    );
    let _ = writeln!(
        svg,
        r#"  <rect x="{x0}" y="{y0}" width="{pw}" height="{ph}" fill="{CANVAS}" stroke="{GRID}" rx="4"/>"#
    );

    let ticks = [
        (20.0, "20"),
        (30.0, "30"),
        (50.0, "50"),
        (70.0, "70"),
        (100.0, "100"),
        (200.0, "200"),
        (300.0, "300"),
        (500.0, "500"),
        (1_000.0, "1k"),
        (2_000.0, "2k"),
        (5_000.0, "5k"),
        (10_000.0, "10k"),
        (20_000.0, "20k"),
    ];
    draw_log_freq_grid(&mut svg, f_min, f_max, x0, y0, pw, ph, &ticks);
    draw_y_grid(&mut svg, y_min, y_max, 6.0, " dB", x0, y0, pw, ph);

    // Crossover & acoustic landmark vertical markers.
    for (f_m, label) in crossover_markers_hz {
        if *f_m >= f_min && *f_m <= f_max {
            let x = log_x(*f_m, f_min, f_max, x0, pw);
            let _ = writeln!(
                svg,
                r#"  <line x1="{x:.1}" y1="{y0:.1}" x2="{x:.1}" y2="{:.1}" stroke="{PURPLE}" stroke-width="1" stroke-dasharray="4,4" opacity="0.7"/>"#,
                y0 + ph
            );
            let _ = writeln!(
                svg,
                r#"  <text x="{:.1}" y="{:.1}" fill="{PURPLE}" font-size="10">{}</text>"#,
                x + 4.0,
                y0 + 14.0,
                svg_escape(label)
            );
        }
    }

    // Bypass curves (dashed, muted).
    let pts_lb = polyline_points(
        freqs_hz,
        left_bypass_rel_db,
        f_min,
        f_max,
        y_min,
        y_max,
        x0,
        y0,
        pw,
        ph,
    );
    let pts_rb = polyline_points(
        freqs_hz,
        right_bypass_rel_db,
        f_min,
        f_max,
        y_min,
        y_max,
        x0,
        y0,
        pw,
        ph,
    );
    let _ = writeln!(
        svg,
        r#"  <polyline fill="none" stroke="{CYAN}" stroke-width="1.3" stroke-dasharray="5,4" opacity="0.45" points="{pts_lb}"/>"#
    );
    let _ = writeln!(
        svg,
        r#"  <polyline fill="none" stroke="{ORANGE}" stroke-width="1.3" stroke-dasharray="5,4" opacity="0.45" points="{pts_rb}"/>"#
    );

    // Detect whether Left & Right have distinct targets below 100 Hz (omnidirectional bass split).
    let targets_diverge = right_target_rel_db.is_some_and(|rt| {
        left_target_rel_db
            .iter()
            .zip(rt.iter())
            .any(|(l, r)| (l - r).abs() > 0.35)
    });
    if targets_diverge {
        let x100 = log_x(100.0, f_min, f_max, x0, pw);
        let _ = writeln!(
            svg,
            r#"  <line x1="{x100:.1}" y1="{y0:.1}" x2="{x100:.1}" y2="{:.1}" stroke="{YELLOW}" stroke-width="1" stroke-dasharray="3,4" opacity="0.65"/>"#,
            y0 + ph
        );
        let _ = writeln!(
            svg,
            r#"  <text x="{:.1}" y="{:.1}" fill="{YELLOW}" font-size="10">100 Hz Omni Bass Split</text>"#,
            x100 + 4.0,
            y0 + ph - 8.0
        );
    }

    // Target curve(s).
    let pts_tl = polyline_points(
        freqs_hz,
        left_target_rel_db,
        f_min,
        f_max,
        y_min,
        y_max,
        x0,
        y0,
        pw,
        ph,
    );
    let _ = writeln!(
        svg,
        r#"  <polyline fill="none" stroke="{GREEN}" stroke-width="2.0" stroke-dasharray="7,3" opacity="0.9" points="{pts_tl}"/>"#
    );
    if targets_diverge && let Some(rt) = right_target_rel_db {
        let pts_tr = polyline_points(freqs_hz, rt, f_min, f_max, y_min, y_max, x0, y0, pw, ph);
        let _ = writeln!(
            svg,
            r#"  <polyline fill="none" stroke="{YELLOW}" stroke-width="2.0" stroke-dasharray="3,3" opacity="0.9" points="{pts_tr}"/>"#
        );
    }

    // Final corrected curves (crisp solid).
    let pts_la = polyline_points(
        freqs_hz,
        left_active_rel_db,
        f_min,
        f_max,
        y_min,
        y_max,
        x0,
        y0,
        pw,
        ph,
    );
    let pts_ra = polyline_points(
        freqs_hz,
        right_active_rel_db,
        f_min,
        f_max,
        y_min,
        y_max,
        x0,
        y0,
        pw,
        ph,
    );
    let _ = writeln!(
        svg,
        r#"  <polyline fill="none" stroke="{CYAN}" stroke-width="2.4" points="{pts_la}"/>"#
    );
    let _ = writeln!(
        svg,
        r#"  <polyline fill="none" stroke="{ORANGE}" stroke-width="2.4" points="{pts_ra}"/>"#
    );

    // Legend row at bottom.
    let ly = 442.0;
    let legend_items: Vec<(&str, &str, &str)> = if targets_diverge {
        vec![
            (CYAN, "", "Left Corrected"),
            (ORANGE, "", "Right Corrected"),
            (GREEN, r#"stroke-dasharray="6,3""#, "Left Target"),
            (YELLOW, r#"stroke-dasharray="3,3""#, "Right Target (<100Hz)"),
            (CYAN, r#"stroke-dasharray="4,4" opacity="0.55""#, "Left Raw"),
            (
                ORANGE,
                r#"stroke-dasharray="4,4" opacity="0.55""#,
                "Right Raw",
            ),
        ]
    } else {
        vec![
            (CYAN, "", "Left Corrected"),
            (ORANGE, "", "Right Corrected"),
            (GREEN, r#"stroke-dasharray="6,3""#, "Adaptive Target"),
            (
                CYAN,
                r#"stroke-dasharray="4,4" opacity="0.55""#,
                "Left Raw (Bypass)",
            ),
            (
                ORANGE,
                r#"stroke-dasharray="4,4" opacity="0.55""#,
                "Right Raw (Bypass)",
            ),
        ]
    };
    let step_x = 940.0 / (legend_items.len() as f64);
    for (idx, (color, dash, text)) in legend_items.iter().enumerate() {
        let lx = 68.0 + (idx as f64) * step_x;
        let _ = writeln!(
            svg,
            r#"  <line x1="{lx:.1}" y1="{:.1}" x2="{:.1}" y2="{:.1}" stroke="{color}" stroke-width="2.4" {dash}/>"#,
            ly - 4.0,
            lx + 20.0,
            ly - 4.0
        );
        let _ = writeln!(
            svg,
            r#"  <text x="{:.1}" y="{ly:.1}" fill="{TEXT}" font-size="11">{}</text>"#,
            lx + 25.0,
            svg_escape(text)
        );
    }

    svg.push_str("</svg>\n");
    svg
}

/// 2. Room Correction FIR Curve & Dampened Room Resonance Frequencies.
#[allow(clippy::too_many_arguments)]
pub fn render_correction_dampening_svg(
    freqs_hz: &[f64],
    left_corr_db: &[f64],
    right_corr_db: &[f64],
    left_inter_res_lift_db: &[f64],
    max_boost_cap_db: f64,
    dampened_markers: &[(f64, f64, String)],
    subtitle: &str,
) -> String {
    let (w, h) = (1040usize, 430usize);
    let (x0, y0, pw, ph) = (68.0, 74.0, 940.0, 296.0);
    let (f_min, f_max) = (20.0, 20_000.0);
    let (y_min, y_max) = (-20.0, 8.0);

    let mut svg = svg_header(
        w,
        h,
        "Room Correction FIR Filters & Dampened Room Resonances",
        subtitle,
    );
    let _ = writeln!(
        svg,
        r#"  <rect x="{x0}" y="{y0}" width="{pw}" height="{ph}" fill="{CANVAS}" stroke="{GRID}" rx="4"/>"#
    );

    let ticks = [
        (20.0, "20"),
        (30.0, "30"),
        (50.0, "50"),
        (70.0, "70"),
        (100.0, "100"),
        (200.0, "200"),
        (500.0, "500"),
        (1_000.0, "1k"),
        (2_000.0, "2k"),
        (5_000.0, "5k"),
        (10_000.0, "10k"),
        (20_000.0, "20k"),
    ];
    draw_log_freq_grid(&mut svg, f_min, f_max, x0, y0, pw, ph, &ticks);
    draw_y_grid(&mut svg, y_min, y_max, 4.0, " dB", x0, y0, pw, ph);

    // Highlight inter-resonance target lift arch (emerald fill above 0 dB).
    let zero_y = lin_y(0.0, y_min, y_max, y0, ph);
    let mut lift_poly = String::new();
    let mut has_lift = false;
    for (i, &f) in freqs_hz.iter().enumerate() {
        let lv = left_inter_res_lift_db.get(i).copied().unwrap_or(0.0);
        if lv > 0.05 && f >= f_min && f <= f_max {
            let x = log_x(f, f_min, f_max, x0, pw);
            let y = lin_y(lv, y_min, y_max, y0, ph);
            if !has_lift {
                let _ = write!(lift_poly, "{x:.1},{zero_y:.1} ");
                has_lift = true;
            }
            let _ = write!(lift_poly, "{x:.1},{y:.1} ");
        } else if has_lift {
            let x = log_x(f, f_min, f_max, x0, pw);
            let _ = write!(lift_poly, "{x:.1},{zero_y:.1} ");
            break;
        }
    }
    if has_lift {
        let _ = writeln!(
            svg,
            r#"  <polygon fill="{GREEN}" opacity="0.22" points="{lift_poly}"/>"#
        );
    }

    // Boost ceiling line.
    let cap_y = lin_y(max_boost_cap_db, y_min, y_max, y0, ph);
    let _ = writeln!(
        svg,
        r#"  <line x1="{x0:.1}" y1="{cap_y:.1}" x2="{:.1}" y2="{cap_y:.1}" stroke="{YELLOW}" stroke-width="1.2" stroke-dasharray="5,4"/>"#,
        x0 + pw
    );
    let _ = writeln!(
        svg,
        r#"  <text x="{:.1}" y="{:.1}" fill="{YELLOW}" font-size="10" text-anchor="end">C3 Boost Cap (+{max_boost_cap_db:.1} dB)</text>"#,
        x0 + pw - 6.0,
        cap_y - 4.0
    );

    // FIR curves.
    let pts_l = polyline_points(
        freqs_hz,
        left_corr_db,
        f_min,
        f_max,
        y_min,
        y_max,
        x0,
        y0,
        pw,
        ph,
    );
    let pts_r = polyline_points(
        freqs_hz,
        right_corr_db,
        f_min,
        f_max,
        y_min,
        y_max,
        x0,
        y0,
        pw,
        ph,
    );
    let _ = writeln!(
        svg,
        r#"  <polyline fill="none" stroke="{CYAN}" stroke-width="2.2" points="{pts_l}"/>"#
    );
    let _ = writeln!(
        svg,
        r#"  <polyline fill="none" stroke="{ORANGE}" stroke-width="2.2" points="{pts_r}"/>"#
    );

    // Dampened room resonance markers with collision-free horizontal & vertical label placement.
    let mut placed_labels: Vec<(f64, f64)> = Vec::new();
    let mut drawn = 0usize;
    for (f_hz, cut_db, label) in dampened_markers {
        if *f_hz < f_min || *f_hz > f_max || drawn >= 8 {
            continue;
        }
        let x = log_x(*f_hz, f_min, f_max, x0, pw);
        let y = lin_y(*cut_db, y_min, y_max, y0, ph);
        // Skip duplicate marker drops within 18 px horizontally so pins stay crisp.
        if placed_labels.iter().any(|&(px, _)| (px - x).abs() < 18.0) {
            continue;
        }
        let _ = writeln!(
            svg,
            r#"  <line x1="{x:.1}" y1="{zero_y:.1}" x2="{x:.1}" y2="{y:.1}" stroke="{RED}" stroke-width="1.2" stroke-dasharray="3,2" opacity="0.8"/>"#
        );
        let _ = writeln!(
            svg,
            r#"  <circle cx="{x:.1}" cy="{y:.1}" r="3.5" fill="{RED}"/>"#
        );
        // Find a non-overlapping y slot for the text badge (92 px width × 13 px height).
        let mut ty = (y + 14.0).min(y0 + ph - 6.0);
        for candidate in [
            (y + 14.0).min(y0 + ph - 6.0),
            (y - 8.0).max(y0 + 14.0),
            (y + 27.0).min(y0 + ph - 6.0),
            (y - 21.0).max(y0 + 14.0),
            (y0 + ph - 8.0),
            (y0 + 26.0),
        ] {
            let collides = placed_labels
                .iter()
                .any(|&(px, py)| (px - x).abs() < 96.0 && (py - candidate).abs() < 13.0);
            if !collides {
                ty = candidate;
                break;
            }
        }
        let lx = x.clamp(x0 + 48.0, x0 + pw - 48.0);
        placed_labels.push((lx, ty));
        let _ = writeln!(
            svg,
            r#"  <rect x="{:.1}" y="{:.1}" width="92" height="13" fill="{CANVAS}" fill-opacity="0.82" rx="2"/>"#,
            lx - 46.0,
            ty - 10.0
        );
        let _ = writeln!(
            svg,
            r#"  <text x="{lx:.1}" y="{ty:.1}" fill="{RED}" font-size="9.5" text-anchor="middle">{}</text>"#,
            svg_escape(label)
        );
        drawn += 1;
    }

    let ly = 412.0;
    for (idx, (color, text)) in [
        (CYAN, "Left FIR Filter (dB)"),
        (ORANGE, "Right FIR Filter (dB)"),
        (RED, "Dampened Room Resonances (Cut)"),
        (GREEN, "Inter-Resonance Valley Lift"),
    ]
    .iter()
    .enumerate()
    {
        let lx = 70.0 + (idx as f64) * 235.0;
        let _ = writeln!(
            svg,
            r#"  <line x1="{lx:.1}" y1="{:.1}" x2="{:.1}" y2="{:.1}" stroke="{color}" stroke-width="2.6"/>"#,
            ly - 4.0,
            lx + 24.0,
            ly - 4.0
        );
        let _ = writeln!(
            svg,
            r#"  <text x="{:.1}" y="{ly:.1}" fill="{TEXT}" font-size="11">{}</text>"#,
            lx + 30.0,
            svg_escape(text)
        );
    }

    svg.push_str("</svg>\n");
    svg
}

/// 3. Harmonic Distortion Plot (2nd Harmonic H2, 3rd Harmonic H3, THD & Noise Floor in dBc / %).
pub fn render_distortion_h2_h3_svg(
    left_dist: Option<&HarmonicDistortion>,
    right_dist: Option<&HarmonicDistortion>,
    subtitle: &str,
) -> String {
    let (w, h) = (1080usize, 460usize);
    let mut svg = svg_header(
        w,
        h,
        "Harmonic Distortion Analysis (2nd Harmonic H2, 3rd Harmonic H3 & THD)",
        subtitle,
    );

    let panels = [
        ("Left Speaker (H2 / H3 / THD, dBc)", left_dist, 68.0),
        ("Right Speaker (H2 / H3 / THD, dBc)", right_dist, 578.0),
    ];
    let (pw, ph, y0) = (464.0, 310.0, 86.0);
    let (f_min, f_max) = (30.0, 10_000.0);
    let (y_min, y_max) = (-80.0, -10.0); // -20 dBc = 10%, -40 dBc = 1%, -60 dBc = 0.1%, -80 dBc = 0.01%

    let ticks = [
        (30.0, "30"),
        (50.0, "50"),
        (100.0, "100"),
        (200.0, "200"),
        (500.0, "500"),
        (1_000.0, "1k"),
        (2_000.0, "2k"),
        (5_000.0, "5k"),
        (10_000.0, "10k"),
    ];

    for (title, dist_opt, x0) in panels {
        let _ = writeln!(
            svg,
            r#"  <text x="{x0:.1}" y="{:.1}" fill="{TEXT}" font-size="12" font-weight="600">{}</text>"#,
            y0 - 8.0,
            svg_escape(title)
        );
        let _ = writeln!(
            svg,
            r#"  <rect x="{x0:.1}" y="{y0:.1}" width="{pw:.1}" height="{ph:.1}" fill="{CANVAS}" stroke="{GRID}" rx="4"/>"#
        );
        draw_log_freq_grid(&mut svg, f_min, f_max, x0, y0, pw, ph, &ticks);
        draw_y_grid(&mut svg, y_min, y_max, 10.0, " dB", x0, y0, pw, ph);

        // Percentage reference annotations on right edge of each panel (-20=10%, -40=1%, -60=0.1%).
        for &(dbc, pct) in &[(-20.0, "10%"), (-40.0, "1%"), (-60.0, "0.1%")] {
            let y = lin_y(dbc, y_min, y_max, y0, ph);
            let _ = writeln!(
                svg,
                r#"  <text x="{:.1}" y="{:.1}" fill="{MUTED}" font-size="9" text-anchor="end">{pct}</text>"#,
                x0 + pw - 4.0,
                y - 3.0
            );
        }

        if let Some(d) = dist_opt {
            let n = d.freqs_hz.len();
            let mut h2_dbc = Vec::with_capacity(n);
            let mut h3_dbc = Vec::with_capacity(n);
            let mut thd_dbc = Vec::with_capacity(n);
            let mut nf_dbc = Vec::with_capacity(n);
            for i in 0..n {
                let fund = d.fundamental_spl_db.get(i).copied().unwrap_or(0.0);
                let h2 = d.harmonic_dbc(2, i).unwrap_or(-100.0).clamp(y_min, y_max);
                let h3 = d.harmonic_dbc(3, i).unwrap_or(-100.0).clamp(y_min, y_max);
                let thd = d.thd_dbc(i).unwrap_or(-100.0).clamp(y_min, y_max);
                let nf = (d.noise_floor_spl_db.get(i).copied().unwrap_or(-120.0) - fund)
                    .clamp(y_min, y_max);
                h2_dbc.push(h2);
                h3_dbc.push(h3);
                thd_dbc.push(thd);
                nf_dbc.push(nf);
            }
            let p_nf = polyline_points(
                &d.freqs_hz,
                &nf_dbc,
                f_min,
                f_max,
                y_min,
                y_max,
                x0,
                y0,
                pw,
                ph,
            );
            let p_h2 = polyline_points(
                &d.freqs_hz,
                &h2_dbc,
                f_min,
                f_max,
                y_min,
                y_max,
                x0,
                y0,
                pw,
                ph,
            );
            let p_h3 = polyline_points(
                &d.freqs_hz,
                &h3_dbc,
                f_min,
                f_max,
                y_min,
                y_max,
                x0,
                y0,
                pw,
                ph,
            );
            let p_thd = polyline_points(
                &d.freqs_hz,
                &thd_dbc,
                f_min,
                f_max,
                y_min,
                y_max,
                x0,
                y0,
                pw,
                ph,
            );
            let _ = writeln!(
                svg,
                r#"  <polyline fill="none" stroke="{AXIS}" stroke-width="1.2" stroke-dasharray="3,3" points="{p_nf}"/>"#
            );
            let _ = writeln!(
                svg,
                r#"  <polyline fill="none" stroke="{CYAN}" stroke-width="2.1" points="{p_h2}"/>"#
            );
            let _ = writeln!(
                svg,
                r#"  <polyline fill="none" stroke="{RED}" stroke-width="2.1" points="{p_h3}"/>"#
            );
            let _ = writeln!(
                svg,
                r#"  <polyline fill="none" stroke="{YELLOW}" stroke-width="1.6" stroke-dasharray="6,3" points="{p_thd}"/>"#
            );
        } else {
            let _ = writeln!(
                svg,
                r#"  <text x="{:.1}" y="{:.1}" fill="{MUTED}" font-size="13" text-anchor="middle">No harmonic distortion spectrum in input</text>"#,
                x0 + pw * 0.5,
                y0 + ph * 0.5
            );
        }
    }

    let ly = 442.0;
    for (idx, (color, dash, text)) in [
        (CYAN, "", "2nd Harmonic (H2, even)"),
        (RED, "", "3rd Harmonic (H3, odd)"),
        (
            YELLOW,
            r#"stroke-dasharray="6,3""#,
            "Total Harmonic Distortion (THD)",
        ),
        (AXIS, r#"stroke-dasharray="3,3""#, "Measurement Noise Floor"),
    ]
    .iter()
    .enumerate()
    {
        let lx = 70.0 + (idx as f64) * 255.0;
        let _ = writeln!(
            svg,
            r#"  <line x1="{lx:.1}" y1="{:.1}" x2="{:.1}" y2="{:.1}" stroke="{color}" stroke-width="2.4" {dash}/>"#,
            ly - 4.0,
            lx + 24.0,
            ly - 4.0
        );
        let _ = writeln!(
            svg,
            r#"  <text x="{:.1}" y="{ly:.1}" fill="{TEXT}" font-size="11">{}</text>"#,
            lx + 30.0,
            svg_escape(text)
        );
    }

    svg.push_str("</svg>\n");
    svg
}

/// 4. 3D Isometric Cumulative Spectral Decay (CSD) Room Waterfall Plot.
///
/// Supports 2-panel (Left vs Right) or 4-panel 2×2 (Raw Bypass vs Corrected for both L & R!).
#[allow(clippy::too_many_arguments)]
pub fn render_csd_waterfall_svg(
    waterfall_left: &WaterfallMatrix,
    waterfall_right: &WaterfallMatrix,
    waterfall_left_raw: Option<&WaterfallMatrix>,
    waterfall_right_raw: Option<&WaterfallMatrix>,
    left_label: &str,
    right_label: &str,
    dampened_left: &[FusedRoomResonance],
    dampened_right: &[FusedRoomResonance],
    subtitle: &str,
) -> String {
    let has_raw = waterfall_left_raw.is_some() && waterfall_right_raw.is_some();
    let (w, h) = if has_raw {
        (1120usize, 880usize)
    } else {
        (1120usize, 490usize)
    };
    let mut svg = svg_header(
        w,
        h,
        "Room Cumulative Spectral Decay (CSD) Waterfall (20 Hz – 500 Hz, 0 – 350 ms)",
        subtitle,
    );

    let mut panels: Vec<(&str, &WaterfallMatrix, &[FusedRoomResonance], f64, f64)> = Vec::new();
    if let (Some(wf_lr), Some(wf_rr)) = (waterfall_left_raw, waterfall_right_raw) {
        panels.push((
            "Left Speaker — Raw Room (Bypass)",
            wf_lr,
            dampened_left,
            36.0,
            68.0,
        ));
        panels.push((left_label, waterfall_left, dampened_left, 576.0, 68.0));
        panels.push((
            "Right Speaker — Raw Room (Bypass)",
            wf_rr,
            dampened_right,
            36.0,
            472.0,
        ));
        panels.push((right_label, waterfall_right, dampened_right, 576.0, 472.0));
    } else {
        panels.push((left_label, waterfall_left, dampened_left, 36.0, 68.0));
        panels.push((right_label, waterfall_right, dampened_right, 576.0, 68.0));
    }

    let colors = [
        "#58a6ff", "#669df6", "#7993ee", "#8e88e5", "#a37df9", "#b874ee", "#cc6ee0", "#de6dc9",
        "#ee70b0", "#f77895", "#fb7d7d", "#ff8b6b",
    ];

    for (title, wf, resonances, px0, py0) in panels {
        let pw = 508.0;
        let ph = 388.0;
        let base_x = px0 + 48.0;
        let plot_w = 356.0;
        let base_y = py0 + 354.0;
        let depth_dx = 50.0;
        let depth_dy = 120.0;
        let z_height = 186.0; // 48 dB vertical amplitude span
        let (f_min, f_max) = (
            wf.freqs_hz.first().copied().unwrap_or(20.0),
            wf.freqs_hz.last().copied().unwrap_or(500.0),
        );
        let (db_min, db_max) = (-48.0, 0.0);

        let _ = writeln!(
            svg,
            r#"  <rect x="{px0:.1}" y="{py0:.1}" width="{pw:.1}" height="{ph:.1}" fill="{CANVAS}" stroke="{GRID}" rx="6"/>"#
        );
        let _ = writeln!(
            svg,
            r#"  <text x="{:.1}" y="{:.1}" fill="{TEXT}" font-size="13" font-weight="600">{}</text>"#,
            px0 + 14.0,
            py0 + 21.0,
            svg_escape(title)
        );

        // Left vertical dB scale reference on front slice.
        for &(db, lbl) in &[(0.0, "0dB"), (-24.0, "-24"), (-48.0, "-48")] {
            let amp_t = (db - db_min) / (db_max - db_min);
            let y = base_y - amp_t * z_height;
            let _ = writeln!(
                svg,
                r#"  <text x="{:.1}" y="{:.1}" fill="{MUTED}" font-size="9" text-anchor="end">{lbl}</text>"#,
                base_x - 6.0,
                y + 3.0
            );
        }

        // RPT8: guard malformed or empty waterfall matrices cleanly instead of panicking.
        if wf.freqs_hz.len() < 2 || wf.slices_db.is_empty() || wf.times_ms.is_empty() {
            let _ = writeln!(
                svg,
                r#"  <text x="{:.1}" y="{:.1}" fill="{MUTED}" font-size="12" text-anchor="middle">No waterfall data available</text>"#,
                px0 + pw * 0.5,
                py0 + ph * 0.5
            );
            continue;
        }

        let n_slices = wf.slices_db.len().min(wf.times_ms.len()).max(1);
        for s_idx in 0..n_slices {
            let slice = &wf.slices_db[s_idx];
            let n_bins = wf.freqs_hz.len().min(slice.len());
            if n_bins < 2 {
                continue;
            }
            let depth_t = if n_slices > 1 {
                1.0 - (s_idx as f64) / ((n_slices - 1) as f64)
            } else {
                0.0
            };
            let ox = base_x + depth_t * depth_dx;
            let floor_y = base_y - depth_t * depth_dy;
            let color = colors[(s_idx * (colors.len() - 1)) / n_slices.saturating_sub(1).max(1)];

            let mut poly = String::with_capacity(2048);
            let mut line = String::with_capacity(2048);
            let first_x = log_x(wf.freqs_hz[0], f_min, f_max, ox, plot_w);
            let last_x = log_x(wf.freqs_hz[n_bins - 1], f_min, f_max, ox, plot_w);
            let _ = write!(poly, "{first_x:.1},{floor_y:.1} ");

            for i in 0..n_bins {
                let f = wf.freqs_hz[i];
                let db = if slice[i].is_finite() {
                    slice[i].clamp(db_min, db_max)
                } else {
                    db_min
                };
                let amp_t = (db - db_min) / (db_max - db_min);
                let x = log_x(f, f_min, f_max, ox, plot_w);
                let y = floor_y - amp_t * z_height;
                let _ = write!(poly, "{x:.1},{y:.1} ");
                let _ = write!(line, "{x:.1},{y:.1} ");
            }
            let _ = write!(poly, "{last_x:.1},{floor_y:.1}");

            let _ = writeln!(
                svg,
                r#"  <polygon points="{poly}" fill="{CANVAS}" fill-opacity="0.90"/>"#
            );
            let _ = writeln!(
                svg,
                r#"  <polyline points="{line}" fill="none" stroke="{color}" stroke-width="1.6"/>"#
            );

            if s_idx == 0 || s_idx == n_slices / 2 || s_idx == n_slices - 1 {
                let t_ms = wf.times_ms[s_idx];
                let _ = writeln!(
                    svg,
                    r#"  <text x="{:.1}" y="{:.1}" fill="{MUTED}" font-size="9">{t_ms:.0}ms</text>"#,
                    last_x + 6.0,
                    floor_y + 3.0
                );
            }
        }

        for &(f, lbl) in &[
            (20.0, "20"),
            (30.0, "30"),
            (50.0, "50"),
            (75.0, "75"),
            (100.0, "100"),
            (150.0, "150"),
            (200.0, "200"),
            (300.0, "300"),
            (500.0, "500Hz"),
        ] {
            if f >= f_min * 0.98 && f <= f_max * 1.02 {
                let x = log_x(f, f_min, f_max, base_x, plot_w);
                let _ = writeln!(
                    svg,
                    r#"  <line x1="{x:.1}" y1="{base_y:.1}" x2="{x:.1}" y2="{:.1}" stroke="{AXIS}" stroke-width="1"/>"#,
                    base_y + 5.0
                );
                let _ = writeln!(
                    svg,
                    r#"  <text x="{x:.1}" y="{:.1}" fill="{MUTED}" font-size="10" text-anchor="middle">{lbl}</text>"#,
                    base_y + 18.0
                );
            }
        }

        // Annotate top well-separated detected room resonance frequencies at top of panel.
        let mut badge_xs: Vec<f64> = Vec::new();
        for r in resonances
            .iter()
            .filter(|r| r.freq_hz >= f_min && r.freq_hz <= f_max)
        {
            if badge_xs.len() >= 4 {
                break;
            }
            let x = log_x(r.freq_hz, f_min, f_max, base_x + depth_dx, plot_w);
            if badge_xs.iter().any(|&px| (px - x).abs() < 38.0) {
                continue;
            }
            badge_xs.push(x);
            let _ = writeln!(
                svg,
                r#"  <text x="{x:.1}" y="{:.1}" fill="{RED}" font-size="10" text-anchor="middle">{:.0}Hz</text>"#,
                py0 + 38.0,
                r.freq_hz
            );
        }
    }

    svg.push_str("</svg>\n");
    svg
}

/// 5. Crossover Phase & Excess Group Delay (3-Way Left & 2-Way Right, Before vs After).
#[allow(clippy::too_many_arguments)]
pub fn render_crossover_phase_gd_svg(
    freqs_hz: &[f64],
    left_gd_before_ms: &[f64],
    right_gd_before_ms: &[f64],
    left_gd_after_ms: &[f64],
    right_gd_after_ms: &[f64],
    xo_markers_hz: &[(f64, String)],
    subtitle: &str,
) -> String {
    let (w, h) = (1040usize, 420usize);
    let (x0, y0, pw, ph) = (68.0, 74.0, 940.0, 286.0);
    let (f_min, f_max) = (40.0, 12_000.0);
    let (y_min, y_max) = (-1.0, 3.0);

    let mut svg = svg_header(
        w,
        h,
        "Direct-Sound Crossover Excess Group Delay (Before vs After Phase Linearization)",
        subtitle,
    );
    let _ = writeln!(
        svg,
        r#"  <rect x="{x0}" y="{y0}" width="{pw}" height="{ph}" fill="{CANVAS}" stroke="{GRID}" rx="4"/>"#
    );

    let ticks = [
        (40.0, "40"),
        (60.0, "60"),
        (100.0, "100"),
        (200.0, "200"),
        (300.0, "300"),
        (500.0, "500"),
        (1_000.0, "1k"),
        (2_000.0, "2k"),
        (3_000.0, "3k"),
        (5_000.0, "5k"),
        (10_000.0, "10k"),
    ];
    draw_log_freq_grid(&mut svg, f_min, f_max, x0, y0, pw, ph, &ticks);
    draw_y_grid(&mut svg, y_min, y_max, 0.5, " ms", x0, y0, pw, ph);

    for (f_m, lbl) in xo_markers_hz {
        if *f_m >= f_min && *f_m <= f_max {
            let x = log_x(*f_m, f_min, f_max, x0, pw);
            let _ = writeln!(
                svg,
                r#"  <line x1="{x:.1}" y1="{y0:.1}" x2="{x:.1}" y2="{:.1}" stroke="{PURPLE}" stroke-width="1.2" stroke-dasharray="4,4"/>"#,
                y0 + ph
            );
            let _ = writeln!(
                svg,
                r#"  <text x="{:.1}" y="{:.1}" fill="{PURPLE}" font-size="10">{}</text>"#,
                x + 4.0,
                y0 + 14.0,
                svg_escape(lbl)
            );
        }
    }

    let p_lb = polyline_points(
        freqs_hz,
        left_gd_before_ms,
        f_min,
        f_max,
        y_min,
        y_max,
        x0,
        y0,
        pw,
        ph,
    );
    let p_rb = polyline_points(
        freqs_hz,
        right_gd_before_ms,
        f_min,
        f_max,
        y_min,
        y_max,
        x0,
        y0,
        pw,
        ph,
    );
    let p_la = polyline_points(
        freqs_hz,
        left_gd_after_ms,
        f_min,
        f_max,
        y_min,
        y_max,
        x0,
        y0,
        pw,
        ph,
    );
    let p_ra = polyline_points(
        freqs_hz,
        right_gd_after_ms,
        f_min,
        f_max,
        y_min,
        y_max,
        x0,
        y0,
        pw,
        ph,
    );
    let _ = writeln!(
        svg,
        r#"  <polyline fill="none" stroke="{CYAN}" stroke-width="1.4" stroke-dasharray="5,4" opacity="0.50" points="{p_lb}"/>"#
    );
    let _ = writeln!(
        svg,
        r#"  <polyline fill="none" stroke="{ORANGE}" stroke-width="1.4" stroke-dasharray="5,4" opacity="0.50" points="{p_rb}"/>"#
    );
    let _ = writeln!(
        svg,
        r#"  <polyline fill="none" stroke="{CYAN}" stroke-width="2.4" points="{p_la}"/>"#
    );
    let _ = writeln!(
        svg,
        r#"  <polyline fill="none" stroke="{ORANGE}" stroke-width="2.4" points="{p_ra}"/>"#
    );

    let ly = 402.0;
    for (idx, (color, dash, text)) in [
        (CYAN, "", "Left Corrected Excess GD"),
        (ORANGE, "", "Right Corrected Excess GD"),
        (
            CYAN,
            r#"stroke-dasharray="5,4" opacity="0.55""#,
            "Left Raw (Bypass)",
        ),
        (
            ORANGE,
            r#"stroke-dasharray="5,4" opacity="0.55""#,
            "Right Raw (Bypass)",
        ),
    ]
    .iter()
    .enumerate()
    {
        let lx = 70.0 + (idx as f64) * 235.0;
        let _ = writeln!(
            svg,
            r#"  <line x1="{lx:.1}" y1="{:.1}" x2="{:.1}" y2="{:.1}" stroke="{color}" stroke-width="2.4" {dash}/>"#,
            ly - 4.0,
            lx + 24.0,
            ly - 4.0
        );
        let _ = writeln!(
            svg,
            r#"  <text x="{:.1}" y="{ly:.1}" fill="{TEXT}" font-size="11">{}</text>"#,
            lx + 30.0,
            svg_escape(text)
        );
    }

    svg.push_str("</svg>\n");
    svg
}
