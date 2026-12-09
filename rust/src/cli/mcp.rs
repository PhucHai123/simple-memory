//! The `mcp` command.

use crate::cli::CliOut;
use crate::error::SmError;
use crate::py::io::Out;
use crate::service::mcp::serve;

pub fn run(_out: &mut CliOut) -> Result<i32, SmError> {
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    let mut py_out = Out::new();
    let code = serve(&mut lock, &mut py_out, None)?;
    Ok(py_out.finish(code))
}
