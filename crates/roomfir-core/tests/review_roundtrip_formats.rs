// SPDX-License-Identifier: GPL-3.0-or-later
//! Review stage 3: roundtrip tests for roomfir-core serialization / format boundaries.
//!
//! Every test uses a small deterministic xorshift generator (no new dependencies).

use std::path::{Path, PathBuf};

use roomfir_core::config::{RoomGeometryConfig, RoomfirConfig};
use roomfir_core::io::fallback::{load_ir_wav, parse_fr_txt, parse_frd, parse_zma};
use roomfir_core::io::java_ser::decode_modified_utf8;
use roomfir_core::measure::plan::{MeasurementPlanGoal, build_measurement_plan};
use roomfir_core::report::advisor::TreatmentKind;
use roomfir_core::report::panel_experiment::{
    PanelCandidate, PanelCandidateMetrics, PanelCandidateResult, PanelExperiment,
    load_panel_experiment, save_panel_experiment,
};
use roomfir_core::report::room_report::RoomReportData;
use roomfir_core::target::curves::parse_rew_target_txt;
use roomfir_core::xover::capture::encode_mono_f32_wav_bytes;
use roomfir_core::xover::schema::digest::{CurveRow, CurvesTable};
use roomfir_core::xover::units::{QuantityKind, canonical_string, parse_quantity};
use roomfir_core::{WavOutputFormat, load_mono_wav, load_stereo_wav, write_stereo_wav};

// ---------------------------------------------------------------- generator helpers

struct XorShift(u64);
impl XorShift {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.unit()
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

/// Edge-case f64 values (finite unless stated).
const EDGE_FINITE: &[f64] = &[
    0.0,
    -0.0,
    1.0,
    -1.0,
    f64::MIN_POSITIVE,
    -f64::MIN_POSITIVE,
    5e-324, // smallest subnormal
    -5e-324,
    1e-300,
    1e300,
    -1e300,
    f64::MAX,
    f64::MIN,
    0.005,
    -0.005,
    0.015,
    123_456.789,
    32767.0 / 32768.0,
    -1.0 + f64::EPSILON,
];

fn edge_or_random(rng: &mut XorShift, lo: f64, hi: f64) -> f64 {
    if rng.below(4) == 0 {
        EDGE_FINITE[rng.below(EDGE_FINITE.len())]
    } else {
        rng.range(lo, hi)
    }
}

fn tmp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(
        format!(
            "roomfir_review_rt_{tag}_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        )
        .replace(['(', ')', ' '], "_"),
    );
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Exactly what `CurvesTable::to_csv` stores for a value with `decimals` places.
fn quant(v: f64, decimals: usize) -> f64 {
    format!("{v:.decimals$}").parse::<f64>().unwrap()
}

fn same_f64(a: f64, b: f64) -> bool {
    (a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits() || a == b
}

// ---------------------------------------------------------------- curves.csv

fn random_curve_row(rng: &mut XorShift) -> CurveRow {
    let opt = |rng: &mut XorShift| -> Option<f64> {
        match rng.below(5) {
            0 => None,
            1 => Some(EDGE_FINITE[rng.below(EDGE_FINITE.len())]),
            _ => Some(rng.range(-120.0, 20.0)),
        }
    };
    CurveRow {
        freq_hz: edge_or_random(rng, 10.0, 24_000.0),
        spl_db: edge_or_random(rng, -200.0, 140.0),
        spl_db_s6: edge_or_random(rng, -200.0, 140.0),
        phase_deg: edge_or_random(rng, -180.0, 180.0),
        minphase_deg: edge_or_random(rng, -180.0, 180.0),
        phase_unwrapped_deg: edge_or_random(rng, -100_000.0, 100_000.0),
        excess_gd_ms: edge_or_random(rng, -50.0, 50.0),
        h2_dbc: opt(rng),
        h3_dbc: opt(rng),
        thd_pct: opt(rng),
        noise_db: opt(rng),
        valid: rng.below(2) == 0,
    }
}

#[test]
fn review_curves_csv_roundtrip_generated_edge_values() {
    let mut rng = XorShift::new(0xC0FFEE);
    for case in 0..200 {
        let n = if case == 0 { 0 } else { rng.below(40) + 1 };
        let rows: Vec<CurveRow> = (0..n).map(|_| random_curve_row(&mut rng)).collect();
        let phase_ref = ["own_peak", "acoustic", "  spaced ref  ", "üñí©ødé", ""][case % 5];
        let table = CurvesTable {
            phase_ref: phase_ref.to_string(),
            rows,
        };
        let csv = table.to_csv();
        let back = CurvesTable::from_csv(&csv)
            .unwrap_or_else(|e| panic!("case {case}: from_csv failed: {e}\n{csv}"));
        assert_eq!(back.phase_ref, phase_ref.trim(), "case {case}: phase_ref");
        assert_eq!(back.rows.len(), table.rows.len(), "case {case}: row count");
        for (i, (a, b)) in table.rows.iter().zip(back.rows.iter()).enumerate() {
            let ctx = format!("case {case} row {i}: {a:?} vs {b:?}");
            assert!(same_f64(quant(a.freq_hz, 2), b.freq_hz), "{ctx} freq");
            assert!(same_f64(quant(a.spl_db, 2), b.spl_db), "{ctx} spl");
            assert!(same_f64(quant(a.spl_db_s6, 2), b.spl_db_s6), "{ctx} spl_s6");
            assert!(same_f64(quant(a.phase_deg, 1), b.phase_deg), "{ctx} phase");
            assert!(
                same_f64(quant(a.minphase_deg, 1), b.minphase_deg),
                "{ctx} minphase"
            );
            assert!(
                same_f64(quant(a.phase_unwrapped_deg, 1), b.phase_unwrapped_deg),
                "{ctx} unwrapped"
            );
            assert!(
                same_f64(quant(a.excess_gd_ms, 3), b.excess_gd_ms),
                "{ctx} gd"
            );
            for (x, y) in [
                (a.h2_dbc, b.h2_dbc),
                (a.h3_dbc, b.h3_dbc),
                (a.thd_pct, b.thd_pct),
                (a.noise_db, b.noise_db),
            ] {
                match (x, y) {
                    (None, None) => {}
                    (Some(x), Some(y)) => assert!(same_f64(quant(x, 2), y), "{ctx} opt"),
                    _ => panic!("{ctx}: optional presence changed"),
                }
            }
            assert_eq!(a.valid, b.valid, "{ctx} valid");
        }
        // decode -> encode must be byte-stable (quantization is idempotent).
        // (phase_ref is trimmed on parse, so compare against the trimmed encoding.)
        let expect_csv = CurvesTable {
            phase_ref: phase_ref.trim().to_string(),
            rows: table.rows.clone(),
        }
        .to_csv();
        assert_eq!(
            back.to_csv(),
            expect_csv,
            "case {case}: decode->encode not byte-equal"
        );
    }
}

#[test]
fn review_curves_csv_nonfinite_required_columns_roundtrip() {
    // NaN / +-inf in required columns: written as `NaN`/`inf`/`-inf` and must parse back.
    for v in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let row = CurveRow {
            freq_hz: 1000.0,
            spl_db: v,
            spl_db_s6: v,
            phase_deg: v,
            minphase_deg: v,
            phase_unwrapped_deg: v,
            excess_gd_ms: v,
            h2_dbc: Some(v),
            h3_dbc: None,
            thd_pct: Some(1.0),
            noise_db: None,
            valid: false,
        };
        let t = CurvesTable {
            phase_ref: "own_peak".into(),
            rows: vec![row],
        };
        let back = CurvesTable::from_csv(&t.to_csv()).expect("non-finite values must parse back");
        let r = back.rows[0];
        assert!(
            same_f64(r.spl_db, v) && same_f64(r.excess_gd_ms, v),
            "{v}: {r:?}"
        );
        // Documented lossy behaviour: non-finite optional columns are stored as blank (None).
        assert_eq!(r.h2_dbc, None);
    }
}

// ---------------------------------------------------------------- mono f32 WAV (D5 archive / pair FIR)

#[test]
fn review_mono_f32_wav_encode_load_roundtrip_generated() {
    let dir = tmp_dir("mono_wav");
    let mut rng = XorShift::new(42);
    for (case, &rate) in [
        44_100u32,
        48_000,
        96_000,
        192_000,
        352_800,
        384_000,
        1,
        u32::MAX / 8,
    ]
    .iter()
    .enumerate()
    {
        let n = 1 + rng.below(4096);
        let mut samples: Vec<f64> = (0..n).map(|_| rng.range(-1.0, 1.0)).collect();
        // Boundary sample values.
        let edges = [
            0.0,
            -0.0,
            1.0,
            -1.0,
            1e-40,
            -1e-45,
            32767.0 / 32768.0,
            -1.0 + 1e-9,
            1.5,
            -2.0,
        ];
        for (i, e) in edges.iter().enumerate() {
            if i < samples.len() {
                samples[i] = *e;
            }
        }
        let bytes = encode_mono_f32_wav_bytes(rate, &samples).unwrap();
        let p = dir.join(format!("case{case}.wav"));
        std::fs::write(&p, &bytes).unwrap();
        let w = load_mono_wav(&p).unwrap_or_else(|e| panic!("rate {rate}: {e}"));
        assert_eq!(w.sample_rate_hz, rate);
        assert_eq!(w.samples.len(), samples.len());
        for (i, (a, b)) in samples.iter().zip(w.samples.iter()).enumerate() {
            let expect = *a as f32 as f64;
            assert_eq!(
                expect.to_bits(),
                b.to_bits(),
                "rate {rate} sample {i}: {a} -> {b}"
            );
        }
        let m = load_ir_wav(&p, None, false).unwrap();
        assert_eq!(m.ir.as_deref().map(|v| v.len()), Some(samples.len()));
        // byte stability: re-encode decoded samples gives identical file.
        assert_eq!(
            encode_mono_f32_wav_bytes(rate, &w.samples).unwrap(),
            bytes,
            "re-encode byte equality"
        );
    }
}

#[test]
fn review_mono_f32_wav_encoder_output_is_always_loadable() {
    // T3-RF-3: encode_mono_f32_wav_bytes returns Result and rejects invalid inputs (empty,
    // non-finite, f32-overflowing, zero rate, or overflowing byte_rate) before writing archives.
    let dir = tmp_dir("mono_wav_edge");
    let cases: Vec<(&str, u32, Vec<f64>)> = vec![
        ("empty", 48_000, vec![]),
        ("nan", 48_000, vec![0.1, f64::NAN, 0.2]),
        ("inf", 48_000, vec![f64::INFINITY]),
        ("beyond_f32_max", 48_000, vec![1e39]),
        ("zero_rate", 0, vec![0.0]),
        ("overflow_rate", u32::MAX, vec![0.0]),
    ];
    for (name, rate, s) in &cases {
        match encode_mono_f32_wav_bytes(*rate, s) {
            Err(_) => {}
            Ok(bytes) => {
                let p = dir.join(format!("{name}.wav"));
                std::fs::write(&p, bytes).unwrap();
                load_mono_wav(&p).unwrap_or_else(|e| {
                    panic!(
                        "{name}: encode_mono_f32_wav_bytes returned Ok but loader rejected it: {e}"
                    )
                });
                panic!("{name}: expected encode_mono_f32_wav_bytes to reject invalid input");
            }
        }
    }
}

// ---------------------------------------------------------------- stereo FIR WAV export (write_stereo_wav)

#[test]
fn review_stereo_fir_wav_export_roundtrip_float32_float64() {
    let dir = tmp_dir("stereo_wav");
    let mut rng = XorShift::new(7);
    for case in 0..12 {
        let n = 1 + rng.below(8192);
        let mut l: Vec<f64> = (0..n)
            .map(|_| rng.range(-1.0, 1.0) * 10f64.powf(rng.range(-12.0, 1.0)))
            .collect();
        let mut r: Vec<f64> = (0..n).map(|_| rng.range(-1.0, 1.0)).collect();
        let edges = [
            0.0, -0.0, 1.0, -1.0, 5e-324, -1e-310, 1e-45, 3.0e38, -3.0e38, 1e-300,
        ];
        for (i, e) in edges.iter().enumerate() {
            if i < n {
                l[i] = *e;
                r[n - 1 - i] = -*e;
            }
        }
        for (fmt, rate) in [
            (WavOutputFormat::Float64, 384_000u32),
            (WavOutputFormat::Float32, 352_800u32),
        ] {
            let p = dir.join(format!("c{case}_{fmt:?}.wav"));
            write_stereo_wav(&p, rate, &l, &r, fmt).unwrap();
            let w = load_stereo_wav(&p).unwrap_or_else(|e| panic!("case {case} {fmt:?}: {e}"));
            assert_eq!(w.sample_rate_hz, rate);
            assert_eq!((w.left.len(), w.right.len()), (n, n));
            for i in 0..n {
                let (el, er) = match fmt {
                    WavOutputFormat::Float64 => (l[i], r[i]),
                    WavOutputFormat::Float32 => (l[i] as f32 as f64, r[i] as f32 as f64),
                };
                assert_eq!(
                    el.to_bits(),
                    w.left[i].to_bits(),
                    "case {case} {fmt:?} L[{i}]"
                );
                assert_eq!(
                    er.to_bits(),
                    w.right[i].to_bits(),
                    "case {case} {fmt:?} R[{i}]"
                );
            }
            // decode -> encode byte equality
            let p2 = dir.join(format!("c{case}_{fmt:?}_re.wav"));
            write_stereo_wav(&p2, rate, &w.left, &w.right, fmt).unwrap();
            assert_eq!(std::fs::read(&p).unwrap(), std::fs::read(&p2).unwrap());
        }
    }
}

#[test]
fn review_stereo_fir_wav_float32_out_of_range_is_rejected_at_write() {
    // write_stereo_wav documents that its output satisfies every load_stereo_wav invariant, and it
    // validates finiteness of the f64 input. A finite f64 beyond f32::MAX becomes +inf when cast,
    // so the file is written and then rejected by the loader.
    let dir = tmp_dir("stereo_wav_oor");
    let p = dir.join("oor.wav");
    let l = vec![1e39, 0.0];
    let r = vec![0.0, 0.0];
    let wrote = write_stereo_wav(&p, 384_000, &l, &r, WavOutputFormat::Float32);
    if wrote.is_ok() {
        let loaded = load_stereo_wav(&p);
        assert!(
            loaded.is_ok(),
            "write_stereo_wav(Float32) accepted 1e39 but the written file is unloadable: {:?}",
            loaded.err()
        );
    }
}

// ---------------------------------------------------------------- roomfir.toml

fn nasty_strings() -> Vec<String> {
    vec![
        "plain/path/cal.txt".into(),
        "C:\\Users\\Ölaf\\UMIK-1\\7211809 (90°).txt".into(),
        "with \"quotes\" and 'single' and = and # hash".into(),
        "tab\tnewline\nCR\rbackspace\u{8}del\u{7f}".into(),
        "unicode \u{2028} line sep \u{85} nel \u{feff} bom 🎧".into(),
        "".into(),
        " ".into(),
        "x".repeat(10_000),
        "../../relative/../x.txt".into(),
        "\\\\?\\UNC\\server\\share\\cal.txt".into(),
        "null".into(),
        "true".into(),
        "1979-05-27T07:32:00Z".into(),
        "nan".into(),
    ]
}

#[test]
fn review_config_toml_roundtrip_generated() {
    let mut rng = XorShift::new(99);
    let strs = nasty_strings();
    for case in 0..60 {
        let mut cfg = RoomfirConfig::default();
        let pick = |rng: &mut XorShift| -> Option<String> {
            if rng.below(3) == 0 {
                None
            } else {
                Some(strs[rng.below(strs.len())].clone())
            }
        };
        cfg.calibration.direct_path = pick(&mut rng);
        cfg.calibration.vertical_path = pick(&mut rng);
        cfg.target.custom_curve_path = pick(&mut rng);
        cfg.verify.cal_direct_path = pick(&mut rng);
        cfg.verify.cal_vertical_path = pick(&mut rng);
        cfg.xo.projects_root = pick(&mut rng);
        cfg.fdw.cycles = [
            200.0,
            1e-300,
            f64::MIN_POSITIVE,
            5e-324,
            rng.range(0.1, 200.0),
        ][rng.below(5)];
        cfg.fdw.min_window_ms = rng.range(0.01, 10.0);
        cfg.fdw.max_window_ms = cfg.fdw.min_window_ms + rng.range(1e-9, 1000.0);
        cfg.target.bass_bump_db = [-0.0, 0.0, rng.range(0.0, 6.0)][rng.below(3)];
        if rng.below(2) == 0 {
            cfg.geometry = Some(RoomGeometryConfig {
                dims_m: [5.0, 6.0, 2.5],
                speaker_l_m: [1.0, 0.0, 1.0],
                speaker_r_m: [4.0, 5e-324, -0.0],
                listener_m: [2.5, 6.0, 2.5],
                surface_absorption: [0.0, 0.999_999_999, 0.15][rng.below(3)],
            });
        }
        cfg.validate()
            .unwrap_or_else(|e| panic!("case {case}: generator produced invalid config: {e}"));
        let text = cfg
            .to_toml_string()
            .unwrap_or_else(|e| panic!("case {case}: serialize: {e}"));
        let back = RoomfirConfig::from_toml_str(&text)
            .unwrap_or_else(|e| panic!("case {case}: parse: {e}\n{text}"));
        assert_eq!(back, cfg, "case {case}: value roundtrip\n{text}");
        // bit-exact floats (PartialEq treats -0.0 == 0.0)
        assert_eq!(
            back.target.bass_bump_db.to_bits(),
            cfg.target.bass_bump_db.to_bits(),
            "case {case}: -0.0"
        );
        assert_eq!(
            back.fdw.cycles.to_bits(),
            cfg.fdw.cycles.to_bits(),
            "case {case}: subnormal"
        );
        assert_eq!(
            back.to_toml_string().unwrap(),
            text,
            "case {case}: decode->encode byte equality"
        );
    }
}

#[test]
fn review_config_load_from_disk_roundtrip_resolves_relative_paths_once() {
    let dir = tmp_dir("cfg_load");
    let mut cfg = RoomfirConfig::default();
    cfg.calibration.direct_path = Some("cal/ümik 0°.txt".into());
    cfg.xo.projects_root = Some(dir.join("abs_projects").to_string_lossy().into_owned());
    let p = dir.join("roomfir.toml");
    std::fs::write(&p, cfg.to_toml_string().unwrap()).unwrap();
    let loaded = RoomfirConfig::load(&p).unwrap();
    assert_eq!(
        loaded.calibration.direct_path.as_deref().map(PathBuf::from),
        Some(dir.join("cal/ümik 0°.txt"))
    );
    assert_eq!(
        loaded.xo.projects_root, cfg.xo.projects_root,
        "absolute paths untouched"
    );
    // save the loaded (now absolute) config and load again: must be a fixed point.
    std::fs::write(&p, loaded.to_toml_string().unwrap()).unwrap();
    let again = RoomfirConfig::load(&p).unwrap();
    assert_eq!(again, loaded);
}

// ---------------------------------------------------------------- REW target / FR text

/// Render exactly like `rew_export::write_rew_fr_txt` (private) does.
fn render_rew_txt(title: &str, freqs: &[f64], db: &[f64]) -> String {
    use std::fmt::Write as _;
    let mut s = format!("* roomfir export: {title}\n* Freq(Hz) SPL(dB)\n");
    for (&f, &v) in freqs.iter().zip(db.iter()) {
        let _ = writeln!(s, "{f:.4}\t{v:.4}");
    }
    s
}

#[test]
fn review_rew_target_txt_render_parse_roundtrip_generated() {
    let mut rng = XorShift::new(2024);
    for case in 0..50 {
        let n = 2 + rng.below(800);
        let f0 = rng.range(1.0, 20.0);
        let ratio = 2f64.powf(1.0 / [12.0, 24.0, 48.0, 96.0][rng.below(4)]);
        let freqs: Vec<f64> = (0..n).map(|i| f0 * ratio.powi(i as i32)).collect();
        let db: Vec<f64> = (0..n)
            .map(|_| edge_or_random(&mut rng, -40.0, 20.0).clamp(-1e6, 1e6))
            .collect();
        let txt = render_rew_txt("Left adaptive target ü", &freqs, &db);
        let (pf, pd) = parse_rew_target_txt(&txt).unwrap_or_else(|e| panic!("case {case}: {e}"));
        assert_eq!(pf.len(), n, "case {case}: target parser row count");
        let fr = parse_fr_txt(&txt, "review")
            .unwrap_or_else(|e| panic!("case {case}: parse_fr_txt: {e}"));
        assert_eq!(fr.freqs_hz.len(), n, "case {case}: fr parser row count");
        for i in 0..n {
            assert!(same_f64(pf[i], quant(freqs[i], 4)), "case {case} f[{i}]");
            assert!(same_f64(pd[i], quant(db[i], 4)), "case {case} db[{i}]");
            assert!(
                same_f64(fr.spl_db[i], quant(db[i], 4)),
                "case {case} fr db[{i}]"
            );
        }
        assert_eq!(
            render_rew_txt("Left adaptive target ü", &pf, &pd),
            txt,
            "case {case}: byte-stable"
        );
    }
}

#[test]
fn review_rew_target_txt_decimal_comma_locales_match_dot() {
    use std::fmt::Write as _;

    let norm_bits = |v: f64| {
        if v == 0.0 {
            0.0_f64.to_bits()
        } else {
            v.to_bits()
        }
    };

    for seed in 0u64..64 {
        let mut rng = XorShift::new(0xD3C1_0000 ^ seed);
        let n = 2 + rng.below(199);
        let decimals = 1 + rng.below(4);
        let mut freqs = Vec::with_capacity(n);
        let mut offsets = Vec::with_capacity(n);
        let log_lo = 10.0_f64.ln();
        let log_hi = 24_000.0_f64.ln();
        let mut prev_q = 0.0_f64;
        for i in 0..n {
            let t = (i as f64) / ((n - 1) as f64);
            let f_raw = (log_lo + t * (log_hi - log_lo)).exp();
            let mut fq = quant(f_raw, decimals);
            if fq <= prev_q {
                fq = quant(prev_q + 10.0_f64.powi(-(decimals as i32)) * 2.0, decimals);
            }
            prev_q = fq;
            freqs.push(fq);
            offsets.push(quant(rng.range(-20.0, 20.0), decimals));
        }

        let eol = if seed % 2 == 0 { "\n" } else { "\r\n" };
        let header = format!("* REW house curve seed={seed}{eol}* Freq(Hz) Offset(dB){eol}");
        let mut dot_tab = header.clone();
        let mut dot_space = header.clone();
        let mut comma_tab = header.clone();
        let mut comma_semi = header.clone();

        for (&f, &db) in freqs.iter().zip(offsets.iter()) {
            let fs = format!("{f:.decimals$}");
            let ds = format!("{db:.decimals$}");
            let fs_c = fs.replace('.', ",");
            let ds_c = ds.replace('.', ",");
            let _ = write!(dot_tab, "{fs}\t{ds}{eol}");
            let _ = write!(dot_space, "{fs} {ds}{eol}");
            let _ = write!(comma_tab, "{fs_c}\t{ds_c}{eol}");
            let _ = write!(comma_semi, "{fs_c};{ds_c}{eol}");
        }

        let (base_f, base_d) = parse_rew_target_txt(&dot_tab)
            .unwrap_or_else(|e| panic!("seed {seed}: dot+tab parse failed: {e}"));
        assert_eq!(base_f.len(), n, "seed {seed}: row count changed");
        for i in 0..n {
            assert_eq!(
                norm_bits(base_f[i]),
                norm_bits(freqs[i]),
                "seed {seed} f[{i}]"
            );
            assert_eq!(
                norm_bits(base_d[i]),
                norm_bits(offsets[i]),
                "seed {seed} db[{i}]"
            );
        }

        for (label, txt) in [
            ("dot+space", &dot_space),
            ("comma+tab", &comma_tab),
            ("comma+semi", &comma_semi),
        ] {
            let (pf, pd) = parse_rew_target_txt(txt)
                .unwrap_or_else(|e| panic!("seed {seed} ({label}): parse failed: {e}"));
            assert_eq!(pf.len(), n, "seed {seed} ({label}): row count");
            for i in 0..n {
                assert_eq!(
                    norm_bits(pf[i]),
                    norm_bits(base_f[i]),
                    "seed {seed} ({label}) f[{i}]"
                );
                assert_eq!(
                    norm_bits(pd[i]),
                    norm_bits(base_d[i]),
                    "seed {seed} ({label}) db[{i}]"
                );
            }
        }
    }
}

#[test]
fn review_fr_txt_frd_zma_canonical_render_parse_bit_exact() {
    use std::fmt::Write as _;

    let norm_bits = |v: f64| {
        if v == 0.0 {
            0.0_f64.to_bits()
        } else {
            v.to_bits()
        }
    };
    let mut rng = XorShift::new(0xF8D2_2A01);

    for case in 0..24 {
        let n = match case {
            0 => 2,
            1 => 2000,
            _ => 2 + rng.below(200),
        };
        let with_phase = case % 2 == 0;
        let f0 = rng.range(10.0, 25.0);
        let ratio = (20_000.0 / f0).powf(1.0 / ((n - 1) as f64));
        let freqs: Vec<f64> = (0..n).map(|i| f0 * ratio.powi(i as i32)).collect();

        let spl_edges = [1e-7, -0.0, 0.0, 1e21, 1e-300, -1e-300, 85.25, -42.125];
        let z_edges = [1e-3, 1.0, 8.0, 64.5, 1e4];

        let mut spl = Vec::with_capacity(n);
        let mut zmag = Vec::with_capacity(n);
        let mut phase = Vec::with_capacity(n);
        for i in 0..n {
            spl.push(if i < spl_edges.len() {
                spl_edges[i]
            } else {
                rng.range(-40.0, 120.0)
            });
            zmag.push(if i < z_edges.len() {
                z_edges[i]
            } else {
                10.0_f64.powf(rng.range(-3.0, 4.0))
            });
            phase.push(if i == 0 {
                -0.0
            } else {
                rng.range(-180.0, 180.0)
            });
        }

        let render = |ys: &[f64], sep: &str, comma_dec: bool, with_hdr: bool| -> String {
            let mut s = String::new();
            if with_hdr {
                s.push_str("* synthetic canonical export\n* Freq Val [Phase]\n");
            }
            for i in 0..n {
                let mut f_s = format!("{}", freqs[i]);
                let mut y_s = format!("{}", ys[i]);
                if comma_dec {
                    f_s = f_s.replace('.', ",");
                    y_s = y_s.replace('.', ",");
                }
                if with_phase {
                    let mut p_s = format!("{}", phase[i]);
                    if comma_dec {
                        p_s = p_s.replace('.', ",");
                    }
                    let _ = writeln!(s, "{f_s}{sep}{y_s}{sep}{p_s}");
                } else {
                    let _ = writeln!(s, "{f_s}{sep}{y_s}");
                }
            }
            s
        };

        let variants = [
            ("tab", "\t", false, true),
            ("space", " ", false, false),
            ("semi", ";", false, true),
            ("csv", ",", false, false),
            ("comma_dec", "\t", true, true),
        ];

        for (vname, sep, comma_dec, hdr) in variants {
            let fr_txt = render(&spl, sep, comma_dec, hdr);
            let fr = parse_fr_txt(&fr_txt, vname)
                .unwrap_or_else(|e| panic!("case {case} ({vname}) parse_fr_txt: {e}"));
            let frd = parse_frd(&fr_txt, vname)
                .unwrap_or_else(|e| panic!("case {case} ({vname}) parse_frd: {e}"));
            assert_eq!(fr.freqs_hz.len(), n);
            assert_eq!(fr.phase_deg.is_some(), with_phase);
            assert_eq!(frd.phase_deg.is_some(), with_phase);
            for i in 0..n {
                assert_eq!(
                    norm_bits(fr.freqs_hz[i]),
                    norm_bits(freqs[i]),
                    "case {case} ({vname}) FR f[{i}]"
                );
                assert_eq!(
                    norm_bits(fr.spl_db[i]),
                    norm_bits(spl[i]),
                    "case {case} ({vname}) FR spl[{i}]"
                );
                assert_eq!(
                    norm_bits(frd.spl_db[i]),
                    norm_bits(spl[i]),
                    "case {case} ({vname}) FRD spl[{i}]"
                );
                if let Some(ref ph) = fr.phase_deg {
                    assert_eq!(
                        norm_bits(ph[i]),
                        norm_bits(phase[i]),
                        "case {case} ({vname}) FR phase[{i}]"
                    );
                }
            }

            let zma_txt = render(&zmag, sep, comma_dec, hdr);
            let zma = parse_zma(&zma_txt, vname)
                .unwrap_or_else(|e| panic!("case {case} ({vname}) parse_zma: {e}"));
            assert_eq!(zma.freqs_hz.len(), n);
            assert_eq!(zma.phase_deg.is_some(), with_phase);
            for i in 0..n {
                assert_eq!(
                    norm_bits(zma.freqs_hz[i]),
                    norm_bits(freqs[i]),
                    "case {case} ({vname}) ZMA f[{i}]"
                );
                assert_eq!(
                    norm_bits(zma.mag_ohm[i]),
                    norm_bits(zmag[i]),
                    "case {case} ({vname}) ZMA mag[{i}]"
                );
                if let Some(ref ph) = zma.phase_deg {
                    assert_eq!(
                        norm_bits(ph[i]),
                        norm_bits(phase[i]),
                        "case {case} ({vname}) ZMA phase[{i}]"
                    );
                }
            }
        }
    }

    // Negative cases: 4th column, zero/negative frequency, non-positive ZMA |Z|.
    assert!(
        parse_fr_txt("20.0 80.0 0.0 1.0\n100.0 81.0 0.0 1.0\n", "4col").is_err(),
        "4th column must be rejected"
    );
    assert!(
        parse_fr_txt("0.0 80.0\n100.0 81.0\n", "zero_f").is_err(),
        "zero frequency must be rejected"
    );
    assert!(
        parse_fr_txt("-10.0 80.0\n100.0 81.0\n", "neg_f").is_err(),
        "negative frequency must be rejected"
    );
    assert!(
        parse_zma("20.0 0.0\n100.0 8.0\n", "zero_z").is_err(),
        "ZMA |Z| == 0 must be rejected"
    );
    assert!(
        parse_zma("20.0 -4.0\n100.0 8.0\n", "neg_z").is_err(),
        "ZMA |Z| < 0 must be rejected"
    );
}

// ---------------------------------------------------------------- unit strings (canonical_string <-> parse)

#[test]
fn review_units_canonical_string_parse_roundtrip_generated() {
    let mut rng = XorShift::new(31337);
    let kinds = [
        (QuantityKind::Resistance, -3.0, 7.0),
        (QuantityKind::Inductance, -9.0, 1.0),
        (QuantityKind::Capacitance, -12.0, 0.0),
        (QuantityKind::Frequency, 0.0, 6.0),
        (QuantityKind::Power, -3.0, 4.0),
        (QuantityKind::Voltage, -3.0, 4.0),
        (QuantityKind::Tolerance, -2.0, 2.0),
    ];
    let mut failures = Vec::new();
    for (kind, lo, hi) in kinds {
        for _ in 0..2000 {
            let v = 10f64.powf(rng.range(lo, hi));
            let s = canonical_string(kind, v);
            match parse_quantity(&s, kind) {
                Ok(back) => {
                    let rel = ((back - v) / v).abs();
                    if rel > 5e-6 {
                        failures.push(format!("{kind:?} {v:e} -> {s} -> {back:e} (rel {rel:e})"));
                    }
                    let s2 = canonical_string(kind, back);
                    if s2 != s {
                        failures.push(format!("{kind:?} {v:e}: {s} -> {s2} not idempotent"));
                    }
                }
                Err(e) => failures.push(format!("{kind:?} {v:e} -> {s}: parse error {e:?}")),
            }
        }
    }
    // Summarise by (kind, category) so one noisy category cannot hide another.
    let mut summary: std::collections::BTreeMap<String, (usize, String)> = Default::default();
    for f in &failures {
        let kind = f.split_whitespace().next().unwrap_or("").to_string();
        let cat = if f.contains("parse error") {
            "parse_error"
        } else if f.contains("not idempotent") {
            "not_idempotent"
        } else {
            "precision"
        };
        let e = summary
            .entry(format!("{kind}/{cat}"))
            .or_insert((0, f.clone()));
        e.0 += 1;
    }
    assert!(
        failures.is_empty(),
        "unit canonical roundtrip failures (count, first example): {summary:#?}"
    );
}

// ---------------------------------------------------------------- Java modified UTF-8 (mdat strings)

fn encode_modified_utf8(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for u in s.encode_utf16() {
        let c = u32::from(u);
        if c != 0 && c < 0x80 {
            out.push(c as u8);
        } else if c < 0x800 {
            out.push(0xC0 | (c >> 6) as u8);
            out.push(0x80 | (c & 0x3F) as u8);
        } else {
            out.push(0xE0 | (c >> 12) as u8);
            out.push(0x80 | ((c >> 6) & 0x3F) as u8);
            out.push(0x80 | (c & 0x3F) as u8);
        }
    }
    out
}

#[test]
fn review_modified_utf8_encode_decode_roundtrip_generated() {
    let mut rng = XorShift::new(5);
    let fixed = [
        "",
        "\0",
        "a\0b",
        "Left 1m — Ölaf's room ✓",
        "🎧 emoji 𝄞 supplementary",
        "\u{7f}\u{80}\u{7ff}\u{800}\u{ffff}\u{10000}\u{10ffff}",
        "\u{feff}\u{fffd}",
    ];
    for s in fixed {
        assert_eq!(
            decode_modified_utf8(&encode_modified_utf8(s)),
            s,
            "fixed {s:?}"
        );
    }
    for case in 0..500 {
        let len = rng.below(64);
        let s: String = (0..len)
            .map(|_| {
                loop {
                    let cp = match rng.below(4) {
                        0 => rng.below(0x80) as u32,
                        1 => rng.below(0x800) as u32,
                        2 => rng.below(0x10000) as u32,
                        _ => 0x10000 + rng.below(0x100000) as u32,
                    };
                    if let Some(c) = char::from_u32(cp) {
                        break c;
                    }
                }
            })
            .collect();
        assert_eq!(
            decode_modified_utf8(&encode_modified_utf8(&s)),
            s,
            "case {case}: {s:?}"
        );
    }
}

// ---------------------------------------------------------------- panel experiment JSON state

fn sample_panel_experiment(metric: f64, text: &str) -> PanelExperiment {
    let geom = RoomGeometryConfig {
        dims_m: [5.0, 6.0, 2.5],
        speaker_l_m: [1.5, 1.0, 1.0],
        speaker_r_m: [3.5, 1.0, 1.0],
        listener_m: [2.5, 3.5, 1.1],
        surface_absorption: 0.15,
    };
    let plan = build_measurement_plan(Some(&geom), MeasurementPlanGoal::ReflectionCheck, &[], &[])
        .unwrap();
    let cand = PanelCandidate {
        candidate_id: format!("r1_c1_{text}"),
        kind: TreatmentKind::BroadbandAbsorber,
        surface: "left_wall".into(),
        location_m: [0.0, 2.1, 1.1],
        location_description: text.into(),
        target_freq_hz: 1000.0,
        predicted_improvement_db: -0.0,
        rationale: text.into(),
    };
    PanelExperiment {
        experiment_id: "panel_exp_round_1".into(),
        panel_round: usize::MAX,
        room_dims_m: geom.dims_m,
        pass_budget_per_candidate: plan.estimated_passes_capture,
        total_budgeted_passes: 0,
        candidates: vec![cand.clone()],
        measurement_plan_per_candidate: plan,
        results: vec![PanelCandidateResult {
            candidate: cand,
            measured_positions: 2,
            metrics: PanelCandidateMetrics {
                reflection_delta_db: metric,
                modal_decay_delta_db: 5e-324,
                spatial_variance_delta_db: -0.0,
                target_band_rms_delta_db: 1e300,
                composite_improvement_score: metric,
            },
            verified: true,
            rank: 1,
        }],
        winner_candidate_id: None,
        placed_panels: vec![],
        completed_rounds: vec![],
        protocol_guidance: text.into(),
    }
}

#[test]
fn review_panel_experiment_json_roundtrip_nasty_strings_and_edges() {
    let dir = tmp_dir("panel_json");
    for (i, s) in nasty_strings().iter().enumerate() {
        let exp = sample_panel_experiment(-14.25, s);
        let p = dir.join(format!("exp{i}.json"));
        save_panel_experiment(&p, &exp).unwrap();
        let back = load_panel_experiment(&p).unwrap_or_else(|e| panic!("case {i}: {e}"));
        assert_eq!(back, exp, "case {i}");
        let bytes1 = std::fs::read(&p).unwrap();
        save_panel_experiment(&p, &back).unwrap();
        assert_eq!(
            std::fs::read(&p).unwrap(),
            bytes1,
            "case {i}: decode->encode byte equality"
        );
    }
}

#[test]
fn review_panel_experiment_state_with_nonfinite_metric_survives_save_load() {
    // serde_json writes NaN/inf f64 as `null`, which then fails to deserialize into f64, so a
    // single non-finite metric bricks the persisted experiment state file.
    let dir = tmp_dir("panel_json_nan");
    let mut failures = Vec::new();
    for v in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let exp = sample_panel_experiment(v, "x");
        let p = dir.join("exp.json");
        save_panel_experiment(&p, &exp).unwrap();
        if let Err(e) = load_panel_experiment(&p) {
            failures.push(format!("{v}: {e}"));
        }
    }
    assert!(
        failures.is_empty(),
        "saved panel experiment cannot be re-loaded: {failures:?}"
    );
}

#[test]
fn review_panel_metrics_can_be_nonfinite_from_real_irs() {
    // Reachability probe for the NaN case above: pure digital-silence tails. Reported, not asserted.
    use roomfir_core::report::panel_experiment::evaluate_panel_candidate_from_irs;
    let sr = 48_000u32;
    let mut ir = vec![0.0f64; 48_000];
    ir[100] = 1.0;
    let exp = sample_panel_experiment(0.0, "probe");
    let geom = RoomGeometryConfig {
        dims_m: [5.0, 6.0, 2.5],
        speaker_l_m: [1.5, 1.0, 1.0],
        speaker_r_m: [3.5, 1.0, 1.0],
        listener_m: [2.5, 3.5, 1.1],
        surface_absorption: 0.15,
    };
    match evaluate_panel_candidate_from_irs(&ir, &ir, &ir, &ir, sr, &geom, &exp.candidates[0], 0.0)
    {
        Ok(m) => eprintln!("REVIEW probe metrics for silent-tail IRs: {m:?}"),
        Err(e) => eprintln!("REVIEW probe error for silent-tail IRs: {e}"),
    }
}

// ---------------------------------------------------------------- speakers_room_report.json

fn sample_report_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../samples/room_report/speakers_room_report.json")
}

#[test]
fn review_room_report_json_sample_decode_encode_roundtrip() {
    let text = std::fs::read_to_string(sample_report_path()).unwrap();
    let data: RoomReportData = serde_json::from_str(&text).expect("sample report must deserialize");
    let re = serde_json::to_string_pretty(&data).unwrap();
    let v1: serde_json::Value = serde_json::from_str(&text).unwrap();
    let v2: serde_json::Value = serde_json::from_str(&re).unwrap();
    assert_eq!(
        v1, v2,
        "decode->encode changed the published sample report JSON"
    );
    let data2: RoomReportData = serde_json::from_str(&re).unwrap();
    assert_eq!(
        serde_json::to_string_pretty(&data2).unwrap(),
        re,
        "encode byte-stable"
    );
}

#[test]
fn review_room_report_json_with_nonfinite_field_roundtrip() {
    let text = std::fs::read_to_string(sample_report_path()).unwrap();
    let mut data: RoomReportData = serde_json::from_str(&text).unwrap();
    data.mic_angle_deg = f64::NAN;
    let re = serde_json::to_string_pretty(&data).unwrap();
    let back: Result<RoomReportData, _> = serde_json::from_str(&re);
    assert!(
        back.is_ok(),
        "report JSON with a NaN f64 is written as null and cannot be read back: {:?}",
        back.err()
    );
}
