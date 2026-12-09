use crate::config::db_path_for;
use crate::error::SmError;
use crate::store::connect::connect;
use crate::store::items::supersede_item;

/// `run_supersede(old_id, new_id, home=...)`: the stripped ids.
pub fn run_supersede(
    old_id: &str,
    new_id: &str,
    home: Option<&str>,
) -> Result<(String, String), SmError> {
    let conn = connect(&db_path_for(home)?.to_string_lossy(), None)?;
    supersede_item(&conn, old_id.trim(), new_id.trim())?;
    Ok((old_id.trim().to_string(), new_id.trim().to_string()))
}
