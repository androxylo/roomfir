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

/// One ordered measurement entry inside a REW `.mdat` file preserving its original index
/// and label for crossover project import (§6.2).
#[derive(Debug, Clone)]
pub struct MdatEntry {
    pub rew_index: usize,
    pub name: String,
    pub date: Option<String>,
    pub measurement: Measurement,
}

/// Load and extract all REW measurements from an `.mdat` file on disk.
pub fn load_mdat(path: &Path) -> Result<MeasurementSet, String> {
    let bytes = fs::read(path)
        .map_err(|e| format!("failed to read REW .mdat '{}': {e}", path.display()))?;
    parse_mdat_bytes(&bytes)
        .map_err(|e| format!("failed to parse REW .mdat '{}': {e}", path.display()))
}

/// Load ordered REW `.mdat` entries with original `rew_index`, `name`, and optional date (§6.2).
pub fn load_mdat_entries(path: &Path) -> Result<Vec<MdatEntry>, String> {
    let bytes = fs::read(path)
        .map_err(|e| format!("failed to read REW .mdat '{}': {e}", path.display()))?;
    parse_mdat_entries_bytes(&bytes)
        .map_err(|e| format!("failed to parse REW .mdat '{}': {e}", path.display()))
}

/// Extract ordered `roomeqwizard.MeasData` entries from raw `.mdat` bytes.
pub fn parse_mdat_entries_bytes(bytes: &[u8]) -> Result<Vec<MdatEntry>, String> {
    let stream = JavaStream::parse(bytes)?;
    let meas_objs = stream.top_level_objects(MEAS_DATA_CLASS);
    if meas_objs.is_empty() {
        return Err("no roomeqwizard.MeasData objects found in .mdat stream".to_string());
    }

    let mut entries = Vec::with_capacity(meas_objs.len());
    for (idx, obj) in meas_objs.into_iter().enumerate() {
        let meas = extract_measurement(&stream, obj, idx)?;
        let date = stream
            .field(obj, "date")
            .and_then(|v| stream.as_str(v))
            .or_else(|| {
                stream
                    .field(obj, "timeStamp")
                    .and_then(|v| stream.as_str(v))
            })
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string);
        entries.push(MdatEntry {
            rew_index: idx,
            name: meas.label.clone(),
            date,
            measurement: meas,
        });
    }
    Ok(entries)
}

/// Extract all `roomeqwizard.MeasData` records from raw `.mdat` bytes.
pub fn parse_mdat_bytes(bytes: &[u8]) -> Result<MeasurementSet, String> {
    let entries = parse_mdat_entries_bytes(bytes)?;
    let mut set = MeasurementSet::default();
    for entry in entries {
        set.push(entry.measurement);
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

    // Extract sampleRate from int, long, or float/double without silent 48 kHz fallback (M2/IO9).
    let sample_rate_opt: Option<u32> = stream
        .field(obj, "sampleRate")
        .and_then(|v| {
            stream.as_i64(v).or_else(|| {
                stream
                    .as_f64(v)
                    .filter(|x| x.is_finite())
                    .map(|x| x.round() as i64)
            })
        })
        .and_then(|sr| u32::try_from(sr).ok())
        .filter(|&sr| (8_000..=768_000).contains(&sr));

    let uses_embedded_cal = stream
        .field(obj, "usesEmbeddedCalData")
        .and_then(|v| stream.as_bool(v))
        .unwrap_or(false);
    // In REW, `usesEmbeddedCalData == false` does NOT guarantee the sweep was uncalibrated (a
    // standard external mic cal file loaded during capture leaves it false). Map false -> Unknown
    // so --cal cannot silently double-calibrate without --force-cal (IO5).
    let cal_state = if uses_embedded_cal {
        CalibrationState::Embedded
    } else {
        CalibrationState::Unknown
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

    if let Some(ir_data) = stream
        .field(obj, "irData")
        .and_then(|v| stream.as_object(v))
    {
        used_timing_ref = stream
            .field(ir_data, "usedTimingRef")
            .and_then(|v| stream.as_bool(v))
            .unwrap_or(false);
        timing_offset_s = stream
            .field(ir_data, "timingOffset")
            .and_then(|v| stream.as_f64(v))
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);

        if let Some(sampled) = stream
            .field(ir_data, "ir")
            .and_then(|v| stream.as_object(v))
        {
            if let Some(dt) = stream
                .field(sampled, "T")
                .and_then(|v| stream.as_f64(v))
                .filter(|&t| t.is_finite() && t > 0.0)
            {
                let sr = (1.0 / dt).round();
                if sr.is_finite() && (8_000.0..=768_000.0).contains(&sr) {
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
            if let Some(data_val) = stream.field(sampled, "data") {
                let samples_opt: Option<Vec<f64>> = if let Some(raw_f32) =
                    stream.as_f32_slice(data_val)
                {
                    Some(raw_f32.iter().map(|&s| f64::from(s)).collect())
                } else if let Some(raw_f64) = stream.as_f64_slice(data_val) {
                    Some(raw_f64.to_vec())
                } else if matches!(data_val, crate::io::java_ser::JavaValue::Null) {
                    None
                } else {
                    // Reject unexpected non-float/double IR data types instead of silently dropping IR (IO15).
                    return Err(format!(
                        "measurement '{label}' has unsupported irData.ir.data type (expected float[] or double[])"
                    ));
                };
                if let Some(samples) = samples_opt
                    && !samples.is_empty()
                {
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
    }

    // Verify agreement between `sampleRate` and `1/T` when both exist (IO9).
    if let (Some(sr_field), Some(sr_t)) = (sample_rate_opt, ir_derived_sr) {
        let rel_diff = (sr_field as f64 - sr_t as f64).abs() / (sr_field as f64);
        if rel_diff > 0.001 {
            return Err(format!(
                "measurement '{label}' sampleRate ({sr_field} Hz) disagrees with 1/T ({sr_t} Hz)"
            ));
        }
    }

    let sample_rate_hz = sample_rate_opt.or(ir_derived_sr);
    if ir.is_some() && sample_rate_hz.is_none() {
        return Err(format!(
            "measurement '{label}' contains an impulse response but has no valid sampleRate in [8000, 768000] Hz"
        ));
    }

    let fr = extract_frequency_response(stream, obj, &label)?;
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
        applied_cal: None,
        spl_offset_db,
        output_name,
        input_source_name,
        active_profile_hash: None,
        mic_angle_deg: None,
        position_label: None,
        position_m: None,
        fr,
        distortion,
    })
}

fn extract_frequency_response(
    stream: &JavaStream,
    obj: &JavaObject,
    label: &str,
) -> Result<Option<FrequencyResponse>, String> {
    let Some(spl_f32) = stream
        .field(obj, "splValues")
        .and_then(|v| stream.as_f32_slice(v))
    else {
        return Ok(None);
    };
    if spl_f32.is_empty() {
        return Ok(None);
    }
    let Some(start_freq) = stream
        .field(obj, "startFreq")
        .and_then(|v| stream.as_f64(v))
        .filter(|&v| v.is_finite() && v > 0.0)
    else {
        return Ok(None);
    };
    let is_log = stream
        .field(obj, "isLogSpaced")
        .and_then(|v| stream.as_bool(v))
        .unwrap_or(true);

    let n = spl_f32.len();
    let mut freqs_hz = Vec::with_capacity(n);
    if is_log {
        let Some(log_step) = stream
            .field(obj, "logStep")
            .and_then(|v| stream.as_f64(v))
            .filter(|&v| v.is_finite() && v > 1.0)
            .or_else(|| {
                let ppo = stream.field(obj, "ppo").and_then(|v| stream.as_f64(v))?;
                if !ppo.is_finite() || ppo <= 0.0 {
                    return None;
                }
                let step = 2.0_f64.powf(1.0 / ppo);
                (step.is_finite() && step > 1.0).then_some(step)
            })
        else {
            return Ok(None);
        };
        let mut f = start_freq;
        for i in 0..n {
            if i > 0 {
                f *= log_step;
            }
            if !f.is_finite() || f <= 0.0 {
                return Err(format!(
                    "measurement '{label}' FR log frequency grid overflowed to non-finite at bin {i}"
                ));
            }
            if i > 0 && f <= freqs_hz[i - 1] {
                return Err(format!(
                    "measurement '{label}' FR frequency grid is not strictly increasing at bin {i}"
                ));
            }
            freqs_hz.push(f);
        }
    } else {
        let Some(step) = stream
            .field(obj, "freqStep")
            .and_then(|v| stream.as_f64(v))
            .filter(|&v| v.is_finite() && v > 0.0)
        else {
            return Ok(None);
        };
        for i in 0..n {
            let f = start_freq + (i as f64) * step;
            if !f.is_finite() || f <= 0.0 {
                return Err(format!(
                    "measurement '{label}' FR linear frequency grid overflowed at bin {i}"
                ));
            }
            freqs_hz.push(f);
        }
    }

    let spl_db: Vec<f64> = spl_f32.iter().map(|&v| f64::from(v)).collect();
    if spl_db.iter().any(|v| !v.is_finite()) {
        return Err(format!(
            "measurement '{label}' contains non-finite splValues"
        ));
    }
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
        .map(|p| p.iter().map(|&v| f64::from(v)).collect::<Vec<f64>>())
        .filter(|p| p.iter().all(|v| v.is_finite()));

    Ok(Some(FrequencyResponse {
        freqs_hz,
        spl_db,
        phase_deg,
    }))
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

    let harm_arr = match stream
        .field(dd, "harmData")
        .and_then(|v| stream.as_array(v))?
    {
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

    // M6: When `noiseFloorSPL` is absent or mismatched, emit `NaN` (not a finite `-200 dB`) so
    // `analyze_harmonics` treats those bins as untrusted rather than fabricating > 190 dB SNR.
    let noise_floor_spl_db = stream
        .field(dd, "noiseFloorSPL")
        .and_then(|v| stream.as_f32_slice(v))
        .filter(|nf| nf.len() == n)
        .map(|nf| nf.iter().map(|&v| f64::from(v)).collect())
        .unwrap_or_else(|| vec![f64::NAN; n]);

    Some(HarmonicDistortion {
        freqs_hz,
        fundamental_spl_db,
        harmonics_spl_db,
        noise_floor_spl_db,
    })
}
