// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Crossover solo/sum analytics: acoustic crossover frequency, acoustic slopes & symmetry,
//! phase difference and phase-tracking bandwidth, summation prediction, and stopband breakup
//! (§6.5).

use std::f64::consts::PI;

use realfft::num_complex::Complex64;
use serde::{Deserialize, Serialize};

use crate::xover::digest::{
    compute_and_store_digest, compute_whittaker_smooth_baseline, effective_driver_qts, load_curves,
    load_digest, save_digest,
};
use crate::xover::ingest::list_measurements;
use crate::xover::is_tweeter_way;
use crate::xover::null_test::{
    driver_center_spacing_m, effective_xo_is_quadrature, meas_id_num,
};
use crate::xover::schema::{
    AuthorKind, CrossoverSummary, FeatureType, MeasurementKind, Polarity, Side, TimingBasis,
    XoMeasurementMeta,
};
use crate::xover::store::{ProjectLock, XoProjectStore};
use crate::xover::timing_fit::{
    SPEED_OF_SOUND_M_S, StoredTimingFits, TimingFitResult, fit_relative_delay_with_fs_qts,
    geometric_prior_delay_s, load_stored_timing_fits,
    reconstruct_band_min_phase_rad_with_driver_params, record_timing_fit_with_opts,
};

/// Full result returned by `xo_crossover_evaluate` (§6.5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrossoverEvaluation {
    pub summary: CrossoverSummary,
    pub way_a: String,
    pub way_b: String,
    pub solo_a_id: String,
    pub solo_b_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sum_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub null_id: Option<String>,
    pub slope_a_label: String,
    pub slope_b_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopband_breakup_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing_fit: Option<TimingFitResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Evaluate a crossover point (`X1` / `X2`) for `(side, state_id, position)` from its
/// `driver_solo` measurements plus optional `summed`/`pair_sum` and `null_reverse` (§6.5).
pub fn evaluate_crossover(
    store: &XoProjectStore,
    side: Side,
    state_id: &str,
    crossover_id: &str,
    position: &str,
    actor: AuthorKind,
) -> Result<CrossoverEvaluation, String> {
    evaluate_crossover_with_opts(store, side, state_id, crossover_id, position, false, actor)
}

/// Evaluate a crossover point with optional `accept_drift` to explicitly re-pin the timing
/// baseline after an intentional mic/rig reposition (C3-7).
pub fn evaluate_crossover_with_opts(
    store: &XoProjectStore,
    side: Side,
    state_id: &str,
    crossover_id: &str,
    position: &str,
    accept_drift: bool,
    actor: AuthorKind,
) -> Result<CrossoverEvaluation, String> {
    let project = store.load_project()?;
    let state = store.load_state(state_id)?;
    let xo = project
        .crossovers
        .iter()
        .find(|x| x.id == crossover_id)
        .ok_or_else(|| format!("unknown crossover '{crossover_id}'"))?;
    let way_a = &xo.between[0];
    let way_b = &xo.between[1];

    let all = list_measurements(store)?;
    let find_latest = |pred: &dyn Fn(&XoMeasurementMeta) -> bool| -> Option<XoMeasurementMeta> {
        let mut m: Vec<XoMeasurementMeta> = all.iter().filter(|x| pred(x)).cloned().collect();
        m.sort_by(|a, b| {
            meas_id_num(&b.id)
                .cmp(&meas_id_num(&a.id))
                .then_with(|| b.id.cmp(&a.id))
        });
        m.into_iter().next()
    };

    let solo_a = find_latest(&|m| {
        m.side == side
            && m.state.as_deref() == Some(state_id)
            && m.position == position
            && m.kind == MeasurementKind::DriverSolo
            && m.active_ways.len() == 1
            && &m.active_ways[0] == way_a
    })
    .ok_or_else(|| {
        format!("missing driver_solo measurement for way '{way_a}' (state={state_id}, pos={position})")
    })?;

    let solo_b = find_latest(&|m| {
        m.side == side
            && m.state.as_deref() == Some(state_id)
            && m.position == position
            && m.kind == MeasurementKind::DriverSolo
            && m.active_ways.len() == 1
            && &m.active_ways[0] == way_b
    })
    .ok_or_else(|| {
        format!("missing driver_solo measurement for way '{way_b}' (state={state_id}, pos={position})")
    })?;

    let sum_meta = {
        let mut m: Vec<XoMeasurementMeta> = all
            .iter()
            .filter(|m| {
                m.side == side
                    && m.state.as_deref() == Some(state_id)
                    && m.position == position
                    && ((m.kind == MeasurementKind::PairSum
                        && m.crossover.as_deref() == Some(crossover_id))
                        || (m.kind == MeasurementKind::Summed
                            && m.active_ways.contains(way_a)
                            && m.active_ways.contains(way_b)))
            })
            .cloned()
            .collect();
        // Prefer exact pair_sum over full summed, then highest numeric ID (C-18)
        m.sort_by(|a, b| {
            let rank = |k: MeasurementKind| if k == MeasurementKind::PairSum { 0 } else { 1 };
            rank(a.kind)
                .cmp(&rank(b.kind))
                .then_with(|| meas_id_num(&b.id).cmp(&meas_id_num(&a.id)))
                .then_with(|| b.id.cmp(&a.id))
        });
        m.into_iter().next()
    };

    let null_meta = find_latest(&|m| {
        m.side == side
            && m.state.as_deref() == Some(state_id)
            && m.position == position
            && m.kind == MeasurementKind::NullReverse
            && m.crossover.as_deref() == Some(crossover_id)
    });

    // Ensure digests & curves exist
    let _ = compute_and_store_digest(store, &solo_a.id, false, actor)?;
    let _ = compute_and_store_digest(store, &solo_b.id, false, actor)?;
    let curves_a = load_curves(store, &solo_a.id)?;
    let curves_b = load_curves(store, &solo_b.id)?;
    let sum_curves = match &sum_meta {
        Some(sm) => {
            let _ = compute_and_store_digest(store, &sm.id, false, actor)?;
            Some(load_curves(store, &sm.id)?)
        }
        None => None,
    };
    let null_curves = match &null_meta {
        Some(nm) => {
            let _ = compute_and_store_digest(store, &nm.id, false, actor)?;
            Some(load_curves(store, &nm.id)?)
        }
        None => None,
    };

    let freqs: Vec<f64> = curves_a.rows.iter().map(|r| r.freq_hz).collect();
    let mag_a: Vec<f64> = curves_a.rows.iter().map(|r| r.spl_db_s6).collect();
    let mag_b: Vec<f64> = curves_b.rows.iter().map(|r| r.spl_db_s6).collect();
    let valid_both: Vec<bool> = curves_a
        .rows
        .iter()
        .zip(curves_b.rows.iter())
        .map(|(a, b)| a.valid && b.valid)
        .collect();

    // 1. Acoustic crossover frequency: intersection of solo magnitudes in [fx/3 .. 3*fx]
    let acoustic_xo_hz = find_crossover_intersection(&freqs, &mag_a, &mag_b, &valid_both, xo.target_hz)?;

    let mut warnings = Vec::new();

    // 2. Level at crossover relative to project ref_band_hz excluding the xo notch region (C-16)
    let ref_band = project.goals.target.ref_band_hz;
    let ref_level = if let Some(ref sc) = sum_curves {
        let vals_excl: Vec<f64> = sc
            .rows
            .iter()
            .filter(|r| {
                r.valid
                    && r.freq_hz >= ref_band[0]
                    && r.freq_hz <= ref_band[1]
                    && !(r.freq_hz >= acoustic_xo_hz * 0.7 && r.freq_hz <= acoustic_xo_hz * 1.4)
            })
            .map(|r| r.spl_db_s6)
            .collect();
        let vals = if vals_excl.len() >= 5 {
            vals_excl
        } else {
            sc.rows
                .iter()
                .filter(|r| r.valid && r.freq_hz >= ref_band[0] && r.freq_hz <= ref_band[1])
                .map(|r| r.spl_db_s6)
                .collect()
        };
        if !vals.is_empty() {
            vals.iter().sum::<f64>() / vals.len() as f64
        } else {
            let da = load_digest(store, &solo_a.id)?;
            da.facts.ref_level_db
        }
    } else {
        let da = load_digest(store, &solo_a.id)?;
        da.facts.ref_level_db
    };
    let level_at_xo_db = interp_at_freq(&freqs, &mag_a, acoustic_xo_hz) - ref_level;

    // 3. Acoustic slopes (1 to 2 octaves beyond acoustic_xo_hz in stopband direction, C-4, C2-1,
    //    C3-9: fit on the breakup-free Whittaker baseline and require >= 0.6 oct valid span so
    //    cone breakup in [2*xo, 4*xo] and short sub-2kHz tweeter windows never trigger false
    //    SlopeAsymmetry problems).
    let raw_a_all: Vec<f64> = curves_a.rows.iter().map(|r| r.spl_db).collect();
    let val_a_all: Vec<bool> = curves_a.rows.iter().map(|r| r.valid).collect();
    let base_a = compute_whittaker_smooth_baseline(&raw_a_all, &val_a_all);
    let raw_b_all: Vec<f64> = curves_b.rows.iter().map(|r| r.spl_db).collect();
    let val_b_all: Vec<bool> = curves_b.rows.iter().map(|r| r.valid).collect();
    let base_b = compute_whittaker_smooth_baseline(&raw_b_all, &val_b_all);

    let slope_a = match measure_slope_on_array_min_span(
        &freqs,
        &base_a,
        &val_a_all,
        acoustic_xo_hz * 2.0,
        (acoustic_xo_hz * 4.0).min(18_000.0),
        0.60,
    ) {
        Some(s) => Some(s),
        None => {
            warnings.push(format!(
                "insufficient valid stopband span (< 0.6 oct) for way '{way_a}' slope above {:.0} Hz",
                acoustic_xo_hz * 2.0
            ));
            None
        }
    };
    let slope_b = match measure_slope_on_array_min_span(
        &freqs,
        &base_b,
        &val_b_all,
        acoustic_xo_hz * 0.25,
        acoustic_xo_hz * 0.5,
        0.60,
    ) {
        Some(s) => Some(s),
        None => {
            warnings.push(format!(
                "insufficient valid stopband span (< 0.6 oct) for way '{way_b}' slope below {:.0} Hz (check D11 floor or gate)",
                acoustic_xo_hz * 0.5
            ));
            None
        }
    };
    let slope_symmetry = slope_a.zip(slope_b).map(|(a, b)| a.abs() - b.abs());

    // 4. Stopband breakup check on lower driver: genuine detected spectral peaks >= 2*xo
    //    above the FDW sidelobe floor (C-6: reuses digest's curvature-aware features so a
    //    monotonic filter skirt or deep stopband sidelobe floor is never reported as breakup)
    let da_for_breakup = load_digest(store, &solo_a.id)?;
    let raw_a: Vec<f64> = curves_a.rows.iter().map(|r| r.spl_db).collect();
    let stopband_breakup_db = da_for_breakup
        .facts
        .features
        .iter()
        .filter(|feat| {
            feat.feature_type == FeatureType::Peak
                && feat.f_hz >= acoustic_xo_hz * 2.0
                && feat.f_hz <= 16_000.0
                && feat.magnitude_db >= 2.5
        })
        .map(|feat| interp_at_freq(&freqs, &raw_a, feat.f_hz) - ref_level)
        .filter(|&rel_db| rel_db >= -38.0)
        .fold(None, |acc: Option<f64>, v| {
            Some(acc.map_or(v, |m| m.max(v)))
        });

    // 5. Determine timing basis & relative delay for phase metrics (§6.3, §6.5, C-3, C-5, C-17)
    // Prefer effective_polarity recorded on sum_meta when present (respects polarity_override)
    let pol_a = sum_meta
        .as_ref()
        .and_then(|sm| sm.effective_polarity.get(way_a).copied())
        .or_else(|| state.ways.get(way_a).map(|w| w.polarity))
        .unwrap_or(Polarity::Normal);
    let pol_b = sum_meta
        .as_ref()
        .and_then(|sm| sm.effective_polarity.get(way_b).copied())
        .or_else(|| state.ways.get(way_b).map(|w| w.polarity))
        .unwrap_or(Polarity::Normal);
    let rel_pol = pol_a.xor(pol_b);

    let ds_a = project.drivers.get(way_a).and_then(|d| d.datasheet.as_ref());
    let ds_b = project.drivers.get(way_b).and_then(|d| d.datasheet.as_ref());
    let driver_fs_a = ds_a.and_then(|ds| ds.fs_hz);
    let driver_qts_a = ds_a.and_then(effective_driver_qts);
    let driver_fs_b = ds_b.and_then(|ds| ds.fs_hz);
    let driver_qts_b = ds_b.and_then(effective_driver_qts);

    // C3-4: Warn when measured acoustic crossover is outside target tolerance.
    if (acoustic_xo_hz / xo.target_hz).log2().abs() > xo.tolerance_oct {
        warnings.push(format!(
            "acoustic crossover {:.0} Hz differs from target {:.0} Hz by {:+.2} oct (> ±{:.2} oct tolerance)",
            acoustic_xo_hz,
            xo.target_hz,
            (acoustic_xo_hz / xo.target_hz).log2(),
            xo.tolerance_oct
        ));
    }

    let mut timing_fit_res: Option<TimingFitResult> = None;

    let (timing_basis, fitted_tau_s, level_drift_db) =
        if solo_a.timing.reference == TimingBasis::Acoustic
            && solo_b.timing.reference == TimingBasis::Acoustic
        {
            (TimingBasis::Acoustic, Some(0.0), 0.0)
        } else if let Some(ref sc) = sum_curves {
            if is_tweeter_way(&project, way_b) && driver_fs_b.is_none() {
                warnings.push(format!(
                    "tweeter '{way_b}' phase below 800 Hz is extrapolated; add drivers.{way_b}.datasheet.fs_hz for best timing-fit accuracy (C3-3)"
                ));
            }
            let spacing_m = driver_center_spacing_m(&project, way_a, way_b).unwrap_or(0.2);
            let search_half = spacing_m / SPEED_OF_SOUND_M_S + 0.0005;
            let prior = geometric_prior_delay_s(&project, way_a, way_b, position);
            // C3-4: Anchor timing fit band on measured `acoustic_xo_hz` rather than nominal `target_hz`.
            match fit_relative_delay_with_fs_qts(
                &curves_a,
                &curves_b,
                sc,
                null_curves.as_ref(),
                rel_pol,
                acoustic_xo_hz,
                search_half,
                prior,
                driver_fs_a,
                driver_qts_a,
                driver_fs_b,
                driver_qts_b,
            ) {
                Ok(mut fit) => {
                    if fit.ambiguous {
                        // C-5: do not publish guessed Estimated phase metrics or overwrite stored tau
                        warnings.push(
                            "timing_fit is cycle-ambiguous; phase metrics withheld (add baffle_position_mm/acoustic_depth_mm prior or a null_reverse measurement)".to_string(),
                        );
                        timing_fit_res = Some(fit);
                        (TimingBasis::None, None, 0.0)
                    } else {
                        let _ = record_timing_fit_with_opts(
                            store,
                            side,
                            crossover_id,
                            position,
                            state_id,
                            &mut fit,
                            accept_drift,
                        );
                        if fit.position_drift_detected {
                            warnings.push(format!(
                                "position_drift: fitted tau jumped from {:?} ms to {:.4} ms (> 0.02 ms){}",
                                fit.previous_tau_ms,
                                fit.tau_ms,
                                if accept_drift {
                                    " — accepted as new baseline"
                                } else {
                                    " — baseline kept; pass accept_drift=true if mic/rig was intentionally moved"
                                }
                            ));
                        }
                        let tau_s = fit.tau_ms * 1e-3;
                        let g_db = fit.level_drift_db;
                        timing_fit_res = Some(fit);
                        (TimingBasis::Estimated, Some(tau_s), g_db)
                    }
                }
                Err(e) => {
                    // C-17: fall back to a previously stored unambiguous tau if available
                    let stored = load_stored_timing_fits(store).unwrap_or_default();
                    let key = StoredTimingFits::key(side, crossover_id, position);
                    if let Some(entry) = stored.entries.get(&key) {
                        warnings.push(format!(
                            "timing_fit failed ({e}); fell back to stored tau {:.4} ms from {}",
                            entry.tau_ms, entry.state_id
                        ));
                        (TimingBasis::Estimated, Some(entry.tau_ms * 1e-3), 0.0)
                    } else {
                        warnings.push(format!("timing_fit unavailable: {e}"));
                        (TimingBasis::None, None, 0.0)
                    }
                }
            }
        } else {
            // Check if a previously stored τ exists for (side, crossover, position) (§6.3 reuse)
            let stored = load_stored_timing_fits(store).unwrap_or_default();
            let key = StoredTimingFits::key(side, crossover_id, position);
            if let Some(entry) = stored.entries.get(&key) {
                (TimingBasis::Estimated, Some(entry.tau_ms * 1e-3), 0.0)
            } else {
                warnings.push(
                    "timing_basis is none and no sum/stored tau exists; phase metrics unavailable (D1)".to_string(),
                );
                (TimingBasis::None, None, 0.0)
            }
        };

    // 6. Phase difference, tracking bandwidth, and summation error when phase-valid (C-9)
    let intended_phase_deg = if effective_xo_is_quadrature(xo, Some(&state)) {
        90.0
    } else {
        0.0
    };

    let (phase_diff_at_xo_deg, phase_tracking_bw_oct, summation_error_rms_db) =
        if timing_basis != TimingBasis::None
            && let Some(tau_s) = fitted_tau_s
        {
            let use_measured_phase = timing_basis == TimingBasis::Acoustic;
            let mp_a = if use_measured_phase {
                Vec::new()
            } else {
                reconstruct_band_min_phase_rad_with_driver_params(&curves_a, driver_fs_a, driver_qts_a)
            };
            let mp_b = if use_measured_phase {
                Vec::new()
            } else {
                reconstruct_band_min_phase_rad_with_driver_params(&curves_b, driver_fs_b, driver_qts_b)
            };
            let mut dphi_deg = vec![0.0; freqs.len()];
            let mut sum_err_sq = Vec::new();
            let g_lin = 10.0_f64.powf(level_drift_db / 20.0);

            for i in 0..freqs.len() {
                let ra = &curves_a.rows[i];
                let rb = &curves_b.rows[i];
                let pa = if use_measured_phase {
                    ra.phase_unwrapped_deg.to_radians()
                } else {
                    mp_a[i]
                };
                let pb = if use_measured_phase {
                    rb.phase_unwrapped_deg.to_radians()
                } else {
                    mp_b[i] - 2.0 * PI * freqs[i] * tau_s
                };
                let ha = Complex64::from_polar(10.0_f64.powf(ra.spl_db / 20.0), pa);
                let hb = Complex64::from_polar(10.0_f64.powf(rb.spl_db / 20.0) * g_lin, pb)
                    * rel_pol.sign();
                dphi_deg[i] = wrap_deg((hb.arg() - ha.arg()).to_degrees());

                if let Some(ref sc) = sum_curves
                    && valid_both[i]
                    && sc.rows[i].valid
                    && freqs[i] >= acoustic_xo_hz * 0.5
                    && freqs[i] <= acoustic_xo_hz * 2.0
                {
                    let pred_db = 20.0 * (ha + hb).norm().max(1e-12).log10();
                    let err = pred_db - sc.rows[i].spl_db;
                    sum_err_sq.push(err * err);
                }
            }

            let xo_idx = freqs
                .iter()
                .enumerate()
                .min_by(|a, b| {
                    (a.1 - acoustic_xo_hz)
                        .abs()
                        .total_cmp(&(b.1 - acoustic_xo_hz).abs())
                })
                .unwrap()
                .0;
            let dphi_xo = dphi_deg[xo_idx];

            // Contiguous width around xo_idx where |wrap(dphi - intended)| <= 30 deg
            let within = |idx: usize| -> bool {
                if !valid_both[idx] {
                    return false;
                }
                if intended_phase_deg == 90.0 {
                    (dphi_deg[idx].abs() - 90.0).abs() <= 30.0
                } else {
                    wrap_deg(dphi_deg[idx] - intended_phase_deg).abs() <= 30.0
                }
            };
            let bw_oct = if within(xo_idx) {
                let mut lo = xo_idx;
                while lo > 0 && within(lo - 1) {
                    lo -= 1;
                }
                let mut hi = xo_idx;
                while hi + 1 < freqs.len() && within(hi + 1) {
                    hi += 1;
                }
                (freqs[hi] / freqs[lo]).log2()
            } else {
                0.0
            };

            let sum_rms = if !sum_err_sq.is_empty() {
                Some(((sum_err_sq.iter().sum::<f64>() / sum_err_sq.len() as f64).sqrt() * 100.0).round() / 100.0)
            } else {
                None
            };

            (
                Some((dphi_xo * 10.0).round() / 10.0),
                Some((bw_oct * 100.0).round() / 100.0),
                sum_rms,
            )
        } else {
            (None, None, None)
        };

    let summary = CrossoverSummary {
        crossover: crossover_id.to_string(),
        timing_basis,
        acoustic_xo_hz: if acoustic_xo_hz >= 1000.0 {
            acoustic_xo_hz.round()
        } else {
            (acoustic_xo_hz * 10.0).round() / 10.0
        },
        level_at_xo_db: (level_at_xo_db * 10.0).round() / 10.0,
        slope_a_db_oct: slope_a.map(|s| (s * 10.0).round() / 10.0),
        slope_b_db_oct: slope_b.map(|s| (s * 10.0).round() / 10.0),
        slope_symmetry_db_oct: slope_symmetry.map(|s| (s * 10.0).round() / 10.0),
        phase_diff_at_xo_deg,
        phase_tracking_bw_oct,
        fitted_delay_ms: fitted_tau_s.map(|t| (t * 1000.0 * 10000.0).round() / 10000.0),
        acoustic_offset_mm: fitted_tau_s
            .map(|t| ((t * SPEED_OF_SOUND_M_S * 1000.0) * 10.0).round() / 10.0),
        summation_error_rms_db,
    };

    // Write CrossoverSummary onto the involved measurements' digests under ProjectLock (§11 X6, C-25)
    let _lock = ProjectLock::acquire(store.root())?;
    let mut reconciled_digest = None;
    let mut touched_digests: Vec<String> = Vec::new();
    for mid in [Some(solo_a.id.as_str()), Some(solo_b.id.as_str()), sum_meta.as_ref().map(|m| m.id.as_str())]
        .into_iter()
        .flatten()
    {
        if let Ok(mut d) = load_digest(store, mid) {
            d.crossover_eval = Some(summary.clone());
            save_digest(store, &d)?;
            touched_digests.push(format!("measurements/{mid}/digest.yaml"));
            if sum_meta.as_ref().map(|m| m.id.as_str()) == Some(mid) || reconciled_digest.is_none() {
                reconciled_digest = Some(d);
            }
        }
    }
    store.append_journal_unlocked(&crate::xover::provenance::JournalEvent::new(
        "crossover_evaluated",
        actor,
        Some(side),
        Some(state_id.to_string()),
        format!(
            "evaluated crossover {} on {} {}@{}: {:.0} Hz (timing={:?})",
            crossover_id,
            side.as_str(),
            state_id,
            position,
            summary.acoustic_xo_hz,
            summary.timing_basis
        ),
    ))?;
    drop(_lock);

    // D3-2: Reconcile crossover-eval problems (SlopeAsymmetry, PhaseTrackingNarrow,
    // SummationMismatch) into problems.yaml whenever crossover evaluation runs.
    if let Some(ref rd) = reconciled_digest {
        let bands = crate::xover::bands::derive_band_plan(&project);
        let _ = crate::xover::problems::reconcile_crossover_problems(
            store, rd, &project, &bands, actor,
        );
    }

    // G3-7: Give crossover evaluation its own path-scoped auto-commit.
    touched_digests.push("drivers/timing_fits.yaml".to_string());
    touched_digests.push("problems.yaml".to_string());
    touched_digests.push("journal.yaml".to_string());
    let commit_refs: Vec<&str> = touched_digests.iter().map(String::as_str).collect();
    let _ = crate::xover::repo::auto_commit_project_paths(
        store.root(),
        store.slug(),
        &format!(
            "xo eval {} {} {}@{} ({:.0} Hz)",
            side.as_str(),
            state_id,
            crossover_id,
            position,
            summary.acoustic_xo_hz
        ),
        actor,
        &commit_refs,
    );

    Ok(CrossoverEvaluation {
        slope_a_label: slope_a
            .map(approx_slope_label)
            .unwrap_or_else(|| "insufficient_span".to_string()),
        slope_b_label: slope_b
            .map(approx_slope_label)
            .unwrap_or_else(|| "insufficient_span".to_string()),
        summary,
        way_a: way_a.clone(),
        way_b: way_b.clone(),
        solo_a_id: solo_a.id,
        solo_b_id: solo_b.id,
        sum_id: sum_meta.map(|m| m.id),
        null_id: null_meta.map(|m| m.id),
        stopband_breakup_db: stopband_breakup_db.map(|v| (v * 10.0).round() / 10.0),
        timing_fit: timing_fit_res,
        warnings,
    })
}

fn find_crossover_intersection(
    freqs: &[f64],
    mag_a: &[f64],
    mag_b: &[f64],
    valid: &[bool],
    target_hz: f64,
) -> Result<f64, String> {
    let lo = target_hz / 3.0;
    let hi = target_hz * 3.0;
    let mut crossings = Vec::new();
    for i in 0..freqs.len().saturating_sub(1) {
        if !valid[i] || !valid[i + 1] || freqs[i + 1] < lo || freqs[i] > hi {
            continue;
        }
        let d0 = mag_a[i] - mag_b[i];
        let d1 = mag_a[i + 1] - mag_b[i + 1];
        if (d0 >= 0.0 && d1 <= 0.0) || (d0 <= 0.0 && d1 >= 0.0) {
            let frac = if (d0 - d1).abs() > 1e-12 {
                (d0 / (d0 - d1)).clamp(0.0, 1.0)
            } else {
                0.5
            };
            let f_cross = freqs[i] * (freqs[i + 1] / freqs[i]).powf(frac);
            crossings.push(f_cross);
        }
    }
    if let Some(&best) = crossings.iter().min_by(|a, b| {
        (**a / target_hz)
            .log2()
            .abs()
            .total_cmp(&(**b / target_hz).log2().abs())
    }) {
        return Ok(best);
    }
    // Fallback: closest magnitude match in [lo..hi]
    let mut best_f = target_hz;
    let mut best_diff = f64::INFINITY;
    for i in 0..freqs.len() {
        if valid[i] && freqs[i] >= lo && freqs[i] <= hi {
            let d = (mag_a[i] - mag_b[i]).abs();
            if d < best_diff {
                best_diff = d;
                best_f = freqs[i];
            }
        }
    }
    if best_diff.is_finite() {
        Ok(best_f)
    } else {
        Err("no valid overlapping region between solo curves to locate acoustic crossover".to_string())
    }
}

fn measure_slope_on_array_min_span(
    freqs: &[f64],
    vals: &[f64],
    valid: &[bool],
    f_lo: f64,
    f_hi: f64,
    min_oct_span: f64,
) -> Option<f64> {
    let pts: Vec<(f64, f64)> = freqs
        .iter()
        .zip(vals.iter())
        .zip(valid.iter())
        .filter(|&((&f, &v), &ok)| ok && f >= f_lo && f <= f_hi && v.is_finite())
        .map(|((&f, &v), _)| (f.log2(), v))
        .collect();
    if pts.len() < 8 {
        return None;
    }
    let span_oct = pts.last().unwrap().0 - pts.first().unwrap().0;
    if span_oct < min_oct_span {
        return None;
    }
    let mx = pts.iter().map(|p| p.0).sum::<f64>() / pts.len() as f64;
    let my = pts.iter().map(|p| p.1).sum::<f64>() / pts.len() as f64;
    let mut num = 0.0;
    let mut den = 0.0;
    for &(x, y) in &pts {
        num += (x - mx) * (y - my);
        den += (x - mx) * (x - mx);
    }
    if den > 1e-12 { Some(num / den) } else { None }
}

fn interp_at_freq(freqs: &[f64], vals: &[f64], target: f64) -> f64 {
    for i in 0..freqs.len().saturating_sub(1) {
        if freqs[i] <= target && target <= freqs[i + 1] {
            let t = (target.log2() - freqs[i].log2()) / (freqs[i + 1].log2() - freqs[i].log2()).max(1e-9);
            return vals[i] + t * (vals[i + 1] - vals[i]);
        }
    }
    vals.first().copied().unwrap_or(0.0)
}

fn approx_slope_label(slope_db_oct: f64) -> String {
    let order = (slope_db_oct.abs() / 6.0).round().clamp(1.0, 8.0) as u32;
    format!("~{} dB/oct (order {order})", order * 6)
}

fn wrap_deg(deg: f64) -> f64 {
    let mut r = (deg + 180.0).rem_euclid(360.0) - 180.0;
    if r == -180.0 {
        r = 180.0;
    }
    r
}
