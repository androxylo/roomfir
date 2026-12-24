// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

use std::fs;
use std::path::PathBuf;

use audiophile_player_core::buffer::StereoF64Buffer;
use audiophile_player_dsp::convolution::{
    PartitionedStereoConvolver, PreparedStereoIr, StereoConvolver,
};
use audiophile_player_verify::reference::fft_convolve_oneshot;
use roomfir_core::{
    TARGET_RATES_HZ, WavOutputFormat, load_stereo_wav, measure_stereo_ir_gains,
    min_phase_spectrum_from_mag, write_stereo_wav,
};

#[test]
fn shared_ap_dsp_and_ap_verify_plumbing_smoke() {
    assert_eq!(TARGET_RATES_HZ, [352_800, 384_000]);

    // Synthesize a simple minimum-phase FIR via audiophile-player-dsp's shared cepstrum helper.
    let k = 1024usize;
    let mag: Vec<f64> = (0..=k / 2)
        .map(|i| 1.0 + 0.25 * (-(i as f64 / 64.0).powi(2)).exp())
        .collect();
    let spec = min_phase_spectrum_from_mag(&mag).unwrap();
    let mut planner = realfft::RealFftPlanner::<f64>::new();
    let c2r = planner.plan_fft_inverse(k);
    let mut s = spec;
    let mut ir_l = vec![0.0_f64; k];
    c2r.process(&mut s, &mut ir_l).unwrap();
    for v in &mut ir_l {
        *v /= k as f64;
    }
    let ir_r = ir_l.clone();

    // Write via audiophile-player-dsp WAV writer and reload via audiophile-player-dsp WAV reader.
    let mut path = PathBuf::from(std::env::temp_dir());
    path.push(format!("roomfir_smoke_{}.wav", std::process::id()));
    write_stereo_wav(&path, 384_000, &ir_l, &ir_r, WavOutputFormat::Float64).unwrap();
    let wav = load_stereo_wav(&path).unwrap();
    let _ = fs::remove_file(&path);

    // Confirm exact G_c parity between roomfir helper and PreparedStereoIr.
    let gains = measure_stereo_ir_gains(&wav.left, &wav.right).unwrap();
    let prepared = PreparedStereoIr::from_wav(&wav).unwrap();
    assert!((gains.max_boost_db - prepared.max_boost_db).abs() < 1e-12);

    // Cross-check audiophile-player-dsp UPOLS streaming against audiophile-player-verify one-shot reference convolution.
    let mut conv = PartitionedStereoConvolver::new(std::sync::Arc::new(prepared));
    let mut impulse = vec![0.0_f64; 256];
    impulse[0] = 1.0;
    let input = StereoF64Buffer {
        sample_rate_hz: 384_000,
        left: impulse.clone(),
        right: impulse.clone(),
    };
    let mut out = conv.process_block(input).unwrap();
    let tail = conv.flush().unwrap();
    out.left.extend_from_slice(&tail.left);

    let ref_out = fft_convolve_oneshot(&impulse, &wav.left);
    let check_len = out.left.len().min(ref_out.len());
    assert!(check_len >= impulse.len(), "empty convolution output");
    let max_err = out.left[..check_len]
        .iter()
        .zip(ref_out[..check_len].iter())
        .map(|(a, b)| (a - b).abs())
        .fold(0.0_f64, f64::max);
    assert!(
        max_err < 1e-12,
        "UPOLS vs audiophile-player-verify max_err={max_err}"
    );
}
