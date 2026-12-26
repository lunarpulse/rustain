//! What a contribution is made of and how big it may be (Story 28.3, AD-2801, ADR-28-3-02).
//!
//! No room entry is built here. This is the pure part: the closed set of product kinds, the
//! size limits, and the one way a patch is read for the paths it touches. The producing host
//! derives `touches` from the artifact it holds, never from words a model wrote (the trust
//! boundary of the story); a host that fetches the body derives them again and compares.
//!
//! A patch is read as a unified diff, the way `git diff` writes it. Hunk bodies are skipped by
//! their declared line counts, so a removed line that happens to read `--- x` is no header.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The most bytes one product holds, inclusive: 16,777,216 is accepted, one more is not.
pub const MAX_PRODUCT_BYTES: u64 = 16 * 1024 * 1024;
/// The most bytes one `body` frame carries.
pub const MAX_CHUNK_BYTES: usize = 1024 * 1024;
/// The most paths a patch may name.
pub const MAX_TOUCHED_PATHS: usize = 256;

/// What a contribution is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Product {
    Patch,
    Report,
    Note,
    Position,
}

/// Why a product or a patch is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum ProductError {
    #[error("the product is above {MAX_PRODUCT_BYTES} bytes")]
    TooLarge,
    #[error("a path of the patch leaves the repository or is not plain text")]
    UnsafePath,
    #[error("the patch names more than {MAX_TOUCHED_PATHS} paths")]
    TooManyPaths,
}

/// Whether a product of `len` bytes may be posted.
///
/// # Errors
///
/// `len` is above [`MAX_PRODUCT_BYTES`].
pub fn check_size(len: u64) -> Result<(), ProductError> {
    if len > MAX_PRODUCT_BYTES {
        Err(ProductError::TooLarge)
    } else {
        Ok(())
    }
}

/// The repository-relative paths `patch` touches: normalised, without `..`, sorted, unique.
/// Bytes that are no unified diff name none.
///
/// # Errors
///
/// A path is absolute, climbs out with `..`, is empty or is not UTF-8, or the patch names more
/// than [`MAX_TOUCHED_PATHS`] paths.
pub fn touched_paths(patch: &[u8]) -> Result<Vec<String>, ProductError> {
    let mut found: BTreeSet<String> = BTreeSet::new();
    let mut add = |raw: &[u8], strip: Option<&[u8]>| -> Result<(), ProductError> {
        let Some(path) = header_path(raw, strip)? else {
            return Ok(());
        };
        found.insert(path);
        if found.len() > MAX_TOUCHED_PATHS {
            return Err(ProductError::TooManyPaths);
        }
        Ok(())
    };
    // Lines left of the current hunk: old side, new side.
    let mut hunk: Option<(u64, u64)> = None;
    for line in patch.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some((old, new)) = hunk {
            if old > 0 || new > 0 {
                hunk = Some(match line.first() {
                    Some(b'-') => (old.saturating_sub(1), new),
                    Some(b'+') => (old, new.saturating_sub(1)),
                    Some(b'\\') => (old, new),
                    _ => (old.saturating_sub(1), new.saturating_sub(1)),
                });
                continue;
            }
            hunk = None;
        }
        if let Some(rest) = line.strip_prefix(b"@@ ") {
            hunk = hunk_counts(rest);
        } else if let Some(rest) = line.strip_prefix(b"--- ") {
            add(rest, Some(b"a/"))?;
        } else if let Some(rest) = line.strip_prefix(b"+++ ") {
            add(rest, Some(b"b/"))?;
        } else if let Some(rest) = line
            .strip_prefix(b"rename from ")
            .or_else(|| line.strip_prefix(b"rename to "))
            .or_else(|| line.strip_prefix(b"copy from "))
            .or_else(|| line.strip_prefix(b"copy to "))
        {
            add(rest, None)?;
        } else if let Some(rest) = line.strip_prefix(b"diff --git ")
            && let Some(same) = same_git_path(rest)
        {
            // Binary and mode-only changes have no `---` and `+++` lines.
            add(same, None)?;
        }
    }
    Ok(found.into_iter().collect())
}

/// The old and new line counts of a hunk header (`-a,b +c,d @@`); a missing count is one.
fn hunk_counts(rest: &[u8]) -> Option<(u64, u64)> {
    let text = std::str::from_utf8(rest).ok()?;
    let mut parts = text.split(' ');
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    let count = |range: &str| match range.split_once(',') {
        Some((_, count)) => count.parse::<u64>().ok(),
        None => Some(1),
    };
    Some((count(old)?, count(new)?))
}

/// For `a/X b/X`, the path `X`; `None` when the two sides differ (a rename names both on its
/// own lines) or the line is not in that form.
fn same_git_path(rest: &[u8]) -> Option<&[u8]> {
    let rest = rest.strip_prefix(b"a/")?;
    let marker = b" b/";
    (0..rest.len().saturating_sub(marker.len() - 1))
        .filter(|&at| rest[at..].starts_with(marker))
        .find(|&at| rest[..at] == rest[at + marker.len()..])
        .map(|at| &rest[..at])
}

/// The normalised path of a header field, or `None` for `/dev/null`.
fn header_path(raw: &[u8], strip: Option<&[u8]>) -> Result<Option<String>, ProductError> {
    let raw = if raw.first() == Some(&b'"') {
        unquote(raw)?
    } else {
        // A timestamp follows a tab in plain `diff -u`.
        let end = raw
            .iter()
            .position(|&byte| byte == b'\t')
            .unwrap_or(raw.len());
        raw[..end].to_vec()
    };
    if raw == b"/dev/null" {
        return Ok(None);
    }
    let raw = match strip {
        Some(prefix) => raw.strip_prefix(prefix).unwrap_or(&raw[..]),
        None => &raw[..],
    };
    let text = std::str::from_utf8(raw).map_err(|_| ProductError::UnsafePath)?;
    normalise(text).map(Some)
}

/// A C-quoted path (`"a/with\ttab"`), as git writes a path with unusual bytes.
fn unquote(raw: &[u8]) -> Result<Vec<u8>, ProductError> {
    let inner = raw
        .strip_prefix(b"\"")
        .and_then(|rest| {
            rest.iter()
                .rposition(|&byte| byte == b'"')
                .map(|at| &rest[..at])
        })
        .ok_or(ProductError::UnsafePath)?;
    let mut out = Vec::with_capacity(inner.len());
    let mut bytes = inner.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        match bytes.next().ok_or(ProductError::UnsafePath)? {
            b'\\' => out.push(b'\\'),
            b'"' => out.push(b'"'),
            b't' => out.push(b'\t'),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            digit @ b'0'..=b'3' => {
                let mut value = u32::from(digit - b'0');
                for _ in 0..2 {
                    let next = bytes.next().ok_or(ProductError::UnsafePath)?;
                    if !(b'0'..=b'7').contains(&next) {
                        return Err(ProductError::UnsafePath);
                    }
                    value = value * 8 + u32::from(next - b'0');
                }
                out.push(u8::try_from(value).map_err(|_| ProductError::UnsafePath)?);
            }
            _ => return Err(ProductError::UnsafePath),
        }
    }
    Ok(out)
}

/// `.` and empty components dropped; a `..`, an absolute path, a NUL or nothing is refused.
fn normalise(text: &str) -> Result<String, ProductError> {
    if text.starts_with('/') || text.contains('\0') {
        return Err(ProductError::UnsafePath);
    }
    let mut parts = Vec::new();
    for part in text.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(ProductError::UnsafePath),
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Err(ProductError::UnsafePath);
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
#[path = "product_tests.rs"]
mod tests;
