//! The `amend` command.

use clap::ArgMatches;

use crate::cli::CliOut;
use crate::cli::args::{opt_comma_arg, opt_str_arg, str_arg};
use crate::error::SmError;
use crate::service::amend::run_amend;
use crate::store::items::AmendPatch;

pub fn run(m: &ArgMatches, out: &mut CliOut) -> Result<i32, SmError> {
    let add_refs = opt_comma_arg(m, "add_refs");
    let remove_refs = opt_comma_arg(m, "remove_refs");
    let add_tags = opt_comma_arg(m, "add_tags");
    let remove_tags = opt_comma_arg(m, "remove_tags");
    let patch = AmendPatch {
        repo: opt_str_arg(m, "repo"),
        kind: opt_str_arg(m, "kind"),
        tag: opt_str_arg(m, "tag"),
        evidence: opt_str_arg(m, "evidence"),
        title: opt_str_arg(m, "title"),
        body: opt_str_arg(m, "body"),
        add_refs: add_refs.as_deref(),
        remove_refs: remove_refs.as_deref(),
        add_tags: add_tags.as_deref(),
        remove_tags: remove_tags.as_deref(),
        as_of: opt_str_arg(m, "as_of"),
        ..Default::default()
    };
    let (new_id, _) = run_amend(str_arg(m, "id"), &patch, None)?;
    out.print(&new_id)?;
    Ok(0)
}
