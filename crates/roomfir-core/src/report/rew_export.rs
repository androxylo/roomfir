// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Suite room-profile exporter (`ap.room_profile/1`: `profile.yaml`, `ir_352800.f64.wav`,
//! `ir_384000.f64.wav`, `curve.csv`, `peak_expansion.csv`, `report.md`) and REW-importable `.txt`
//! overlay exports.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use ap_dsp::convolution::{WavOutputFormat, write_stereo_wav};
use realfft::RealFftPlanner;
use serde::{Deserialize, Serialize};

use crate::analysis::{LogFreqGrid, mag_to_db};
use crate::config::RoomfirConfig;
use crate::design::DesignResult;
use crate::design::synthesize::SynthesizedStereoFilter;
use crate::report::criteria::{CriteriaReport, evaluate_criteria};
use crate::report::peak_expansion::{
    PeakExpansionTable, compute_peak_expansion, format_peak_expansion_csv,
};

/// Schema identifier for the suite room-profile manifest (ULTIMATE §2).
pub const ROOM_PROFILE_SCHEMA: &str = "ap.room_profile/1";

/// Per-rate filter metadata recorded inside `profile.yaml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileFilterSummary {
    pub file: String,
    pub sample_rate_hz: u32,
    pub taps: usize,
    pub max_boost_db: f64,
    pub l1_norm_db: f64,
    pub truncation_error_db: f64,
    pub ultrasonic_max_dev_db: f64,
    pub folded_delay_samples: [f64; 2],
    pub content_hash: String,
}

/// Per-channel diagnostic summary recorded inside `profile.yaml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileChannelSummary {
    pub primary_label: String,
    pub position_count: usize,
    pub lf_rolloff_hz: f64,
    pub primary_bass_resonance_hz: Option<f64>,
    pub primary_bass_prominence_db: Option<f64>,
    pub top_decay_peaks_hz: Vec<f64>,
    pub top_harmonic_peaks_hz: Vec<f64>,
    pub guarded_null_bins: usize,
}

/// Top-level `profile.yaml` manifest (`schema: ap.room_profile/1`, ULTIMATE §2 & §12.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomProfileManifest {
    pub schema: String,
    pub evidence_step: u8,
    pub input_source: String,
    pub parent_profile: Option<String>,
    pub config: RoomfirConfig,
    pub lr_level_mismatch_db: f64,
    pub headroom_shift_db: f64,
    pub left: ProfileChannelSummary,
    pub right: ProfileChannelSummary,
    pub filter_352800: ProfileFilterSummary,
    pub filter_384000: ProfileFilterSummary,
    pub peak_expansion_worst_db: f64,
    pub criteria: CriteriaReport,
    pub next_measurement_guidance: String,
}

/// Paths of every file written by [`export_room_profile`].
#[derive(Debug, Clone)]
pub struct ExportedProfilePaths {
    pub dir: PathBuf,
    pub profile_yaml: PathBuf,
    pub wav_352800: PathBuf,
    pub wav_384000: PathBuf,
    pub curve_csv: PathBuf,
    pub peak_expansion_csv: PathBuf,
    pub report_md: PathBuf,
    pub rew_dir: PathBuf,
}

/// Compute a deterministic 128-bit FNV-1a fingerprint matching `ap-dsp`'s canonical stereo IR hash.
pub fn stereo_ir_fingerprint(sample_rate_hz: u32, left: &[f64], right: &[f64]) -> String {
    const FNV_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const FNV_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut h = FNV_OFFSET;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u128::from(b);
            h = h.wrapping_mul(FNV_PRIME);
        }
    };
    feed(&sample_rate_hz.to_le_bytes());
    feed(&(left.len() as u64).to_le_bytes());
    for (&l, &r) in left.iter().zip(right.iter()) {
        let lb = if l == 0.0 { 0.0_f64.to_bits() } else { l.to_bits() };
        let rb = if r == 0.0 { 0.0_f64.to_bits() } else { r.to_bits() };
        feed(&lb.to_le_bytes());
        feed(&rb.to_le_bytes());
    }
    format!("fnv1a128:{h:032x}")
}

/// Export a complete versioned `ap.room_profile/1` directory (WAVs, `profile.yaml`, `curve.csv`,
/// `peak_expansion.csv`, `report.md`, and REW-importable `.txt` overlays).
pub fn export_room_profile(
    out_dir: &Path,
    input_source: &str,
    design: &DesignResult,
    cfg: &RoomfirConfig,
    wav_format: WavOutputFormat,
) -> Result<(RoomProfileManifest, PeakExpansionTable, ExportedProfilePaths), String> {
    fs::create_dir_all(out_dir)
        .map_err(|e| format!("failed to create profile dir '{}': {e}", out_dir.display()))?;
    let rew_dir = out_dir.join("rew");
    fs::create_dir_all(&rew_dir)
        .map_err(|e| format!("failed to create rew export dir '{}': {e}", rew_dir.display()))?;

    let ext = match wav_format {
        WavOutputFormat::Float64 => "f64.wav",
        WavOutputFormat::Float32 => "f32.wav",
    };
    let name_352 = format!("ir_352800.{ext}");
    let name_384 = format!("ir_384000.{ext}");
    let wav_352800 = out_dir.join(&name_352);
    let wav_384000 = out_dir.join(&name_384);

    // 1. Write 352.8 kHz and 384 kHz stereo WAVs via ap-dsp.
    write_stereo_wav(
        &wav_352800,
        design.filter_352800.sample_rate_hz,
        &design.filter_352800.left,
        &design.filter_352800.right,
        wav_format,
    )?;
    write_stereo_wav(
        &wav_384000,
        design.filter_384000.sample_rate_hz,
        &design.filter_384000.left,
        &design.filter_384000.right,
        wav_format,
    )?;

    // 2. Evaluate C1-C7 on realized FIRs and compute per-band peak expansion.
    let criteria = evaluate_criteria(design, cfg)?;
    let peak_table = compute_peak_expansion(
        &design.filter_384000.left,
        &design.filter_384000.right,
        design.filter_384000.sample_rate_hz,
    )?;

    // 3. Write curve.csv (0 Hz - 192 kHz magnitude & group delay on 384k filter) and peak_expansion.csv.
    let curve_csv_path = out_dir.join("curve.csv");
    let curve_csv_str = build_curve_csv(&design.filter_384000)?;
    fs::write(&curve_csv_path, curve_csv_str)
        .map_err(|e| format!("failed to write '{}': {e}", curve_csv_path.display()))?;

    let peak_csv_path = out_dir.join("peak_expansion.csv");
    fs::write(&peak_csv_path, format_peak_expansion_csv(&peak_table))
        .map_err(|e| format!("failed to write '{}': {e}", peak_csv_path.display()))?;

    // 4. Write REW-importable .txt overlays.
    let freqs = &design.inspection.grid.freqs_hz;
    write_rew_fr_txt(&rew_dir.join("L_target.txt"), "Left adaptive target", freqs, &design.inspection.left_target.target_db)?;
    write_rew_fr_txt(&rew_dir.join("R_target.txt"), "Right adaptive target", freqs, &design.inspection.right_target.target_db)?;
    write_rew_fr_txt(&rew_dir.join("L_predicted.txt"), "Left predicted response", freqs, &design.left_correction.predicted_db)?;
    write_rew_fr_txt(&rew_dir.join("R_predicted.txt"), "Right predicted response", freqs, &design.right_correction.predicted_db)?;
    write_rew_fr_txt(&rew_dir.join("L_correction.txt"), "Left correction curve", freqs, &design.left_correction.correction_db)?;
    write_rew_fr_txt(&rew_dir.join("R_correction.txt"), "Right correction curve", freqs, &design.right_correction.correction_db)?;

    // 5. Build manifest (`profile.yaml`) and human-readable `report.md`.
    let pos_count = design
        .inspection
        .left
        .spatial
        .position_count
        .min(design.inspection.right.spatial.position_count);
    let evidence_step: u8 = if pos_count >= 5 {
        3
    } else if pos_count >= 2 {
        2
    } else {
        0
    };
    let next_measurement_guidance = match evidence_step {
        0 => "Step 1: measure L and R at the main seat with the mic pointed vertically (90 deg cal) plus an L+R sum sweep, with REW acoustic timing reference enabled, to unlock top-octave trust and L/R delay alignment.".to_string(),
        2 => "Step 3: add front/back and +/-15 cm height positions to sharpen spatial variance trust and modal null guards.".to_string(),
        _ => "Run closed-loop acoustic verification (REW file-playback sweep through audiophile_player) to confirm C8.".to_string(),
    };

    let manifest = RoomProfileManifest {
        schema: ROOM_PROFILE_SCHEMA.to_string(),
        evidence_step,
        input_source: input_source.to_string(),
        parent_profile: None,
        config: cfg.clone(),
        lr_level_mismatch_db: design.inspection.alignment.lr_level_mismatch_db,
        headroom_shift_db: design.inspection.alignment.headroom_shift_db,
        left: summarize_channel(&design.inspection.left),
        right: summarize_channel(&design.inspection.right),
        filter_352800: summarize_filter(&name_352, &design.filter_352800),
        filter_384000: summarize_filter(&name_384, &design.filter_384000),
        peak_expansion_worst_db: peak_table.overall_worst_db,
        criteria,
        next_measurement_guidance,
    };

    let profile_yaml = out_dir.join("profile.yaml");
    let yaml_str = serde_yaml::to_string(&manifest)
        .map_err(|e| format!("failed to serialize profile.yaml: {e}"))?;
    fs::write(&profile_yaml, yaml_str)
        .map_err(|e| format!("failed to write '{}': {e}", profile_yaml.display()))?;

    let report_md = out_dir.join("report.md");
    fs::write(&report_md, render_report_markdown(&manifest, &peak_table))
        .map_err(|e| format!("failed to write '{}': {e}", report_md.display()))?;

    let paths = ExportedProfilePaths {
        dir: out_dir.to_path_buf(),
        profile_yaml,
        wav_352800,
        wav_384000,
        curve_csv: curve_csv_path,
        peak_expansion_csv: peak_csv_path,
        report_md,
        rew_dir,
    };

    Ok((manifest, peak_table, paths))
}

/// Render a human-readable Markdown design report (`report.md`, ULTIMATE §9).
pub fn render_report_markdown(
    m: &RoomProfileManifest,
    peak_table: &PeakExpansionTable,
) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "# roomfir Room Profile Report (`{}`)", m.schema);
    let _ = writeln!(s);
    let _ = writeln!(s, "- **Input:** `{}`", m.input_source);
    let _ = writeln!(s, "- **Evidence step:** Step {}", m.evidence_step);
    let _ = writeln!(s, "- **L/R level mismatch:** `{:+.2} dB` | **Headroom shift:** `{:+.2} dB`", m.lr_level_mismatch_db, m.headroom_shift_db);
    let _ = writeln!(s, "- **Overall criteria pass:** {}", if m.criteria.all_passed { "PASS" } else { "REVIEW NEEDED" });
    let _ = writeln!(s);

    let _ = writeln!(s, "## Synthesized 8fS Filters");
    let _ = writeln!(s, "| Rate | File | Taps | Realized `G_c` | `L1` | Ultrasonic Dev (C7) | Truncation |");
    let _ = writeln!(s, "|---:|---|---:|---:|---:|---:|---:|");
    for f in [&m.filter_352800, &m.filter_384000] {
        let _ = writeln!(
            s,
            "| {} Hz | `{}` | {} | {:.2} dB | {:.2} dB | {:.4} dB | {:.1} dB |",
            f.sample_rate_hz,
            f.file,
            f.taps,
            f.max_boost_db,
            f.l1_norm_db,
            f.ultrasonic_max_dev_db,
            f.truncation_error_db
        );
    }
    let _ = writeln!(s);

    let _ = writeln!(s, "## Acceptance Criteria (C1–C7)");
    let _ = writeln!(s, "| Criterion | Status | Detail |");
    let _ = writeln!(s, "|---|---|---|");
    for c in &m.criteria.checks {
        let _ = writeln!(
            s,
            "| **{}** | {} | {} |",
            c.id,
            if c.passed { "PASS" } else { "FAIL" },
            c.summary
        );
    }
    let _ = writeln!(s);

    let _ = writeln!(s, "## Channel Diagnostics");
    for (side, ch) in [("Left", &m.left), ("Right", &m.right)] {
        let _ = writeln!(
            s,
            "- **{side} (`{}`):** {} pos, LF −6 dB rolloff `{:.1} Hz`, primary bass resonance `{:?} Hz` ({:?} dB), guarded null bins `{}`, top decay ridges `{:?}`, top harmonic peaks `{:?}`",
            ch.primary_label,
            ch.position_count,
            ch.lf_rolloff_hz,
            ch.primary_bass_resonance_hz.map(|f| (f * 10.0).round() / 10.0),
            ch.primary_bass_prominence_db.map(|d| (d * 10.0).round() / 10.0),
            ch.guarded_null_bins,
            ch.top_decay_peaks_hz,
            ch.top_harmonic_peaks_hz
        );
    }
    let _ = writeln!(s);

    let _ = writeln!(
        s,
        "## Clipping Contract (`peak_expansion.csv`)\n- Worst-case 1/3-octave peak expansion: **`{:+.2} dB`** (`{:.3}x`) across {} bands.",
        peak_table.overall_worst_db,
        peak_table.overall_worst_ratio,
        peak_table.rows.len()
    );
    let _ = writeln!(s);
    let _ = writeln!(s, "## Next Measurement Guidance\n{}", m.next_measurement_guidance);
    s
}

fn summarize_channel(ch: &crate::design::ChannelAnalysis) -> ProfileChannelSummary {
    let top_decay_peaks_hz = ch
        .decay
        .as_ref()
        .map(|d| {
            d.peaks
                .iter()
                .take(5)
                .map(|p| (p.freq_hz * 10.0).round() / 10.0)
                .collect()
        })
        .unwrap_or_default();
    let top_harmonic_peaks_hz = ch
        .harmonics
        .as_ref()
        .map(|h| {
            h.peaks
                .iter()
                .take(5)
                .map(|p| (p.freq_hz * 10.0).round() / 10.0)
                .collect()
        })
        .unwrap_or_default();
    let guarded_null_bins = ch
        .null_guard
        .is_non_min_phase_null
        .iter()
        .zip(ch.null_guard.is_position_null.iter())
        .filter(|(a, b)| **a || **b)
        .count();

    ProfileChannelSummary {
        primary_label: ch.primary_label.clone(),
        position_count: ch.spatial.position_count,
        lf_rolloff_hz: ch.bass.lf_rolloff_hz,
        primary_bass_resonance_hz: ch.bass.primary_resonance.map(|r| r.freq_hz),
        primary_bass_prominence_db: ch.bass.primary_resonance.map(|r| r.prominence_db),
        top_decay_peaks_hz,
        top_harmonic_peaks_hz,
        guarded_null_bins,
    }
}

fn summarize_filter(file: &str, f: &SynthesizedStereoFilter) -> ProfileFilterSummary {
    ProfileFilterSummary {
        file: file.to_string(),
        sample_rate_hz: f.sample_rate_hz,
        taps: f.taps,
        max_boost_db: f.realized_gains.max_boost_db,
        l1_norm_db: f.realized_gains.l1_norm_db,
        truncation_error_db: f.truncation_error_db,
        ultrasonic_max_dev_db: f.ultrasonic_max_dev_db,
        folded_delay_samples: [f.folded_delay_samples.0, f.folded_delay_samples.1],
        content_hash: stereo_ir_fingerprint(f.sample_rate_hz, &f.left, &f.right),
    }
}

fn write_rew_fr_txt(path: &Path, title: &str, freqs: &[f64], db: &[f64]) -> Result<(), String> {
    let mut s = format!("* roomfir export: {title}\n* Freq(Hz) SPL(dB)\n");
    for (&f, &v) in freqs.iter().zip(db.iter()) {
        let _ = writeln!(s, "{f:.4}\t{v:.4}");
    }
    fs::write(path, s).map_err(|e| format!("failed to write REW export '{}': {e}", path.display()))
}

/// Build `curve.csv` (`freq_hz,left_mag_db,right_mag_db,left_gd_ms,right_gd_ms`) from `10 Hz` up to
/// `192 kHz` (Nyquist of `384 kHz`, ULTIMATE §2 / §8.2).
fn build_curve_csv(filter: &SynthesizedStereoFilter) -> Result<String, String> {
    let fft_len = filter.left.len().next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let mut scratch = r2c.make_scratch_vec();
    let mut buf = vec![0.0_f64; fft_len];

    buf[..filter.left.len()].copy_from_slice(&filter.left);
    let mut spec_l = r2c.make_output_vec();
    r2c.process_with_scratch(&mut buf, &mut spec_l, &mut scratch)
        .map_err(|e| format!("curve.csv L FFT failed: {e}"))?;

    buf.fill(0.0);
    buf[..filter.right.len()].copy_from_slice(&filter.right);
    let mut spec_r = r2c.make_output_vec();
    r2c.process_with_scratch(&mut buf, &mut spec_r, &mut scratch)
        .map_err(|e| format!("curve.csv R FFT failed: {e}"))?;

    let fs = f64::from(filter.sample_rate_hz);
    let bin_hz = fs / (fft_len as f64);
    let max_bin = fft_len / 2;
    let nyq = fs * 0.5;
    let grid = LogFreqGrid::new(10.0, nyq, 24.0)?;

    let mut out = String::from("freq_hz,left_mag_db,right_mag_db,left_gd_ms,right_gd_ms\n");
    // Include DC row (0 Hz).
    let _ = writeln!(
        out,
        "0.0,{:.4},{:.4},0.0000,0.0000",
        mag_to_db(spec_l[0].norm()),
        mag_to_db(spec_r[0].norm())
    );

    let two_pi_df = 2.0 * std::f64::consts::PI * bin_hz;
    for &f in &grid.freqs_hz {
        let k = ((f / bin_hz).round() as usize).clamp(1, max_bin - 1);
        let ml = mag_to_db(spec_l[k].norm());
        let mr = mag_to_db(spec_r[k].norm());
        let gdl = -((spec_l[k + 1] * spec_l[k].conj()).arg()) / two_pi_df * 1_000.0;
        let gdr = -((spec_r[k + 1] * spec_r[k].conj()).arg()) / two_pi_df * 1_000.0;
        let _ = writeln!(out, "{f:.2},{ml:.4},{mr:.4},{gdl:.4},{gdr:.4}");
    }
    Ok(out)
}
