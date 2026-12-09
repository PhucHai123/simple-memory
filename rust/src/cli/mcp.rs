//! The `mcp` command.

use crate::cli::CliOut;
use crate::error::SmError;
use crate::service::mcp::serve;

pub fn run(out: &mut CliOut) -> Result<i32, SmError> {
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    serve(&mut lock, out, None)
}
