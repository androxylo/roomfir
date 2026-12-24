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

/// Validate a project slug or filename stem against Windows NTFS & cross-platform rules (§3.5, B-30).
pub fn validate_ntfs_safe_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("name must be non-empty".to_string());
    }
    if name.len() > 64 {
        return Err(format!(
            "invalid name '{name}': length {} exceeds 64-character safe limit (B-30)",
            name.len()
        ));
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
        "CON", "PRN", "AUX", "NUL", "COM0", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT0", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8",
        "LPT9",
    ];
    if RESERVED.contains(&stem.as_str()) {
        return Err(format!(
            "invalid name '{name}': '{stem}' is a Windows NTFS reserved device name"
        ));
    }
    Ok(())
}

/// Strictly validate a crossover object ID (`S0001`, `M0001`, `C0001`, `N0001`, `A0001`, `P001`,
/// `SE0001`, `F0001`) so path traversal, absolute paths, drive letters, and separators can never
/// escape the project directory (B-5, F-14).
pub fn validate_xo_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.contains('/')
        || id.contains('\\')
        || id.contains(':')
        || id.contains('\0')
    {
        return Err(format!(
            "invalid crossover object ID '{id}': path separators and drive prefixes are forbidden"
        ));
    }
    validate_ntfs_safe_name(id)
}

/// Strictly validate a relative project-internal file path (e.g. `meta.source.file = "raw/<sha>.wav"`)
/// so a crafted YAML file pulled from a remote can never read outside the project root (B-5).
pub fn validate_rel_project_path(rel: &str) -> Result<(), String> {
    if rel.is_empty() || rel.contains('\0') {
        return Err("project-relative path must be non-empty".to_string());
    }
    let p = Path::new(rel);
    if p.is_absolute() || rel.starts_with('/') || rel.starts_with('\\') || rel.contains(':') {
        return Err(format!(
            "invalid project-relative path '{rel}': must not be absolute or contain drive prefixes"
        ));
    }
    for comp in p.components() {
        match comp {
            std::path::Component::Normal(_) => {}
            _ => {
                return Err(format!(
                    "invalid project-relative path '{rel}': parent/root traversal components are forbidden"
                ));
            }
        }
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
/// before pushing a potentially public projects repository (§3.6, B-15, B2-5, F2-11).
/// All returned excerpts are redacted so matched secrets, emails, or personal paths are never
/// echoed back into tool output or LLM transcripts.
pub fn scan_text_for_hygiene_leaks(location: &str, text: &str) -> Vec<HygieneFinding> {
    let mut hits = Vec::new();
    for (line_idx, line) in text.lines().enumerate() {
        let loc = format!("{location}:{}", line_idx + 1);
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();

        // 1. Absolute user/home paths (Windows drive paths, UNC extended paths, Unix /Users/, /home/)
        if contains_absolute_user_path(&lower) {
            hits.push(HygieneFinding {
                rule: "absolute_user_path".to_string(),
                location: loc.clone(),
                excerpt: "<redacted absolute user path>".to_string(),
            });
        }

        // 2. High-confidence token/secret prefixes (case-sensitive where needed to avoid false
        //    positives such as "Slovakia" matching "akia", B-15)
        if contains_secret_token(trimmed, &lower) {
            hits.push(HygieneFinding {
                rule: "secret_token".to_string(),
                location: loc.clone(),
                excerpt: "<redacted secret token>".to_string(),
            });
        }

        // 3. E-mail addresses (skip known benign placeholders/schemas like `LR4@2200Hz` or URLs)
        if looks_like_email(trimmed) {
            hits.push(HygieneFinding {
                rule: "email_address".to_string(),
                location: loc,
                excerpt: "<redacted email address>".to_string(),
            });
        }
    }
    hits
}

/// Scan raw bytes (including binary or renamed files) for hygiene leaks (F-2, B-15, F2-4, B2-7).
///
/// Scans the ENTIRE blob in overlapping chunks (no head/tail middle gap) so secrets embedded in
/// the middle of multi-megabyte attachments or `.mdat` files are always caught while keeping
/// per-chunk memory bounded.
pub fn scan_bytes_for_hygiene_leaks(location: &str, bytes: &[u8]) -> Vec<HygieneFinding> {
    if bytes.is_empty() {
        return Vec::new();
    }
    if is_likely_text(bytes) {
        let text = String::from_utf8_lossy(bytes);
        return scan_text_for_hygiene_leaks(location, &text);
    }

    // Binary blob: scan ENTIRE slice in 1 MiB chunks with 4 KiB overlap (F2-4) for both secret
    // signatures and embedded ASCII user paths (such as REW .mdat sourceFileName / cal paths, B2-7).
    const CHUNK: usize = 1024 * 1024;
    const OVERLAP: usize = 4096;
    let mut hits = Vec::new();
    let mut offset = 0usize;
    while offset < bytes.len() {
        let end = (offset + CHUNK).min(bytes.len());
        let loc = if offset == 0 && end == bytes.len() {
            location.to_string()
        } else {
            format!("{location}@{offset}")
        };
        scan_binary_slice_for_secrets(&loc, &bytes[offset..end], &mut hits);
        if !hits.is_empty() {
            // One finding per rule per blob is enough to refuse without spamming output.
            break;
        }
        if end == bytes.len() {
            break;
        }
        offset = end.saturating_sub(OVERLAP);
    }
    hits
}

/// Stream-scan a file on disk in bounded overlapping chunks without loading multi-hundred-MB
/// LFS files whole into memory (F2-4, B2-N2).
pub fn scan_file_for_hygiene_leaks(
    location: &str,
    path: &std::path::Path,
) -> Result<Vec<HygieneFinding>, String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)
        .map_err(|e| format!("hygiene scan failed opening '{location}': {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("hygiene scan failed stating '{location}': {e}"))?;
    if meta.len() == 0 {
        return Ok(Vec::new());
    }
    // Small files (<= 2 MiB): direct single read & scan
    if meta.len() <= 2 * 1024 * 1024 {
        let mut buf = Vec::with_capacity(meta.len() as usize);
        file.read_to_end(&mut buf)
            .map_err(|e| format!("hygiene scan failed reading '{location}': {e}"))?;
        return Ok(scan_bytes_for_hygiene_leaks(location, &buf));
    }

    const CHUNK: usize = 1024 * 1024;
    const OVERLAP: usize = 4096;
    let mut chunk_buf = vec![0u8; CHUNK];
    let mut tail_carry: Vec<u8> = Vec::new();
    let mut is_text: Option<bool> = None;
    let mut offset = 0u64;
    let mut hits = Vec::new();

    loop {
        let n = file
            .read(&mut chunk_buf)
            .map_err(|e| format!("hygiene scan failed reading '{location}': {e}"))?;
        if n == 0 {
            break;
        }
        let mut window = Vec::with_capacity(tail_carry.len() + n);
        window.extend_from_slice(&tail_carry);
        window.extend_from_slice(&chunk_buf[..n]);

        let text_mode = *is_text.get_or_insert_with(|| is_likely_text(&window));
        let loc = if offset == 0 {
            location.to_string()
        } else {
            format!("{location}@{offset}")
        };
        if text_mode {
            let text = String::from_utf8_lossy(&window);
            hits.extend(scan_text_for_hygiene_leaks(&loc, &text));
        } else {
            scan_binary_slice_for_secrets(&loc, &window, &mut hits);
        }
        if !hits.is_empty() {
            break;
        }

        let carry_start = window.len().saturating_sub(OVERLAP);
        tail_carry.clear();
        tail_carry.extend_from_slice(&window[carry_start..]);
        offset += n as u64;
    }
    Ok(hits)
}

fn is_likely_text(sample: &[u8]) -> bool {
    let probe = &sample[..sample.len().min(8192)];
    if probe.contains(&0) {
        return false;
    }
    // B2-7: if byte 8192 slices a multi-byte UTF-8 char, `error_len().is_none()` means the
    // prefix up to `valid_up_to()` is valid UTF-8 and only the truncated tail is incomplete.
    let valid_utf8 = match std::str::from_utf8(probe) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none(),
    };
    if valid_utf8 {
        let non_ctrl = probe
            .iter()
            .filter(|&&b| b >= 0x20 || matches!(b, b'\n' | b'\r' | b'\t'))
            .count();
        return non_ctrl * 100 >= probe.len() * 85;
    }
    false
}

/// Detect whether a byte slice is a Git LFS pointer file (<= 1 KiB starting with the canonical
/// Git LFS v1 spec header, B3-3 / G3-9).
pub fn is_git_lfs_pointer_bytes(bytes: &[u8]) -> bool {
    const LFS_HEADER: &[u8] = b"version https://git-lfs.github.com/spec/v1";
    bytes.len() <= 1024 && bytes.starts_with(LFS_HEADER)
}

/// Check if a file on disk is an undownloaded Git LFS pointer and return a clear actionable error
/// instead of letting audio/MDAT parsers emit cryptic magic-number errors (B3-3 / G3-9).
pub fn check_not_git_lfs_pointer(path: &std::path::Path) -> Result<(), String> {
    use std::io::Read;
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(());
    };
    if meta.len() > 1024 || meta.len() == 0 {
        return Ok(());
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return Ok(());
    };
    let mut buf = Vec::with_capacity(meta.len() as usize);
    if f.read_to_end(&mut buf).is_ok() && is_git_lfs_pointer_bytes(&buf) {
        return Err(format!(
            "raw file '{}' is a Git LFS pointer (binary object not downloaded): run `git lfs install && git lfs pull`",
            path.display()
        ));
    }
    Ok(())
}

fn scan_binary_slice_for_secrets(location: &str, slice: &[u8], hits: &mut Vec<HygieneFinding>) {
    // Only long unambiguous PEM headers are matched as raw substrings (B3-8: no short 4-byte
    // prefixes like bare `ghp_` that collide randomly in float PCM audio!).
    const PEM_MARKERS: &[&[u8]] = &[
        b"-----BEGIN PRIVATE KEY-----",
        b"-----BEGIN RSA PRIVATE KEY-----",
        b"-----BEGIN OPENSSH PRIVATE KEY-----",
        b"-----BEGIN EC PRIVATE KEY-----",
        b"-----BEGIN DSA PRIVATE KEY-----",
        b"-----BEGIN ENCRYPTED PRIVATE KEY-----",
        b"-----BEGIN PGP PRIVATE KEY BLOCK-----",
    ];
    for &marker in PEM_MARKERS {
        if slice.windows(marker.len()).any(|w| w == marker) {
            hits.push(HygieneFinding {
                rule: "secret_token".to_string(),
                location: location.to_string(),
                excerpt: "<redacted secret signature in binary blob>".to_string(),
            });
            return;
        }
    }
    // Full-grammar token matching in binary blobs (B3-8, B3-10): eliminates 4-byte PCM false
    // positives while catching real GitHub/Anthropic/OpenAI/Slack/Google/GitLab/AWS keys.
    if contains_binary_secret_grammar(slice) {
        hits.push(HygieneFinding {
            rule: "secret_token".to_string(),
            location: location.to_string(),
            excerpt: "<redacted secret token in binary blob>".to_string(),
        });
        return;
    }

    // B2-7 / B3-10: Scan printable ASCII runs (>= 8 bytes) for user paths, emails, and tokens.
    let mut i = 0usize;
    while i < slice.len() {
        if (0x20..=0x7E).contains(&slice[i]) {
            let start = i;
            while i < slice.len() && (0x20..=0x7E).contains(&slice[i]) {
                i += 1;
            }
            if i - start >= 8
                && let Ok(run) = std::str::from_utf8(&slice[start..i])
            {
                let lower = run.to_ascii_lowercase();
                if contains_absolute_user_path(&lower) {
                    hits.push(HygieneFinding {
                        rule: "absolute_user_path".to_string(),
                        location: location.to_string(),
                        excerpt: "<redacted user path in binary blob>".to_string(),
                    });
                    return;
                }
                if looks_like_email(run) {
                    hits.push(HygieneFinding {
                        rule: "email_address".to_string(),
                        location: location.to_string(),
                        excerpt: "<redacted email address in binary blob>".to_string(),
                    });
                    return;
                }
            }
        } else {
            i += 1;
        }
    }

    // B3-10: Extract UTF-16LE printable ASCII runs (e.g. Windows WAV LIST/iXML metadata) at both
    // even and odd byte alignments and check user paths, secret tokens, and emails.
    for align in 0..2 {
        let mut j = align;
        let mut run = String::new();
        while j + 1 < slice.len() {
            let lo = slice[j];
            let hi = slice[j + 1];
            if hi == 0 && (0x20..=0x7E).contains(&lo) {
                run.push(lo as char);
            } else {
                if run.len() >= 8 && check_extracted_run(location, &run, hits) {
                    return;
                }
                run.clear();
            }
            j += 2;
        }
        if run.len() >= 8 && check_extracted_run(location, &run, hits) {
            return;
        }
    }
}

fn check_extracted_run(location: &str, run: &str, hits: &mut Vec<HygieneFinding>) -> bool {
    let lower = run.to_ascii_lowercase();
    if contains_absolute_user_path(&lower) {
        hits.push(HygieneFinding {
            rule: "absolute_user_path".to_string(),
            location: location.to_string(),
            excerpt: "<redacted user path in binary blob>".to_string(),
        });
        return true;
    }
    if contains_secret_token(run, &lower) {
        hits.push(HygieneFinding {
            rule: "secret_token".to_string(),
            location: location.to_string(),
            excerpt: "<redacted secret token in binary blob>".to_string(),
        });
        return true;
    }
    if looks_like_email(run) {
        hits.push(HygieneFinding {
            rule: "email_address".to_string(),
            location: location.to_string(),
            excerpt: "<redacted email address in binary blob>".to_string(),
        });
        return true;
    }
    false
}

fn has_prefix_followed_by<F: Fn(u8) -> bool>(
    slice: &[u8],
    prefix: &[u8],
    min_tail: usize,
    pred: F,
) -> bool {
    let total = prefix.len() + min_tail;
    if slice.len() < total {
        return false;
    }
    slice
        .windows(total)
        .any(|w| &w[..prefix.len()] == prefix && w[prefix.len()..].iter().all(|&b| pred(b)))
}

fn contains_binary_secret_grammar(slice: &[u8]) -> bool {
    let is_alnum = |b: u8| b.is_ascii_alphanumeric();
    let is_token_char = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-');
    let is_aws_char = |b: u8| b.is_ascii_uppercase() || b.is_ascii_digit();

    has_prefix_followed_by(slice, b"AKIA", 16, is_aws_char)
        || has_prefix_followed_by(slice, b"ghp_", 20, is_alnum)
        || has_prefix_followed_by(slice, b"github_pat_", 22, is_token_char)
        || has_prefix_followed_by(slice, b"sk-ant-", 20, is_token_char)
        || has_prefix_followed_by(slice, b"sk-proj-", 20, is_token_char)
        || has_prefix_followed_by(slice, b"sk-or-v1-", 20, is_token_char)
        || has_prefix_followed_by(slice, b"AIza", 20, is_token_char)
        || has_prefix_followed_by(slice, b"glpat-", 20, is_token_char)
        || has_prefix_followed_by(slice, b"xoxb-", 10, is_token_char)
        || has_prefix_followed_by(slice, b"xoxp-", 10, is_token_char)
        || has_prefix_followed_by(slice, b"xoxa-", 10, is_token_char)
        || has_prefix_followed_by(slice, b"xoxr-", 10, is_token_char)
}

fn contains_absolute_user_path(lower: &str) -> bool {
    for pat in [
        "\\\\?\\",
        "/users/",
        "/home/",
        "file:///c:/",
        "file:///users/",
        "file:///home/",
    ] {
        if lower.contains(pat) {
            return true;
        }
    }
    // Match any Windows drive path targeting user/profile folders (e.g. c:\users\, e:/users/, c:\documents and settings\)
    let bytes = lower.as_bytes();
    for i in 0..bytes.len().saturating_sub(3) {
        if bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && matches!(bytes[i + 2], b'\\' | b'/')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let rest = &lower[i + 3..];
            if rest.starts_with("users\\")
                || rest.starts_with("users/")
                || rest.starts_with("documents and settings\\")
                || rest.starts_with("documents and settings/")
            {
                return true;
            }
        }
    }
    false
}

fn contains_secret_token(raw: &str, lower: &str) -> bool {
    for tok in [
        "ghp_",
        "github_pat_",
        "sk-or-v1-",
        "sk-proj-",
        "sk-ant-",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxr-",
        "-----begin private key-----",
        "-----begin rsa private key-----",
        "-----begin openssh private key-----",
        "-----begin ec private key-----",
        "-----begin dsa private key-----",
        "-----begin encrypted private key-----",
        "-----begin pgp private key block-----",
    ] {
        if lower.contains(tok) {
            return true;
        }
    }
    // Case-sensitive AWS Access Key ID: `AKIA` + 16 uppercase alphanumeric chars (avoids "Slovakia")
    let raw_bytes = raw.as_bytes();
    if raw_bytes.windows(20).any(|w| {
        &w[..4] == b"AKIA"
            && w[4..20]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    }) {
        return true;
    }
    // Case-sensitive Google API key: `AIza` + 20+ base64url chars
    if raw_bytes.windows(24).any(|w| {
        &w[..4] == b"AIza"
            && w[4..24]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    }) {
        return true;
    }
    false
}

fn looks_like_email(line: &str) -> bool {
    for token in line.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '<' | '>' | '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | '=' | ':'
            )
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
