//! Strict raw DTO for one discovered profile declaration.

use std::collections::BTreeMap;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use serde_yaml::Value;

use crate::declaration::schema::deserialize_optional_string;
use crate::declaration::task::TaskResourceDeclaration;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProfileDeclaration {
    schema_version: u32,
    id: String,
    #[serde(default)]
    parameters: BTreeMap<String, ParameterType>,
    #[serde(default)]
    includes: Vec<IncludeDeclaration>,
    #[serde(default, deserialize_with = "deserialize_optional_stages")]
    stages: Option<BTreeMap<String, StageDeclaration>>,
    #[serde(default)]
    resource_dependencies: Vec<ResourceDependencyDeclaration>,
    resources: BTreeMap<String, FileResourceDeclaration>,
    #[serde(skip)]
    task_resources: BTreeMap<String, TaskResourceDeclaration>,
}

#[derive(Debug)]
pub(crate) enum ProfileParseError {
    UnsupportedSchema { actual: u32, expected: u32 },
    Yaml(serde_yaml::Error),
}

impl std::fmt::Display for ProfileParseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedSchema { actual, expected } => {
                write!(
                    formatter,
                    "unsupported schema_version {actual}; expected {expected}"
                )
            }
            Self::Yaml(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ProfileParseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Yaml(error) => Some(error),
            Self::UnsupportedSchema { .. } => None,
        }
    }
}

impl From<serde_yaml::Error> for ProfileParseError {
    fn from(error: serde_yaml::Error) -> Self {
        Self::Yaml(error)
    }
}

fn deserialize_optional_stages<'de, D>(
    deserializer: D,
) -> Result<Option<BTreeMap<String, StageDeclaration>>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    if matches!(value, Value::Null) {
        return Err(D::Error::custom("stages must be a mapping when present"));
    }
    BTreeMap::deserialize(value)
        .map(Some)
        .map_err(D::Error::custom)
}

/// Schema 8 remains reachable only through explicit internal candidate resolution.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProfileGeneration {
    Current,
    SchemaEight,
}

impl ProfileGeneration {
    pub(crate) fn version(self) -> u32 {
        match self {
            Self::Current => crate::schema_generation::CURRENT_MANAGED_GENERATION,
            Self::SchemaEight => 8,
        }
    }
}

impl ProfileDeclaration {
    pub(crate) fn parse(yaml: &str) -> Result<Self, ProfileParseError> {
        Self::parse_generation(yaml, ProfileGeneration::Current)
    }

    pub(crate) fn parse_generation(
        yaml: &str,
        generation: ProfileGeneration,
    ) -> Result<Self, ProfileParseError> {
        Self::parse_expected(yaml, generation.version())
    }

    pub(crate) fn parse_schema_seven(yaml: &str) -> Result<Self, ProfileParseError> {
        Self::parse_expected(yaml, 7)
    }

    pub(crate) fn parse_schema_nine(yaml: &str) -> Result<Self, ProfileParseError> {
        Self::parse_expected(yaml, 9)
    }

    pub(crate) fn parse_schema_ten(yaml: &str) -> Result<Self, ProfileParseError> {
        Self::parse_expected(yaml, 10)
    }

    fn parse_expected(yaml: &str, expected: u32) -> Result<Self, ProfileParseError> {
        let mut value: Value = serde_yaml::from_str(yaml)?;
        if let Some(actual) = value
            .get("schema_version")
            .and_then(Value::as_u64)
            .and_then(|version| u32::try_from(version).ok())
            && actual != expected
        {
            return Err(ProfileParseError::UnsupportedSchema { actual, expected });
        }
        let mut task_resources = BTreeMap::new();
        if let Some(resources) = value
            .as_mapping_mut()
            .and_then(|root| root.get_mut(Value::String("resources".to_owned())))
            .and_then(Value::as_mapping_mut)
        {
            let ids = resources
                .iter()
                .filter_map(|(id, resource)| {
                    (resource
                        .as_mapping()
                        .and_then(|mapping| mapping.get(Value::String("type".to_owned())))
                        .and_then(Value::as_str)
                        == Some("task"))
                    .then_some(id.clone())
                })
                .collect::<Vec<_>>();
            for id in ids {
                let resource = resources
                    .remove(&id)
                    .expect("collected task resource exists");
                let declaration: TaskResourceDeclaration = serde_yaml::from_value(resource)?;
                if expected < 10 && declaration.properties().update.is_some() {
                    return Err(<serde_yaml::Error as serde::de::Error>::custom(
                        "task properties.update requires profile schema 10",
                    )
                    .into());
                }

                task_resources.insert(
                    id.as_str()
                        .ok_or_else(|| {
                            <serde_yaml::Error as serde::de::Error>::custom(
                                "resource ID must be a string",
                            )
                        })?
                        .to_owned(),
                    declaration,
                );
            }
        }
        let mut profile: Self = serde_yaml::from_value(value)?;
        if profile.schema_version != expected {
            return Err(ProfileParseError::UnsupportedSchema {
                actual: profile.schema_version,
                expected,
            });
        }
        profile.task_resources = task_resources;
        Ok(profile)
    }
    pub(crate) fn id(&self) -> &str {
        &self.id
    }
    pub(crate) fn parameters(&self) -> &BTreeMap<String, ParameterType> {
        &self.parameters
    }
    pub(crate) fn includes(&self) -> &[IncludeDeclaration] {
        &self.includes
    }
    pub(crate) fn resources(
        &self,
    ) -> impl ExactSizeIterator<Item = (&str, &FileResourceDeclaration)> {
        self.resources
            .iter()
            .map(|(id, resource)| (id.as_str(), resource))
    }
    pub(crate) fn task_resources(
        &self,
    ) -> impl ExactSizeIterator<Item = (&str, &TaskResourceDeclaration)> {
        self.task_resources
            .iter()
            .map(|(id, resource)| (id.as_str(), resource))
    }
    pub(crate) fn has_tasks(&self) -> bool {
        !self.task_resources.is_empty()
    }
    pub(crate) fn all_resource_orchestration(
        &self,
    ) -> impl Iterator<Item = (&str, Option<&str>, &[String])> {
        let mut resources = self
            .resources()
            .map(|(id, resource)| (id, resource.stage(), resource.depends_on()))
            .chain(
                self.task_resources()
                    .map(|(id, resource)| (id, resource.stage(), resource.depends_on())),
            )
            .collect::<Vec<_>>();
        resources.sort_by_key(|(id, _, _)| *id);
        resources.into_iter()
    }
    pub(crate) fn stages(&self) -> impl Iterator<Item = (&str, &StageDeclaration)> {
        self.stages
            .iter()
            .flat_map(|stages| stages.iter())
            .map(|(id, stage)| (id.as_str(), stage))
    }
    pub(crate) fn declares_stages(&self) -> bool {
        self.stages.is_some()
    }
    pub(crate) fn resource_dependencies(&self) -> &[ResourceDependencyDeclaration] {
        &self.resource_dependencies
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
pub(crate) enum ParameterType {
    #[serde(rename = "string")]
    String,
    #[serde(rename = "integer")]
    Integer,
    #[serde(rename = "boolean")]
    Boolean,
    #[serde(rename = "list")]
    List,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ParameterValue {
    String(String),
    Integer(i64),
    Boolean(bool),
    List(Vec<ParameterScalar>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ParameterScalar {
    String(String),
    Integer(i64),
    Boolean(bool),
}

impl ParameterValue {
    pub(crate) fn parse(value: Value) -> Result<Self, String> {
        match value {
            Value::String(value) => Ok(Self::String(value)),
            Value::Number(value) => value
                .as_i64()
                .map(Self::Integer)
                .ok_or_else(|| "must be an integer".to_owned()),
            Value::Bool(value) => Ok(Self::Boolean(value)),
            Value::Sequence(values) => values
                .into_iter()
                .map(ParameterScalar::parse)
                .collect::<Result<Vec<_>, _>>()
                .map(Self::List),
            Value::Tagged(_) => Err("must not use a YAML tag".to_owned()),
            Value::Null => Err("must not be null".to_owned()),
            Value::Mapping(_) => Err("must be a scalar, list, or whole-value reference".to_owned()),
        }
    }
    pub(crate) fn matches(&self, parameter_type: ParameterType) -> bool {
        matches!(
            (self, parameter_type),
            (Self::String(_), ParameterType::String)
                | (Self::Integer(_), ParameterType::Integer)
                | (Self::Boolean(_), ParameterType::Boolean)
                | (Self::List(_), ParameterType::List)
        )
    }
    pub(crate) fn as_string(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }
}

impl ParameterScalar {
    fn parse(value: Value) -> Result<Self, String> {
        match value {
            Value::String(value) => Ok(Self::String(value)),
            Value::Number(value) => value
                .as_i64()
                .map(Self::Integer)
                .ok_or_else(|| "list elements must be integers, not floats".to_owned()),
            Value::Bool(value) => Ok(Self::Boolean(value)),
            Value::Tagged(_) => Err("list elements must not use YAML tags".to_owned()),
            _ => Err(
                "list elements must be non-recursive string, integer, or boolean scalars"
                    .to_owned(),
            ),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ValueOrReference {
    Value(ParameterValue),
    Reference(String),
}

pub(super) fn parameter_reference(mapping: &serde_yaml::Mapping) -> Result<&str, &'static str> {
    if mapping.len() == 1
        && let Some(Value::String(name)) = mapping.get("parameter")
    {
        return Ok(name);
    }
    Err("reference must be exactly { parameter: name }")
}

impl<'de> Deserialize<'de> for ValueOrReference {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        if let Value::String(value) = &value
            && value.contains("{ parameter:")
        {
            return Err(D::Error::custom(
                "parameter references must occupy the complete YAML value",
            ));
        }
        if let Value::Mapping(mapping) = &value {
            return parameter_reference(mapping)
                .map(|name| Self::Reference(name.to_owned()))
                .map_err(D::Error::custom);
        }
        ParameterValue::parse(value)
            .map(Self::Value)
            .map_err(D::Error::custom)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct IncludeDeclaration {
    id: String,
    #[serde(default, rename = "as")]
    as_name: Option<String>,
    #[serde(default, rename = "with")]
    bindings: BTreeMap<String, ValueOrReference>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    stage: Option<String>,
}
impl IncludeDeclaration {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }
    pub(crate) fn as_name(&self) -> Option<&str> {
        self.as_name.as_deref()
    }
    pub(crate) fn bindings(&self) -> &BTreeMap<String, ValueOrReference> {
        &self.bindings
    }
    pub(crate) fn stage(&self) -> Option<&str> {
        self.stage.as_deref()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResourceDependencyDeclaration {
    before: String,
    after: String,
}
impl ResourceDependencyDeclaration {
    pub(crate) fn before(&self) -> &str {
        &self.before
    }
    pub(crate) fn after(&self) -> &str {
        &self.after
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileResourceDeclaration {
    #[serde(rename = "type")]
    resource_type: FileResourceType,
    properties: FileLinkProperties,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    stage: Option<String>,
    #[serde(default)]
    depends_on: Vec<String>,
}
impl FileResourceDeclaration {
    pub(crate) fn properties(&self) -> &FileLinkProperties {
        &self.properties
    }
    pub(crate) fn stage(&self) -> Option<&str> {
        self.stage.as_deref()
    }
    pub(crate) fn depends_on(&self) -> &[String] {
        &self.depends_on
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct StageDeclaration {
    after: Vec<String>,
}

impl StageDeclaration {
    pub(crate) fn after(&self) -> &[String] {
        &self.after
    }
}
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
enum FileResourceType {
    #[serde(rename = "file")]
    File,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileLinkProperties {
    kind: ValueOrReference,
    source: SourceDeclaration,
    target: ValueOrReference,
    operation: ValueOrReference,
}
impl FileLinkProperties {
    pub(crate) fn source(&self) -> &SourceDeclaration {
        &self.source
    }
    pub(crate) fn target(&self) -> &ValueOrReference {
        &self.target
    }
    pub(crate) fn operation(&self) -> &ValueOrReference {
        &self.operation
    }
    pub(crate) fn kind(&self) -> &ValueOrReference {
        &self.kind
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceDeclaration {
    store: String,
    path: ValueOrReference,
}
impl SourceDeclaration {
    pub(crate) fn store(&self) -> &str {
        &self.store
    }
    pub(crate) fn path(&self) -> &ValueOrReference {
        &self.path
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FileKind {
    File,
    Directory,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FileOperation {
    Link,
    Copy,
}
pub(crate) fn parse_kind(value: &str) -> Option<FileKind> {
    match value {
        "file" => Some(FileKind::File),
        "directory" => Some(FileKind::Directory),
        _ => None,
    }
}
pub(crate) fn parse_operation(value: &str) -> Option<FileOperation> {
    match value {
        "link" => Some(FileOperation::Link),
        "copy" => Some(FileOperation::Copy),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema_generation::current_profile;
    #[test]
    fn strict_schema_four_parameters_and_references_parse() {
        let profile = ProfileDeclaration::parse(current_profile!("\nid: base\nparameters: { name: string, count: integer, enabled: boolean, values: list }\nincludes: [{ id: child, as: child, with: { name: { parameter: name } } }]\nresources: {}\n")).unwrap();
        assert_eq!(profile.parameters().len(), 4);
        assert!(matches!(
            profile.includes()[0].bindings()["name"],
            ValueOrReference::Reference(_)
        ));
    }
    #[test]
    fn rejects_invalid_reference_and_recursive_list() {
        for yaml in [
            current_profile!(
                "\nid: base\nresources: { x: { type: file, properties: { kind: { parameter: x, extra: y }, source: { store: s, path: p }, target: /x, operation: link } } }\n"
            ),
            current_profile!(
                "\nid: base\nresources: {}\nincludes: [{ id: x, with: { p: [a, [b]] } }]\n"
            ),
        ] {
            assert!(ProfileDeclaration::parse(yaml).is_err());
        }
    }

    #[test]
    fn parameter_values_accept_each_closed_type_and_preserve_list_order() {
        let values = [
            (
                "string",
                "plain",
                ParameterValue::String("plain".to_owned()),
            ),
            ("integer", "42", ParameterValue::Integer(42)),
            ("boolean", "true", ParameterValue::Boolean(true)),
            ("empty list", "[]", ParameterValue::List(Vec::new())),
            (
                "ordered scalar list",
                "[first, 2, false]",
                ParameterValue::List(vec![
                    ParameterScalar::String("first".to_owned()),
                    ParameterScalar::Integer(2),
                    ParameterScalar::Boolean(false),
                ]),
            ),
        ];

        for (name, yaml, expected) in values {
            let value = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(ParameterValue::parse(value).unwrap(), expected, "{name}");
        }
    }

    #[test]
    fn parameter_value_and_reference_grammar_reject_invalid_yaml_forms() {
        for (name, yaml) in [
            ("null", "null"),
            ("float", "1.5"),
            ("tagged scalar", "!custom value"),
            ("mapping lookalike", "{ value: plain }"),
            ("nested list", "[plain, [nested]]"),
            ("tagged list element", "[!custom value]"),
        ] {
            let value = serde_yaml::from_str(yaml).unwrap();
            assert!(ParameterValue::parse(value).is_err(), "{name} must reject");
        }

        for (name, yaml) in [
            ("partial string reference", "'prefix { parameter: name }'"),
            (
                "reference with extra field",
                "{ parameter: name, extra: value }",
            ),
            ("reference with non-string name", "{ parameter: 1 }"),
            ("reference in list element", "[{ parameter: name }]"),
        ] {
            assert!(
                serde_yaml::from_str::<ValueOrReference>(yaml).is_err(),
                "{name} must reject"
            );
        }
    }

    #[test]
    fn profile_declaration_rejects_unknown_types_and_null_property_values() {
        for (name, yaml) in [
            (
                "unknown parameter type",
                current_profile!("\nid: base\nparameters: { value: path }\nresources: {}\n"),
            ),
            (
                "null property",
                current_profile!(
                    "\nid: base\nresources: { x: { type: file, properties: { kind: null, source: { store: s, path: p }, target: /x, operation: link } } }\n"
                ),
            ),
        ] {
            assert!(
                ProfileDeclaration::parse(yaml).is_err(),
                "{name} must reject"
            );
        }
    }

    #[test]
    fn schema_six_orchestration_fields_are_closed_and_required() {
        let valid = ProfileDeclaration::parse(
            current_profile!("\nid: root\nstages: {}\nincludes: [{ id: child, stage: early }]\nresource_dependencies: [{ before: x, after: child/y }]\nresources: {}\n"),
        ).unwrap();
        assert!(valid.declares_stages());
        assert_eq!(valid.includes()[0].stage(), Some("early"));
        assert_eq!(valid.resource_dependencies()[0].after(), "child/y");
        for invalid in [
            "schema_version: 5\nid: root\nresources: {}\n",
            current_profile!("\nid: root\nstages: null\nresources: {}\n"),
            current_profile!("\nid: root\nincludes: [{ id: child, stage: null }]\nresources: {}\n"),
            current_profile!("\nid: root\nresource_dependencies: [{ before: a }]\nresources: {}\n"),
            current_profile!(
                "\nid: root\nresource_dependencies: [{ before: a, after: b, extra: c }]\nresources: {}\n"
            ),
        ] {
            assert!(ProfileDeclaration::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn mixed_file_and_task_resources_preserve_identity_and_orchestration() {
        let profile = ProfileDeclaration::parse(current_profile!("\nid: base\nresources:\n  file:\n    type: file\n    stage: early\n    properties: { kind: file, source: { store: files, path: source }, target: /target, operation: link }\n  job:\n    type: task\n    stage: late\n    depends_on: [file]\n    properties:\n      observe: { run: { process: { executable: /bin/check, arguments: [] } }, working_directory: /work }\n      apply: { run: { process: { executable: /bin/run, arguments: [] } }, working_directory: /work }\n      persistent: true\n")).unwrap();
        assert_eq!(profile.resources().len(), 1);
        assert_eq!(profile.task_resources().len(), 1);
        assert_eq!(
            profile
                .all_resource_orchestration()
                .map(|(id, _, _)| id)
                .collect::<Vec<_>>(),
            vec!["file", "job"]
        );
        assert_eq!(
            profile.task_resources().next().unwrap().1.depends_on(),
            &["file"]
        );
    }
}
