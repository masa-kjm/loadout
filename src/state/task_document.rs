//! Schema-7 state containing task effects, mixed operations, and resolution history.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::domain::hashes::DesiredHash;
use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::known::{
    AppliedBarrier, AppliedLifecycleTopology, KnownState, TopologyAuthority,
    TopologyBarrierReplacement, TopologyDelta,
};
use crate::domain::plan::{ActionKind, ActionRole, PlannedActionGraph, PlannedResourceAction};
use crate::schema_generation::CURRENT_MANAGED_GENERATION;
use crate::state::codec::{
    PersistedKnownResource, PersistedOperationGraph, PersistedRecordedAction, PersistedTopology,
    PersistedTopologyDelta, decode_schema_version, delta_to_persisted, persisted_to_delta,
};
use crate::state::operation::{
    ActionId, ActionStatus, OperationId, OperationRecord, RecordedAction, RecordedKnownStateUpdate,
    apply_projected_facts, collect_barrier_ancestors, graph_cycle, is_current_role,
    is_sorted_unique, stage_id_is_canonical, stage_root, topology_belongs_to_node,
};
use crate::state::task_artifact::{ArtifactReference, verify_task_artifact};
use crate::state::task_record::{
    TaskActionKindRecord, TaskActionRecord, TaskActionStatusRecord, TaskArtifactManifestRecord,
    TaskKnownEffect, TaskKnownMember, TaskKnownOrigin,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
enum ResourceMember {
    File(PersistedKnownResource),
    Task(Box<TaskKnownMember>),
}

/// The internal reader accepts task facts only after their complete bundle is verified.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskStateDocument {
    schema_version: u32,
    resources: BTreeMap<String, ResourceMember>,
    applied_lifecycle_topology: PersistedTopology,
    #[serde(deserialize_with = "crate::strict_json::required_nullable")]
    active_operation: Option<TaskOperationDocument>,
    manual_resolutions: Vec<ManualResolutionRecord>,
}

fn check_task_schema(bytes: &[u8]) -> Result<(), TaskDocumentError> {
    let actual = decode_schema_version(bytes)
        .map_err(|error| TaskDocumentError::Decode(error.to_string()))?;
    if actual != CURRENT_MANAGED_GENERATION {
        return Err(TaskDocumentError::UnsupportedSchema { actual });
    }
    crate::strict_json::reject_duplicate_keys(bytes)
        .map_err(|error| TaskDocumentError::Decode(error.to_string()))?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ResolutionChoice {
    Applied,
    Removed,
    ForgetKnown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResolutionInspectionError {
    CommandError,
    Timeout,
    Conflict,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResolutionUnavailableReason {
    MissingOldObserve,
    MissingArtifact,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ResolutionObservation {
    Satisfied,
    Unsatisfied,
    Unobserved,
    InspectionError { reason: ResolutionInspectionError },
    Unavailable { reason: ResolutionUnavailableReason },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ResolutionKnownDelta {
    resource_id: String,
    #[serde(deserialize_with = "crate::strict_json::required_nullable")]
    before: Option<TaskKnownMember>,
    #[serde(deserialize_with = "crate::strict_json::required_nullable")]
    after: Option<TaskKnownMember>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ManualResolutionRecord {
    id: String,
    operation_id: String,
    action_id: String,
    resource_id: String,
    choice: ResolutionChoice,
    observation: ResolutionObservation,
    origin: ResolutionOrigin,
    known_delta: ResolutionKnownDelta,
    topology_delta: PersistedTopologyDelta,
    resolution_context: ResolutionContext,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ResolutionContext {
    operation_before: TaskOperationDocument,
    operation_after: TaskOperationDocument,
    topology_before: PersistedTopology,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ResolutionOrigin {
    UserJudgment,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskOperationDocument {
    id: String,
    desired_hash: String,
    pub(crate) actions: BTreeMap<String, RecordedMember>,
    schedule: Vec<String>,
    skip_reasons: BTreeMap<String, TaskSkipReason>,
    graph: PersistedOperationGraph,
}

pub(crate) struct TaskOperationActionSummary {
    pub(crate) id: String,
    pub(crate) resource_id: String,
    pub(crate) kind: ActionKind,
    pub(crate) status: TaskActionStatusRecord,
    pub(crate) target_path: Option<crate::domain::paths::ResolvedPath>,
    pub(crate) skip_reason: Option<TaskSkipReason>,
}

impl From<ActionStatus> for TaskActionStatusRecord {
    fn from(status: ActionStatus) -> Self {
        match status {
            ActionStatus::Pending => Self::Pending,
            ActionStatus::Running => Self::Running,
            ActionStatus::Succeeded => Self::Succeeded,
            ActionStatus::Failed => Self::Failed,
            ActionStatus::Skipped => Self::Skipped,
            ActionStatus::Uncertain => Self::Uncertain,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum RecordedMember {
    File(Box<PersistedRecordedAction>),
    Task(Box<TaskActionRecord>),
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum TaskSkipReason {
    Dependency { blocking_action_id: String },
    GlobalAbort { initiating_action_id: String },
}

impl RecordedMember {
    pub(crate) fn terminal_file(&self) -> bool {
        match self {
            Self::File(action) => action
                .as_ref()
                .clone()
                .into_action()
                .is_ok_and(|action| action.status().closes_operation()),
            Self::Task(_) => false,
        }
    }

    pub(crate) fn task(&self) -> Option<&TaskActionRecord> {
        match self {
            Self::Task(action) => Some(action),
            Self::File(_) => None,
        }
    }
    pub(crate) fn task_mut(&mut self) -> Option<&mut TaskActionRecord> {
        match self {
            Self::Task(action) => Some(action),
            Self::File(_) => None,
        }
    }
}

#[derive(Debug)]
pub(crate) enum TaskDocumentError {
    Invalid(&'static str),
    UnsupportedSchema { actual: u32 },
    Decode(String),
    Repository(String),
}

impl std::fmt::Display for TaskDocumentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) => formatter.write_str(message),
            Self::UnsupportedSchema { actual } => {
                write!(formatter, "unsupported task state schema {actual}")
            }
            Self::Decode(message) => formatter.write_str(message),
            Self::Repository(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for TaskDocumentError {}

fn invalid(message: &'static str) -> TaskDocumentError {
    TaskDocumentError::Invalid(message)
}

fn apply_file_known_update(
    known: KnownState,
    update: RecordedKnownStateUpdate,
) -> Result<KnownState, TaskDocumentError> {
    let next = match update {
        RecordedKnownStateUpdate::Upsert(value) => known.with_upserted(value),
        RecordedKnownStateUpdate::UpsertCopy(value) => known.with_upserted_copy(value),
        RecordedKnownStateUpdate::RemoveExpected(value) => known.with_removed(&value),
        RecordedKnownStateUpdate::RemoveExpectedCopy(value) => known.with_removed_copy(&value),
        RecordedKnownStateUpdate::RemoveMissing { resource_id } => {
            known.with_missing_resource_removed(&resource_id)
        }
        RecordedKnownStateUpdate::ReplaceIdentity {
            old_resource,
            new_resource,
        } => known.with_replaced_identity(&old_resource, new_resource),
        RecordedKnownStateUpdate::UpsertDirectoryLink(value) => {
            known.with_upserted_directory_link(value)
        }
        RecordedKnownStateUpdate::RemoveExpectedDirectoryLink(value) => {
            known.with_removed_directory_link(&value)
        }
        RecordedKnownStateUpdate::ReplaceDirectoryIdentity {
            old_resource,
            new_resource,
        } => known.with_replaced_directory_identity(&old_resource, new_resource),
        RecordedKnownStateUpdate::ReplaceDirectoryIdentityById {
            old_resource_id,
            new_resource,
        } => known.with_directory_identity_replaced_by_id(&old_resource_id, new_resource),
    };
    next.map_err(|_| invalid("file Known update differs from recorded premise"))
}

fn file_update_touches_task_known(
    update: &RecordedKnownStateUpdate,
    task_ids: &BTreeSet<&str>,
) -> bool {
    let contains = |id: &FullyQualifiedResourceId| task_ids.contains(id.as_str());
    match update {
        RecordedKnownStateUpdate::Upsert(value)
        | RecordedKnownStateUpdate::RemoveExpected(value) => contains(value.resource_id()),
        RecordedKnownStateUpdate::UpsertCopy(value)
        | RecordedKnownStateUpdate::RemoveExpectedCopy(value) => contains(value.resource_id()),
        RecordedKnownStateUpdate::RemoveMissing { resource_id } => contains(resource_id),
        RecordedKnownStateUpdate::ReplaceIdentity {
            old_resource,
            new_resource,
        } => contains(old_resource.resource_id()) || contains(new_resource.resource_id()),
        RecordedKnownStateUpdate::UpsertDirectoryLink(value)
        | RecordedKnownStateUpdate::RemoveExpectedDirectoryLink(value) => {
            contains(value.resource_id())
        }
        RecordedKnownStateUpdate::ReplaceDirectoryIdentity {
            old_resource,
            new_resource,
        } => contains(old_resource.resource_id()) || contains(new_resource.resource_id()),
        RecordedKnownStateUpdate::ReplaceDirectoryIdentityById {
            old_resource_id,
            new_resource,
        } => contains(old_resource_id) || contains(new_resource.resource_id()),
    }
}

impl TaskStateDocument {
    fn artifact_references(&self) -> BTreeSet<(String, String, String)> {
        let mut references = BTreeSet::new();
        for (id, member) in &self.resources {
            if let ResourceMember::Task(member) = member {
                references.insert((
                    id.clone(),
                    member.effect.artifact.hash.clone(),
                    member.effect.artifact.path.clone(),
                ));
            }
        }
        if let Some(operation) = &self.active_operation {
            for action in operation.actions.values().filter_map(RecordedMember::task) {
                references.insert((
                    action.resource_id.clone(),
                    action.artifact.hash.clone(),
                    action.artifact.path.clone(),
                ));
                if let Some(old) = &action.old_effect {
                    references.insert((
                        action.resource_id.clone(),
                        old.artifact.hash.clone(),
                        old.artifact.path.clone(),
                    ));
                }
                if let Some(final_effect) = &action.final_effect {
                    references.insert((
                        action.resource_id.clone(),
                        final_effect.artifact.hash.clone(),
                        final_effect.artifact.path.clone(),
                    ));
                }
            }
        }
        references
    }

    fn empty() -> Self {
        Self {
            schema_version: 7,
            resources: BTreeMap::new(),
            applied_lifecycle_topology: PersistedTopology::from_topology(
                &AppliedLifecycleTopology::default(),
            ),
            active_operation: None,
            manual_resolutions: Vec::new(),
        }
    }

    pub(crate) fn decode(bytes: &[u8], state_directory: &Path) -> Result<Self, TaskDocumentError> {
        check_task_schema(bytes)?;
        let document: Self = serde_json::from_slice(bytes)
            .map_err(|error| TaskDocumentError::Decode(error.to_string()))?;
        document.validate(state_directory)?;
        Ok(document)
    }

    pub(crate) fn load(
        state_directory: &crate::domain::paths::ResolvedPath,
    ) -> Result<Self, TaskDocumentError> {
        let bytes = crate::state::repository::StateRepository::new(state_directory.clone())
            .read_task_source_unlocked()
            .map_err(|error| TaskDocumentError::Repository(error.to_string()))?;
        match bytes {
            Some(bytes) => Self::decode(&bytes, state_directory.as_path()),
            None => Ok(Self::empty()),
        }
    }

    pub(crate) fn read_for_resolution(
        state_directory: &crate::domain::paths::ResolvedPath,
        operation_id: &str,
        action_id: &str,
    ) -> Result<Self, TaskDocumentError> {
        let bytes = crate::state::repository::StateRepository::new(state_directory.clone())
            .read_task_source_unlocked()
            .map_err(|error| TaskDocumentError::Repository(error.to_string()))?
            .ok_or_else(|| invalid("state has no active operation"))?;
        check_task_schema(&bytes)?;
        let document: Self = serde_json::from_slice(&bytes)
            .map_err(|error| TaskDocumentError::Decode(error.to_string()))?;
        document.validate_for_resolution(state_directory.as_path(), operation_id, action_id)?;
        Ok(document)
    }

    pub(crate) fn snapshot_bytes(&self) -> Result<Vec<u8>, TaskDocumentError> {
        serde_json::to_vec(self).map_err(|error| TaskDocumentError::Decode(error.to_string()))
    }

    pub(crate) fn preview_resolution(
        &self,
        operation_id: &str,
        action_id: &str,
        choice: ResolutionChoice,
        observation: ResolutionObservation,
    ) -> Result<serde_json::Value, TaskDocumentError> {
        let mut candidate = self.clone();
        candidate.resolve_action(operation_id, action_id, choice, observation)?;
        let audit = candidate
            .manual_resolutions
            .last()
            .ok_or_else(|| invalid("resolution audit is absent"))?;
        serde_json::to_value(audit).map_err(|error| TaskDocumentError::Decode(error.to_string()))
    }

    pub(crate) fn encode(&self, state_directory: &Path) -> Result<Vec<u8>, TaskDocumentError> {
        self.validate(state_directory)?;
        serde_json::to_vec(self).map_err(|error| TaskDocumentError::Decode(error.to_string()))
    }

    pub(crate) fn operation(&self) -> Option<&TaskOperationDocument> {
        self.active_operation.as_ref()
    }

    pub(crate) fn topology(&self) -> Result<AppliedLifecycleTopology, TaskDocumentError> {
        self.applied_lifecycle_topology
            .clone()
            .into_topology()
            .map_err(|_| invalid("invalid applied topology"))
    }

    pub(crate) fn operation_mut(&mut self) -> Option<&mut TaskOperationDocument> {
        self.active_operation.as_mut()
    }

    pub(crate) fn task_known(&self, id: &str) -> Option<&TaskKnownMember> {
        match self.resources.get(id) {
            Some(ResourceMember::Task(member)) => Some(member),
            _ => None,
        }
    }

    pub(crate) fn contains_task_history(&self) -> bool {
        !self.manual_resolutions.is_empty()
            || self.task_known_entries().next().is_some()
            || self
                .operation()
                .is_some_and(|operation| operation.task_actions().next().is_some())
    }

    pub(crate) fn task_known_entries(&self) -> impl Iterator<Item = (&str, &TaskKnownMember)> {
        self.resources
            .iter()
            .filter_map(|(id, member)| match member {
                ResourceMember::Task(member) => Some((id.as_str(), member.as_ref())),
                ResourceMember::File(_) => None,
            })
    }

    pub(crate) fn file_known(&self) -> Result<KnownState, TaskDocumentError> {
        let resources = self
            .resources
            .iter()
            .filter_map(|(id, member)| match member {
                ResourceMember::File(member) => Some((id, member)),
                ResourceMember::Task(_) => None,
            })
            .map(|(id, member)| {
                member
                    .clone()
                    .into_known(id.clone())
                    .map_err(|_| invalid("invalid file Known member"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(KnownState::new(resources)
            .map_err(|_| invalid("duplicate file Known target"))?
            .with_topology(self.topology()?))
    }

    pub(crate) fn observation_unavailable_reason(
        &self,
        state_directory: &crate::domain::paths::ResolvedPath,
        action_id: &str,
    ) -> Option<ResolutionUnavailableReason> {
        let action = self.active_operation.as_ref()?.task_action(action_id)?;
        if action
            .old_effect
            .as_ref()
            .is_some_and(|old| old.observe.is_none())
        {
            return Some(ResolutionUnavailableReason::MissingOldObserve);
        }
        let reference = if action.kind == TaskActionKindRecord::Run {
            &action.artifact
        } else {
            &action.old_effect.as_ref()?.artifact
        };
        let resource_id = FullyQualifiedResourceId::parse(&action.resource_id).ok()?;
        if reference.validate(&action.resource_id).is_err() {
            return None;
        }
        let path = state_directory.as_path().join(&reference.path);
        if std::fs::symlink_metadata(path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return Some(ResolutionUnavailableReason::MissingArtifact);
        }
        if verify_task_artifact(state_directory.as_path(), &resource_id, reference).is_err() {
            return None;
        }
        None
    }

    pub(crate) fn artifact_state_for_resolution(
        &self,
        state_directory: &crate::domain::paths::ResolvedPath,
        action_id: &str,
        old: bool,
    ) -> Result<&'static str, TaskDocumentError> {
        let action = self
            .active_operation
            .as_ref()
            .and_then(|operation| operation.task_action(action_id))
            .ok_or_else(|| invalid("resolution action is absent"))?;
        let reference = if old {
            action.old_effect.as_ref().map(|effect| &effect.artifact)
        } else {
            action.final_effect.as_ref().map(|effect| &effect.artifact)
        };
        let Some(reference) = reference else {
            return Ok("not-recorded");
        };
        if physically_missing_artifact(state_directory.as_path(), &action.resource_id, reference) {
            return Ok("missing");
        }
        let id = FullyQualifiedResourceId::parse(&action.resource_id)
            .map_err(|_| invalid("invalid resolution resource ID"))?;
        verified_manifest(state_directory.as_path(), &id, reference)?;
        Ok("valid")
    }

    pub(crate) fn set_task_known(
        &mut self,
        id: &str,
        member: Option<TaskKnownMember>,
    ) -> Result<(), TaskDocumentError> {
        FullyQualifiedResourceId::parse(id).map_err(|_| invalid("invalid task resource ID"))?;
        match member {
            Some(member) => {
                if matches!(self.resources.get(id), Some(ResourceMember::File(_))) {
                    return Err(invalid("task identity collides with file Known"));
                }
                self.resources
                    .insert(id.to_owned(), ResourceMember::Task(Box::new(member)));
            }
            None => {
                if matches!(self.resources.get(id), Some(ResourceMember::Task(_))) {
                    self.resources.remove(id);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn set_operation(
        &mut self,
        operation: TaskOperationDocument,
    ) -> Result<(), TaskDocumentError> {
        if self.active_operation.is_some() {
            return Err(invalid("active operation already exists"));
        }
        self.active_operation = Some(operation);
        Ok(())
    }

    /// Commits one durable task outcome with its exact graph delta and Known update.
    pub(crate) fn commit_task_success(&mut self, action_id: &str) -> Result<(), TaskDocumentError> {
        let operation = self
            .active_operation
            .as_ref()
            .ok_or_else(|| invalid("no active operation"))?;
        let graph = operation.graph()?;
        let node = graph
            .actions
            .iter()
            .find(|node| node.id == action_id)
            .ok_or_else(|| invalid("task graph action is absent"))?;
        let action = operation
            .actions
            .get(action_id)
            .and_then(RecordedMember::task)
            .ok_or_else(|| invalid("task action is absent"))?;
        let resource_id = action.resource_id.clone();
        let mut committed = action.clone();
        let update = committed
            .commit_success()
            .map_err(|_| invalid("task success is not verified"))?;
        let current = self
            .applied_lifecycle_topology
            .clone()
            .into_topology()
            .map_err(|_| invalid("invalid applied topology"))?;
        let next = current
            .transition(&node.topology_authority, &node.topology_delta)
            .map_err(|_| invalid("task topology delta cannot commit"))?;
        self.set_task_known(&resource_id, update)?;
        self.applied_lifecycle_topology = PersistedTopology::from_topology(&next);
        self.active_operation
            .as_mut()
            .expect("operation was checked")
            .actions
            .insert(
                action_id.to_owned(),
                RecordedMember::Task(Box::new(committed)),
            );
        Ok(())
    }

    fn change_file_action(
        &mut self,
        action_id: &str,
        transition: impl FnOnce(
            &mut RecordedAction,
        ) -> Result<(), crate::state::operation::OperationRecordError>,
    ) -> Result<(), TaskDocumentError> {
        let member = self
            .active_operation
            .as_mut()
            .ok_or_else(|| invalid("no active operation"))?
            .actions
            .get_mut(action_id)
            .ok_or_else(|| invalid("file action is absent"))?;
        let RecordedMember::File(wire) = member else {
            return Err(invalid("action is not a file action"));
        };
        let mut action = wire
            .as_ref()
            .clone()
            .into_action()
            .map_err(|_| invalid("invalid recorded file action"))?;
        transition(&mut action).map_err(|_| invalid("invalid file action transition"))?;
        **wire = PersistedRecordedAction::from_action(&action)
            .map_err(|_| invalid("cannot encode recorded file action"))?;
        Ok(())
    }

    pub(crate) fn mark_file_running(&mut self, action_id: &str) -> Result<(), TaskDocumentError> {
        self.change_file_action(action_id, RecordedAction::mark_running)
    }

    pub(crate) fn mark_file_temporary_staged(
        &mut self,
        action_id: &str,
    ) -> Result<(), TaskDocumentError> {
        self.change_file_action(action_id, RecordedAction::mark_temporary_staged)
    }

    pub(crate) fn mark_file_publication_attempted(
        &mut self,
        action_id: &str,
    ) -> Result<(), TaskDocumentError> {
        self.change_file_action(action_id, RecordedAction::mark_publication_attempted)
    }

    pub(crate) fn mark_file_without_known(
        &mut self,
        action_id: &str,
        status: ActionStatus,
    ) -> Result<(), TaskDocumentError> {
        if !matches!(status, ActionStatus::Failed | ActionStatus::Uncertain) {
            return Err(invalid(
                "file transition requires failed or uncertain status",
            ));
        }
        self.change_file_action(action_id, |action| action.mark_without_known(status))
    }

    pub(crate) fn commit_file_success(&mut self, action_id: &str) -> Result<(), TaskDocumentError> {
        let operation = self
            .active_operation
            .as_ref()
            .ok_or_else(|| invalid("no active operation"))?;
        let graph = operation.graph()?;
        let node = graph
            .actions
            .iter()
            .find(|node| node.id == action_id)
            .ok_or_else(|| invalid("file graph action is absent"))?;
        let wire = operation
            .actions
            .get(action_id)
            .ok_or_else(|| invalid("file action is absent"))?;
        let RecordedMember::File(wire) = wire else {
            return Err(invalid("action is not a file action"));
        };
        let mut action = wire
            .as_ref()
            .clone()
            .into_action()
            .map_err(|_| invalid("invalid recorded file action"))?;
        let update = action
            .mark_succeeded()
            .map_err(|_| invalid("file success is not verified"))?;
        let task_ids = self
            .task_known_entries()
            .map(|(id, _)| id)
            .chain(
                operation
                    .task_actions()
                    .map(|action| action.resource_id.as_str()),
            )
            .collect::<BTreeSet<_>>();
        if file_update_touches_task_known(&update, &task_ids) {
            return Err(invalid("file action cannot change a task Known identity"));
        }
        let known = self.file_known()?;
        let known = apply_file_known_update(known, update)?;
        let next_topology = known
            .topology()
            .transition(&node.topology_authority, &node.topology_delta)
            .map_err(|_| invalid("file topology delta cannot commit"))?;
        self.resources
            .retain(|_, member| matches!(member, ResourceMember::Task(_)));
        for resource in known.resources() {
            if self.resources.contains_key(resource.resource_id().as_str()) {
                return Err(invalid("file Known would overwrite task Known"));
            }
            self.resources.insert(
                resource.resource_id().as_str().to_owned(),
                ResourceMember::File(
                    PersistedKnownResource::from_known(resource)
                        .map_err(|_| invalid("cannot encode file Known"))?,
                ),
            );
        }
        self.applied_lifecycle_topology = PersistedTopology::from_topology(&next_topology);
        let operation = self.active_operation.as_mut().expect("operation checked");
        operation.actions.insert(
            action_id.to_owned(),
            RecordedMember::File(Box::new(
                PersistedRecordedAction::from_action(&action)
                    .map_err(|_| invalid("cannot encode successful file action"))?,
            )),
        );
        Ok(())
    }

    pub(crate) fn close_operation(&mut self) -> Result<(), TaskDocumentError> {
        let operation = self
            .active_operation
            .as_ref()
            .ok_or_else(|| invalid("no active operation"))?;
        if !operation.all_actions_terminal() {
            return Err(invalid("task operation has unfinished actions"));
        }
        self.active_operation = None;
        Ok(())
    }

    fn resolve_action(
        &mut self,
        operation_id: &str,
        action_id: &str,
        choice: ResolutionChoice,
        observation: ResolutionObservation,
    ) -> Result<(), TaskDocumentError> {
        let mut digest = Sha256::new();
        digest.update(b"loadout.manual-resolution.v1\0");
        digest.update(operation_id.as_bytes());
        digest.update(b"\0");
        digest.update(action_id.as_bytes());
        let resolution_id = format!("resolution-{:x}", digest.finalize());
        self.resolve_action_with_id(operation_id, action_id, choice, observation, resolution_id)
    }

    fn resolve_action_with_id(
        &mut self,
        operation_id: &str,
        action_id: &str,
        choice: ResolutionChoice,
        observation: ResolutionObservation,
        resolution_id: String,
    ) -> Result<(), TaskDocumentError> {
        let operation = self
            .active_operation
            .as_ref()
            .ok_or_else(|| invalid("no active operation"))?;
        if operation.id != operation_id {
            return Err(invalid("resolution operation ID differs"));
        }
        let action = operation
            .task_action(action_id)
            .ok_or_else(|| invalid("resolution action is absent"))?
            .clone();
        if !matches!(
            action.status,
            TaskActionStatusRecord::Running | TaskActionStatusRecord::Uncertain
        ) {
            return Err(invalid("resolution action is not running or uncertain"));
        }
        let node = operation
            .graph()?
            .actions
            .into_iter()
            .find(|node| node.id == action_id)
            .ok_or_else(|| invalid("resolution action graph node is absent"))?;
        let before = self.task_known(&action.resource_id).cloned();
        if before
            .as_ref()
            .map(|member| (&member.definition_hash, &member.effect))
            != action
                .old_definition_hash
                .as_ref()
                .zip(action.old_effect.as_ref())
        {
            return Err(invalid("resolution old Known differs from action"));
        }
        if self
            .manual_resolutions
            .iter()
            .any(|audit| audit.id == resolution_id)
        {
            return Err(invalid("resolution ID already exists"));
        }
        let after = match choice {
            ResolutionChoice::Applied => {
                if action.kind != TaskActionKindRecord::Run {
                    return Err(invalid("applied requires run_task"));
                }
                let final_effect = action
                    .final_effect
                    .as_ref()
                    .ok_or_else(|| invalid("applied lacks final effect"))?;
                let managed_data = match (&action.capture, &action.verified_outcome) {
                    (Some(_), Some(outcome)) => outcome.managed_data.clone(),
                    (Some(_), None) => return Err(invalid("applied requires durable capture")),
                    (None, _) => BTreeMap::new(),
                };
                Some(TaskKnownMember {
                    definition_hash: action.definition_hash.clone(),
                    effect: TaskKnownEffect {
                        kind: final_effect.kind,
                        environment_config: final_effect.environment_config.clone(),
                        observe_hash: final_effect.observe_hash.clone(),
                        observe: Some(final_effect.observe.clone()),
                        effect_key: final_effect.effect_key.clone(),
                        artifact: final_effect.artifact.clone(),
                        removal: final_effect.removal.clone(),
                        managed_data,
                        origin: TaskKnownOrigin::ManualResolution,
                        resolution_id: Some(resolution_id.clone()),
                    },
                })
            }
            ResolutionChoice::Removed => {
                if action.kind != TaskActionKindRecord::Remove || before.is_none() {
                    return Err(invalid("removed requires remove_task and old Known"));
                }
                None
            }
            ResolutionChoice::ForgetKnown => None,
        };
        let current = self.topology()?;
        let (authority, delta) = if choice == ResolutionChoice::ForgetKnown {
            if before.is_some() {
                forget_topology_delta(&current, &action.resource_id)?
            } else {
                (TopologyAuthority::default(), TopologyDelta::default())
            }
        } else {
            (node.topology_authority.clone(), node.topology_delta.clone())
        };
        let next = current
            .transition(&authority, &delta)
            .map_err(|_| invalid("resolution topology delta cannot commit"))?;
        let mut operation_after = operation.clone();
        operation_after
            .task_action_mut(action_id)
            .expect("action checked")
            .status = TaskActionStatusRecord::Resolved;
        operation_after.skip_pending_after_action(action_id)?;
        let resolution_context = ResolutionContext {
            operation_before: operation.clone(),
            operation_after: operation_after.clone(),
            topology_before: self.applied_lifecycle_topology.clone(),
        };
        let audit = ManualResolutionRecord {
            id: resolution_id,
            operation_id: operation_id.to_owned(),
            action_id: action_id.to_owned(),
            resource_id: action.resource_id.clone(),
            choice,
            observation,
            origin: ResolutionOrigin::UserJudgment,
            known_delta: ResolutionKnownDelta {
                resource_id: action.resource_id.clone(),
                before,
                after: after.clone(),
            },
            topology_delta: delta_to_persisted(&delta),
            resolution_context,
        };
        self.set_task_known(&action.resource_id, after)?;
        self.applied_lifecycle_topology = PersistedTopology::from_topology(&next);
        self.active_operation =
            (!operation_after.all_actions_terminal()).then_some(operation_after);
        self.manual_resolutions.push(audit);
        Ok(())
    }

    fn validate_audit_contexts(&self, state_directory: &Path) -> Result<(), TaskDocumentError> {
        let mut prior = BTreeMap::<&str, &ManualResolutionRecord>::new();
        let mut prior_audits = BTreeMap::<&str, &ManualResolutionRecord>::new();
        let mut seen_resolutions = BTreeSet::new();
        for audit in &self.manual_resolutions {
            let context = &audit.resolution_context;
            let before = &context.operation_before;
            let graph = before.graph()?;
            if before.id != audit.operation_id
                || DesiredHash::parse(&before.desired_hash).is_err()
                || before.schedule != graph.schedule
                || before.actions.len() != graph.actions.len()
                || graph.schedule.iter().collect::<BTreeSet<_>>().len() != before.actions.len()
            {
                return Err(invalid("invalid historical resolution operation"));
            }
            validate_task_graph(&graph)?;
            before.validate_skip_reasons(&graph)?;
            validate_mixed_predecessor_status(before, &graph)?;
            validate_committed_topology(
                before,
                &graph,
                &context
                    .topology_before
                    .clone()
                    .into_topology()
                    .map_err(|_| invalid("invalid historical applied topology"))?,
                &self.manual_resolutions,
            )?;
            if let Some(previous) = prior.get(audit.operation_id.as_str()) {
                check_resolution_continuity(&previous.resolution_context.operation_after, before)?;
            }
            for node in &graph.actions {
                let member = before
                    .actions
                    .get(&node.id)
                    .ok_or_else(|| invalid("historical graph action is absent"))?;
                if let Some(action) = member.task() {
                    if (action.status == TaskActionStatusRecord::Resolved)
                        != seen_resolutions.contains(&(before.id.as_str(), node.id.as_str()))
                    {
                        return Err(invalid("historical action resolution order differs"));
                    }
                    let role = match action.kind {
                        TaskActionKindRecord::Run if action.old_effect.is_none() => {
                            ActionRole::CurrentCreate
                        }
                        TaskActionKindRecord::Run => ActionRole::CurrentChange,
                        _ => ActionRole::StaleRemove,
                    };
                    if action.resource_id != node.resource_id.as_str() || role != node.role {
                        return Err(invalid("historical task identity or role differs"));
                    }
                    let missing_old_observe = action
                        .old_effect
                        .as_ref()
                        .is_some_and(|old| old.observe.is_none());
                    if missing_old_observe
                        && !self.manual_resolutions.iter().any(|entry| {
                            entry.operation_id == before.id
                                && entry.action_id == node.id
                                && entry.observation
                                    == ResolutionObservation::Unavailable {
                                        reason: ResolutionUnavailableReason::MissingOldObserve,
                                    }
                        })
                    {
                        return Err(invalid("historical action lacks old observe evidence"));
                    }
                    if let Some(old) = &action.old_effect
                        && old.origin == TaskKnownOrigin::ManualResolution
                    {
                        let member = TaskKnownMember {
                            definition_hash: action.old_definition_hash.clone().ok_or_else(
                                || invalid("historical old effect lacks a definition hash"),
                            )?,
                            effect: old.clone(),
                        };
                        if !old
                            .resolution_id
                            .as_deref()
                            .and_then(|id| prior_audits.get(id).copied())
                            .is_some_and(|prior| {
                                manual_audit_matches(
                                    prior,
                                    &action.resource_id,
                                    &member,
                                    missing_old_observe,
                                )
                            })
                        {
                            return Err(invalid(
                                "historical manual task Known requires an earlier applied audit",
                            ));
                        }
                    }
                    validate_task_material(
                        action,
                        state_directory,
                        &node.resource_id,
                        true,
                        missing_old_observe,
                    )?;
                } else {
                    let file = before
                        .file_action(&node.id)?
                        .ok_or_else(|| invalid("historical file action is absent"))?;
                    if file.resource_id() != &node.resource_id
                        || !crate::state::operation::role_matches(node.role, file.kind())
                    {
                        return Err(invalid("historical file identity or role differs"));
                    }
                }
            }
            let mut replay = Self::empty();
            replay.active_operation = Some(before.clone());
            replay.applied_lifecycle_topology = context.topology_before.clone();
            replay.set_task_known(&audit.resource_id, audit.known_delta.before.clone())?;
            replay.resolve_action_with_id(
                &audit.operation_id,
                &audit.action_id,
                audit.choice,
                audit.observation,
                audit.id.clone(),
            )?;
            // Exact replay compares the full after snapshot, preserving every validated old effect.
            let expected = replay
                .manual_resolutions
                .pop()
                .expect("resolution generated audit");
            if !same_wire(&expected, audit)? {
                return Err(invalid(
                    "historical audit differs from recorded resolution transition",
                ));
            }
            seen_resolutions.insert((audit.operation_id.as_str(), audit.action_id.as_str()));
            prior.insert(&audit.operation_id, audit);
            prior_audits.insert(&audit.id, audit);
        }
        if let Some(active) = &self.active_operation
            && let Some(latest) = prior.get(active.id.as_str())
        {
            check_resolution_continuity(&latest.resolution_context.operation_after, active)?;
        }
        Ok(())
    }

    fn validate(&self, state_directory: &Path) -> Result<(), TaskDocumentError> {
        self.validate_inner(state_directory, None)
    }

    fn validate_inner(
        &self,
        state_directory: &Path,
        resolution_target: Option<(&str, &str)>,
    ) -> Result<(), TaskDocumentError> {
        if self.schema_version != 7 {
            return Err(TaskDocumentError::UnsupportedSchema {
                actual: self.schema_version,
            });
        }
        let mut audit_ids = BTreeSet::new();
        let mut audit_actions = BTreeSet::new();
        for audit in &self.manual_resolutions {
            if audit.id.is_empty()
                || audit.operation_id.is_empty()
                || audit.action_id.is_empty()
                || !audit_ids.insert(audit.id.as_str())
                || !audit_actions.insert((audit.operation_id.as_str(), audit.action_id.as_str()))
                || audit.resource_id != audit.known_delta.resource_id
                || FullyQualifiedResourceId::parse(&audit.resource_id).is_err()
                || audit.known_delta.before.as_ref().is_some_and(|member| {
                    member.effect.origin == TaskKnownOrigin::ManualResolution
                        && member.effect.resolution_id.as_deref() == Some(audit.id.as_str())
                })
            {
                return Err(invalid("invalid manual resolution audit"));
            }
            let delta = persisted_to_delta(audit.topology_delta.clone())
                .map_err(|_| invalid("invalid manual resolution topology delta"))?;
            if audit.choice != ResolutionChoice::Applied && audit.known_delta.after.is_some()
                || audit.choice == ResolutionChoice::Applied
                    && audit.known_delta.after.as_ref().is_none_or(|member| {
                        member.effect.origin != TaskKnownOrigin::ManualResolution
                            || member.effect.resolution_id.as_deref() != Some(audit.id.as_str())
                    })
                || (audit.choice != ResolutionChoice::Applied
                    && !delta.add_current_direct.is_empty())
            {
                return Err(invalid("manual resolution audit choice and delta differ"));
            }
            if audit.choice == ResolutionChoice::Removed && audit.known_delta.before.is_none() {
                return Err(invalid("removed audit lacks old Known"));
            }
            for member in [
                audit.known_delta.before.as_ref(),
                audit.known_delta.after.as_ref(),
            ]
            .into_iter()
            .flatten()
            {
                member
                    .validate_without_manifest(&audit.resource_id)
                    .map_err(|_| invalid("manual audit Known snapshot is invalid"))?;
                let absent_observe = member.effect.observe.is_none();
                if absent_observe
                    && !(audit.known_delta.before.as_ref() == Some(member)
                        && audit.observation
                            == (ResolutionObservation::Unavailable {
                                reason: ResolutionUnavailableReason::MissingOldObserve,
                            }))
                {
                    return Err(invalid("manual audit has unauthorized missing observe"));
                }
                if !physically_missing_artifact(
                    state_directory,
                    &audit.resource_id,
                    &member.effect.artifact,
                ) {
                    let id = FullyQualifiedResourceId::parse(&audit.resource_id)
                        .map_err(|_| invalid("invalid manual audit resource ID"))?;
                    let manifest =
                        verified_manifest(state_directory, &id, &member.effect.artifact)?;
                    if absent_observe {
                        validate_known_with_missing_observe(member, &audit.resource_id, &manifest)?;
                    } else {
                        member
                            .validate(&audit.resource_id, &manifest)
                            .map_err(|_| {
                                invalid("manual audit Known snapshot differs from artifact")
                            })?;
                    }
                }
            }
            if audit.choice == ResolutionChoice::ForgetKnown
                && (!delta.add_current_direct.is_empty()
                    || !delta.add_historical_direct.is_empty()
                    || !delta.add_current_barriers.is_empty()
                    || !delta.add_historical_barriers.is_empty()
                    || !delta.advance_current_barriers.is_empty()
                    || !delta.advance_historical_barriers.is_empty())
            {
                return Err(invalid("forget Known audit publishes topology"));
            }
        }
        self.validate_audit_contexts(state_directory)?;
        let mut known_ids = BTreeSet::new();
        let mut file_known = Vec::new();
        let mut task_known = BTreeMap::new();
        for (raw_id, member) in &self.resources {
            let id = FullyQualifiedResourceId::parse(raw_id)
                .map_err(|_| invalid("invalid Known resource ID"))?;
            known_ids.insert(id.clone());
            match member {
                ResourceMember::File(member) => file_known.push(
                    member
                        .clone()
                        .into_known(raw_id.clone())
                        .map_err(|_| invalid("invalid file Known member"))?,
                ),
                ResourceMember::Task(member) => {
                    let selected_missing =
                        resolution_target.is_some_and(|(operation_id, action_id)| {
                            self.active_operation.as_ref().is_some_and(|operation| {
                                operation.id == operation_id
                                    && operation.task_action(action_id).is_some_and(|action| {
                                        action.resource_id == *raw_id
                                            && action.old_effect.as_ref().is_some_and(|old| {
                                                old == &member.effect
                                                    && action.old_definition_hash.as_deref()
                                                        == Some(member.definition_hash.as_str())
                                            })
                                    })
                            })
                        }) && (physically_missing_artifact(
                            state_directory,
                            raw_id,
                            &member.effect.artifact,
                        ) || member.effect.observe.is_none());
                    if member.effect.origin == TaskKnownOrigin::ManualResolution {
                        let matching = self
                            .manual_resolutions
                            .iter()
                            .filter(|audit| {
                                manual_audit_matches(
                                    audit,
                                    raw_id,
                                    member,
                                    selected_missing && member.effect.observe.is_none(),
                                )
                            })
                            .count();
                        if matching != 1 {
                            return Err(invalid("manual task Known requires a matching audit"));
                        }
                    }
                    if !selected_missing {
                        let manifest =
                            verified_manifest(state_directory, &id, &member.effect.artifact)?;
                        member
                            .validate(raw_id, &manifest)
                            .map_err(|_| invalid("invalid task Known member"))?;
                    } else if physically_missing_artifact(
                        state_directory,
                        raw_id,
                        &member.effect.artifact,
                    ) {
                        member
                            .validate_without_manifest(raw_id)
                            .map_err(|_| invalid("missing artifact has malformed Known facts"))?;
                    } else {
                        let manifest =
                            verified_manifest(state_directory, &id, &member.effect.artifact)?;
                        validate_known_with_missing_observe(member, raw_id, &manifest)?;
                    }
                    task_known.insert(raw_id.as_str(), member.as_ref());
                }
            }
        }
        let file_known =
            KnownState::new(file_known).map_err(|_| invalid("duplicate file target"))?;
        let topology: AppliedLifecycleTopology = self
            .applied_lifecycle_topology
            .clone()
            .into_topology()
            .map_err(|_| invalid("invalid applied topology"))?;
        if topology
            .current_direct()
            .iter()
            .chain(topology.historical_direct())
            .any(|edge| !known_ids.contains(&edge.from) || !known_ids.contains(&edge.to))
            || topology
                .current_barriers()
                .iter()
                .chain(topology.historical_barriers())
                .flat_map(|barrier| &barrier.members)
                .any(|id| !known_ids.contains(id))
        {
            return Err(invalid("topology references absent Known"));
        }
        if let Some(operation) = &self.active_operation {
            operation.validate(
                state_directory,
                &task_known,
                &file_known,
                &topology,
                &self.manual_resolutions,
                resolution_target,
            )?;
        }
        Ok(())
    }

    fn validate_for_resolution(
        &self,
        state_directory: &Path,
        operation_id: &str,
        action_id: &str,
    ) -> Result<(), TaskDocumentError> {
        let operation = self
            .active_operation
            .as_ref()
            .ok_or_else(|| invalid("no active operation"))?;
        if operation.id != operation_id {
            return Err(invalid("resolution operation ID differs"));
        }
        let action = operation
            .task_action(action_id)
            .ok_or_else(|| invalid("resolution action ID is absent or not a task"))?;
        if !matches!(
            action.status,
            TaskActionStatusRecord::Running | TaskActionStatusRecord::Uncertain
        ) {
            return Err(invalid("resolution action is already terminal"));
        }
        self.validate_inner(state_directory, Some((operation_id, action_id)))
    }
}

/// A locked internal task state transaction; every transition publishes a whole validated document.
pub(crate) struct TaskLockedDocument {
    state_directory: crate::domain::paths::ResolvedPath,
    session: crate::state::repository::MigrationLockedStateRepository,
    source: Option<Vec<u8>>,
    document: TaskStateDocument,
}

impl TaskLockedDocument {
    pub(crate) fn build_file_records(
        &self,
        actions: &[(String, PlannedResourceAction)],
    ) -> Result<BTreeMap<String, RecordedAction>, TaskDocumentError> {
        if self.document.operation().is_some() {
            return Err(invalid("active operation already exists"));
        }
        let known = self
            .document
            .file_known()?
            .with_topology(self.document.topology()?);
        let records = crate::state::repository::build_file_records_for_task(&known, actions)
            .map_err(|error| TaskDocumentError::Repository(error.to_string()))?;
        let task_ids = self
            .document
            .task_known_entries()
            .map(|(id, _)| id)
            .collect::<BTreeSet<_>>();
        for record in records.values() {
            let update = record
                .known_state_update_after_success()
                .map_err(|_| invalid("file action has invalid Known update"))?;
            if task_ids.contains(record.resource_id().as_str())
                || file_update_touches_task_known(&update, &task_ids)
            {
                return Err(invalid(
                    "planned file action collides with task Known identity",
                ));
            }
        }
        Ok(records)
    }
    /// Collects only complete unreferenced bundles after a successful state commit.
    pub(crate) fn collect_orphan_artifacts(&self) -> Result<usize, TaskDocumentError> {
        let root = self.state_directory.as_path().join("resources");
        let metadata = match std::fs::symlink_metadata(&root) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(TaskDocumentError::Repository(error.to_string())),
        };
        if !metadata.is_dir() || crate::filesystem::is_link_or_reparse_point(&metadata) {
            return Err(invalid("task artifact root is unsafe"));
        }
        let mut collected = 0;
        for profile in std::fs::read_dir(&root)
            .map_err(|error| TaskDocumentError::Repository(error.to_string()))?
        {
            let profile =
                profile.map_err(|error| TaskDocumentError::Repository(error.to_string()))?;
            let profile_path = profile.path();
            let metadata = std::fs::symlink_metadata(&profile_path)
                .map_err(|error| TaskDocumentError::Repository(error.to_string()))?;
            if !metadata.is_dir() || crate::filesystem::is_link_or_reparse_point(&metadata) {
                continue;
            }
            for resource in std::fs::read_dir(&profile_path)
                .map_err(|error| TaskDocumentError::Repository(error.to_string()))?
            {
                let resource =
                    resource.map_err(|error| TaskDocumentError::Repository(error.to_string()))?;
                let resource_path = resource.path();
                let metadata = std::fs::symlink_metadata(&resource_path)
                    .map_err(|error| TaskDocumentError::Repository(error.to_string()))?;
                if !metadata.is_dir() || crate::filesystem::is_link_or_reparse_point(&metadata) {
                    continue;
                }
                let id_text = format!(
                    "{}/{}",
                    profile.file_name().to_string_lossy(),
                    resource.file_name().to_string_lossy()
                );
                let Ok(id) = FullyQualifiedResourceId::parse(&id_text) else {
                    continue;
                };
                for bundle in std::fs::read_dir(&resource_path)
                    .map_err(|error| TaskDocumentError::Repository(error.to_string()))?
                {
                    let bundle =
                        bundle.map_err(|error| TaskDocumentError::Repository(error.to_string()))?;
                    let Some(name) = bundle.file_name().to_str().map(str::to_owned) else {
                        continue;
                    };
                    let Some(digest) = name.strip_prefix("sha256-") else {
                        continue;
                    };
                    let reference = ArtifactReference {
                        hash: format!("sha256:{digest}"),
                        path: format!("resources/{id_text}/{name}"),
                    };
                    let key = (
                        id_text.clone(),
                        reference.hash.clone(),
                        reference.path.clone(),
                    );
                    if self.document.artifact_references().contains(&key) {
                        continue;
                    }
                    let removed = crate::state::task_artifact::collect_unreferenced_task_artifact(
                        self.state_directory.as_path(),
                        &id,
                        &reference,
                        || {
                            let source = self.session.read_task_source().map_err(|error| {
                                crate::state::task_artifact::TaskArtifactError::Invalid(
                                    error.to_string(),
                                )
                            })?;
                            let document = match source {
                                Some(source) => TaskStateDocument::decode(
                                    &source,
                                    self.state_directory.as_path(),
                                )
                                .map_err(|error| {
                                    crate::state::task_artifact::TaskArtifactError::Invalid(
                                        error.to_string(),
                                    )
                                })?,
                                None => TaskStateDocument::empty(),
                            };
                            Ok(!document.artifact_references().contains(&key))
                        },
                    )
                    .map_err(|error| TaskDocumentError::Repository(error.to_string()))?;
                    if removed {
                        collected += 1;
                    }
                }
            }
        }
        Ok(collected)
    }

    pub(crate) fn open(
        state_directory: crate::domain::paths::ResolvedPath,
    ) -> Result<Self, TaskDocumentError> {
        let session = crate::state::repository::StateRepository::new(state_directory.clone())
            .acquire_exclusive_for_task()
            .map_err(|error| TaskDocumentError::Repository(error.to_string()))?;
        let source = session
            .read_task_source()
            .map_err(|error| TaskDocumentError::Repository(error.to_string()))?;
        let document = match &source {
            Some(bytes) => TaskStateDocument::decode(bytes, state_directory.as_path())?,
            None => TaskStateDocument::empty(),
        };
        Ok(Self {
            state_directory,
            session,
            source,
            document,
        })
    }

    pub(crate) fn open_for_resolution(
        state_directory: crate::domain::paths::ResolvedPath,
        operation_id: &str,
        action_id: &str,
    ) -> Result<Self, TaskDocumentError> {
        let session = crate::state::repository::StateRepository::new(state_directory.clone())
            .acquire_exclusive_for_task()
            .map_err(|error| TaskDocumentError::Repository(error.to_string()))?;
        let source = session
            .read_task_source()
            .map_err(|error| TaskDocumentError::Repository(error.to_string()))?
            .ok_or_else(|| invalid("state has no active operation"))?;
        check_task_schema(&source)?;
        let document: TaskStateDocument = serde_json::from_slice(&source)
            .map_err(|error| TaskDocumentError::Decode(error.to_string()))?;
        document.validate_for_resolution(state_directory.as_path(), operation_id, action_id)?;
        Ok(Self {
            state_directory,
            session,
            source: Some(source),
            document,
        })
    }

    pub(crate) fn preflight_writable(&self) -> Result<(), TaskDocumentError> {
        self.session
            .preflight_task_writable()
            .map_err(|error| TaskDocumentError::Repository(error.to_string()))
    }

    pub(crate) fn document(&self) -> &TaskStateDocument {
        &self.document
    }

    pub(crate) fn transition(
        &mut self,
        change: impl FnOnce(&mut TaskStateDocument) -> Result<(), TaskDocumentError>,
    ) -> Result<(), TaskDocumentError> {
        let mut candidate = self.document.clone();
        change(&mut candidate)?;
        let bytes = candidate.encode(self.state_directory.as_path())?;
        let publication =
            self.session
                .publish_task_candidate(self.source.as_deref(), &bytes, |reopened| {
                    TaskStateDocument::decode(reopened, self.state_directory.as_path())
                        .map(|_| ())
                        .map_err(|error| error.to_string())
                });
        if let Err(error) = publication {
            if let Ok(source) = self.session.read_task_source() {
                let decoded = source.as_ref().map(|source| {
                    TaskStateDocument::decode(source, self.state_directory.as_path())
                });
                if let Some(Ok(document)) = decoded {
                    self.source = source;
                    self.document = document;
                }
            }
            return Err(TaskDocumentError::Repository(error.to_string()));
        }
        self.source = Some(bytes);
        self.document = candidate;
        Ok(())
    }

    pub(crate) fn resolve(
        &mut self,
        operation_id: &str,
        action_id: &str,
        choice: ResolutionChoice,
        observation: ResolutionObservation,
        expected_snapshot: &[u8],
        expected_artifact_states: (&str, &str),
    ) -> Result<(), TaskDocumentError> {
        if self.document.snapshot_bytes()? != expected_snapshot {
            return Err(invalid("state changed after resolution preview"));
        }
        self.preflight_writable()?;
        let mut candidate = self.document.clone();
        candidate.resolve_action(operation_id, action_id, choice, observation)?;
        let bytes = candidate.snapshot_bytes()?;
        candidate.validate(self.state_directory.as_path())?;
        let current_artifact_states = (
            self.document
                .artifact_state_for_resolution(&self.state_directory, action_id, true)?,
            self.document
                .artifact_state_for_resolution(&self.state_directory, action_id, false)?,
        );
        if current_artifact_states != expected_artifact_states {
            return Err(invalid(
                "resolution artifact state changed after confirmation",
            ));
        }
        self.session
            .publish_task_candidate(self.source.as_deref(), &bytes, |reopened| {
                TaskStateDocument::decode(reopened, self.state_directory.as_path())
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            })
            .map_err(|error| TaskDocumentError::Repository(error.to_string()))?;
        self.source = Some(bytes);
        self.document = candidate;
        Ok(())
    }
}

impl TaskOperationDocument {
    pub(crate) fn action_summaries(
        &self,
    ) -> Result<Vec<TaskOperationActionSummary>, TaskDocumentError> {
        self.schedule
            .iter()
            .map(|id| {
                let member = self
                    .actions
                    .get(id)
                    .ok_or_else(|| invalid("scheduled action is absent"))?;
                let (resource_id, kind, status, target_path) = match member {
                    RecordedMember::Task(action) => (
                        action.resource_id.clone(),
                        match action.kind {
                            TaskActionKindRecord::Run => ActionKind::RunTask,
                            TaskActionKindRecord::Remove => ActionKind::RemoveTask,
                            TaskActionKindRecord::Release => ActionKind::ReleaseTask,
                        },
                        action.status,
                        None,
                    ),
                    RecordedMember::File(wire) => {
                        let action = wire
                            .as_ref()
                            .clone()
                            .into_action()
                            .map_err(|_| invalid("invalid recorded file action"))?;
                        (
                            action.resource_id().as_str().to_owned(),
                            action.kind(),
                            action.status().into(),
                            Some(action.target_path().clone()),
                        )
                    }
                };
                Ok(TaskOperationActionSummary {
                    id: id.clone(),
                    resource_id,
                    kind,
                    status,
                    target_path,
                    skip_reason: self.skip_reasons.get(id).cloned(),
                })
            })
            .collect()
    }
    pub(crate) fn recover_pending_task(
        &mut self,
        action_id: &str,
    ) -> Result<(), TaskDocumentError> {
        let graph = self.graph()?;
        let initiator = self
            .schedule
            .iter()
            .find(|id| {
                self.task_action(id).is_some_and(|action| {
                    matches!(
                        action.status,
                        TaskActionStatusRecord::Failed | TaskActionStatusRecord::Uncertain
                    )
                })
            })
            .cloned();
        let Some(action) = self.task_action_mut(action_id) else {
            return Err(invalid("pending recovery action is absent"));
        };
        if action.status != TaskActionStatusRecord::Pending {
            return Err(invalid("pending recovery action changed status"));
        }
        if let Some(initiator) = initiator {
            action.status = TaskActionStatusRecord::Skipped;
            self.skip_reasons.insert(
                action_id.to_owned(),
                task_abort_reason(&graph, &initiator, action_id)?,
            );
        } else {
            action.status = TaskActionStatusRecord::Failed;
        }
        Ok(())
    }

    pub(crate) fn all_actions_terminal(&self) -> bool {
        self.actions.values().all(|member| match member {
            RecordedMember::Task(action) => matches!(
                action.status,
                TaskActionStatusRecord::Succeeded
                    | TaskActionStatusRecord::Failed
                    | TaskActionStatusRecord::Skipped
                    | TaskActionStatusRecord::Resolved
            ),
            RecordedMember::File(action) => action
                .as_ref()
                .clone()
                .into_action()
                .is_ok_and(|action| action.status().closes_operation()),
        })
    }

    pub(crate) fn skip_pending_after_action(
        &mut self,
        action_id: &str,
    ) -> Result<(), TaskDocumentError> {
        let graph = self.graph()?;
        let initiator = self
            .actions
            .get(action_id)
            .ok_or_else(|| invalid("abort initiator is absent"))?;
        let aborting = match initiator {
            RecordedMember::Task(action) => matches!(
                action.status,
                TaskActionStatusRecord::Failed
                    | TaskActionStatusRecord::Uncertain
                    | TaskActionStatusRecord::Resolved
            ),
            RecordedMember::File(wire) => matches!(
                wire.as_ref()
                    .clone()
                    .into_action()
                    .map_err(|_| invalid("invalid abort file action"))?
                    .status(),
                ActionStatus::Failed | ActionStatus::Uncertain
            ),
        };
        if !aborting {
            return Err(invalid(
                "abort initiator has no failed, uncertain, or resolved result",
            ));
        }
        for id in &self.schedule {
            if id == action_id {
                continue;
            }
            let member = self
                .actions
                .get_mut(id)
                .ok_or_else(|| invalid("scheduled action is absent"))?;
            match member {
                RecordedMember::Task(action)
                    if action.status == TaskActionStatusRecord::Pending =>
                {
                    action.status = TaskActionStatusRecord::Skipped;
                    self.skip_reasons
                        .insert(id.clone(), task_abort_reason(&graph, action_id, id)?);
                }
                RecordedMember::File(action) => {
                    let mut file = action
                        .as_ref()
                        .clone()
                        .into_action()
                        .map_err(|_| invalid("invalid file action in mixed operation"))?;
                    if file.status() == crate::state::operation::ActionStatus::Pending {
                        file.mark_without_known(crate::state::operation::ActionStatus::Skipped)
                            .map_err(|_| invalid("pending file action cannot skip"))?;
                        **action = PersistedRecordedAction::from_action(&file)
                            .map_err(|_| invalid("cannot encode skipped file action"))?;
                        self.skip_reasons
                            .insert(id.clone(), task_abort_reason(&graph, action_id, id)?);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(crate) fn skip_pending_after(
        &mut self,
        initiating_resource: &str,
    ) -> Result<(), TaskDocumentError> {
        let graph = self.graph()?;
        let initiator = graph
            .actions
            .iter()
            .find(|node| node.resource_id.as_str() == initiating_resource)
            .ok_or_else(|| invalid("abort initiator is absent from graph"))?;
        self.skip_pending_after_action(&initiator.id)
    }

    pub(crate) fn task_action(&self, id: &str) -> Option<&TaskActionRecord> {
        self.actions.get(id).and_then(RecordedMember::task)
    }

    pub(crate) fn file_action(
        &self,
        id: &str,
    ) -> Result<Option<RecordedAction>, TaskDocumentError> {
        match self.actions.get(id) {
            Some(RecordedMember::File(wire)) => wire
                .as_ref()
                .clone()
                .into_action()
                .map(Some)
                .map_err(|_| invalid("invalid recorded file action")),
            _ => Ok(None),
        }
    }

    pub(crate) fn task_action_mut(&mut self, id: &str) -> Option<&mut TaskActionRecord> {
        self.actions.get_mut(id).and_then(RecordedMember::task_mut)
    }

    pub(crate) fn task_actions(&self) -> impl Iterator<Item = &TaskActionRecord> {
        self.actions.values().filter_map(RecordedMember::task)
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }
    pub(crate) fn desired_hash(&self) -> &str {
        &self.desired_hash
    }
    pub(crate) fn schedule(&self) -> &[String] {
        &self.schedule
    }

    pub(crate) fn new(
        id: String,
        desired_hash: String,
        actions: BTreeMap<String, TaskActionRecord>,
        graph: PlannedActionGraph,
    ) -> Self {
        let schedule = graph.schedule.clone();
        Self {
            id,
            desired_hash,
            actions: actions
                .into_iter()
                .map(|(id, action)| (id, RecordedMember::Task(Box::new(action))))
                .collect(),
            schedule,
            skip_reasons: BTreeMap::new(),
            graph: PersistedOperationGraph::from_graph(&graph),
        }
    }

    pub(crate) fn new_mixed(
        id: String,
        desired_hash: String,
        files: BTreeMap<String, RecordedAction>,
        tasks: BTreeMap<String, TaskActionRecord>,
        graph: PlannedActionGraph,
    ) -> Result<Self, TaskDocumentError> {
        let mut actions = tasks
            .into_iter()
            .map(|(id, action)| (id, RecordedMember::Task(Box::new(action))))
            .collect::<BTreeMap<_, _>>();
        for (id, action) in files {
            if actions.contains_key(&id) {
                return Err(invalid("mixed operation repeats an action ID"));
            }
            actions.insert(
                id,
                RecordedMember::File(Box::new(
                    PersistedRecordedAction::from_action(&action)
                        .map_err(|_| invalid("cannot encode mixed file action"))?,
                )),
            );
        }
        let schedule = graph.schedule.clone();
        Ok(Self {
            id,
            desired_hash,
            actions,
            schedule,
            skip_reasons: BTreeMap::new(),
            graph: PersistedOperationGraph::from_graph(&graph),
        })
    }

    pub(crate) fn graph(&self) -> Result<PlannedActionGraph, TaskDocumentError> {
        self.graph
            .clone()
            .into_graph()
            .map_err(|_| invalid("invalid task graph"))
    }

    fn validate(
        &self,
        state_directory: &Path,
        known: &BTreeMap<&str, &TaskKnownMember>,
        file_known: &KnownState,
        topology: &AppliedLifecycleTopology,
        audits: &[ManualResolutionRecord],
        resolution_target: Option<(&str, &str)>,
    ) -> Result<(), TaskDocumentError> {
        if self.id.is_empty()
            || DesiredHash::parse(&self.desired_hash).is_err()
            || self.actions.is_empty()
        {
            return Err(invalid("invalid task operation header"));
        }
        let graph = self.graph()?;
        if self.schedule != graph.schedule
            || self.schedule.len() != self.actions.len()
            || self.schedule.iter().collect::<BTreeSet<_>>().len() != self.actions.len()
            || self
                .schedule
                .iter()
                .any(|id| !self.actions.contains_key(id))
            || graph.actions.len() != self.actions.len()
            || graph
                .actions
                .iter()
                .map(|node| node.id.as_str())
                .collect::<BTreeSet<_>>()
                .len()
                != self.actions.len()
        {
            return Err(invalid("invalid task operation schedule"));
        }
        if audits
            .iter()
            .filter(|audit| audit.operation_id == self.id)
            .any(|audit| {
                !self
                    .task_action(&audit.action_id)
                    .is_some_and(|action| action.status == TaskActionStatusRecord::Resolved)
            })
        {
            return Err(invalid(
                "active operation audit action is absent or unresolved",
            ));
        }
        validate_task_graph(&graph)?;
        validate_mixed_predecessor_status(self, &graph)?;
        validate_committed_topology(self, &graph, topology, audits)?;
        let mut seen_resources = BTreeSet::new();
        let mut file_actions: Vec<(ActionId, RecordedAction)> = Vec::new();
        for (id, member) in &self.actions {
            let node = graph
                .actions
                .iter()
                .find(|node| node.id == *id)
                .ok_or_else(|| invalid("graph action is absent"))?;
            let action = match member {
                RecordedMember::Task(action) => action.as_ref(),
                RecordedMember::File(wire) => {
                    let file = wire
                        .as_ref()
                        .clone()
                        .into_action()
                        .map_err(|_| invalid("invalid file action in mixed operation"))?;
                    let task_ids = known
                        .keys()
                        .copied()
                        .chain(
                            self.task_actions()
                                .map(|action| action.resource_id.as_str()),
                        )
                        .collect::<BTreeSet<_>>();
                    let update = file
                        .known_state_update_after_success()
                        .map_err(|_| invalid("file action has invalid Known update"))?;
                    if task_ids.contains(file.resource_id().as_str())
                        || file_update_touches_task_known(&update, &task_ids)
                    {
                        return Err(invalid("file action collides with task Known identity"));
                    }
                    if node.resource_id != *file.resource_id()
                        || !crate::state::operation::role_matches(node.role, file.kind())
                    {
                        return Err(invalid("file graph action role or identity differs"));
                    }
                    if !seen_resources.insert(file.resource_id().clone()) {
                        return Err(invalid("mixed operation repeats a resource ID"));
                    }
                    file_actions.push((
                        ActionId::parse(id.clone())
                            .map_err(|_| invalid("invalid file action ID"))?,
                        file,
                    ));
                    continue;
                }
            };
            let audit = audits
                .iter()
                .find(|audit| audit.operation_id == self.id && audit.action_id == *id);
            if (action.status == TaskActionStatusRecord::Resolved) != audit.is_some()
                || audit.is_some_and(|audit| {
                    audit.resource_id != action.resource_id
                        || match audit.choice {
                            ResolutionChoice::Applied => action.kind != TaskActionKindRecord::Run,
                            ResolutionChoice::Removed => {
                                action.kind != TaskActionKindRecord::Remove
                            }
                            ResolutionChoice::ForgetKnown => false,
                        }
                })
            {
                return Err(invalid("resolved task action requires a matching audit"));
            }
            let resource_id = FullyQualifiedResourceId::parse(&action.resource_id)
                .map_err(|_| invalid("invalid task action resource ID"))?;
            if !seen_resources.insert(resource_id.clone()) {
                return Err(invalid("mixed operation repeats a resource ID"));
            }
            let expected_role = match action.kind {
                TaskActionKindRecord::Run if action.old_effect.is_none() => {
                    ActionRole::CurrentCreate
                }
                TaskActionKindRecord::Run => ActionRole::CurrentChange,
                TaskActionKindRecord::Remove | TaskActionKindRecord::Release => {
                    ActionRole::StaleRemove
                }
            };
            if node.resource_id != resource_id || node.role != expected_role {
                return Err(invalid("task graph action role or identity differs"));
            }
            let audit_allows_missing = audit.is_some();
            let selected_allows_missing =
                resolution_target == Some((self.id.as_str(), id.as_str()));
            let missing_old_observe = action
                .old_effect
                .as_ref()
                .is_some_and(|old| old.observe.is_none());
            if missing_old_observe
                && !selected_allows_missing
                && !audit.is_some_and(|audit| {
                    audit.observation
                        == (ResolutionObservation::Unavailable {
                            reason: ResolutionUnavailableReason::MissingOldObserve,
                        })
                })
            {
                return Err(invalid(
                    "missing old observe lacks selected resolution scope",
                ));
            }
            validate_task_material(
                action,
                state_directory,
                &resource_id,
                audit_allows_missing || selected_allows_missing,
                missing_old_observe,
            )?;
            let current = known.get(action.resource_id.as_str()).copied();
            match action.status {
                TaskActionStatusRecord::Succeeded => match action.kind {
                    TaskActionKindRecord::Run => {
                        let expected = action
                            .expected_success_known()
                            .map_err(|_| invalid("invalid task success"))?;
                        if current != expected.as_ref() {
                            return Err(invalid("task success lacks matching Known"));
                        }
                    }
                    TaskActionKindRecord::Remove | TaskActionKindRecord::Release => {
                        if current.is_some() {
                            return Err(invalid("removed task still has Known"));
                        }
                    }
                },
                TaskActionStatusRecord::Resolved => {
                    let audit = audit.expect("resolved audit checked");
                    if audit
                        .known_delta
                        .before
                        .as_ref()
                        .map(|member| (&member.definition_hash, &member.effect))
                        != action
                            .old_definition_hash
                            .as_ref()
                            .zip(action.old_effect.as_ref())
                        || current != audit.known_delta.after.as_ref()
                    {
                        return Err(invalid("resolved task Known differs from manual audit"));
                    }
                    if audit.choice == ResolutionChoice::Applied {
                        let after = audit
                            .known_delta
                            .after
                            .as_ref()
                            .ok_or_else(|| invalid("applied audit lacks Known"))?;
                        let final_effect = action
                            .final_effect
                            .as_ref()
                            .ok_or_else(|| invalid("applied action lacks final effect"))?;
                        let expected_data = if action.capture.is_some() {
                            &action
                                .verified_outcome
                                .as_ref()
                                .ok_or_else(|| invalid("applied capture lacks durable outcome"))?
                                .managed_data
                        } else {
                            &BTreeMap::new()
                        };
                        if after.definition_hash != action.definition_hash
                            || after.effect.kind != final_effect.kind
                            || after.effect.environment_config != final_effect.environment_config
                            || after.effect.observe_hash != final_effect.observe_hash
                            || after.effect.observe.as_ref() != Some(&final_effect.observe)
                            || after.effect.effect_key != final_effect.effect_key
                            || after.effect.artifact != final_effect.artifact
                            || after.effect.removal != final_effect.removal
                            || &after.effect.managed_data != expected_data
                        {
                            return Err(invalid("applied audit differs from final effect"));
                        }
                    }
                }
                _ => {
                    if action.old_effect.as_ref() != current.map(|member| &member.effect)
                        || action.old_definition_hash.as_deref()
                            != current.map(|member| member.definition_hash.as_str())
                    {
                        return Err(invalid("unfinished task changed old Known"));
                    }
                }
            }
        }
        if !file_actions.is_empty() {
            let file_operation = OperationRecord::from_actions(
                OperationId::parse(self.id.clone()).map_err(|_| invalid("invalid operation ID"))?,
                DesiredHash::parse(&self.desired_hash)
                    .map_err(|_| invalid("invalid Desired hash"))?,
                file_actions,
            )
            .map_err(|_| invalid("invalid file action set in mixed operation"))?;
            crate::state::repository::validate_succeeded_actions(file_known, &file_operation)
                .map_err(|_| invalid("file success differs from Known in mixed operation"))?;
            crate::state::repository::validate_unfinished_stale_action_known_state(
                file_known,
                &file_operation,
            )
            .map_err(|_| invalid("unfinished file action differs from Known"))?;
        }
        self.validate_skip_reasons(&graph)
    }

    fn validate_skip_reasons(&self, graph: &PlannedActionGraph) -> Result<(), TaskDocumentError> {
        for (id, member) in &self.actions {
            let skipped = match member {
                RecordedMember::Task(action) => action.status == TaskActionStatusRecord::Skipped,
                RecordedMember::File(wire) => {
                    wire.as_ref()
                        .clone()
                        .into_action()
                        .map_err(|_| invalid("invalid skipped file action"))?
                        .status()
                        == crate::state::operation::ActionStatus::Skipped
                }
            };
            if skipped != self.skip_reasons.contains_key(id) {
                return Err(invalid("task skip reason and status differ"));
            }
        }
        for (id, reason) in &self.skip_reasons {
            if !self.actions.contains_key(id) {
                return Err(invalid("skip names absent action"));
            }
            let initiator = match reason {
                TaskSkipReason::Dependency { blocking_action_id } => blocking_action_id,
                TaskSkipReason::GlobalAbort {
                    initiating_action_id,
                } => initiating_action_id,
            };
            let initiating_member = self
                .actions
                .get(initiator)
                .ok_or_else(|| invalid("skip initiator is absent"))?;
            let aborted = match initiating_member {
                RecordedMember::Task(action) => matches!(
                    action.status,
                    TaskActionStatusRecord::Failed
                        | TaskActionStatusRecord::Uncertain
                        | TaskActionStatusRecord::Resolved
                ),
                RecordedMember::File(wire) => {
                    let file = wire
                        .as_ref()
                        .clone()
                        .into_action()
                        .map_err(|_| invalid("invalid abort file action"))?;
                    super::operation::precedes_in_schedule(&self.schedule, initiator, id)
                        && (matches!(
                            file.status(),
                            ActionStatus::Failed | ActionStatus::Uncertain
                        ) || file.can_preserve_skip_after_recovery())
                }
            };
            if initiator == id || !aborted || *reason != task_abort_reason(graph, initiator, id)? {
                return Err(invalid("task skip cause is invalid"));
            }
        }
        Ok(())
    }
}

fn manual_audit_matches(
    audit: &ManualResolutionRecord,
    resource_id: &str,
    member: &TaskKnownMember,
    missing_observe: bool,
) -> bool {
    Some(audit.id.as_str()) == member.effect.resolution_id.as_deref()
        && audit.choice == ResolutionChoice::Applied
        && audit.resource_id == resource_id
        && audit.known_delta.after.as_ref().is_some_and(|after| {
            if missing_observe {
                let mut expected = after.clone();
                expected.effect.observe = None;
                &expected == member
            } else {
                after == member
            }
        })
}

fn forget_topology_delta(
    current: &AppliedLifecycleTopology,
    resource_id: &str,
) -> Result<(TopologyAuthority, TopologyDelta), TaskDocumentError> {
    let id = FullyQualifiedResourceId::parse(resource_id)
        .map_err(|_| invalid("invalid forget Known ID"))?;
    let authority = TopologyAuthority {
        current_direct: current.current_direct().to_vec(),
        historical_direct: current.historical_direct().to_vec(),
        current_barriers: current.current_barriers().to_vec(),
        historical_barriers: current.historical_barriers().to_vec(),
    };
    let mut delta = TopologyDelta {
        remove_current_direct: current
            .current_direct()
            .iter()
            .filter(|edge| edge.from == id || edge.to == id)
            .cloned()
            .collect(),
        remove_historical_direct: current
            .historical_direct()
            .iter()
            .filter(|edge| edge.from == id || edge.to == id)
            .cloned()
            .collect(),
        ..TopologyDelta::default()
    };
    let removed_ids = current
        .current_barriers()
        .iter()
        .chain(current.historical_barriers())
        .filter(|barrier| barrier.members.len() == 1 && barrier.members[0] == id)
        .map(|barrier| barrier.id.as_str())
        .collect::<BTreeSet<_>>();
    for historical in [false, true] {
        let facts = if historical {
            current.historical_barriers()
        } else {
            current.current_barriers()
        };
        for barrier in facts {
            let mut after = barrier.clone();
            after.members.retain(|member| member != &id);
            after
                .after
                .retain(|predecessor| !removed_ids.contains(predecessor.as_str()));
            if after.members.is_empty() {
                if historical {
                    delta.remove_historical_barriers.push(barrier.clone());
                } else {
                    delta.remove_current_barriers.push(barrier.clone());
                }
            } else if after != *barrier {
                let replacement = TopologyBarrierReplacement::new(barrier.clone(), after)
                    .map_err(|_| invalid("forget Known cannot shrink topology barrier"))?;
                if historical {
                    delta.replace_historical_barriers.push(replacement);
                } else {
                    delta.replace_current_barriers.push(replacement);
                }
            }
        }
    }
    Ok((authority, delta))
}

fn validate_committed_topology(
    operation: &TaskOperationDocument,
    graph: &PlannedActionGraph,
    current: &AppliedLifecycleTopology,
    audits: &[ManualResolutionRecord],
) -> Result<(), TaskDocumentError> {
    let succeeded_before =
        |operation: &TaskOperationDocument, id: &str| match operation.actions.get(id) {
            Some(RecordedMember::Task(action)) => {
                Ok(action.status == TaskActionStatusRecord::Succeeded)
            }
            Some(RecordedMember::File(_)) => Ok(operation
                .file_action(id)?
                .is_some_and(|action| action.status() == ActionStatus::Succeeded)),
            None => Err(invalid("scheduled action is absent")),
        };
    let mut automatic = Vec::new();
    let mut resolved = BTreeMap::new();
    for id in &graph.schedule {
        let node = graph
            .actions
            .iter()
            .find(|node| node.id == *id)
            .ok_or_else(|| invalid("scheduled graph action is absent"))?;
        if succeeded_before(operation, id)? {
            automatic.push(node);
        } else if operation
            .task_action(id)
            .is_some_and(|action| action.status == TaskActionStatusRecord::Resolved)
        {
            resolved.insert(id.as_str(), node);
        }
    }
    let mut successful = Vec::new();
    for audit in audits
        .iter()
        .filter(|audit| audit.operation_id == operation.id)
    {
        let Some(node) = resolved.remove(audit.action_id.as_str()) else {
            continue;
        };
        // Each snapshot identifies automatic commits already durable when the user resolved this action.
        let mut later = Vec::new();
        for prior in automatic {
            if succeeded_before(&audit.resolution_context.operation_before, &prior.id)? {
                successful.push((prior, prior.topology_delta.clone(), None));
            } else {
                later.push(prior);
            }
        }
        automatic = later;
        let delta = persisted_to_delta(audit.topology_delta.clone())
            .map_err(|_| invalid("invalid manual topology delta"))?;
        successful.push((node, delta, Some(audit)));
    }
    if !resolved.is_empty() {
        return Err(invalid("resolved action lacks a topology audit"));
    }
    successful.extend(
        automatic
            .into_iter()
            .map(|node| (node, node.topology_delta.clone(), None)),
    );
    let mut projected = current.clone();
    for (_, delta, _) in successful.iter().rev() {
        let current_direct = reverse_items(
            projected.current_direct(),
            &delta.add_current_direct,
            &delta.remove_current_direct,
            &[],
        )?;
        let historical_direct = reverse_items(
            projected.historical_direct(),
            &delta.add_historical_direct,
            &delta.remove_historical_direct,
            &[],
        )?;
        let current_changes = barrier_changes(delta, false);
        let historical_changes = barrier_changes(delta, true);
        let current_barriers = reverse_items(
            projected.current_barriers(),
            &delta.add_current_barriers,
            &delta.remove_current_barriers,
            &current_changes,
        )?;
        let historical_barriers = reverse_items(
            projected.historical_barriers(),
            &delta.add_historical_barriers,
            &delta.remove_historical_barriers,
            &historical_changes,
        )?;
        projected = AppliedLifecycleTopology::try_new(
            current_direct,
            historical_direct,
            current_barriers,
            historical_barriers,
        )
        .map_err(|_| invalid("committed topology cannot reverse to a valid prior state"))?;
    }
    for (node, delta, resolved_audit) in successful {
        if let Some(audit) = resolved_audit {
            let recorded = audit
                .resolution_context
                .topology_before
                .clone()
                .into_topology()
                .map_err(|_| invalid("invalid historical applied topology"))?;
            if recorded != projected {
                return Err(invalid("historical topology differs from commit order"));
            }
        }
        let (authority, expected_delta) =
            if resolved_audit.is_some_and(|audit| audit.choice == ResolutionChoice::ForgetKnown) {
                forget_topology_delta(&projected, node.resource_id.as_str())?
            } else {
                (node.topology_authority.clone(), node.topology_delta.clone())
            };
        if delta != expected_delta {
            return Err(invalid(
                "manual topology delta differs from authorized action",
            ));
        }
        projected = projected
            .transition(&authority, &delta)
            .map_err(|_| invalid("committed topology cannot replay action delta"))?;
    }
    if &projected != current {
        return Err(invalid("committed topology differs from action progress"));
    }
    Ok(())
}

fn barrier_changes(
    delta: &TopologyDelta,
    historical: bool,
) -> Vec<(AppliedBarrier, AppliedBarrier)> {
    let (advances, replacements) = if historical {
        (
            &delta.advance_historical_barriers,
            &delta.replace_historical_barriers,
        )
    } else {
        (
            &delta.advance_current_barriers,
            &delta.replace_current_barriers,
        )
    };
    advances
        .iter()
        .map(|change| (change.before.clone(), change.after.clone()))
        .chain(
            replacements
                .iter()
                .map(|change| (change.before.clone(), change.after.clone())),
        )
        .collect()
}

fn reverse_items<T: Clone + Eq + Ord>(
    current: &[T],
    added: &[T],
    removed: &[T],
    changes: &[(T, T)],
) -> Result<Vec<T>, TaskDocumentError> {
    let mut previous = current.to_vec();
    for fact in added.iter().chain(changes.iter().map(|(_, after)| after)) {
        let position = previous
            .iter()
            .position(|item| item == fact)
            .ok_or_else(|| invalid("successful topology delta is absent from state"))?;
        previous.remove(position);
    }
    for fact in removed
        .iter()
        .chain(changes.iter().map(|(before, _)| before))
    {
        if previous.contains(fact) {
            return Err(invalid("successful topology delta duplicates prior fact"));
        }
        previous.push(fact.clone());
    }
    previous.sort();
    Ok(previous)
}

fn validate_mixed_predecessor_status(
    operation: &TaskOperationDocument,
    graph: &PlannedActionGraph,
) -> Result<(), TaskDocumentError> {
    let statuses = operation
        .actions
        .iter()
        .map(|(id, member)| {
            let value = match member {
                RecordedMember::Task(action) => match action.status {
                    TaskActionStatusRecord::Pending | TaskActionStatusRecord::Skipped => {
                        (false, false)
                    }
                    TaskActionStatusRecord::Succeeded => (true, true),
                    TaskActionStatusRecord::Running
                    | TaskActionStatusRecord::Failed
                    | TaskActionStatusRecord::Uncertain
                    | TaskActionStatusRecord::Resolved => (true, false),
                },
                RecordedMember::File(wire) => {
                    match wire
                        .as_ref()
                        .clone()
                        .into_action()
                        .map_err(|_| invalid("invalid graph predecessor file action"))?
                        .status()
                    {
                        ActionStatus::Pending | ActionStatus::Skipped => (false, false),
                        ActionStatus::Succeeded => (true, true),
                        ActionStatus::Running | ActionStatus::Failed | ActionStatus::Uncertain => {
                            (true, false)
                        }
                    }
                }
            };
            Ok((id.clone(), value))
        })
        .collect::<Result<BTreeMap<_, _>, TaskDocumentError>>()?;
    validate_started_predecessor_status(graph, &statuses)
}

fn validate_started_predecessor_status(
    graph: &PlannedActionGraph,
    statuses: &BTreeMap<String, (bool, bool)>,
) -> Result<(), TaskDocumentError> {
    let status = |id: &str| {
        statuses
            .get(id)
            .copied()
            .ok_or_else(|| invalid("graph predecessor action is absent"))
    };
    let barriers = graph
        .barriers
        .iter()
        .map(|barrier| (barrier.id.as_str(), barrier))
        .collect::<BTreeMap<_, _>>();
    for id in &graph.schedule {
        if !status(id)?.0 {
            continue;
        }
        for edge in graph.direct_edges.iter().filter(|edge| edge.to == *id) {
            if !status(&edge.from)?.1 {
                return Err(invalid(
                    "started mixed action lacks successful direct predecessor",
                ));
            }
        }
        for barrier in graph
            .barriers
            .iter()
            .filter(|barrier| barrier.output.contains(id))
        {
            for input in &barrier.input {
                if !status(input)?.1 {
                    return Err(invalid("started mixed action lacks successful stage input"));
                }
            }
            let ancestors = collect_barrier_ancestors(
                barrier.id.as_str(),
                &barriers,
                &mut BTreeSet::new(),
                &mut BTreeMap::new(),
            )
            .ok_or_else(|| invalid("invalid mixed stage barrier ancestors"))?;
            for ancestor in ancestors {
                let prior = barriers[ancestor.as_str()];
                for input in prior.input.iter().chain(&prior.output) {
                    if !status(input)?.1 {
                        return Err(invalid("started mixed action lacks successful prior stage"));
                    }
                }
            }
        }
    }
    Ok(())
}

fn validate_task_graph(graph: &PlannedActionGraph) -> Result<(), TaskDocumentError> {
    let nodes = graph
        .actions
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect::<BTreeMap<_, _>>();
    if graph
        .actions
        .windows(2)
        .any(|pair| pair[0].id >= pair[1].id)
        || graph.direct_edges.windows(2).any(|pair| {
            (&pair[0].from, &pair[0].to, pair[0].origin)
                >= (&pair[1].from, &pair[1].to, pair[1].origin)
        })
        || graph
            .barriers
            .windows(2)
            .any(|pair| pair[0].id >= pair[1].id)
        || graph.schedule.len() != nodes.len()
        || graph
            .schedule
            .iter()
            .any(|id| !nodes.contains_key(id.as_str()))
    {
        return Err(invalid("task graph order or membership is invalid"));
    }
    let mut available = graph.stale_topology_snapshot.clone();
    for id in &graph.schedule {
        let node = nodes[id.as_str()];
        if node.topology_authority.validate().is_err()
            || node
                .topology_delta
                .validate(&node.topology_authority)
                .is_err()
            || !topology_belongs_to_node(node, &available)
        {
            return Err(invalid("task graph topology authority is invalid"));
        }
        apply_projected_facts(&mut available, &node.topology_delta);
    }
    let actions_by_resource = graph
        .actions
        .iter()
        .map(|node| (&node.resource_id, node))
        .collect::<BTreeMap<_, _>>();
    if actions_by_resource.len() != graph.actions.len() {
        return Err(invalid("task graph repeats a resource ID"));
    }
    for node in &graph.actions {
        if node
            .topology_delta
            .advance_current_barriers
            .iter()
            .chain(&node.topology_delta.advance_historical_barriers)
            .any(|advance| {
                !graph.barriers.iter().any(|barrier| {
                    barrier.id == advance.after.id && barrier.output.contains(&node.id)
                })
            })
        {
            return Err(invalid("task graph barrier advance lacks output action"));
        }
        for fact in &node.topology_delta.add_current_direct {
            if let Some(predecessor) = actions_by_resource.get(&fact.from)
                && (!is_current_role(predecessor.role)
                    || !graph.direct_edges.iter().any(|edge| {
                        edge.from == predecessor.id
                            && edge.to == node.id
                            && edge.origin == fact.origin
                    }))
            {
                return Err(invalid("task graph direct addition lacks predecessor"));
            }
        }
        for fact in node
            .topology_delta
            .remove_current_direct
            .iter()
            .chain(&node.topology_delta.remove_historical_direct)
        {
            let stale_role = |resource_id: &FullyQualifiedResourceId| {
                actions_by_resource.get(resource_id).is_some_and(|action| {
                    matches!(
                        action.role,
                        ActionRole::StaleRemove | ActionRole::ForgetMissing
                    )
                })
            };
            let owner = if stale_role(&fact.to) {
                &fact.to
            } else if stale_role(&fact.from) {
                &fact.from
            } else {
                return Err(invalid("task graph direct removal has no stale owner"));
            };
            if owner != &node.resource_id {
                return Err(invalid("task graph direct removal has wrong owner"));
            }
        }
    }
    let positions = graph
        .schedule
        .iter()
        .enumerate()
        .map(|(position, id)| (id.as_str(), position))
        .collect::<BTreeMap<_, _>>();
    let mut outgoing = BTreeMap::<&str, Vec<&str>>::new();
    for edge in &graph.direct_edges {
        let (Some(from), Some(to)) = (nodes.get(edge.from.as_str()), nodes.get(edge.to.as_str()))
        else {
            return Err(invalid("task graph direct edge names an absent action"));
        };
        if edge.origin != "depends_on"
            || !is_current_role(from.role)
            || !is_current_role(to.role)
            || positions[edge.from.as_str()] >= positions[edge.to.as_str()]
        {
            return Err(invalid("task graph direct edge violates schedule"));
        }
        outgoing
            .entry(edge.from.as_str())
            .or_default()
            .push(edge.to.as_str());
    }
    let barriers = graph
        .barriers
        .iter()
        .map(|barrier| (barrier.id.as_str(), barrier))
        .collect::<BTreeMap<_, _>>();
    let mut current_outputs = BTreeSet::new();
    for barrier in &graph.barriers {
        let stale = barrier.id.starts_with("stale/");
        if !(stage_id_is_canonical(&barrier.id) || stale)
            || !is_sorted_unique(&barrier.after)
            || !is_sorted_unique(&barrier.input)
            || !is_sorted_unique(&barrier.output)
            || !is_sorted_unique(&barrier.provenance)
            || barrier
                .after
                .iter()
                .any(|id| !barriers.contains_key(id.as_str()))
            || barrier.provenance.iter().any(|id| {
                FullyQualifiedResourceId::parse(id).is_err() && !stage_id_is_canonical(id)
            })
            || (stale && !barrier.after.is_empty())
            || (!stale
                && barrier
                    .after
                    .iter()
                    .any(|id| stage_root(id) != stage_root(&barrier.id)))
        {
            return Err(invalid("task graph barrier is invalid"));
        }
        for id in barrier.input.iter().chain(&barrier.output) {
            let Some(node) = nodes.get(id.as_str()) else {
                return Err(invalid("task graph barrier names absent action"));
            };
            if stale == is_current_role(node.role) {
                return Err(invalid("task graph barrier action role is invalid"));
            }
        }
        if !stale && barrier.output.iter().any(|id| !current_outputs.insert(id)) {
            return Err(invalid("task graph output occurs in multiple barriers"));
        }
        for input in &barrier.input {
            for output in &barrier.output {
                if positions[input.as_str()] >= positions[output.as_str()] {
                    return Err(invalid("task graph barrier violates schedule"));
                }
                outgoing
                    .entry(input.as_str())
                    .or_default()
                    .push(output.as_str());
            }
        }
    }
    let mut ancestors = BTreeMap::new();
    for barrier in &graph.barriers {
        if collect_barrier_ancestors(
            barrier.id.as_str(),
            &barriers,
            &mut BTreeSet::new(),
            &mut ancestors,
        )
        .is_none()
        {
            return Err(invalid("task graph barrier cycle"));
        }
    }
    for barrier in &graph.barriers {
        for predecessor in &ancestors[barrier.id.as_str()] {
            let previous = barriers[predecessor.as_str()];
            for from in &previous.output {
                for to in &barrier.output {
                    if positions[from.as_str()] >= positions[to.as_str()] {
                        return Err(invalid("task graph predecessor barrier violates schedule"));
                    }
                    outgoing.entry(from.as_str()).or_default().push(to.as_str());
                }
            }
        }
    }
    if nodes.keys().any(|id| graph_cycle(id, &outgoing)) {
        return Err(invalid("task graph has an action cycle"));
    }
    Ok(())
}

fn task_abort_reason(
    graph: &PlannedActionGraph,
    initiator: &str,
    candidate: &str,
) -> Result<TaskSkipReason, TaskDocumentError> {
    let mut outgoing = BTreeMap::<String, BTreeSet<String>>::new();
    for edge in &graph.direct_edges {
        outgoing
            .entry(edge.from.clone())
            .or_default()
            .insert(edge.to.clone());
    }
    for barrier in &graph.barriers {
        for from in &barrier.input {
            outgoing
                .entry(from.clone())
                .or_default()
                .insert(barrier.id.clone());
        }
        for predecessor in &barrier.after {
            outgoing
                .entry(predecessor.clone())
                .or_default()
                .insert(barrier.id.clone());
        }
        for output in &barrier.output {
            outgoing
                .entry(barrier.id.clone())
                .or_default()
                .insert(output.clone());
        }
    }
    let mut pending = vec![initiator.to_owned()];
    let mut visited = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if !visited.insert(id.clone()) {
            continue;
        }
        if id == candidate && id != initiator {
            return Ok(TaskSkipReason::Dependency {
                blocking_action_id: initiator.to_owned(),
            });
        }
        if let Some(next) = outgoing.get(&id) {
            pending.extend(next.iter().cloned());
        }
    }
    Ok(TaskSkipReason::GlobalAbort {
        initiating_action_id: initiator.to_owned(),
    })
}

fn same_wire(left: &impl Serialize, right: &impl Serialize) -> Result<bool, TaskDocumentError> {
    let encode = |value| {
        serde_json::to_value(value).map_err(|error| TaskDocumentError::Decode(error.to_string()))
    };
    Ok(encode(left)?
        == serde_json::to_value(right)
            .map_err(|error| TaskDocumentError::Decode(error.to_string()))?)
}

fn check_resolution_continuity(
    previous: &TaskOperationDocument,
    next: &TaskOperationDocument,
) -> Result<(), TaskDocumentError> {
    if previous.all_actions_terminal()
        || previous.desired_hash != next.desired_hash
        || previous.schedule != next.schedule
        || !same_wire(&previous.graph, &next.graph)?
        || previous.actions.len() != next.actions.len()
    {
        return Err(invalid("historical operation changed across resolutions"));
    }
    for (id, action) in &previous.actions {
        let next_action = next
            .actions
            .get(id)
            .ok_or_else(|| invalid("historical operation lost an action"))?;
        let terminal = action.terminal_file()
            || action.task().is_some_and(|task| {
                matches!(
                    task.status,
                    TaskActionStatusRecord::Resolved
                        | TaskActionStatusRecord::Succeeded
                        | TaskActionStatusRecord::Failed
                        | TaskActionStatusRecord::Skipped
                )
            });
        if terminal {
            if !same_wire(action, next_action)? {
                return Err(invalid("historical terminal action changed"));
            }
        } else {
            let facts = |member: &RecordedMember| -> Result<serde_json::Value, TaskDocumentError> {
                let mut value = serde_json::to_value(member)
                    .map_err(|error| TaskDocumentError::Decode(error.to_string()))?;
                let fields = value.as_object_mut().expect("recorded actions are objects");
                for progress in [
                    "status",
                    "launch_attempted",
                    "verified_outcome",
                    "temporary_staged",
                    "publication_attempted",
                ] {
                    fields.remove(progress);
                }
                Ok(value)
            };
            if facts(action)? != facts(next_action)? {
                return Err(invalid("historical scheduled action facts changed"));
            }
            if let Some(task) = action.task() {
                let next_task = next_action
                    .task()
                    .ok_or_else(|| invalid("historical task changed kind"))?;
                if matches!(
                    next_task.status,
                    TaskActionStatusRecord::Pending | TaskActionStatusRecord::Skipped
                ) || (task.launch_attempted && !next_task.launch_attempted)
                    || (task.verified_outcome.is_some()
                        && task.verified_outcome != next_task.verified_outcome)
                {
                    return Err(invalid("historical task progress regressed"));
                }
            }
        }
    }
    for (id, reason) in &previous.skip_reasons {
        if next.skip_reasons.get(id) != Some(reason) {
            return Err(invalid("historical skip reason changed"));
        }
    }
    Ok(())
}

fn validate_task_material(
    action: &TaskActionRecord,
    state_directory: &Path,
    resource_id: &FullyQualifiedResourceId,
    allow_missing_artifact: bool,
    missing_old_observe: bool,
) -> Result<(), TaskDocumentError> {
    if (allow_missing_artifact)
        && physically_missing_artifact(state_directory, &action.resource_id, &action.artifact)
    {
        if action.validate_without_manifest().is_err() {
            return Err(invalid("missing artifact has malformed task action"));
        }
    } else {
        let manifest = verified_manifest(state_directory, resource_id, &action.artifact)?;
        if missing_old_observe && action.kind != TaskActionKindRecord::Run {
            let mut checked = action.clone();
            checked
                .old_effect
                .as_mut()
                .expect("missing old observe has old effect")
                .observe = Some(manifest.observe.clone());
            checked
                .validate(&manifest)
                .map_err(|_| invalid("task action differs from present old artifact"))?;
        } else {
            action
                .validate(&manifest)
                .map_err(|_| invalid("invalid task action record"))?;
        }
    }
    if action.kind == TaskActionKindRecord::Run
        && let Some(old) = &action.old_effect
    {
        let old_manifest = if (allow_missing_artifact)
            && physically_missing_artifact(state_directory, &action.resource_id, &old.artifact)
        {
            None
        } else {
            Some(verified_manifest(
                state_directory,
                resource_id,
                &old.artifact,
            )?)
        };
        let old_member = TaskKnownMember {
            definition_hash: action
                .old_definition_hash
                .clone()
                .ok_or_else(|| invalid("repeated run lacks old definition hash"))?,
            effect: old.clone(),
        };
        if let Some(old_manifest) = old_manifest {
            if old.observe.is_none() {
                validate_known_with_missing_observe(
                    &old_member,
                    &action.resource_id,
                    &old_manifest,
                )?;
            } else {
                old_member
                    .validate(&action.resource_id, &old_manifest)
                    .map_err(|_| invalid("invalid old task effect in repeated run"))?;
            }
        } else {
            old_member
                .validate_without_manifest(&action.resource_id)
                .map_err(|_| invalid("invalid old task effect with missing artifact"))?;
        }
    }
    Ok(())
}

fn verified_manifest(
    state_directory: &Path,
    id: &FullyQualifiedResourceId,
    reference: &ArtifactReference,
) -> Result<TaskArtifactManifestRecord, TaskDocumentError> {
    let artifact = verify_task_artifact(state_directory, id, reference)
        .map_err(|_| invalid("task artifact is missing or invalid"))?;
    serde_json::from_value(artifact.manifest().clone())
        .map_err(|_| invalid("task artifact manifest has invalid typed fields"))
}

fn validate_known_with_missing_observe(
    member: &TaskKnownMember,
    resource_id: &str,
    manifest: &TaskArtifactManifestRecord,
) -> Result<(), TaskDocumentError> {
    if member.effect.observe.is_some() {
        return Err(invalid(
            "missing-observe exception received a complete Known member",
        ));
    }
    let mut checked = member.clone();
    checked.effect.observe = Some(manifest.observe.clone());
    checked
        .validate(resource_id, manifest)
        .map_err(|_| invalid("missing-observe Known differs from present old artifact"))
}

fn physically_missing_artifact(
    state_directory: &Path,
    resource_id: &str,
    reference: &ArtifactReference,
) -> bool {
    if reference.validate(resource_id).is_err() {
        return false;
    }
    let mut path = state_directory.to_owned();
    for component in Path::new(&reference.path).components() {
        path.push(component.as_os_str());
        match std::fs::symlink_metadata(&path) {
            Ok(metadata)
                if metadata.is_dir() && !crate::filesystem::is_link_or_reparse_point(&metadata) => {
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
            _ => return false,
        }
    }
    false
}

#[cfg(test)]
mod schema_tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::{
        TaskDocumentError, TaskStateDocument, file_update_touches_task_known,
        validate_started_predecessor_status,
    };
    use crate::domain::ids::FullyQualifiedResourceId;
    use crate::domain::plan::{GraphBarrier, GraphDirectEdge, PlannedActionGraph};
    use crate::state::operation::RecordedKnownStateUpdate;

    #[test]
    fn older_schema_is_classified_before_its_old_shape_is_decoded() {
        let bytes = br#"{"schema_version":6,"resources":{}}"#;
        assert!(matches!(
            TaskStateDocument::decode(bytes, std::path::Path::new("/unused")),
            Err(TaskDocumentError::UnsupportedSchema { actual: 6 })
        ));
    }

    #[test]
    fn mixed_start_requires_successful_direct_predecessor_in_both_directions() {
        for (predecessor, successor) in [("file", "task"), ("task", "file")] {
            let graph = PlannedActionGraph {
                direct_edges: vec![GraphDirectEdge {
                    from: predecessor.into(),
                    to: successor.into(),
                    origin: "depends_on",
                }],
                schedule: vec![predecessor.into(), successor.into()],
                ..PlannedActionGraph::default()
            };
            for predecessor_status in [(false, false), (true, false)] {
                let statuses = BTreeMap::from([
                    (predecessor.into(), predecessor_status),
                    (successor.into(), (true, false)),
                ]);
                assert!(validate_started_predecessor_status(&graph, &statuses).is_err());
            }
            let statuses = BTreeMap::from([
                (predecessor.into(), (true, true)),
                (successor.into(), (true, false)),
            ]);
            assert!(validate_started_predecessor_status(&graph, &statuses).is_ok());
            let statuses = BTreeMap::from([
                (predecessor.into(), (false, false)),
                (successor.into(), (false, false)),
            ]);
            assert!(validate_started_predecessor_status(&graph, &statuses).is_ok());
        }
    }

    #[test]
    fn mixed_start_requires_successful_stage_input() {
        let graph = PlannedActionGraph {
            barriers: vec![GraphBarrier {
                id: "stage".into(),
                after: vec![],
                input: vec!["file".into()],
                output: vec!["task".into()],
                provenance: vec![],
            }],
            schedule: vec!["file".into(), "task".into()],
            ..PlannedActionGraph::default()
        };
        let statuses = BTreeMap::from([
            ("file".into(), (false, false)),
            ("task".into(), (true, false)),
        ]);
        assert!(validate_started_predecessor_status(&graph, &statuses).is_err());
    }

    #[test]
    fn mixed_skip_cannot_name_a_later_successful_file_action() {
        use super::{
            PersistedKnownResource, ResourceMember, TaskOperationDocument, TaskSkipReason,
        };
        use crate::domain::{
            file_link::ResolvedFileLink,
            known::{KnownFileLink, KnownResource},
            paths::ResolvedPath,
            plan::{ActionRole, GraphAction, PlannedAction},
        };
        use crate::state::operation::{ActionStatus, RecordedAction};

        let removal = |name: &str| {
            let resource = ResolvedFileLink::new(
                FullyQualifiedResourceId::parse(&format!("base/{name}")).unwrap(),
                ResolvedPath::new(std::env::temp_dir().join("source")).unwrap(),
                ResolvedPath::new(std::env::temp_dir().join(name)).unwrap(),
            )
            .unwrap();
            let known = KnownFileLink::from_resolved(&resource);
            let action =
                RecordedAction::from_action(&PlannedAction::remove_link(known.clone())).unwrap();
            (KnownResource::FileLink(known), action)
        };
        let (known, mut skipped) = removal("skipped");
        skipped.mark_without_known(ActionStatus::Skipped).unwrap();
        let (_, mut succeeded) = removal("initiator");
        succeeded.mark_running().unwrap();
        succeeded.mark_succeeded().unwrap();
        for (schedule, valid) in [
            (["initiator", "skipped"], true),
            (["skipped", "initiator"], false),
        ] {
            let graph = PlannedActionGraph {
                schedule: schedule.map(str::to_owned).into(),
                actions: [("initiator", &succeeded), ("skipped", &skipped)]
                    .into_iter()
                    .map(|(id, action)| GraphAction {
                        id: id.into(),
                        resource_id: action.resource_id().clone(),
                        role: ActionRole::StaleRemove,
                        topology_authority: Default::default(),
                        topology_delta: Default::default(),
                    })
                    .collect(),
                ..PlannedActionGraph::default()
            };
            let mut operation = TaskOperationDocument::new_mixed(
                "operation".into(),
                format!("sha256:{}", "0".repeat(64)),
                BTreeMap::from([
                    ("skipped".into(), skipped.clone()),
                    ("initiator".into(), succeeded.clone()),
                ]),
                BTreeMap::new(),
                graph.clone(),
            )
            .unwrap();
            operation.skip_reasons.insert(
                "skipped".into(),
                TaskSkipReason::GlobalAbort {
                    initiating_action_id: "initiator".into(),
                },
            );
            let mut state = TaskStateDocument::empty();
            state.resources.insert(
                "base/skipped".into(),
                ResourceMember::File(PersistedKnownResource::from_known(&known).unwrap()),
            );
            state.set_operation(operation).unwrap();
            let decoded =
                TaskStateDocument::decode(&state.snapshot_bytes().unwrap(), &std::env::temp_dir());
            if valid {
                assert!(decoded.is_ok(), "{decoded:?}");
            } else {
                let error = decoded.unwrap_err();
                assert!(
                    error.to_string().contains("task skip cause is invalid"),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn file_update_may_not_remove_task_known_identity() {
        let id = FullyQualifiedResourceId::parse("base/task").unwrap();
        let task_ids = BTreeSet::from([id.as_str()]);
        assert!(file_update_touches_task_known(
            &RecordedKnownStateUpdate::RemoveMissing {
                resource_id: id.clone(),
            },
            &task_ids,
        ));
    }
}
