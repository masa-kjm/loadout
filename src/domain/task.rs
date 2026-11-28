//! Normalized task definitions independent of declaration syntax and process launch.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::domain::hashes::DefinitionHash;
use crate::domain::ids::FullyQualifiedResourceId;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedTask {
    resource_id: FullyQualifiedResourceId,
    effect_key: Option<String>,
    observe: TaskExecution,
    apply: TaskApply,
    removal: TaskRemoval,
}

impl ResolvedTask {
    pub(crate) fn new(
        resource_id: FullyQualifiedResourceId,
        effect_key: Option<String>,
        observe: TaskExecution,
        apply: TaskApply,
        removal: TaskRemoval,
    ) -> Self {
        Self {
            resource_id,
            effect_key,
            observe,
            apply,
            removal,
        }
    }

    pub(crate) fn resource_id(&self) -> &FullyQualifiedResourceId {
        &self.resource_id
    }
    pub(crate) fn effect_key(&self) -> Option<&str> {
        self.effect_key.as_deref()
    }
    pub(crate) fn observe(&self) -> &TaskExecution {
        &self.observe
    }
    pub(crate) fn apply(&self) -> &TaskApply {
        &self.apply
    }
    pub(crate) fn removal(&self) -> &TaskRemoval {
        &self.removal
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskRun {
    Process(TaskProcess),
    Shell(TaskShell),
    Script(TaskScript),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct TaskProcess {
    pub(crate) executable: String,
    pub(crate) arguments: Vec<TaskArgument>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct TaskShell {
    pub(crate) executable: String,
    pub(crate) arguments: Vec<String>,
    pub(crate) command: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct TaskScript {
    pub(crate) source: PinnedTaskFile,
    pub(crate) helpers: Vec<PinnedTaskFile>,
    pub(crate) interpreter: TaskInterpreter,
    pub(crate) arguments: Vec<TaskArgument>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct PinnedTaskFile {
    pub(crate) path: String,
    pub(crate) hash: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct TaskInterpreter {
    pub(crate) executable: String,
    pub(crate) arguments: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub(crate) enum TaskArgument {
    Literal(String),
    ManagedData { managed_data: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskStdin {
    Closed,
    Inherit,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct TaskExecution {
    pub(crate) run: TaskRun,
    pub(crate) working_directory: String,
    pub(crate) inherit_env: Vec<String>,
    pub(crate) stdin: TaskStdin,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) timeout_seconds: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct TaskApply {
    pub(crate) execution: TaskExecution,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) capture: Option<BTreeMap<String, TaskCaptureField>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum TaskRemoval {
    Persistent,
    Remove { execution: Box<TaskExecution> },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct TaskCaptureField {
    pub(crate) source: TaskCaptureSource,
    pub(crate) pointer: String,
    #[serde(rename = "type")]
    pub(crate) value_type: TaskCaptureType,
    pub(crate) secret: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_bytes: Option<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskCaptureSource {
    StdoutJson,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskCaptureType {
    String,
    Integer,
    Boolean,
}

/// Typed observation result; process output is deliberately kept outside state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TaskActual {
    Satisfied,
    Unsatisfied,
    Unobserved,
    InspectionError(TaskInspectionError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TaskInspectionError {
    Conflict,
    CommandError,
    Unavailable,
    Timeout,
}

/// A prevalidated historical task fact supplied to pure planning until state schema 7 owns its codec.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct KnownTask {
    pub(crate) resource_id: FullyQualifiedResourceId,
    pub(crate) definition_hash: DefinitionHash,
    pub(crate) effect_key: Option<String>,
    pub(crate) observe: TaskExecution,
    pub(crate) removal: TaskRemoval,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum TaskObservationSource {
    Desired,
    Old,
}

/// Observations are keyed by both identity and old/desired source so changed definitions cannot substitute for old evidence.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct TaskActualState {
    values: BTreeMap<(FullyQualifiedResourceId, TaskObservationSource), TaskActual>,
}

impl TaskActualState {
    pub(crate) fn insert(
        &mut self,
        id: FullyQualifiedResourceId,
        source: TaskObservationSource,
        actual: TaskActual,
    ) -> Result<(), TaskActualError> {
        if self.values.contains_key(&(id.clone(), source)) {
            return Err(TaskActualError::DuplicateObservation {
                resource_id: id,
                source,
            });
        }
        self.values.insert((id, source), actual);
        Ok(())
    }

    pub(crate) fn get(
        &self,
        id: &FullyQualifiedResourceId,
        source: TaskObservationSource,
    ) -> Option<TaskActual> {
        self.values.get(&(id.clone(), source)).copied()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TaskActualError {
    DuplicateObservation {
        resource_id: FullyQualifiedResourceId,
        source: TaskObservationSource,
    },
}
