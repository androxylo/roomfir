// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Deterministic synthetic 5-seat stereo room generator ported from `proto/synth_room.py`
//! (Issue #18 `roomfir-fir-review-2026-12-23`).

#![allow(dead_code)]

use std::f64::consts::PI;

use roomfir_core::analysis::find_direct_arrival;
use roomfir_core::io::{CalibrationState, Channel, Measurement, MeasurementSet};

pub const SYNTH_FS_HZ: u32 = 48_000;
pub const SYNTH_LEN: usize = 48_000; // 1.0 s

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scenario {
    Modes,
    Dips,
}

/// Deterministic xorshift64* PRNG with Box-Muller standard normal sampling.
struct Rng {
    state: u64,
    spare: Option<f64>,
}

impl Rng {
    fn new(seed: u64) -> Self {
        // SplitMix64 scramble so small integer seeds start well-mixed.
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        Self {
            state: z.max(1),
            spare: None,
        }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn uniform01(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    fn uniform(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.uniform01()
    }

    fn standard_normal(&mut self) -> f64 {
        if let Some(s) = self.spare.take() {
            return s;
        }
        let u1 = self.uniform01().max(1e-12);
        let u2 = self.uniform01();
        let r = (-2.0 * u1.ln()).sqrt();
        let theta = 2.0 * PI * u2;
        self.spare = Some(r * theta.sin());
        r * theta.cos()
    }
}

fn biquad(b: [f64; 3], a: [f64; 3], x: &[f64]) -> Vec<f64> {
    let mut y = vec![0.0_f64; x.len()];
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    for (i, &xi) in x.iter().enumerate() {
        let yi = b[0] * xi + b[1] * x1 + b[2] * x2 - a[1] * y1 - a[2] * y2;
        x2 = x1;
        x1 = xi;
        y2 = y1;
        y1 = yi;
        y[i] = yi;
    }
    y
}

fn hp2(f0: f64, q: f64, fs: f64) -> ([f64; 3], [f64; 3]) {
    let w = 2.0 * PI * f0 / fs;
    let al = w.sin() / (2.0 * q);
    let c = w.cos();
    let a0 = 1.0 + al;
    (
        [(1.0 + c) * 0.5 / a0, -(1.0 + c) / a0, (1.0 + c) * 0.5 / a0],
        [1.0, -2.0 * c / a0, (1.0 - al) / a0],
    )
}

fn peak(f0: f64, q: f64, gain_db: f64, fs: f64) -> ([f64; 3], [f64; 3]) {
    let a_lin = 10.0_f64.powf(gain_db / 40.0);
    let w = 2.0 * PI * f0 / fs;
    let al = w.sin() / (2.0 * q);
    let c = w.cos();
    let a0 = 1.0 + al / a_lin;
    (
        [
            (1.0 + al * a_lin) / a0,
            -2.0 * c / a0,
            (1.0 - al * a_lin) / a0,
        ],
        [1.0, -2.0 * c / a0, (1.0 - al / a_lin) / a0],
    )
}

fn lp1(x: &[f64], fc: f64, fs: f64) -> Vec<f64> {
    let a = (-2.0 * PI * fc / fs).exp();
    let mut y = vec![0.0_f64; x.len()];
    let mut acc = 0.0_f64;
    for (i, &xi) in x.iter().enumerate() {
        acc = (1.0 - a) * xi + a * acc;
        y[i] = acc;
    }
    y
}

const MODES: [(f64, f64, f64); 10] = [
    (31.0, 0.70, 0.010),
    (47.0, 1.10, 0.020),
    (58.0, 0.55, 0.010),
    (71.0, 0.50, 0.008),
    (87.0, 0.90, 0.012),
    (98.0, 0.45, 0.006),
    (116.0, 0.40, 0.005),
    (134.0, 0.40, 0.005),
    (152.0, 0.35, 0.004),
    (180.0, 0.35, 0.004),
];

pub fn synth_position_ir(seed: u64, side: usize, scenario: Scenario) -> Vec<f64> {
    let fs = f64::from(SYNTH_FS_HZ);
    let mut rng = Rng::new(seed);
    let t0 = (0.004 * fs) as usize;
    let mut ir = vec![0.0_f64; SYNTH_LEN];
    ir[t0] = 1.0;

    let base_refl: &[(f64, f64)] = match scenario {
        Scenario::Modes => &[
            (2.9, 0.55),
            (5.3, 0.40),
            (6.8, 0.30),
            (11.5, 0.28),
            (17.0, 0.20),
        ],
        Scenario::Dips => &[
            (1.2, 0.80),
            (2.9, 0.55),
            (5.3, 0.40),
            (6.8, 0.30),
            (11.5, 0.28),
            (17.0, 0.20),
        ],
    };
    for &(d_ms, g) in base_refl {
        let d = d_ms * (1.0 + 0.08 * rng.standard_normal());
        let k = t0 + (d * 1e-3 * fs).max(1.0) as usize;
        if k < SYNTH_LEN {
            let sign = if rng.uniform01() < 0.3 { -1.0 } else { 1.0 };
            ir[k] += g * (1.0 + 0.15 * rng.standard_normal()) * sign;
        }
    }

    // LF boundary reflection stronger than direct -> non-minimum-phase dip (~110-125 Hz).
    let mut lf = vec![0.0_f64; SYNTH_LEN];
    let tau = (4.2 + 0.25 * rng.standard_normal()) * 1e-3;
    let k_lf = (t0 as isize + (tau * fs) as isize).clamp(0, (SYNTH_LEN - 1) as isize) as usize;
    lf[k_lf] = 1.15;
    let mut dir_imp = vec![0.0_f64; SYNTH_LEN];
    dir_imp[t0] = 1.0;
    let lf_filt = lp1(&lf, 160.0, fs);
    let dir_filt = lp1(&dir_imp, 160.0, fs);
    for i in 0..SYNTH_LEN {
        ir[i] += lf_filt[i] - 0.25 * dir_filt[i];
    }

    // Room modes starting at direct arrival.
    let side_scale = if side == 0 { 1.0 } else { 0.9 };
    for &(f, t60, amp) in &MODES {
        let a = 0.4 * amp * (0.35 + 0.65 * rng.uniform(0.0, PI).cos().abs()) * side_scale;
        let ph = rng.uniform(0.0, 2.0 * PI);
        let f_j = f * (1.0 + 0.004 * rng.standard_normal());
        for (idx, dst) in ir[t0..].iter_mut().enumerate() {
            let tt = (idx as f64) / fs;
            *dst += a * (2.0 * PI * f_j * tt + ph).sin() * (-6.91 * tt / t60).exp();
        }
    }

    // Diffuse exponentially decaying tail (T60 0.45 s).
    let k0 = t0 + (0.015 * fs) as usize;
    for (idx, dst) in ir[k0..].iter_mut().enumerate() {
        let tt = (idx as f64) / fs;
        *dst += 0.04 * rng.standard_normal() * (-6.91 * tt / 0.45).exp();
    }

    // Speaker: 2nd-order HP at 42 Hz (Q 0.8) + mild 2.4 kHz peak (+ optional 3 kHz broad dip).
    let (b, a) = hp2(42.0, 0.8, fs);
    ir = biquad(b, a, &ir);
    let (b, a) = peak(2_400.0, 1.4, 2.5, fs);
    ir = biquad(b, a, &ir);
    if scenario == Scenario::Dips {
        let (b, a) = peak(3_000.0, 1.0, -6.0, fs);
        ir = biquad(b, a, &ir);
    }

    let max_abs = ir
        .iter()
        .fold(0.0_f64, |acc, v| acc.max(v.abs()))
        .max(1e-12);
    for v in &mut ir {
        *v = (*v / max_abs) * 0.5;
    }
    ir
}

pub fn synth_room_set(npos: usize, scenario: Scenario) -> MeasurementSet {
    let mut set = MeasurementSet::default();
    for (side, (ch, tag)) in [(Channel::Left, "L"), (Channel::Right, "R")]
        .into_iter()
        .enumerate()
    {
        for p in 0..npos {
            let seed = (1000 * side + 17 * p + 3) as u64;
            let ir = synth_position_ir(seed, side, scenario);
            let arr = find_direct_arrival(&ir, None).expect("synthetic direct arrival");
            set.push(Measurement {
                label: format!("{tag}_pos{p}"),
                channel: Some(ch),
                sample_rate_hz: Some(SYNTH_FS_HZ),
                ir: Some(ir),
                ir_peak_index: Some(arr.peak_index),
                ir_start_time_s: 0.0,
                used_timing_ref: true,
                timing_offset_s: 0.0,
                uses_embedded_cal: true,
                cal_state: CalibrationState::Embedded,
                applied_cal: None,
                spl_offset_db: 0.0,
                output_name: None,
                input_source_name: None,
                active_profile_hash: None,
                mic_angle_deg: Some(90.0),
                position_label: Some(format!("pos{p}")),
                position_m: None,
                fr: None,
                distortion: None,
            });
        }
    }
    set
}
