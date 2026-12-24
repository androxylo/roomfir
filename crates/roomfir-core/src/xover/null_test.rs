// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Reverse-polarity null-test pairing, metrics extraction, shape classification, and
//! alignment-dependent interpretation (§6.4).

use crate::analysis::smoothing::smooth_fractional_octave;
use crate::xover::bands::derive_band_plan;
use crate::xover::digest::{compute_and_store_digest, load_curves, load_digest, save_digest};
use crate::xover::ingest::{list_measurements, load_measurement_meta};
use crate::xover::provenance::JournalEvent;
use crate::xover::repo::auto_commit_project_paths;
use crate::xover::schema::{
    AuthorKind, BandVerdict, CrossoverPoint, CurvesTable, MeasurementKind, NullTestSummary,
    ReverseSumShape, Side, XoMeasurementMeta, XoProject, XoState,
};
use crate::xover::store::{ProjectLock, XoProjectStore};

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

    let state: Option<XoState> = null_meta
        .state
        .as_deref()
        .and_then(|sid| store.load_state(sid).ok());

    let mut summary = compute_null_metrics_with_state(
        &null_curves,
        sum_curves_opt.as_ref(),
        xo,
        state.as_ref(),
        &null_meta,
        sum_meta.as_ref(),
        &project,
        null_digest.quality.gate_valid_above_hz,
    )?;
    summary.paired_sum = paired_sum_id;

    // Persist into the null measurement's digest under ProjectLock (C-25)
    let _lock = ProjectLock::acquire(store.root())?;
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
    } else if summary.shape == ReverseSumShape::Inverted {
        format!(
            "Inverted design polarity suspected on {}: design sum S cancels deeply while reverse-polarity N sums (N-S = {:+.1} dB at {:.0} Hz).",
            xo_id, summary.null_depth_db, summary.null_freq_hz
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
    store.append_journal_unlocked(&JournalEvent::new(
        "null_evaluated",
        actor,
        Some(null_meta.side),
        Some(null_meta.id.clone()),
        format!(
            "evaluated null {} ({}): {:.1} dB @ {:.0} Hz (shape {:?})",
            null_meta.id, xo_id, summary.null_depth_db, summary.null_freq_hz, summary.shape
        ),
    ))?;
    drop(_lock);

    // D3-2: Always reconcile null-derived problems (ShallowNull, XoOffset) into problems.yaml
    // when null evaluation runs (scoped so a newer summed capture cannot block it).
    let bands = derive_band_plan(&project);
    let _ =
        crate::xover::problems::reconcile_null_problems(store, &updated, &project, &bands, actor);

    // G3-7: Give null evaluation its own path-scoped auto-commit so later commits never sweep it in.
    let dig_rel = format!("measurements/{null_measurement_id}/digest.yaml");
    let _ = auto_commit_project_paths(
        store.root(),
        store.slug(),
        &format!(
            "null eval {} ({:.1} dB @ {:.0} Hz)",
            null_meta.id, summary.null_depth_db, summary.null_freq_hz
        ),
        actor,
        &[dig_rel.as_str(), "problems.yaml", "journal.yaml"],
    );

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
    // Prefer exact pair_sum over summed, then highest numeric ID (C-18)
    candidates.sort_by(|a, b| {
        let rank = |k: MeasurementKind| if k == MeasurementKind::PairSum { 0 } else { 1 };
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| meas_id_num(&b.id).cmp(&meas_id_num(&a.id)))
            .then_with(|| b.id.cmp(&a.id))
    });
    Ok(candidates.into_iter().next())
}

/// Core null-test math operating on 1/24-oct smoothed curves (for robust location/shape) and
/// unsmoothed 1/48-oct ratio at the minimum (for exact deep-null depth without smoothing floor)
/// within the crossover's band-plan window (§6.4, C-8, C-9, C-14, C-18).
pub fn compute_null_metrics(
    null_curves: &CurvesTable,
    sum_curves: Option<&CurvesTable>,
    xo: &CrossoverPoint,
    null_meta: &XoMeasurementMeta,
    sum_meta: Option<&XoMeasurementMeta>,
    project: &XoProject,
    gate_valid_above_hz: f64,
) -> Result<NullTestSummary, String> {
    compute_null_metrics_with_state(
        null_curves,
        sum_curves,
        xo,
        None,
        null_meta,
        sum_meta,
        project,
        gate_valid_above_hz,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn compute_null_metrics_with_state(
    null_curves: &CurvesTable,
    sum_curves: Option<&CurvesTable>,
    xo: &CrossoverPoint,
    state: Option<&XoState>,
    null_meta: &XoMeasurementMeta,
    sum_meta: Option<&XoMeasurementMeta>,
    project: &XoProject,
    gate_valid_above_hz: f64,
) -> Result<NullTestSummary, String> {
    let freqs: Vec<f64> = null_curves.rows.iter().map(|r| r.freq_hz).collect();
    let n_raw: Vec<f64> = null_curves.rows.iter().map(|r| r.spl_db).collect();
    let n_s24 = smooth_fractional_octave(&freqs, &n_raw, 1.0 / 24.0)?;

    let (s_raw_opt, s_s24) = match sum_curves {
        Some(sc) if sc.rows.len() == null_curves.rows.len() => {
            let s_raw: Vec<f64> = sc.rows.iter().map(|r| r.spl_db).collect();
            let s_sm = smooth_fractional_octave(&freqs, &s_raw, 1.0 / 24.0)?;
            (Some(s_raw), Some(s_sm))
        }
        _ => (None, None),
    };

    // Derive crossover band range from the project band plan when present (C-18), and widen the
    // search window to `[min(xo_lo, 0.35*target), max(xo_hi, 2.5*target)]` (clamped away from
    // neighboring crossovers in 3-ways) so a shifted acoustic crossover is not silently clipped
    // to the target band edge (C3-4).
    let bands = derive_band_plan(project);
    let target_band_name = format!("xo:{}", xo.id);
    let [plan_lo, plan_hi] = bands
        .iter()
        .find(|b| b.name == target_band_name)
        .map(|b| b.range_hz)
        .unwrap_or([xo.target_hz * 0.5, xo.target_hz * 2.0]);
    let mut xo_lo = plan_lo.min(xo.target_hz * 0.35);
    let mut xo_hi = plan_hi.max(xo.target_hz * 2.5);
    for other in &project.crossovers {
        if other.id == xo.id {
            continue;
        }
        if other.target_hz < xo.target_hz {
            xo_lo = xo_lo.max(other.target_hz * 1.4);
        } else if other.target_hz > xo.target_hz {
            xo_hi = xo_hi.min(other.target_hz / 1.4);
        }
    }
    if xo_lo >= xo_hi {
        xo_lo = plan_lo;
        xo_hi = plan_hi;
    }

    // AND valid masks of null_curves and sum_curves when paired (C-18)
    let idxs: Vec<usize> = freqs
        .iter()
        .enumerate()
        .filter(|&(i, &f)| {
            let s_valid = sum_curves
                .and_then(|sc| sc.rows.get(i))
                .map(|r| r.valid)
                .unwrap_or(true);
            null_curves.rows[i].valid && s_valid && f >= xo_lo && f <= xo_hi
        })
        .map(|(i, _)| i)
        .collect();
    if idxs.len() < 5 {
        return Err(format!(
            "insufficient valid bins in xo:{} band ({:.0}-{:.0} Hz) for null test",
            xo.id, xo_lo, xo_hi
        ));
    }

    // Difference curves:
    // - diff_s24 for robust location, width, shape, and inverted-polarity detection
    // - diff_raw (unsmoothed 1/48-oct N_dB - S_dB) for exact depth at deep nulls (C-8)
    let (diff_db, diff_raw_db): (Vec<f64>, Vec<f64>) =
        if let (Some(s_sm), Some(s_r)) = (s_s24.as_ref(), s_raw_opt.as_ref()) {
            (
                (0..freqs.len()).map(|i| n_s24[i] - s_sm[i]).collect(),
                (0..freqs.len()).map(|i| n_raw[i] - s_r[i]).collect(),
            )
        } else {
            // Fallback reference: median of N at band edges
            let edge_ref_s = 0.5 * (n_s24[idxs[0]] + n_s24[*idxs.last().unwrap()]);
            let edge_ref_r = 0.5 * (n_raw[idxs[0]] + n_raw[*idxs.last().unwrap()]);
            (
                (0..freqs.len()).map(|i| n_s24[i] - edge_ref_s).collect(),
                (0..freqs.len()).map(|i| n_raw[i] - edge_ref_r).collect(),
            )
        };

    let quadrature_expected = effective_xo_is_quadrature(xo, state);
    let is_custom = xo
        .alignment_intent
        .as_deref()
        .map(|s| s.eq_ignore_ascii_case("custom"))
        .unwrap_or(false);

    // Locate global minimum on 1/24-oct smoothed diff_db (robust against isolated noise notches)
    let (min_pos, &min_idx) = idxs
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| diff_db[**a].total_cmp(&diff_db[**b]))
        .unwrap();

    // Evaluate exact depth on unsmoothed diff_raw_db around min_idx (±2 bins) so deep LR4 nulls
    // are not floored at ~-33 dB by separate 1/24-oct power smoothing of N and S (C-8).
    let win_lo = min_pos.saturating_sub(2);
    let win_hi = (min_pos + 2).min(idxs.len() - 1);
    let best_raw_pos = (win_lo..=win_hi)
        .min_by(|&a, &b| diff_raw_db[idxs[a]].total_cmp(&diff_raw_db[idxs[b]]))
        .unwrap_or(min_pos);
    let raw_idx = idxs[best_raw_pos];

    // Parabolic sub-bin refinement on diff_raw_db (or diff_db if quadrature/shallow)
    let use_raw_curve = s_raw_opt.is_some() && diff_raw_db[raw_idx] < diff_db[min_idx] - 0.1;
    let (ref_pos, ref_idx, ref_curve) = if use_raw_curve {
        (best_raw_pos, raw_idx, &diff_raw_db)
    } else {
        (min_pos, min_idx, &diff_db)
    };

    let (null_freq_hz, null_depth_db) = if ref_pos > 0 && ref_pos + 1 < idxs.len() {
        let i = ref_idx;
        let y0 = ref_curve[i - 1];
        let y1 = ref_curve[i];
        let y2 = ref_curve[i + 1];
        let denom = y0 - 2.0 * y1 + y2;
        if denom > 1e-12 {
            let delta = (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5);
            let f_ref = freqs[i] * 2.0_f64.powf(delta / 48.0);
            let d_ref = y1 - 0.25 * (y0 - y2) * delta;
            (f_ref, d_ref)
        } else {
            (freqs[i], ref_curve[i])
        }
    } else {
        (freqs[ref_idx], ref_curve[ref_idx])
    };

    // Detect inverted design polarity: design sum S cancels deeply relative to reverse N (C-14)
    let mut inverted_polarity_warning: Option<String> = None;
    let inverted_design = if let Some(ref s_sm) = s_s24 {
        let min_s_minus_n = idxs
            .iter()
            .map(|&i| s_sm[i] - n_s24[i])
            .fold(f64::INFINITY, f64::min);
        if min_s_minus_n <= -12.0 && null_depth_db > -6.0 {
            inverted_polarity_warning = Some(format!(
                "inverted design polarity suspected: design sum S cancels by {:.1} dB relative to reverse-polarity N (flip one way's polarity)",
                min_s_minus_n
            ));
            true
        } else {
            false
        }
    } else {
        false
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
    let equiv_phase_error_deg = if inverted_design {
        180.0
    } else {
        let ratio = 10.0_f64.powf(null_depth_db.min(0.0) / 20.0);
        2.0 * ratio.atan().to_degrees()
    };

    // C3-4: Detect when the located minimum sits at either edge of the search band (within 2 bins).
    let at_band_edge = !quadrature_expected && (min_pos <= 2 || min_pos + 3 >= idxs.len());

    // Shape classification (check inverted polarity & double minimum first)
    let shape = if inverted_design {
        ReverseSumShape::Inverted
    } else if at_band_edge {
        ReverseSumShape::None
    } else {
        classify_null_shape(&idxs, &diff_db, null_depth_db, null_width_oct)
    };

    // Alignment-dependent pass/fail (C3-5 / G3-3: enforce BOTH depth AND |null_offset_oct| <= tolerance_oct;
    // never set meets_target = true when the minimum is clipped at the band edge, C3-4).
    let (depth_ok, freq_ok, meets_target) = if is_custom {
        (None, None, None)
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
        let ok = diff_db[target_idx].abs() <= 1.5;
        (Some(ok), Some(true), Some(ok))
    } else {
        let d_ok = !at_band_edge && null_depth_db <= -xo.min_null_depth_db;
        let f_ok = !at_band_edge && null_offset_oct.abs() <= xo.tolerance_oct;
        (Some(d_ok), Some(f_ok), Some(d_ok && f_ok))
    };

    // Practical requirements checks (§6.4)
    let mut warnings = Vec::new();
    if let Some(inv_w) = inverted_polarity_warning {
        warnings.push(inv_w);
    }
    if at_band_edge {
        warnings.push(format!(
            "null minimum lies at the search band edge ({:.0} Hz in [{:.0}..{:.0}] Hz); true null may lie outside search range (C3-4)",
            null_freq_hz, xo_lo, xo_hi
        ));
    }
    if !quadrature_expected && null_offset_oct.abs() > xo.tolerance_oct {
        warnings.push(format!(
            "off_target: null frequency {:.0} Hz is {:+.2} oct from target {:.0} Hz (> ±{:.2} oct tolerance, C3-5)",
            null_freq_hz, null_offset_oct, xo.target_hz, xo.tolerance_oct
        ));
    }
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
        let h_deg = null_meta
            .angle
            .map(|a| a.h_deg)
            .or(pos.h_deg)
            .unwrap_or(0.0);
        let v_deg = null_meta
            .angle
            .map(|a| a.v_deg)
            .or(pos.v_deg)
            .unwrap_or(0.0);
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

    let reference_kind = Some(if sum_meta.is_some() {
        "paired_sum".to_string()
    } else {
        "band_edges".to_string()
    });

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
        depth_ok,
        freq_ok,
        reference_kind,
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

/// Resolve whether a crossover expects quadrature (~90°) phase by checking both `xo.alignment_intent`
/// and way-level `state.ways[w].alignment_intent` (ignoring way-level `@fc` intents targeting a
/// different crossover point > 0.7 oct away, C-9).
pub fn effective_xo_is_quadrature(xo: &CrossoverPoint, state: Option<&XoState>) -> bool {
    if is_quadrature_alignment(xo.alignment_intent.as_deref()) {
        return true;
    }
    if let Some(st) = state {
        for way_id in &xo.between {
            if let Some(intent) = st
                .ways
                .get(way_id)
                .and_then(|w| w.alignment_intent.as_deref())
            {
                if let Some((_, fc_str)) = intent.split_once('@')
                    && let Ok(fc) = crate::xover::units::parse_frequency(fc_str)
                    && (fc / xo.target_hz).log2().abs() > 0.7
                {
                    continue;
                }
                if is_quadrature_alignment(Some(intent)) {
                    return true;
                }
            }
        }
    }
    false
}

pub(crate) fn meas_id_num(id: &str) -> u64 {
    id.trim_start_matches(|c: char| !c.is_ascii_digit())
        .parse::<u64>()
        .unwrap_or(0)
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
    for &i in idxs.get(1..idxs.len().saturating_sub(1)).unwrap_or(&[]) {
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
    matches.sort_by(|a, b| {
        meas_id_num(&b.id)
            .cmp(&meas_id_num(&a.id))
            .then_with(|| b.id.cmp(&a.id))
    });
    Ok(matches.into_iter().next())
}
