//! Native `std::path::PathBuf` helpers for path normalization and tilde expansion.

use std::collections::HashMap;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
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

/// File stem (name minus final `.suffix`, keeping leading dots like `.a` or `..md` intact).
pub fn path_stem(path: &Path) -> &str {
    let name = file_name_str(path);
    match name.rfind('.') {
        Some(i) if !name[..i].trim_start_matches('.').is_empty() => &name[..i],
        _ => name,
    }
}

/// File mtime in seconds (including nanoseconds), following symlinks.
pub fn path_mtime(path: &Path) -> Result<f64, SmError> {
    let md = std::fs::metadata(path).map_err(|e| SmError::from_io(&e, Some(path)))?;
    Ok(md.mtime() as f64 + md.mtime_nsec() as f64 * 1e-9)
}

/// Sort paths by `/` segments (lexicographic component order).
pub fn sorted_pathbufs(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort_by(|a, b| {
        a.to_string_lossy()
            .split('/')
            .cmp(b.to_string_lossy().split('/'))
    });
    paths
}

/// Read a file strictly as UTF-8, normalizing `\r\n` and `\r` to `\n`.
pub fn read_text_strict(path: &Path) -> Result<String, SmError> {
    let bytes = std::fs::read(path).map_err(|e| SmError::from_io(&e, Some(path)))?;
    let text = std::str::from_utf8(&bytes).map_err(|e| SmError::unicode_decode(&bytes, e))?;
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// Read a file as lossy UTF-8 (invalid bytes -> U+FFFD), normalizing `\r\n` and `\r` to `\n`.
pub fn read_text_replace(path: &Path) -> Result<String, SmError> {
    let bytes = std::fs::read(path).map_err(|e| SmError::from_io(&e, Some(path)))?;
    Ok(String::from_utf8_lossy(&bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n"))
}

/// Resolve symlinks along `path` without requiring the final component to exist (posix realpath,
/// strict=False). Preserves case on case-insensitive filesystems and stops on symlink loops.
pub fn resolve_path(path: &Path) -> Result<PathBuf, SmError> {
    let raw = path.to_string_lossy();
    if raw.contains('\0') {
        return Err(SmError::value("lstat: embedded null character in path"));
    }
    let abs = if raw.starts_with('/') {
        raw.into_owned()
    } else {
        let cwd = std::env::current_dir().map_err(|e| SmError::from_io(&e, None))?;
        format!("{}/{raw}", cwd.to_string_lossy())
    };
    let mut seen: HashMap<String, Option<String>> = HashMap::new();
    let resolved = resolve_loop("", &abs, &mut seen)?;
    Ok(normalize_path(&resolved))
}

fn resolve_loop(
    base: &str,
    rest: &str,
    seen: &mut HashMap<String, Option<String>>,
) -> Result<String, SmError> {
    let mut path = base.to_string();
    let mut parts: Vec<String> = rest.split('/').map(String::from).collect();
    parts.reverse();
    while let Some(name) = parts.pop() {
        if name.is_empty() || name == "." {
            continue;
        }
        if name == ".." {
            if let Some(i) = path.rfind('/') {
                path.truncate(i);
            } else {
                path.clear();
            }
            continue;
        }
        let next = format!("{path}/{name}");
        let os = fs_path(&next);
        let is_link = std::fs::symlink_metadata(&os)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if !is_link {
            path = next;
            continue;
        }
        if let Some(cached) = seen.get(&next) {
            match cached {
                Some(target) => {
                    path = target.clone();
                    continue;
                }
                None => {
                    // Symlink loop: keep link path unexpanded.
                    path = next;
                    continue;
                }
            }
        }
        let target = match std::fs::read_link(&os) {
            Ok(t) => t.to_string_lossy().into_owned(),
            Err(_) => {
                path = next;
                continue;
            }
        };
        seen.insert(next.clone(), None);
        let resolved = if target.starts_with('/') {
            resolve_loop("", &target, seen)?
        } else {
            resolve_loop(&path, &target, seen)?
        };
        seen.insert(next, Some(resolved.clone()));
        path = if resolved == "/" {
            String::new()
        } else {
            resolved
        };
    }
    Ok(if path.is_empty() { "/".into() } else { path })
}

fn wildcard_match(pat: &str, text: &str) -> bool {
    let (p, t) = (pat.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0, 0);
    let (mut star_p, mut star_t) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// Match relative slash-separated glob segments (supporting `*` and `?`) below `root`.
pub fn glob_pattern(root: &Path, pattern: &str) -> Result<Vec<PathBuf>, SmError> {
    let segs: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let mut current = vec![root.to_path_buf()];
    for (idx, seg) in segs.iter().enumerate() {
        let is_last = idx + 1 == segs.len();
        let has_wild = seg.contains('*') || seg.contains('?');
        let mut next = Vec::new();
        for dir in current {
            if !dir.is_dir() {
                continue;
            }
            if !has_wild {
                let candidate = dir.join(seg);
                let ok = if is_last {
                    std::fs::symlink_metadata(&candidate).is_ok()
                } else {
                    candidate.is_dir()
                };
                if ok {
                    next.push(candidate);
                }
            } else {
                let rd = match std::fs::read_dir(&dir) {
                    Ok(rd) => rd,
                    Err(_) => continue,
                };
                for entry in rd.flatten() {
                    let name = entry.file_name();
                    let name_s = name.to_string_lossy();
                    if wildcard_match(seg, &name_s) {
                        let p = dir.join(&name);
                        if is_last || p.is_dir() {
                            next.push(p);
                        }
                    }
                }
            }
        }
        current = next;
    }
    Ok(current)
}

/// Recursively find entries under `root` whose filename ends with `suffix` (does not follow
/// directory symlinks, matching Python `Path.rglob`).
pub fn rglob_suffix(root: &Path, suffix: &str) -> Result<Vec<PathBuf>, SmError> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        for entry in rd.flatten() {
            let name = entry.file_name();
            let p = dir.join(&name);
            if name.to_string_lossy().ends_with(suffix) {
                out.push(p.clone());
            }
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                stack.push(p);
            }
        }
    }
    Ok(out)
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
