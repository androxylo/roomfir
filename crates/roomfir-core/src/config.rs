// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Declarative TOML configuration for `roomfir` acoustic analysis, adaptive target synthesis,
//! penalty weights, and FIR filter design.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::analysis::fdw::FdwConfig;

/// Top-level `roomfir` design configuration (serializable to/from TOML).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoomfirConfig {
    pub calibration: CalibrationConfig,
    pub fdw: FdwSettings,
    pub target: AdaptiveTargetConfig,
    pub penalties: PenaltyConfig,
    pub design: FilterDesignConfig,
    pub verify: VerifyConfig,
    pub geometry: Option<RoomGeometryConfig>,
    pub xo: XoConfigSection,
}

/// Optional `[xo]` section for crossover project defaults (`projects_root`, §3.1 rule 4, B-12/F-16).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct XoConfigSection {
    pub projects_root: Option<String>,
}

impl RoomfirConfig {
    /// Load configuration from a TOML file on disk and validate all parameters.
    /// Relative paths (`calibration.*`, `target.custom_curve_path`, `verify.cal_*_path`) are
    /// resolved against the config file's directory (IO13).
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("failed to read config '{}': {e}", path.display()))?;
        let mut cfg = Self::from_toml_str(&text)
            .map_err(|e| format!("invalid config '{}': {e}", path.display()))?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            for opt_path in [
                &mut cfg.calibration.direct_path,
                &mut cfg.calibration.vertical_path,
                &mut cfg.target.custom_curve_path,
                &mut cfg.verify.cal_direct_path,
                &mut cfg.verify.cal_vertical_path,
                &mut cfg.xo.projects_root,
            ] {
                if let Some(ref rel) = *opt_path {
                    let p = Path::new(rel);
                    if p.is_relative() {
                        *opt_path = Some(parent.join(p).to_string_lossy().into_owned());
                    }
                }
            }
        }
        Ok(cfg)
    }

    /// Resolve the configured 0° (direct on-axis) mic calibration path, preferring
    /// `[calibration].direct_path` and falling back to `[verify].cal_direct_path`.
    pub fn effective_cal_direct_path(&self) -> Option<&str> {
        self.calibration
            .direct_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.verify
                    .cal_direct_path
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
            })
    }

    /// Resolve the configured 90° (vertical listening-position) mic calibration path, preferring
    /// `[calibration].vertical_path` and falling back to `[verify].cal_vertical_path`.
    pub fn effective_cal_vertical_path(&self) -> Option<&str> {
        self.calibration
            .vertical_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.verify
                    .cal_vertical_path
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
            })
    }

    /// Resolve default microphone angle (uses `[verify].default_mic_angle_deg` if customized away
    /// from 90.0, otherwise `[calibration].default_mic_angle_deg`).
    pub fn effective_mic_angle_deg(&self) -> f64 {
        if (self.verify.default_mic_angle_deg - 90.0).abs() > 1e-6 {
            self.verify.default_mic_angle_deg
        } else {
            self.calibration.default_mic_angle_deg
        }
    }

    /// Parse configuration from a TOML string and validate all parameters.
    pub fn from_toml_str(text: &str) -> Result<Self, String> {
        let cfg: Self = toml::from_str(text).map_err(|e| format!("TOML parse error: {e}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Serialize this configuration to pretty TOML.
    pub fn to_toml_string(&self) -> Result<String, String> {
        toml::to_string_pretty(self).map_err(|e| format!("TOML serialize error: {e}"))
    }

    /// Validate all numerical bounds and invariants (M5).
    pub fn validate(&self) -> Result<(), String> {
        if !self.fdw.cycles.is_finite() || self.fdw.cycles <= 0.0 || self.fdw.cycles > 200.0 {
            return Err(format!(
                "fdw.cycles must be in (0, 200], got {}",
                self.fdw.cycles
            ));
        }
        if !self.fdw.cycles_hf.is_finite()
            || self.fdw.cycles_hf <= 0.0
            || self.fdw.cycles_hf > 200.0
        {
            return Err(format!(
                "fdw.cycles_hf must be in (0, 200], got {}",
                self.fdw.cycles_hf
            ));
        }
        if !self.fdw.transition_lo_hz.is_finite()
            || !(50.0..=2_000.0).contains(&self.fdw.transition_lo_hz)
            || !self.fdw.transition_hi_hz.is_finite()
            || !(50.0..=5_000.0).contains(&self.fdw.transition_hi_hz)
            || self.fdw.transition_hi_hz < self.fdw.transition_lo_hz
        {
            return Err(format!(
                "invalid fdw transition range [{}, {}] Hz",
                self.fdw.transition_lo_hz, self.fdw.transition_hi_hz
            ));
        }
        if !self.fdw.min_window_ms.is_finite()
            || !self.fdw.max_window_ms.is_finite()
            || self.fdw.min_window_ms <= 0.0
            || self.fdw.max_window_ms <= self.fdw.min_window_ms
        {
            return Err(format!(
                "invalid fdw window range [{}, {}] ms",
                self.fdw.min_window_ms, self.fdw.max_window_ms
            ));
        }
        if !self.target.bass_bump_db.is_finite()
            || !(-6.0..=12.0).contains(&self.target.bass_bump_db)
        {
            return Err(format!(
                "target.bass_bump_db must be in [-6, 12], got {}",
                self.target.bass_bump_db
            ));
        }
        if !self.target.bass_shelf_hz.is_finite()
            || !(30.0..=500.0).contains(&self.target.bass_shelf_hz)
        {
            return Err(format!(
                "target.bass_shelf_hz must be in [30, 500], got {}",
                self.target.bass_shelf_hz
            ));
        }
        if !self.target.bass_shelf_width_oct.is_finite()
            || self.target.bass_shelf_width_oct <= 0.0
            || self.target.bass_shelf_width_oct > 4.0
        {
            return Err(format!(
                "target.bass_shelf_width_oct must be in (0, 4], got {}",
                self.target.bass_shelf_width_oct
            ));
        }
        if !self.target.treble_tilt_db_per_oct.is_finite()
            || !(-3.0..=3.0).contains(&self.target.treble_tilt_db_per_oct)
        {
            return Err(format!(
                "target.treble_tilt_db_per_oct must be in [-3, 3], got {}",
                self.target.treble_tilt_db_per_oct
            ));
        }
        if !self.target.treble_tilt_start_hz.is_finite()
            || !(100.0..=10_000.0).contains(&self.target.treble_tilt_start_hz)
        {
            return Err(format!(
                "target.treble_tilt_start_hz must be in [100, 10000], got {}",
                self.target.treble_tilt_start_hz
            ));
        }
        if !self.target.inter_resonance_bump_db.is_finite()
            || !(0.0..=6.0).contains(&self.target.inter_resonance_bump_db)
        {
            return Err(format!(
                "target.inter_resonance_bump_db must be in [0, 6] dB, got {}",
                self.target.inter_resonance_bump_db
            ));
        }
        if !self.target.open_baffle_lf_floor_hz.is_finite()
            || !(18.0..=60.0).contains(&self.target.open_baffle_lf_floor_hz)
        {
            return Err(format!(
                "target.open_baffle_lf_floor_hz must be in [18, 60] Hz, got {}",
                self.target.open_baffle_lf_floor_hz
            ));
        }
        if !self.target.omni_bass_max_hz.is_finite()
            || !(60.0..=200.0).contains(&self.target.omni_bass_max_hz)
        {
            return Err(format!(
                "target.omni_bass_max_hz must be in [60, 200] Hz, got {}",
                self.target.omni_bass_max_hz
            ));
        }
        if !self.target.omni_bass_compensation_max_db.is_finite()
            || !(0.0..=6.0).contains(&self.target.omni_bass_compensation_max_db)
        {
            return Err(format!(
                "target.omni_bass_compensation_max_db must be in [0, 6] dB, got {}",
                self.target.omni_bass_compensation_max_db
            ));
        }
        if let Some(fc) = self.target.speaker_lf_corner_hz
            && (!fc.is_finite() || !(15.0..=200.0).contains(&fc))
        {
            return Err(format!(
                "target.speaker_lf_corner_hz must be in [15, 200] Hz, got {fc}"
            ));
        }
        if let Some(fp) = self.target.port_tuning_hz
            && (!fp.is_finite() || !(15.0..=120.0).contains(&fp))
        {
            return Err(format!(
                "target.port_tuning_hz must be in [15, 120] Hz, got {fp}"
            ));
        }
        if let Some(fh) = self.target.subsonic_hpf_hz
            && (!fh.is_finite() || !(10.0..=100.0).contains(&fh))
        {
            return Err(format!(
                "target.subsonic_hpf_hz must be in [10, 100] Hz, got {fh}"
            ));
        }
        for (name, v) in [
            (
                "penalties.max_bass_resonance_penalty_db",
                self.penalties.max_bass_resonance_penalty_db,
            ),
            (
                "penalties.max_decay_penalty_db",
                self.penalties.max_decay_penalty_db,
            ),
            (
                "penalties.max_harmonic_penalty_db",
                self.penalties.max_harmonic_penalty_db,
            ),
            (
                "penalties.max_total_annoyance_penalty_db",
                self.penalties.max_total_annoyance_penalty_db,
            ),
        ] {
            if !v.is_finite() || !(0.0..=12.0).contains(&v) {
                return Err(format!("{name} must be in [0, 12] dB, got {v}"));
            }
        }
        let max_individual = self
            .penalties
            .max_bass_resonance_penalty_db
            .max(self.penalties.max_decay_penalty_db)
            .max(self.penalties.max_harmonic_penalty_db);
        if self.penalties.max_total_annoyance_penalty_db + 1e-9 < max_individual {
            return Err(format!(
                "penalties.max_total_annoyance_penalty_db ({}) must be >= max individual penalty ({max_individual})",
                self.penalties.max_total_annoyance_penalty_db
            ));
        }
        if !self.penalties.penalty_smoothing_oct.is_finite()
            || !(0.0..=2.0).contains(&self.penalties.penalty_smoothing_oct)
        {
            return Err(format!(
                "penalties.penalty_smoothing_oct must be in [0, 2], got {}",
                self.penalties.penalty_smoothing_oct
            ));
        }
        if !self.penalties.block_boost_above_score.is_finite()
            || !(0.0..=1.0).contains(&self.penalties.block_boost_above_score)
        {
            return Err(format!(
                "penalties.block_boost_above_score must be in [0, 1], got {}",
                self.penalties.block_boost_above_score
            ));
        }
        if !self.design.max_boost_db.is_finite()
            || !(0.0..=15.0).contains(&self.design.max_boost_db)
        {
            return Err(format!(
                "design.max_boost_db must be in [0, 15], got {}",
                self.design.max_boost_db
            ));
        }
        if !self.design.max_cut_db.is_finite() || !(0.0..=40.0).contains(&self.design.max_cut_db) {
            return Err(format!(
                "design.max_cut_db must be in [0, 40], got {}",
                self.design.max_cut_db
            ));
        }
        if !self.design.envelope_power.is_finite()
            || !(0.0..=12.0).contains(&self.design.envelope_power)
        {
            return Err(format!(
                "design.envelope_power must be in [0, 12], got {}",
                self.design.envelope_power
            ));
        }
        if !self.design.dip_fill.is_finite() || !(0.0..=1.0).contains(&self.design.dip_fill) {
            return Err(format!(
                "design.dip_fill must be in [0, 1], got {}",
                self.design.dip_fill
            ));
        }
        if !self.design.modal_max_freq_hz.is_finite()
            || !(80.0..=500.0).contains(&self.design.modal_max_freq_hz)
        {
            return Err(format!(
                "design.modal_max_freq_hz must be in [80, 500] Hz, got {}",
                self.design.modal_max_freq_hz
            ));
        }
        if !self.design.modal_t60_target_s.is_finite()
            || !(0.10..=1.50).contains(&self.design.modal_t60_target_s)
        {
            return Err(format!(
                "design.modal_t60_target_s must be in [0.10, 1.50] s, got {}",
                self.design.modal_t60_target_s
            ));
        }
        if !self.design.modal_max_cut_db.is_finite()
            || !(0.0..=30.0).contains(&self.design.modal_max_cut_db)
        {
            return Err(format!(
                "design.modal_max_cut_db must be in [0, 30] dB, got {}",
                self.design.modal_max_cut_db
            ));
        }
        if !self.design.modal_max_q.is_finite() || !(2.0..=80.0).contains(&self.design.modal_max_q)
        {
            return Err(format!(
                "design.modal_max_q must be in [2, 80], got {}",
                self.design.modal_max_q
            ));
        }
        if let Some(level) = self.design.listening_level_db_spl
            && (!level.is_finite() || !(50.0..=120.0).contains(&level))
        {
            return Err(format!(
                "design.listening_level_db_spl must be in [50, 120], got {level}"
            ));
        }
        if !self.design.spatial_null_spread_db.is_finite()
            || !(0.5..=30.0).contains(&self.design.spatial_null_spread_db)
        {
            return Err(format!(
                "design.spatial_null_spread_db must be in [0.5, 30], got {}",
                self.design.spatial_null_spread_db
            ));
        }
        if !self.design.corr_min_hz.is_finite()
            || !self.design.corr_max_hz.is_finite()
            || self.design.corr_min_hz < 10.0
            || self.design.corr_max_hz > 40_000.0
            || self.design.corr_max_hz <= self.design.corr_min_hz
        {
            return Err(format!(
                "invalid correction band [{}, {}] Hz (must lie within [10, 40000] Hz)",
                self.design.corr_min_hz, self.design.corr_max_hz
            ));
        }
        if self.design.taps < 16_384
            || !self.design.taps.is_power_of_two()
            || self.design.taps > (1 << 20)
        {
            return Err(format!(
                "design.taps must be a power of two in [16384, 1048576], got {}",
                self.design.taps
            ));
        }
        if let Some(f_xo) = self.design.crossover_hz_override
            && (!f_xo.is_finite() || !(100.0..=12_000.0).contains(&f_xo))
        {
            return Err(format!(
                "design.crossover_hz_override must be in [100, 12000] Hz, got {f_xo}"
            ));
        }
        if !self.design.crossover_phase_window_oct.is_finite()
            || !(0.5..=6.0).contains(&self.design.crossover_phase_window_oct)
        {
            return Err(format!(
                "design.crossover_phase_window_oct must be in [0.5, 6.0], got {}",
                self.design.crossover_phase_window_oct
            ));
        }
        if !self.design.crossover_phase_strength.is_finite()
            || !(0.0..=1.0).contains(&self.design.crossover_phase_strength)
        {
            return Err(format!(
                "design.crossover_phase_strength must be in [0.0, 1.0], got {}",
                self.design.crossover_phase_strength
            ));
        }
        if !self.design.crossover_phase_bulk_delay_ms.is_finite()
            || !(0.5..=25.0).contains(&self.design.crossover_phase_bulk_delay_ms)
        {
            return Err(format!(
                "design.crossover_phase_bulk_delay_ms must be in [0.5, 25.0] ms, got {}",
                self.design.crossover_phase_bulk_delay_ms
            ));
        }
        if !self.design.crossover_phase_min_coherence.is_finite()
            || self.design.crossover_phase_min_coherence <= 0.0
            || self.design.crossover_phase_min_coherence > 1.0
        {
            return Err(format!(
                "design.crossover_phase_min_coherence must be in (0.0, 1.0], got {}",
                self.design.crossover_phase_min_coherence
            ));
        }
        if !self.design.crossover_phase_window_cycles.is_finite()
            || !(2.0..=12.0).contains(&self.design.crossover_phase_window_cycles)
        {
            return Err(format!(
                "design.crossover_phase_window_cycles must be in [2.0, 12.0], got {}",
                self.design.crossover_phase_window_cycles
            ));
        }
        self.calibration.validate()?;
        self.verify.validate()?;
        if let Some(ref geom) = self.geometry {
            geom.validate()?;
        }
        Ok(())
    }

    pub fn fdw_config(&self) -> FdwConfig {
        FdwConfig {
            cycles: self.fdw.cycles,
            cycles_hf: self.fdw.cycles_hf,
            transition_lo_hz: self.fdw.transition_lo_hz,
            transition_hi_hz: self.fdw.transition_hi_hz,
            min_window_s: self.fdw.min_window_ms * 1e-3,
            max_window_s: self.fdw.max_window_ms * 1e-3,
            ..FdwConfig::default()
        }
    }
}

/// Microphone calibration file paths and default measurement orientation (`[calibration]`).
///
/// Relative paths are resolved against the TOML configuration file's parent directory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CalibrationConfig {
    /// Optional 0° (direct on-axis) microphone calibration `.txt` file path.
    pub direct_path: Option<String>,
    /// Optional 90° (vertical listening-position) microphone calibration `.txt` file path.
    pub vertical_path: Option<String>,
    /// Default microphone orientation angle in degrees (`90.0` = vertical, `0.0` = on-axis).
    pub default_mic_angle_deg: f64,
}

impl Default for CalibrationConfig {
    fn default() -> Self {
        Self {
            direct_path: None,
            vertical_path: None,
            default_mic_angle_deg: 90.0,
        }
    }
}

impl CalibrationConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !self.default_mic_angle_deg.is_finite()
            || !(0.0..=180.0).contains(&self.default_mic_angle_deg)
        {
            return Err(format!(
                "calibration.default_mic_angle_deg must be in [0, 180], got {}",
                self.default_mic_angle_deg
            ));
        }
        Ok(())
    }
}

/// Frequency-Dependent Windowing settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FdwSettings {
    pub cycles: f64,
    pub cycles_hf: f64,
    pub transition_lo_hz: f64,
    pub transition_hi_hz: f64,
    pub min_window_ms: f64,
    pub max_window_ms: f64,
}

impl Default for FdwSettings {
    fn default() -> Self {
        Self {
            cycles: 15.0,
            cycles_hf: 7.0,
            transition_lo_hz: 200.0,
            transition_hi_hz: 500.0,
            min_window_ms: 1.5,
            max_window_ms: 500.0,
        }
    }
}

/// Target level anchoring strategy (Review #1 D6 / ULTIMATE §8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetAnchorMode {
    /// Shift both L & R target curves down together by `max(0, bass_bump_db)` so a flat speaker
    /// with a `+3 dB` bass shelf needs `0 dB` bass boost (cuts mids/treble instead, saving headroom).
    #[default]
    PreferCuts,
    /// Anchor flat mids/treble directly to `0 dB` gain (ultrasonic band sits at exact `1.000`).
    Midband,
}

/// Base psychoacoustic target curve parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AdaptiveTargetConfig {
    /// Psychoacoustic low-frequency bass shelf boost in dB (default `+3.0` dB).
    pub bass_bump_db: f64,
    /// Transition center frequency for the bass shelf in Hz (default `150.0` Hz).
    pub bass_shelf_hz: f64,
    /// Smooth raised-cosine shelf transition width in octaves (default `1.2` oct).
    pub bass_shelf_width_oct: f64,
    /// Optional high-frequency tilt in dB/octave above `treble_tilt_start_hz` (default `0.0` = flat).
    pub treble_tilt_db_per_oct: f64,
    /// Start frequency for optional treble tilt in Hz (default `1000.0` Hz).
    pub treble_tilt_start_hz: f64,
    /// Roll target off smoothly below the speaker's detected natural `-6 dB` LF rolloff (C3).
    pub respect_lf_rolloff: bool,
    /// Level-anchoring strategy (`prefer_cuts` saves bass headroom per D6 / ULTIMATE §8.2).
    pub anchor_mode: TargetAnchorMode,
    /// Optional path to a custom REW-format target `.txt` curve overriding the parametric base curve.
    pub custom_curve_path: Option<String>,
    /// Gentle positive target bump (dB, default `0.0`; e.g. `2.5` dB) applied strictly in the
    /// valley between two detected bass resonances below `100 Hz` without lifting the boomy peaks.
    pub inter_resonance_bump_db: f64,
    /// Automatically recognize open-baffle / dipole 3-way bass speakers (gentle dipole slope +
    /// dedicated woofer detected as `ThreeWay`) and allow smooth dipole bass EQ down to
    /// `open_baffle_lf_floor_hz` instead of cutting off at the apparent dipole `-6 dB` shelf.
    pub open_baffle_3way_eq: bool,
    /// Safe low-frequency floor (Hz, default `30.0`, above typical 8"–12" OB woofer `f_s ≈ 28 Hz`)
    /// used when `open_baffle_3way_eq` is active on a detected 3-way channel.
    pub open_baffle_lf_floor_hz: f64,
    /// Allow Left and Right speakers to have independent, capability-adapted target curves below
    /// `omni_bass_max_hz` (default `true` for `<= 100 Hz`), because bass `<= 100 Hz` is strictly
    /// omnidirectional — a speaker capable of deeper/stronger bass should play it rather than
    /// being held back by a less-capable opposite speaker or asymmetric room coupling.
    pub asymmetric_sub100_target: bool,
    /// Upper boundary frequency (Hz, default `100.0`) below which bass is strictly omnidirectional
    /// and L/R target curves may diverge smoothly according to per-channel capability.
    pub omni_bass_max_hz: f64,
    /// Maximum cross-channel omnidirectional bass-sum compensation lift (dB, default `3.0`,
    /// matching power-sum conservation `10*log10(2)`) granted to the more capable speaker below
    /// `omni_bass_max_hz` when the opposite speaker rolls off (strictly bounded by C3 boost caps,
    /// LF rolloff, and resonance/distortion guards).
    pub omni_bass_compensation_max_db: f64,
    /// Explicit speaker `-6 dB` (`F6`) LF corner frequency (Hz) from near-field, quasi-anechoic,
    /// or datasheet spec. Overrides the room-derived `-6 dB` point and disables open-baffle
    /// lowering (`FIR-3`). Note: if a datasheet quotes only the `-3 dB` (`F3`) point, convert
    /// by alignment: sealed (Q=0.707): `F6 ≈ F3 / 1.316`; vented (B4): `F6 ≈ F3 / 1.147`;
    /// if unsure, enter the datasheet `F3` unchanged (conservative).
    pub speaker_lf_corner_hz: Option<f64>,
    /// Vented enclosure port tuning frequency (Hz). Floors both LF boost protection and any
    /// enabled subsonic HPF so the cone cannot unload below tuning (`FIR-3`).
    pub port_tuning_hz: Option<f64>,
    /// Enable an optional 4th-order Butterworth subsonic HPF when boosting below `2x` the LF
    /// corner or when `subsonic_hpf_hz` / `port_tuning_hz` is specified (`FIR-3`).
    pub subsonic_hpf_enabled: bool,
    /// Optional explicit cutoff (Hz) for the 4th-order subsonic HPF (default: `0.7 * corner`,
    /// floored by `port_tuning_hz` if set).
    pub subsonic_hpf_hz: Option<f64>,
}

impl Default for AdaptiveTargetConfig {
    fn default() -> Self {
        Self {
            bass_bump_db: 3.0,
            bass_shelf_hz: 150.0,
            bass_shelf_width_oct: 1.2,
            treble_tilt_db_per_oct: 0.0,
            treble_tilt_start_hz: 1_000.0,
            respect_lf_rolloff: true,
            anchor_mode: TargetAnchorMode::PreferCuts,
            custom_curve_path: None,
            inter_resonance_bump_db: 0.0,
            open_baffle_3way_eq: true,
            open_baffle_lf_floor_hz: 30.0,
            asymmetric_sub100_target: true,
            omni_bass_max_hz: 100.0,
            omni_bass_compensation_max_db: 3.0,
            speaker_lf_corner_hz: None,
            port_tuning_hz: None,
            subsonic_hpf_enabled: false,
            subsonic_hpf_hz: None,
        }
    }
}

/// Conservative adaptive penalty parameters for bass resonances, slow decays, and harmonic distortion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PenaltyConfig {
    /// Max anti-boom attenuation applied to detected bass resonance peaks (dB, default `2.5`).
    pub max_bass_resonance_penalty_db: f64,
    /// Max attenuation applied to lingering CSD decay ridges (dB, default `2.0`).
    pub max_decay_penalty_db: f64,
    /// Max attenuation applied to elevated perceptually weighted harmonic bands (dB, default `2.0`).
    pub max_harmonic_penalty_db: f64,
    /// Hard cap on combined adaptive target penalty at any frequency (dB, default `3.0`).
    pub max_total_annoyance_penalty_db: f64,
    /// Normalized annoyance/severity threshold (`0..1`) above which positive boost is blocked (`0 dB` cap).
    pub block_boost_above_score: f64,
    /// Fractional-octave smoothing applied to the penalty curve so adjustments stay smooth (default `1/6`).
    pub penalty_smoothing_oct: f64,
}

impl Default for PenaltyConfig {
    fn default() -> Self {
        Self {
            max_bass_resonance_penalty_db: 2.5,
            max_decay_penalty_db: 2.0,
            max_harmonic_penalty_db: 2.0,
            max_total_annoyance_penalty_db: 3.0,
            block_boost_above_score: 0.25,
            penalty_smoothing_oct: 1.0 / 6.0,
        }
    }
}

/// FIR filter inversion and 8fS synthesis settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FilterDesignConfig {
    /// Maximum positive boost allowed anywhere in the filter (dB, default `6.0`, C3).
    pub max_boost_db: f64,
    /// Maximum cut allowed in the filter (dB, default `20.0`).
    pub max_cut_db: f64,
    /// Lower edge of active correction band (Hz, default `20.0`).
    pub corr_min_hz: f64,
    /// Upper edge of active correction band (Hz, default `20_000.0`).
    pub corr_max_hz: f64,
    /// Output FIR tap count at 352.8 / 384 kHz (`2^19 = 524_288` default, `<= 2^20`).
    pub taps: usize,
    /// Spatial spread threshold (dB) flagging position-dependent nulls (default `6.0`, C4).
    pub spatial_null_spread_db: f64,
    /// Optional explicit inter-channel delay override in microseconds (`> 0` delays Left, `< 0` delays Right).
    /// When `None`, inter-channel delay is folded automatically only if both L and R used a timing reference.
    pub override_lr_delay_us: Option<f64>,
    /// Enable smooth bandwidth-limited all-pass excess-phase linearization around the detected speaker crossover.
    pub crossover_phase_linearize: bool,
    /// Optional manual crossover frequency override in Hz (`None` = auto-detect from direct L+R excess GD).
    pub crossover_hz_override: Option<f64>,
    /// Total raised-cosine frequency window width around the crossover in octaves (default `2.5`).
    pub crossover_phase_window_oct: f64,
    /// Crossover phase linearization strength in `[0.0, 1.0]` (default `0.85`).
    pub crossover_phase_strength: f64,
    /// Shared causal bulk delay (ms) budgeted for smooth crossover phase alignment (default `8.0` ms).
    pub crossover_phase_bulk_delay_ms: f64,
    /// Hölder-mean exponent for the dip-tolerant spectral envelope fed into magnitude inversion
    /// (`0.0` = dB mean, `2.0` = power mean, `4.0` = default peak-following envelope, `FIR-14`).
    pub envelope_power: f64,
    /// Fraction in `[0.0, 1.0]` scaling positive dip boosts as an optional user preference
    /// (`1.0` = full fill of the smoothed envelope deficit, `0.0` = cut-only, `FIR-14`).
    pub dip_fill: f64,
    /// Enable the decay-driven, Q-matched, seat-P25 parametric modal EQ stage below Schroeder
    /// (`FIR-1, FIR-7`). When enabled, steady-state bass-resonance and decay target penalties are
    /// dropped so the target remains the listening target.
    pub modal_eq_enabled: bool,
    /// Upper frequency limit (Hz) for parametric modal notches (default `250.0` Hz).
    pub modal_max_freq_hz: f64,
    /// Target modal `T60` decay time in seconds (default `0.35` s).
    pub modal_t60_target_s: f64,
    /// Maximum parametric modal notch cut depth in dB (default `18.0` dB).
    pub modal_max_cut_db: f64,
    /// Maximum estimated modal `Q` factor for Q-matched pole-cancelling notches (default `40.0`).
    pub modal_max_q: f64,
    /// Intended playback listening level in dB SPL (`None` = use sweep level as measured).
    /// When set and calibrated sweep SPL is available, harmonic dBc curves scale as `Hn ∝ L^n`,
    /// i.e. `+(n - 1)` dB per dB of level difference (`FIR-8`).
    pub listening_level_db_spl: Option<f64>,
    /// Enable the FIR-8 distortion boost budget `B_dist(f)` and LF excursion proxy `B_exc(f)`
    /// (default `true`).
    pub distortion_boost_budget: bool,
    /// Skip excess-phase correction where smoothed excess group delay is below Blauert–Laws /
    /// Lipshitz audibility thresholds (`FIR-10`, §7.2; default `true`).
    pub crossover_phase_audibility_gate: bool,
    /// Minimum cross-seat circular phase coherence `rho(f)` required to apply excess-phase
    /// correction (`FIR-10`, §7.2; default `0.8`).
    pub crossover_phase_min_coherence: f64,
    /// DRC-style frequency-dependent excess-phase pre-response window length `N` in cycles
    /// (`4.0..=6.0` recommended, capped at `2 ms` above `2 kHz` and `5 ms` below `500 Hz`, `FIR-10`).
    pub crossover_phase_window_cycles: f64,
}

impl Default for FilterDesignConfig {
    fn default() -> Self {
        Self {
            max_boost_db: 6.0,
            max_cut_db: 20.0,
            corr_min_hz: 20.0,
            corr_max_hz: 20_000.0,
            taps: 1 << 19,
            spatial_null_spread_db: 6.0,
            override_lr_delay_us: None,
            crossover_phase_linearize: false,
            crossover_hz_override: None,
            crossover_phase_window_oct: 2.5,
            crossover_phase_strength: 0.85,
            crossover_phase_bulk_delay_ms: 8.0,
            envelope_power: 4.0,
            dip_fill: 1.0,
            modal_eq_enabled: true,
            modal_max_freq_hz: 250.0,
            modal_t60_target_s: 0.35,
            modal_max_cut_db: 18.0,
            modal_max_q: 40.0,
            listening_level_db_spl: None,
            distortion_boost_budget: true,
            crossover_phase_audibility_gate: true,
            crossover_phase_min_coherence: 0.8,
            crossover_phase_window_cycles: 5.0,
        }
    }
}

/// Acoustic self-verification (`verify-acoustic`) sweep, calibration, and T1–T9 / C8–C9 pass thresholds (SV §5–§8).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VerifyConfig {
    /// Optional 0° (direct on-axis) microphone calibration file path.
    pub cal_direct_path: Option<String>,
    /// Optional 90° (vertical listening-position) microphone calibration file path.
    pub cal_vertical_path: Option<String>,
    /// Default microphone orientation angle in degrees (`90.0` = vertical at listening position).
    pub default_mic_angle_deg: f64,
    /// Conservative ESS sweep playback level in dBFS (default `-18.0` dBFS).
    pub sweep_level_dbfs: f64,
    /// Hard safety ceiling on sweep playback level in dBFS (default `-6.0` dBFS).
    pub max_sweep_level_dbfs: f64,
    /// Exponential sine sweep duration in seconds (default `3.0` s).
    pub sweep_duration_s: f64,
    /// Sweep start frequency in Hz (default `20.0` Hz).
    pub sweep_start_hz: f64,
    /// Sweep stop frequency in Hz (default `20_000.0` Hz).
    pub sweep_end_hz: f64,
    /// T1 bypass-vs-seed sanity gate max tolerance in dB across 40 Hz–10 kHz (default `2.0` dB).
    pub t1_bypass_tol_db: f64,
    /// T2 (C8) corrected magnitude tolerance above Schroeder in dB (default `1.0` dB).
    pub t2_above_schroeder_tol_db: f64,
    /// T2 (C8) corrected magnitude tolerance below Schroeder in dB (default `2.0` dB).
    pub t2_below_schroeder_tol_db: f64,
    /// T3 (filter-active − bypass) vs predicted correction RMS tolerance in dB (default `1.5` dB).
    pub t3_delta_rms_tol_db: f64,
    /// T4 (acoustic C5) max pre-ringing energy relative to main impulse peak in dB (default `-20.0` dB).
    pub t4_max_prering_db: f64,
    /// T4 (acoustic C5) max median in-band excess group delay in milliseconds (default `6.0` ms, M3).
    pub t4_max_excess_gd_ms: f64,
    /// T6 (acoustic C6) max L/R 1/3-octave level mismatch in 200 Hz–10 kHz (default `0.5` dB).
    pub t6_lr_level_tol_db: f64,
    /// T6 (acoustic C6) max inter-channel acoustic arrival delay error in microseconds (default `150.0` us).
    pub t6_lr_delay_tol_us: f64,
    /// T8 max broadband THD+N percentage allowed during verification sweep (default `5.0`%).
    pub t8_max_thd_percent: f64,
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            cal_direct_path: None,
            cal_vertical_path: None,
            default_mic_angle_deg: 90.0,
            sweep_level_dbfs: -18.0,
            max_sweep_level_dbfs: -6.0,
            sweep_duration_s: 3.0,
            sweep_start_hz: 20.0,
            sweep_end_hz: 20_000.0,
            t1_bypass_tol_db: 2.0,
            t2_above_schroeder_tol_db: 1.0,
            t2_below_schroeder_tol_db: 2.0,
            t3_delta_rms_tol_db: 1.5,
            t4_max_prering_db: -20.0,
            t4_max_excess_gd_ms: 6.0,
            t6_lr_level_tol_db: 0.5,
            t6_lr_delay_tol_us: 150.0,
            t8_max_thd_percent: 5.0,
        }
    }
}

impl VerifyConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !self.default_mic_angle_deg.is_finite()
            || !(0.0..=180.0).contains(&self.default_mic_angle_deg)
        {
            return Err(format!(
                "verify.default_mic_angle_deg must be in [0, 180], got {}",
                self.default_mic_angle_deg
            ));
        }
        if !self.max_sweep_level_dbfs.is_finite()
            || !(-40.0..=-1.0).contains(&self.max_sweep_level_dbfs)
        {
            return Err(format!(
                "verify.max_sweep_level_dbfs must be in [-40, -1], got {}",
                self.max_sweep_level_dbfs
            ));
        }
        if !self.sweep_level_dbfs.is_finite()
            || self.sweep_level_dbfs < -60.0
            || self.sweep_level_dbfs > self.max_sweep_level_dbfs
        {
            return Err(format!(
                "verify.sweep_level_dbfs ({}) must be in [-60, max_sweep_level_dbfs={}]",
                self.sweep_level_dbfs, self.max_sweep_level_dbfs
            ));
        }
        if !self.sweep_duration_s.is_finite() || !(0.25..=30.0).contains(&self.sweep_duration_s) {
            return Err(format!(
                "verify.sweep_duration_s must be in [0.25, 30], got {}",
                self.sweep_duration_s
            ));
        }
        if !self.sweep_start_hz.is_finite()
            || !self.sweep_end_hz.is_finite()
            || self.sweep_start_hz < 10.0
            || self.sweep_end_hz <= self.sweep_start_hz
            || self.sweep_end_hz > 24_000.0
        {
            return Err(format!(
                "invalid verify sweep range [{}, {}] Hz",
                self.sweep_start_hz, self.sweep_end_hz
            ));
        }
        for (name, val) in [
            ("verify.t1_bypass_tol_db", self.t1_bypass_tol_db),
            (
                "verify.t2_above_schroeder_tol_db",
                self.t2_above_schroeder_tol_db,
            ),
            (
                "verify.t2_below_schroeder_tol_db",
                self.t2_below_schroeder_tol_db,
            ),
            ("verify.t3_delta_rms_tol_db", self.t3_delta_rms_tol_db),
            ("verify.t4_max_excess_gd_ms", self.t4_max_excess_gd_ms),
            ("verify.t6_lr_level_tol_db", self.t6_lr_level_tol_db),
            ("verify.t6_lr_delay_tol_us", self.t6_lr_delay_tol_us),
            ("verify.t8_max_thd_percent", self.t8_max_thd_percent),
        ] {
            if !val.is_finite() || val <= 0.0 {
                return Err(format!("{name} must be finite and > 0, got {val}"));
            }
        }
        if !self.t4_max_prering_db.is_finite() || !(-120.0..=0.0).contains(&self.t4_max_prering_db)
        {
            return Err(format!(
                "verify.t4_max_prering_db must be in [-120, 0], got {}",
                self.t4_max_prering_db
            ));
        }
        Ok(())
    }
}

/// Optional shoebox room geometry for future image-source reflection simulation (SV §7, Phase 7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoomGeometryConfig {
    /// Room dimensions `[width_x_m, depth_y_m, height_z_m]` in meters.
    pub dims_m: [f64; 3],
    /// Left speaker acoustic center `[x, y, z]` in meters inside `[0..dims_m]`.
    pub speaker_l_m: [f64; 3],
    /// Right speaker acoustic center `[x, y, z]` in meters inside `[0..dims_m]`.
    pub speaker_r_m: [f64; 3],
    /// Listening position `[x, y, z]` in meters inside `[0..dims_m]`.
    pub listener_m: [f64; 3],
    /// Mean broadband wall absorption coefficient in `[0.0, 1.0)` (default `0.15`).
    #[serde(default = "default_surface_absorption")]
    pub surface_absorption: f64,
}

fn default_surface_absorption() -> f64 {
    0.15
}

impl RoomGeometryConfig {
    pub fn validate(&self) -> Result<(), String> {
        for (axis, &d) in ["width", "depth", "height"].iter().zip(self.dims_m.iter()) {
            if !d.is_finite() || !(0.5..=50.0).contains(&d) {
                return Err(format!(
                    "geometry.dims_m {axis} must be in [0.5, 50] m, got {d}"
                ));
            }
        }
        for (name, pt) in [
            ("speaker_l_m", self.speaker_l_m),
            ("speaker_r_m", self.speaker_r_m),
            ("listener_m", self.listener_m),
        ] {
            for i in 0..3 {
                if !pt[i].is_finite() || pt[i] < 0.0 || pt[i] > self.dims_m[i] {
                    return Err(format!(
                        "geometry.{name}[{i}]={} must lie within [0, {}] m",
                        pt[i], self.dims_m[i]
                    ));
                }
            }
        }
        if !self.surface_absorption.is_finite() || !(0.0..1.0).contains(&self.surface_absorption) {
            return Err(format!(
                "geometry.surface_absorption must be in [0, 1), got {}",
                self.surface_absorption
            ));
        }
        Ok(())
    }
}
