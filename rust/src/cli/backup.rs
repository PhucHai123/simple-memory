//! The `backup` command.

use clap::ArgMatches;

use crate::cli::CliOut;
use crate::cli::args::opt_int_arg;
use crate::config::{db_path_for, load_config_value};
use crate::error::{Base, SmError};
use crate::service::backup::run_backup;
use crate::service::import_::{cfg2_val, int_of_val};

pub fn run(m: &ArgMatches, out: &mut CliOut) -> Result<i32, SmError> {
    let keep = match opt_int_arg(m, "keep") {
        None => int_of_val(cfg2_val(&load_config_value(None)?, "backup", "keep")?)?.to_string(),
        Some(k) => k.text.clone(),
    };
    let res = match run_backup(&keep, None) {
        // run_backup's one RuntimeError: the copy failed quick_check, whose cell list is SQLite's.
        Err(e) if e.is(Base::Runtime) => {
            let db = db_path_for(None)?.display().to_string();
            out.eprint(&format!(
                "error: the backup copy of {db} does not pass quick_check, so it was not kept"
            ))?;
            out.eprint(&format!("{db} looks damaged; run sm doctor"))?;
            return Ok(1);
        }
        res => res?,
    };
    out.print(&format!(
        "backup: {} quick_check={} items={}",
        res.path, res.quick_check, res.items
    ))?;
    for path in &res.deleted {
        out.print(&format!("deleted: {path}"))?;
    }
    Ok(0)
}
