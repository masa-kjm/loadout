//! State repository adapter for internal task execution and recovery.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::application::task::{TaskActionBackend, TaskObserveError, recorded_observe_approval};
use crate::application::task_builder::{TaskBuildError, build_task_action};
use crate::domain::paths::ResolvedPath;
use crate::domain::plan::PlannedActionGraph;
use crate::domain::plan::PlannedTaskAction;
use crate::executor::task::verify_pinned;
use crate::inspection::task_approval::ApprovalSet;
use crate::resolver::ResolvedApplyInput;
use crate::resolver::{TaskSourceProof, TaskSourceRole};
use crate::state::task_artifact::verify_task_artifact;
use crate::state::task_document::{TaskDocumentError, TaskLockedDocument, TaskOperationDocument};
use crate::state::task_record::{
    TaskActionKindRecord, TaskActionRecord, TaskArtifactManifestRecord, TaskArtifactRoleRecord,
    TaskConditionRecord, TaskObservationResultRecord, TaskObservationSourceRecord,
    TaskVerifiedOutcome,
};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TASK_OPERATION: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub(crate) enum PlannedTaskExecutionError {
    State(TaskDocumentError),
    Build(TaskBuildError),
    Execute(crate::application::task::TaskCoordinatorError<TaskDocumentError>),
    RecoveryRequired,
}

#[derive(Debug)]
pub(crate) enum TaskRecoveryError {
    State(TaskDocumentError),
    Execute(crate::application::task::TaskCoordinatorError<TaskDocumentError>),
}

/// Reconciles only recorded task facts; a caller must plan again after any retained operation.
pub(crate) fn recover_active_task_operation<O>(
    state_directory: ResolvedPath,
    approvals: ApprovalSet,
    observe: O,
) -> Result<bool, TaskRecoveryError>
where
    O: FnMut(
        &TaskActionRecord,
        TaskObservationSourceRecord,
        &Path,
    ) -> Result<TaskObservationResultRecord, TaskObserveError>,
{
    let path = state_directory.as_path().to_path_buf();
    let locked = TaskLockedDocument::open(state_directory).map_err(TaskRecoveryError::State)?;
    let Some(operation) = locked.document().operation() else {
        return Ok(false);
    };
    let graph = operation.graph().map_err(TaskRecoveryError::State)?;
    for action in operation.task_actions() {
        if action.kind == TaskActionKindRecord::Release
            && action.status == crate::state::task_record::TaskActionStatusRecord::Running
            && !TaskApprovalPolicy::Checked(approvals.clone())
                .allows(action, TaskObservationSourceRecord::Old)
        {
            return Err(TaskRecoveryError::State(TaskDocumentError::Invalid(
                "task recovery observe is unapproved",
            )));
        }
    }
    let mut backend = TaskRepositoryBackend {
        state_directory: path.clone(),
        operation_id: operation.id().to_owned(),
        desired_hash: operation.desired_hash().to_owned(),
        graph,
        observe,
        approvals: TaskApprovalPolicy::Checked(approvals),
        source_proofs: BTreeMap::new(),
        locked,
    };
    let schedule = backend
        .locked
        .document()
        .operation()
        .expect("operation was checked")
        .schedule()
        .to_vec();
    for id in schedule {
        let Some(action) = backend
            .locked
            .document()
            .operation()
            .and_then(|operation| operation.task_action(&id))
            .cloned()
        else {
            let operation = backend
                .locked
                .document()
                .operation()
                .expect("operation was checked");
            let terminal_file = operation
                .actions
                .get(&id)
                .is_some_and(|member| member.terminal_file());
            if terminal_file {
                continue;
            }
            return Err(TaskRecoveryError::State(TaskDocumentError::Invalid(
                "recorded nonterminal file action requires file recovery",
            )));
        };
        if action.status == crate::state::task_record::TaskActionStatusRecord::Running {
            let result = crate::application::task::recover_action(&path, &action, &mut backend)
                .map_err(TaskRecoveryError::Execute)?;
            if result != crate::application::task::TaskActionResult::Succeeded {
                backend
                    .abort_after(&action)
                    .map_err(TaskRecoveryError::State)?;
            }
        } else if action.status == crate::state::task_record::TaskActionStatusRecord::Pending {
            backend
                .locked
                .transition(|document| {
                    document
                        .operation_mut()
                        .ok_or(TaskDocumentError::Invalid("no active task operation"))?
                        .recover_pending_task(&id)
                })
                .map_err(TaskRecoveryError::State)?;
        }
    }
    let terminal = backend
        .locked
        .document()
        .operation()
        .expect("operation is retained")
        .all_actions_terminal();
    if terminal {
        backend
            .locked
            .transition(|document| document.close_operation())
            .map_err(TaskRecoveryError::State)?;
        let _ = backend.locked.collect_orphan_artifacts();
    }
    Ok(true)
}

/// Internal task-only entry used until manual resolution permits the normal CLI gate to open.
#[allow(clippy::too_many_arguments)] // The internal coordinator receives the complete approved plan and observation boundary.
pub(crate) fn execute_planned_tasks<O>(
    state_directory: ResolvedPath,
    approvals: ApprovalSet,
    environment_config: &str,
    desired_hash: &str,
    graph: PlannedActionGraph,
    actions: &[PlannedTaskAction],
    resolved: &ResolvedApplyInput,
    observe: O,
) -> Result<Vec<crate::application::task::TaskActionResult>, PlannedTaskExecutionError>
where
    O: FnMut(
        &TaskActionRecord,
        TaskObservationSourceRecord,
        &Path,
    ) -> Result<TaskObservationResultRecord, TaskObserveError>,
{
    let mut observe = observe;
    if recover_active_task_operation(
        state_directory.clone(),
        approvals.clone(),
        |action, source, root| observe(action, source, root),
    )
    .map_err(|error| {
        PlannedTaskExecutionError::State(TaskDocumentError::Repository(format!(
            "task recovery failed: {error:?}"
        )))
    })? {
        return Err(PlannedTaskExecutionError::RecoveryRequired);
    }
    let operation_id = format!(
        "task-{}-{}",
        std::process::id(),
        NEXT_TASK_OPERATION.fetch_add(1, Ordering::Relaxed)
    );
    let state_path = state_directory.as_path().to_path_buf();
    let backend = TaskRepositoryBackend::new(
        state_directory,
        operation_id,
        desired_hash.to_owned(),
        graph,
        observe,
    )
    .map_err(PlannedTaskExecutionError::State)?
    .with_approvals(approvals);
    let mut records = Vec::new();
    let mut proofs = BTreeMap::new();
    for action in actions {
        let id = action.resource_id();
        let source_proofs = resolved
            .verified_task_sources()
            .get(id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let old = backend.locked().document().task_known(id.as_str());
        let record = build_task_action(action, old, environment_config, &state_path, source_proofs)
            .map_err(PlannedTaskExecutionError::Build)?;
        records.push(record);
        if !source_proofs.is_empty() {
            proofs.insert(id.as_str().to_owned(), source_proofs.to_vec());
        }
    }
    let mut by_resource = records
        .into_iter()
        .map(|record| (record.resource_id.clone(), record))
        .collect::<BTreeMap<_, _>>();
    let records = backend
        .graph
        .schedule
        .iter()
        .map(|action_id| {
            let node = backend
                .graph
                .actions
                .iter()
                .find(|node| &node.id == action_id)
                .ok_or(PlannedTaskExecutionError::State(
                    TaskDocumentError::Invalid("schedule names absent graph action"),
                ))?;
            by_resource
                .remove(node.resource_id.as_str())
                .ok_or(PlannedTaskExecutionError::State(
                    TaskDocumentError::Invalid("schedule names absent task action"),
                ))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !by_resource.is_empty() {
        return Err(PlannedTaskExecutionError::State(
            TaskDocumentError::Invalid("unscheduled task action"),
        ));
    }
    let mut backend = backend.with_source_proofs(proofs);
    crate::application::task::execute_actions(&state_path, &records, &mut backend)
        .map_err(PlannedTaskExecutionError::Execute)
}

/// The callback performs approved old/desired observation from the recorded artifact.
pub(crate) struct TaskRepositoryBackend<O> {
    state_directory: PathBuf,
    locked: TaskLockedDocument,
    operation_id: String,
    desired_hash: String,
    graph: PlannedActionGraph,
    observe: O,
    approvals: TaskApprovalPolicy,
    source_proofs: BTreeMap<String, Vec<TaskSourceProof>>,
}

enum TaskApprovalPolicy {
    Checked(ApprovalSet),
    #[cfg(test)]
    AllowAllForTest,
}

impl TaskApprovalPolicy {
    fn allows(&self, action: &TaskActionRecord, source: TaskObservationSourceRecord) -> bool {
        let Ok(required) = recorded_observe_approval(action, source) else {
            return false;
        };
        match self {
            Self::Checked(approvals) => approvals.is_allowed(&required),
            #[cfg(test)]
            Self::AllowAllForTest => true,
        }
    }
}

impl<O> TaskRepositoryBackend<O>
where
    O: FnMut(
        &TaskActionRecord,
        TaskObservationSourceRecord,
        &Path,
    ) -> Result<TaskObservationResultRecord, TaskObserveError>,
{
    pub(crate) fn new(
        state_directory: crate::domain::paths::ResolvedPath,
        operation_id: String,
        desired_hash: String,
        graph: PlannedActionGraph,
        observe: O,
    ) -> Result<Self, TaskDocumentError> {
        let path = state_directory.as_path().to_path_buf();
        let locked = TaskLockedDocument::open(state_directory)?;
        Ok(Self {
            state_directory: path,
            locked,
            operation_id,
            desired_hash,
            graph,
            observe,
            approvals: TaskApprovalPolicy::Checked(ApprovalSet::new(&[])),
            source_proofs: BTreeMap::new(),
        })
    }

    pub(crate) fn with_approvals(mut self, approvals: ApprovalSet) -> Self {
        self.approvals = TaskApprovalPolicy::Checked(approvals);
        self
    }

    #[cfg(test)]
    fn new_approved_for_test(
        state_directory: crate::domain::paths::ResolvedPath,
        operation_id: String,
        desired_hash: String,
        graph: PlannedActionGraph,
        observe: O,
    ) -> Result<Self, TaskDocumentError> {
        let mut backend = Self::new(state_directory, operation_id, desired_hash, graph, observe)?;
        backend.approvals = TaskApprovalPolicy::AllowAllForTest;
        Ok(backend)
    }

    pub(crate) fn with_source_proofs(
        mut self,
        proofs: BTreeMap<String, Vec<TaskSourceProof>>,
    ) -> Self {
        self.source_proofs = proofs;
        self
    }

    pub(crate) fn locked(&self) -> &TaskLockedDocument {
        &self.locked
    }

    fn action_id(&self, action: &TaskActionRecord) -> Result<String, TaskDocumentError> {
        self.graph
            .actions
            .iter()
            .find(|node| node.resource_id.as_str() == action.resource_id)
            .map(|node| node.id.clone())
            .ok_or(TaskDocumentError::Invalid(
                "task action is absent from graph",
            ))
    }

    fn change_action(
        &mut self,
        action: &TaskActionRecord,
        change: impl FnOnce(
            &mut TaskActionRecord,
            &TaskArtifactManifestRecord,
        ) -> Result<(), TaskDocumentError>,
    ) -> Result<(), TaskDocumentError> {
        let id = self.action_id(action)?;
        let manifest = manifest_for(&self.state_directory, action)?;
        self.locked.transition(|document| {
            let operation = document
                .operation_mut()
                .ok_or(TaskDocumentError::Invalid("no active task operation"))?;
            let recorded = operation
                .task_action_mut(&id)
                .ok_or(TaskDocumentError::Invalid("task action is absent"))?;
            if recorded != action {
                return Err(TaskDocumentError::Invalid(
                    "task action changed before progress update",
                ));
            }
            change(recorded, &manifest)
        })
    }

    fn commit(&mut self, action: &TaskActionRecord) -> Result<(), TaskDocumentError> {
        let id = self.action_id(action)?;
        self.locked.transition(|document| {
            let recorded = document
                .operation()
                .and_then(|operation| operation.task_action(&id))
                .ok_or(TaskDocumentError::Invalid("task action is absent"))?;
            if recorded != action {
                return Err(TaskDocumentError::Invalid(
                    "task action changed before success commit",
                ));
            }
            document.commit_task_success(&id)
        })
    }

    fn verify_source_proofs(
        &self,
        action: &TaskActionRecord,
        manifest: &TaskArtifactManifestRecord,
    ) -> Result<(), TaskDocumentError> {
        if action.kind != TaskActionKindRecord::Run {
            return Ok(());
        }
        let required = manifest
            .files
            .iter()
            .map(|file| (file.role, file.path.as_str(), file.hash.as_str()))
            .collect::<BTreeSet<_>>();
        let proofs = self
            .source_proofs
            .get(&action.resource_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let actual = proofs
            .iter()
            .map(|proof| {
                (
                    match proof.role {
                        TaskSourceRole::Observe => TaskArtifactRoleRecord::Observe,
                        TaskSourceRole::Apply => TaskArtifactRoleRecord::Apply,
                        TaskSourceRole::Remove => TaskArtifactRoleRecord::Remove,
                    },
                    proof.file.path.as_str(),
                    proof.file.hash.as_str(),
                )
            })
            .collect::<BTreeSet<_>>();
        if required != actual || actual.len() != proofs.len() {
            return Err(TaskDocumentError::Invalid(
                "task source proofs do not match artifact",
            ));
        }
        for proof in proofs {
            proof
                .verified
                .reverify()
                .map_err(|_| TaskDocumentError::Invalid("task source changed"))?;
            verify_pinned(proof.verified.physical_root().as_path(), &proof.file)
                .map_err(|_| TaskDocumentError::Invalid("task source bytes changed"))?;
            proof
                .verified
                .reverify()
                .map_err(|_| TaskDocumentError::Invalid("task source changed"))?;
        }
        Ok(())
    }
}

impl<O> TaskActionBackend for TaskRepositoryBackend<O>
where
    O: FnMut(
        &TaskActionRecord,
        TaskObservationSourceRecord,
        &Path,
    ) -> Result<TaskObservationResultRecord, TaskObserveError>,
{
    type Error = TaskDocumentError;

    fn preflight(&mut self, actions: &[TaskActionRecord]) -> Result<(), Self::Error> {
        self.locked.preflight_writable()?;
        if self.locked.document().operation().is_some() {
            return Err(TaskDocumentError::Invalid(
                "active operation blocks a new task operation",
            ));
        }
        let ids = actions
            .iter()
            .map(|action| action.resource_id.as_str())
            .collect::<BTreeSet<_>>();
        if ids.len() != actions.len() || ids.len() != self.graph.actions.len() {
            return Err(TaskDocumentError::Invalid(
                "task action set differs from graph",
            ));
        }
        let supplied = actions
            .iter()
            .map(|action| action.resource_id.as_str())
            .collect::<Vec<_>>();
        let scheduled = self
            .graph
            .schedule
            .iter()
            .map(|action_id| {
                self.graph
                    .actions
                    .iter()
                    .find(|node| &node.id == action_id)
                    .map(|node| node.resource_id.as_str())
                    .ok_or(TaskDocumentError::Invalid(
                        "task schedule names absent graph action",
                    ))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if supplied != scheduled {
            return Err(TaskDocumentError::Invalid(
                "task actions differ from recorded schedule",
            ));
        }
        for action in actions {
            let TaskConditionRecord::TaskObservation { source, .. } = action.precondition else {
                return Err(TaskDocumentError::Invalid("task precondition is invalid"));
            };
            if !self.approvals.allows(action, source) {
                return Err(TaskDocumentError::Invalid(
                    "task preflight observe is unapproved",
                ));
            }
            if let TaskConditionRecord::TaskObservation { source, .. } = action.postcondition
                && !self.approvals.allows(action, source)
            {
                return Err(TaskDocumentError::Invalid(
                    "task post-observe is unapproved",
                ));
            }
        }
        for action in actions {
            let id = crate::domain::ids::FullyQualifiedResourceId::parse(&action.resource_id)
                .map_err(|_| TaskDocumentError::Invalid("invalid task action resource ID"))?;
            let artifact = verify_task_artifact(&self.state_directory, &id, &action.artifact)
                .map_err(|_| TaskDocumentError::Invalid("task artifact is invalid"))?;
            let manifest: TaskArtifactManifestRecord =
                serde_json::from_value(artifact.manifest().clone())
                    .map_err(|_| TaskDocumentError::Invalid("task artifact manifest is invalid"))?;
            action
                .validate(&manifest)
                .map_err(|_| TaskDocumentError::Invalid("task action is invalid"))?;
            self.verify_source_proofs(action, &manifest)?;
            let current = self.locked.document().task_known(&action.resource_id);
            if current.map(|member| &member.effect) != action.old_effect.as_ref()
                || current.map(|member| member.definition_hash.as_str())
                    != action.old_definition_hash.as_deref()
            {
                return Err(TaskDocumentError::Invalid(
                    "task Known changed before operation",
                ));
            }
            let TaskConditionRecord::TaskObservation { source, result } = action.precondition
            else {
                return Err(TaskDocumentError::Invalid("task precondition is invalid"));
            };
            if (self.observe)(action, source, artifact.root()) != Ok(result) {
                return Err(TaskDocumentError::Invalid(
                    "task preflight observation is unavailable or changed",
                ));
            }
        }
        Ok(())
    }

    fn begin(&mut self, actions: &[TaskActionRecord]) -> Result<(), Self::Error> {
        let by_resource = actions
            .iter()
            .map(|action| (action.resource_id.as_str(), action.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut recorded = BTreeMap::new();
        for node in &self.graph.actions {
            let action =
                by_resource
                    .get(node.resource_id.as_str())
                    .ok_or(TaskDocumentError::Invalid(
                        "task graph names an absent action",
                    ))?;
            recorded.insert(node.id.clone(), action.clone());
        }
        let operation = TaskOperationDocument::new(
            self.operation_id.clone(),
            self.desired_hash.clone(),
            recorded,
            self.graph.clone(),
        );
        self.locked
            .transition(|document| document.set_operation(operation))
    }

    fn mark_running(&mut self, action: &TaskActionRecord) -> Result<(), Self::Error> {
        self.change_action(action, |recorded, _| {
            recorded
                .mark_running()
                .map_err(|_| TaskDocumentError::Invalid("cannot mark task running"))
        })
    }

    fn recheck_inputs(&mut self, action: &TaskActionRecord) -> Result<(), Self::Error> {
        let manifest = manifest_for(&self.state_directory, action)?;
        self.verify_source_proofs(action, &manifest)
    }

    fn observe(
        &mut self,
        action: &TaskActionRecord,
        source: TaskObservationSourceRecord,
        artifact_root: &Path,
    ) -> Result<TaskObservationResultRecord, TaskObserveError> {
        if !self.approvals.allows(action, source) {
            return Err(TaskObserveError::Unapproved);
        }
        (self.observe)(action, source, artifact_root)
    }

    fn mark_launch_attempted(&mut self, action: &TaskActionRecord) -> Result<(), Self::Error> {
        self.change_action(action, |recorded, _| {
            recorded
                .mark_launch_attempted()
                .map_err(|_| TaskDocumentError::Invalid("cannot mark task launch attempt"))
        })
    }

    fn record_verified_outcome(
        &mut self,
        action: &TaskActionRecord,
        outcome: &TaskVerifiedOutcome,
    ) -> Result<(), Self::Error> {
        self.change_action(action, |recorded, manifest| {
            recorded
                .record_verified_outcome(outcome.clone(), manifest)
                .map_err(|_| TaskDocumentError::Invalid("cannot record verified task outcome"))
        })
    }

    fn commit_success(&mut self, action: &TaskActionRecord) -> Result<(), Self::Error> {
        self.commit(action)
    }

    fn mark_failed(&mut self, action: &TaskActionRecord) -> Result<(), Self::Error> {
        self.change_action(action, |recorded, _| {
            recorded
                .mark_failed_before_launch()
                .map_err(|_| TaskDocumentError::Invalid("cannot mark task failed"))
        })
    }

    fn mark_uncertain(&mut self, action: &TaskActionRecord) -> Result<(), Self::Error> {
        self.change_action(action, |recorded, _| {
            recorded
                .mark_uncertain()
                .map_err(|_| TaskDocumentError::Invalid("cannot mark task uncertain"))
        })
    }

    fn release(&mut self, action: &TaskActionRecord) -> Result<(), Self::Error> {
        self.commit(action)
    }

    fn abort_after(&mut self, action: &TaskActionRecord) -> Result<(), Self::Error> {
        self.locked.transition(|document| {
            document
                .operation_mut()
                .ok_or(TaskDocumentError::Invalid("no active operation"))?
                .skip_pending_after(&action.resource_id)
        })
    }

    fn finish(&mut self) -> Result<(), Self::Error> {
        self.locked
            .transition(|document| document.close_operation())?;
        let _ = self.locked.collect_orphan_artifacts();
        Ok(())
    }
}

fn manifest_for(
    state_directory: &Path,
    action: &TaskActionRecord,
) -> Result<TaskArtifactManifestRecord, TaskDocumentError> {
    let id = crate::domain::ids::FullyQualifiedResourceId::parse(&action.resource_id)
        .map_err(|_| TaskDocumentError::Invalid("invalid task resource ID"))?;
    let artifact = verify_task_artifact(state_directory, &id, &action.artifact)
        .map_err(|_| TaskDocumentError::Invalid("task artifact is invalid"))?;
    serde_json::from_value(artifact.manifest().clone())
        .map_err(|_| TaskDocumentError::Invalid("task artifact manifest is invalid"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::application::task::{TaskActionResult, execute_actions, recover_action};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "loadout-task-backend-{}-{}",
                std::process::id(),
                NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed),
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    use crate::application::task_builder::build_task_action;
    use crate::domain::hashes::DefinitionHash;
    use crate::domain::hashes::{task_definition_hash, task_observe_hash};
    use crate::domain::ids::FullyQualifiedResourceId;
    use crate::domain::known::{
        AppliedDirectEdge, StaleTopologySnapshot, TopologyAuthority, TopologyDelta,
    };
    use crate::domain::paths::ResolvedPath;
    use crate::domain::paths::SourceRelativePath;
    use crate::domain::plan::GraphDirectEdge;
    use crate::domain::plan::PlannedTaskAction;
    use crate::domain::plan::{ActionRole, GraphAction};
    use crate::domain::task::{
        KnownTask, PinnedTaskFile, ResolvedTask, TaskApply, TaskArgument, TaskCaptureField,
        TaskCaptureSource, TaskCaptureType, TaskExecution, TaskInterpreter, TaskProcess,
        TaskRemoval, TaskRun, TaskScript, TaskStdin,
    };
    use crate::inspection::source::{resolve_store_root, verify_regular_source};
    use crate::resolver::{TaskSourceProof, TaskSourceRole};
    use crate::state::repository::{
        MigrationPublicationFault, fail_migration_publication_at_for_test,
    };
    use crate::state::task_artifact::publish_task_artifact;
    use crate::state::task_record::{
        TaskActionKindRecord, TaskActionStatusRecord, TaskConditionRecord, TaskEffectKind,
        TaskEffectTemplate, TaskExecutionRecord, TaskObservationResultRecord,
        TaskObservationSourceRecord, TaskPostObservation, TaskRemovalModeRecord,
        TaskVerifiedOutcome,
    };
    use sha2::{Digest, Sha256};

    fn fixture(root: &Path) -> (TaskActionRecord, PlannedActionGraph, PathBuf) {
        fixture_with_id(root, "base/job", "result")
    }

    fn approved_observation(
        action: &TaskActionRecord,
        source: TaskObservationSourceRecord,
    ) -> ApprovalSet {
        let required = recorded_observe_approval(action, source).unwrap();
        let mut approvals = ApprovalSet::new(&[]);
        approvals.grant(
            &[required],
            crate::inspection::task_approval::ApprovalChoice::Once,
        );
        approvals
    }

    fn fixture_with_id(
        root: &Path,
        resource_id: &str,
        marker_name: &str,
    ) -> (TaskActionRecord, PlannedActionGraph, PathBuf) {
        let id = FullyQualifiedResourceId::parse(resource_id).unwrap();
        let marker = root.join(marker_name);
        let observe = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "/bin/true".into(),
                arguments: vec![],
            }),
            working_directory: root.to_str().unwrap().into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let apply = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "/bin/sh".into(),
                arguments: vec![
                    TaskArgument::Literal("-c".into()),
                    TaskArgument::Literal(format!("touch '{}'", marker.display())),
                ],
            }),
            working_directory: root.to_str().unwrap().into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let task = ResolvedTask::new(
            id.clone(),
            None,
            observe.clone(),
            TaskApply {
                execution: apply.clone(),
                capture: None,
            },
            TaskRemoval::Persistent,
        );
        let state = root.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let artifact = publish_task_artifact(&state, &task, &[]).unwrap();
        let observe_record: TaskExecutionRecord =
            serde_json::from_value(serde_json::to_value(observe).unwrap()).unwrap();
        let apply_record: TaskExecutionRecord =
            serde_json::from_value(serde_json::to_value(apply).unwrap()).unwrap();
        let action = TaskActionRecord {
            kind: TaskActionKindRecord::Run,
            resource_id: id.as_str().into(),
            environment_config: root.join("config.yaml").to_str().unwrap().into(),
            definition_hash: task_definition_hash(&task).as_str().into(),
            old_definition_hash: None,
            old_effect: None,
            final_effect: Some(TaskEffectTemplate {
                kind: TaskEffectKind::Task,
                environment_config: root.join("config.yaml").to_str().unwrap().into(),
                observe_hash: task_observe_hash(&task).as_str().into(),
                observe: observe_record,
                effect_key: None,
                artifact: artifact.clone(),
                removal: TaskRemovalModeRecord::Persistent,
            }),
            artifact,
            execution: Some(apply_record),
            capture: None,
            precondition: TaskConditionRecord::TaskObservation {
                source: TaskObservationSourceRecord::Desired,
                result: TaskObservationResultRecord::Unsatisfied,
            },
            postcondition: TaskConditionRecord::TaskObservation {
                source: TaskObservationSourceRecord::Desired,
                result: TaskObservationResultRecord::Satisfied,
            },
            launch_attempted: false,
            verified_outcome: None,
            status: TaskActionStatusRecord::Pending,
        };
        let graph = PlannedActionGraph {
            actions: vec![GraphAction {
                id: id.as_str().into(),
                resource_id: id.clone(),
                role: ActionRole::CurrentCreate,
                topology_authority: TopologyAuthority::default(),
                topology_delta: TopologyDelta::default(),
            }],
            direct_edges: vec![],
            barriers: vec![],
            schedule: vec![id.as_str().into()],
            stale_topology_snapshot: StaleTopologySnapshot::default(),
        };
        (action, graph, marker)
    }

    fn command_action(
        root: &Path,
        command: String,
        timeout_seconds: u32,
    ) -> (TaskActionRecord, PlannedActionGraph) {
        let (_, graph, _) = fixture(root);
        let id = FullyQualifiedResourceId::parse("base/job").unwrap();
        let observe = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "/bin/true".into(),
                arguments: vec![],
            }),
            working_directory: root.to_str().unwrap().into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let apply = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "/bin/sh".into(),
                arguments: vec![
                    TaskArgument::Literal("-c".into()),
                    TaskArgument::Literal(command),
                ],
            }),
            working_directory: root.to_str().unwrap().into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(timeout_seconds),
        };
        let desired = ResolvedTask::new(
            id,
            None,
            observe,
            TaskApply {
                execution: apply,
                capture: None,
            },
            TaskRemoval::Persistent,
        );
        let plan = PlannedTaskAction::Run {
            desired,
            previous: None,
            precondition: crate::domain::task::TaskActual::Unsatisfied,
        };
        let action = build_task_action(
            &plan,
            None,
            root.join("config.yaml").to_str().unwrap(),
            &root.join("state"),
            &[],
        )
        .unwrap();
        (action, graph)
    }

    #[test]
    fn durable_task_run_commits_known_only_after_verified_outcome() {
        let root = Fixture::new();
        let (action, graph, marker) = fixture(root.path());
        let state = ResolvedPath::new(root.path().join("state")).unwrap();
        let state_path = state.as_path().to_path_buf();
        let orphan_id = FullyQualifiedResourceId::parse("base/orphan").unwrap();
        let command = TaskRun::Process(TaskProcess {
            executable: "/bin/true".into(),
            arguments: vec![],
        });
        let orphan_task = ResolvedTask::new(
            orphan_id,
            None,
            TaskExecution {
                run: command.clone(),
                working_directory: root.path().to_str().unwrap().into(),
                inherit_env: vec![],
                stdin: TaskStdin::Closed,
                timeout_seconds: Some(15),
            },
            TaskApply {
                execution: TaskExecution {
                    run: command,
                    working_directory: root.path().to_str().unwrap().into(),
                    inherit_env: vec![],
                    stdin: TaskStdin::Closed,
                    timeout_seconds: None,
                },
                capture: None,
            },
            TaskRemoval::Persistent,
        );
        let orphan = publish_task_artifact(&state_path, &orphan_task, &[]).unwrap();
        assert!(state_path.join(&orphan.path).exists());
        let current_artifact = action.artifact.path.clone();
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            state,
            "operation-1".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            |_, _, _| {
                Ok(if marker.exists() {
                    TaskObservationResultRecord::Satisfied
                } else {
                    TaskObservationResultRecord::Unsatisfied
                })
            },
        )
        .unwrap();
        let result = execute_actions(&state_path, &[action], &mut backend).unwrap();
        assert_eq!(result, vec![TaskActionResult::Succeeded]);
        assert!(backend.locked().document().task_known("base/job").is_some());
        assert!(!state_path.join(&orphan.path).exists());
        assert!(state_path.join(current_artifact).exists());
        drop(backend);
        let reopened = TaskLockedDocument::open(ResolvedPath::new(state_path).unwrap()).unwrap();
        assert!(reopened.document().task_known("base/job").is_some());
    }

    #[test]
    fn repeated_run_checks_old_hash_and_commits_new_hash() {
        let root = Fixture::new();
        let (first, first_graph, first_marker) = fixture(root.path());
        let state_path = root.path().join("state");
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "first-run".into(),
            format!("sha256:{}", "0".repeat(64)),
            first_graph.clone(),
            |_, _, _| {
                Ok(if first_marker.exists() {
                    TaskObservationResultRecord::Satisfied
                } else {
                    TaskObservationResultRecord::Unsatisfied
                })
            },
        )
        .unwrap();
        assert_eq!(
            execute_actions(&state_path, &[first], &mut backend).unwrap(),
            vec![TaskActionResult::Succeeded]
        );
        let old = backend
            .locked()
            .document()
            .task_known("base/job")
            .unwrap()
            .clone();
        let old_bundle = state_path.join(&old.effect.artifact.path);
        drop(backend);

        let id = FullyQualifiedResourceId::parse("base/job").unwrap();
        let observe = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "/bin/true".into(),
                arguments: vec![],
            }),
            working_directory: root.path().to_str().unwrap().into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let new_marker = root.path().join("new-result");
        let desired_observe = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "/bin/sh".into(),
                arguments: vec![
                    TaskArgument::Literal("-c".into()),
                    TaskArgument::Literal(format!("test -e '{}'", new_marker.display())),
                ],
            }),
            working_directory: root.path().to_str().unwrap().into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let desired = ResolvedTask::new(
            id.clone(),
            None,
            desired_observe,
            TaskApply {
                execution: TaskExecution {
                    run: TaskRun::Process(TaskProcess {
                        executable: "/bin/sh".into(),
                        arguments: vec![
                            TaskArgument::Literal("-c".into()),
                            TaskArgument::Literal(format!("touch '{}'", new_marker.display())),
                        ],
                    }),
                    working_directory: root.path().to_str().unwrap().into(),
                    inherit_env: vec![],
                    stdin: TaskStdin::Closed,
                    timeout_seconds: Some(15),
                },
                capture: None,
            },
            TaskRemoval::Persistent,
        );
        let plan = PlannedTaskAction::Run {
            desired,
            previous: Some(KnownTask {
                resource_id: id.clone(),
                definition_hash: DefinitionHash::parse(old.definition_hash.clone()).unwrap(),
                effect_key: None,
                observe,
                removal: TaskRemoval::Persistent,
            }),
            precondition: crate::domain::task::TaskActual::Unsatisfied,
        };
        let action = build_task_action(
            &plan,
            Some(&old),
            root.path().join("config.yaml").to_str().unwrap(),
            &state_path,
            &[],
        )
        .unwrap();
        assert_eq!(
            action.old_definition_hash.as_deref(),
            Some(old.definition_hash.as_str())
        );
        assert_ne!(action.definition_hash, old.definition_hash);
        assert_ne!(action.artifact, old.effect.artifact);
        let old_approval =
            recorded_observe_approval(&action, TaskObservationSourceRecord::Old).unwrap();
        let desired_approval =
            recorded_observe_approval(&action, TaskObservationSourceRecord::Desired).unwrap();
        assert_ne!(old_approval, desired_approval);
        assert_eq!(
            crate::application::task::observe_recorded_task(
                &state_path,
                &action,
                TaskObservationSourceRecord::Old,
                &ApprovalSet::new(&[desired_approval]),
            ),
            Err(TaskObserveError::Unapproved)
        );
        assert_eq!(
            crate::application::task::observe_recorded_task(
                &state_path,
                &action,
                TaskObservationSourceRecord::Old,
                &ApprovalSet::new(&[old_approval]),
            ),
            Ok(TaskObservationResultRecord::Satisfied)
        );
        let mut graph = first_graph;
        graph.actions[0].role = ActionRole::CurrentChange;
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "repeated-run".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            |_, _, _| {
                Ok(if new_marker.exists() {
                    TaskObservationResultRecord::Satisfied
                } else {
                    TaskObservationResultRecord::Unsatisfied
                })
            },
        )
        .unwrap();
        let mut wrong_old_hash = action.clone();
        wrong_old_hash.old_definition_hash = Some(format!("sha256:{}", "f".repeat(64)));
        assert!(execute_actions(&state_path, &[wrong_old_hash], &mut backend).is_err());
        assert!(backend.locked().document().operation().is_none());
        assert_eq!(
            execute_actions(&state_path, std::slice::from_ref(&action), &mut backend).unwrap(),
            vec![TaskActionResult::Succeeded]
        );
        let current = backend.locked().document().task_known("base/job").unwrap();
        assert_eq!(current.definition_hash, action.definition_hash);
        assert_eq!(current.effect.artifact, action.artifact);
        assert!(!old_bundle.exists());
    }

    #[test]
    fn persistent_release_removes_known_and_collects_old_bundle() {
        let root = Fixture::new();
        let (run, graph, marker) = fixture(root.path());
        let state_path = root.path().join("state");
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "operation-run".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph.clone(),
            |_, _, _| {
                Ok(if marker.exists() {
                    TaskObservationResultRecord::Satisfied
                } else {
                    TaskObservationResultRecord::Unsatisfied
                })
            },
        )
        .unwrap();
        assert_eq!(
            execute_actions(&state_path, std::slice::from_ref(&run), &mut backend).unwrap(),
            vec![TaskActionResult::Succeeded]
        );
        let old = backend
            .locked()
            .document()
            .task_known("base/job")
            .unwrap()
            .clone();
        drop(backend);
        let mut stale_graph = graph;
        stale_graph.actions[0].role = ActionRole::StaleRemove;
        let release = TaskActionRecord {
            kind: TaskActionKindRecord::Release,
            resource_id: "base/job".into(),
            environment_config: old.effect.environment_config.clone(),
            definition_hash: old.definition_hash.clone(),
            old_definition_hash: Some(old.definition_hash.clone()),
            old_effect: Some(old.effect.clone()),
            final_effect: None,
            artifact: old.effect.artifact.clone(),
            execution: None,
            capture: None,
            precondition: TaskConditionRecord::TaskObservation {
                source: TaskObservationSourceRecord::Old,
                result: TaskObservationResultRecord::Satisfied,
            },
            postcondition: TaskConditionRecord::KnownAbsent,
            launch_attempted: false,
            verified_outcome: None,
            status: TaskActionStatusRecord::Pending,
        };
        let artifact_path = state_path.join(&release.artifact.path);
        assert!(artifact_path.exists());
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "operation-release".into(),
            format!("sha256:{}", "0".repeat(64)),
            stale_graph,
            |_, _, _| Ok(TaskObservationResultRecord::Satisfied),
        )
        .unwrap();
        assert_eq!(
            execute_actions(&state_path, &[release], &mut backend).unwrap(),
            vec![TaskActionResult::Succeeded]
        );
        assert!(backend.locked().document().task_known("base/job").is_none());
        assert!(backend.locked().document().operation().is_none());
        assert!(!artifact_path.exists());
    }

    #[test]
    fn running_release_without_old_approval_does_not_mutate_recovery_state() {
        let root = Fixture::new();
        let (run, mut graph, marker) = fixture(root.path());
        let state_path = root.path().join("state");
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "release-old-run".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph.clone(),
            |_, _, _| {
                Ok(if marker.exists() {
                    TaskObservationResultRecord::Satisfied
                } else {
                    TaskObservationResultRecord::Unsatisfied
                })
            },
        )
        .unwrap();
        execute_actions(&state_path, std::slice::from_ref(&run), &mut backend).unwrap();
        let old = backend
            .locked()
            .document()
            .task_known("base/job")
            .unwrap()
            .clone();
        drop(backend);
        graph.actions[0].role = ActionRole::StaleRemove;
        let release = TaskActionRecord {
            kind: TaskActionKindRecord::Release,
            resource_id: "base/job".into(),
            environment_config: old.effect.environment_config.clone(),
            definition_hash: old.definition_hash.clone(),
            old_definition_hash: Some(old.definition_hash.clone()),
            old_effect: Some(old.effect.clone()),
            final_effect: None,
            artifact: old.effect.artifact.clone(),
            execution: None,
            capture: None,
            precondition: TaskConditionRecord::TaskObservation {
                source: TaskObservationSourceRecord::Old,
                result: TaskObservationResultRecord::Satisfied,
            },
            postcondition: TaskConditionRecord::KnownAbsent,
            launch_attempted: false,
            verified_outcome: None,
            status: TaskActionStatusRecord::Pending,
        };
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "running-release".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            |_, _, _| Ok(TaskObservationResultRecord::Satisfied),
        )
        .unwrap();
        backend.preflight(std::slice::from_ref(&release)).unwrap();
        backend.begin(std::slice::from_ref(&release)).unwrap();
        backend.mark_running(&release).unwrap();
        drop(backend);
        let file = state_path.join("state.json");
        let before = std::fs::read(&file).unwrap();
        assert!(
            recover_active_task_operation(
                ResolvedPath::new(&state_path).unwrap(),
                ApprovalSet::new(&[]),
                |_, _, _| { panic!("unapproved old observe must not run") },
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&file).unwrap(), before);
        let old_approval =
            recorded_observe_approval(&release, TaskObservationSourceRecord::Old).unwrap();
        assert!(
            recover_active_task_operation(
                ResolvedPath::new(&state_path).unwrap(),
                ApprovalSet::new(&[old_approval]),
                |_, _, _| Ok(TaskObservationResultRecord::Satisfied),
            )
            .unwrap()
        );
        let reopened = TaskLockedDocument::open(ResolvedPath::new(&state_path).unwrap()).unwrap();
        assert!(reopened.document().operation().is_none());
        assert!(reopened.document().task_known("base/job").is_none());
    }

    #[test]
    fn captured_remove_script_uses_old_bundle_after_store_disappears() {
        let root = Fixture::new();
        let state_path = root.path().join("state");
        std::fs::create_dir(&state_path).unwrap();
        let store = root.path().join("store");
        std::fs::create_dir(&store).unwrap();
        let marker = root.path().join("managed-effect");
        let argument_log = root.path().join("remove-arguments");
        let script = store.join("remove.sh");
        let observe_script = store.join("observe.sh");
        std::fs::write(&observe_script, "test -e \"$1\"\n").unwrap();
        std::fs::write(
            &script,
            format!(
                "printf '%s\\n' \"$#\" \"$1\" > '{}'; rm -- \"$1\"\n",
                argument_log.display()
            ),
        )
        .unwrap();
        let pinned = PinnedTaskFile {
            path: "remove.sh".into(),
            hash: format!(
                "sha256:{:x}",
                Sha256::digest(std::fs::read(&script).unwrap())
            ),
        };
        let physical = resolve_store_root(&store).unwrap();
        let verified =
            verify_regular_source(&physical, &SourceRelativePath::parse("remove.sh").unwrap())
                .unwrap();
        let proof = TaskSourceProof {
            role: TaskSourceRole::Remove,
            file: pinned.clone(),
            verified,
        };
        let observe_pinned = PinnedTaskFile {
            path: "observe.sh".into(),
            hash: format!(
                "sha256:{:x}",
                Sha256::digest(std::fs::read(&observe_script).unwrap())
            ),
        };
        let observe_proof = TaskSourceProof {
            role: TaskSourceRole::Observe,
            file: observe_pinned.clone(),
            verified: verify_regular_source(
                &physical,
                &SourceRelativePath::parse("observe.sh").unwrap(),
            )
            .unwrap(),
        };
        let id = FullyQualifiedResourceId::parse("base/job").unwrap();
        let observe = TaskExecution {
            run: TaskRun::Script(TaskScript {
                source: observe_pinned,
                helpers: vec![],
                interpreter: TaskInterpreter {
                    executable: "/bin/sh".into(),
                    arguments: vec![],
                },
                arguments: vec![TaskArgument::Literal(marker.to_str().unwrap().into())],
            }),
            working_directory: root.path().to_str().unwrap().into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let apply = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "/bin/sh".into(),
                arguments: vec![
                    TaskArgument::Literal("-c".into()),
                    TaskArgument::Literal("touch \"$1\"; printf '{\"path\":\"%s\"}' \"$1\"".into()),
                    TaskArgument::Literal("sh".into()),
                    TaskArgument::Literal(marker.to_str().unwrap().into()),
                ],
            }),
            working_directory: root.path().to_str().unwrap().into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let remove = TaskExecution {
            run: TaskRun::Script(TaskScript {
                source: pinned,
                helpers: vec![],
                interpreter: TaskInterpreter {
                    executable: "/bin/sh".into(),
                    arguments: vec![],
                },
                arguments: vec![TaskArgument::ManagedData {
                    managed_data: "path".into(),
                }],
            }),
            working_directory: root.path().to_str().unwrap().into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let capture = BTreeMap::from([(
            "path".into(),
            TaskCaptureField {
                source: TaskCaptureSource::StdoutJson,
                pointer: "/path".into(),
                value_type: TaskCaptureType::String,
                secret: false,
                max_bytes: Some(1024),
            },
        )]);
        let task = ResolvedTask::new(
            id.clone(),
            None,
            observe.clone(),
            TaskApply {
                execution: apply,
                capture: Some(capture),
            },
            TaskRemoval::Remove {
                execution: Box::new(remove.clone()),
            },
        );
        let run_plan = PlannedTaskAction::Run {
            desired: task.clone(),
            previous: None,
            precondition: crate::domain::task::TaskActual::Unsatisfied,
        };
        let environment_config = root
            .path()
            .join("removed-profile.yaml")
            .to_str()
            .unwrap()
            .to_owned();
        std::fs::write(&environment_config, "old profile fixture").unwrap();
        let proofs = vec![observe_proof, proof];
        let run =
            build_task_action(&run_plan, None, &environment_config, &state_path, &proofs).unwrap();
        let graph = PlannedActionGraph {
            actions: vec![GraphAction {
                id: id.as_str().into(),
                resource_id: id.clone(),
                role: ActionRole::CurrentCreate,
                topology_authority: TopologyAuthority::default(),
                topology_delta: TopologyDelta::default(),
            }],
            direct_edges: vec![],
            barriers: vec![],
            schedule: vec![id.as_str().into()],
            stale_topology_snapshot: StaleTopologySnapshot::default(),
        };
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "run-script".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph.clone(),
            |_, _, _| {
                Ok(if marker.exists() {
                    TaskObservationResultRecord::Satisfied
                } else {
                    TaskObservationResultRecord::Unsatisfied
                })
            },
        )
        .unwrap()
        .with_source_proofs(BTreeMap::from([(id.as_str().to_owned(), proofs)]));
        assert_eq!(
            execute_actions(&state_path, std::slice::from_ref(&run), &mut backend).unwrap(),
            vec![TaskActionResult::Succeeded]
        );
        let old = backend
            .locked()
            .document()
            .task_known(id.as_str())
            .unwrap()
            .clone();
        assert_eq!(
            old.effect.managed_data.get("path").unwrap().as_str(),
            marker.to_str()
        );
        drop(backend);
        assert_eq!(
            crate::application::task::observe_recorded_task(
                &state_path,
                &run,
                TaskObservationSourceRecord::Desired,
                &approved_observation(&run, TaskObservationSourceRecord::Desired),
            ),
            Ok(TaskObservationResultRecord::Satisfied)
        );
        std::fs::remove_file(&script).unwrap();
        std::fs::remove_file(&observe_script).unwrap();
        std::fs::remove_dir(&store).unwrap();
        std::fs::remove_file(&environment_config).unwrap();
        let old_projection = KnownTask {
            resource_id: id.clone(),
            definition_hash: DefinitionHash::parse(old.definition_hash.clone()).unwrap(),
            effect_key: None,
            observe,
            removal: TaskRemoval::Remove {
                execution: Box::new(remove),
            },
        };
        let remove_plan = PlannedTaskAction::Remove {
            previous: old_projection,
            precondition: crate::domain::task::TaskActual::Satisfied,
        };
        let remove_action = build_task_action(
            &remove_plan,
            Some(&old),
            root.path()
                .join("replacement-profile.yaml")
                .to_str()
                .unwrap(),
            &state_path,
            &[],
        )
        .unwrap();
        assert_eq!(remove_action.environment_config, environment_config);
        assert_eq!(
            crate::application::task::observe_recorded_task(
                &state_path,
                &remove_action,
                TaskObservationSourceRecord::Old,
                &approved_observation(&remove_action, TaskObservationSourceRecord::Old),
            ),
            Ok(TaskObservationResultRecord::Satisfied)
        );
        let artifact_path = state_path.join(&old.effect.artifact.path);
        let mut stale_graph = graph;
        stale_graph.actions[0].role = ActionRole::StaleRemove;
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "remove-script".into(),
            format!("sha256:{}", "0".repeat(64)),
            stale_graph,
            |_, _, _| {
                Ok(if marker.exists() {
                    TaskObservationResultRecord::Satisfied
                } else {
                    TaskObservationResultRecord::Unsatisfied
                })
            },
        )
        .unwrap();
        assert_eq!(
            execute_actions(&state_path, &[remove_action], &mut backend).unwrap(),
            vec![TaskActionResult::Succeeded]
        );
        assert!(!marker.exists());
        assert_eq!(
            std::fs::read_to_string(argument_log).unwrap(),
            format!("1\n{}\n", marker.display())
        );
        assert!(
            backend
                .locked()
                .document()
                .task_known(id.as_str())
                .is_none()
        );
        assert!(!artifact_path.exists());
    }

    #[test]
    fn durable_outcome_recovers_without_new_observation_or_process_launch() {
        let root = Fixture::new();
        let (mut action, graph, marker) = fixture(root.path());
        let state_path = root.path().join("state");
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "operation-2".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph.clone(),
            |_, _, _| {
                Ok(if marker.exists() {
                    TaskObservationResultRecord::Satisfied
                } else {
                    TaskObservationResultRecord::Unsatisfied
                })
            },
        )
        .unwrap();
        backend.preflight(std::slice::from_ref(&action)).unwrap();
        backend.begin(std::slice::from_ref(&action)).unwrap();
        backend.mark_running(&action).unwrap();
        action.mark_running().unwrap();
        backend.mark_launch_attempted(&action).unwrap();
        action.mark_launch_attempted().unwrap();
        let outcome = TaskVerifiedOutcome {
            exit_code: 0,
            post_observation: TaskPostObservation::Satisfied,
            managed_data: BTreeMap::new(),
        };
        backend.record_verified_outcome(&action, &outcome).unwrap();
        let manifest = manifest_for(&state_path, &action).unwrap();
        action.record_verified_outcome(outcome, &manifest).unwrap();
        assert!(backend.locked().document().task_known("base/job").is_none());
        drop(backend);
        assert!(
            recover_active_task_operation(
                ResolvedPath::new(&state_path).unwrap(),
                ApprovalSet::new(&[]),
                |_, _, _| Err(TaskObserveError::Unapproved),
            )
            .unwrap()
        );
        let reopened = TaskLockedDocument::open(ResolvedPath::new(&state_path).unwrap()).unwrap();
        assert!(reopened.document().task_known("base/job").is_some());
        assert!(reopened.document().operation().is_none());
    }

    #[test]
    fn failed_success_commit_keeps_durable_outcome_for_recovery() {
        let root = Fixture::new();
        let (mut action, graph, _) = fixture(root.path());
        let state_path = root.path().join("state");
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "commit-fault".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            |_, _, _| Ok(TaskObservationResultRecord::Unsatisfied),
        )
        .unwrap();
        backend.preflight(std::slice::from_ref(&action)).unwrap();
        backend.begin(std::slice::from_ref(&action)).unwrap();
        backend.mark_running(&action).unwrap();
        action.mark_running().unwrap();
        backend.mark_launch_attempted(&action).unwrap();
        action.mark_launch_attempted().unwrap();
        let outcome = TaskVerifiedOutcome {
            exit_code: 0,
            post_observation: TaskPostObservation::Satisfied,
            managed_data: BTreeMap::new(),
        };
        backend.record_verified_outcome(&action, &outcome).unwrap();
        action
            .record_verified_outcome(outcome, &manifest_for(&state_path, &action).unwrap())
            .unwrap();
        let fault = fail_migration_publication_at_for_test(MigrationPublicationFault::Replace);
        assert!(backend.commit_success(&action).is_err());
        drop(fault);
        assert!(backend.locked().document().task_known("base/job").is_none());
        let recorded = backend
            .locked()
            .document()
            .operation()
            .unwrap()
            .task_action("base/job")
            .unwrap();
        assert_eq!(recorded.status, TaskActionStatusRecord::Running);
        assert!(recorded.verified_outcome.is_some());
        drop(backend);
        assert!(
            recover_active_task_operation(
                ResolvedPath::new(&state_path).unwrap(),
                ApprovalSet::new(&[]),
                |_, _, _| { panic!("durable outcome recovery must not observe") }
            )
            .unwrap()
        );
        let reopened = TaskLockedDocument::open(ResolvedPath::new(&state_path).unwrap()).unwrap();
        assert!(reopened.document().operation().is_none());
        assert!(reopened.document().task_known("base/job").is_some());
    }

    #[test]
    fn interrupted_launch_attempt_without_outcome_becomes_durable_uncertain() {
        let root = Fixture::new();
        let (mut action, graph, marker) = fixture(root.path());
        let state_path = root.path().join("state");
        let artifact = state_path.join(&action.artifact.path);
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "attempted-crash".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            |_, _, _| Ok(TaskObservationResultRecord::Unsatisfied),
        )
        .unwrap();
        backend.preflight(std::slice::from_ref(&action)).unwrap();
        backend.begin(std::slice::from_ref(&action)).unwrap();
        backend.mark_running(&action).unwrap();
        action.mark_running().unwrap();
        backend.mark_launch_attempted(&action).unwrap();
        drop(backend);
        assert!(
            recover_active_task_operation(
                ResolvedPath::new(&state_path).unwrap(),
                ApprovalSet::new(&[]),
                |_, _, _| { panic!("attempted action must not be reobserved or relaunched") }
            )
            .unwrap()
        );
        let reopened = TaskLockedDocument::open(ResolvedPath::new(&state_path).unwrap()).unwrap();
        let recorded = reopened
            .document()
            .operation()
            .unwrap()
            .task_action("base/job")
            .unwrap();
        assert_eq!(recorded.status, TaskActionStatusRecord::Uncertain);
        assert!(recorded.launch_attempted);
        assert!(recorded.verified_outcome.is_none());
        assert!(reopened.document().task_known("base/job").is_none());
        assert!(artifact.exists());
        assert!(!marker.exists());
    }

    #[test]
    fn nonzero_and_timeout_remain_uncertain_without_relaunch_after_reopen() {
        for (suffix, timeout) in [("exit 7", 15), ("sleep 2", 1)] {
            let root = Fixture::new();
            let state_path = root.path().join("state");
            let log = root.path().join("launches");
            let (action, graph) = command_action(
                root.path(),
                format!("printf 'x\\n' >> '{}'; {suffix}", log.display()),
                timeout,
            );
            let artifact = state_path.join(&action.artifact.path);
            let mut backend = TaskRepositoryBackend::new_approved_for_test(
                ResolvedPath::new(&state_path).unwrap(),
                format!("uncertain-{timeout}"),
                format!("sha256:{}", "0".repeat(64)),
                graph,
                |_, _, _| Ok(TaskObservationResultRecord::Unsatisfied),
            )
            .unwrap();
            assert_eq!(
                execute_actions(&state_path, &[action], &mut backend).unwrap(),
                vec![TaskActionResult::Uncertain]
            );
            assert!(backend.locked().document().task_known("base/job").is_none());
            assert!(backend.locked().document().operation().is_some());
            assert!(artifact.exists());
            drop(backend);
            assert!(
                recover_active_task_operation(
                    ResolvedPath::new(&state_path).unwrap(),
                    ApprovalSet::new(&[]),
                    |_, _, _| { panic!("uncertain recovery must not observe or relaunch") }
                )
                .unwrap()
            );
            assert_eq!(std::fs::read_to_string(&log).unwrap(), "x\n");
            let reopened =
                TaskLockedDocument::open(ResolvedPath::new(&state_path).unwrap()).unwrap();
            assert!(reopened.document().operation().is_some());
        }
    }

    #[test]
    fn unavailable_post_observation_retains_uncertain_operation() {
        let root = Fixture::new();
        let state_path = root.path().join("state");
        let marker = root.path().join("launched");
        let (action, graph) =
            command_action(root.path(), format!("touch '{}'", marker.display()), 15);
        let mut observations = 0;
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "unavailable-post".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            |_, _, _| {
                observations += 1;
                if observations > 2 {
                    Err(TaskObserveError::Unavailable)
                } else {
                    Ok(TaskObservationResultRecord::Unsatisfied)
                }
            },
        )
        .unwrap();
        assert_eq!(
            execute_actions(&state_path, &[action], &mut backend).unwrap(),
            vec![TaskActionResult::Uncertain]
        );
        assert!(marker.exists());
        assert!(backend.locked().document().task_known("base/job").is_none());
        drop(backend);
        let reopened = TaskLockedDocument::open(ResolvedPath::new(&state_path).unwrap()).unwrap();
        let operation = reopened.document().operation().unwrap();
        assert_eq!(
            operation.task_action("base/job").unwrap().status,
            TaskActionStatusRecord::Uncertain
        );
    }

    #[test]
    fn missing_old_artifact_stops_before_recovery_or_observation() {
        let root = Fixture::new();
        let (action, graph, marker) = fixture(root.path());
        let state_path = root.path().join("state");
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "old-material".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            |_, _, _| {
                Ok(if marker.exists() {
                    TaskObservationResultRecord::Satisfied
                } else {
                    TaskObservationResultRecord::Unsatisfied
                })
            },
        )
        .unwrap();
        assert_eq!(
            execute_actions(&state_path, &[action], &mut backend).unwrap(),
            vec![TaskActionResult::Succeeded]
        );
        let old = backend
            .locked()
            .document()
            .task_known("base/job")
            .unwrap()
            .clone();
        drop(backend);
        let before = std::fs::read(state_path.join("state.json")).unwrap();
        std::fs::rename(
            state_path.join(&old.effect.artifact.path),
            root.path().join("missing-bundle"),
        )
        .unwrap();
        assert!(
            recover_active_task_operation(
                ResolvedPath::new(&state_path).unwrap(),
                ApprovalSet::new(&[]),
                |_, _, _| { panic!("missing old material must stop before observation") }
            )
            .is_err()
        );
        assert_eq!(
            std::fs::read(state_path.join("state.json")).unwrap(),
            before
        );
        assert!(marker.exists());
    }

    #[test]
    fn recorded_observe_maps_author_exit_codes() {
        for (code, expected) in [
            (0, Ok(TaskObservationResultRecord::Satisfied)),
            (1, Ok(TaskObservationResultRecord::Unsatisfied)),
            (2, Err(TaskObserveError::Conflict)),
            (7, Err(TaskObserveError::CommandError)),
        ] {
            let root = Fixture::new();
            std::fs::create_dir(root.path().join("state")).unwrap();
            let id = FullyQualifiedResourceId::parse("base/job").unwrap();
            let execution = |command: String| TaskExecution {
                run: TaskRun::Process(TaskProcess {
                    executable: "/bin/sh".into(),
                    arguments: vec![
                        TaskArgument::Literal("-c".into()),
                        TaskArgument::Literal(command),
                    ],
                }),
                working_directory: root.path().to_str().unwrap().into(),
                inherit_env: vec![],
                stdin: TaskStdin::Closed,
                timeout_seconds: Some(15),
            };
            let desired = ResolvedTask::new(
                id,
                None,
                execution(format!("exit {code}")),
                TaskApply {
                    execution: execution("exit 0".into()),
                    capture: None,
                },
                TaskRemoval::Persistent,
            );
            let plan = PlannedTaskAction::Run {
                desired,
                previous: None,
                precondition: crate::domain::task::TaskActual::Unsatisfied,
            };
            let action = build_task_action(
                &plan,
                None,
                root.path().join("config.yaml").to_str().unwrap(),
                &root.path().join("state"),
                &[],
            )
            .unwrap();
            assert_eq!(
                crate::application::task::observe_recorded_task(
                    &root.path().join("state"),
                    &action,
                    TaskObservationSourceRecord::Desired,
                    &approved_observation(&action, TaskObservationSourceRecord::Desired),
                ),
                expected
            );
        }
    }

    #[test]
    fn unapproved_recorded_observe_never_launches() {
        let root = Fixture::new();
        let state_path = root.path().join("state");
        std::fs::create_dir(&state_path).unwrap();
        let marker = root.path().join("observe-launched");
        let execution = |command: String| TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "/bin/sh".into(),
                arguments: vec![
                    TaskArgument::Literal("-c".into()),
                    TaskArgument::Literal(command),
                ],
            }),
            working_directory: root.path().to_str().unwrap().into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let desired = ResolvedTask::new(
            FullyQualifiedResourceId::parse("base/job").unwrap(),
            None,
            execution(format!("touch '{}'", marker.display())),
            TaskApply {
                execution: execution("exit 0".into()),
                capture: None,
            },
            TaskRemoval::Persistent,
        );
        let plan = PlannedTaskAction::Run {
            desired,
            previous: None,
            precondition: crate::domain::task::TaskActual::Unsatisfied,
        };
        let action = build_task_action(
            &plan,
            None,
            root.path().join("config.yaml").to_str().unwrap(),
            &state_path,
            &[],
        )
        .unwrap();
        assert_eq!(
            crate::application::task::observe_recorded_task(
                &state_path,
                &action,
                TaskObservationSourceRecord::Desired,
                &ApprovalSet::new(&[]),
            ),
            Err(TaskObserveError::Unapproved)
        );
        assert!(!marker.exists());
        let forbidden = root.path().join("unapproved-command");
        let mut tampered = action.clone();
        tampered.final_effect.as_mut().unwrap().observe = serde_json::from_value(
            serde_json::to_value(execution(format!("touch '{}'", forbidden.display()))).unwrap(),
        )
        .unwrap();
        assert_eq!(
            crate::application::task::observe_recorded_task(
                &state_path,
                &tampered,
                TaskObservationSourceRecord::Desired,
                &approved_observation(&action, TaskObservationSourceRecord::Desired),
            ),
            Err(TaskObserveError::Unavailable)
        );
        assert!(!forbidden.exists());
        assert_eq!(
            crate::application::task::observe_recorded_task(
                &state_path,
                &action,
                TaskObservationSourceRecord::Desired,
                &approved_observation(&action, TaskObservationSourceRecord::Desired),
            ),
            Ok(TaskObservationResultRecord::Satisfied)
        );
        assert!(marker.exists());
    }

    #[test]
    fn interrupted_pending_task_is_closed_without_launch() {
        let root = Fixture::new();
        let (action, mut graph, marker) = fixture(root.path());
        let (second, _, second_marker) =
            fixture_with_id(root.path(), "base/second", "second-result");
        let second_id = FullyQualifiedResourceId::parse(&second.resource_id).unwrap();
        graph.actions.push(GraphAction {
            id: second.resource_id.clone(),
            resource_id: second_id,
            role: ActionRole::CurrentCreate,
            topology_authority: TopologyAuthority::default(),
            topology_delta: TopologyDelta::default(),
        });
        graph.schedule.push(second.resource_id.clone());
        let state_path = root.path().join("state");
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "pending-recovery".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            |_, _, _| Ok(TaskObservationResultRecord::Unsatisfied),
        )
        .unwrap();
        backend
            .preflight(&[action.clone(), second.clone()])
            .unwrap();
        backend.begin(&[action, second]).unwrap();
        drop(backend);
        assert!(
            recover_active_task_operation(
                ResolvedPath::new(&state_path).unwrap(),
                ApprovalSet::new(&[]),
                |_, _, _| { panic!("pending task recovery must not observe or launch") }
            )
            .unwrap()
        );
        let reopened = TaskLockedDocument::open(ResolvedPath::new(&state_path).unwrap()).unwrap();
        assert!(reopened.document().operation().is_none());
        assert!(reopened.document().task_known("base/job").is_none());
        assert!(!marker.exists());
        assert!(!second_marker.exists());
    }

    #[test]
    fn preflight_rejection_leaves_no_operation_record() {
        let root = Fixture::new();
        let (action, graph, _) = fixture(root.path());
        let state_path = root.path().join("state");
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "operation-3".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            |_, _, _| Err(TaskObserveError::Unapproved),
        )
        .unwrap();
        assert!(execute_actions(&state_path, &[action], &mut backend).is_err());
        assert!(backend.locked().document().operation().is_none());
        assert!(!state_path.join("state.json").exists());
    }

    #[test]
    fn task_preflight_requires_exact_observe_approval_before_callback() {
        let root = Fixture::new();
        let (action, graph, marker) = fixture(root.path());
        let state_path = root.path().join("state");
        let calls = std::sync::Arc::new(AtomicU64::new(0));
        let observed_calls = std::sync::Arc::clone(&calls);
        let mut backend = TaskRepositoryBackend::new(
            ResolvedPath::new(&state_path).unwrap(),
            "approval-gate".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            move |_, _, _| {
                observed_calls.fetch_add(1, Ordering::Relaxed);
                Ok(if marker.exists() {
                    TaskObservationResultRecord::Satisfied
                } else {
                    TaskObservationResultRecord::Unsatisfied
                })
            },
        )
        .unwrap();
        assert!(execute_actions(&state_path, std::slice::from_ref(&action), &mut backend).is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(backend.locked().document().operation().is_none());
        let wrong = crate::declaration::runtime_config::TaskObserveApproval::new(
            action.environment_config.clone(),
            action.resource_id.clone(),
            format!("sha256:{}", "f".repeat(64)),
        )
        .unwrap();
        backend = backend.with_approvals(ApprovalSet::new(&[wrong]));
        assert!(execute_actions(&state_path, std::slice::from_ref(&action), &mut backend).is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(backend.locked().document().operation().is_none());
        let required =
            recorded_observe_approval(&action, TaskObservationSourceRecord::Desired).unwrap();
        backend = backend.with_approvals(ApprovalSet::new(&[required]));
        assert_eq!(
            execute_actions(&state_path, std::slice::from_ref(&action), &mut backend).unwrap(),
            vec![TaskActionResult::Succeeded]
        );
        assert!(calls.load(Ordering::Relaxed) >= 3);
    }

    #[test]
    fn state_reader_rejects_nonnormalized_environment_ids() {
        for persisted_kind in ["known", "action"] {
            let root = Fixture::new();
            let (action, graph, marker) = fixture(root.path());
            let state_path = root.path().join("state");
            let mut backend = TaskRepositoryBackend::new_approved_for_test(
                ResolvedPath::new(&state_path).unwrap(),
                format!("noncanonical-{persisted_kind}"),
                format!("sha256:{}", "0".repeat(64)),
                graph,
                |_, _, _| {
                    Ok(if marker.exists() {
                        TaskObservationResultRecord::Satisfied
                    } else {
                        TaskObservationResultRecord::Unsatisfied
                    })
                },
            )
            .unwrap();
            if persisted_kind == "known" {
                execute_actions(&state_path, std::slice::from_ref(&action), &mut backend).unwrap();
            } else {
                backend.preflight(std::slice::from_ref(&action)).unwrap();
                backend.begin(std::slice::from_ref(&action)).unwrap();
            }
            drop(backend);
            let file = state_path.join("state.json");
            let mut value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            let noncanonical = format!("{}/./config.yaml", root.path().display());
            if persisted_kind == "known" {
                value["resources"]["base/job"]["effect"]["environment_config"] =
                    serde_json::json!(noncanonical);
            } else {
                value["active_operation"]["actions"]["base/job"]["environment_config"] =
                    serde_json::json!(noncanonical);
                value["active_operation"]["actions"]["base/job"]["final_effect"]["environment_config"] =
                    serde_json::json!(noncanonical);
            }
            std::fs::write(&file, serde_json::to_vec(&value).unwrap()).unwrap();
            assert!(TaskLockedDocument::open(ResolvedPath::new(&state_path).unwrap()).is_err());
        }
    }

    #[test]
    fn missing_later_approval_blocks_every_preflight_observation() {
        let root = Fixture::new();
        let (first, mut graph, first_marker) = fixture(root.path());
        let (second, _, second_marker) =
            fixture_with_id(root.path(), "base/second", "second-result");
        let id = FullyQualifiedResourceId::parse(&second.resource_id).unwrap();
        graph.actions.push(GraphAction {
            id: second.resource_id.clone(),
            resource_id: id,
            role: ActionRole::CurrentCreate,
            topology_authority: TopologyAuthority::default(),
            topology_delta: TopologyDelta::default(),
        });
        graph.schedule.push(second.resource_id.clone());
        let state_path = root.path().join("state");
        let calls = std::sync::Arc::new(AtomicU64::new(0));
        let observed_calls = std::sync::Arc::clone(&calls);
        let first_approval =
            recorded_observe_approval(&first, TaskObservationSourceRecord::Desired).unwrap();
        let mut backend = TaskRepositoryBackend::new(
            ResolvedPath::new(&state_path).unwrap(),
            "later-unapproved".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            move |_, _, _| {
                observed_calls.fetch_add(1, Ordering::Relaxed);
                Ok(TaskObservationResultRecord::Unsatisfied)
            },
        )
        .unwrap()
        .with_approvals(ApprovalSet::new(&[first_approval]));
        assert!(execute_actions(&state_path, &[first, second], &mut backend).is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(backend.locked().document().operation().is_none());
        assert!(!first_marker.exists());
        assert!(!second_marker.exists());
    }

    #[test]
    fn changed_store_source_is_rejected_after_operation_begins() {
        let root = Fixture::new();
        let state_path = root.path().join("state");
        std::fs::create_dir(&state_path).unwrap();
        let store = root.path().join("store");
        std::fs::create_dir(&store).unwrap();
        let script = store.join("apply.sh");
        let marker = root.path().join("would-launch");
        std::fs::write(&script, format!("touch '{}'\n", marker.display())).unwrap();
        let pinned = PinnedTaskFile {
            path: "apply.sh".into(),
            hash: format!(
                "sha256:{:x}",
                Sha256::digest(std::fs::read(&script).unwrap())
            ),
        };
        let physical = resolve_store_root(&store).unwrap();
        let proof = TaskSourceProof {
            role: TaskSourceRole::Apply,
            file: pinned.clone(),
            verified: verify_regular_source(
                &physical,
                &SourceRelativePath::parse("apply.sh").unwrap(),
            )
            .unwrap(),
        };
        let id = FullyQualifiedResourceId::parse("base/job").unwrap();
        let observe = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "/bin/true".into(),
                arguments: vec![],
            }),
            working_directory: root.path().to_str().unwrap().into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let apply = TaskExecution {
            run: TaskRun::Script(TaskScript {
                source: pinned,
                helpers: vec![],
                interpreter: TaskInterpreter {
                    executable: "/bin/sh".into(),
                    arguments: vec![],
                },
                arguments: vec![],
            }),
            working_directory: root.path().to_str().unwrap().into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let desired = ResolvedTask::new(
            id.clone(),
            None,
            observe,
            TaskApply {
                execution: apply,
                capture: None,
            },
            TaskRemoval::Persistent,
        );
        let plan = PlannedTaskAction::Run {
            desired,
            previous: None,
            precondition: crate::domain::task::TaskActual::Unsatisfied,
        };
        let action = build_task_action(
            &plan,
            None,
            root.path().join("config.yaml").to_str().unwrap(),
            &state_path,
            std::slice::from_ref(&proof),
        )
        .unwrap();
        let (_, graph, _) = fixture(root.path());
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "changed-source".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            |_, _, _| Ok(TaskObservationResultRecord::Unsatisfied),
        )
        .unwrap()
        .with_source_proofs(BTreeMap::from([(id.as_str().to_owned(), vec![proof])]));
        backend.preflight(std::slice::from_ref(&action)).unwrap();
        backend.begin(std::slice::from_ref(&action)).unwrap();
        std::fs::write(&script, "exit 0\n").unwrap();
        assert!(backend.recheck_inputs(&action).is_err());
        assert!(!marker.exists());
        assert!(
            backend
                .locked()
                .document()
                .task_known(id.as_str())
                .is_none()
        );
    }

    #[test]
    fn failed_operation_publication_leaves_no_task_operation() {
        let root = Fixture::new();
        let (action, graph, marker) = fixture(root.path());
        let state_path = root.path().join("state");
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "operation-4".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            |_, _, _| {
                Ok(if marker.exists() {
                    TaskObservationResultRecord::Satisfied
                } else {
                    TaskObservationResultRecord::Unsatisfied
                })
            },
        )
        .unwrap();
        let _fault = fail_migration_publication_at_for_test(MigrationPublicationFault::Replace);
        assert!(execute_actions(&state_path, &[action], &mut backend).is_err());
        assert!(backend.locked().document().operation().is_none());
        assert!(!state_path.join("state.json").exists());
    }

    #[test]
    fn invalid_recorded_graph_rejects_before_task_launch() {
        let root = Fixture::new();
        let (action, mut graph, marker) = fixture(root.path());
        graph.direct_edges.push(GraphDirectEdge {
            from: "base/job".into(),
            to: "base/job".into(),
            origin: "depends_on",
        });
        let state_path = root.path().join("state");
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "operation-graph".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            |_, _, _| Ok(TaskObservationResultRecord::Unsatisfied),
        )
        .unwrap();
        assert!(execute_actions(&state_path, &[action], &mut backend).is_err());
        assert!(backend.locked().document().operation().is_none());
        assert!(!marker.exists());
    }

    #[test]
    fn internal_reader_accepts_strict_file_and_task_actions_in_one_graph() {
        let root = Fixture::new();
        let (task, graph, _) = fixture(root.path());
        let state_path = root.path().join("state");
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "mixed".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            |_, _, _| Ok(TaskObservationResultRecord::Unsatisfied),
        )
        .unwrap();
        backend.preflight(std::slice::from_ref(&task)).unwrap();
        backend.begin(std::slice::from_ref(&task)).unwrap();
        drop(backend);
        let file = state_path.join("state.json");
        let mut state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        state["active_operation"]["actions"]["a0"] = serde_json::json!({
            "kind": "create_link", "resource_id": "base/config", "target_path": target,
            "precondition": {"target": "missing"},
            "postcondition": {"target": "expected_link", "link_target": source},
            "status": "pending"
        });
        let mut file_node = state["active_operation"]["graph"]["actions"][0].clone();
        file_node["id"] = serde_json::json!("a0");
        file_node["resource_id"] = serde_json::json!("base/config");
        state["active_operation"]["graph"]["actions"]
            .as_array_mut()
            .unwrap()
            .insert(0, file_node);
        state["active_operation"]["graph"]["direct_edges"] =
            serde_json::json!([{"from":"a0","to":"base/job","origin":"depends_on"}]);
        state["active_operation"]["graph"]["schedule"] = serde_json::json!(["a0", "base/job"]);
        state["active_operation"]["schedule"] = serde_json::json!(["a0", "base/job"]);
        std::fs::write(&file, serde_json::to_vec(&state).unwrap()).unwrap();
        let reopened = TaskLockedDocument::open(ResolvedPath::new(&state_path).unwrap()).unwrap();
        assert_eq!(reopened.document().operation().unwrap().actions.len(), 2);
        drop(reopened);
        state["active_operation"]["actions"]["a0"]["status"] = serde_json::json!("succeeded");
        std::fs::write(&file, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(TaskLockedDocument::open(ResolvedPath::new(&state_path).unwrap()).is_err());
    }

    #[test]
    fn recorded_schedule_and_topology_delta_commit_with_second_task() {
        let root = Fixture::new();
        let (first, _, first_marker) = fixture(root.path());
        let state_path = root.path().join("state");
        let second_id = FullyQualifiedResourceId::parse("base/second").unwrap();
        let second_marker = root.path().join("second-effect");
        let observe = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "/bin/true".into(),
                arguments: vec![],
            }),
            working_directory: root.path().to_str().unwrap().into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let apply = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "/bin/sh".into(),
                arguments: vec![
                    TaskArgument::Literal("-c".into()),
                    TaskArgument::Literal(format!("touch '{}'", second_marker.display())),
                ],
            }),
            working_directory: root.path().to_str().unwrap().into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let desired = ResolvedTask::new(
            second_id.clone(),
            None,
            observe,
            TaskApply {
                execution: apply,
                capture: None,
            },
            TaskRemoval::Persistent,
        );
        let second_plan = PlannedTaskAction::Run {
            desired,
            previous: None,
            precondition: crate::domain::task::TaskActual::Unsatisfied,
        };
        let second = build_task_action(
            &second_plan,
            None,
            root.path().join("config.yaml").to_str().unwrap(),
            &state_path,
            &[],
        )
        .unwrap();
        let first_id = FullyQualifiedResourceId::parse("base/job").unwrap();
        let edge = AppliedDirectEdge {
            from: first_id.clone(),
            to: second_id.clone(),
            origin: "depends_on",
        };
        let graph = PlannedActionGraph {
            actions: vec![
                GraphAction {
                    id: first_id.as_str().into(),
                    resource_id: first_id.clone(),
                    role: ActionRole::CurrentCreate,
                    topology_authority: TopologyAuthority::default(),
                    topology_delta: TopologyDelta::default(),
                },
                GraphAction {
                    id: second_id.as_str().into(),
                    resource_id: second_id.clone(),
                    role: ActionRole::CurrentCreate,
                    topology_authority: TopologyAuthority {
                        current_direct: vec![edge.clone()],
                        ..Default::default()
                    },
                    topology_delta: TopologyDelta {
                        add_current_direct: vec![edge.clone()],
                        ..Default::default()
                    },
                },
            ],
            direct_edges: vec![GraphDirectEdge {
                from: first_id.as_str().into(),
                to: second_id.as_str().into(),
                origin: "depends_on",
            }],
            barriers: vec![],
            schedule: vec![first_id.as_str().into(), second_id.as_str().into()],
            stale_topology_snapshot: StaleTopologySnapshot::default(),
        };
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "topology".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            |action, _, _| {
                Ok(if action.resource_id == "base/job" {
                    if first_marker.exists() {
                        TaskObservationResultRecord::Satisfied
                    } else {
                        TaskObservationResultRecord::Unsatisfied
                    }
                } else if second_marker.exists() {
                    TaskObservationResultRecord::Satisfied
                } else {
                    TaskObservationResultRecord::Unsatisfied
                })
            },
        )
        .unwrap();
        assert!(
            execute_actions(&state_path, &[second.clone(), first.clone()], &mut backend).is_err()
        );
        assert!(backend.locked().document().operation().is_none());
        let first_record = first.clone();
        let second_record = second.clone();
        assert_eq!(
            execute_actions(&state_path, &[first, second], &mut backend).unwrap(),
            vec![TaskActionResult::Succeeded, TaskActionResult::Succeeded]
        );
        assert_eq!(
            backend
                .locked()
                .document()
                .topology()
                .unwrap()
                .current_direct(),
            [edge]
        );
        let complete = |mut action: TaskActionRecord| {
            action.mark_running().unwrap();
            action.mark_launch_attempted().unwrap();
            let manifest = manifest_for(&state_path, &action).unwrap();
            action
                .record_verified_outcome(
                    TaskVerifiedOutcome {
                        exit_code: 0,
                        post_observation: TaskPostObservation::Satisfied,
                        managed_data: BTreeMap::new(),
                    },
                    &manifest,
                )
                .unwrap();
            action.commit_success().unwrap();
            action
        };
        let completed = BTreeMap::from([
            (first_id.as_str().to_owned(), complete(first_record)),
            (second_id.as_str().to_owned(), complete(second_record)),
        ]);
        let operation = TaskOperationDocument::new(
            "topology-replay".into(),
            format!("sha256:{}", "0".repeat(64)),
            completed,
            backend.graph.clone(),
        );
        backend
            .locked
            .transition(|document| document.set_operation(operation))
            .unwrap();
        drop(backend);
        let file = state_path.join("state.json");
        let mut state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        state["applied_lifecycle_topology"]["current"] = serde_json::json!([]);
        std::fs::write(&file, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(TaskLockedDocument::open(ResolvedPath::new(&state_path).unwrap()).is_err());
    }

    #[test]
    fn failed_first_task_skips_dependent_task_and_closes_operation() {
        let root = Fixture::new();
        let (first, mut graph, first_marker) = fixture(root.path());
        let (second, _, second_marker) =
            fixture_with_id(root.path(), "base/second", "second-result");
        let first_id = FullyQualifiedResourceId::parse(&first.resource_id).unwrap();
        let second_id = FullyQualifiedResourceId::parse(&second.resource_id).unwrap();
        graph.actions.push(GraphAction {
            id: second.resource_id.clone(),
            resource_id: second_id.clone(),
            role: ActionRole::CurrentCreate,
            topology_authority: TopologyAuthority::default(),
            topology_delta: TopologyDelta::default(),
        });
        graph.direct_edges.push(GraphDirectEdge {
            from: first_id.as_str().into(),
            to: second_id.as_str().into(),
            origin: "depends_on",
        });
        graph.schedule.push(second.resource_id.clone());
        let state_path = root.path().join("state");
        let mut first_observations = 0;
        let graph_for_record = graph.clone();
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "abort-operation".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            |action, _, _| {
                if action.resource_id == "base/job" {
                    first_observations += 1;
                    if first_observations > 1 {
                        return Ok(TaskObservationResultRecord::Satisfied);
                    }
                }
                Ok(TaskObservationResultRecord::Unsatisfied)
            },
        )
        .unwrap();
        assert_eq!(
            execute_actions(&state_path, &[first, second], &mut backend).unwrap(),
            vec![TaskActionResult::FailedBeforeLaunch]
        );
        assert!(!first_marker.exists());
        assert!(!second_marker.exists());
        assert!(backend.locked().document().operation().is_none());
        let source = std::fs::read_to_string(state_path.join("state.json")).unwrap();
        assert!(source.contains("\"active_operation\":null"));

        drop(backend);
        let (first_for_record, _, _) = fixture(root.path());
        let (second_for_record, _, _) =
            fixture_with_id(root.path(), "base/second", "second-result");
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "inspect-abort".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph_for_record,
            |_, _, _| Ok(TaskObservationResultRecord::Unsatisfied),
        )
        .unwrap();
        backend
            .preflight(&[first_for_record.clone(), second_for_record.clone()])
            .unwrap();
        backend
            .begin(&[first_for_record.clone(), second_for_record])
            .unwrap();
        backend.mark_running(&first_for_record).unwrap();
        let mut running = first_for_record.clone();
        running.mark_running().unwrap();
        backend.mark_failed(&running).unwrap();
        backend.abort_after(&running).unwrap();
        let source = std::fs::read_to_string(state_path.join("state.json")).unwrap();
        let value: serde_json::Value = serde_json::from_str(&source).unwrap();
        assert_eq!(
            value["active_operation"]["actions"]["base/second"]["status"],
            "skipped"
        );
        assert_eq!(
            value["active_operation"]["skip_reasons"]["base/second"]["kind"],
            "dependency"
        );
        assert_eq!(
            value["active_operation"]["skip_reasons"]["base/second"]["blocking_action_id"],
            "base/job"
        );
    }

    #[test]
    fn outcome_publication_error_after_replacement_recovers_without_observation() {
        let root = Fixture::new();
        let (mut action, graph, marker) = fixture(root.path());
        let state_path = root.path().join("state");
        let mut backend = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "operation-5".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph.clone(),
            |_, _, _| {
                Ok(if marker.exists() {
                    TaskObservationResultRecord::Satisfied
                } else {
                    TaskObservationResultRecord::Unsatisfied
                })
            },
        )
        .unwrap();
        backend.preflight(std::slice::from_ref(&action)).unwrap();
        backend.begin(std::slice::from_ref(&action)).unwrap();
        backend.mark_running(&action).unwrap();
        action.mark_running().unwrap();
        backend.mark_launch_attempted(&action).unwrap();
        action.mark_launch_attempted().unwrap();
        let outcome = TaskVerifiedOutcome {
            exit_code: 0,
            post_observation: TaskPostObservation::Satisfied,
            managed_data: BTreeMap::new(),
        };
        let _fault = fail_migration_publication_at_for_test(
            MigrationPublicationFault::PostPublicationValidation,
        );
        assert!(backend.record_verified_outcome(&action, &outcome).is_err());
        assert!(backend.locked().document().task_known("base/job").is_none());
        assert!(
            backend
                .locked()
                .document()
                .operation()
                .unwrap()
                .task_actions()
                .next()
                .unwrap()
                .verified_outcome
                .is_some()
        );
        let manifest = manifest_for(&state_path, &action).unwrap();
        action.record_verified_outcome(outcome, &manifest).unwrap();
        drop(backend);
        let mut resumed = TaskRepositoryBackend::new_approved_for_test(
            ResolvedPath::new(&state_path).unwrap(),
            "operation-5".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph,
            |_, _, _| Err(TaskObserveError::Unapproved),
        )
        .unwrap();
        assert_eq!(
            recover_action(&state_path, &action, &mut resumed).unwrap(),
            TaskActionResult::Succeeded
        );
        assert!(resumed.locked().document().task_known("base/job").is_some());
    }
}
