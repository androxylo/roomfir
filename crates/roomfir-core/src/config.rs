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
    pub fdw: FdwSettings,
    pub target: AdaptiveTargetConfig,
    pub penalties: PenaltyConfig,
    pub design: FilterDesignConfig,
}

impl RoomfirConfig {
    /// Load configuration from a TOML file on disk and validate all parameters.
    /// Relative `target.custom_curve_path` values are resolved against the config file's directory (IO13).
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("failed to read config '{}': {e}", path.display()))?;
        let mut cfg = Self::from_toml_str(&text)
            .map_err(|e| format!("invalid config '{}': {e}", path.display()))?;
        if let Some(ref rel) = cfg.target.custom_curve_path {
            let p = Path::new(rel);
            if p.is_relative()
                && let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                cfg.target.custom_curve_path = Some(parent.join(p).to_string_lossy().into_owned());
            }
        }
        Ok(cfg)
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
            return Err(format!("fdw.cycles must be in (0, 200], got {}", self.fdw.cycles));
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
        if !self.target.bass_bump_db.is_finite() || !(-6.0..=12.0).contains(&self.target.bass_bump_db) {
            return Err(format!(
                "target.bass_bump_db must be in [-6, 12], got {}",
                self.target.bass_bump_db
            ));
        }
        if !self.target.bass_shelf_hz.is_finite() || !(30.0..=500.0).contains(&self.target.bass_shelf_hz) {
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
        for (name, v) in [
            ("penalties.max_bass_resonance_penalty_db", self.penalties.max_bass_resonance_penalty_db),
            ("penalties.max_decay_penalty_db", self.penalties.max_decay_penalty_db),
            ("penalties.max_harmonic_penalty_db", self.penalties.max_harmonic_penalty_db),
            ("penalties.max_total_annoyance_penalty_db", self.penalties.max_total_annoyance_penalty_db),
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
        if !self.design.max_boost_db.is_finite() || !(0.0..=15.0).contains(&self.design.max_boost_db) {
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
        if self.design.taps < 16_384 || !self.design.taps.is_power_of_two() || self.design.taps > (1 << 20) {
            return Err(format!(
                "design.taps must be a power of two in [16384, 1048576], got {}",
                self.design.taps
            ));
        }
        Ok(())
    }

    pub fn fdw_config(&self) -> FdwConfig {
        FdwConfig {
            cycles: self.fdw.cycles,
            min_window_s: self.fdw.min_window_ms * 1e-3,
            max_window_s: self.fdw.max_window_ms * 1e-3,
            ..FdwConfig::default()
        }
    }
}

/// Frequency-Dependent Windowing settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FdwSettings {
    pub cycles: f64,
    pub min_window_ms: f64,
    pub max_window_ms: f64,
}

impl Default for FdwSettings {
    fn default() -> Self {
        Self {
            cycles: 15.0,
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
        }
    }
}
