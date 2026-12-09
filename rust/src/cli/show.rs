//! The `show` command and its text and JSON output.

use clap::ArgMatches;

use crate::cli::CliOut;
use crate::cli::args::{str_arg, str_list_arg};
use crate::core::item::Item;
use crate::core::json::dumps_spaced;
use crate::core::tags::retired_label;
use crate::error::SmError;
use crate::service::mcp::item_json;
use crate::service::query::title_in_body;
use crate::service::show::run_show_many;
use crate::service::usage::log_usage;

/// The fields, then the body. A line goes when it says nothing: an empty field, the status of
/// an active item, a title the body starts with.
pub fn print_item(it: &Item, out: &mut CliOut) -> Result<(), SmError> {
    let status = if it.status == "active" {
        ""
    } else {
        &it.status
    };
    for (k, v) in [
        ("id", it.id.as_str()),
        ("repo", &it.repo),
        ("kind", &it.kind),
        ("title", if title_in_body(it) { "" } else { &it.title }),
        ("tag", &it.tag),
        ("evidence", &it.evidence),
        ("as_of", &it.as_of),
        ("source", &it.source),
        ("refs", &it.refs),
        ("tags", &it.tags),
        ("status", status),
    ] {
        if !v.is_empty() {
            out.print(&format!("{k}: {v}"))?;
        }
    }
    match it.superseded_by.as_deref() {
        Some(s) if !s.is_empty() => out.print(&format!("superseded_by: {s}"))?,
        _ if it.status == "superseded" => {
            out.print(&format!("retired: {}", retired_label(&it.tags)))?
        }
        _ => {}
    }
    out.print(&format!("\n{}", it.body))
}

pub fn run(m: &ArgMatches, out: &mut CliOut) -> Result<i32, SmError> {
    let (found, missing) = run_show_many(&str_list_arg(m, "ids"), None)?;
    if str_arg(m, "format") == "json" {
        let arr = serde_json::Value::Array(found.iter().map(item_json).collect());
        out.print(&dumps_spaced(&arr))?;
    } else {
        for (n, it) in found.iter().enumerate() {
            if n > 0 {
                out.print("")?;
            }
            print_item(it, out)?;
        }
    }
    for id in &missing {
        out.eprint(&format!("error: {}", SmError::not_found(id).msg))?;
    }
    let ids: Vec<String> = found.iter().map(|it| it.id.clone()).collect();
    log_usage("show", &ids, None, &[], None)?;
    Ok(if missing.is_empty() { 0 } else { 1 })
}
