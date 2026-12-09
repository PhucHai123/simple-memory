//! usage.log: one JSON row per `sm show`, `sm query` and
//! `sm related` call, so `sm stats` can tell which recalled items agents open.
//!
//! Row: {"ts": UTC ISO seconds, "cmd", "ids": in the order shown, "repo": the query scope or null,
//! "flags": {}}, written with `ensure_ascii=False`. No query text: hook.log holds the hook's queries.

use std::io::Write;
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::config::home_dir_for;
use crate::core::json::dumps_spaced;
use crate::core::path::{file_name_str, read_text_replace};
use crate::core::text::{check_utf8, splitlines};
use crate::error::SmError;
use crate::py::value::PyValue;

pub const USAGE_LOG: &str = "usage.log";
pub const LOG_MAX_BYTES: u64 = 5_000_000;
pub const LOG_KEEP_ROWS: usize = 5_000;

fn py_to_json(v: &PyValue) -> Result<Value, SmError> {
    Ok(match v {
        PyValue::None => Value::Null,
        PyValue::Bool(b) => Value::Bool(*b),
        PyValue::Int(s) => {
            if let Ok(i) = s.parse::<i64>() {
                json!(i)
            } else if let Ok(u) = s.parse::<u64>() {
                json!(u)
            } else {
                Value::String(s.clone())
            }
        }
        PyValue::Float(x) => serde_json::Number::from_f64(*x).map_or(Value::Null, Value::Number),
        PyValue::Str(s) => Value::String(s.clone()),
        PyValue::List(items) | PyValue::Tuple(items) | PyValue::Set(items) => Value::Array(
            items
                .iter()
                .map(py_to_json)
                .collect::<Result<Vec<_>, _>>()?,
        ),
        PyValue::Dict(pairs) => {
            let mut m = Map::new();
            for (k, val) in pairs {
                m.insert(k.try_py_str()?, py_to_json(val)?);
            }
            Value::Object(m)
        }
        other => Value::String(other.try_py_str()?),
    })
}

/// The row `log_usage_json` appends, without its newline.
pub fn usage_row_json(
    cmd: &str,
    ids: &[String],
    repo: Option<&str>,
    flags: Option<&Value>,
) -> String {
    let ts = crate::clock::now_utc()
        .format("%Y-%m-%dT%H:%M:%S%:z")
        .to_string();
    let flags_val = match flags {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(f) => f.clone(),
    };
    let row = json!({
        "ts": ts,
        "cmd": cmd,
        "ids": ids,
        "repo": repo,
        "flags": flags_val,
    });
    dumps_spaced(&row)
}

/// Append one row (native `serde_json::Value` flags). An OSError is dropped, because a usage row
/// must never fail the command; a UnicodeEncodeError (a stand-in byte) propagates after opening.
pub fn log_usage_json(
    cmd: &str,
    ids: &[String],
    repo: Option<&str>,
    flags: Option<&Value>,
    home: Option<&str>,
) -> Result<(), SmError> {
    let line = usage_row_json(cmd, ids, repo, flags) + "\n";
    let log = home_dir_for(home)?.join(USAGE_LOG);
    let mut fh = match std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&log)
    {
        Ok(f) => f,
        Err(_) => return Ok(()),
    };
    check_utf8(&line)?;
    if fh.write_all(line.as_bytes()).is_err() {
        return Ok(());
    }
    drop(fh);
    match std::fs::metadata(&log) {
        Ok(m) if m.len() > LOG_MAX_BYTES => match keep_newest_rows(&log, LOG_KEEP_ROWS) {
            Err(e) if !e.is(crate::error::Base::Os) => Err(e),
            _ => Ok(()),
        },
        _ => Ok(()),
    }
}

/// Stream C boundary wrapper accepting `Option<&PyValue>` for `flags`.
pub fn log_usage(
    cmd: &str,
    ids: &[String],
    repo: Option<&str>,
    flags: Option<&PyValue>,
    home: Option<&str>,
) -> Result<(), SmError> {
    let flags_json = flags.map(py_to_json).transpose()?;
    log_usage_json(cmd, ids, repo, flags_json.as_ref(), home)
}

/// Rewrite the log with its newest `keep` rows (Python's `[-keep:]`, so 0 keeps them all) through
/// a 0600 temp file `<name>.XXXXXXXX.tmp` beside it and a rename, so a reader never sees it half
/// written.
pub fn keep_newest_rows(log: &Path, keep: usize) -> Result<(), SmError> {
    let text = read_text_replace(log)?;
    let rows = splitlines(&text, true);
    let start = if keep == 0 {
        0
    } else {
        rows.len().saturating_sub(keep)
    };
    let body = rows[start..].concat();
    let dir = log.parent().unwrap_or(Path::new("."));
    let tmp = tempfile::Builder::new()
        .prefix(&format!("{}.", file_name_str(log)))
        .suffix(".tmp")
        .rand_bytes(8)
        .tempfile_in(dir)
        .map_err(|e| SmError::from_io(&e, Some(dir)))?;
    tmp.as_file()
        .write_all(body.as_bytes())
        .map_err(|e| SmError::from_io(&e, Some(tmp.path())))?;
    tmp.persist(log)
        .map_err(|e| SmError::from_io(&e.error, Some(log)))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_home() -> tempfile::TempDir {
        tempfile::tempdir().expect("a temp dir")
    }

    fn read(home: &tempfile::TempDir) -> String {
        std::fs::read_to_string(home.path().join(USAGE_LOG)).expect("usage.log")
    }

    #[test]
    fn appends_one_unicode_row_per_call() {
        let h = tmp_home();
        let home = h.path().to_str().expect("utf-8 temp path");
        let flags = json!({"limit": 5});
        log_usage_json(
            "show",
            &["m_1".into(), "m_2".into()],
            Some("r"),
            Some(&flags),
            Some(home),
        )
        .unwrap();
        log_usage_json("query", &["ë".into()], None, None, Some(home)).unwrap();
        let text = read(&h);
        let rows: Vec<&str> = text.lines().collect();
        assert_eq!(rows.len(), 2);
        assert!(
            rows[0].ends_with(
                r#", "cmd": "show", "ids": ["m_1", "m_2"], "repo": "r", "flags": {"limit": 5}}"#
            ),
            "{}",
            rows[0]
        );
        assert!(
            rows[1].ends_with(r#", "cmd": "query", "ids": ["ë"], "repo": null, "flags": {}}"#),
            "{}",
            rows[1]
        );
        assert!(
            rows[0].starts_with(r#"{"ts": ""#) && rows[0][8..33].ends_with("+00:00"),
            "{}",
            rows[0]
        );
    }

    #[test]
    fn os_error_is_dropped_but_encode_error_is_not() {
        let h = tmp_home();
        let missing = h.path().join("nope/deeper");
        assert!(log_usage_json("show", &[], None, None, missing.to_str()).is_ok());
        let home = h.path().to_str().expect("utf-8 temp path");
        let err =
            log_usage_json("show", &["a\u{10FDFF}".into()], None, None, Some(home)).unwrap_err();
        // Python probe, same calls: positions 61 and 67-68 of the row text.
        assert_eq!(
            err.python_text(),
            "UnicodeEncodeError: 'utf-8' codec can't encode character '\\udcff' in position 61: surrogates not allowed"
        );
        let run = log_usage_json(
            "show",
            &["x".into(), "ab\u{10FD80}\u{10FD81}c".into()],
            None,
            None,
            Some(home),
        )
        .unwrap_err();
        assert_eq!(
            run.msg,
            "'utf-8' codec can't encode characters in position 67-68: surrogates not allowed"
        );
        // The log was opened, so it exists, empty.
        assert_eq!(read(&h), "");
    }

    #[test]
    fn keep_newest_rows_keeps_the_tail_and_zero_keeps_all() {
        let h = tmp_home();
        let log = h.path().join(USAGE_LOG);
        let mut bytes = "a\nb\r\nc\rd\u{2028}e\n".as_bytes().to_vec();
        bytes.push(0xff);
        std::fs::write(&log, bytes).unwrap();
        keep_newest_rows(&log, 3).unwrap();
        assert_eq!(read(&h), "d\u{2028}e\n\u{FFFD}");
        keep_newest_rows(&log, 0).unwrap();
        assert_eq!(read(&h), "d\u{2028}e\n\u{FFFD}");
        let names: Vec<_> = std::fs::read_dir(h.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "no temp file left: {names:?}");
    }
}
