// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Strict SI-prefixed engineering value grammar for crossover components (§4.1).
//!
//! Bare numbers are always rejected for component values to prevent unit ambiguity.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// Physical quantity represented by a unit-tagged value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuantityKind {
    Resistance,
    Inductance,
    Capacitance,
    Frequency,
    Power,
    Voltage,
    Tolerance,
}

impl QuantityKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Resistance => "resistance",
            Self::Inductance => "inductance",
            Self::Capacitance => "capacitance",
            Self::Frequency => "frequency",
            Self::Power => "power",
            Self::Voltage => "voltage",
            Self::Tolerance => "tolerance",
        }
    }
}

/// Errors produced when parsing a unit-tagged engineering value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnitError {
    Empty,
    BareNumber(String),
    WrongUnit {
        expected: QuantityKind,
        got: QuantityKind,
        raw: String,
    },
    NonFinite(String),
    NonPositive(String),
    InvalidSyntax(String),
}

impl fmt::Display for UnitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "empty component value"),
            Self::BareNumber(s) => {
                write!(
                    f,
                    "bare number '{s}' is not allowed; specify an explicit unit (e.g. 3.3R, 0.82mH, 6.8uF)"
                )
            }
            Self::WrongUnit { expected, got, raw } => write!(
                f,
                "wrong unit in '{raw}': expected {}, got {}",
                expected.label(),
                got.label()
            ),
            Self::NonFinite(s) => write!(f, "non-finite value '{s}'"),
            Self::NonPositive(s) => write!(f, "value '{s}' must be strictly positive"),
            Self::InvalidSyntax(s) => write!(f, "unparseable value/unit '{s}'"),
        }
    }
}

impl std::error::Error for UnitError {}

/// A YAML component-value field that preserves the exact source string for byte-stable
/// round-trips while still capturing bare YAML numbers so validation can report exact paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnitField {
    Text(String),
    BareNumber(String),
}

impl UnitField {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Text(s) | Self::BareNumber(s) => s.as_str(),
        }
    }

    pub fn text(s: impl Into<String>) -> Self {
        Self::Text(s.into())
    }

    pub fn parse(&self, expected: QuantityKind) -> Result<f64, UnitError> {
        match self {
            Self::BareNumber(s) => Err(UnitError::BareNumber(s.clone())),
            Self::Text(s) => parse_quantity(s, expected),
        }
    }
}

impl From<&str> for UnitField {
    fn from(s: &str) -> Self {
        Self::Text(s.to_string())
    }
}

impl From<String> for UnitField {
    fn from(s: String) -> Self {
        Self::Text(s)
    }
}

impl Serialize for UnitField {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for UnitField {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UnitFieldVisitor;

        impl<'de> de::Visitor<'de> for UnitFieldVisitor {
            type Value = UnitField;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a unit-suffixed string such as '3.3R', '0.82mH', or '6.8uF'")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(UnitField::Text(v.to_string()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(UnitField::Text(v))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(UnitField::BareNumber(v.to_string()))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(UnitField::BareNumber(v.to_string()))
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(UnitField::BareNumber(v.to_string()))
            }
        }

        deserializer.deserialize_any(UnitFieldVisitor)
    }
}

/// Parsed quantity with both SI base value and original text preserved.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedUnit {
    pub kind: QuantityKind,
    pub value: f64,
    pub raw: String,
}

/// Parse a value string requiring a specific [`QuantityKind`], enforcing finite > 0.
pub fn parse_quantity(input: &str, expected: QuantityKind) -> Result<f64, UnitError> {
    let parsed = parse_any_quantity(input)?;
    if parsed.kind != expected {
        return Err(UnitError::WrongUnit {
            expected,
            got: parsed.kind,
            raw: input.trim().to_string(),
        });
    }
    Ok(parsed.value)
}

pub fn parse_resistance(input: &str) -> Result<f64, UnitError> {
    parse_quantity(input, QuantityKind::Resistance)
}

pub fn parse_inductance(input: &str) -> Result<f64, UnitError> {
    parse_quantity(input, QuantityKind::Inductance)
}

pub fn parse_capacitance(input: &str) -> Result<f64, UnitError> {
    parse_quantity(input, QuantityKind::Capacitance)
}

pub fn parse_frequency(input: &str) -> Result<f64, UnitError> {
    parse_quantity(input, QuantityKind::Frequency)
}

pub fn parse_power(input: &str) -> Result<f64, UnitError> {
    parse_quantity(input, QuantityKind::Power)
}

pub fn parse_voltage(input: &str) -> Result<f64, UnitError> {
    parse_quantity(input, QuantityKind::Voltage)
}

pub fn parse_tolerance(input: &str) -> Result<f64, UnitError> {
    parse_quantity(input, QuantityKind::Tolerance)
}

/// Parse any supported unit-tagged value into its `(QuantityKind, base_si_value)`.
///
/// Supports both standard suffix forms (`3.3R`, `3.3ohm`, `3.3Ω`, `1.5k`, `0.82mH`,
/// `820uH`, `820µH`, `6.8uF`, `6.8µF`, `680nF`, `2200Hz`, `2.2kHz`, `10W`, `250V`, `5%`)
/// and infix engineering notation (`3R3`, `0R28`, `1k5`, `6u8`, `4µ7`, `680n`, `4n7`,
/// `4p7`, `1m5H`, `2k2Hz`). Rejects bare numbers, non-finite numbers, and `<= 0`.
pub fn parse_any_quantity(input: &str) -> Result<ParsedUnit, UnitError> {
    let s = input.trim();
    if s.is_empty() {
        return Err(UnitError::Empty);
    }

    // Check for bare numbers (including bare NaN/inf or plain numeric strings)
    if s.parse::<f64>().is_ok() {
        let lower = s.to_ascii_lowercase();
        if lower.contains("nan") || lower.contains("inf") {
            return Err(UnitError::NonFinite(s.to_string()));
        }
        return Err(UnitError::BareNumber(s.to_string()));
    }

    // Try infix engineering notation first (digits + marker + digits + optional trailing unit)
    // Examples: 3R3, 0R28, 1k5, 6u8, 6u8F, 4µ7, 4n7, 4p7, 2k2Hz, 0m82H
    if let Some((kind, value)) = try_parse_infix(s)? {
        return finish_parsed(kind, value, s);
    }

    // Otherwise split leading signed/decimal number + trailing unit suffix
    let (num_str, unit_str) = split_number_and_unit(s)?;
    if unit_str.is_empty() {
        return Err(UnitError::BareNumber(s.to_string()));
    }
    let lower_num = num_str.to_ascii_lowercase();
    if lower_num.contains("nan") || lower_num.contains("inf") {
        return Err(UnitError::NonFinite(s.to_string()));
    }
    let num: f64 = num_str
        .parse()
        .map_err(|_| UnitError::InvalidSyntax(s.to_string()))?;
    if !num.is_finite() {
        return Err(UnitError::NonFinite(s.to_string()));
    }

    let (kind, scale) =
        parse_unit_suffix(unit_str).ok_or_else(|| UnitError::InvalidSyntax(s.to_string()))?;
    finish_parsed(kind, num * scale, s)
}

fn finish_parsed(kind: QuantityKind, value: f64, raw: &str) -> Result<ParsedUnit, UnitError> {
    if !value.is_finite() {
        return Err(UnitError::NonFinite(raw.to_string()));
    }
    if value <= 0.0 {
        return Err(UnitError::NonPositive(raw.to_string()));
    }
    Ok(ParsedUnit {
        kind,
        value,
        raw: raw.to_string(),
    })
}

fn split_number_and_unit(s: &str) -> Result<(&str, &str), UnitError> {
    let bytes = s.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let mut saw_digit = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        saw_digit = true;
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            saw_digit = true;
            i += 1;
        }
    }
    // Check for NaN / inf prefix followed by a unit (e.g. "NaNuF", "infR")
    if !saw_digit {
        let lower = s.to_ascii_lowercase();
        if lower.starts_with("nan")
            || lower.starts_with("inf")
            || lower.starts_with("-inf")
            || lower.starts_with("+inf")
        {
            return Err(UnitError::NonFinite(s.to_string()));
        }
        return Err(UnitError::InvalidSyntax(s.to_string()));
    }
    let num = &s[..i];
    let unit = s[i..].trim();
    Ok((num, unit))
}

fn try_parse_infix(s: &str) -> Result<Option<(QuantityKind, f64)>, UnitError> {
    // Optional leading sign
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };

    // Must start with ASCII digits and contain NO '.' before the infix marker
    let int_end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if int_end == 0 || int_end == rest.len() {
        return Ok(None);
    }
    let int_part = &rest[..int_end];
    let after_int = &rest[int_end..];
    let mut chars = after_int.chars();
    let marker = match chars.next() {
        Some(c) => c,
        None => return Ok(None),
    };
    let after_marker = chars.as_str();
    let frac_end = after_marker
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if frac_end == 0 {
        return Ok(None);
    }
    let frac_part = &after_marker[..frac_end];
    let tail = after_marker[frac_end..].trim();

    let combined = format!("{int_part}.{frac_part}");
    let mut val: f64 = combined
        .parse()
        .map_err(|_| UnitError::InvalidSyntax(s.to_string()))?;
    if neg {
        val = -val;
    }

    let resolved = match (marker, tail) {
        // Resistance: 3R3, 0R28, 1k5, 1k5R, 2K2, 1M5, 1M5R
        ('R' | 'r', "") => Some((QuantityKind::Resistance, val)),
        ('k' | 'K', "" | "R" | "r") => Some((QuantityKind::Resistance, val * 1e3)),
        ('M', "" | "R" | "r") => Some((QuantityKind::Resistance, val * 1e6)),
        // Inductance: 0m82H, 1u5H, 1µ5H, 10n5H
        ('m', "H") => Some((QuantityKind::Inductance, val * 1e-3)),
        ('u' | '\u{00B5}' | '\u{03BC}', "H") => Some((QuantityKind::Inductance, val * 1e-6)),
        ('n', "H") => Some((QuantityKind::Inductance, val * 1e-9)),
        // Capacitance: 6u8, 6u8F, 6µ8, 6µ8F, 4n7, 4n7F, 4p7, 4p7F
        ('u' | '\u{00B5}' | '\u{03BC}', "" | "F") => Some((QuantityKind::Capacitance, val * 1e-6)),
        ('n', "" | "F") => Some((QuantityKind::Capacitance, val * 1e-9)),
        ('p', "" | "F") => Some((QuantityKind::Capacitance, val * 1e-12)),
        // Frequency: 2k2Hz
        ('k' | 'K', t) if t.eq_ignore_ascii_case("hz") => {
            Some((QuantityKind::Frequency, val * 1e3))
        }
        _ => None,
    };

    Ok(resolved)
}

fn parse_unit_suffix(unit: &str) -> Option<(QuantityKind, f64)> {
    // Normalize Greek mu (\u{03BC}) and micro sign (\u{00B5}) to 'u', Ohm sign (\u{2126}) to 'Ω'
    let norm: String = unit
        .chars()
        .map(|c| match c {
            '\u{00B5}' | '\u{03BC}' => 'u',
            '\u{2126}' => '\u{03A9}',
            other => other,
        })
        .collect();

    match norm.as_str() {
        // Resistance
        "mR" | "mohm" | "mOhm" | "mOHM" | "m\u{03A9}" => Some((QuantityKind::Resistance, 1e-3)),
        "R" | "r" | "ohm" | "Ohm" | "OHM" | "ohms" | "\u{03A9}" => {
            Some((QuantityKind::Resistance, 1.0))
        }
        "k" | "K" | "kR" | "KR" | "kohm" | "kOhm" | "kOHM" | "k\u{03A9}" | "K\u{03A9}" => {
            Some((QuantityKind::Resistance, 1e3))
        }
        "M" | "MR" | "Mohm" | "MOhm" | "MOHM" | "M\u{03A9}" => {
            Some((QuantityKind::Resistance, 1e6))
        }

        // Inductance
        "nH" => Some((QuantityKind::Inductance, 1e-9)),
        "uH" => Some((QuantityKind::Inductance, 1e-6)),
        "mH" => Some((QuantityKind::Inductance, 1e-3)),
        "H" => Some((QuantityKind::Inductance, 1.0)),

        // Capacitance
        "pF" => Some((QuantityKind::Capacitance, 1e-12)),
        "nF" => Some((QuantityKind::Capacitance, 1e-9)),
        "uF" => Some((QuantityKind::Capacitance, 1e-6)),
        "mF" => Some((QuantityKind::Capacitance, 1e-3)),
        "F" => Some((QuantityKind::Capacitance, 1.0)),

        // Frequency
        "Hz" | "hz" | "HZ" => Some((QuantityKind::Frequency, 1.0)),
        "kHz" | "khz" | "KHz" | "KHZ" => Some((QuantityKind::Frequency, 1e3)),
        "MHz" | "mhz" | "MHZ" => Some((QuantityKind::Frequency, 1e6)),

        // Power
        "mW" => Some((QuantityKind::Power, 1e-3)),
        "W" => Some((QuantityKind::Power, 1.0)),
        "kW" => Some((QuantityKind::Power, 1e3)),

        // Voltage
        "mV" => Some((QuantityKind::Voltage, 1e-3)),
        "V" => Some((QuantityKind::Voltage, 1.0)),
        "kV" => Some((QuantityKind::Voltage, 1e3)),

        // Tolerance
        "%" => Some((QuantityKind::Tolerance, 1.0)),

        _ => None,
    }
}

/// Format a base SI value in canonical §4.1 representation (up to 6 significant digits, A-19).
pub fn canonical_string(kind: QuantityKind, value: f64) -> String {
    let value = round_sig(value, 6);
    match kind {
        QuantityKind::Resistance => {
            if value >= 1e6 {
                format!("{}MR", format_sig(value / 1e6, 6))
            } else if value >= 1e3 {
                format!("{}kR", format_sig(value / 1e3, 6))
            } else if value >= 0.1 {
                format!("{}R", format_sig(value, 6))
            } else {
                format!("{}mR", format_sig(value * 1e3, 6))
            }
        }
        QuantityKind::Inductance => {
            if value >= 1.0 {
                format!("{}H", format_sig(value, 6))
            } else if value >= 1e-4 {
                format!("{}mH", format_sig(value * 1e3, 6))
            } else if value >= 1e-7 {
                format!("{}uH", format_sig(value * 1e6, 6))
            } else {
                format!("{}nH", format_sig(value * 1e9, 6))
            }
        }
        QuantityKind::Capacitance => {
            if value >= 1.0 {
                format!("{}F", format_sig(value, 6))
            } else if value >= 1e-6 {
                format!("{}uF", format_sig(value * 1e6, 6))
            } else if value >= 1e-9 {
                format!("{}nF", format_sig(value * 1e9, 6))
            } else {
                format!("{}pF", format_sig(value * 1e12, 6))
            }
        }
        QuantityKind::Frequency => format!("{}Hz", format_sig(value, 6)),
        QuantityKind::Power => {
            if value >= 1e3 {
                format!("{}kW", format_sig(value / 1e3, 6))
            } else if value >= 0.1 {
                format!("{}W", format_sig(value, 6))
            } else {
                format!("{}mW", format_sig(value * 1e3, 6))
            }
        }
        QuantityKind::Voltage => {
            if value >= 1e3 {
                format!("{}kV", format_sig(value / 1e3, 6))
            } else if value >= 0.1 {
                format!("{}V", format_sig(value, 6))
            } else {
                format!("{}mV", format_sig(value * 1e3, 6))
            }
        }
        QuantityKind::Tolerance => format!("{}%", format_sig(value, 6)),
    }
}

fn round_sig(v: f64, sig_figs: usize) -> f64 {
    if !v.is_finite() || v == 0.0 {
        return 0.0;
    }
    let exp = v.abs().log10().floor() as i32;
    if exp.abs() >= 290 {
        return v;
    }
    let scale = 10f64.powi(sig_figs as i32 - 1 - exp);
    (v * scale).round() / scale
}

fn format_sig(v: f64, sig_figs: usize) -> String {
    if !v.is_finite() || v == 0.0 {
        return "0".to_string();
    }
    let abs = v.abs();
    let exp = abs.log10().floor() as i32;
    let decimals = (sig_figs as i32 - 1 - exp).clamp(0, 15) as usize;
    let s = format!("{v:.decimals$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    }
}
