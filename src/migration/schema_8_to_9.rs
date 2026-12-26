//! Private adjacent schema-8 to schema-9 migration routes.

use std::path::Path;

use serde_json::Value;

use crate::declaration::profile::{ProfileDeclaration, ProfileGeneration};
use crate::state::task_document::TaskStateDocument;

pub(super) fn convert_profile(source: &str) -> Result<String, String> {
    ProfileDeclaration::parse_generation(source, ProfileGeneration::SchemaEight)
        .map_err(|error| error.to_string())?;
    let candidate = super::schema_4_to_5::replace_root_schema_version(source, 8, 9)
        .map_err(|error| error.to_string())?;
    ProfileDeclaration::parse_schema_nine(&candidate).map_err(|error| error.to_string())?;
    Ok(candidate)
}

pub(super) fn validate_state(source: &[u8], state_directory: &Path) -> Result<(), String> {
    super::schema_7_to_8::closed_state(source)?;
    TaskStateDocument::decode_schema_nine(source, state_directory)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

pub(super) fn convert_state(source: &[u8], state_directory: &Path) -> Result<Vec<u8>, String> {
    let mut candidate = super::schema_7_to_8::closed_state(source)?;
    TaskStateDocument::decode_directory_copy(source, state_directory)
        .map_err(|error| error.to_string())?;
    candidate["schema_version"] = Value::from(9);
    let bytes = serde_json::to_vec(&candidate).map_err(|error| error.to_string())?;
    TaskStateDocument::decode_schema_nine(&bytes, state_directory)
        .map_err(|error| error.to_string())?;
    Ok(bytes)
}
