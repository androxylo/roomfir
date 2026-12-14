// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Measurement session grouping and naked-control drift detection (§6.7, §7.4 step 3b).

use serde::{Deserialize, Serialize};

use crate::xover::digest::{compute_and_store_digest, load_curves};
use crate::xover::ingest::list_measurements;
use crate::xover::provenance::{JournalEvent, now_utc_iso8601};
use crate::xover::repo::auto_commit_project;
use crate::xover::schema::{
    AuthorKind, BandSpec, MeasurementKind, SessionDriftReport, Side, XoMeasurementMeta,
};
use crate::xover::store::{ProjectLock, XoProjectStore, atomic_write_str};

/// One bench measurement session (`SE0001`, ...), anchored by an optional naked control sweep (§6.7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub side: Side,
    pub position: String,
    pub started_utc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_measurement: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionsIndex {
    #[serde(default)]
    pub sessions: Vec<SessionRecord>,
}

/// Load `drivers/sessions.yaml`.
pub fn load_sessions(store: &XoProjectStore) -> Result<SessionsIndex, String> {
    let p = store.root().join("drivers/sessions.yaml");
    if !p.is_file() {
        return Ok(SessionsIndex::default());
    }
    let text = std::fs::read_to_string(&p)
        .map_err(|e| format!("failed to read drivers/sessions.yaml: {e}"))?;
    serde_yaml::from_str(&text)
        .map_err(|e| format!("failed to parse drivers/sessions.yaml: {e}"))
}

/// Start a new measurement session (`xo_session_start`, §6.7, B-16).
pub fn start_session(
    store: &XoProjectStore,
    side: Side,
    position: String,
    notes: Option<String>,
    actor: AuthorKind,
) -> Result<SessionRecord, String> {
    let _lock = ProjectLock::acquire(store.root())?;
    // F2-9: Validate that the requested position is declared in project.yaml.
    let proj = store.load_project()?;
    if !proj.measurement.positions.is_empty()
        && !proj.measurement.positions.contains_key(&position)
    {
        let valid: Vec<&str> = proj
            .measurement
            .positions
            .keys()
            .map(String::as_str)
            .collect();
        return Err(format!(
            "unknown position '{position}' (defined positions: {})",
            valid.join(", ")
        ));
    }
    let mut idx = load_sessions(store)?;
    // Compute monotonic session ID across both sessions.yaml and journal/ids.yaml (B-16).
    let mut max_num = idx
        .sessions
        .iter()
        .filter_map(|s| s.id.strip_prefix("SE")?.parse::<u32>().ok())
        .max()
        .unwrap_or(0);
    if let Ok((events, _)) = store.read_journal_tolerant() {
        for ev in events {
            if let Some(oid) = ev.object_id
                && let Some(n) = oid.strip_prefix("SE").and_then(|s| s.parse::<u32>().ok())
            {
                max_num = max_num.max(n);
            }
        }
    }
    let next_num = max_num + 1;
    let id = format!("SE{next_num:04}");
    let rec = SessionRecord {
        id: id.clone(),
        side,
        position: position.clone(),
        started_utc: now_utc_iso8601(),
        control_measurement: None,
        notes,
    };
    idx.sessions.push(rec.clone());
    let yaml = serde_yaml::to_string(&idx)
        .map_err(|e| format!("serialize sessions.yaml: {e}"))?;
    atomic_write_str(&store.root().join("drivers/sessions.yaml"), &yaml)?;
    store.append_journal_unlocked(&JournalEvent::new(
        "session_started",
        actor,
        Some(side),
        Some(id.clone()),
        format!("started session {id} ({}, pos={position})", side.as_str()),
    ))?;
    let _ = auto_commit_project(
        store.root(),
        store.slug(),
        &format!("session {id} ({}, pos={position})", side.as_str()),
        actor,
    );
    Ok(rec)
}

/// Compare naked control sweeps between two different sessions to detect mic/speaker position drift
/// (§6.7, §7.4 step 3b). Returns `None` if A and B are in the same session or lack matching naked
/// control sweeps.
pub fn check_session_control_drift(
    store: &XoProjectStore,
    meta_a: &XoMeasurementMeta,
    meta_b: &XoMeasurementMeta,
    bands: &[BandSpec],
    threshold_db: f64,
    actor: AuthorKind,
) -> Result<Option<SessionDriftReport>, String> {
    let (Some(sa), Some(sb)) = (&meta_a.session, &meta_b.session) else {
        return Ok(None);
    };
    if sa == sb || meta_a.side != meta_b.side {
        return Ok(None);
    }

    let all = list_measurements(store)?;
    let naked_in = |sess: &str| -> Vec<XoMeasurementMeta> {
        all.iter()
            .filter(|m| {
                m.side == meta_a.side
                    && m.position == meta_a.position
                    && m.kind == MeasurementKind::DriverNaked
                    && m.session.as_deref() == Some(sess)
            })
            .cloned()
            .collect()
    };

    let na = naked_in(sa);
    let nb = naked_in(sb);

    // Find a pair of naked sweeps of the same driver across session A and session B
    let pair = na.iter().find_map(|ma| {
        nb.iter()
            .find(|mb| mb.active_ways == ma.active_ways)
            .map(|mb| (ma, mb))
    });
    let Some((ctrl_a, ctrl_b)) = pair else {
        return Ok(None);
    };

    let _ = compute_and_store_digest(store, &ctrl_a.id, false, actor)?;
    let _ = compute_and_store_digest(store, &ctrl_b.id, false, actor)?;
    let ca = load_curves(store, &ctrl_a.id)?;
    let cb = load_curves(store, &ctrl_b.id)?;

    let mut max_rms = 0.0_f64;
    for b in bands {
        let mut sq = Vec::new();
        for (ra, rb) in ca.rows.iter().zip(cb.rows.iter()) {
            if ra.valid
                && rb.valid
                && ra.freq_hz >= b.range_hz[0]
                && ra.freq_hz <= b.range_hz[1]
            {
                let d = ra.spl_db_s6 - rb.spl_db_s6;
                if d.is_finite() {
                    sq.push(d * d);
                }
            }
        }
        if !sq.is_empty() {
            let rms = (sq.iter().sum::<f64>() / sq.len() as f64).sqrt();
            max_rms = max_rms.max(rms);
        }
    }

    let drifted = max_rms > threshold_db;
    let warning = if drifted {
        Some(format!(
            "position_drift: naked control sweeps {} ({sa}) vs {} ({sb}) drifted by {max_rms:.2} dB (> {threshold_db:.2} dB threshold)",
            ctrl_a.id, ctrl_b.id
        ))
    } else {
        None
    };

    Ok(Some(SessionDriftReport {
        session_a: sa.clone(),
        session_b: sb.clone(),
        control_a: ctrl_a.id.clone(),
        control_b: ctrl_b.id.clone(),
        max_band_drift_db: (max_rms * 100.0).round() / 100.0,
        threshold_db: (threshold_db * 100.0).round() / 100.0,
        drifted,
        warning,
    }))
}
