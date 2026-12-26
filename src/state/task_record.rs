//! Closed task records and progress transitions for the internal schema-7 path.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::domain::hashes::{DefinitionHash, ObserveHash};
use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::paths::{ResolvedPath, SourceRelativePath};
pub(crate) use crate::state::task_artifact::ArtifactReference as TaskArtifactReference;
use crate::strict_json;

fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// Normalized execution retained independently of a later profile or store.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskExecutionRecord {
    pub(crate) run: TaskRunRecord,
    pub(crate) working_directory: String,
    pub(crate) inherit_env: Vec<String>,
    pub(crate) stdin: TaskStdinRecord,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) timeout_seconds: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskRunRecord {
    Process(#[serde(deserialize_with = "strict_json::object")] TaskProcessRecord),
    Shell(#[serde(deserialize_with = "strict_json::object")] TaskShellRecord),
    Script(#[serde(deserialize_with = "strict_json::object")] TaskScriptRecord),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskProcessRecord {
    pub(crate) executable: String,
    pub(crate) arguments: Vec<TaskArgumentRecord>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskShellRecord {
    pub(crate) executable: String,
    pub(crate) arguments: Vec<String>,
    pub(crate) command: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskScriptRecord {
    #[serde(deserialize_with = "strict_json::object")]
    pub(crate) source: TaskPinnedFileRecord,
    #[serde(deserialize_with = "strict_json::objects")]
    pub(crate) helpers: Vec<TaskPinnedFileRecord>,
    #[serde(deserialize_with = "strict_json::object")]
    pub(crate) interpreter: TaskInterpreterRecord,
    pub(crate) arguments: Vec<TaskArgumentRecord>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskPinnedFileRecord {
    pub(crate) path: String,
    pub(crate) hash: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskInterpreterRecord {
    pub(crate) executable: String,
    pub(crate) arguments: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub(crate) enum TaskArgumentRecord {
    Literal(String),
    ManagedData(#[serde(deserialize_with = "strict_json::object")] TaskManagedDataReference),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskManagedDataReference {
    pub(crate) managed_data: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskStdinRecord {
    Closed,
    Inherit,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskApplyRecord {
    #[serde(deserialize_with = "strict_json::object")]
    pub(crate) execution: TaskExecutionRecord,
    #[serde(
        default,
        deserialize_with = "strict_json::present_object_values",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) capture: Option<BTreeMap<String, TaskCaptureRecord>>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskCaptureRecord {
    pub(crate) source: TaskCaptureSourceRecord,
    pub(crate) pointer: String,
    #[serde(rename = "type")]
    pub(crate) value_type: TaskCaptureTypeRecord,
    pub(crate) secret: bool,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) max_bytes: Option<u32>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskCaptureSourceRecord {
    StdoutJson,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskCaptureTypeRecord {
    String,
    Integer,
    Boolean,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum TaskRemovalRecord {
    Persistent,
    Remove {
        #[serde(deserialize_with = "strict_json::object")]
        execution: Box<TaskExecutionRecord>,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum TaskRemovalModeRecord {
    Persistent,
    Remove,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskArtifactManifestRecord {
    pub(crate) format: String,
    #[serde(deserialize_with = "strict_json::object")]
    pub(crate) observe: TaskExecutionRecord,
    #[serde(deserialize_with = "strict_json::object")]
    pub(crate) apply: TaskApplyRecord,
    #[serde(deserialize_with = "strict_json::object")]
    pub(crate) removal: TaskRemovalRecord,
    #[serde(deserialize_with = "strict_json::objects")]
    pub(crate) files: Vec<TaskArtifactFileRecord>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskArtifactFileRecord {
    pub(crate) role: TaskArtifactRoleRecord,
    pub(crate) path: String,
    pub(crate) hash: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskArtifactRoleRecord {
    Apply,
    Observe,
    Remove,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskKnownMember {
    pub(crate) definition_hash: String,
    #[serde(deserialize_with = "strict_json::object")]
    pub(crate) effect: TaskKnownEffect,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskKnownEffect {
    pub(crate) kind: TaskEffectKind,
    pub(crate) environment_config: String,
    pub(crate) observe_hash: String,
    #[serde(
        default,
        deserialize_with = "strict_json::present_object",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) observe: Option<TaskExecutionRecord>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) effect_key: Option<String>,
    #[serde(deserialize_with = "strict_json::object")]
    pub(crate) artifact: TaskArtifactReference,
    #[serde(deserialize_with = "strict_json::object")]
    pub(crate) removal: TaskRemovalModeRecord,
    pub(crate) managed_data: BTreeMap<String, Value>,
    pub(crate) origin: TaskKnownOrigin,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) resolution_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskEffectKind {
    Task,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskKnownOrigin {
    Execution,
    ManualResolution,
    Adoption,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskEffectTemplate {
    pub(crate) kind: TaskEffectKind,
    pub(crate) environment_config: String,
    pub(crate) observe_hash: String,
    #[serde(deserialize_with = "strict_json::object")]
    pub(crate) observe: TaskExecutionRecord,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) effect_key: Option<String>,
    #[serde(deserialize_with = "strict_json::object")]
    pub(crate) artifact: TaskArtifactReference,
    #[serde(deserialize_with = "strict_json::object")]
    pub(crate) removal: TaskRemovalModeRecord,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskActionKindRecord {
    #[serde(rename = "run_task")]
    Run,
    #[serde(rename = "remove_task")]
    Remove,
    #[serde(rename = "release_task")]
    Release,
    #[serde(rename = "update_task")]
    Update,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskActionStatusRecord {
    Pending,
    Running,
    Succeeded,
    Failed,
    Skipped,
    Uncertain,
    Resolved,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum TaskConditionRecord {
    TaskObservation {
        source: TaskObservationSourceRecord,
        result: TaskObservationResultRecord,
    },
    KnownAbsent,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskObservationSourceRecord {
    Old,
    Desired,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskObservationResultRecord {
    Satisfied,
    Unsatisfied,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskVerifiedOutcome {
    pub(crate) exit_code: i32,
    #[serde(deserialize_with = "strict_json::object")]
    pub(crate) post_observation: TaskPostObservation,
    pub(crate) managed_data: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum TaskPostObservation {
    Satisfied,
    Unsatisfied,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskActionRecord {
    pub(crate) kind: TaskActionKindRecord,
    pub(crate) resource_id: String,
    pub(crate) environment_config: String,
    pub(crate) definition_hash: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) old_definition_hash: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict_json::present_object",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) old_effect: Option<TaskKnownEffect>,
    #[serde(
        default,
        deserialize_with = "strict_json::present_object",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) final_effect: Option<TaskEffectTemplate>,
    #[serde(deserialize_with = "strict_json::object")]
    pub(crate) artifact: TaskArtifactReference,
    #[serde(
        default,
        deserialize_with = "strict_json::present_object",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) update_artifact: Option<TaskArtifactReference>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) update_prerequisites: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "strict_json::present_object",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) execution: Option<TaskExecutionRecord>,
    #[serde(
        default,
        deserialize_with = "strict_json::present_object_values",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) capture: Option<BTreeMap<String, TaskCaptureRecord>>,
    #[serde(deserialize_with = "strict_json::object")]
    pub(crate) precondition: TaskConditionRecord,
    #[serde(deserialize_with = "strict_json::object")]
    pub(crate) postcondition: TaskConditionRecord,
    pub(crate) launch_attempted: bool,
    #[serde(deserialize_with = "strict_json::required_nullable_object")]
    pub(crate) verified_outcome: Option<TaskVerifiedOutcome>,
    pub(crate) status: TaskActionStatusRecord,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TaskRecordError {
    DefinitionHash,
    ObserveHash,
    ArtifactReference,
    Execution,
    Capture,
    ManagedData,
    KnownOrigin,
    ActionShape,
    ActionProgress,
    ArtifactManifest,
    Transition,
}

impl TaskExecutionRecord {
    pub(crate) fn validate(&self, observe: bool) -> Result<(), TaskRecordError> {
        let path =
            ResolvedPath::new(&self.working_directory).map_err(|_| TaskRecordError::Execution)?;
        if path.as_path().to_str() != Some(self.working_directory.as_str())
            || self.inherit_env.windows(2).any(|pair| pair[0] >= pair[1])
            || self.inherit_env.iter().any(|name| !valid_env_name(name))
            || !self
                .timeout_seconds
                .is_none_or(|seconds| seconds >= 1 && seconds <= if observe { 3600 } else { 86400 })
            || (observe
                && (self.stdin != TaskStdinRecord::Closed || self.timeout_seconds.is_none()))
        {
            return Err(TaskRecordError::Execution);
        }
        let valid_command = match &self.run {
            TaskRunRecord::Process(process) => {
                !process.executable.is_empty() && process.arguments.iter().all(valid_argument)
            }
            TaskRunRecord::Shell(shell) => {
                !shell.executable.is_empty() && !shell.command.is_empty()
            }
            TaskRunRecord::Script(script) => {
                !script.interpreter.executable.is_empty()
                    && valid_pinned(&script.source)
                    && script.helpers.iter().all(valid_pinned)
                    && script
                        .helpers
                        .windows(2)
                        .all(|pair| pair[0].path < pair[1].path)
                    && script.arguments.iter().all(valid_argument)
            }
        };
        if !valid_command {
            return Err(TaskRecordError::Execution);
        }
        Ok(())
    }
}

fn valid_argument(argument: &TaskArgumentRecord) -> bool {
    match argument {
        TaskArgumentRecord::Literal(_) => true,
        TaskArgumentRecord::ManagedData(reference) => !reference.managed_data.is_empty(),
    }
}

pub(super) fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|ch| ch == '_' || ch.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

fn valid_pinned(file: &TaskPinnedFileRecord) -> bool {
    DefinitionHash::parse(&file.hash).is_ok() && SourceRelativePath::parse(&file.path).is_ok()
}

fn valid_capture(capture: Option<&BTreeMap<String, TaskCaptureRecord>>) -> bool {
    capture.is_none_or(|fields| {
        fields.len() <= 16
            && fields.iter().all(|(name, field)| {
                !name.is_empty()
                    && !field.secret
                    && valid_json_pointer(&field.pointer)
                    && match field.value_type {
                        TaskCaptureTypeRecord::String => {
                            field.max_bytes.is_some_and(|max| (1..=1024).contains(&max))
                        }
                        _ => field.max_bytes.is_none(),
                    }
            })
    })
}

pub(super) fn valid_json_pointer(pointer: &str) -> bool {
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

fn valid_effect_key(key: Option<&str>) -> bool {
    key.is_none_or(|key| !key.is_empty() && key.chars().count() <= 256)
}

fn valid_role_arguments(
    execution: &TaskExecutionRecord,
    role: TaskArtifactRoleRecord,
    capture: Option<&BTreeMap<String, TaskCaptureRecord>>,
) -> bool {
    let arguments = match &execution.run {
        TaskRunRecord::Process(process) => Some(&process.arguments),
        TaskRunRecord::Script(script) => Some(&script.arguments),
        TaskRunRecord::Shell(_) => None,
    };
    arguments.is_none_or(|arguments| {
        arguments.iter().all(|argument| match argument {
            TaskArgumentRecord::Literal(_) => true,
            TaskArgumentRecord::ManagedData(reference) => {
                role == TaskArtifactRoleRecord::Remove
                    && capture
                        .and_then(|fields| fields.get(&reference.managed_data))
                        .is_some_and(|field| field.value_type == TaskCaptureTypeRecord::String)
            }
        })
    })
}

fn valid_data(
    data: &BTreeMap<String, Value>,
    capture: Option<&BTreeMap<String, TaskCaptureRecord>>,
) -> bool {
    let Some(capture) = capture else {
        return data.is_empty();
    };
    data.len() == capture.len()
        && data.iter().all(|(name, value)| {
            capture
                .get(name)
                .is_some_and(|field| match field.value_type {
                    TaskCaptureTypeRecord::String => value
                        .as_str()
                        .is_some_and(|text| text.len() <= field.max_bytes.unwrap_or(0) as usize),
                    TaskCaptureTypeRecord::Integer => value.as_i64().is_some(),
                    TaskCaptureTypeRecord::Boolean => value.as_bool().is_some(),
                })
        })
}

impl TaskArtifactReference {
    pub(crate) fn validate(&self, resource_id: &str) -> Result<(), TaskRecordError> {
        let digest =
            DefinitionHash::parse(&self.hash).map_err(|_| TaskRecordError::ArtifactReference)?;
        let expected = format!("resources/{resource_id}/sha256-{}", &digest.as_str()[7..]);
        if self.path != expected || FullyQualifiedResourceId::parse(resource_id).is_err() {
            return Err(TaskRecordError::ArtifactReference);
        }
        Ok(())
    }
}

impl TaskArtifactManifestRecord {
    pub(crate) fn validate(&self) -> Result<(), TaskRecordError> {
        if self.format != "loadout.task-artifact.v1"
            || !valid_capture(self.apply.capture.as_ref())
            || !valid_role_arguments(
                &self.observe,
                TaskArtifactRoleRecord::Observe,
                self.apply.capture.as_ref(),
            )
            || !valid_role_arguments(
                &self.apply.execution,
                TaskArtifactRoleRecord::Apply,
                self.apply.capture.as_ref(),
            )
        {
            return Err(TaskRecordError::ArtifactManifest);
        }
        self.observe.validate(true)?;
        self.apply.execution.validate(false)?;
        if let TaskRemovalRecord::Remove { execution } = &self.removal {
            execution.validate(false)?;
            if !valid_role_arguments(
                execution,
                TaskArtifactRoleRecord::Remove,
                self.apply.capture.as_ref(),
            ) {
                return Err(TaskRecordError::ArtifactManifest);
            }
        }
        let mut expected = BTreeSet::new();
        collect_files(
            &self.observe,
            TaskArtifactRoleRecord::Observe,
            &mut expected,
        );
        collect_files(
            &self.apply.execution,
            TaskArtifactRoleRecord::Apply,
            &mut expected,
        );
        if let TaskRemovalRecord::Remove { execution } = &self.removal {
            collect_files(execution, TaskArtifactRoleRecord::Remove, &mut expected);
        }
        let actual = self
            .files
            .iter()
            .map(|file| (file.role, file.path.clone(), file.hash.clone()))
            .collect::<Vec<_>>();
        if actual
            .windows(2)
            .any(|pair| (pair[0].0, &pair[0].1) >= (pair[1].0, &pair[1].1))
            || actual.iter().any(|(_, path, hash)| {
                !valid_pinned(&TaskPinnedFileRecord {
                    path: path.clone(),
                    hash: hash.clone(),
                })
            })
            || actual.into_iter().collect::<BTreeSet<_>>() != expected
        {
            return Err(TaskRecordError::ArtifactManifest);
        }
        Ok(())
    }
}

fn collect_files(
    execution: &TaskExecutionRecord,
    role: TaskArtifactRoleRecord,
    result: &mut BTreeSet<(TaskArtifactRoleRecord, String, String)>,
) {
    if let TaskRunRecord::Script(script) = &execution.run {
        for file in std::iter::once(&script.source).chain(&script.helpers) {
            result.insert((role, file.path.clone(), file.hash.clone()));
        }
    }
}

impl TaskKnownMember {
    pub(crate) fn validate_without_manifest(
        &self,
        resource_id: &str,
    ) -> Result<(), TaskRecordError> {
        DefinitionHash::parse(&self.definition_hash)
            .map_err(|_| TaskRecordError::DefinitionHash)?;
        ObserveHash::parse(&self.effect.observe_hash).map_err(|_| TaskRecordError::ObserveHash)?;
        self.effect.artifact.validate(resource_id)?;
        if !normalized_environment_config(&self.effect.environment_config)
            || !valid_effect_key(self.effect.effect_key.as_deref())
            || self
                .effect
                .observe
                .as_ref()
                .is_some_and(|observe| observe.validate(true).is_err())
            || self.effect.managed_data.len() > 16
            || self.effect.managed_data.iter().any(|(name, value)| {
                name.is_empty()
                    || name.len() > 128
                    || match value {
                        Value::String(text) => text.len() > 16 * 1024,
                        Value::Number(number) => number.as_i64().is_none(),
                        Value::Bool(_) => false,
                        _ => true,
                    }
            })
            || match self.effect.origin {
                TaskKnownOrigin::Execution => self.effect.resolution_id.is_some(),
                TaskKnownOrigin::Adoption => {
                    self.effect.resolution_id.is_some() || !self.effect.managed_data.is_empty()
                }
                TaskKnownOrigin::ManualResolution => self
                    .effect
                    .resolution_id
                    .as_ref()
                    .is_none_or(String::is_empty),
            }
        {
            return Err(TaskRecordError::ManagedData);
        }
        Ok(())
    }

    pub(crate) fn validate(
        &self,
        resource_id: &str,
        manifest: &TaskArtifactManifestRecord,
    ) -> Result<(), TaskRecordError> {
        DefinitionHash::parse(&self.definition_hash)
            .map_err(|_| TaskRecordError::DefinitionHash)?;
        ObserveHash::parse(&self.effect.observe_hash).map_err(|_| TaskRecordError::ObserveHash)?;
        self.effect.artifact.validate(resource_id)?;
        manifest.validate()?;
        if self.effect.observe.as_ref() != Some(&manifest.observe)
            || self.effect.removal != removal_mode(&manifest.removal)
            || self.effect.artifact.hash != manifest_hash(manifest)
            || self.effect.observe_hash != observe_hash(&manifest.observe)
            || self.definition_hash != definition_hash(manifest, self.effect.effect_key.as_deref())
            || !valid_effect_key(self.effect.effect_key.as_deref())
            || !normalized_environment_config(&self.effect.environment_config)
            || !valid_data(&self.effect.managed_data, manifest.apply.capture.as_ref())
            || (self.effect.origin == TaskKnownOrigin::Adoption && manifest.apply.capture.is_some())
            || match self.effect.origin {
                TaskKnownOrigin::Execution => self.effect.resolution_id.is_some(),
                TaskKnownOrigin::Adoption => {
                    self.effect.resolution_id.is_some() || !self.effect.managed_data.is_empty()
                }
                TaskKnownOrigin::ManualResolution => self
                    .effect
                    .resolution_id
                    .as_ref()
                    .is_none_or(String::is_empty),
            }
        {
            return Err(TaskRecordError::ManagedData);
        }
        Ok(())
    }
}

fn removal_mode(removal: &TaskRemovalRecord) -> TaskRemovalModeRecord {
    match removal {
        TaskRemovalRecord::Persistent => TaskRemovalModeRecord::Persistent,
        TaskRemovalRecord::Remove { .. } => TaskRemovalModeRecord::Remove,
    }
}

impl TaskActionRecord {
    fn valid_update_shape(&self) -> bool {
        let satisfied = observation(
            TaskObservationSourceRecord::Old,
            TaskObservationResultRecord::Satisfied,
        );
        self.old_effect.as_ref().is_some_and(|effect| {
            effect.artifact == self.artifact
                && effect.observe.is_some()
                && effect.managed_data.is_empty()
        }) && self.final_effect.is_none()
            && self.capture.is_none()
            && self.execution.as_ref().is_some_and(|execution| {
                execution.validate(false).is_ok()
                    && valid_role_arguments(execution, TaskArtifactRoleRecord::Apply, None)
            })
            && self.update_artifact.as_ref().is_some_and(|reference| {
                reference != &self.artifact && reference.validate(&self.resource_id).is_ok()
            })
            && self.update_prerequisites.as_ref().is_some_and(|ids| {
                ids.windows(2).all(|pair| pair[0] < pair[1])
                    && ids.iter().all(|id| {
                        id != &self.resource_id && FullyQualifiedResourceId::parse(id).is_ok()
                    })
            })
            && self.precondition == satisfied
            && self.postcondition == satisfied
    }

    fn has_foreign_update_fields(&self) -> bool {
        self.kind != TaskActionKindRecord::Update
            && (self.update_artifact.is_some() || self.update_prerequisites.is_some())
    }

    /// Validates the record's intrinsic facts when a selected historical bundle is physically absent.
    pub(crate) fn validate_without_manifest(&self) -> Result<(), TaskRecordError> {
        DefinitionHash::parse(&self.definition_hash)
            .map_err(|_| TaskRecordError::DefinitionHash)?;
        if self.old_definition_hash.is_some() != self.old_effect.is_some()
            || self
                .old_definition_hash
                .as_ref()
                .is_some_and(|hash| DefinitionHash::parse(hash).is_err())
            || (self.kind != TaskActionKindRecord::Run
                && self.old_definition_hash.as_ref() != Some(&self.definition_hash))
            || !normalized_environment_config(&self.environment_config)
            || self.has_foreign_update_fields()
            || self.artifact.validate(&self.resource_id).is_err()
        {
            return Err(TaskRecordError::ActionShape);
        }
        if let Some(old) = &self.old_effect
            && (old.artifact.validate(&self.resource_id).is_err()
                || ObserveHash::parse(&old.observe_hash).is_err()
                || !normalized_environment_config(&old.environment_config)
                || !valid_effect_key(old.effect_key.as_deref())
                || (old.origin == TaskKnownOrigin::Adoption
                    && (old.resolution_id.is_some() || !old.managed_data.is_empty()))
                || old
                    .observe
                    .as_ref()
                    .is_some_and(|observe| observe.validate(true).is_err()))
        {
            return Err(TaskRecordError::ActionShape);
        }
        let valid_shape = match self.kind {
            TaskActionKindRecord::Update => self.valid_update_shape(),
            TaskActionKindRecord::Run => {
                self.final_effect.as_ref().is_some_and(|effect| {
                    effect.artifact == self.artifact
                        && effect.environment_config == self.environment_config
                        && effect.artifact.validate(&self.resource_id).is_ok()
                        && ObserveHash::parse(&effect.observe_hash).is_ok()
                        && effect.observe.validate(true).is_ok()
                        && valid_effect_key(effect.effect_key.as_deref())
                }) && valid_capture(self.capture.as_ref())
                    && self.execution.as_ref().is_some_and(|execution| {
                        execution.validate(false).is_ok()
                            && valid_role_arguments(
                                execution,
                                TaskArtifactRoleRecord::Apply,
                                self.capture.as_ref(),
                            )
                    })
                    && self.precondition
                        == observation(
                            TaskObservationSourceRecord::Desired,
                            TaskObservationResultRecord::Unsatisfied,
                        )
                    && self.postcondition
                        == observation(
                            TaskObservationSourceRecord::Desired,
                            TaskObservationResultRecord::Satisfied,
                        )
            }
            TaskActionKindRecord::Remove => {
                self.old_effect.as_ref().is_some_and(|effect| {
                    effect.artifact == self.artifact
                        && effect.environment_config == self.environment_config
                        && effect.removal == TaskRemovalModeRecord::Remove
                }) && self.final_effect.is_none()
                    && self.capture.is_none()
                    && self.execution.as_ref().is_some_and(|execution| {
                        execution.validate(false).is_ok()
                            && valid_role_arguments(execution, TaskArtifactRoleRecord::Remove, None)
                    })
                    && self.precondition
                        == observation(
                            TaskObservationSourceRecord::Old,
                            TaskObservationResultRecord::Satisfied,
                        )
                    && self.postcondition
                        == observation(
                            TaskObservationSourceRecord::Old,
                            TaskObservationResultRecord::Unsatisfied,
                        )
            }
            TaskActionKindRecord::Release => {
                self.old_effect.as_ref().is_some_and(|effect| {
                    effect.artifact == self.artifact
                        && effect.environment_config == self.environment_config
                        && effect.removal == TaskRemovalModeRecord::Persistent
                }) && self.final_effect.is_none()
                    && self.execution.is_none()
                    && self.capture.is_none()
                    && matches!(
                        self.precondition,
                        TaskConditionRecord::TaskObservation {
                            source: TaskObservationSourceRecord::Old,
                            ..
                        }
                    )
                    && self.postcondition == TaskConditionRecord::KnownAbsent
            }
        };
        if !valid_shape {
            return Err(TaskRecordError::ActionShape);
        }
        if self.verified_outcome.as_ref().is_some_and(|outcome| {
            !self.launch_attempted
                || outcome.exit_code != 0
                || !valid_data(&outcome.managed_data, self.capture.as_ref())
                || outcome.post_observation
                    != match self.kind {
                        TaskActionKindRecord::Run | TaskActionKindRecord::Update => {
                            TaskPostObservation::Satisfied
                        }
                        TaskActionKindRecord::Remove => TaskPostObservation::Unsatisfied,
                        TaskActionKindRecord::Release => return true,
                    }
        }) {
            return Err(TaskRecordError::ActionProgress);
        }
        let progress_ok = match self.kind {
            TaskActionKindRecord::Release => {
                !self.launch_attempted && self.verified_outcome.is_none()
            }
            _ => match self.status {
                TaskActionStatusRecord::Pending
                | TaskActionStatusRecord::Skipped
                | TaskActionStatusRecord::Failed => {
                    !self.launch_attempted && self.verified_outcome.is_none()
                }
                TaskActionStatusRecord::Resolved if self.kind == TaskActionKindRecord::Update => {
                    self.launch_attempted && self.verified_outcome.is_none()
                }
                TaskActionStatusRecord::Running | TaskActionStatusRecord::Resolved => true,
                TaskActionStatusRecord::Uncertain => {
                    self.launch_attempted && self.verified_outcome.is_none()
                }
                TaskActionStatusRecord::Succeeded => {
                    self.launch_attempted && self.verified_outcome.is_some()
                }
            },
        };
        if !progress_ok {
            return Err(TaskRecordError::ActionProgress);
        }
        Ok(())
    }

    pub(crate) fn validate_observe_source(
        &self,
        source: TaskObservationSourceRecord,
        manifest: &TaskArtifactManifestRecord,
    ) -> Result<(), TaskRecordError> {
        let (observe, hash) = match source {
            TaskObservationSourceRecord::Old => self.old_effect.as_ref().and_then(|effect| {
                effect
                    .observe
                    .as_ref()
                    .map(|observe| (observe, &effect.observe_hash))
            }),
            TaskObservationSourceRecord::Desired => self
                .final_effect
                .as_ref()
                .map(|effect| (&effect.observe, &effect.observe_hash)),
        }
        .ok_or(TaskRecordError::ActionShape)?;
        manifest.validate()?;
        if observe != &manifest.observe || hash != &observe_hash(&manifest.observe) {
            return Err(TaskRecordError::ActionShape);
        }
        Ok(())
    }

    pub(crate) fn validate(
        &self,
        manifest: &TaskArtifactManifestRecord,
    ) -> Result<(), TaskRecordError> {
        DefinitionHash::parse(&self.definition_hash)
            .map_err(|_| TaskRecordError::DefinitionHash)?;
        if self.old_definition_hash.is_some() != self.old_effect.is_some()
            || self
                .old_definition_hash
                .as_ref()
                .is_some_and(|hash| DefinitionHash::parse(hash).is_err())
            || (self.kind != TaskActionKindRecord::Run
                && self.old_definition_hash.as_ref() != Some(&self.definition_hash))
        {
            return Err(TaskRecordError::DefinitionHash);
        }
        if self.has_foreign_update_fields() {
            return Err(TaskRecordError::ActionShape);
        }
        self.artifact.validate(&self.resource_id)?;
        manifest.validate()?;
        if self.artifact.hash != manifest_hash(manifest) {
            return Err(TaskRecordError::ArtifactManifest);
        }
        let shape_ok = match self.kind {
            TaskActionKindRecord::Update => {
                self.validate_without_manifest()?;
                manifest.apply.capture.is_none()
            }
            TaskActionKindRecord::Run => {
                self.final_effect.as_ref().is_some_and(|effect| {
                    effect.artifact == self.artifact
                        && effect.environment_config == self.environment_config
                        && valid_effect_key(effect.effect_key.as_deref())
                        && normalized_environment_config(&effect.environment_config)
                        && effect.observe == manifest.observe
                        && effect.removal == removal_mode(&manifest.removal)
                        && effect.observe_hash == observe_hash(&manifest.observe)
                        && self.definition_hash
                            == definition_hash(manifest, effect.effect_key.as_deref())
                }) && self.execution.as_ref() == Some(&manifest.apply.execution)
                    && self.capture == manifest.apply.capture
                    && self.precondition
                        == observation(
                            TaskObservationSourceRecord::Desired,
                            TaskObservationResultRecord::Unsatisfied,
                        )
                    && self.postcondition
                        == observation(
                            TaskObservationSourceRecord::Desired,
                            TaskObservationResultRecord::Satisfied,
                        )
            }
            TaskActionKindRecord::Remove => {
                self.old_effect.as_ref().is_some_and(|effect| {
                    effect.artifact == self.artifact
                        && effect.environment_config == self.environment_config
                        && effect.observe.as_ref() == Some(&manifest.observe)
                        && effect.removal == TaskRemovalModeRecord::Remove
                }) && self.final_effect.is_none()
                    && self.capture.is_none()
                    && matches!(&manifest.removal, TaskRemovalRecord::Remove { execution } if self.execution.as_ref() == Some(execution))
                    && self.precondition
                        == observation(
                            TaskObservationSourceRecord::Old,
                            TaskObservationResultRecord::Satisfied,
                        )
                    && self.postcondition
                        == observation(
                            TaskObservationSourceRecord::Old,
                            TaskObservationResultRecord::Unsatisfied,
                        )
            }
            TaskActionKindRecord::Release => {
                self.old_effect.as_ref().is_some_and(|effect| {
                    effect.artifact == self.artifact
                        && effect.environment_config == self.environment_config
                        && effect.observe.as_ref() == Some(&manifest.observe)
                        && effect.removal == TaskRemovalModeRecord::Persistent
                }) && self.final_effect.is_none()
                    && self.execution.is_none()
                    && self.capture.is_none()
                    && matches!(
                        self.precondition,
                        TaskConditionRecord::TaskObservation {
                            source: TaskObservationSourceRecord::Old,
                            ..
                        }
                    )
                    && self.postcondition == TaskConditionRecord::KnownAbsent
            }
        };
        if !shape_ok {
            return Err(TaskRecordError::ActionShape);
        }
        if let Some(old) = &self.old_effect
            && self.kind != TaskActionKindRecord::Run
        {
            TaskKnownMember {
                definition_hash: self
                    .old_definition_hash
                    .clone()
                    .expect("old effect requires old hash"),
                effect: old.clone(),
            }
            .validate(&self.resource_id, manifest)?;
        }
        if let Some(outcome) = &self.verified_outcome
            && (!self.launch_attempted
                || outcome.exit_code != 0
                || !valid_data(&outcome.managed_data, self.capture.as_ref())
                || outcome.post_observation
                    != match self.kind {
                        TaskActionKindRecord::Run | TaskActionKindRecord::Update => {
                            TaskPostObservation::Satisfied
                        }
                        TaskActionKindRecord::Remove => TaskPostObservation::Unsatisfied,
                        TaskActionKindRecord::Release => {
                            return Err(TaskRecordError::ActionProgress);
                        }
                    })
        {
            return Err(TaskRecordError::ActionProgress);
        }
        let progress_ok = match self.kind {
            TaskActionKindRecord::Release => {
                !self.launch_attempted && self.verified_outcome.is_none()
            }
            _ => match self.status {
                TaskActionStatusRecord::Pending
                | TaskActionStatusRecord::Skipped
                | TaskActionStatusRecord::Failed => {
                    !self.launch_attempted && self.verified_outcome.is_none()
                }
                TaskActionStatusRecord::Resolved if self.kind == TaskActionKindRecord::Update => {
                    self.launch_attempted && self.verified_outcome.is_none()
                }
                TaskActionStatusRecord::Running | TaskActionStatusRecord::Resolved => true,
                TaskActionStatusRecord::Uncertain => {
                    self.launch_attempted && self.verified_outcome.is_none()
                }
                TaskActionStatusRecord::Succeeded => {
                    self.launch_attempted && self.verified_outcome.is_some()
                }
            },
        };
        if !progress_ok {
            return Err(TaskRecordError::ActionProgress);
        }
        Ok(())
    }

    pub(crate) fn mark_running(&mut self) -> Result<(), TaskRecordError> {
        if self.status != TaskActionStatusRecord::Pending {
            return Err(TaskRecordError::Transition);
        }
        self.status = TaskActionStatusRecord::Running;
        Ok(())
    }

    pub(crate) fn mark_launch_attempted(&mut self) -> Result<(), TaskRecordError> {
        if self.kind == TaskActionKindRecord::Release
            || self.status != TaskActionStatusRecord::Running
            || self.launch_attempted
        {
            return Err(TaskRecordError::Transition);
        }
        self.launch_attempted = true;
        Ok(())
    }

    pub(crate) fn record_verified_outcome(
        &mut self,
        outcome: TaskVerifiedOutcome,
        manifest: &TaskArtifactManifestRecord,
    ) -> Result<(), TaskRecordError> {
        if self.status != TaskActionStatusRecord::Running
            || !self.launch_attempted
            || self.verified_outcome.is_some()
        {
            return Err(TaskRecordError::Transition);
        }
        let mut candidate = self.clone();
        candidate.verified_outcome = Some(outcome);
        candidate.validate(manifest)?;
        *self = candidate;
        Ok(())
    }

    pub(crate) fn mark_uncertain(&mut self) -> Result<(), TaskRecordError> {
        if self.status != TaskActionStatusRecord::Running
            || (self.kind != TaskActionKindRecord::Release && !self.launch_attempted)
            || self.verified_outcome.is_some()
        {
            return Err(TaskRecordError::Transition);
        }
        self.status = TaskActionStatusRecord::Uncertain;
        Ok(())
    }

    pub(crate) fn mark_failed_before_launch(&mut self) -> Result<(), TaskRecordError> {
        if self.status != TaskActionStatusRecord::Running || self.launch_attempted {
            return Err(TaskRecordError::Transition);
        }
        self.status = TaskActionStatusRecord::Failed;
        Ok(())
    }

    /// Returns the exact Known update to publish with status and topology in one repository commit.
    pub(crate) fn commit_success(&mut self) -> Result<Option<TaskKnownMember>, TaskRecordError> {
        if self.status != TaskActionStatusRecord::Running {
            return Err(TaskRecordError::Transition);
        }
        let mut candidate = self.clone();
        candidate.status = TaskActionStatusRecord::Succeeded;
        let next = candidate.expected_success_known()?;
        *self = candidate;
        Ok(next)
    }

    /// Reconstructs only a durable success effect, never from a later observation.
    pub(crate) fn expected_success_known(
        &self,
    ) -> Result<Option<TaskKnownMember>, TaskRecordError> {
        if self.status != TaskActionStatusRecord::Succeeded {
            return Err(TaskRecordError::Transition);
        }
        let next = match self.kind {
            TaskActionKindRecord::Run => {
                let outcome = self
                    .verified_outcome
                    .as_ref()
                    .ok_or(TaskRecordError::Transition)?;
                let effect = self
                    .final_effect
                    .as_ref()
                    .ok_or(TaskRecordError::ActionShape)?;
                Some(TaskKnownMember {
                    definition_hash: self.definition_hash.clone(),
                    effect: TaskKnownEffect {
                        kind: effect.kind,
                        environment_config: effect.environment_config.clone(),
                        observe_hash: effect.observe_hash.clone(),
                        observe: Some(effect.observe.clone()),
                        effect_key: effect.effect_key.clone(),
                        artifact: effect.artifact.clone(),
                        removal: effect.removal.clone(),
                        managed_data: outcome.managed_data.clone(),
                        origin: TaskKnownOrigin::Execution,
                        resolution_id: None,
                    },
                })
            }
            TaskActionKindRecord::Remove => {
                if self.verified_outcome.is_none() {
                    return Err(TaskRecordError::Transition);
                }
                None
            }
            TaskActionKindRecord::Update => {
                self.validate_without_manifest()?;
                self.old_effect.clone().map(|effect| TaskKnownMember {
                    definition_hash: self.definition_hash.clone(),
                    effect,
                })
            }
            TaskActionKindRecord::Release => None,
        };
        Ok(next)
    }
}

#[derive(Serialize)]
struct CanonicalObserve<'a> {
    format: &'static str,
    observe: &'a TaskExecutionRecord,
}

#[derive(Serialize)]
struct CanonicalDefinition<'a> {
    format: &'static str,
    #[serde(rename = "type")]
    resource_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    effect_key: Option<&'a str>,
    observe: &'a TaskExecutionRecord,
    apply: &'a TaskApplyRecord,
    removal: &'a TaskRemovalRecord,
}

fn digest(value: &impl Serialize) -> String {
    let bytes =
        serde_json_canonicalizer::to_vec(value).expect("closed task record is serializable");
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn manifest_hash(manifest: &TaskArtifactManifestRecord) -> String {
    digest(manifest)
}

fn observe_hash(observe: &TaskExecutionRecord) -> String {
    digest(&CanonicalObserve {
        format: "loadout.task-observe.v1",
        observe,
    })
}

fn normalized_environment_config(value: &str) -> bool {
    ResolvedPath::new(value)
        .ok()
        .and_then(|path| {
            path.as_path()
                .to_str()
                .map(|normalized| normalized == value)
        })
        .unwrap_or(false)
}

pub(super) fn definition_hash(
    manifest: &TaskArtifactManifestRecord,
    effect_key: Option<&str>,
) -> String {
    digest(&CanonicalDefinition {
        format: "loadout.resolved-task.v1",
        resource_type: "task",
        effect_key,
        observe: &manifest.observe,
        apply: &manifest.apply,
        removal: &manifest.removal,
    })
}

fn observation(
    source: TaskObservationSourceRecord,
    result: TaskObservationResultRecord,
) -> TaskConditionRecord {
    TaskConditionRecord::TaskObservation { source, result }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn execution() -> TaskExecutionRecord {
        TaskExecutionRecord {
            run: TaskRunRecord::Process(TaskProcessRecord {
                executable: "task-test".into(),
                arguments: Vec::new(),
            }),
            working_directory: std::env::current_dir().unwrap().to_str().unwrap().into(),
            inherit_env: Vec::new(),
            stdin: TaskStdinRecord::Closed,
            timeout_seconds: Some(15),
        }
    }

    fn manifest() -> TaskArtifactManifestRecord {
        TaskArtifactManifestRecord {
            format: "loadout.task-artifact.v1".into(),
            observe: execution(),
            apply: TaskApplyRecord {
                execution: TaskExecutionRecord {
                    timeout_seconds: None,
                    ..execution()
                },
                capture: Some(BTreeMap::from([(
                    "token".into(),
                    TaskCaptureRecord {
                        source: TaskCaptureSourceRecord::StdoutJson,
                        pointer: "/token".into(),
                        value_type: TaskCaptureTypeRecord::String,
                        secret: false,
                        max_bytes: Some(8),
                    },
                )])),
            },
            removal: TaskRemovalRecord::Persistent,
            files: Vec::new(),
        }
    }

    fn action(manifest: &TaskArtifactManifestRecord) -> TaskActionRecord {
        let hash = manifest_hash(manifest);
        let artifact = TaskArtifactReference {
            path: format!("resources/root/item/sha256-{}", &hash[7..]),
            hash,
        };
        TaskActionRecord {
            kind: TaskActionKindRecord::Run,
            resource_id: "root/item".into(),
            environment_config: execution().working_directory,
            definition_hash: definition_hash(manifest, Some("key")),
            old_definition_hash: None,
            old_effect: None,
            final_effect: Some(TaskEffectTemplate {
                kind: TaskEffectKind::Task,
                environment_config: std::env::current_dir().unwrap().to_str().unwrap().into(),
                observe_hash: observe_hash(&manifest.observe),
                observe: manifest.observe.clone(),
                effect_key: Some("key".into()),
                artifact: artifact.clone(),
                removal: removal_mode(&manifest.removal),
            }),
            artifact,
            update_artifact: None,
            update_prerequisites: None,
            execution: Some(manifest.apply.execution.clone()),
            capture: manifest.apply.capture.clone(),
            precondition: observation(
                TaskObservationSourceRecord::Desired,
                TaskObservationResultRecord::Unsatisfied,
            ),
            postcondition: observation(
                TaskObservationSourceRecord::Desired,
                TaskObservationResultRecord::Satisfied,
            ),
            launch_attempted: false,
            verified_outcome: None,
            status: TaskActionStatusRecord::Pending,
        }
    }

    #[test]
    fn run_progress_requires_a_durable_outcome_before_known_changes() {
        let manifest = manifest();
        let mut action = action(&manifest);
        action.validate(&manifest).unwrap();
        assert_eq!(action.commit_success(), Err(TaskRecordError::Transition));
        action.mark_running().unwrap();
        action.mark_launch_attempted().unwrap();
        assert_eq!(action.commit_success(), Err(TaskRecordError::Transition));
        action
            .record_verified_outcome(
                TaskVerifiedOutcome {
                    exit_code: 0,
                    post_observation: TaskPostObservation::Satisfied,
                    managed_data: BTreeMap::from([("token".into(), Value::String("abc".into()))]),
                },
                &manifest,
            )
            .unwrap();
        let known = action.commit_success().unwrap().unwrap();
        known.validate("root/item", &manifest).unwrap();
        action.validate(&manifest).unwrap();
        assert_eq!(known.effect.managed_data["token"], "abc");
    }

    #[test]
    fn adopted_known_rejects_an_artifact_whose_apply_declares_capture() {
        let manifest = manifest();
        let mut record = action(&manifest);
        record.mark_running().unwrap();
        record.mark_launch_attempted().unwrap();
        record
            .record_verified_outcome(
                TaskVerifiedOutcome {
                    exit_code: 0,
                    post_observation: TaskPostObservation::Satisfied,
                    managed_data: BTreeMap::from([("token".into(), Value::String("abc".into()))]),
                },
                &manifest,
            )
            .unwrap();
        let mut known = record.commit_success().unwrap().unwrap();
        known.effect.origin = TaskKnownOrigin::Adoption;
        assert!(known.validate_without_manifest("root/item").is_err());
        known.effect.managed_data.clear();
        assert!(known.validate_without_manifest("root/item").is_ok());
        assert_eq!(
            known.validate("root/item", &manifest),
            Err(TaskRecordError::ManagedData)
        );
    }

    #[test]
    fn repeated_run_keeps_old_effect_with_its_own_artifact() {
        let old_manifest = manifest();
        let mut old_action = action(&old_manifest);
        old_action.mark_running().unwrap();
        old_action.mark_launch_attempted().unwrap();
        old_action
            .record_verified_outcome(
                TaskVerifiedOutcome {
                    exit_code: 0,
                    post_observation: TaskPostObservation::Satisfied,
                    managed_data: BTreeMap::from([("token".into(), Value::String("abc".into()))]),
                },
                &old_manifest,
            )
            .unwrap();
        let old_known = old_action.commit_success().unwrap().unwrap();
        let mut new_manifest = old_manifest.clone();
        new_manifest.apply.execution.timeout_seconds = Some(20);
        let mut repeated = action(&new_manifest);
        repeated.old_definition_hash = Some(old_known.definition_hash.clone());
        repeated.old_effect = Some(old_known.effect.clone());
        assert_ne!(repeated.artifact, old_known.effect.artifact);
        repeated.validate(&new_manifest).unwrap();
        old_known.validate("root/item", &old_manifest).unwrap();
    }

    #[test]
    fn nonnormalized_environment_id_is_invalid_in_action_and_known() {
        let manifest = manifest();
        let mut record = action(&manifest);
        let normalized = record.environment_config.clone();
        let nonnormalized = format!("{normalized}/./config.yaml");
        record.environment_config = nonnormalized.clone();
        record.final_effect.as_mut().unwrap().environment_config = nonnormalized.clone();
        assert!(record.validate(&manifest).is_err());

        let mut known_action = action(&manifest);
        known_action.mark_running().unwrap();
        known_action.mark_launch_attempted().unwrap();
        known_action
            .record_verified_outcome(
                TaskVerifiedOutcome {
                    exit_code: 0,
                    post_observation: TaskPostObservation::Satisfied,
                    managed_data: BTreeMap::from([("token".into(), Value::String("abc".into()))]),
                },
                &manifest,
            )
            .unwrap();
        let mut known = known_action.commit_success().unwrap().unwrap();
        known.effect.environment_config = nonnormalized;
        assert!(known.validate("root/item", &manifest).is_err());
    }

    #[test]
    fn uncertain_action_cannot_be_relaunched_or_committed() {
        let manifest = manifest();
        let mut action = action(&manifest);
        action.mark_running().unwrap();
        action.mark_launch_attempted().unwrap();
        action.mark_uncertain().unwrap();
        action.validate(&manifest).unwrap();
        assert_eq!(
            action.mark_launch_attempted(),
            Err(TaskRecordError::Transition)
        );
        assert_eq!(action.commit_success(), Err(TaskRecordError::Transition));
    }

    #[test]
    fn rejected_capture_and_postcondition_retain_running_record() {
        let manifest = manifest();
        let mut action = action(&manifest);
        action.mark_running().unwrap();
        action.mark_launch_attempted().unwrap();
        for data in [
            BTreeMap::new(),
            BTreeMap::from([("token".into(), Value::String("123456789".into()))]),
        ] {
            assert_eq!(
                action.record_verified_outcome(
                    TaskVerifiedOutcome {
                        exit_code: 0,
                        post_observation: TaskPostObservation::Satisfied,
                        managed_data: data,
                    },
                    &manifest
                ),
                Err(TaskRecordError::ActionProgress)
            );
        }
        assert!(action.verified_outcome.is_none());
        assert_eq!(action.status, TaskActionStatusRecord::Running);
    }

    #[test]
    fn closed_wire_rejects_missing_and_null_progress_fields() {
        let manifest = manifest();
        let action = action(&manifest);
        let mut value = serde_json::to_value(action).unwrap();
        value.as_object_mut().unwrap().remove("verified_outcome");
        assert!(serde_json::from_value::<TaskActionRecord>(value.clone()).is_err());
        value
            .as_object_mut()
            .unwrap()
            .insert("verified_outcome".into(), Value::Null);
        value
            .as_object_mut()
            .unwrap()
            .insert("capture".into(), Value::Null);
        assert!(serde_json::from_value::<TaskActionRecord>(value).is_err());
    }

    #[test]
    fn reference_and_manifest_shape_are_exact() {
        let mut modified_manifest = manifest();
        assert!(modified_manifest.validate().is_ok());
        modified_manifest.files.push(TaskArtifactFileRecord {
            role: TaskArtifactRoleRecord::Apply,
            path: "extra".into(),
            hash: "sha256:0000000000000000000000000000000000000000000000000000000000000000".into(),
        });
        assert_eq!(
            modified_manifest.validate(),
            Err(TaskRecordError::ArtifactManifest)
        );
        let mut action = action(&manifest());
        action.artifact.path.push_str("/extra");
        assert_eq!(
            action.validate(&manifest()),
            Err(TaskRecordError::ArtifactReference)
        );
    }

    #[test]
    fn release_commits_without_a_launch_or_outcome() {
        let manifest = manifest();
        let mut run = action(&manifest);
        run.mark_running().unwrap();
        run.mark_launch_attempted().unwrap();
        run.record_verified_outcome(
            TaskVerifiedOutcome {
                exit_code: 0,
                post_observation: TaskPostObservation::Satisfied,
                managed_data: BTreeMap::from([("token".into(), Value::String("abc".into()))]),
            },
            &manifest,
        )
        .unwrap();
        let known = run.commit_success().unwrap().unwrap();
        let mut release = TaskActionRecord {
            kind: TaskActionKindRecord::Release,
            old_definition_hash: Some(known.definition_hash.clone()),
            old_effect: Some(known.effect),
            final_effect: None,
            update_artifact: None,
            update_prerequisites: None,
            execution: None,
            capture: None,
            precondition: observation(
                TaskObservationSourceRecord::Old,
                TaskObservationResultRecord::Satisfied,
            ),
            postcondition: TaskConditionRecord::KnownAbsent,
            launch_attempted: false,
            verified_outcome: None,
            status: TaskActionStatusRecord::Pending,
            ..action(&manifest)
        };
        release.validate(&manifest).unwrap();
        release.mark_running().unwrap();
        assert_eq!(
            release.mark_launch_attempted(),
            Err(TaskRecordError::Transition)
        );
        assert_eq!(release.commit_success(), Ok(None));
        release.validate(&manifest).unwrap();
        assert_eq!(release.expected_success_known(), Ok(None));
    }

    #[test]
    fn a_changed_manifest_cannot_validate_a_known_effect() {
        let manifest = manifest();
        let mut action = action(&manifest);
        action.mark_running().unwrap();
        action.mark_launch_attempted().unwrap();
        action
            .record_verified_outcome(
                TaskVerifiedOutcome {
                    exit_code: 0,
                    post_observation: TaskPostObservation::Satisfied,
                    managed_data: BTreeMap::from([("token".into(), Value::String("abc".into()))]),
                },
                &manifest,
            )
            .unwrap();
        let known = action.commit_success().unwrap().unwrap();
        let mut changed = manifest.clone();
        changed.apply.execution.run = TaskRunRecord::Process(TaskProcessRecord {
            executable: "changed".into(),
            arguments: Vec::new(),
        });
        assert!(known.validate("root/item", &changed).is_err());
    }

    #[test]
    fn removal_references_only_a_declared_captured_string() {
        let mut manifest = manifest();
        let mut removal_execution = TaskExecutionRecord {
            timeout_seconds: None,
            ..execution()
        };
        removal_execution.run = TaskRunRecord::Process(TaskProcessRecord {
            executable: "task-remove".into(),
            arguments: vec![TaskArgumentRecord::ManagedData(TaskManagedDataReference {
                managed_data: "token".into(),
            })],
        });
        manifest.removal = TaskRemovalRecord::Remove {
            execution: Box::new(removal_execution.clone()),
        };
        manifest.validate().unwrap();
        let run = action(&manifest);
        let old = TaskKnownEffect {
            kind: TaskEffectKind::Task,
            environment_config: run.environment_config.clone(),
            observe_hash: observe_hash(&manifest.observe),
            observe: Some(manifest.observe.clone()),
            effect_key: Some("key".into()),
            artifact: run.artifact.clone(),
            removal: TaskRemovalModeRecord::Remove,
            managed_data: BTreeMap::from([("token".into(), Value::String("abc".into()))]),
            origin: TaskKnownOrigin::Execution,
            resolution_id: None,
        };
        let mut remove = TaskActionRecord {
            kind: TaskActionKindRecord::Remove,
            old_definition_hash: Some(run.definition_hash.clone()),
            old_effect: Some(old),
            final_effect: None,
            update_artifact: None,
            update_prerequisites: None,
            execution: Some(removal_execution),
            capture: None,
            precondition: observation(
                TaskObservationSourceRecord::Old,
                TaskObservationResultRecord::Satisfied,
            ),
            postcondition: observation(
                TaskObservationSourceRecord::Old,
                TaskObservationResultRecord::Unsatisfied,
            ),
            ..run
        };
        remove.validate(&manifest).unwrap();
        remove.mark_running().unwrap();
        remove.mark_launch_attempted().unwrap();
        remove
            .record_verified_outcome(
                TaskVerifiedOutcome {
                    exit_code: 0,
                    post_observation: TaskPostObservation::Unsatisfied,
                    managed_data: BTreeMap::new(),
                },
                &manifest,
            )
            .unwrap();
        assert_eq!(remove.commit_success(), Ok(None));
        remove.validate(&manifest).unwrap();
        if let TaskRemovalRecord::Remove { execution } = &mut manifest.removal
            && let TaskRunRecord::Process(process) = &mut execution.run
        {
            process.arguments[0] = TaskArgumentRecord::ManagedData(TaskManagedDataReference {
                managed_data: "unknown".into(),
            });
        }
        assert_eq!(manifest.validate(), Err(TaskRecordError::ArtifactManifest));
    }
}
