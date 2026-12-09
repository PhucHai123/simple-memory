//! Native `std::path::PathBuf` helpers for path normalization and tilde expansion.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use crate::core::text::STAND_IN_BASE;
use crate::error::SmError;

/// Collapse redundant `/` and `.` segments while preserving leading `/` (or `//`) and `..`.
pub fn normalize_path(raw: &str) -> PathBuf {
    let (root, rest) = if raw.starts_with("//") && !raw.starts_with("///") {
        ("//", &raw[2..])
    } else if raw.starts_with('/') {
        ("/", raw.trim_start_matches('/'))
    } else {
        ("", raw)
    };
    let mut out = root.to_string();
    let mut first = true;
    for part in rest.split('/').filter(|p| !p.is_empty() && *p != ".") {
        if !first {
            out.push('/');
        }
        first = false;
        out.push_str(part);
    }
    if out.is_empty() {
        out.push('.');
    }
    PathBuf::from(out)
}

/// Current user's home directory (`$HOME` when non-empty, else `getpwuid(getuid())`).
pub fn home_dir() -> Result<PathBuf, SmError> {
    if let Some(h) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(normalize_path(&h.to_string_lossy()));
    }
    // SAFETY: getuid and getpwuid are standard POSIX calls; pw_dir is copied immediately.
    let dir = unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() || (*pw).pw_dir.is_null() {
            None
        } else {
            let bytes = CStr::from_ptr((*pw).pw_dir).to_bytes();
            (!bytes.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(bytes)))
        }
    };
    dir.ok_or_else(|| SmError::runtime("Could not determine home directory."))
}

fn user_home(user: &str) -> Result<PathBuf, SmError> {
    let c_user =
        CString::new(user).map_err(|_| SmError::runtime("Could not determine home directory."))?;
    // SAFETY: getpwnam takes a NUL-terminated user name; pw_dir is copied immediately.
    let dir = unsafe {
        let pw = libc::getpwnam(c_user.as_ptr());
        if pw.is_null() || (*pw).pw_dir.is_null() {
            None
        } else {
            let bytes = CStr::from_ptr((*pw).pw_dir).to_bytes();
            (!bytes.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(bytes)))
        }
    };
    dir.ok_or_else(|| SmError::runtime("Could not determine home directory."))
}

/// Expand leading `~` or `~user` in a path string and normalize separators.
pub fn expand_tilde(raw: &str) -> Result<PathBuf, SmError> {
    let norm = normalize_path(raw);
    let s = norm.to_string_lossy();
    if !s.starts_with('~') {
        return Ok(norm);
    }
    let (head, tail) = match s.split_once('/') {
        Some((h, t)) => (h, Some(t)),
        None => (s.as_ref(), None),
    };
    let base = if head == "~" {
        home_dir()?
    } else {
        user_home(&head[1..])?
    };
    Ok(match tail {
        Some(t) => normalize_path(&format!("{}/{t}", base.to_string_lossy())),
        None => normalize_path(&base.to_string_lossy()),
    })
}

/// Last component name of a path as `&str`, or `""` for root / empty.
pub fn file_name_str(path: &Path) -> &str {
    path.file_name().and_then(OsStr::to_str).unwrap_or("")
}

/// Convert a path string (possibly holding plane-16 byte stand-ins) into an OS `PathBuf`.
pub fn fs_path(s: &str) -> PathBuf {
    let mut bytes = Vec::with_capacity(s.len());
    let mut buf = [0u8; 4];
    for c in s.chars() {
        let cp = c as u32;
        if (STAND_IN_BASE + 0x80..=STAND_IN_BASE + 0xFF).contains(&cp) {
            bytes.push((cp - STAND_IN_BASE) as u8);
        } else {
            bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
    }
    PathBuf::from(OsString::from_vec(bytes))
}

/// Recursively create directory `path`, returning an OS error naming the failing path if `path`
/// or an ancestor is a regular file.
pub fn ensure_dir(path: &Path) -> Result<(), SmError> {
    if path.as_os_str().is_empty() || path == Path::new(".") || path.is_dir() {
        return Ok(());
    }
    if let Err(e) = std::fs::create_dir_all(path) {
        return Err(SmError::from_io(&e, Some(path)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_and_expand_tilde() {
        assert_eq!(normalize_path("/tmp//x/"), PathBuf::from("/tmp/x"));
        assert_eq!(normalize_path(""), PathBuf::from("."));
        assert_eq!(normalize_path("//x/./y"), PathBuf::from("//x/y"));
        assert!(expand_tilde("~nosuchuser_sm_test_xyz/a").is_err());
        assert!(expand_tilde("~").unwrap().is_absolute());
    }
}
