//! The `supersede` command.

use clap::ArgMatches;

use crate::cli::CliOut;
use crate::cli::args::str_arg;
use crate::error::SmError;
use crate::service::supersede::run_supersede;

pub fn run(m: &ArgMatches, out: &mut CliOut) -> Result<i32, SmError> {
    let (old_id, new_id) = run_supersede(str_arg(m, "old_id"), str_arg(m, "new_id"), None)?;
    out.print(&format!("{old_id} -> {new_id}"))?;
    Ok(0)
}
