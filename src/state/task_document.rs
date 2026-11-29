//! Internal schema-7 task state reader while normal commands retain their task gate.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::domain::hashes::DesiredHash;
use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::known::{AppliedBarrier, AppliedLifecycleTopology, KnownState, TopologyDelta};
use crate::domain::plan::{ActionRole, PlannedActionGraph};
use crate::state::codec::{
    PersistedKnownResource, PersistedOperationGraph, PersistedRecordedAction, PersistedTopology,
};
use crate::state::operation::{
    ActionId, OperationId, OperationRecord, RecordedAction, apply_projected_facts,
    collect_barrier_ancestors, graph_cycle, is_current_role, is_sorted_unique,
    stage_id_is_canonical, stage_root, topology_belongs_to_node,
};
use crate::state::task_artifact::{ArtifactReference, verify_task_artifact};
use crate::state::task_record::{
    TaskActionKindRecord, TaskActionRecord, TaskActionStatusRecord, TaskArtifactManifestRecord,
    TaskKnownMember, TaskKnownOrigin,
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
    active_operation: Option<TaskOperationDocument>,
    manual_resolutions: Vec<serde_json::Value>,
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

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum RecordedMember {
    File(Box<PersistedRecordedAction>),
    Task(Box<TaskActionRecord>),
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum TaskSkipReason {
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
    Decode(String),
    Repository(String),
}

impl std::fmt::Display for TaskDocumentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) => formatter.write_str(message),
            Self::Decode(message) => formatter.write_str(message),
            Self::Repository(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for TaskDocumentError {}

fn invalid(message: &'static str) -> TaskDocumentError {
    TaskDocumentError::Invalid(message)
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
        let document: Self = serde_json::from_slice(bytes)
            .map_err(|error| TaskDocumentError::Decode(error.to_string()))?;
        document.validate(state_directory)?;
        Ok(document)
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

    fn validate(&self, state_directory: &Path) -> Result<(), TaskDocumentError> {
        if self.schema_version != 7 || !self.manual_resolutions.is_empty() {
            return Err(invalid("unsupported task state schema or manual audit"));
        }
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
                    if member.effect.origin != TaskKnownOrigin::Execution {
                        return Err(invalid("manual task Known requires a matching audit"));
                    }
                    let manifest =
                        verified_manifest(state_directory, &id, &member.effect.artifact)?;
                    member
                        .validate(raw_id, &manifest)
                        .map_err(|_| invalid("invalid task Known member"))?;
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
            operation.validate(state_directory, &task_known, &file_known, &topology)?;
        }
        Ok(())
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
}

impl TaskOperationDocument {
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
            ),
            RecordedMember::File(action) => action
                .as_ref()
                .clone()
                .into_action()
                .is_ok_and(|action| action.status().closes_operation()),
        })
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
        let status = self
            .task_action(&initiator.id)
            .map(|action| action.status)
            .ok_or_else(|| invalid("abort initiator is not a task action"))?;
        if !matches!(
            status,
            TaskActionStatusRecord::Failed | TaskActionStatusRecord::Uncertain
        ) {
            return Err(invalid("abort initiator has no failed or uncertain result"));
        }
        for id in &self.schedule {
            if id == &initiator.id {
                continue;
            }
            let Some(member) = self.actions.get_mut(id) else {
                return Err(invalid("scheduled action is absent"));
            };
            match member {
                RecordedMember::Task(action)
                    if action.status == TaskActionStatusRecord::Pending =>
                {
                    action.status = TaskActionStatusRecord::Skipped;
                    self.skip_reasons
                        .insert(id.clone(), task_abort_reason(&graph, &initiator.id, id)?);
                }
                RecordedMember::File(action) => {
                    let status = action
                        .as_ref()
                        .clone()
                        .into_action()
                        .map_err(|_| invalid("invalid file action in mixed operation"))?
                        .status();
                    if status == crate::state::operation::ActionStatus::Pending {
                        return Err(invalid(
                            "mixed pending file action requires file operation recovery",
                        ));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(crate) fn task_action(&self, id: &str) -> Option<&TaskActionRecord> {
        self.actions.get(id).and_then(RecordedMember::task)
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
        validate_task_graph(&graph)?;
        validate_committed_topology(self, &graph, topology)?;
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
            if action.status == TaskActionStatusRecord::Resolved {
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
            let manifest = verified_manifest(state_directory, &resource_id, &action.artifact)?;
            action
                .validate(&manifest)
                .map_err(|_| invalid("invalid task action record"))?;
            if action.kind == TaskActionKindRecord::Run
                && let Some(old) = &action.old_effect
            {
                let old_manifest = verified_manifest(state_directory, &resource_id, &old.artifact)?;
                let old_member = TaskKnownMember {
                    definition_hash: action
                        .old_definition_hash
                        .clone()
                        .ok_or_else(|| invalid("repeated run lacks old definition hash"))?,
                    effect: old.clone(),
                };
                old_member
                    .validate(&action.resource_id, &old_manifest)
                    .map_err(|_| invalid("invalid old task effect in repeated run"))?;
            }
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
                    TaskActionStatusRecord::Failed | TaskActionStatusRecord::Uncertain
                ),
                RecordedMember::File(wire) => matches!(
                    wire.as_ref()
                        .clone()
                        .into_action()
                        .map_err(|_| invalid("invalid abort file action"))?
                        .status(),
                    crate::state::operation::ActionStatus::Failed
                        | crate::state::operation::ActionStatus::Uncertain
                ),
            };
            if !aborted || *reason != task_abort_reason(&graph, initiator, id)? {
                return Err(invalid("task skip cause is invalid"));
            }
        }
        Ok(())
    }
}

fn validate_committed_topology(
    operation: &TaskOperationDocument,
    graph: &PlannedActionGraph,
    current: &AppliedLifecycleTopology,
) -> Result<(), TaskDocumentError> {
    let mut successful = Vec::new();
    for id in &graph.schedule {
        let member = operation
            .actions
            .get(id)
            .ok_or_else(|| invalid("scheduled action is absent"))?;
        let succeeded = match member {
            RecordedMember::Task(action) => action.status == TaskActionStatusRecord::Succeeded,
            RecordedMember::File(action) => {
                action
                    .as_ref()
                    .clone()
                    .into_action()
                    .map_err(|_| invalid("invalid file action"))?
                    .status()
                    == crate::state::operation::ActionStatus::Succeeded
            }
        };
        if succeeded {
            let node = graph
                .actions
                .iter()
                .find(|node| node.id == *id)
                .ok_or_else(|| invalid("successful graph action is absent"))?;
            successful.push(node);
        }
    }
    let mut projected = current.clone();
    for node in successful.iter().rev() {
        let delta = &node.topology_delta;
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
    for node in successful {
        projected = projected
            .transition(&node.topology_authority, &node.topology_delta)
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
    let mut outgoing = BTreeMap::<&str, BTreeSet<&str>>::new();
    for edge in &graph.direct_edges {
        outgoing
            .entry(edge.from.as_str())
            .or_default()
            .insert(edge.to.as_str());
    }
    let barriers = graph
        .barriers
        .iter()
        .map(|barrier| (barrier.id.as_str(), barrier))
        .collect::<BTreeMap<_, _>>();
    for barrier in &graph.barriers {
        for from in &barrier.input {
            for to in &barrier.output {
                outgoing
                    .entry(from.as_str())
                    .or_default()
                    .insert(to.as_str());
            }
        }
        let ancestors = collect_barrier_ancestors(
            barrier.id.as_str(),
            &barriers,
            &mut BTreeSet::new(),
            &mut BTreeMap::new(),
        )
        .ok_or_else(|| invalid("invalid abort barrier graph"))?;
        for predecessor in ancestors {
            for from in &barriers[predecessor.as_str()].output {
                for to in &barrier.output {
                    outgoing
                        .entry(from.as_str())
                        .or_default()
                        .insert(to.as_str());
                }
            }
        }
    }
    let mut pending = vec![initiator];
    let mut visited = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if !visited.insert(id) {
            continue;
        }
        if id == candidate && id != initiator {
            return Ok(TaskSkipReason::Dependency {
                blocking_action_id: initiator.to_owned(),
            });
        }
        if let Some(next) = outgoing.get(id) {
            pending.extend(next.iter().copied());
        }
    }
    Ok(TaskSkipReason::GlobalAbort {
        initiating_action_id: initiator.to_owned(),
    })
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
