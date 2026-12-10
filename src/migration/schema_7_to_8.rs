//! Private adjacent schema-7 to schema-8 migration routes.

use std::path::Path;

use serde_json::Value;

use crate::declaration::profile::{ProfileDeclaration, ProfileGeneration};
use crate::state::task_document::TaskStateDocument;

pub(super) fn convert_profile(source: &str) -> Result<String, String> {
    ProfileDeclaration::parse_schema_seven(source).map_err(|error| error.to_string())?;
    let candidate = super::schema_4_to_5::replace_root_schema_version(source, '7', '8')
        .map_err(|error| error.to_string())?;
    ProfileDeclaration::parse_generation(&candidate, ProfileGeneration::DirectoryCopyCandidate)
        .map_err(|error| error.to_string())?;
    Ok(candidate)
}

fn closed_state(source: &[u8]) -> Result<Value, String> {
    crate::strict_json::reject_duplicate_keys(source).map_err(|error| error.to_string())?;
    let state: Value = serde_json::from_slice(source).map_err(|error| error.to_string())?;
    if state.get("active_operation") != Some(&Value::Null) {
        return Err("state migration requires no active operation".to_owned());
    }
    Ok(state)
}

pub(super) fn validate_state(
    generation: u32,
    source: &[u8],
    state_directory: &Path,
) -> Result<(), String> {
    closed_state(source)?;
    let decoded = match generation {
        7 => TaskStateDocument::decode_schema_seven(source, state_directory),
        8 => TaskStateDocument::decode_directory_copy(source, state_directory),
        _ => return Err(format!("unsupported state generation {generation}")),
    };
    decoded.map(|_| ()).map_err(|error| error.to_string())
}

pub(super) fn convert_state(source: &[u8], state_directory: &Path) -> Result<Vec<u8>, String> {
    let mut candidate = closed_state(source)?;
    TaskStateDocument::decode_schema_seven(source, state_directory)
        .map_err(|error| error.to_string())?;
    candidate["schema_version"] = Value::from(8);
    let bytes = serde_json::to_vec(&candidate).map_err(|error| error.to_string())?;
    TaskStateDocument::decode_directory_copy(&bytes, state_directory)
        .map_err(|error| error.to_string())?;
    Ok(bytes)
}
