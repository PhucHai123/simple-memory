//! The `import tasklog|handoff|proposal|automemory|sessions|catch-up` commands and their
//! summary output.

use clap::ArgMatches;

use crate::cli::CliOut;
use crate::cli::args::{bool_arg, opt_float_arg, opt_int_arg, opt_str_arg, str_arg};
use crate::config::{home_dir_for, load_config_value};
use crate::error::SmError;
use crate::service::capture::capture_sessions_val;
use crate::service::catchup::run_catchup;
use crate::service::doctor::repo_folder_roots_val;
use crate::service::import_::{ImportResult, cfg_on_val, run_automemory_import, run_import};

use super::upkeep::manual_run_lock;

fn print_import_summary(res: &ImportResult, out: &mut CliOut) -> Result<(), SmError> {
    let mode = if res.dry_run { "dry-run" } else { "applied" };
    out.print(&format!(
        "import {} ({mode}): total={}",
        res.kind, res.total
    ))?;
    let join = |m: &indexmap::IndexMap<String, i64>| {
        let s: Vec<String> = m.iter().map(|(k, v)| format!("{k}={v}")).collect();
        if s.is_empty() {
            "none".to_string()
        } else {
            s.join(", ")
        }
    };
    out.print(&format!("by_repo: {}", join(&res.by_repo)))?;
    out.print(&format!("by_tag: {}", join(&res.by_tag)))?;
    for u in &res.unresolved_supersedes {
        out.print(&format!("unresolved superseded_by: {u}"))?;
    }
    for f in &res.failed_rows {
        out.print(&format!("failed_row: {f}"))?;
    }
    out.print(&format!(
        "total={} inserted={} deduped={} superseded={} rejected={} supersede_missing={} failed_rows={}",
        res.total,
        res.inserted,
        res.deduped,
        res.superseded,
        res.rejected,
        res.supersede_missing,
        res.failed_rows.len() + res.skipped.len()
    ))
}

fn automemory(m: &ArgMatches, out: &mut CliOut) -> Result<i32, SmError> {
    let dry_run = bool_arg(m, "dry_run");
    let Some(lock) = manual_run_lock(!dry_run, out)? else {
        return Ok(1);
    };
    let am = run_automemory_import(opt_str_arg(m, "root"), dry_run, None)?;
    drop(lock);
    let mode = if am.dry_run { "dry-run" } else { "applied" };
    out.print(&format!(
        "import automemory ({mode}): files={} added={} updated={} retired={} unchanged={} unreadable={} unmapped={} yaml_errors={}",
        am.files,
        am.added,
        am.updated,
        am.retired,
        am.unchanged,
        am.unreadable.len(),
        am.unmapped.len(),
        am.yaml_errors
    ))?;
    for path in &am.unreadable {
        out.print(&format!("unreadable: {path}"))?;
    }
    for path in &am.unmapped {
        out.print(&format!("unmapped: {path}"))?;
    }
    Ok(0)
}

fn sessions(m: &ArgMatches, out: &mut CliOut) -> Result<i32, SmError> {
    let dry_run = bool_arg(m, "dry_run");
    let Some(lock) = manual_run_lock(!dry_run, out)? else {
        return Ok(1);
    };
    let cfg = load_config_value(None)?;
    // a card sends transcript excerpts to Haiku: only with capture on, as catch-up runs it
    if !dry_run && !cfg_on_val(&cfg, "capture", "enabled")? {
        out.eprint(&format!(
            "sm import sessions: session cards are off: set enabled = true under [capture] in {} \
             to write them (they send transcript excerpts to Haiku); --dry-run shows what they \
             would hold",
            home_dir_for(None)?.join("config.toml").display()
        ))?;
        return Ok(1);
    }
    let res = capture_sessions_val(
        None,
        &cfg,
        dry_run,
        opt_float_arg(m, "since_days"),
        opt_int_arg(m, "limit").map(|i| i.value),
        None,
    )?;
    drop(lock);
    let mode = if dry_run { "dry-run" } else { "applied" };
    let counts: Vec<String> = res.counts.iter().map(|(k, v)| format!("{k}={v}")).collect();
    out.print(&format!("import sessions ({mode}): {}", counts.join(" ")))?;
    for (repo, n) in &res.by_repo {
        out.print(&format!("  repo {repo}: {n}"))?;
    }
    Ok(0)
}

fn catch_up(m: &ArgMatches, out: &mut CliOut) -> Result<i32, SmError> {
    let quiet = bool_arg(m, "quiet");
    if !quiet {
        // a config that does not parse: run_catchup gives its own error (or the lock skip)
        for line in crate::config::unknown_keys(None).unwrap_or_default() {
            out.eprint(&line)?;
        }
        let cfg = load_config_value(None).ok();
        for line in cfg
            .map(|c| repo_folder_roots_val(&c))
            .and_then(Result::ok)
            .unwrap_or_default()
        {
            out.eprint(&line)?;
        }
    }
    let Some(row) = run_catchup(None)? else {
        if !quiet {
            out.eprint("catch-up: another run is in progress; skipped")?;
        }
        return Ok(0);
    };
    if !quiet {
        for (name, part) in &row.parts {
            let counts: Vec<String> = part
                .counts
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            let state = match &part.error {
                None => "ok".to_string(),
                Some(e) => format!("error: {e}"),
            };
            let line = format!("{name}: {state} {}", counts.join(" "));
            out.print(line.trim_end_matches(' '))?;
        }
        let failed: i64 = row
            .parts
            .values()
            .filter_map(|p| p.counts.get("failed_rows"))
            .sum();
        match failed {
            0 => {}
            1 => out.eprint(
                "catch-up: 1 task log or handoff not imported; sm doctor --imports lists it",
            )?,
            n => out.eprint(&format!(
                "catch-up: {n} task logs or handoffs not imported; sm doctor --imports lists them"
            ))?,
        }
    }
    Ok(if row.ok { 0 } else { 1 })
}

pub fn run(kind: &str, m: &ArgMatches, out: &mut CliOut) -> Result<i32, SmError> {
    match kind {
        "automemory" => automemory(m, out),
        "sessions" => sessions(m, out),
        "catch-up" => catch_up(m, out),
        kind => {
            let path = str_arg(m, "path");
            let res = run_import(
                kind,
                path,
                bool_arg(m, "dry_run"),
                bool_arg(m, "apply"),
                None,
            )?;
            for s in &res.skipped {
                out.eprint(&format!("skipped: {s}"))?;
            }
            print_import_summary(&res, out)?;
            Ok(match res.skipped.len() {
                0 => 0,
                1 => {
                    out.eprint("1 file not imported; fix it and run the import again")?;
                    1
                }
                n => {
                    out.eprint(&format!(
                        "{n} files not imported; fix them and run the import again"
                    ))?;
                    1
                }
            })
        }
    }
}
