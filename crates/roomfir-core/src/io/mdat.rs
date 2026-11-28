// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Native pure-Rust REW `.mdat` measurement extractor built on [`crate::io::java_ser`].

use std::fs;
use std::path::Path;

use crate::analysis::argmax_abs;
use crate::io::java_ser::{JavaArray, JavaObject, JavaStream};
use crate::io::{
    CalibrationState, FrequencyResponse, HarmonicDistortion, Measurement, MeasurementSet,
    classify_channel,
};

const MEAS_DATA_CLASS: &str = "roomeqwizard.MeasData";

/// Load and extract all REW measurements from an `.mdat` file on disk.
pub fn load_mdat(path: &Path) -> Result<MeasurementSet, String> {
    let bytes = fs::read(path)
        .map_err(|e| format!("failed to read REW .mdat '{}': {e}", path.display()))?;
    parse_mdat_bytes(&bytes)
        .map_err(|e| format!("failed to parse REW .mdat '{}': {e}", path.display()))
}

/// Extract all `roomeqwizard.MeasData` records from raw `.mdat` bytes.
pub fn parse_mdat_bytes(bytes: &[u8]) -> Result<MeasurementSet, String> {
    let stream = JavaStream::parse(bytes)?;
    let meas_objs = stream.top_level_objects(MEAS_DATA_CLASS);
    if meas_objs.is_empty() {
        return Err("no roomeqwizard.MeasData objects found in .mdat stream".to_string());
    }

    let mut set = MeasurementSet::default();
    for (idx, obj) in meas_objs.into_iter().enumerate() {
        let meas = extract_measurement(&stream, obj, idx)?;
        set.push(meas);
    }
    Ok(set)
}

fn extract_measurement(
    stream: &JavaStream,
    obj: &JavaObject,
    index: usize,
) -> Result<Measurement, String> {
    let label = stream
        .field(obj, "shortDesc")
        .and_then(|v| stream.as_str(v))
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            stream
                .field(obj, "title")
                .and_then(|v| stream.as_str(v))
                .filter(|s| !s.trim().is_empty())
        })
        .map(str::to_string)
        .unwrap_or_else(|| format!("measurement_{index}"));

    let output_name = stream
        .field(obj, "outputName")
        .and_then(|v| stream.as_str(v))
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let input_source_name = stream
        .field(obj, "sourceFileName")
        .and_then(|v| stream.as_str(v))
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let channel = classify_channel(&label, output_name.as_deref());

    // Extract sampleRate from int, long, or float/double without silent 48 kHz fallback (M2).
    let sample_rate_opt: Option<u32> = stream
        .field(obj, "sampleRate")
        .and_then(|v| {
            stream
                .as_i64(v)
                .or_else(|| stream.as_f64(v).filter(|x| x.is_finite()).map(|x| x.round() as i64))
        })
        .and_then(|sr| u32::try_from(sr).ok())
        .filter(|&sr| sr > 0);

    let uses_embedded_cal = stream
        .field(obj, "usesEmbeddedCalData")
        .and_then(|v| stream.as_bool(v))
        .unwrap_or(false);
    let cal_state = if uses_embedded_cal {
        CalibrationState::Embedded
    } else {
        CalibrationState::Uncalibrated
    };

    let spl_offset_db = stream
        .field(obj, "splCalOffset")
        .and_then(|v| stream.as_f64(v))
        .filter(|v| v.is_finite())
        .unwrap_or(0.0);

    // Extract time-domain impulse response & timing metadata from `irData`.
    let mut ir = None;
    let mut ir_peak_index = None;
    let mut ir_start_time_s = 0.0;
    let mut used_timing_ref = false;
    let mut timing_offset_s = 0.0;
    let mut ir_derived_sr: Option<u32> = None;

    if let Some(ir_data) = stream.field(obj, "irData").and_then(|v| stream.as_object(v)) {
        used_timing_ref = stream
            .field(ir_data, "usedTimingRef")
            .and_then(|v| stream.as_bool(v))
            .unwrap_or(false);
        timing_offset_s = stream
            .field(ir_data, "timingOffset")
            .and_then(|v| stream.as_f64(v))
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);

        if let Some(sampled) = stream.field(ir_data, "ir").and_then(|v| stream.as_object(v)) {
            if let Some(dt) = stream
                .field(sampled, "T")
                .and_then(|v| stream.as_f64(v))
                .filter(|&t| t.is_finite() && t > 0.0)
            {
                let sr = (1.0 / dt).round();
                if sr.is_finite() && sr >= 1_000.0 && sr <= 1_000_000.0 {
                    ir_derived_sr = Some(sr as u32);
                }
            }
            if let Some(start_t) = stream
                .field(sampled, "startTime")
                .and_then(|v| stream.as_f64(v))
                .filter(|v| v.is_finite())
            {
                ir_start_time_s = start_t;
            }
            if let Some(raw_f32) = stream
                .field(sampled, "data")
                .and_then(|v| stream.as_f32_slice(v))
                && !raw_f32.is_empty()
            {
                let samples: Vec<f64> = raw_f32.iter().map(|&s| f64::from(s)).collect();
                if samples.iter().any(|v| !v.is_finite()) {
                    return Err(format!("non-finite IR sample in measurement '{label}'"));
                }
                let peak_idx = stream
                    .field(sampled, "absMaxIndex")
                    .and_then(|v| stream.as_i64(v))
                    .and_then(|i| usize::try_from(i).ok())
                    .filter(|&i| i < samples.len())
                    .or_else(|| argmax_abs(&samples));
                ir_peak_index = peak_idx;
                ir = Some(samples);
            }
        }
    }

    let sample_rate_hz = sample_rate_opt.or(ir_derived_sr);
    if ir.is_some() && sample_rate_hz.is_none() {
        return Err(format!(
            "measurement '{label}' contains an impulse response but has no valid sampleRate"
        ));
    }

    let fr = extract_frequency_response(stream, obj);
    let distortion = extract_distortion(stream, obj);

    Ok(Measurement {
        label,
        channel,
        sample_rate_hz,
        ir,
        ir_peak_index,
        ir_start_time_s,
        used_timing_ref,
        timing_offset_s,
        uses_embedded_cal,
        cal_state,
        spl_offset_db,
        output_name,
        input_source_name,
        active_profile_hash: None,
        mic_angle_deg: None,
        position_label: None,
        fr,
        distortion,
    })
}

fn extract_frequency_response(stream: &JavaStream, obj: &JavaObject) -> Option<FrequencyResponse> {
    let spl_f32 = stream
        .field(obj, "splValues")
        .and_then(|v| stream.as_f32_slice(v))?;
    if spl_f32.is_empty() {
        return None;
    }
    let start_freq = stream
        .field(obj, "startFreq")
        .and_then(|v| stream.as_f64(v))
        .filter(|&v| v.is_finite() && v > 0.0)?;
    let is_log = stream
        .field(obj, "isLogSpaced")
        .and_then(|v| stream.as_bool(v))
        .unwrap_or(true);

    let n = spl_f32.len();
    let mut freqs_hz = Vec::with_capacity(n);
    if is_log {
        let log_step = stream
            .field(obj, "logStep")
            .and_then(|v| stream.as_f64(v))
            .filter(|&v| v.is_finite() && v > 1.0)
            .or_else(|| {
                let ppo = stream.field(obj, "ppo").and_then(|v| stream.as_f64(v))?;
                (ppo > 0.0).then(|| 2.0_f64.powf(1.0 / ppo))
            })?;
        for i in 0..n {
            freqs_hz.push(start_freq * log_step.powi(i as i32));
        }
    } else {
        let step = stream
            .field(obj, "freqStep")
            .and_then(|v| stream.as_f64(v))
            .filter(|&v| v.is_finite() && v > 0.0)?;
        for i in 0..n {
            freqs_hz.push(start_freq + (i as f64) * step);
        }
    }

    let spl_db: Vec<f64> = spl_f32.iter().map(|&v| f64::from(v)).collect();
    // Resolve f32 slice per branch so null `unwPhaseValues` cleanly falls back to `phaseValues` (L2).
    let phase_deg = stream
        .field(obj, "unwPhaseValues")
        .and_then(|v| stream.as_f32_slice(v))
        .filter(|p| p.len() == n)
        .or_else(|| {
            stream
                .field(obj, "phaseValues")
                .and_then(|v| stream.as_f32_slice(v))
                .filter(|p| p.len() == n)
        })
        .map(|p| p.iter().map(|&v| f64::from(v)).collect());

    Some(FrequencyResponse {
        freqs_hz,
        spl_db,
        phase_deg,
    })
}

fn extract_distortion(stream: &JavaStream, obj: &JavaObject) -> Option<HarmonicDistortion> {
    let dd = stream
        .field(obj, "distortionData")
        .and_then(|v| stream.as_object(v))?;
    let freqs_f32 = stream
        .field(dd, "freqs")
        .and_then(|v| stream.as_f32_slice(v))?;
    if freqs_f32.is_empty() {
        return None;
    }
    let n = freqs_f32.len();
    let freqs_hz: Vec<f64> = freqs_f32.iter().map(|&v| f64::from(v)).collect();

    let harm_arr = match stream.field(dd, "harmData").and_then(|v| stream.as_array(v))? {
        JavaArray::Object { elements, .. } => elements,
        _ => return None,
    };
    // REW stores harmData[1] = fundamental (H1) in dB SPL, harmData[2..] = H2..H9 in dB SPL.
    if harm_arr.len() < 3 {
        return None;
    }
    let fundamental_f32 = stream.as_f32_slice(&harm_arr[1])?;
    if fundamental_f32.len() != n {
        return None;
    }
    let fundamental_spl_db: Vec<f64> = fundamental_f32.iter().map(|&v| f64::from(v)).collect();

    let mut harmonics_spl_db = Vec::with_capacity(harm_arr.len() - 2);
    for slot in &harm_arr[2..] {
        if let Some(h_f32) = stream.as_f32_slice(slot)
            && h_f32.len() == n
        {
            harmonics_spl_db.push(h_f32.iter().map(|&v| f64::from(v)).collect());
        } else {
            break;
        }
    }

    let noise_floor_spl_db = stream
        .field(dd, "noiseFloorSPL")
        .and_then(|v| stream.as_f32_slice(v))
        .filter(|nf| nf.len() == n)
        .map(|nf| nf.iter().map(|&v| f64::from(v)).collect())
        .unwrap_or_else(|| vec![-200.0; n]);

    Some(HarmonicDistortion {
        freqs_hz,
        fundamental_spl_db,
        harmonics_spl_db,
        noise_floor_spl_db,
    })
}
