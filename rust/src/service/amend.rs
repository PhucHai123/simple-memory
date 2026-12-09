use crate::config::db_path_for;
use crate::error::SmError;
use crate::store::connect::connect;
use crate::store::items::{AmendPatch, amend_item, bind_text};

/// `run_amend(item_id, patch, home=...)`: `(new_id, body_changed)`.
pub fn run_amend(
    item_id: &str,
    patch: &AmendPatch<'_>,
    home: Option<&str>,
) -> Result<(String, bool), SmError> {
    if patch.is_empty() {
        return Err(SmError::value("amend needs at least one field to change"));
    }
    bind_text(item_id.trim())?;
    let conn = connect(&db_path_for(home)?.to_string_lossy(), None)?;
    amend_item(&conn, item_id, patch)
}
