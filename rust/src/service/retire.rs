use crate::config::db_path_for;
use crate::error::SmError;
use crate::store::connect::connect;
use crate::store::items::{bind_text, retire_item_with_reason};

/// `run_retire(item_id, reason, home=...)`: the stripped id and normalized reason.
pub fn run_retire(
    item_id: &str,
    reason: &str,
    home: Option<&str>,
) -> Result<(String, String), SmError> {
    bind_text(item_id.trim())?;
    let conn = connect(&db_path_for(home)?.to_string_lossy(), None)?;
    retire_item_with_reason(&conn, item_id, reason)
}
