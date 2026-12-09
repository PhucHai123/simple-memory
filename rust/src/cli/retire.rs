//! The `retire` command.

use clap::ArgMatches;

use crate::cli::CliOut;
use crate::cli::args::str_arg;
use crate::error::SmError;
use crate::service::retire::run_retire;

pub fn run(m: &ArgMatches, out: &mut CliOut) -> Result<i32, SmError> {
    let (id, reason) = run_retire(str_arg(m, "id"), str_arg(m, "reason"), None)?;
    out.print(&format!("{id} (retired: {reason})"))?;
    Ok(0)
}
