// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Provenance tracking (build SHA, SHA-256 hashing, append-only journal, notes, attachments)
//! and public-repo / Windows NTFS hygiene guards (§3.3, §3.5, §3.6).

use std::io::Read;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::xover::schema::{AuthorKind, Side};

/// Package version embedded at compile time.
pub const ROOMFIR_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Short git commit SHA embedded by `build.rs` (§3.3).
pub const ROOMFIR_GIT_SHA: &str = env!("ROOMFIR_GIT_SHA");

/// Compute lowercase hex SHA-256 of an in-memory byte slice.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

/// Stream-hash a file on disk into lowercase hex SHA-256.
pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = std::fs::File::open(path)
        .map_err(|e| format!("failed to open '{}' for hashing: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("failed to read '{}' for hashing: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok(hex)
}

/// Deterministic UTC ISO-8601 timestamp (`YYYY-MM-DDTHH:MM:SSZ`) without extra chrono deps.
pub fn now_utc_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_unix_secs_iso8601(secs)
}

/// Format Unix epoch seconds into `YYYY-MM-DDTHH:MM:SSZ` (Howard Hinnant civil-from-days).
pub fn format_unix_secs_iso8601(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// Validate a project slug or filename stem against Windows NTFS & cross-platform rules (§3.5).
pub fn validate_ntfs_safe_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("name must be non-empty".to_string());
    }
    if name.ends_with('.') || name.ends_with(' ') || name.starts_with('.') {
        return Err(format!(
            "invalid name '{name}': cannot start with '.' or end with '.'/space on NTFS"
        ));
    }
    if name.contains("..") {
        return Err(format!("invalid name '{name}': '..' is not allowed"));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(format!(
            "invalid name '{name}': only [A-Za-z0-9._-] characters are allowed (§3.5)"
        ));
    }
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.contains(&stem.as_str()) {
        return Err(format!(
            "invalid name '{name}': '{stem}' is a Windows NTFS reserved device name"
        ));
    }
    Ok(())
}

/// Extract only the base filename (never leaks parent directories or user paths, §3.6).
pub fn sanitize_basename(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Strip device GUIDs and any embedded local username/hostname from audio device names (§3.6).
pub fn sanitize_device_name(raw: &str) -> String {
    let mut out = strip_braced_guids(raw);
    for env_key in ["USERNAME", "USER", "COMPUTERNAME", "HOSTNAME"] {
        if let Ok(val) = std::env::var(env_key) {
            let v = val.trim();
            if v.len() >= 3 {
                out = replace_case_insensitive(&out, v, "<redacted>");
            }
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_braced_guids(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '{' {
            let mut inner = String::new();
            let mut closed = false;
            for nc in chars.by_ref() {
                if nc == '}' {
                    closed = true;
                    break;
                }
                inner.push(nc);
            }
            let looks_like_guid = closed
                && inner.len() >= 32
                && inner
                    .chars()
                    .all(|ch| ch.is_ascii_hexdigit() || ch == '-' || ch == '.');
            if !looks_like_guid {
                out.push('{');
                out.push_str(&inner);
                if closed {
                    out.push('}');
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    let lower_h = haystack.to_ascii_lowercase();
    let lower_n = needle.to_ascii_lowercase();
    if lower_n.is_empty() {
        return haystack.to_string();
    }
    let mut out = String::with_capacity(haystack.len());
    let mut idx = 0;
    while let Some(pos) = lower_h[idx..].find(&lower_n) {
        out.push_str(&haystack[idx..idx + pos]);
        out.push_str(replacement);
        idx += pos + lower_n.len();
    }
    out.push_str(&haystack[idx..]);
    out
}

/// One pre-push public-repo hygiene finding (§3.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HygieneFinding {
    pub rule: String,
    pub location: String,
    pub excerpt: String,
}

/// Scan text content (e.g. a git diff or YAML file) for accidental personal/machine/secret leaks
/// before pushing a potentially public projects repository (§3.6).
pub fn scan_text_for_hygiene_leaks(location: &str, text: &str) -> Vec<HygieneFinding> {
    let mut hits = Vec::new();
    for (line_idx, line) in text.lines().enumerate() {
        let loc = format!("{location}:{}", line_idx + 1);
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();

        // 1. Absolute user/home paths
        for pat in [
            "c:\\users\\",
            "c:/users/",
            "d:\\users\\",
            "d:/users/",
            "\\\\?\\",
            "/users/",
            "/home/",
        ] {
            if lower.contains(pat) {
                hits.push(HygieneFinding {
                    rule: "absolute_user_path".to_string(),
                    location: loc.clone(),
                    excerpt: truncate_excerpt(trimmed),
                });
                break;
            }
        }

        // 2. High-confidence token/secret prefixes
        for tok in [
            "ghp_",
            "github_pat_",
            "sk-or-v1-",
            "sk-proj-",
            "sk-ant-",
            "akia",
            "aiza",
            "-----begin private key-----",
            "-----begin rsa private key-----",
            "-----begin openssh private key-----",
        ] {
            if lower.contains(tok) {
                hits.push(HygieneFinding {
                    rule: "secret_token".to_string(),
                    location: loc.clone(),
                    excerpt: truncate_excerpt(trimmed),
                });
                break;
            }
        }

        // 3. E-mail addresses (skip known benign placeholders/schemas like `LR4@2200Hz` or URLs)
        if looks_like_email(trimmed) {
            hits.push(HygieneFinding {
                rule: "email_address".to_string(),
                location: loc,
                excerpt: truncate_excerpt(trimmed),
            });
        }
    }
    hits
}

fn looks_like_email(line: &str) -> bool {
    for token in line.split(|c: char| {
        c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']')
    }) {
        let Some((local, domain)) = token.split_once('@') else {
            continue;
        };
        if local.is_empty() || domain.len() < 4 || !domain.contains('.') {
            continue;
        }
        // Reject crossover alignment syntax like `LR4@2200Hz` or `LR4@2.2kHz`
        let dom_lower = domain.to_ascii_lowercase();
        if dom_lower.ends_with("hz") {
            continue;
        }
        // Domain TLD should be alphabetic of length 2..=12
        let tld = domain.rsplit('.').next().unwrap_or("");
        if tld.len() >= 2
            && tld.len() <= 12
            && tld.chars().all(|c| c.is_ascii_alphabetic())
            && local
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
            && domain
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        {
            return true;
        }
    }
    false
}

fn truncate_excerpt(s: &str) -> String {
    if s.len() <= 120 {
        s.to_string()
    } else {
        let mut end = 117;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &s[..end])
    }
}

/// Append-only journal event written to `journal.yaml` as a multi-document YAML stream (§3.4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalEvent {
    pub timestamp: String,
    pub action: String,
    pub actor: AuthorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<Side>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_id: Option<String>,
    pub summary: String,
    pub roomfir_version: String,
    pub roomfir_commit: String,
}

impl JournalEvent {
    pub fn new(
        action: impl Into<String>,
        actor: AuthorKind,
        side: Option<Side>,
        object_id: Option<String>,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            timestamp: now_utc_iso8601(),
            action: action.into(),
            actor,
            side,
            object_id,
            summary: summary.into(),
            roomfir_version: ROOMFIR_VERSION.to_string(),
            roomfir_commit: ROOMFIR_GIT_SHA.to_string(),
        }
    }
}

/// Human/AI session note or listening impression stored in `notes/Nxxxx.yaml` (§3.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoteEntry {
    pub id: String,
    pub created: String,
    pub author: AuthorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<Side>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating_1_to_5: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub music: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ambient_temp_c: Option<f64>,
    pub text: String,
}

/// Attachment metadata record in `attachments/attachments.yaml` (§3.1, §3.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttachmentRecord {
    pub id: String,
    pub sha256: String,
    pub rel_path: String,
    pub original_filename: String,
    pub created: String,
    pub caption: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<Side>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AttachmentsIndex {
    #[serde(default)]
    pub attachments: Vec<AttachmentRecord>,
}
