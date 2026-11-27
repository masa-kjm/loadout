//! Private adjacent schema-6 to schema-7 migration routes.

use std::collections::BTreeSet;
use std::fmt;

use serde::de::{Error as _, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::declaration::profile::ProfileDeclaration;
use crate::state::validate_current_state_bytes;

const FROM: u32 = 6;
const TO: u32 = 7;

pub(crate) fn validate_schema_six_profile(source: &str) -> Result<(), String> {
    validate_schema_six_file_shape(source)?;
    let candidate = replace_profile_version(source, FROM, TO)?;
    ProfileDeclaration::parse(&candidate)
        .map(|_| ())
        .map_err(|error| format!("invalid schema-6 profile: {error}"))
}

fn validate_schema_six_file_shape(source: &str) -> Result<(), String> {
    let document: serde_yaml::Value =
        serde_yaml::from_str(source).map_err(|error| error.to_string())?;
    let root = document
        .as_mapping()
        .ok_or("schema-6 profile must be a mapping")?;
    let resources = root
        .get(serde_yaml::Value::String("resources".to_owned()))
        .and_then(serde_yaml::Value::as_mapping)
        .ok_or("schema-6 profile requires resources mapping")?;
    for (id, resource) in resources {
        let mapping = resource
            .as_mapping()
            .ok_or_else(|| format!("resource {id:?} must be a mapping"))?;
        let kind = mapping
            .get(serde_yaml::Value::String("type".to_owned()))
            .and_then(serde_yaml::Value::as_str);
        if kind != Some("file") {
            return Err(format!("schema-6 resource {id:?} must have type: file"));
        }
    }
    Ok(())
}

pub(crate) fn convert_profile(source: &str) -> Result<String, String> {
    validate_schema_six_profile(source)?;
    replace_profile_version(source, FROM, TO)
}

pub(crate) fn project_profile_to_six(source: &str) -> Result<String, String> {
    ProfileDeclaration::parse(source).map_err(|error| error.to_string())?;
    replace_profile_version(source, TO, FROM)
}

fn replace_profile_version(source: &str, from: u32, to: u32) -> Result<String, String> {
    super::schema_4_to_5::replace_root_schema_version(
        source,
        char::from_digit(from, 10).expect("single-digit generation"),
        char::from_digit(to, 10).expect("single-digit generation"),
    )
    .map_err(|error| error.to_string())
}

pub(crate) fn validate_schema_six_state(source: &[u8]) -> Result<(), String> {
    let candidate = state_candidate(source)?;
    validate_current_state_bytes(&candidate)
        .map_err(|error| format!("invalid schema-6 state: {error}"))
}

pub(crate) fn convert_state(source: &[u8]) -> Result<Vec<u8>, String> {
    let candidate = state_candidate(source)?;
    validate_current_state_bytes(&candidate)
        .map_err(|error| format!("invalid schema-6 state: {error}"))?;
    Ok(candidate)
}

fn state_candidate(source: &[u8]) -> Result<Vec<u8>, String> {
    serde_json::from_slice::<NoDuplicateJson>(source).map_err(|error| error.to_string())?;
    let mut value: Value = serde_json::from_slice(source).map_err(|error| error.to_string())?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| "schema-6 state must be an object".to_owned())?;
    if object.get("schema_version").and_then(Value::as_u64) != Some(u64::from(FROM)) {
        return Err("expected schema-6 state".to_owned());
    }
    if !object.contains_key("active_operation") || !object["active_operation"].is_null() {
        return Err("state migration requires no active operation".to_owned());
    }
    if object.contains_key("manual_resolutions") {
        return Err("schema-6 state cannot contain manual_resolutions".to_owned());
    }
    let resources = object
        .get("resources")
        .and_then(Value::as_object)
        .ok_or("schema-6 state requires resources object")?;
    for (id, resource) in resources {
        let kind = resource
            .get("effect")
            .and_then(|effect| effect.get("kind"))
            .and_then(Value::as_str);
        if !matches!(kind, Some("file_link" | "file_copy" | "directory_link")) {
            return Err(format!("schema-6 resource {id:?} must have a file effect"));
        }
    }
    object.insert("schema_version".to_owned(), Value::from(TO));
    object.insert("manual_resolutions".to_owned(), Value::Array(Vec::new()));
    serde_json::to_vec(&value).map_err(|error| error.to_string())
}

/// Checks every JSON object before conversion into a map can discard a duplicate key.
struct NoDuplicateJson;

impl<'de> Deserialize<'de> for NoDuplicateJson {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct Check;

        impl<'de> Visitor<'de> for Check {
            type Value = NoDuplicateJson;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("JSON without duplicate object keys")
            }

            fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut keys = BTreeSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !keys.insert(key.clone()) {
                        return Err(M::Error::custom(format!("duplicate JSON key {key:?}")));
                    }
                    map.next_value::<NoDuplicateJson>()?;
                }
                Ok(NoDuplicateJson)
            }

            fn visit_seq<S>(self, mut sequence: S) -> Result<Self::Value, S::Error>
            where
                S: SeqAccess<'de>,
            {
                while sequence.next_element::<NoDuplicateJson>()?.is_some() {}
                Ok(NoDuplicateJson)
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(NoDuplicateJson)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(NoDuplicateJson)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(NoDuplicateJson)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(NoDuplicateJson)
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(NoDuplicateJson)
            }
            fn visit_string<E>(self, _: String) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(NoDuplicateJson)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(NoDuplicateJson)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(NoDuplicateJson)
            }
        }

        deserializer.deserialize_any(Check)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_rejects_duplicate_keys_before_converting_state() {
        let duplicate = br#"{"schema_version":6,"resources":{},"resources":{"lost":{}},"applied_lifecycle_topology":{"current":[],"historical":[]},"active_operation":null}"#;
        assert!(
            convert_state(duplicate)
                .unwrap_err()
                .contains("duplicate JSON key")
        );
        let nested = br#"{"schema_version":6,"resources":{},"applied_lifecycle_topology":{"current":[],"current":[],"historical":[]},"active_operation":null}"#;
        assert!(
            convert_state(nested)
                .unwrap_err()
                .contains("duplicate JSON key")
        );
    }

    #[test]
    fn schema_six_route_rejects_task_facts_even_if_current_decoders_expand() {
        let profile =
            "schema_version: 6\nid: base\nresources:\n  job: { type: task, properties: {} }\n";
        assert!(convert_profile(profile).unwrap_err().contains("type: file"));
        let state = br#"{"schema_version":6,"resources":{"base/job":{"definition_hash":"sha256:0000000000000000000000000000000000000000000000000000000000000000","effect":{"kind":"task"}}},"applied_lifecycle_topology":{"current":[],"historical":[]},"active_operation":null}"#;
        assert!(convert_state(state).unwrap_err().contains("file effect"));
    }
}
