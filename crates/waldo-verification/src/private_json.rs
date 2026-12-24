use std::path::PathBuf;

use serde::Serialize;

/// Write owner-only JSON without changing the containing directory's permissions.
pub(crate) fn write(
    path: PathBuf,
    value: &impl Serialize,
) -> Result<(), Box<dyn std::error::Error>> {
    Ok(waldo_verification::publish_private_json(&path, value)?)
}
