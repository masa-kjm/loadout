//! Closed task declarations before path and store resolution.

use std::collections::{BTreeMap, BTreeSet};

use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer};
use serde_yaml::Value;

use crate::declaration::{profile::parameter_reference, schema::deserialize_optional_string};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskResourceDeclaration {
    #[serde(rename = "type")]
    resource_type: TaskResourceType,
    properties: TaskProperties,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    stage: Option<String>,
    #[serde(default)]
    depends_on: Vec<String>,
}

impl TaskResourceDeclaration {
    pub(crate) fn properties(&self) -> &TaskProperties {
        &self.properties
    }
    pub(crate) fn stage(&self) -> Option<&str> {
        self.stage.as_deref()
    }
    pub(crate) fn depends_on(&self) -> &[String] {
        &self.depends_on
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
enum TaskResourceType {
    #[serde(rename = "task")]
    Task,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(try_from = "RawTaskProperties")]
pub(crate) struct TaskProperties {
    pub(crate) observe: TaskExecution,
    pub(crate) apply: TaskExecution,
    pub(crate) update: Option<TaskExecution>,
    pub(crate) removal: TaskRemoval,
    pub(crate) effect_key: Option<TaskEffectKey>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTaskProperties {
    observe: TaskExecution,
    apply: TaskExecution,
    #[serde(default, deserialize_with = "optional_nonnull")]
    update: Option<TaskExecution>,
    #[serde(default, deserialize_with = "optional_nonnull")]
    remove: Option<TaskExecution>,
    #[serde(default, deserialize_with = "optional_nonnull")]
    persistent: Option<bool>,
    #[serde(default, deserialize_with = "optional_nonnull")]
    effect_key: Option<TaskEffectKey>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TaskEffectKey {
    Literal(String),
    Parameter(String),
}

impl<'de> Deserialize<'de> for TaskEffectKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match Value::deserialize(deserializer)? {
            Value::String(value) => {
                validate_effect_key(&value).map_err(D::Error::custom)?;
                Ok(Self::Literal(value))
            }
            Value::Mapping(mapping) => parameter_reference(&mapping)
                .map(|name| Self::Parameter(name.to_owned()))
                .map_err(D::Error::custom),
            _ => Err(D::Error::custom(
                "effect_key must be a string or parameter reference",
            )),
        }
    }
}

pub(crate) fn validate_effect_key(key: &str) -> Result<(), &'static str> {
    if key.is_empty() || key.chars().count() > 256 {
        return Err("effect_key must contain 1 to 256 characters");
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TaskRemoval {
    Remove(Box<TaskExecution>),
    Persistent,
}

impl TryFrom<RawTaskProperties> for TaskProperties {
    type Error = String;

    fn try_from(raw: RawTaskProperties) -> Result<Self, Self::Error> {
        let removal = match (raw.remove, raw.persistent) {
            (Some(remove), None) => TaskRemoval::Remove(Box::new(remove)),
            (None, Some(true)) => TaskRemoval::Persistent,
            (None, Some(false)) => return Err("persistent must be true".to_owned()),
            (None, None) => return Err("task requires remove or persistent: true".to_owned()),
            (Some(_), Some(_)) => return Err("task has two removal modes".to_owned()),
        };
        raw.observe.validate(ExecutionRole::Observe, None)?;
        raw.apply.validate(ExecutionRole::Apply, None)?;
        if let Some(update) = &raw.update {
            update.validate(ExecutionRole::Update, None)?;
        }
        if let TaskRemoval::Remove(remove) = &removal {
            remove.validate(ExecutionRole::Remove, raw.apply.capture.as_ref())?;
        }
        Ok(Self {
            observe: raw.observe,
            apply: raw.apply,
            update: raw.update,
            removal,
            effect_key: raw.effect_key,
        })
    }
}

fn optional_nonnull<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    if value.is_null() {
        return Err(D::Error::custom("optional task field must not be null"));
    }
    T::deserialize(value).map(Some).map_err(D::Error::custom)
}

fn required_yaml_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    match Value::deserialize(deserializer)? {
        Value::String(value) => Ok(value),
        _ => Err(D::Error::custom("task field must be a string")),
    }
}

fn yaml_string_list<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    let values = value
        .as_sequence()
        .ok_or_else(|| D::Error::custom("task field must be an array of strings"))?;
    values
        .iter()
        .map(|value| match value {
            Value::String(value) => Ok(value.clone()),
            _ => Err(D::Error::custom("task field must be an array of strings")),
        })
        .collect()
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskExecution {
    pub(crate) run: TaskRun,
    #[serde(deserialize_with = "required_yaml_string")]
    pub(crate) working_directory: String,
    #[serde(default, deserialize_with = "yaml_string_list")]
    pub(crate) inherit_env: Vec<String>,
    #[serde(default, deserialize_with = "default_nonnull")]
    pub(crate) stdin: TaskStdin,
    #[serde(default, deserialize_with = "optional_nonnull")]
    pub(crate) timeout_seconds: Option<u32>,
    #[serde(default, deserialize_with = "optional_nonnull")]
    pub(crate) capture: Option<BTreeMap<String, CaptureField>>,
}

fn default_nonnull<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    optional_nonnull(deserializer)?.ok_or_else(|| D::Error::custom("task field must not be null"))
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskStdin {
    #[default]
    Closed,
    Inherit,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(untagged)]
pub(crate) enum TaskRun {
    Process(ProcessRun),
    Shell(ShellRun),
    Script(ScriptRun),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProcessRun {
    pub(crate) process: ProcessSpec,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProcessSpec {
    #[serde(deserialize_with = "required_yaml_string")]
    pub(crate) executable: String,
    pub(crate) arguments: Vec<TaskArgument>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShellRun {
    pub(crate) shell: ShellSpec,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShellSpec {
    #[serde(deserialize_with = "required_yaml_string")]
    pub(crate) executable: String,
    #[serde(deserialize_with = "yaml_string_list")]
    pub(crate) arguments: Vec<String>,
    #[serde(deserialize_with = "required_yaml_string")]
    pub(crate) command: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScriptRun {
    pub(crate) script: ScriptSpec,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScriptSpec {
    pub(crate) source: ScriptSource,
    pub(crate) helpers: Vec<ScriptSource>,
    pub(crate) interpreter: InterpreterSpec,
    pub(crate) arguments: Vec<TaskArgument>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScriptSource {
    #[serde(deserialize_with = "required_yaml_string")]
    pub(crate) store: String,
    #[serde(deserialize_with = "required_yaml_string")]
    pub(crate) path: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct InterpreterSpec {
    #[serde(deserialize_with = "required_yaml_string")]
    pub(crate) executable: String,
    #[serde(deserialize_with = "yaml_string_list")]
    pub(crate) arguments: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TaskArgument {
    Literal(String),
    Parameter(String),
    ManagedData(ManagedDataArgument),
}

impl<'de> Deserialize<'de> for TaskArgument {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match Value::deserialize(deserializer)? {
            Value::String(value) => Ok(Self::Literal(value)),
            Value::Mapping(mapping) if mapping.contains_key("parameter") => {
                parameter_reference(&mapping)
                    .map(|name| Self::Parameter(name.to_owned()))
                    .map_err(D::Error::custom)
            }
            value @ Value::Mapping(_) => serde_yaml::from_value::<ManagedDataArgument>(value)
                .map(Self::ManagedData)
                .map_err(D::Error::custom),
            _ => Err(D::Error::custom(
                "task argument must be a string, parameter reference, or managed_data reference",
            )),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagedDataArgument {
    #[serde(deserialize_with = "required_yaml_string")]
    pub(crate) managed_data: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct CaptureField {
    pub(crate) source: CaptureSource,
    #[serde(deserialize_with = "required_yaml_string")]
    pub(crate) pointer: String,
    #[serde(rename = "type")]
    pub(crate) field_type: CaptureType,
    pub(crate) secret: bool,
    #[serde(default, deserialize_with = "optional_nonnull")]
    pub(crate) max_bytes: Option<u16>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CaptureSource {
    StdoutJson,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CaptureType {
    String,
    Integer,
    Boolean,
}

#[derive(Clone, Copy)]
enum ExecutionRole {
    Observe,
    Apply,
    Remove,
    Update,
}

impl TaskExecution {
    fn validate(
        &self,
        role: ExecutionRole,
        apply_capture: Option<&BTreeMap<String, CaptureField>>,
    ) -> Result<(), String> {
        if self.working_directory.is_empty() {
            return Err("working_directory must not be empty".to_owned());
        }
        let mut env = BTreeSet::new();
        for name in &self.inherit_env {
            if !valid_environment_name(name) {
                return Err(format!("invalid environment variable name {name:?}"));
            }
            if !env.insert(name) {
                return Err(format!("duplicate inherited environment name {name:?}"));
            }
        }
        if matches!(role, ExecutionRole::Observe) && self.stdin == TaskStdin::Inherit {
            return Err("observe stdin must be closed".to_owned());
        }
        if let Some(timeout) = self.timeout_seconds {
            let upper = if matches!(role, ExecutionRole::Observe) {
                3600
            } else {
                86400
            };
            if !(1..=upper).contains(&timeout) {
                return Err(format!("timeout_seconds must be from 1 to {upper}"));
            }
        }
        match role {
            ExecutionRole::Apply => {
                if let Some(capture) = &self.capture {
                    validate_capture(capture)?;
                }
            }
            _ if self.capture.is_some() => {
                return Err("capture is allowed only for apply".to_owned());
            }
            _ => {}
        }
        let arguments = match &self.run {
            TaskRun::Process(run) => {
                required_string(&run.process.executable, "executable")?;
                Some(run.process.arguments.as_slice())
            }
            TaskRun::Shell(run) => {
                required_string(&run.shell.executable, "executable")?;
                required_string(&run.shell.command, "command")?;
                None
            }
            TaskRun::Script(run) => {
                required_string(&run.script.source.store, "script store")?;
                required_string(&run.script.source.path, "script path")?;
                for helper in &run.script.helpers {
                    required_string(&helper.store, "helper store")?;
                    required_string(&helper.path, "helper path")?;
                }
                required_string(&run.script.interpreter.executable, "interpreter executable")?;
                Some(run.script.arguments.as_slice())
            }
        };
        if let Some(arguments) = arguments {
            for argument in arguments {
                match argument {
                    TaskArgument::Literal(_) | TaskArgument::Parameter(_) => {}
                    TaskArgument::ManagedData(reference) => {
                        if !matches!(role, ExecutionRole::Remove) {
                            return Err(
                                "managed_data arguments are allowed only for remove".to_owned()
                            );
                        }
                        let capture =
                            apply_capture.and_then(|fields| fields.get(&reference.managed_data));
                        if !matches!(capture, Some(field) if field.field_type == CaptureType::String)
                        {
                            return Err(format!(
                                "managed_data argument {:?} requires a captured string field",
                                reference.managed_data
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn required_string(value: &str, field: &str) -> Result<(), String> {
    if value.is_empty() {
        Err(format!("{field} must not be empty"))
    } else {
        Ok(())
    }
}

fn valid_environment_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|ch| ch == '_' || ch.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

fn validate_capture(capture: &BTreeMap<String, CaptureField>) -> Result<(), String> {
    if capture.len() > 16 {
        return Err("apply capture permits at most 16 fields".to_owned());
    }
    for (name, field) in capture {
        required_string(name, "capture field name")?;
        if !valid_json_pointer(&field.pointer) {
            return Err(format!("invalid JSON Pointer for capture field {name:?}"));
        }
        if field.secret {
            return Err(format!("capture field {name:?} must declare secret: false"));
        }
        match field.field_type {
            CaptureType::String if !matches!(field.max_bytes, Some(1..=1024)) => {
                return Err(format!(
                    "string capture field {name:?} requires max_bytes from 1 to 1024"
                ));
            }
            CaptureType::Integer | CaptureType::Boolean if field.max_bytes.is_some() => {
                return Err(format!(
                    "non-string capture field {name:?} forbids max_bytes"
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

fn valid_json_pointer(pointer: &str) -> bool {
    if !pointer.is_empty() && !pointer.starts_with('/') {
        return false;
    }
    let mut chars = pointer.chars();
    while let Some(ch) = chars.next() {
        if ch == '~' && !matches!(chars.next(), Some('0' | '1')) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const OBSERVE: &str = "run: { process: { executable: /bin/check, arguments: [status] } }\nworking_directory: /work";
    const APPLY: &str = "run: { process: { executable: /bin/install, arguments: [install] } }\nworking_directory: /work";
    const REMOVE: &str = "run: { process: { executable: /bin/install, arguments: [remove] } }\nworking_directory: /work";

    fn declaration(observe: &str, apply: &str, removal: &str) -> String {
        let indent = |value: &str| {
            value
                .lines()
                .map(|line| format!("    {line}\n"))
                .collect::<String>()
        };
        format!(
            "type: task\nproperties:\n  observe:\n{}  apply:\n{}{}",
            indent(observe),
            indent(apply),
            removal
        )
    }

    #[test]
    fn task_arguments_and_effect_keys_accept_only_closed_parameter_mappings() {
        assert_eq!(
            serde_yaml::from_str::<TaskArgument>("{ parameter: label }").unwrap(),
            TaskArgument::Parameter("label".to_owned())
        );
        assert_eq!(
            serde_yaml::from_str::<TaskEffectKey>("{ parameter: label }").unwrap(),
            TaskEffectKey::Parameter("label".to_owned())
        );
        for invalid in [
            "{}",
            "{ parameters: label }",
            "{ parameter: 12 }",
            "{ parameter: null }",
            "{ parameter: [label] }",
            "{ parameter: label, extra: value }",
            "{ parameter: label, parameter: other }",
            "{ parameter: label, managed_data: token }",
            "{ managed_data: token, extra: value }",
            "{ managed_data: false }",
        ] {
            assert!(
                serde_yaml::from_str::<TaskArgument>(invalid).is_err(),
                "{invalid}"
            );
            assert!(
                serde_yaml::from_str::<TaskEffectKey>(invalid).is_err(),
                "{invalid}"
            );
        }
        for literal in ["'{ parameter: label }'", "'prefix { parameter: label }'"] {
            let expected = literal.trim_matches('\'').to_owned();
            assert_eq!(
                serde_yaml::from_str::<TaskArgument>(literal).unwrap(),
                TaskArgument::Literal(expected.clone())
            );
            assert_eq!(
                serde_yaml::from_str::<TaskEffectKey>(literal).unwrap(),
                TaskEffectKey::Literal(expected)
            );
        }
        for count in [0, 1, 256, 257] {
            let key = format!("'{}'", "é".repeat(count));
            assert_eq!(
                serde_yaml::from_str::<TaskEffectKey>(&key).is_ok(),
                (1..=256).contains(&count)
            );
        }
    }

    #[test]
    fn task_parameters_are_rejected_in_other_execution_fields() {
        let shell = "run: { shell: { executable: /bin/sh, arguments: [-c], command: 'exit 0' } }\nworking_directory: /work";
        let script = "run: { script: { source: { store: scripts, path: setup.sh }, helpers: [], interpreter: { executable: /bin/sh, arguments: [fixed] }, arguments: [] } }\nworking_directory: /work";
        for (execution, field) in [
            (shell, "[-c]"),
            (shell, "'exit 0'"),
            (OBSERVE, "/bin/check"),
            (OBSERVE, "/work"),
            (script, "[fixed]"),
            (script, "setup.sh"),
        ] {
            let replacement = if field.starts_with('[') {
                "[{ parameter: label }]"
            } else {
                "{ parameter: label }"
            };
            let invalid = declaration(
                &execution.replace(field, replacement),
                APPLY,
                "  persistent: true\n",
            );
            assert!(
                serde_yaml::from_str::<TaskResourceDeclaration>(&invalid).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn accepts_process_shell_script_and_remove_managed_data() {
        let apply = format!(
            "{APPLY}\ncapture:\n  token: {{ source: stdout_json, pointer: /token, type: string, secret: false, max_bytes: 32 }}"
        );
        let remove = "  remove:\n    run: { process: { executable: /bin/install, arguments: [remove, { managed_data: token }] } }\n    working_directory: /work\n";
        let resource: TaskResourceDeclaration =
            serde_yaml::from_str(&declaration(OBSERVE, &apply, remove)).unwrap();
        assert_eq!(
            resource.properties().apply.capture.as_ref().unwrap().len(),
            1
        );
        assert!(matches!(
            resource.properties().removal,
            TaskRemoval::Remove(_)
        ));

        let shell = "run: { shell: { executable: /bin/sh, arguments: [-c], command: 'exit 0' } }\nworking_directory: /work";
        let script = "run: { script: { source: { store: scripts, path: setup.sh }, helpers: [{ store: scripts, path: helper.sh }], interpreter: { executable: /bin/sh, arguments: [] }, arguments: [now] } }\nworking_directory: /work";
        let resource: TaskResourceDeclaration =
            serde_yaml::from_str(&declaration(shell, script, "  persistent: true\n")).unwrap();
        assert!(matches!(
            resource.properties().observe.run,
            TaskRun::Shell(_)
        ));
        assert!(matches!(
            resource.properties().apply.run,
            TaskRun::Script(_)
        ));
        let empty_command = "run: { shell: { executable: /bin/sh, arguments: [-c], command: '' } }\nworking_directory: /work";
        assert!(
            serde_yaml::from_str::<TaskResourceDeclaration>(&declaration(
                empty_command,
                APPLY,
                "  persistent: true\n"
            ))
            .is_err()
        );
        assert!(
            serde_yaml::from_str::<TaskResourceDeclaration>(&declaration(
                OBSERVE,
                empty_command,
                "  persistent: true\n"
            ))
            .is_err()
        );
    }

    #[test]
    fn update_accepts_execution_forms_and_rejects_capture_and_managed_data() {
        let shell = "run: { shell: { executable: /bin/sh, arguments: [-c], command: 'exit 0' } }\nworking_directory: /work";
        let script = "run: { script: { source: { store: scripts, path: refresh.sh }, helpers: [], interpreter: { executable: /bin/sh, arguments: [] }, arguments: [{ parameter: version }] } }\nworking_directory: /work";
        for execution in [APPLY, shell, script] {
            let update = format!(
                "  update:\n    {}\n    stdin: inherit\n    timeout_seconds: 86400\n  persistent: true\n",
                execution.replace('\n', "\n    ")
            );
            let resource: TaskResourceDeclaration =
                serde_yaml::from_str(&declaration(OBSERVE, APPLY, &update)).unwrap();
            assert_eq!(
                resource.properties().update.as_ref().unwrap().stdin,
                TaskStdin::Inherit
            );
        }

        for update in [
            "  update: null\n".to_owned(),
            format!(
                "  update:\n    {}\n    capture: {{}}\n",
                APPLY.replace('\n', "\n    ")
            ),
            format!(
                "  update:\n    {}\n",
                APPLY
                    .replace("[install]", "[{ managed_data: token }]")
                    .replace('\n', "\n    ")
            ),
            format!(
                "  update:\n    {}\n    unknown: true\n",
                APPLY.replace('\n', "\n    ")
            ),
        ] {
            let properties = format!("{update}  persistent: true\n");
            assert!(
                serde_yaml::from_str::<TaskResourceDeclaration>(&declaration(
                    OBSERVE,
                    APPLY,
                    &properties
                ))
                .is_err(),
                "{properties}"
            );
        }
    }

    #[test]
    fn rejects_invalid_removal_modes_and_closed_fields() {
        for removal in [
            "",
            "  persistent: false\n",
            "  persistent: null\n",
            "  remove: null\n",
            "  persistent: true\n  remove:\n    run: { process: { executable: /bin/rm, arguments: [] } }\n    working_directory: /work\n",
            "  persistent: true\n  unknown: value\n",
        ] {
            assert!(
                serde_yaml::from_str::<TaskResourceDeclaration>(&declaration(
                    OBSERVE, APPLY, removal
                ))
                .is_err(),
                "{removal}"
            );
        }
    }

    #[test]
    fn rejects_invalid_execution_and_capture_forms() {
        let valid = declaration(OBSERVE, APPLY, "  persistent: true\n");
        for invalid in [
            valid.replace("working_directory: /work", "working_directory: null"),
            valid.replace("executable: /bin/check", "executable: ''"),
            valid.replace("arguments: [status]", "arguments: [{ managed_data: token }]"),
            valid.replace("arguments: [status]", "arguments: [null]"),
            valid.replace("arguments: [status]", "arguments: null"),
            valid.replace("arguments: [status]", "arguments: [status]\n    stdin: inherit"),
            valid.replace("arguments: [status]", "arguments: [status]\n    timeout_seconds: 3601"),
            valid.replace("arguments: [install]", "arguments: [install]\n    timeout_seconds: 86401"),
            valid.replace("arguments: [status]", "arguments: [status]\n    inherit_env: [PATH, PATH]"),
            valid.replace("arguments: [status]", "arguments: [status]\n    inherit_env: ['BAD=NAME']"),
            valid.replace("run: { process: { executable: /bin/check, arguments: [status] } }", "run: { process: { executable: /bin/check, arguments: [status] }, shell: { executable: /bin/sh, arguments: [], command: true } }"),
            valid.replace("  persistent: true", "  effect_key: ''\n  persistent: true"),
            valid.replace("  persistent: true", "  effect_key: null\n  persistent: true"),
        ] {
            assert!(serde_yaml::from_str::<TaskResourceDeclaration>(&invalid).is_err(), "{invalid}");
        }

        let apply = format!(
            "{APPLY}\ncapture:\n  token: {{ source: stdout_json, pointer: /bad~2, type: string, secret: false, max_bytes: 32 }}"
        );
        assert!(
            serde_yaml::from_str::<TaskResourceDeclaration>(&declaration(
                OBSERVE,
                &apply,
                "  persistent: true\n"
            ))
            .is_err()
        );
        let apply = format!(
            "{APPLY}\ncapture:\n  token: {{ source: stdout_json, pointer: /token, type: string, secret: true, max_bytes: 32 }}"
        );
        assert!(
            serde_yaml::from_str::<TaskResourceDeclaration>(&declaration(
                OBSERVE,
                &apply,
                "  persistent: true\n"
            ))
            .is_err()
        );
        let apply = format!(
            "{APPLY}\ncapture:\n  token: {{ source: stdout_json, pointer: /token, type: integer, secret: false, max_bytes: 32 }}"
        );
        assert!(
            serde_yaml::from_str::<TaskResourceDeclaration>(&declaration(
                OBSERVE,
                &apply,
                "  persistent: true\n"
            ))
            .is_err()
        );
        for max_bytes in [0, 1025] {
            let apply = format!(
                "{APPLY}\ncapture:\n  token: {{ source: stdout_json, pointer: /token, type: string, secret: false, max_bytes: {max_bytes} }}"
            );
            assert!(
                serde_yaml::from_str::<TaskResourceDeclaration>(&declaration(
                    OBSERVE,
                    &apply,
                    "  persistent: true\n"
                ))
                .is_err()
            );
        }
        let capture = (0..17)
            .map(|index| format!("  field_{index}: {{ source: stdout_json, pointer: /field_{index}, type: boolean, secret: false }}\n"))
            .collect::<String>();
        let apply = format!("{APPLY}\ncapture:\n{capture}");
        assert!(
            serde_yaml::from_str::<TaskResourceDeclaration>(&declaration(
                OBSERVE,
                &apply,
                "  persistent: true\n"
            ))
            .is_err()
        );
    }

    #[test]
    fn remove_managed_data_reference_requires_apply_string_capture() {
        let remove = "  remove:\n    run: { process: { executable: /bin/install, arguments: [{ managed_data: token }] } }\n    working_directory: /work\n";
        assert!(
            serde_yaml::from_str::<TaskResourceDeclaration>(&declaration(OBSERVE, APPLY, remove))
                .is_err()
        );
        let captured = format!(
            "{APPLY}\ncapture:\n  token: {{ source: stdout_json, pointer: /token, type: integer, secret: false }}"
        );
        assert!(
            serde_yaml::from_str::<TaskResourceDeclaration>(&declaration(
                OBSERVE, &captured, remove
            ))
            .is_err()
        );
    }
}
