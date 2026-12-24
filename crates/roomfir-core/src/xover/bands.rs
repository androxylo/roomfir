// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Contiguous crossover band-plan derivation and deterministic hashing (§5.6, §7.3).

use crate::xover::provenance::sha256_bytes;
use crate::xover::schema::{BandPlanSpec, BandSpec, ProjectGoals, XoProject};

/// Derive the contiguous evaluation band plan for a project (§5.6).
///
/// For `band_plan: auto`, creates:
/// - 1-way: `lf` (20–200), `passband` (200–10000), `air` (10000–20000)
/// - 2-way (`X1` at `fx`): `lf`, `<w0>_passband`, `xo:X1` (`fx/2..2*fx`), `<w1>_passband`, `air`
/// - 3-way (`X1` at `f1`, `X2` at `f2`): `lf`, `<w0>_passband`, `xo:X1`, optional `<w1>_passband`
///   (clipped at geometric mean if `2*f1 > f2/2`), `xo:X2`, `<w2>_passband`, `air`.
pub fn derive_band_plan(project: &XoProject) -> Vec<BandSpec> {
    if let BandPlanSpec::Explicit(bands) = &project.band_plan
        && !bands.is_empty()
    {
        return bands.clone();
    }

    let mut xos = project.crossovers.clone();
    xos.sort_by(|a, b| a.target_hz.total_cmp(&b.target_hz));

    let ways = &project.speaker.ways;
    let mut raw_bands: Vec<(String, f64, f64, Option<String>)> = Vec::new();

    if xos.is_empty() {
        raw_bands.push((
            "lf".to_string(),
            20.0,
            200.0,
            Some("near-field/port merged or gated-invalid at 1 m".to_string()),
        ));
        raw_bands.push(("passband".to_string(), 200.0, 10_000.0, None));
        raw_bands.push(("air".to_string(), 10_000.0, 20_000.0, None));
    } else {
        // Compute clipped crossover windows [lo_i, hi_i]
        let mut xo_ranges: Vec<(f64, f64)> = xos
            .iter()
            .map(|x| {
                (
                    (x.target_hz * 0.5).max(20.0),
                    (x.target_hz * 2.0).min(20_000.0),
                )
            })
            .collect();

        // Clip overlapping adjacent crossover bands at their geometric mean
        for i in 0..xo_ranges.len().saturating_sub(1) {
            if xo_ranges[i].1 > xo_ranges[i + 1].0 {
                let mid = (xos[i].target_hz * xos[i + 1].target_hz).sqrt().round();
                xo_ranges[i].1 = mid;
                xo_ranges[i + 1].0 = mid;
            }
        }

        let first_lo = xo_ranges[0].0;
        let lf_hi = 200.0_f64.min(first_lo);
        if lf_hi > 20.0 {
            raw_bands.push((
                "lf".to_string(),
                20.0,
                lf_hi,
                Some("near-field/port merged or gated-invalid at 1 m".to_string()),
            ));
        }

        let mut cursor = lf_hi.max(20.0);
        for (i, xo) in xos.iter().enumerate() {
            let (xo_lo, xo_hi) = xo_ranges[i];
            if xo_lo > cursor + 1.0 {
                let w_name = ways
                    .get(i)
                    .map(|w| format!("{w}_passband"))
                    .unwrap_or_else(|| format!("way{}_passband", i + 1));
                raw_bands.push((w_name, cursor, xo_lo, None));
            }
            raw_bands.push((
                format!("xo:{}", xo.id),
                xo_lo,
                xo_hi,
                Some("crossover region, 2 octaves".to_string()),
            ));
            cursor = xo_hi;
        }

        let top_way = ways
            .last()
            .map(|w| format!("{w}_passband"))
            .unwrap_or_else(|| "top_passband".to_string());
        if cursor < 10_000.0 - 1.0 {
            raw_bands.push((top_way, cursor, 10_000.0, None));
            cursor = 10_000.0;
        }
        if cursor < 20_000.0 - 1.0 {
            raw_bands.push(("air".to_string(), cursor, 20_000.0, None));
        }
    }

    raw_bands
        .into_iter()
        .enumerate()
        .map(|(idx, (name, lo, hi, rationale))| BandSpec {
            id: format!("B{}", idx + 1),
            name,
            range_hz: [lo.round(), hi.round()],
            rationale,
        })
        .collect()
}

/// Deterministic SHA-256 hash of a resolved band plan for cache invalidation (§5.6, §7.3).
pub fn band_plan_sha(bands: &[BandSpec]) -> String {
    let serialized = serde_yaml::to_string(bands).unwrap_or_default();
    sha256_bytes(serialized.as_bytes())[..16].to_string()
}

/// Deterministic SHA-256 hash of project goals for evaluation cache invalidation (§7.3).
pub fn goals_sha(goals: &ProjectGoals) -> String {
    let serialized = serde_yaml::to_string(goals).unwrap_or_default();
    sha256_bytes(serialized.as_bytes())[..16].to_string()
}
