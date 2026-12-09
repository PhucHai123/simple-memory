//! The `doctor` command.

use clap::ArgMatches;
use serde_json::Value;

use crate::cli::CliOut;
use crate::cli::args::bool_arg;
use crate::error::SmError;
use crate::service::doctor::{repo_folder_roots, run_doctor};

fn json_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn json_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

pub fn run(m: &ArgMatches, out: &mut CliOut) -> Result<i32, SmError> {
    let (backfill, dry_run, imports) = (
        bool_arg(m, "backfill_refs"),
        bool_arg(m, "dry_run"),
        bool_arg(m, "imports"),
    );
    let doc = run_doctor(bool_arg(m, "rebuild_fts"), backfill, dry_run, imports, None)?;
    for line in crate::config::unknown_keys(None)? {
        out.eprint(&line)?;
    }
    if imports {
        for line in repo_folder_roots(&crate::config::load_config(None)?)? {
            out.eprint(&line)?;
        }
    }
    let c = &doc.check;
    out.print(&format!(
        "integrity={} rebuilt_fts={} total={} active={} superseded={}",
        c.integrity,
        if c.rebuilt_fts { "True" } else { "False" },
        c.total,
        c.active,
        c.superseded
    ))?;
    if backfill {
        let mode = if dry_run { "dry-run" } else { "applied" };
        let r = |k: &str| doc.refs.get(k).copied().unwrap_or(0);
        out.print(&format!(
            "backfill_refs ({mode}): empty_before={} changed={} empty_after={}",
            r("refs_empty_before"),
            r("refs_changed"),
            r("refs_empty_after")
        ))?;
    }
    if let Some((lag, am, row)) = &doc.lag {
        out.print(&format!(
            "imports: tasklog_files={} handoff_files={} not_stored={} unreadable={} stored_tasks_without_file={}",
            lag.tasklog_files,
            lag.handoff_files,
            lag.not_stored.len(),
            lag.unreadable.len(),
            lag.stored_tasks_without_file.len()
        ))?;
        for path in &lag.not_stored {
            out.print(&format!("not_stored: {path}"))?;
        }
        for line in &lag.unreadable {
            out.print(&format!("unreadable: {line}"))?;
        }
        for source in &lag.stored_tasks_without_file {
            out.print(&format!("stored_without_file: {source}"))?;
        }
        match am {
            None => out.print("automemory: off ([automemory] enabled = false)")?,
            Some(am) => {
                out.print(&format!(
                    "automemory: files={} not_stored={} stored_without_file={} unmapped={} unreadable={}",
                    am.automemory_files,
                    am.automemory_not_stored.len(),
                    am.automemory_stored_without_file.len(),
                    am.automemory_unmapped.len(),
                    am.automemory_unreadable.len()
                ))?;
                for path in &am.automemory_not_stored {
                    out.print(&format!("not_stored: {path}"))?;
                }
                for source in &am.automemory_stored_without_file {
                    out.print(&format!("stored_without_file: {source}"))?;
                }
                for path in &am.automemory_unmapped {
                    out.print(&format!("unmapped: {path}"))?;
                }
                for path in &am.automemory_unreadable {
                    out.print(&format!("unreadable: {path}"))?;
                }
            }
        }
        let row_json = match row.as_ref() {
            Some(r) => Some(super::py_to_json(r)?).filter(json_truthy),
            None => None,
        };
        let shown = match &row_json {
            Some(r) => super::json_compact_spaced(r),
            None => "none".into(),
        };
        out.print(&format!("last_catchup: {shown}"))?;
        if let Some(Value::Object(map)) = &row_json
            && let Some(parts) = map.get("parts")
        {
            let Value::Object(items) = parts else {
                let kind = match parts {
                    Value::Null => "NoneType",
                    Value::Bool(_) => "bool",
                    Value::Number(n) if n.is_i64() || n.is_u64() => "int",
                    Value::Number(_) => "float",
                    Value::String(_) => "str",
                    Value::Array(_) => "list",
                    Value::Object(_) => "dict",
                };
                return Err(SmError::from_python(
                    "AttributeError",
                    format!("'{kind}' object has no attribute 'items'"),
                ));
            };
            for (name, part) in items {
                if let Value::Object(p) = part
                    && let Some(e) = p.get("error").filter(|e| json_truthy(e))
                {
                    out.print(&format!("catchup_error: {name}: {}", json_text(e)))?;
                }
            }
        }
    }
    Ok(if doc.check.integrity == "ok" { 0 } else { 1 })
}
