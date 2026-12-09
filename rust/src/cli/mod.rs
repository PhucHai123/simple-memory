//! The `sm` entry point: parse, dispatch, and the error paths.
//! The parser tree is in `args`; each command family's handler is in its own file.

pub mod amend;
pub mod args;
pub mod backup;
pub mod doctor;
pub mod hook;
pub mod import;
pub mod list;
pub mod mcp;
pub mod put;
pub mod query;
pub mod related;
pub mod retire;
pub mod setup;
pub mod show;
pub mod stats;
pub mod supersede;
pub mod transfer;
pub mod update;
pub mod upkeep;

use std::ffi::OsString;
use std::io;

use serde::Serialize;

use crate::error::{Base, SmError};
use crate::py::argparse::{Exit, Namespace};
use crate::py::io::{self as py_io, Out};
use crate::py::value::PyValue;

/// Leading `n` Unicode scalar values of `s`.
pub(crate) fn take_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// Single-line JSON formatter with Python's `", "` and `": "` separators, keeping Unicode unescaped.
struct SpacedFormatter;

impl serde_json::ser::Formatter for SpacedFormatter {
    fn begin_array_value<W>(&mut self, writer: &mut W, first: bool) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W>(&mut self, writer: &mut W, first: bool) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W>(&mut self, writer: &mut W) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        writer.write_all(b": ")
    }
}

/// Serialize a `serde_json::Value` onto one line with `", "` / `": "` separators and UTF-8 text.
pub(crate) fn json_compact_spaced(v: &serde_json::Value) -> String {
    let mut buf = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, SpacedFormatter);
    v.serialize(&mut ser)
        .expect("serializing serde_json::Value into Vec cannot fail");
    String::from_utf8(buf).expect("serde_json always writes UTF-8")
}

/// Edge conversion from `PyValue` (Stream B boundary) to `serde_json::Value`.
pub(crate) fn py_to_json(v: &PyValue) -> Result<serde_json::Value, SmError> {
    use serde_json::{Map, Number, Value as J};
    Ok(match v {
        PyValue::None => J::Null,
        PyValue::Bool(b) => J::Bool(*b),
        PyValue::Int(s) => {
            if let Ok(i) = s.parse::<i64>() {
                J::Number(i.into())
            } else if let Ok(u) = s.parse::<u64>() {
                J::Number(u.into())
            } else {
                return Err(SmError::value(format!("integer out of JSON range: {s}")));
            }
        }
        PyValue::Float(f) => Number::from_f64(*f)
            .map(J::Number)
            .ok_or_else(|| SmError::value(format!("non-finite float in JSON: {f}")))?,
        PyValue::Str(s) => J::String(s.clone()),
        PyValue::List(xs) | PyValue::Tuple(xs) => {
            let mut out = Vec::with_capacity(xs.len());
            for x in xs {
                out.push(py_to_json(x)?);
            }
            J::Array(out)
        }
        PyValue::Dict(pairs) => {
            let mut map = Map::with_capacity(pairs.len());
            for (k, val) in pairs {
                let key = match k {
                    PyValue::Str(s) => s.clone(),
                    other => other.py_str(),
                };
                map.insert(key, py_to_json(val)?);
            }
            J::Object(map)
        }
        other => J::String(other.py_str()),
    })
}

/// Edge conversion from `serde_json::Value` to `PyValue` (Stream B boundary).
pub(crate) fn json_to_py(v: &serde_json::Value) -> PyValue {
    use serde_json::Value as J;
    match v {
        J::Null => PyValue::None,
        J::Bool(b) => PyValue::Bool(*b),
        J::Number(n) => {
            if let Some(i) = n.as_i64() {
                PyValue::int(i)
            } else if let Some(u) = n.as_u64() {
                PyValue::Int(u.to_string())
            } else {
                PyValue::Float(n.as_f64().expect("serde_json number is i64, u64 or f64"))
            }
        }
        J::String(s) => PyValue::Str(s.clone()),
        J::Array(xs) => PyValue::List(xs.iter().map(json_to_py).collect()),
        J::Object(m) => PyValue::Dict(
            m.iter()
                .map(|(k, val)| (PyValue::Str(k.clone()), json_to_py(val)))
                .collect(),
        ),
    }
}

/// The process entry: `argv` holds the program name first, as `std::env::args_os()` gives it.
/// Returns the exit status, after the exit-time flush of stdout and stderr.
pub fn main(argv: Vec<OsString>) -> i32 {
    let args: Vec<String> = argv.iter().skip(1).map(|a| py_io::decode_argv(a)).collect();
    let mut out = Out::new();
    let code = run(&args, &mut out);
    out.finish(code)
}

/// `main(argv)` without the exit-time flush: parse, run the handler, map its error.
pub fn run(args: &[String], out: &mut Out) -> i32 {
    let ns = match args::parse_args(args, out) {
        Ok(ns) => ns,
        Err(Exit(code)) => return code,
    };
    match dispatch(&ns, out) {
        Ok(code) => code,
        Err(e) => report_error(&e, out),
    }
}

/// The caught bases print `error: <one line>`, and after a damaged store how to restore its
/// newest backup; else the uncaught path: the traceback header, then `<Class>: <msg>` as the last
/// stderr line. Both exit 1.
fn report_error(e: &SmError, out: &mut Out) -> i32 {
    if caught(e) {
        let _ = out.eprint(&format!("error: {}", one_line(&e.msg)));
        if crate::service::doctor::is_damaged(e) {
            let steps = crate::service::doctor::restore_steps(None)
                .unwrap_or_else(|e2| vec![format!("error: {}", one_line(&e2.msg))]);
            for line in steps {
                let _ = out.eprint(&line);
            }
        }
        return 1;
    }
    let name = qualified_name(&e.class);
    let last = if e.msg.is_empty() {
        name.to_string()
    } else {
        format!("{name}: {}", e.msg)
    };
    let _ = out.ewrite(&format!("Traceback (most recent call last):\n{last}\n"));
    1
}

/// The handler for the parsed command.
fn dispatch(ns: &Namespace, out: &mut Out) -> Result<i32, SmError> {
    match ns.get_str("command") {
        "put" => put::run(ns, out),
        "query" => query::run(ns, out),
        "show" => show::run(ns, out),
        "related" => related::run(ns, out),
        "supersede" => supersede::run(ns, out),
        "retire" => retire::run(ns, out),
        "amend" => amend::run(ns, out),
        "list" => list::run(ns, out),
        "import" if ns.get_str("source_kind") == "jsonl" => transfer::run(ns, out),
        "import" => import::run(ns, out),
        "export" => transfer::run(ns, out),
        "backup" => backup::run(ns, out),
        "upkeep" => upkeep::run(ns, out),
        "hook" => hook::run(ns, out),
        "stats" => stats::run(ns, out),
        "mcp" => mcp::run(ns, out),
        "init" | "config" | "hooks" => setup::run(ns, out),
        "doctor" => doctor::run(ns, out),
        "update" => update::run(ns, out),
        _ => Ok(0),
    }
}

/// The caught bases: ValueError, KeyError, FileNotFoundError, TypeError, sqlite3.Error, OSError.
fn caught(e: &SmError) -> bool {
    matches!(
        e.base,
        Base::Value | Base::Key | Base::Type | Base::Os | Base::Sqlite
    )
}

/// Collapse whitespace runs onto one line.
fn one_line(msg: &str) -> String {
    msg.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The name the traceback's last line gives: `module.Class` outside builtins
/// (`traceback.format_exception_only`).
fn qualified_name(class: &str) -> &str {
    match class {
        "TimeoutExpired" => "subprocess.TimeoutExpired",
        "CalledProcessError" => "subprocess.CalledProcessError",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(base: Base, class: &str, msg: &str) -> SmError {
        SmError {
            base,
            class: class.to_string().into(),
            msg: msg.into(),
        }
    }

    fn stderr_of(e: &SmError) -> (i32, String) {
        let mut out = Out::capture();
        let code = report_error(e, &mut out);
        out.finish(code);
        (code, out.captured().1)
    }

    #[test]
    fn caught_bases_print_one_error_line() {
        for base in [Base::Value, Base::Key, Base::Type, Base::Os, Base::Sqlite] {
            assert_eq!(
                stderr_of(&err(base, "X", "a\n b\r\tc ")),
                (1, "error: a b c\n".to_string())
            );
        }
    }

    #[test]
    fn uncaught_bases_print_traceback_and_class() {
        for base in [Base::Runtime, Base::Index, Base::Other] {
            let (code, text) = stderr_of(&err(base, "RuntimeError", "boom"));
            assert_eq!(
                (code, text.as_str()),
                (
                    1,
                    "Traceback (most recent call last):\nRuntimeError: boom\n"
                )
            );
        }
        let (_, text) = stderr_of(&err(Base::Other, "TimeoutExpired", "late"));
        assert_eq!(text.lines().last(), Some("subprocess.TimeoutExpired: late"));
        let (_, text) = stderr_of(&err(Base::Index, "IndexError", ""));
        assert_eq!(text.lines().last(), Some("IndexError"));
    }

    #[test]
    fn related_dispatches_and_fails_before_it_opens_a_home() {
        // `--limit 0` raises in run_related before connect, so no test reads ~/.simple-memory
        let mut out = Out::capture();
        let code = run(
            &["related".into(), "--limit".into(), "0".into(), "a".into()],
            &mut out,
        );
        out.finish(code);
        assert_eq!(code, 1);
        assert_eq!(
            out.captured().1.lines().last(),
            Some("error: --limit must be at least 1")
        );
    }

    #[test]
    fn import_jsonl_goes_to_transfer_and_other_imports_to_import() {
        let last = |argv: &[&str]| {
            let mut out = Out::capture();
            let code = run(
                &argv.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                &mut out,
            );
            out.finish(code);
            out.captured()
                .1
                .lines()
                .last()
                .unwrap_or_default()
                .to_string()
        };
        // Each ported line fails before the handler opens a home, so no test reads ~/.simple-memory.
        assert_eq!(
            last(&["import", "jsonl", "no-such-file.jsonl"]),
            "error: [Errno 2] No such file or directory: 'no-such-file.jsonl'"
        );
        assert_eq!(
            last(&["export", "--repo", "r", "--all"]),
            "sm export: error: argument --all: not allowed with argument --repo"
        );
        // `import tasklog` reads config.toml (never memory.db) before the path check.
        assert_eq!(
            last(&["import", "tasklog", "/nonexistent/p"]),
            "error: Tasklog path not found: /nonexistent/p"
        );
        assert_eq!(
            last(&["hooks", "print", "agy"]),
            "merge into ~/.gemini/config/hooks.json"
        );
        assert_eq!(
            last(&["put", "--tag", "decided", " "]),
            "error: Item body cannot be empty"
        );
    }

    #[test]
    fn parse_error_exits_2_before_any_handler() {
        let mut out = Out::capture();
        let code = run(
            &[
                "put".into(),
                "a".into(),
                "--tag".into(),
                "decided".into(),
                "b".into(),
            ],
            &mut out,
        );
        out.finish(code);
        assert_eq!(code, 2);
        assert_eq!(
            out.captured().1.lines().last(),
            Some("sm put: error: unrecognized arguments: b; see sm put --help")
        );
    }
}
