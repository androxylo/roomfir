// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Reverse-polarity null-test pairing, metrics extraction, shape classification, and
//! alignment-dependent interpretation (§6.4).

use crate::analysis::smoothing::smooth_fractional_octave;
use crate::xover::digest::{compute_and_store_digest, load_curves, load_digest, save_digest};
use crate::xover::ingest::{list_measurements, load_measurement_meta};
use crate::xover::schema::{
    AuthorKind, BandVerdict, CurvesTable, MeasurementKind, NullTestSummary, ReverseSumShape, Side,
    XoMeasurementMeta, XoProject,
};
use crate::xover::store::XoProjectStore;

/// Evaluate a reverse-polarity null measurement (`null_reverse`), automatically pairing it with
/// a matching `summed`/`pair_sum` (`S`) if present, updating its digest, and returning the
/// [`NullTestSummary`] (§6.4).
pub fn evaluate_null_test(
    store: &XoProjectStore,
    null_measurement_id: &str,
    paired_sum_override: Option<&str>,
    actor: AuthorKind,
) -> Result<NullTestSummary, String> {
    let project = store.load_project()?;
    let null_meta = load_measurement_meta(store, null_measurement_id)?;
    if null_meta.kind != MeasurementKind::NullReverse {
        return Err(format!(
            "measurement '{}' has kind {:?}, expected 'null_reverse'",
            null_meta.id, null_meta.kind
        ));
    }
    let xo_id = null_meta
        .crossover
        .as_deref()
        .ok_or_else(|| format!("null_reverse '{}' missing crossover id", null_meta.id))?;
    let xo = project
        .crossovers
        .iter()
        .find(|x| x.id == xo_id)
        .ok_or_else(|| format!("unknown crossover '{xo_id}'"))?;

    // Ensure digest & curves exist for null measurement
    let _ = compute_and_store_digest(store, null_measurement_id, false, actor)?;
    let null_curves = load_curves(store, null_measurement_id)?;
    let null_digest = load_digest(store, null_measurement_id)?;

    // Locate paired design-sum measurement `S` (same side, state, position, compatible ways)
    let sum_meta: Option<XoMeasurementMeta> = match paired_sum_override {
        Some(sid) => Some(load_measurement_meta(store, sid)?),
        None => find_paired_sum(store, &null_meta)?,
    };

    let (sum_curves_opt, paired_sum_id) = match &sum_meta {
        Some(sm) => {
            let _ = compute_and_store_digest(store, &sm.id, false, actor)?;
            (Some(load_curves(store, &sm.id)?), Some(sm.id.clone()))
        }
        None => (None, None),
    };

    let mut summary = compute_null_metrics(
        &null_curves,
        sum_curves_opt.as_ref(),
        xo,
        &null_meta,
        sum_meta.as_ref(),
        &project,
        null_digest.quality.gate_valid_above_hz,
    )?;
    summary.paired_sum = paired_sum_id;

    // Persist into the null measurement's digest and update its xo band evaluation
    let mut updated = load_digest(store, null_measurement_id)?;
    updated.null_test = Some(summary.clone());
    let target_band_name = format!("xo:{xo_id}");
    for band in &mut updated.evaluation.bands {
        if band.name == target_band_name {
            band.metrics.null_depth_db = Some(summary.null_depth_db);
            band.verdict = if summary.quadrature_expected {
                match summary.meets_target {
                    Some(true) => BandVerdict::Good,
                    Some(false) => BandVerdict::NeedsWork,
                    None => BandVerdict::Acceptable,
                }
            } else {
                match summary.meets_target {
                    Some(true) => BandVerdict::Good,
                    Some(false) if summary.null_depth_db <= -12.0 => BandVerdict::NeedsWork,
                    Some(false) => BandVerdict::Bad,
                    None => BandVerdict::Acceptable,
                }
            };
        }
    }
    updated.evaluation.summary = if summary.quadrature_expected {
        format!(
            "Quadrature crossover {} (BW odd-order): N-S at {:.0} Hz = {:.1} dB (expected ~0 dB; no deep null expected).",
            xo_id, summary.null_freq_hz, summary.null_depth_db
        )
    } else {
        format!(
            "Reverse null at {:.0} Hz ({:+.2} oct vs {:.0} Hz target), {:.1} dB deep (~{:.1} deg equiv phase error, shape {:?}).",
            summary.null_freq_hz,
            summary.null_offset_oct,
            xo.target_hz,
            summary.null_depth_db,
            summary.equiv_phase_error_deg,
            summary.shape
        )
    };
    save_digest(store, &updated)?;

    Ok(summary)
}

/// Find the best matching `summed` or `pair_sum` for a `null_reverse` measurement.
pub fn find_paired_sum(
    store: &XoProjectStore,
    null_meta: &XoMeasurementMeta,
) -> Result<Option<XoMeasurementMeta>, String> {
    let all = list_measurements(store)?;
    let mut candidates: Vec<XoMeasurementMeta> = all
        .into_iter()
        .filter(|m| {
            m.side == null_meta.side
                && m.state == null_meta.state
                && m.position == null_meta.position
                && ((m.kind == MeasurementKind::PairSum && m.crossover == null_meta.crossover)
                    || (m.kind == MeasurementKind::Summed
                        && null_meta
                            .active_ways
                            .iter()
                            .all(|w| m.active_ways.contains(w))))
        })
        .collect();
    // Prefer exact pair_sum over summed, then most recent ID
    candidates.sort_by(|a, b| {
        let rank = |k: MeasurementKind| if k == MeasurementKind::PairSum { 0 } else { 1 };
        rank(a.kind).cmp(&rank(b.kind)).then_with(|| b.id.cmp(&a.id))
    });
    Ok(candidates.into_iter().next())
}

/// Core null-test math operating on 1/24-oct smoothed curves within `[fx/2 .. 2*fx]` (§6.4).
pub fn compute_null_metrics(
    null_curves: &CurvesTable,
    sum_curves: Option<&CurvesTable>,
    xo: &crate::xover::schema::CrossoverPoint,
    null_meta: &XoMeasurementMeta,
    sum_meta: Option<&XoMeasurementMeta>,
    project: &XoProject,
    gate_valid_above_hz: f64,
) -> Result<NullTestSummary, String> {
    let freqs: Vec<f64> = null_curves.rows.iter().map(|r| r.freq_hz).collect();
    let n_raw: Vec<f64> = null_curves.rows.iter().map(|r| r.spl_db).collect();
    let n_s24 = smooth_fractional_octave(&freqs, &n_raw, 1.0 / 24.0)?;

    let s_s24 = match sum_curves {
        Some(sc) if sc.rows.len() == null_curves.rows.len() => {
            let s_raw: Vec<f64> = sc.rows.iter().map(|r| r.spl_db).collect();
            Some(smooth_fractional_octave(&freqs, &s_raw, 1.0 / 24.0)?)
        }
        _ => None,
    };

    let xo_lo = xo.target_hz * 0.5;
    let xo_hi = xo.target_hz * 2.0;
    let idxs: Vec<usize> = freqs
        .iter()
        .enumerate()
        .filter(|&(i, &f)| null_curves.rows[i].valid && f >= xo_lo && f <= xo_hi)
        .map(|(i, _)| i)
        .collect();
    if idxs.len() < 5 {
        return Err(format!(
            "insufficient valid bins in xo:{} band ({:.0}-{:.0} Hz) for null test",
            xo.id, xo_lo, xo_hi
        ));
    }

    // Difference curve: N_dB - S_dB (or N_dB relative to its own band edge reference if no S)
    let diff_db: Vec<f64> = if let Some(ref s) = s_s24 {
        (0..freqs.len()).map(|i| n_s24[i] - s[i]).collect()
    } else {
        // Fallback reference: median of N at band edges
        let edge_ref = 0.5 * (n_s24[idxs[0]] + n_s24[*idxs.last().unwrap()]);
        (0..freqs.len()).map(|i| n_s24[i] - edge_ref).collect()
    };

    let quadrature_expected = is_quadrature_alignment(xo.alignment_intent.as_deref());
    let is_custom = xo
        .alignment_intent
        .as_deref()
        .map(|s| s.eq_ignore_ascii_case("custom"))
        .unwrap_or(false);

    // Find global minimum of diff_db in the xo band
    let (min_pos, &min_idx) = idxs
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| diff_db[**a].total_cmp(&diff_db[**b]))
        .unwrap();

    // Parabolic sub-bin refinement when interior
    let (null_freq_hz, null_depth_db) = if min_pos > 0 && min_pos + 1 < idxs.len() {
        let i = min_idx;
        let y0 = diff_db[i - 1];
        let y1 = diff_db[i];
        let y2 = diff_db[i + 1];
        let denom = y0 - 2.0 * y1 + y2;
        if denom > 1e-12 {
            let delta = (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5);
            let f_ref = freqs[i] * 2.0_f64.powf(delta / 48.0);
            let d_ref = y1 - 0.25 * (y0 - y2) * delta;
            (f_ref, d_ref)
        } else {
            (freqs[i], diff_db[i])
        }
    } else {
        (freqs[min_idx], diff_db[min_idx])
    };

    // Contiguous width where diff_db <= -10 dB around min_idx
    let mut lo_i = min_idx;
    while lo_i > idxs[0] && diff_db[lo_i - 1] <= -10.0 {
        lo_i -= 1;
    }
    let mut hi_i = min_idx;
    while hi_i < *idxs.last().unwrap() && diff_db[hi_i + 1] <= -10.0 {
        hi_i += 1;
    }
    let null_width_oct = if diff_db[min_idx] <= -10.0 {
        (freqs[hi_i] / freqs[lo_i]).log2().max(0.0)
    } else {
        0.0
    };

    let null_offset_oct = (null_freq_hz / xo.target_hz).log2();

    // Invert r = 1 formula: |N|/|S| = tan(Δφ/2) => Δφ = 2 * atan(10^(depth/20))
    let ratio = 10.0_f64.powf(null_depth_db.min(0.0) / 20.0);
    let equiv_phase_error_deg = 2.0 * ratio.atan().to_degrees();

    // Shape classification (check for double minimum first)
    let shape = classify_null_shape(&idxs, &diff_db, null_depth_db, null_width_oct);

    // Alignment-dependent pass/fail
    let meets_target = if is_custom {
        None
    } else if quadrature_expected {
        // For odd-order Butterworth (BW1/BW3): Δφ ≈ 90° so N ≈ S (±1.5 dB) near target_hz
        let target_idx = idxs
            .iter()
            .copied()
            .min_by(|&a, &b| {
                (freqs[a] - xo.target_hz)
                    .abs()
                    .total_cmp(&(freqs[b] - xo.target_hz).abs())
            })
            .unwrap();
        Some(diff_db[target_idx].abs() <= 1.5)
    } else {
        Some(null_depth_db <= -xo.min_null_depth_db)
    };

    // Practical requirements checks (§6.4)
    let mut warnings = Vec::new();
    if let Some(pos) = project.measurement.positions.get(&null_meta.position) {
        if let Some(dist_m) = pos.distance_m {
            let spacing_m = driver_center_spacing_m(project, &xo.between[0], &xo.between[1]);
            if let Some(sp) = spacing_m {
                if dist_m < 3.0 * sp {
                    warnings.push(format!(
                        "mic distance {dist_m:.2} m < 3x driver spacing ({:.2} m); far-field parallax may distort null",
                        3.0 * sp
                    ));
                }
            } else if dist_m < 0.5 {
                warnings.push(format!(
                    "mic distance {dist_m:.2} m < 0.5 m; null test may suffer near-field parallax"
                ));
            }
        }
        let h_deg = null_meta.angle.map(|a| a.h_deg).or(pos.h_deg).unwrap_or(0.0);
        let v_deg = null_meta.angle.map(|a| a.v_deg).or(pos.v_deg).unwrap_or(0.0);
        if h_deg.abs() > 2.0 || v_deg.abs() > 2.0 {
            warnings.push(format!(
                "null measurement taken off-axis (h={h_deg:.1} deg, v={v_deg:.1} deg)"
            ));
        }
    }
    if gate_valid_above_hz > xo.target_hz * 0.5 {
        warnings.push(format!(
            "gate validity ({gate_valid_above_hz:.0} Hz) is above xo/2 ({:.0} Hz)",
            xo.target_hz * 0.5
        ));
    }
    if let Some(sm) = sum_meta {
        if sm.position != null_meta.position {
            warnings.push("paired sum and null were taken at different positions".to_string());
        }
        if sm.drive != null_meta.drive {
            warnings.push("paired sum and null have different drive metadata".to_string());
        }
    } else {
        warnings.push(
            "no paired summed/pair_sum measurement found; null depth referenced to band edges"
                .to_string(),
        );
    }

    Ok(NullTestSummary {
        crossover: xo.id.clone(),
        paired_sum: sum_meta.map(|m| m.id.clone()),
        null_freq_hz: if null_freq_hz >= 1000.0 {
            null_freq_hz.round()
        } else {
            (null_freq_hz * 10.0).round() / 10.0
        },
        null_depth_db: (null_depth_db * 10.0).round() / 10.0,
        null_width_oct: (null_width_oct * 100.0).round() / 100.0,
        null_offset_oct: (null_offset_oct * 100.0).round() / 100.0,
        equiv_phase_error_deg: (equiv_phase_error_deg * 10.0).round() / 10.0,
        shape,
        quadrature_expected,
        meets_target,
        warnings,
    })
}

pub fn is_quadrature_alignment(intent: Option<&str>) -> bool {
    let Some(s) = intent else {
        return false;
    };
    let lower = s.to_ascii_lowercase();
    let head = lower.split('@').next().unwrap_or(&lower).trim();
    head == "bw1" || head == "bw3" || head == "butterworth1" || head == "butterworth3"
}

fn classify_null_shape(
    idxs: &[usize],
    diff_db: &[f64],
    min_depth_db: f64,
    width_oct: f64,
) -> ReverseSumShape {
    if min_depth_db > -6.0 {
        return ReverseSumShape::None;
    }
    // Find distinct local minima <= -10 dB separated by a ridge >= 4 dB higher
    let mut minima = Vec::new();
    for k in 1..idxs.len().saturating_sub(1) {
        let i = idxs[k];
        if diff_db[i] <= -10.0 && diff_db[i] <= diff_db[i - 1] && diff_db[i] <= diff_db[i + 1] {
            minima.push(i);
        }
    }
    if minima.len() >= 2 {
        for a in 0..minima.len() {
            for b in (a + 1)..minima.len() {
                let i1 = minima[a];
                let i2 = minima[b];
                let ridge = diff_db[i1..=i2]
                    .iter()
                    .copied()
                    .fold(f64::NEG_INFINITY, f64::max);
                let deeper = diff_db[i1].max(diff_db[i2]);
                if ridge >= deeper + 4.0 {
                    return ReverseSumShape::Double;
                }
            }
        }
    }
    if min_depth_db > -15.0 {
        ReverseSumShape::Shallow
    } else if width_oct >= 0.45 {
        ReverseSumShape::DeepWide
    } else {
        ReverseSumShape::DeepNarrow
    }
}

pub(crate) fn driver_center_spacing_m(
    project: &XoProject,
    way_a: &str,
    way_b: &str,
) -> Option<f64> {
    let pa = project.drivers.get(way_a)?.baffle_position_mm?;
    let pb = project.drivers.get(way_b)?.baffle_position_mm?;
    let dx = (pb.x - pa.x) * 1e-3;
    let dy = (pb.y - pa.y) * 1e-3;
    Some((dx * dx + dy * dy).sqrt())
}

/// Helper to locate the latest `null_reverse` measurement for `(side, state, crossover, position)`.
pub fn find_latest_null_measurement(
    store: &XoProjectStore,
    side: Side,
    state_id: &str,
    crossover_id: &str,
    position: &str,
) -> Result<Option<XoMeasurementMeta>, String> {
    let mut matches: Vec<XoMeasurementMeta> = list_measurements(store)?
        .into_iter()
        .filter(|m| {
            m.kind == MeasurementKind::NullReverse
                && m.side == side
                && m.state.as_deref() == Some(state_id)
                && m.crossover.as_deref() == Some(crossover_id)
                && m.position == position
        })
        .collect();
    matches.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(matches.into_iter().next())
}
