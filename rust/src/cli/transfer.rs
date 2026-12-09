//! The `export` and `import jsonl` commands.

use clap::ArgMatches;

use crate::cli::CliOut;
use crate::cli::args::{bool_arg, str_arg};
use crate::error::SmError;
use crate::py::io::Out;
use crate::service::transfer::{run_export, run_import_jsonl};

pub fn run_export_cmd(m: &ArgMatches, _out: &mut CliOut) -> Result<i32, SmError> {
    let mut py_out = Out::new();
    run_export(
        &mut py_out,
        str_arg(m, "repo"),
        bool_arg(m, "all_repos"),
        bool_arg(m, "include_history"),
        None,
        None,
    )?;
    Ok(py_out.finish(0))
}

pub fn run_import(m: &ArgMatches, out: &mut CliOut) -> Result<i32, SmError> {
    let j = run_import_jsonl(str_arg(m, "path"), bool_arg(m, "dry_run"), None)?;
    let r = &j.res;
    let mode = if j.dry_run { "dry-run" } else { "applied" };
    out.print(&format!(
        "import jsonl ({mode}): rows={} added={} unchanged={} conflicts={} links_restored={} links_missing={} status_differs={} redacted={}",
        j.rows,
        r.added,
        r.unchanged,
        r.conflicts.len(),
        r.links_restored,
        r.links_missing.len(),
        r.status_differs.len(),
        r.redacted.len()
    ))?;
    for id in &r.conflicts {
        out.print(&format!("conflict: {id}"))?;
    }
    for d in &r.status_differs {
        out.print(&format!(
            "status_differs: {} store={} file={}",
            d.id, d.store, d.file
        ))?;
        if let Some(rep) = d.replacement.as_deref().filter(|s| !s.is_empty()) {
            out.print(&format!("  run: sm supersede {} {rep}", d.id))?;
        }
    }
    for id in &r.redacted {
        out.print(&format!("redacted: {id}"))?;
    }
    for link in &r.links_missing {
        out.print(&format!("link_missing: {link}"))?;
    }
    Ok(0)
}
