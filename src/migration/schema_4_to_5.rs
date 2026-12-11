use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Range;

use saphyr_parser::{Event, Parser};
use serde::Deserialize;
use serde_json::Value as JsonValue;
use serde_yaml::{Mapping as YamlMapping, Value as YamlValue};

use crate::declaration::profile::{
    FileKind, FileOperation, FileResourceDeclaration, ValueOrReference, parse_kind, parse_operation,
};
use crate::domain::ids::{ProfileId, ResourceId};

const LEGACY_SCHEMA_VERSION: u64 = 4;
const TARGET_SCHEMA_VERSION: u64 = 5;

pub(super) fn validate_schema_four_profile(source: &str) -> Result<(), MigrationError> {
    profile_facts_continuous(source).map(|_| ())
}
/// Validates schema-4 declarations for the continuous route without widening the old CLI.
pub(super) fn profile_facts_continuous(
    source: &str,
) -> Result<(ProfileId, Vec<ProfileId>), MigrationError> {
    let document: YamlValue = serde_yaml::from_str(source).map_err(MigrationError::Profile)?;
    let mapping = document
        .as_mapping()
        .ok_or(MigrationError::InvalidLegacyProfile)?;
    require_yaml_keys(
        mapping,
        &[
            "schema_version",
            "id",
            "parameters",
            "includes",
            "resources",
        ],
    )?;
    let version = mapping
        .get(YamlValue::String("schema_version".to_owned()))
        .and_then(YamlValue::as_u64)
        .ok_or(MigrationError::InvalidLegacyProfile)?;
    if version != LEGACY_SCHEMA_VERSION {
        return Err(MigrationError::UnsupportedSchemaVersion {
            document: "profile",
            actual: version,
        });
    }
    if let Some(includes) = mapping.get(YamlValue::String("includes".to_owned())) {
        for include in includes
            .as_sequence()
            .ok_or(MigrationError::InvalidLegacyProfile)?
        {
            require_yaml_keys(
                include
                    .as_mapping()
                    .ok_or(MigrationError::InvalidLegacyProfile)?,
                &["id", "as", "with"],
            )?;
        }
    }
    let resources = mapping
        .get(YamlValue::String("resources".to_owned()))
        .and_then(YamlValue::as_mapping)
        .ok_or(MigrationError::InvalidLegacyProfile)?;
    for resource in resources.values() {
        let resource = resource
            .as_mapping()
            .ok_or(MigrationError::InvalidLegacyProfile)?;
        require_yaml_keys(resource, &["type", "properties"])?;
        let path = resource
            .get(YamlValue::String("properties".to_owned()))
            .and_then(YamlValue::as_mapping)
            .and_then(|properties| properties.get(YamlValue::String("source".to_owned())))
            .and_then(YamlValue::as_mapping)
            .and_then(|source| source.get(YamlValue::String("path".to_owned())))
            .ok_or(MigrationError::InvalidLegacyProfile)?;
        if !matches!(path, YamlValue::String(_)) {
            return Err(MigrationError::InvalidLegacyProfile);
        }
    }
    let candidate = replace_root_schema_version(source, '4', '5')?;
    let (id, includes) = super::schema_5_to_6::profile::profile_facts(&candidate)
        .map_err(|_| MigrationError::InvalidLegacyProfile)?;
    if let Some(parameters) = mapping.get(YamlValue::String("parameters".to_owned())) {
        for parameter in parameters
            .as_mapping()
            .ok_or(MigrationError::InvalidLegacyProfile)?
            .keys()
        {
            ProfileId::parse(
                parameter
                    .as_str()
                    .ok_or(MigrationError::InvalidLegacyProfile)?
                    .to_owned(),
            )
            .map_err(|_| MigrationError::InvalidLegacyProfile)?;
        }
    }
    for (resource_id, resource) in resources {
        ResourceId::parse(
            resource_id
                .as_str()
                .ok_or(MigrationError::InvalidLegacyProfile)?
                .to_owned(),
        )
        .map_err(|_| MigrationError::InvalidLegacyProfile)?;
        let resource: FileResourceDeclaration =
            serde_yaml::from_value(resource.clone()).map_err(MigrationError::Profile)?;
        let properties = resource.properties();
        let kind = match properties.kind() {
            ValueOrReference::Value(value) => value.as_string().and_then(parse_kind),
            ValueOrReference::Reference(_) => None,
        };
        let operation = match properties.operation() {
            ValueOrReference::Value(value) => value.as_string().and_then(parse_operation),
            ValueOrReference::Reference(_) => None,
        };
        if matches!(properties.kind(), ValueOrReference::Value(_)) && kind.is_none()
            || matches!(properties.operation(), ValueOrReference::Value(_)) && operation.is_none()
            || kind == Some(FileKind::Directory) && operation == Some(FileOperation::Copy)
        {
            return Err(MigrationError::InvalidLegacyProfile);
        }
    }
    Ok((id, includes))
}

/// Converts a schema-4 document for a fully validated continuous inventory.
pub(super) fn convert_profile_continuous(source: &str) -> Result<String, MigrationError> {
    profile_facts_continuous(source)?;
    replace_root_schema_version(source, '4', '5')
}

/// Converts a complete inactive schema-4 state document after preserving its facts byte-for-byte.
pub(super) fn convert_state(source: &[u8]) -> Result<Vec<u8>, MigrationError> {
    let legacy: LegacyStateDocument =
        serde_json::from_slice(source).map_err(MigrationError::State)?;
    if legacy.schema_version != LEGACY_SCHEMA_VERSION {
        return Err(MigrationError::UnsupportedSchemaVersion {
            document: "state",
            actual: legacy.schema_version,
        });
    }
    if legacy.active_operation.is_some() {
        return Err(MigrationError::ActiveOperationPresent);
    }

    let candidate = serde_json::to_vec(&serde_json::json!({
        "schema_version": TARGET_SCHEMA_VERSION,
        "resources": legacy.resources,
        "applied_lifecycle_topology": {
            "current": [],
            "historical": [],
        },
        "active_operation": null,
    }))
    .map_err(MigrationError::State)?;
    super::schema_5_to_6::state::validate_schema_five_state(&candidate)
        .map_err(|error| MigrationError::InvalidConvertedState(error.to_string()))?;
    Ok(candidate)
}

/// Validates a schema-4 state through its strict legacy DTO and current-schema candidate.
pub(super) fn validate_schema_four_state(source: &[u8]) -> Result<(), MigrationError> {
    convert_state(source).map(|_| ())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyStateDocument {
    schema_version: u64,
    resources: BTreeMap<String, LegacyKnownResource>,
    active_operation: Option<JsonValue>,
}

/// The schema-3 state surface that migration can preserve without interpretation.
///
/// These DTOs are deliberately strict even though conversion retains their values verbatim:
/// accepting an unknown nested field would make a later schema-4 publication silently carry
/// an unreviewed legacy fact across the schema boundary.
#[derive(Debug, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct LegacyKnownResource {
    definition_hash: String,
    effect: LegacyKnownEffect,
}

#[derive(Debug, Deserialize, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum LegacyKnownEffect {
    FileLink {
        source_path: String,
        target_path: String,
        link_target: String,
    },
    FileCopy {
        source_path: String,
        target_path: String,
        content_fingerprint: String,
    },
    DirectoryLink {
        source_path: String,
        target_path: String,
        link_target: String,
    },
}

fn require_yaml_keys(mapping: &YamlMapping, allowed: &[&str]) -> Result<(), MigrationError> {
    let allowed = allowed.iter().copied().collect::<BTreeSet<_>>();
    if mapping
        .keys()
        .any(|key| key.as_str().is_none_or(|key| !allowed.contains(key)))
    {
        return Err(MigrationError::InvalidLegacyProfile);
    }
    Ok(())
}

pub(super) fn replace_root_schema_version(
    source: &str,
    from: char,
    to: char,
) -> Result<String, MigrationError> {
    let edit_error = || MigrationError::InvalidSchemaVersionEdit;
    let from = u64::from(from.to_digit(10).ok_or_else(edit_error)?);
    let to = u64::from(to.to_digit(10).ok_or_else(edit_error)?);
    let mut expected: YamlValue = serde_yaml::from_str(source).map_err(MigrationError::Profile)?;
    if expected.get("schema_version").and_then(YamlValue::as_u64) != Some(from) {
        return Err(edit_error());
    }
    expected["schema_version"] = YamlValue::from(to);
    let matches_expected = |candidate: &str| {
        serde_yaml::from_str::<YamlValue>(candidate).is_ok_and(|parsed| parsed == expected)
    };
    if let Some(candidate) = replace_scalar_version(source, from, to)
        && matches_expected(&candidate)
    {
        return Ok(candidate);
    }

    // The scalar location follows aliases to their anchors, so locate the root alias token itself.
    // serde_yaml retains the root mapping's source order.
    let field_index = expected
        .as_mapping()
        .and_then(|mapping| {
            mapping
                .keys()
                .position(|key| key.as_str() == Some("schema_version"))
        })
        .ok_or_else(edit_error)?;
    let range = root_alias_range(source, field_index).ok_or_else(edit_error)?;
    let mut candidate = source.to_owned();
    candidate.replace_range(range, &to.to_string());
    matches_expected(&candidate)
        .then_some(candidate)
        .ok_or_else(edit_error)
}

fn replace_scalar_version(source: &str, from: u64, to: u64) -> Option<String> {
    let input = source.strip_prefix('\u{feff}').unwrap_or(source);
    let start = serde_yaml::from_str::<RootVersionLocation>(input)
        .err()?
        .location()?
        .index()
        + (source.len() - input.len());
    let (digits, replacement) = version_digits(source.get(start..)?, from, to)?;
    let mut candidate = source.to_owned();
    candidate.replace_range(start + digits.start..start + digits.end, &replacement);
    Some(candidate)
}

#[derive(Deserialize)]
struct RootVersionLocation {
    #[serde(rename = "schema_version", deserialize_with = "locate_version")]
    _schema_version: (),
}

fn locate_version<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    struct Version;

    impl serde::de::Visitor<'_> for Version {
        type Value = ();

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an integer schema version")
        }

        fn visit_u64<E: serde::de::Error>(self, _version: u64) -> Result<(), E> {
            Err(E::custom("locate the root schema version"))
        }
    }

    deserializer.deserialize_u64(Version)
}

fn version_digits(value: &str, from: u64, to: u64) -> Option<(Range<usize>, String)> {
    let mut number = value;
    // Scalar marks can include YAML node properties before the integer.
    while number.starts_with('&') || number.starts_with('!') {
        let end = number.find(char::is_whitespace)?;
        number = number[end..].trim_start();
    }
    if number.starts_with('\'') || number.starts_with('"') {
        number = &number[1..];
    }
    number = number.strip_prefix('+').unwrap_or(number);
    let (digits, radix) = if let Some(digits) = number.strip_prefix("0x") {
        (digits, 16)
    } else if let Some(digits) = number.strip_prefix("0o") {
        (digits, 8)
    } else if let Some(digits) = number.strip_prefix("0b") {
        (digits, 2)
    } else {
        (number, 10)
    };
    let width = digits
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric())
        .count();
    if u64::from_str_radix(&digits[..width], radix).ok() != Some(from) {
        return None;
    }
    let new_digits = match radix {
        2 => format!("{to:0width$b}"),
        8 => format!("{to:0width$o}"),
        16 => format!("{to:0width$x}"),
        _ => format!("{to:0width$}"),
    };
    let start = value.len() - digits.len();
    Some((start..start + width, new_digits))
}

fn root_alias_range(source: &str, field_index: usize) -> Option<Range<usize>> {
    let input = source.strip_prefix('\u{feff}').unwrap_or(source);
    let prefix_len = source.len() - input.len();
    let mut depth = 0;
    let mut root_node = 0;
    let value_node = field_index * 2 + 1;
    for parsed in Parser::new_from_str(input) {
        let (event, span) = parsed.ok()?;
        match event {
            Event::Alias(_) if depth == 1 && root_node == value_node => {
                let mut indices = input.char_indices().chain([(input.len(), '\0')]);
                let (start, '*') = indices.nth(span.start.index())? else {
                    return None;
                };
                let (end, _) = indices.nth(span.len().checked_sub(1)?)?;
                return Some(prefix_len + start..prefix_len + end);
            }
            Event::Alias(_) | Event::Scalar(..) if depth == 1 => root_node += 1,
            Event::MappingStart(..) | Event::SequenceStart(..) => {
                if depth == 1 {
                    root_node += 1;
                }
                depth += 1;
            }
            Event::MappingEnd | Event::SequenceEnd => depth -= 1,
            Event::DocumentEnd => break,
            _ => {}
        }
    }
    None
}

/// A migration-only failure that leaves original documents authoritative.
#[derive(Debug)]
pub(crate) enum MigrationError {
    Profile(serde_yaml::Error),
    State(serde_json::Error),
    UnsupportedSchemaVersion { document: &'static str, actual: u64 },
    InvalidLegacyProfile,
    InvalidSchemaVersionEdit,
    ActiveOperationPresent,
    InvalidConvertedState(String),
}

impl fmt::Display for MigrationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Profile(error) => {
                write!(formatter, "invalid profile migration document: {error}")
            }
            Self::State(error) => write!(formatter, "invalid state migration document: {error}"),
            Self::UnsupportedSchemaVersion { document, actual } => write!(
                formatter,
                "unsupported {document} schema_version {actual}; expected {LEGACY_SCHEMA_VERSION}"
            ),
            Self::InvalidLegacyProfile => {
                formatter.write_str("profile is not a complete schema-4 declaration")
            }
            Self::InvalidSchemaVersionEdit => {
                formatter.write_str("could not replace only the root profile schema_version")
            }
            Self::ActiveOperationPresent => {
                formatter.write_str("state migration requires no active operation")
            }
            Self::InvalidConvertedState(error) => write!(
                formatter,
                "schema-4 state is not losslessly convertible: {error}"
            ),
        }
    }
}

impl std::error::Error for MigrationError {}

#[cfg(test)]
mod tests {
    use super::*;
    const PROFILE: &str = "schema_version: 4\nid: base\nresources:\n  git-config:\n    type: file\n    properties:\n      kind: file\n      source: { store: dotfiles, path: git/config }\n      target: /home/example/.gitconfig\n      operation: link\n";
    #[cfg(unix)]
    const STATE: &str = r#"{"schema_version":4,"resources":{"base/git-config":{"definition_hash":"sha256:1250e6bf4abdb529664c1444709aeae2ce814e8b97c3984e32d46d9c971b3a5e","effect":{"kind":"file_link","source_path":"/home/example/dotfiles/git/config","target_path":"/home/example/.gitconfig","link_target":"/home/example/dotfiles/git/config"}}},"active_operation":null}"#;
    #[cfg(windows)]
    const STATE: &str = r#"{"schema_version":4,"resources":{"base/git-config":{"definition_hash":"sha256:553a59aab51ec70ffcec1e6c4dd3ebb4059bb3a257cd2cc3ccd5ef5908849348","effect":{"kind":"file_link","source_path":"C:\\loadout\\dotfiles\\git\\config","target_path":"C:\\loadout\\.gitconfig","link_target":"C:\\loadout\\dotfiles\\git\\config"}}},"active_operation":null}"#;

    #[test]
    fn profile_conversion_only_admits_complete_schema_four_documents() {
        let converted = convert_profile_continuous(PROFILE).unwrap();
        assert!(converted.contains("schema_version: 5"));
        assert_eq!(
            converted,
            PROFILE.replacen("schema_version: 4", "schema_version: 5", 1)
        );
        assert!(super::super::schema_5_to_6::profile::profile_facts(&converted).is_ok());
        assert!(
            convert_profile_continuous(&PROFILE.replace("schema_version: 4", "schema_version: 2"))
                .is_err()
        );
        assert!(
            convert_profile_continuous(&PROFILE.replace("id: base", "stages: {}\nid: base"))
                .is_err()
        );
        assert!(
            convert_profile_continuous(
                &PROFILE.replace("path: git/config", "path: { parameter: source-path }")
            )
            .is_err()
        );
    }

    #[test]
    fn profile_conversion_rejects_unsupported_legacy_resource_effects() {
        for (label, profile) in [
            (
                "unsupported-kind",
                PROFILE.replace("kind: file", "kind: device"),
            ),
            (
                "unsupported-operation",
                PROFILE.replace("operation: link", "operation: synchronize"),
            ),
            (
                "directory-copy",
                PROFILE
                    .replace("kind: file", "kind: directory")
                    .replace("operation: link", "operation: copy"),
            ),
        ] {
            assert!(
                convert_profile_continuous(&profile).is_err(),
                "{label} must reject"
            );
        }
    }

    #[test]
    fn profile_conversion_preserves_comments_and_mapping_order() {
        let source =
            "# kept\nid: base\nresources: {}\nschema_version: 4 # only this value changes\n";

        assert_eq!(
            convert_profile_continuous(source).unwrap(),
            "# kept\nid: base\nresources: {}\nschema_version: 5 # only this value changes\n"
        );
    }

    #[test]
    fn profile_conversion_preserves_quoted_key_and_pre_colon_whitespace() {
        for source in [
            PROFILE.replacen("schema_version: 4", "\"schema_version\": 4", 1),
            PROFILE.replacen("schema_version: 4", "schema_version \t: 4", 1),
            PROFILE.replacen("schema_version: 4", "'schema_version' : 4 # kept", 1),
        ] {
            let converted = convert_profile_continuous(&source).unwrap();
            assert_eq!(converted.replace('5', "4"), source);
            assert!(super::super::schema_5_to_6::profile::profile_facts(&converted).is_ok());
        }
    }

    #[test]
    fn profile_conversion_supports_a_valid_flow_style_root_mapping() {
        let source = "{ schema_version: 4, id: base, resources: {} }\n";
        assert_eq!(
            convert_profile_continuous(source).unwrap(),
            "{ schema_version: 5, id: base, resources: {} }\n"
        );
    }

    #[test]
    fn state_conversion_preserves_resource_facts_and_rejects_active_operations() {
        let source = STATE.to_owned();
        let converted = convert_state(source.as_bytes()).unwrap();
        let value: JsonValue = serde_json::from_slice(&converted).unwrap();
        let original: JsonValue = serde_json::from_str(&source).unwrap();
        assert_eq!(value["schema_version"], TARGET_SCHEMA_VERSION);
        assert_eq!(value["resources"], original["resources"]);
        assert_eq!(
            value["resources"]["base/git-config"]["definition_hash"],
            original["resources"]["base/git-config"]["definition_hash"]
        );
        assert!(matches!(
            convert_state(source.replace("null", "{}").as_bytes()),
            Err(MigrationError::ActiveOperationPresent)
        ));
    }

    #[test]
    fn state_conversion_rejects_unknown_legacy_fields_at_every_retained_level() {
        for (label, source) in [
            (
                "root",
                STATE.replace("\"resources\":", "\"unexpected\":true,\"resources\":"),
            ),
            (
                "resource",
                STATE.replace("\"effect\":{", "\"unexpected\":true,\"effect\":{"),
            ),
            (
                "effect",
                STATE.replace(
                    "\"kind\":\"file_link\",",
                    "\"kind\":\"file_link\",\"unexpected\":true,",
                ),
            ),
        ] {
            assert!(
                convert_state(source.as_bytes()).is_err(),
                "{label} must reject"
            );
        }
    }
}
