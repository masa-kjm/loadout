//! State repository adapter for internal task execution and recovery.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::application::task::{TaskActionBackend, TaskObserveError, recorded_observe_approval};
use crate::application::task_builder::{TaskBuildError, build_task_action};
use crate::domain::paths::ResolvedPath;
use crate::domain::plan::PlannedActionGraph;
use crate::domain::plan::PlannedTaskAction;
use crate::executor::task::verify_pinned;
use crate::inspection::task::ObservationReporter;
use crate::inspection::task_approval::ApprovalSet;
use crate::resolver::ResolvedApplyInput;
use crate::resolver::{TaskSourceProof, TaskSourceRole};
use crate::state::operation::{ActionStatus, RecordedAction};
use crate::state::task_artifact::verify_task_artifact;
use crate::state::task_document::{
    TaskDocumentError, TaskLockedDocument, TaskOperationDocument, TaskStateDocument,
};
use crate::state::task_record::{
    TaskActionKindRecord, TaskActionRecord, TaskActionStatusRecord, TaskArtifactManifestRecord,
    TaskArtifactRoleRecord, TaskConditionRecord, TaskObservationResultRecord,
    TaskObservationSourceRecord, TaskVerifiedOutcome,
};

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
    DirectoryCopy(String),
    OwnershipBlocked(String),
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
        last_process_output: None,
        #[cfg(test)]
        process_outcome_for_test: None,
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
            if operation.terminal_file_action(&id) {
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

pub(crate) struct MixedRecoveryReport {
    pub(crate) operation_id: String,
    pub(crate) effects: Vec<MixedRecoveryEffect>,
}

pub(crate) struct MixedRecoveryEffect {
    pub(crate) action_id: String,
    pub(crate) resource_id: String,
    pub(crate) from: TaskActionStatusRecord,
    pub(crate) to: TaskActionStatusRecord,
    pub(crate) temporary_cleaned: bool,
}

/// Recovers a recorded mixed operation using its one locked state document.
///
/// No planned action is replayed here. File decisions use recorded target predicates and task
/// decisions use durable launch/outcome facts; pending actions are failed or skipped without launch.
pub(crate) fn recover_active_mixed_operation(
    state_directory: ResolvedPath,
    home_directory: &Path,
    approvals: ApprovalSet,
) -> Result<bool, TaskRecoveryError> {
    let locked =
        TaskLockedDocument::open(state_directory.clone()).map_err(TaskRecoveryError::State)?;
    recover_locked_mixed_operation(
        locked,
        state_directory.as_path(),
        home_directory,
        approvals,
        super::directory_copy::RecoveryCleanup::Legacy,
        &mut |_| {},
        &mut |_, _, _| {},
        &mut |_| {},
        &mut |_| {},
    )
    .map(|(_, unresolved)| unresolved)
}

#[allow(clippy::too_many_arguments)]
fn recover_locked_mixed_operation(
    mut locked: TaskLockedDocument,
    state_directory: &Path,
    home_directory: &Path,
    approvals: ApprovalSet,
    cleanup: super::directory_copy::RecoveryCleanup<'_>,
    report_recovery: &mut dyn FnMut(&MixedRecoveryReport),
    report_observation: &mut ObservationReporter<'_>,
    report_cleanup_issue: &mut dyn FnMut(&crate::inspection::path_claims::ClaimIssue),
    report_filesystem_issue: &mut dyn FnMut(&str),
) -> Result<(TaskLockedDocument, bool), TaskRecoveryError> {
    use crate::application::{apply::RecoveryDecision, task::TaskActionResult};

    let path = state_directory.to_path_buf();
    let Some(operation) = locked.document().operation() else {
        return Ok((locked, false));
    };
    if let Some(recovery) = locked
        .document()
        .prepare_ownership_recovery()
        .map_err(TaskRecoveryError::State)?
        .map_err(TaskRecoveryError::OwnershipBlocked)?
    {
        let decision = crate::inspection::file_link::FileLinkInspector::new(home_directory)
            .ok()
            .and_then(|inspector| {
                super::apply::recovery_decision(&inspector, &recovery.action).ok()
            });
        if decision != Some(RecoveryDecision::Succeeded) {
            return Err(TaskRecoveryError::OwnershipBlocked(recovery.diagnostic(
                "the recorded shared target effect could not be verified safely",
            )));
        }
        let effects = operation
            .action_summaries()
            .map_err(TaskRecoveryError::State)?
            .into_iter()
            .filter_map(|summary| {
                let to = if summary.id == recovery.action_id {
                    TaskActionStatusRecord::Succeeded
                } else if summary.status == TaskActionStatusRecord::Pending {
                    TaskActionStatusRecord::Skipped
                } else {
                    return None;
                };
                Some(MixedRecoveryEffect {
                    action_id: summary.id,
                    resource_id: summary.resource_id,
                    from: summary.status,
                    to,
                    temporary_cleaned: false,
                })
            })
            .collect();
        let report = MixedRecoveryReport {
            operation_id: recovery.operation_id.clone(),
            effects,
        };
        let mut expected = None;
        let publication = locked.transition(|document| {
            document.close_recovered_ownership(recovery)?;
            expected = Some(document.snapshot_bytes()?);
            Ok(())
        });
        if let Err(error) = publication {
            if expected.is_some_and(|expected| {
                locked
                    .document()
                    .snapshot_bytes()
                    .is_ok_and(|actual| actual == expected)
            }) {
                report_recovery(&report);
            }
            return Err(TaskRecoveryError::State(error));
        }
        let _ = locked.collect_orphan_artifacts();
        report_recovery(&report);
        return Ok((locked, false));
    }
    let graph = operation.graph().map_err(TaskRecoveryError::State)?;
    for action in operation.task_actions() {
        if action.kind == TaskActionKindRecord::Release
            && action.status == TaskActionStatusRecord::Running
            && !TaskApprovalPolicy::Checked(approvals.clone())
                .allows(action, TaskObservationSourceRecord::Old)
        {
            return Err(TaskRecoveryError::State(TaskDocumentError::Invalid(
                "task recovery observe is unapproved",
            )));
        }
    }
    let observe_approvals = approvals.clone();
    let observe_path = path.clone();
    let recovery_state_path = path.clone();
    // A recovery observation can itself determine a durable release result.
    let observations = std::cell::RefCell::new(Vec::new());
    let mut backend = TaskRepositoryBackend {
        state_directory: path,
        operation_id: operation.id().to_owned(),
        desired_hash: operation.desired_hash().to_owned(),
        graph,
        observe: |action: &TaskActionRecord, source: TaskObservationSourceRecord, _: &Path| {
            crate::application::task::observe_recorded_task_with(
                &observe_path,
                action,
                source,
                &observe_approvals,
                &mut |_, source, result| observations.borrow_mut().push((source, result)),
            )
        },
        approvals: TaskApprovalPolicy::Checked(approvals),
        source_proofs: BTreeMap::new(),
        last_process_output: None,
        #[cfg(test)]
        process_outcome_for_test: None,
        locked,
    };
    let collect_effects = matches!(cleanup, super::directory_copy::RecoveryCleanup::Guarded(_))
        || backend
            .locked()
            .document()
            .operation()
            .is_some_and(TaskOperationDocument::is_update);
    let before = if collect_effects {
        backend
            .locked()
            .document()
            .operation()
            .expect("operation was checked")
            .action_summaries()
            .map_err(TaskRecoveryError::State)?
    } else {
        Vec::new()
    };
    let mut cleaned = BTreeSet::new();
    let schedule = backend
        .locked()
        .document()
        .operation()
        .expect("operation was checked")
        .schedule()
        .to_vec();
    let result = (|| {
        for id in schedule {
            if let Some(action) = backend
                .locked()
                .document()
                .operation()
                .and_then(|operation| operation.task_action(&id))
                .cloned()
            {
                match action.status {
                    TaskActionStatusRecord::Running => {
                        let result = crate::application::task::recover_action(
                            &recovery_state_path,
                            &action,
                            &mut backend,
                        )
                        .map_err(TaskRecoveryError::Execute)?;
                        if result != TaskActionResult::Succeeded {
                            backend
                                .abort_after(&action)
                                .map_err(TaskRecoveryError::State)?;
                        }
                        for (source, observation) in observations.take() {
                            report_observation(&action.resource_id, source, observation);
                        }
                    }
                    TaskActionStatusRecord::Pending => {
                        let initiator = mixed_abort_initiator(
                            backend
                                .locked()
                                .document()
                                .operation()
                                .expect("operation was checked"),
                        )
                        .map_err(TaskRecoveryError::State)?;
                        backend
                            .locked_mut()
                            .transition(|document| {
                                let operation = document
                                    .operation_mut()
                                    .ok_or(TaskDocumentError::Invalid("no active operation"))?;
                                if let Some(initiator) = initiator.as_deref() {
                                    operation.skip_pending_after_action(initiator)
                                } else {
                                    operation.recover_pending_task(&id)
                                }
                            })
                            .map_err(TaskRecoveryError::State)?;
                    }
                    _ => {}
                }
                continue;
            }
            let tree = backend
                .locked()
                .document()
                .operation()
                .expect("operation was checked")
                .directory_copy_action(&id)
                .map_err(TaskRecoveryError::State)?;
            if let Some(tree) = tree {
                match tree.status() {
                    ActionStatus::Pending => backend
                        .locked_mut()
                        .recover_unstarted_directory_copy(&id)
                        .map_err(TaskRecoveryError::State)?,
                    ActionStatus::Running | ActionStatus::Uncertain => {
                        if tree.status() == ActionStatus::Uncertain
                            && backend
                                .locked()
                                .document()
                                .operation()
                                .expect("operation was checked")
                                .action_summaries()
                                .map_err(TaskRecoveryError::State)?
                                .iter()
                                .any(|action| action.status == TaskActionStatusRecord::Pending)
                        {
                            skip_remaining(backend.locked_mut(), &id)
                                .map_err(TaskRecoveryError::State)?;
                        }
                        let claims = match cleanup {
                            super::directory_copy::RecoveryCleanup::Legacy => None,
                            super::directory_copy::RecoveryCleanup::Guarded(claims) => claims,
                        };
                        let recovery = super::directory_copy::recover_tree(
                            backend.locked_mut(),
                            &id,
                            home_directory,
                            claims,
                            || {
                                cleaned.insert(id.clone());
                            },
                        )
                        .map_err(|error| match error {
                            super::directory_copy::TreeActionError::State(error) => {
                                TaskRecoveryError::State(error)
                            }
                            error => TaskRecoveryError::DirectoryCopy(error.to_string()),
                        })?;
                        if let Some(issue) = recovery.issue.as_deref() {
                            report_filesystem_issue(issue);
                        }
                    }
                    ActionStatus::Succeeded | ActionStatus::Failed | ActionStatus::Skipped => {}
                }
                continue;
            }
            let action = backend
                .locked()
                .document()
                .operation()
                .expect("operation was checked")
                .file_action(&id)
                .map_err(TaskRecoveryError::State)?
                .ok_or(TaskRecoveryError::State(TaskDocumentError::Invalid(
                    "mixed schedule names an absent action",
                )))?;
            match action.status() {
                ActionStatus::Pending => {
                    let initiator = mixed_abort_initiator(
                        backend
                            .locked()
                            .document()
                            .operation()
                            .expect("operation was checked"),
                    )
                    .map_err(TaskRecoveryError::State)?;
                    backend
                        .locked_mut()
                        .transition(|document| {
                            if let Some(initiator) = initiator.as_deref() {
                                document
                                    .operation_mut()
                                    .ok_or(TaskDocumentError::Invalid("no active operation"))?
                                    .skip_pending_after_action(initiator)
                            } else {
                                document.mark_file_without_known(&id, ActionStatus::Failed)
                            }
                        })
                        .map_err(TaskRecoveryError::State)?;
                }
                ActionStatus::Running | ActionStatus::Uncertain => {
                    let (decision, temporary_cleaned) = mixed_file_recovery_decision(
                        home_directory,
                        &action,
                        cleanup,
                        report_cleanup_issue,
                        report_filesystem_issue,
                    );
                    if temporary_cleaned {
                        cleaned.insert(id.clone());
                    }
                    match decision {
                        RecoveryDecision::Succeeded => backend
                            .locked_mut()
                            .transition(|document| document.commit_file_success(&id))
                            .map_err(TaskRecoveryError::State)?,
                        RecoveryDecision::Failed | RecoveryDecision::Uncertain => {
                            let status = if decision == RecoveryDecision::Failed {
                                ActionStatus::Failed
                            } else {
                                ActionStatus::Uncertain
                            };
                            backend
                                .locked_mut()
                                .transition(|document| {
                                    if action.status() != status {
                                        document.mark_file_without_known(&id, status)?;
                                    }
                                    document
                                        .operation_mut()
                                        .ok_or(TaskDocumentError::Invalid("no active operation"))?
                                        .skip_pending_after_action(&id)
                                })
                                .map_err(TaskRecoveryError::State)?;
                        }
                    }
                }
                ActionStatus::Succeeded | ActionStatus::Failed | ActionStatus::Skipped => {}
            }
        }
        Ok(())
    })();
    let operation = backend
        .locked()
        .document()
        .operation()
        .expect("operation remains until recovery finishes");
    if collect_effects {
        let after = operation
            .action_summaries()
            .map_err(TaskRecoveryError::State)?;
        let effects = before
            .into_iter()
            .zip(after)
            .filter_map(|(from, to)| {
                let temporary_cleaned = cleaned.contains(&from.id);
                (from.status != to.status || temporary_cleaned).then_some(MixedRecoveryEffect {
                    action_id: from.id,
                    resource_id: from.resource_id,
                    from: from.status,
                    to: to.status,
                    temporary_cleaned,
                })
            })
            .collect();
        report_recovery(&MixedRecoveryReport {
            operation_id: operation.id().to_owned(),
            effects,
        });
    }
    result?;
    let terminal = operation.all_actions_terminal();
    if terminal {
        backend.finish().map_err(TaskRecoveryError::State)?;
    }
    Ok((backend.locked, !terminal))
}

fn mixed_abort_initiator(
    operation: &TaskOperationDocument,
) -> Result<Option<String>, TaskDocumentError> {
    for id in operation.schedule() {
        if operation.task_action(id).is_some_and(|task| {
            matches!(
                task.status,
                TaskActionStatusRecord::Failed
                    | TaskActionStatusRecord::Uncertain
                    | TaskActionStatusRecord::Resolved
            )
        }) || operation.file_action(id)?.is_some_and(|file| {
            matches!(
                file.status(),
                ActionStatus::Failed | ActionStatus::Uncertain
            )
        }) || operation.directory_copy_action(id)?.is_some_and(|tree| {
            matches!(
                tree.status(),
                ActionStatus::Failed | ActionStatus::Uncertain
            )
        }) {
            return Ok(Some(id.clone()));
        }
    }
    Ok(None)
}

fn skip_remaining(
    locked: &mut TaskLockedDocument,
    action_id: &str,
) -> Result<(), TaskDocumentError> {
    locked.transition(|document| {
        document
            .operation_mut()
            .ok_or(TaskDocumentError::Invalid("mixed operation is absent"))?
            .skip_pending_after_action(action_id)
    })
}

fn mixed_file_recovery_decision(
    home_directory: &Path,
    action: &RecordedAction,
    cleanup: super::directory_copy::RecoveryCleanup<'_>,
    report_cleanup_issue: &mut dyn FnMut(&crate::inspection::path_claims::ClaimIssue),
    report_issue: &mut dyn FnMut(&str),
) -> (crate::application::apply::RecoveryDecision, bool) {
    use crate::application::apply::{RecoveryDecision, condition_holds, recovery_decision};
    use crate::domain::plan::TargetCondition;
    use crate::inspection::file_link::FileLinkInspector;

    let inspector = FileLinkInspector::new(home_directory).ok();
    let mut decision = inspector
        .as_ref()
        .and_then(|inspector| recovery_decision(inspector, action).ok())
        .unwrap_or(RecoveryDecision::Uncertain);
    let mut temporary_cleaned = false;
    if decision == RecoveryDecision::Uncertain
        && action.temporary_path().is_some()
        && action.temporary_staged().is_none_or(|staged| staged)
        && inspector.as_ref().is_some_and(|inspector| {
            condition_holds(inspector, &action.precondition()).unwrap_or(false)
                || condition_holds(
                    inspector,
                    &TargetCondition::Missing {
                        target_path: action.target_path().clone(),
                    },
                )
                .unwrap_or(false)
        })
    {
        match cleanup.check(
            action,
            inspector.as_ref().expect("cleanup requires an inspector"),
        ) {
            Ok(true) => {}
            Ok(false) => return (decision, false),
            Err(issue) => {
                report_cleanup_issue(&issue);
                return (decision, false);
            }
        }
        let guard = cleanup.mutation_guard(action);
        let result =
            if action.directory_link_facts().is_some() || action.replacement_facts().is_some() {
                crate::executor::file_link::FileLinkExecutor::new(home_directory)
                    .map_err(|error| error.to_string())
                    .and_then(|executor| {
                        let executor = if let Some(guard) = guard {
                            executor.with_mutation_guard(guard)
                        } else {
                            executor
                        };
                        if action.directory_link_facts().is_some() {
                            executor
                                .cleanup_recorded_directory_link_temporary(action)
                                .map_err(|error| error.to_string())
                        } else {
                            executor
                                .cleanup_recorded_replacement_temporary(action)
                                .map_err(|error| error.to_string())
                        }
                    })
            } else {
                crate::executor::file_copy::FileCopyExecutor::new(home_directory)
                    .map_err(|error| error.to_string())
                    .and_then(|executor| {
                        let executor = if let Some(guard) = guard {
                            executor.with_mutation_guard(guard)
                        } else {
                            executor
                        };
                        executor
                            .cleanup_recorded_temporary(action)
                            .map_err(|error| error.to_string())
                    })
            };
        match result {
            Ok(()) => {
                temporary_cleaned = true;
                decision = inspector
                    .as_ref()
                    .and_then(|inspector| recovery_decision(inspector, action).ok())
                    .unwrap_or(RecoveryDecision::Uncertain)
            }
            Err(issue) => {
                let temporary = action
                    .temporary_path()
                    .expect("recorded cleanup requires a temporary");
                report_issue(&format!(
                    "File effect {} at {}, temporary {}: {issue}",
                    action.resource_id(),
                    action.target_path().as_path().display(),
                    temporary.as_path().display(),
                ));
            }
        }
    }
    (decision, temporary_cleaned)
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
    let operation_id = crate::state::repository::new_operation_id()
        .as_str()
        .to_owned();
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

#[derive(Debug)]
pub(crate) enum TaskApplyPreparationError {
    Unapproved,
    Lock(TaskDocumentError),
    Unresolved(String),
    Query(crate::application::queries::QueryError),
    Recovery(TaskRecoveryError),
}

/// A verified update is closed under the apply lock before any fresh observe request.
fn finalize_verified_update(
    request: &super::queries::DeclarationRequest,
    locked: TaskLockedDocument,
    report_recovery: &mut dyn FnMut(&MixedRecoveryReport),
) -> Result<TaskLockedDocument, TaskApplyPreparationError> {
    let Some(operation) = locked.document().operation() else {
        return Ok(locked);
    };
    if !operation.task_actions().any(|action| {
        action.kind == TaskActionKindRecord::Update
            && action.status == TaskActionStatusRecord::Running
            && action.verified_outcome.is_some()
    }) {
        return Ok(locked);
    }
    let id = operation.id().to_owned();
    let (locked, unresolved) = recover_locked_mixed_operation(
        locked,
        request.context.state_directory().as_path(),
        request.context.home_directory().as_path(),
        ApprovalSet::new(&[]),
        super::directory_copy::RecoveryCleanup::Legacy,
        report_recovery,
        &mut |_, _, _| {},
        &mut |_| {},
        &mut |_| {},
    )
    .map_err(TaskApplyPreparationError::Recovery)?;
    if unresolved {
        return Err(TaskApplyPreparationError::Unresolved(id));
    }
    Ok(locked)
}

/// Acquires the apply lock before enumerating or presenting any observation requests.
pub(crate) fn begin_task_apply(
    request: &crate::application::queries::DeclarationRequest,
    report_recovery: &mut dyn FnMut(&MixedRecoveryReport),
) -> Result<
    (
        TaskLockedDocument,
        crate::application::queries::PreparedTaskApply,
    ),
    TaskApplyPreparationError,
> {
    use crate::application::queries;
    let state_directory = request.context.state_directory();
    // Keep invalid state rejection side effect free even when no lock file exists.
    TaskStateDocument::load(state_directory)
        .map_err(|error| TaskApplyPreparationError::Query(queries::QueryError::TaskState(error)))?;
    let locked = TaskLockedDocument::open(state_directory.clone())
        .map_err(TaskApplyPreparationError::Lock)?;
    let locked = finalize_verified_update(request, locked, report_recovery)?;
    let prepared = queries::prepare_task_apply(request, locked.document())
        .map_err(TaskApplyPreparationError::Query)?;
    Ok((locked, prepared))
}

pub(crate) fn recover_and_plan_task_apply(
    request: &crate::application::queries::DeclarationRequest,
    mut locked: TaskLockedDocument,
    mut prepared: crate::application::queries::PreparedTaskApply,
    approvals: &ApprovalSet,
    mut report_recovery: impl FnMut(&str),
    report_observation: &mut ObservationReporter<'_>,
) -> Result<
    (
        TaskLockedDocument,
        ResolvedApplyInput,
        crate::domain::plan::Plan,
    ),
    TaskApplyPreparationError,
> {
    use crate::application::queries;
    fn check_approval(
        prepared: &queries::PreparedTaskApply,
        approvals: &ApprovalSet,
    ) -> Result<(), TaskApplyPreparationError> {
        if prepared
            .required
            .iter()
            .any(|entry| !approvals.is_allowed(&entry.approval))
        {
            return Err(TaskApplyPreparationError::Unapproved);
        }
        Ok(())
    }
    check_approval(&prepared, approvals)?;
    let state_directory = request.context.state_directory();
    if let Some(id) = locked
        .document()
        .operation()
        .map(|operation| operation.id().to_owned())
    {
        let unresolved;
        (locked, unresolved) = recover_locked_mixed_operation(
            locked,
            state_directory.as_path(),
            request.context.home_directory().as_path(),
            approvals.clone(),
            super::directory_copy::RecoveryCleanup::Legacy,
            &mut |_| {},
            report_observation,
            &mut |_| {},
            &mut |_| {},
        )
        .map_err(TaskApplyPreparationError::Recovery)?;
        if unresolved {
            return Err(TaskApplyPreparationError::Unresolved(id));
        }
        report_recovery(&id);
        prepared = queries::prepare_task_apply(request, locked.document())
            .map_err(TaskApplyPreparationError::Query)?;
        check_approval(&prepared, approvals)?;
    }
    let plan = queries::plan_task_with_state(
        &prepared.resolved,
        locked.document(),
        &request.context,
        approvals,
        report_observation,
    )
    .map_err(TaskApplyPreparationError::Query)?;
    Ok((locked, prepared.resolved, plan))
}

/// Combined approvals and the fixed safety inventory are prepared from the same locked snapshot.
pub(crate) struct PreparedCandidateTaskRecovery {
    locked: TaskLockedDocument,
    claims: Option<crate::domain::path_claims::ClaimContext>,
    pub(crate) required: Vec<crate::application::queries::TaskObserveRequest>,
}

pub(crate) fn begin_candidate_task_apply(
    request: &super::queries::DeclarationRequest,
    report_recovery: &mut dyn FnMut(&MixedRecoveryReport),
) -> Result<PreparedCandidateTaskRecovery, TaskApplyPreparationError> {
    let locked = super::directory_copy::lock_candidate_apply(request, true)?;
    let locked = finalize_verified_update(request, locked, report_recovery)?;
    prepare_candidate_mixed_recovery(request, locked, true)
        .map_err(TaskApplyPreparationError::Query)
}

pub(super) fn prepare_candidate_mixed_recovery(
    request: &super::queries::DeclarationRequest,
    locked: TaskLockedDocument,
    allow_tasks: bool,
) -> Result<PreparedCandidateTaskRecovery, super::queries::QueryError> {
    use super::queries::QueryError;
    let state = locked.document();
    let recorded = state
        .operation()
        .map(|operation| {
            operation
                .schedule()
                .iter()
                .filter_map(|id| operation.file_action(id).transpose())
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()
        .map_err(QueryError::TaskState)?
        .unwrap_or_default();
    let recorded_tree_actions = state
        .operation()
        .map(|operation| {
            operation
                .schedule()
                .iter()
                .filter_map(|id| operation.directory_copy_action(id).transpose())
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()
        .map_err(QueryError::TaskState)?
        .unwrap_or_default();
    let recorded_trees = recorded_tree_actions
        .iter()
        .map(|action| super::directory_copy::RecordedTreePaths {
            action: action.action(),
            temporary: action.temporary(),
        })
        .collect::<Vec<_>>();
    if !allow_tasks
        && state
            .operation()
            .is_some_and(|operation| operation.task_actions().next().is_some())
    {
        return Err(QueryError::TaskState(TaskDocumentError::Invalid(
            "recorded task action requires Task-aware apply",
        )));
    }
    if recorded.is_empty() && recorded_trees.is_empty() {
        let required = if allow_tasks {
            let resolved = super::directory_copy::resolve_fresh_candidate(request, true)?;
            super::queries::task_apply_observe_requests(
                request,
                state,
                resolved.existing.desired(),
            )?
        } else {
            Vec::new()
        };
        return Ok(PreparedCandidateTaskRecovery {
            locked,
            claims: None,
            required,
        });
    }
    let known = state.file_known().map_err(QueryError::TaskState)?;
    let known_trees = state
        .directory_copy_known()
        .map_err(QueryError::TaskState)?;
    let prepared = super::directory_copy::prepare_recovery(
        request,
        super::directory_copy::RecoverySnapshot {
            known: &known,
            known_trees: &known_trees,
            recorded: recorded.iter().collect(),
            recorded_trees,
        },
        allow_tasks,
    )?;
    let required = if allow_tasks {
        super::queries::task_apply_observe_requests(request, state, &prepared.tasks)?
    } else {
        Vec::new()
    };
    Ok(PreparedCandidateTaskRecovery {
        locked,
        claims: prepared.claims,
        required,
    })
}

pub(crate) fn recover_candidate_mixed_operation(
    request: &super::queries::DeclarationRequest,
    prepared: PreparedCandidateTaskRecovery,
    approvals: &ApprovalSet,
    report_recovery: &mut dyn FnMut(&MixedRecoveryReport),
    report_observation: &mut ObservationReporter<'_>,
    report_cleanup_issue: &mut dyn FnMut(&crate::inspection::path_claims::ClaimIssue),
    report_filesystem_issue: &mut dyn FnMut(&str),
) -> Result<TaskLockedDocument, TaskApplyPreparationError> {
    let PreparedCandidateTaskRecovery {
        locked,
        claims,
        required,
    } = prepared;
    if required
        .iter()
        .any(|entry| !approvals.is_allowed(&entry.approval))
    {
        return Err(TaskApplyPreparationError::Unapproved);
    }
    let Some(operation) = locked.document().operation() else {
        return Ok(locked);
    };
    let id = operation.id().to_owned();
    let (locked, unresolved) = recover_locked_mixed_operation(
        locked,
        request.context.state_directory().as_path(),
        request.context.home_directory().as_path(),
        approvals.clone(),
        super::directory_copy::RecoveryCleanup::Guarded(claims.as_ref()),
        report_recovery,
        report_observation,
        report_cleanup_issue,
        report_filesystem_issue,
    )
    .map_err(TaskApplyPreparationError::Recovery)?;
    if unresolved {
        return Err(TaskApplyPreparationError::Unresolved(id));
    }
    Ok(locked)
}

/// Resolves all current Sources and refreshes approvals from the post-recovery state.
pub(crate) fn plan_candidate_mixed_apply(
    request: &super::queries::DeclarationRequest,
    locked: &TaskLockedDocument,
    approvals: &ApprovalSet,
    report_observation: &mut ObservationReporter<'_>,
) -> Result<
    (
        crate::resolver::directory_copy::DirectoryCopyCandidate,
        super::directory_copy::CandidatePlan,
    ),
    TaskApplyPreparationError,
> {
    use super::{directory_copy, queries};
    use TaskApplyPreparationError::Query;
    let state = locked.document();
    if let Some(operation) = state.operation() {
        return Err(TaskApplyPreparationError::Unresolved(
            operation.id().to_owned(),
        ));
    }
    let known_trees = state
        .directory_copy_known()
        .map_err(|error| Query(queries::QueryError::TaskState(error)))?;
    let mut candidate = directory_copy::resolve_fresh_candidate(request, true).map_err(Query)?;
    candidate.existing.extend_task_artifact_exclusions(
        known_trees
            .iter()
            .map(|tree| tree.definition.target_path.clone()),
    );
    let context = &request.context;
    let known = state
        .file_known()
        .map_err(|error| Query(queries::QueryError::TaskState(error)))?;
    let known_tasks = queries::planner_known_tasks(state, context.state_directory().as_path())
        .map_err(|error| Query(queries::QueryError::TaskState(error)))?;
    let plan =
        directory_copy::plan_candidate(&candidate, &known, &known_trees, &known_tasks, || {
            let desired = candidate.existing.desired();
            let required =
                queries::task_apply_observe_requests(request, state, desired).map_err(Query)?;
            if required
                .iter()
                .any(|entry| !approvals.is_allowed(&entry.approval))
            {
                return Err(TaskApplyPreparationError::Unapproved);
            }
            let (actual, directory_actual) = directory_copy::observe_existing_files(
                desired,
                &known,
                context.home_directory().as_path(),
            )
            .map_err(Query)?;
            let task_actual = queries::observe_task_actual(
                desired,
                state,
                &candidate.existing,
                context.environment_config_path().as_path(),
                context.state_directory().as_path(),
                approvals,
                report_observation,
            )
            .map_err(Query)?;
            Ok((actual, directory_actual, task_actual))
        })?;
    Ok((candidate, plan))
}

impl From<crate::resolver::ResolverError> for TaskApplyPreparationError {
    fn from(error: crate::resolver::ResolverError) -> Self {
        Self::Query(super::queries::QueryError::Resolution(error))
    }
}

#[derive(Debug)]
pub(crate) enum MixedApplyError {
    Blocked,
    State(TaskDocumentError),
    Build(TaskBuildError),
    Preflight(String),
    Execution(String),
    OperationCreation(TaskDocumentError),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MixedApplyOutcome {
    Declined,
    Applied(Vec<String>),
    Failed(Vec<String>),
    Uncertain(Vec<String>),
}

/// Applies one confirmed mixed schedule using a single locked state writer.
///
/// The caller supplies a fresh executable Plan; every file and task action is preflighted
/// before the complete operation is published, and only recorded actions are dispatched.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
fn execute_mixed_plan(
    context: &crate::resolver::ResolverContext,
    resolved: &ResolvedApplyInput,
    plan: &crate::domain::plan::Plan,
    approvals: ApprovalSet,
    confirm: impl FnOnce() -> bool,
    report_process: impl FnMut(&str, &crate::executor::task::TaskRunOutcome),
) -> Result<MixedApplyOutcome, MixedApplyError> {
    let locked = TaskLockedDocument::open(context.state_directory().clone())
        .map_err(MixedApplyError::State)?;
    execute_locked_mixed_plan(
        context,
        locked,
        resolved,
        plan,
        approvals,
        confirm,
        &mut |_, _, _| {},
        report_process,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_locked_mixed_plan(
    context: &crate::resolver::ResolverContext,
    locked: TaskLockedDocument,
    resolved: &ResolvedApplyInput,
    plan: &crate::domain::plan::Plan,
    approvals: ApprovalSet,
    confirm: impl FnOnce() -> bool,
    report_observation: &mut ObservationReporter<'_>,
    report_process: impl FnMut(&str, &crate::executor::task::TaskRunOutcome),
) -> Result<MixedApplyOutcome, MixedApplyError> {
    execute_mixed_plan_with_generation(
        context,
        locked,
        resolved,
        plan,
        None,
        approvals,
        confirm,
        report_observation,
        report_process,
    )
}

struct CandidateExecution<'a> {
    candidate: &'a crate::resolver::directory_copy::DirectoryCopyCandidate,
    plan: super::directory_copy::CandidatePlan,
    report_issue: &'a mut dyn FnMut(&str),
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_candidate_mixed_plan(
    context: &crate::resolver::ResolverContext,
    locked: TaskLockedDocument,
    candidate: &crate::resolver::directory_copy::DirectoryCopyCandidate,
    plan: super::directory_copy::CandidatePlan,
    approvals: ApprovalSet,
    confirm: impl FnOnce() -> bool,
    report_observation: &mut ObservationReporter<'_>,
    report_process: impl FnMut(&str, &crate::executor::task::TaskRunOutcome),
    report_filesystem_issue: &mut dyn FnMut(&str),
) -> Result<MixedApplyOutcome, MixedApplyError> {
    let actions = plan.plan.clone();
    execute_mixed_plan_with_generation(
        context,
        locked,
        &candidate.existing,
        &actions,
        Some(CandidateExecution {
            candidate,
            plan,
            report_issue: report_filesystem_issue,
        }),
        approvals,
        confirm,
        report_observation,
        report_process,
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_mixed_plan_with_generation(
    context: &crate::resolver::ResolverContext,
    locked: TaskLockedDocument,
    resolved: &ResolvedApplyInput,
    plan: &crate::domain::plan::Plan,
    candidate: Option<CandidateExecution<'_>>,
    approvals: ApprovalSet,
    confirm: impl FnOnce() -> bool,
    report_observation: &mut ObservationReporter<'_>,
    mut report_process: impl FnMut(&str, &crate::executor::task::TaskRunOutcome),
) -> Result<MixedApplyOutcome, MixedApplyError> {
    use crate::application::apply::{ExecutionClassification, classify_resource_execution_error};
    use crate::application::task::TaskActionResult;
    use crate::domain::plan::{ActionKind, PlannedResourceAction};

    let state_directory = context.state_directory().clone();
    let home_directory = context.home_directory().as_path();
    if !plan.is_executable() {
        return Err(MixedApplyError::Blocked);
    }
    let environment_config = match context.environment_config_path().as_path().to_str() {
        Some(config) => config,
        None if candidate.is_some()
            && !plan
                .resource_actions()
                .iter()
                .any(|action| matches!(action, PlannedResourceAction::Task(_))) =>
        {
            ""
        }
        None => {
            return Err(MixedApplyError::Preflight(
                "task environment configuration path is not UTF-8".into(),
            ));
        }
    };
    let graph = plan.graph().cloned().ok_or(MixedApplyError::Preflight(
        "mixed plan lacks a durable graph".into(),
    ))?;
    let state_path = state_directory.as_path().to_path_buf();
    let hash = match candidate.as_ref() {
        Some(candidate) => candidate.candidate.desired_hash(),
        None => crate::domain::hashes::desired_hash(resolved.desired()),
    }
    .map_err(|error| MixedApplyError::Preflight(error.to_string()))?;
    let operation_id = crate::state::repository::new_operation_id()
        .as_str()
        .to_owned();
    let observe_approvals = approvals.clone();
    let observe_state_path = state_path.clone();
    let reporter = std::cell::RefCell::new(report_observation);
    let observations = std::cell::RefCell::new(None::<Vec<_>>);
    let mut backend = TaskRepositoryBackend::from_lock(
        state_directory,
        locked,
        operation_id,
        hash.as_str().to_owned(),
        graph.clone(),
        |action, source, _| {
            crate::application::task::observe_recorded_task_with(
                &observe_state_path,
                action,
                source,
                &observe_approvals,
                &mut |id, source, result| {
                    if let Some(buffer) = observations.borrow_mut().as_mut() {
                        buffer.push((source, result));
                    } else {
                        (reporter.borrow_mut())(id, source, result);
                    }
                },
            )
        },
    )
    .with_approvals(approvals.clone())
    .with_source_proofs(
        resolved
            .verified_task_sources()
            .iter()
            .map(|(id, proofs)| (id.as_str().to_owned(), proofs.clone()))
            .collect(),
    );
    if backend.locked().document().operation().is_some() {
        return Err(MixedApplyError::State(TaskDocumentError::Invalid(
            "active operation blocks a new mixed plan",
        )));
    }
    let preflight_candidate_trees =
        |candidate: &CandidateExecution<'_>| -> Result<(), MixedApplyError> {
            for action in plan.resource_actions() {
                if let PlannedResourceAction::DirectoryCopy(tree) = action {
                    super::directory_copy::preflight_tree(
                        &candidate.plan.claims,
                        tree,
                        candidate.candidate.store_roots.get(action.resource_id()),
                    )
                    .map_err(|error| MixedApplyError::Preflight(error.to_string()))?;
                }
            }
            Ok(())
        };
    if let Some(candidate) = candidate.as_ref() {
        preflight_candidate_trees(candidate)?;
        if resolved
            .desired()
            .variants()
            .iter()
            .any(|resource| matches!(resource, crate::domain::desired::ResolvedResource::Task(_)))
            || backend.locked().document().contains_task_history()
        {
            let request = super::queries::DeclarationRequest {
                context: context.clone(),
                root: Some(resolved.desired().root_profile().as_str().to_owned()),
            };
            let (_, current) = plan_candidate_mixed_apply(
                &request,
                backend.locked(),
                &approvals,
                &mut **reporter.borrow_mut(),
            )
            .map_err(|error| {
                MixedApplyError::Preflight(format!("locked mixed replan failed: {error:?}"))
            })?;
            if &current.plan != plan {
                return Err(MixedApplyError::Preflight(
                    "mixed plan changed after acquiring state lock".into(),
                ));
            }
        }
    } else {
        let required = crate::application::queries::required_task_observes(
            Some(resolved.desired()),
            backend.locked().document(),
            environment_config,
        )
        .map_err(|error| {
            MixedApplyError::Preflight(format!("invalid task approval request: {error:?}"))
        })?;
        if required
            .iter()
            .any(|request| !approvals.is_allowed(&request.approval))
        {
            return Err(MixedApplyError::Preflight(
                "mixed plan observations are unapproved".into(),
            ));
        }
        let current_plan = crate::application::queries::plan_task_with_state(
            resolved,
            backend.locked().document(),
            context,
            &approvals,
            &mut **reporter.borrow_mut(),
        )
        .map_err(|error| {
            MixedApplyError::Preflight(format!("locked mixed replan failed: {error:?}"))
        })?;
        if &current_plan != plan {
            return Err(MixedApplyError::Preflight(
                "mixed plan changed after acquiring state lock".into(),
            ));
        }
    }
    let link_executor = crate::executor::file_link::FileLinkExecutor::new(home_directory)
        .map_err(|error| MixedApplyError::Preflight(error.to_string()))?;
    let copy_executor = crate::executor::file_copy::FileCopyExecutor::new(home_directory)
        .map_err(|error| MixedApplyError::Preflight(error.to_string()))?;
    let directory_executor =
        crate::executor::directory_link::DirectoryLinkExecutor::new(home_directory)
            .map_err(|error| MixedApplyError::Preflight(error.to_string()))?;
    let executable = plan
        .resource_actions()
        .iter()
        .filter(|action| action.kind() != ActionKind::Noop)
        .collect::<Vec<_>>();
    if executable.len() != graph.schedule.len() {
        return Err(MixedApplyError::Preflight(
            "mixed plan action count differs from schedule".into(),
        ));
    }
    let by_resource = executable
        .iter()
        .map(|action| (action.resource_id().as_str(), *action))
        .collect::<BTreeMap<_, _>>();
    if by_resource.len() != executable.len() {
        return Err(MixedApplyError::Preflight(
            "mixed plan repeats a resource ID".into(),
        ));
    }
    let known = backend
        .locked()
        .document()
        .file_known()
        .map_err(MixedApplyError::State)?;
    let staging = plan
        .resource_actions()
        .iter()
        .any(|action| action.kind() == ActionKind::RunTask)
        .then(|| {
            crate::state::task_artifact::DisposableTaskArtifacts::new(
                resolved.task_artifact_exclusions().chain(
                    known
                        .resources()
                        .map(|resource| resource.target_path().as_path()),
                ),
            )
        })
        .transpose()
        .map_err(|error| MixedApplyError::Preflight(error.to_string()))?;
    let run_root = staging.as_ref().map(|directory| directory.path());
    let mut file_actions = Vec::new();
    let mut task_records = BTreeMap::new();
    for action_id in &graph.schedule {
        let node = graph
            .actions
            .iter()
            .find(|node| &node.id == action_id)
            .ok_or(MixedApplyError::Preflight(
                "mixed schedule names an absent graph action".into(),
            ))?;
        let action =
            by_resource
                .get(node.resource_id.as_str())
                .ok_or(MixedApplyError::Preflight(
                    "mixed graph names an absent planned action".into(),
                ))?;
        match action {
            PlannedResourceAction::Task(task) => {
                let proofs = resolved
                    .verified_task_sources()
                    .get(task.resource_id())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let old = backend
                    .locked()
                    .document()
                    .task_known(task.resource_id().as_str());
                let record = crate::application::task_builder::build_task_action_with_run_root(
                    task,
                    old,
                    environment_config,
                    &state_path,
                    run_root.unwrap_or(&state_path),
                    proofs,
                )
                .map_err(MixedApplyError::Build)?;
                task_records.insert(action_id.clone(), record);
            }
            _ if candidate.is_none() => {
                file_actions.push((action_id.clone(), (*action).clone()));
            }
            _ => {}
        }
    }
    let task_order = graph
        .schedule
        .iter()
        .filter_map(|id| task_records.get(id).cloned())
        .collect::<Vec<_>>();
    let mut prepared_tasks = backend
        .preflight_mixed_tasks_at(
            &task_order,
            run_root.map(|root| (root, &approvals)),
            &mut |id, source, result| (reporter.borrow_mut())(id, source, result),
        )
        .map_err(|error| MixedApplyError::Preflight(error.to_string()))?;
    if let Some(candidate) = candidate.as_ref()
        && !task_order.is_empty()
    {
        preflight_candidate_trees(candidate)?;
    }
    for action in plan.resource_actions() {
        if !matches!(
            action,
            PlannedResourceAction::Task(_) | PlannedResourceAction::DirectoryCopy(_)
        ) {
            crate::application::dispatch::preflight(
                &link_executor,
                &copy_executor,
                &directory_executor,
                action,
                resolved,
            )
            .map_err(|error| MixedApplyError::Preflight(error.to_string()))?;
        }
    }
    let legacy_files = if candidate.is_some() {
        BTreeMap::new()
    } else {
        backend
            .locked_mut()
            .build_file_records(&file_actions)
            .map_err(MixedApplyError::State)?
    };
    backend
        .locked()
        .preflight_writable()
        .map_err(|error| MixedApplyError::Preflight(error.to_string()))?;
    if !confirm() {
        return Ok(MixedApplyOutcome::Declined);
    }
    if graph.schedule.is_empty() {
        return Ok(MixedApplyOutcome::Applied(Vec::new()));
    }
    let candidate_sources = candidate
        .as_ref()
        .map(|execution| &execution.candidate.store_roots);
    let mut filesystem_reporter = None;
    let prepared_operation = if let Some(execution) = candidate {
        let temporaries = super::directory_copy::reserve_tree_temporaries(plan)
            .map_err(|error| MixedApplyError::Preflight(error.to_string()))?;
        let operation = execution
            .plan
            .prepare_operation(
                backend.operation_id.clone(),
                backend.desired_hash.clone(),
                &known,
                task_records.clone(),
                temporaries,
            )
            .map_err(|error| MixedApplyError::Preflight(format!("{error:?}")))?;
        filesystem_reporter = Some(execution.report_issue);
        Some(operation)
    } else {
        None
    };
    for (action_id, record) in &task_records {
        let action = by_resource[record.resource_id.as_str()];
        if let PlannedResourceAction::Task(task) = action
            && let PlannedTaskAction::Run { desired, .. } = task.as_ref()
        {
            let proofs = resolved
                .verified_task_sources()
                .get(desired.resource_id())
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let artifact =
                crate::state::task_artifact::publish_task_artifact(&state_path, desired, proofs)
                    .map_err(|error| MixedApplyError::Execution(error.to_string()))?;
            if artifact != record.artifact {
                return Err(MixedApplyError::Execution(format!(
                    "task artifact changed for {action_id}"
                )));
            }
        }
    }
    let claims = if let Some((operation, claims)) = prepared_operation {
        backend
            .locked_mut()
            .begin_directory_copy_operation(operation)
            .map_err(MixedApplyError::OperationCreation)?;
        Some(claims)
    } else {
        backend
            .begin_mixed(legacy_files, task_records)
            .map_err(MixedApplyError::State)?;
        None
    };
    let mut committed = Vec::new();
    for action_id in &graph.schedule {
        let node = graph
            .actions
            .iter()
            .find(|node| &node.id == action_id)
            .expect("validated graph schedule");
        let action = by_resource[node.resource_id.as_str()];
        if let PlannedResourceAction::Task(_) = action {
            let record = backend
                .locked()
                .document()
                .operation()
                .and_then(|operation| operation.task_action(action_id))
                .cloned()
                .ok_or(MixedApplyError::State(TaskDocumentError::Invalid(
                    "scheduled task record is absent",
                )))?;
            let prepared =
                prepared_tasks
                    .remove(&record.resource_id)
                    .ok_or(MixedApplyError::State(TaskDocumentError::Invalid(
                        "scheduled task preflight is absent",
                    )))?;
            // Keep per-action diagnostics in memory until the coordinator records the outcome.
            observations.replace(Some(Vec::new()));
            let result = crate::application::task::execute_recorded_action(
                &state_path,
                &record,
                prepared,
                &mut backend,
            )
            .map_err(|error| MixedApplyError::Execution(error.to_string()))?;
            if result != TaskActionResult::Succeeded {
                backend
                    .abort_after(&record)
                    .map_err(MixedApplyError::State)?;
                if result == TaskActionResult::FailedBeforeLaunch {
                    backend.finish().map_err(MixedApplyError::State)?;
                }
            }
            for (source, observation) in observations.take().expect("action observation buffer") {
                (reporter.borrow_mut())(&record.resource_id, source, observation);
            }
            if let Some(output) = backend.last_process_output.take() {
                report_process(&record.resource_id, &output);
            }
            match result {
                TaskActionResult::Succeeded => {}
                TaskActionResult::FailedBeforeLaunch => {
                    return Ok(MixedApplyOutcome::Failed(committed));
                }
                TaskActionResult::Uncertain => return Ok(MixedApplyOutcome::Uncertain(committed)),
            }
        } else if let PlannedResourceAction::DirectoryCopy(_) = action {
            let claims =
                claims
                    .as_ref()
                    .ok_or(MixedApplyError::State(TaskDocumentError::Invalid(
                        "scheduled Directory Copy action lacks its mutation safety context",
                    )))?;
            if let Err(error) = super::directory_copy::execute_tree(
                backend.locked_mut(),
                action_id,
                claims,
                candidate_sources.and_then(|sources| sources.get(action.resource_id())),
            ) {
                if let super::directory_copy::TreeActionError::State(error) = error {
                    return Err(MixedApplyError::State(error));
                }
                let issue = error.to_string();
                let recorded = backend
                    .locked()
                    .document()
                    .operation()
                    .expect("mixed operation was begun")
                    .directory_copy_action(action_id)
                    .map_err(MixedApplyError::State)?
                    .expect("scheduled Directory Copy action was recorded");
                match recorded.status() {
                    ActionStatus::Failed | ActionStatus::Uncertain => {
                        if let Some(report) = filesystem_reporter.as_deref_mut() {
                            report(&issue);
                        }
                        if recorded.status() == ActionStatus::Failed {
                            backend.finish().map_err(MixedApplyError::State)?;
                            return Ok(MixedApplyOutcome::Failed(committed));
                        }
                        return Ok(MixedApplyOutcome::Uncertain(committed));
                    }
                    _ => return Err(MixedApplyError::Execution(issue)),
                }
            }
        } else {
            backend
                .locked_mut()
                .transition(|document| document.mark_file_running(action_id))
                .map_err(MixedApplyError::State)?;
            let recorded = backend
                .locked()
                .document()
                .operation()
                .ok_or(MixedApplyError::State(TaskDocumentError::Invalid(
                    "mixed operation is absent",
                )))?
                .file_action(action_id)
                .map_err(MixedApplyError::State)?
                .ok_or(MixedApplyError::State(TaskDocumentError::Invalid(
                    "scheduled file record is absent",
                )))?;
            let mut progress = |progress| {
                use crate::executor::file_copy::CopyExecutionProgress;
                backend
                    .locked_mut()
                    .transition(|document| match progress {
                        CopyExecutionProgress::TemporaryStaged => {
                            document.mark_file_temporary_staged(action_id)
                        }
                        CopyExecutionProgress::PublicationAttempted => {
                            document.mark_file_publication_attempted(action_id)
                        }
                    })
                    .map_err(std::io::Error::other)
            };
            let execution = if let Some(claims) = &claims {
                crate::application::dispatch::execute_guarded(
                    &link_executor,
                    &copy_executor,
                    &directory_executor,
                    action,
                    &recorded,
                    resolved,
                    &mut progress,
                    crate::executor::MutationGuard::for_action(claims, &recorded),
                )
            } else {
                crate::application::dispatch::execute(
                    &link_executor,
                    &copy_executor,
                    &directory_executor,
                    action,
                    &recorded,
                    resolved,
                    &mut progress,
                )
            };
            let classification = execution
                .as_ref()
                .map(|_| ExecutionClassification::Succeeded)
                .unwrap_or_else(|error| {
                    classify_resource_execution_error(home_directory, &recorded, error)
                });
            match classification {
                ExecutionClassification::Succeeded => backend
                    .locked_mut()
                    .transition(|document| document.commit_file_success(action_id))
                    .map_err(MixedApplyError::State)?,
                ExecutionClassification::Failed | ExecutionClassification::Uncertain => {
                    let status = if classification == ExecutionClassification::Failed {
                        crate::state::operation::ActionStatus::Failed
                    } else {
                        crate::state::operation::ActionStatus::Uncertain
                    };
                    backend
                        .locked_mut()
                        .transition(|document| {
                            document.mark_file_without_known(action_id, status)?;
                            document
                                .operation_mut()
                                .ok_or(TaskDocumentError::Invalid("mixed operation is absent"))?
                                .skip_pending_after_action(action_id)
                        })
                        .map_err(MixedApplyError::State)?;
                    if let (Err(error), Some(report)) =
                        (execution, filesystem_reporter.as_deref_mut())
                    {
                        let temporary = recorded
                            .temporary_path()
                            .map(|path| format!(", temporary {}", path.as_path().display()))
                            .unwrap_or_default();
                        report(&format!(
                            "File effect {} at {}{temporary}: {error}",
                            recorded.resource_id(),
                            recorded.target_path().as_path().display(),
                        ));
                    }
                    if classification == ExecutionClassification::Failed {
                        backend.finish().map_err(MixedApplyError::State)?;
                        return Ok(MixedApplyOutcome::Failed(committed));
                    }
                    return Ok(MixedApplyOutcome::Uncertain(committed));
                }
            }
        }
        committed.push(node.resource_id.as_str().to_owned());
    }
    if !graph.schedule.is_empty() {
        backend.finish().map_err(MixedApplyError::State)?;
    }
    Ok(MixedApplyOutcome::Applied(committed))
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
    last_process_output: Option<crate::executor::task::TaskRunOutcome>,
    #[cfg(test)]
    process_outcome_for_test: Option<crate::executor::task::TaskRunOutcome>,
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
        let locked = TaskLockedDocument::open(state_directory.clone())?;
        Ok(Self::from_lock(
            state_directory,
            locked,
            operation_id,
            desired_hash,
            graph,
            observe,
        ))
    }

    pub(super) fn from_lock(
        state_directory: ResolvedPath,
        locked: TaskLockedDocument,
        operation_id: String,
        desired_hash: String,
        graph: PlannedActionGraph,
        observe: O,
    ) -> Self {
        Self {
            state_directory: state_directory.as_path().to_path_buf(),
            locked,
            operation_id,
            desired_hash,
            graph,
            observe,
            approvals: TaskApprovalPolicy::Checked(ApprovalSet::new(&[])),
            source_proofs: BTreeMap::new(),
            last_process_output: None,
            #[cfg(test)]
            process_outcome_for_test: None,
        }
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

    pub(super) fn take_process_output(&mut self) -> Option<crate::executor::task::TaskRunOutcome> {
        self.last_process_output.take()
    }

    pub(crate) fn locked(&self) -> &TaskLockedDocument {
        &self.locked
    }

    pub(crate) fn locked_mut(&mut self) -> &mut TaskLockedDocument {
        &mut self.locked
    }

    /// Publishes one complete file/task graph using the same lock that owns task progress.
    pub(crate) fn begin_mixed(
        &mut self,
        files: BTreeMap<String, RecordedAction>,
        tasks: BTreeMap<String, TaskActionRecord>,
    ) -> Result<(), TaskDocumentError> {
        let operation = TaskOperationDocument::new_mixed(
            self.operation_id.clone(),
            self.desired_hash.clone(),
            files,
            tasks,
            self.graph.clone(),
        )?;
        self.locked
            .transition(|document| document.set_operation(operation))
    }

    /// Checks the task subset of one mixed graph before any operation is recorded.
    pub(crate) fn preflight_mixed_tasks(
        &mut self,
        actions: &[TaskActionRecord],
    ) -> Result<(), TaskDocumentError> {
        self.preflight_mixed_tasks_at(actions, None, &mut |_, _, _| {})
            .map(|_| ())
    }

    fn preflight_mixed_tasks_at(
        &mut self,
        actions: &[TaskActionRecord],
        staging: Option<(&Path, &ApprovalSet)>,
        report_observation: &mut ObservationReporter<'_>,
    ) -> Result<BTreeMap<String, crate::application::task::PreparedAction>, TaskDocumentError> {
        let mut prepared = BTreeMap::new();
        for action in actions {
            let task = crate::application::task::preflight_recorded_action::<TaskDocumentError>(
                self.preflight_artifact_root(action, staging.map(|(directory, _)| directory)),
                action,
            )
            .map_err(|_| TaskDocumentError::Invalid("task runner preflight failed"))?;
            prepared.insert(action.resource_id.clone(), task);
        }
        self.locked.preflight_writable()?;
        if self.locked.document().operation().is_some() {
            return Err(TaskDocumentError::Invalid(
                "active operation blocks a new mixed operation",
            ));
        }
        let ids = actions
            .iter()
            .map(|action| action.resource_id.as_str())
            .collect::<BTreeSet<_>>();
        if ids.len() != actions.len()
            || actions.iter().any(|action| {
                !self
                    .graph
                    .actions
                    .iter()
                    .any(|node| node.resource_id.as_str() == action.resource_id)
            })
        {
            return Err(TaskDocumentError::Invalid(
                "mixed task action set differs from graph",
            ));
        }
        self.preflight_task_inputs(actions, staging, report_observation)?;
        Ok(prepared)
    }

    fn preflight_artifact_root<'a>(
        &'a self,
        action: &TaskActionRecord,
        run_root: Option<&'a Path>,
    ) -> &'a Path {
        if action.kind == TaskActionKindRecord::Run {
            run_root.unwrap_or(&self.state_directory)
        } else {
            &self.state_directory
        }
    }

    fn preflight_task_inputs(
        &mut self,
        actions: &[TaskActionRecord],
        staging: Option<(&Path, &ApprovalSet)>,
        report_observation: &mut ObservationReporter<'_>,
    ) -> Result<(), TaskDocumentError> {
        for action in actions {
            if action.old_effect.is_some()
                && !self
                    .approvals
                    .allows(action, TaskObservationSourceRecord::Old)
            {
                return Err(TaskDocumentError::Invalid("old task observe is unapproved"));
            }
            if action.final_effect.is_some()
                && !self
                    .approvals
                    .allows(action, TaskObservationSourceRecord::Desired)
            {
                return Err(TaskDocumentError::Invalid(
                    "desired task observe is unapproved",
                ));
            }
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
            let artifact = verify_task_artifact(
                self.preflight_artifact_root(action, staging.map(|(directory, _)| directory)),
                &id,
                &action.artifact,
            )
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
            let observed = if let Some((directory, approvals)) =
                staging.filter(|_| action.kind == TaskActionKindRecord::Run)
            {
                crate::application::task::observe_recorded_task_with(
                    directory,
                    action,
                    source,
                    approvals,
                    report_observation,
                )
            } else {
                (self.observe)(action, source, artifact.root())
            };
            if observed != Ok(result) {
                return Err(TaskDocumentError::Invalid(
                    "task preflight observation is unavailable or changed",
                ));
            }
        }
        Ok(())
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
            change(recorded, &manifest)?;
            if recorded.kind == TaskActionKindRecord::Update
                && matches!(
                    recorded.status,
                    TaskActionStatusRecord::Failed | TaskActionStatusRecord::Uncertain
                )
            {
                operation.skip_pending_after_action(&id)?;
            }
            Ok(())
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
                let role = match proof.role {
                    TaskSourceRole::Observe => TaskArtifactRoleRecord::Observe,
                    TaskSourceRole::Apply => TaskArtifactRoleRecord::Apply,
                    TaskSourceRole::Remove => TaskArtifactRoleRecord::Remove,
                    TaskSourceRole::Update => {
                        return Err(TaskDocumentError::Invalid(
                            "ordinary task run contains an update source proof",
                        ));
                    }
                };
                Ok((role, proof.file.path.as_str(), proof.file.hash.as_str()))
            })
            .collect::<Result<BTreeSet<_>, _>>()?;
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

    #[cfg(test)]
    fn run_process(
        &mut self,
        task: crate::executor::task::RecheckedTask,
    ) -> crate::executor::task::TaskRunOutcome {
        self.process_outcome_for_test
            .take()
            .unwrap_or_else(|| task.launch())
    }

    fn process_output(&mut self, outcome: &crate::executor::task::TaskRunOutcome) {
        self.last_process_output = Some(outcome.clone());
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
        if action.kind == TaskActionKindRecord::Update {
            return Ok(());
        }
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

    #[cfg(unix)]
    #[test]
    fn mixed_file_then_task_uses_one_durable_schedule() {
        for (apply_command, succeeds, stale_known) in [
            ("touch marker", true, false),
            ("exit 7", false, false),
            ("touch marker", true, true),
        ] {
            let fixture = Fixture::new();
            let root = fixture.path();
            for directory in ["home", "portable/profiles", "store"] {
                std::fs::create_dir_all(root.join(directory)).unwrap();
            }
            std::fs::write(root.join("store/source"), b"source\n").unwrap();
            std::fs::write(
            root.join("portable/config.yaml"),
            "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [profiles]\nstores:\n  files:\n    type: local\n    properties:\n      path: ../store\n",
        )
        .unwrap();
            let profile = format!(
                "schema_version: 10\nid: base\nresources:\n  item:\n    type: file\n    properties: {{ kind: file, operation: link, source: {{ store: files, path: source }}, target: ~/.item }}\n  job:\n    type: task\n    depends_on: [item]\n    properties:\n      observe:\n        run: {{ process: {{ executable: /bin/sh, arguments: ['-c', 'test -f marker'] }} }}\n        working_directory: {}\n      apply:\n        run: {{ process: {{ executable: /bin/sh, arguments: ['-c', '{}'] }} }}\n        working_directory: {}\n      persistent: true\n",
                root.display(),
                apply_command,
                root.display()
            );
            std::fs::write(root.join("portable/profiles/base.yaml"), profile).unwrap();
            let context = crate::resolver::ResolverContext::new(
                root.join("home"),
                root.join("runtime/loadout.yaml"),
                root.join("portable/config.yaml"),
                root.join("state"),
            )
            .unwrap();
            let environment = crate::declaration::environment_config::EnvironmentConfig::parse(
                &std::fs::read_to_string(root.join("portable/config.yaml")).unwrap(),
            )
            .unwrap();
            let resolved =
                crate::resolver::resolve_with_tasks(&context, &environment, None).unwrap();
            let task = resolved
                .desired()
                .variants()
                .iter()
                .find_map(|resource| match resource {
                    crate::domain::desired::ResolvedResource::Task(task) => Some(task),
                    _ => None,
                })
                .unwrap();
            let approval = crate::declaration::runtime_config::TaskObserveApproval::new(
                context
                    .environment_config_path()
                    .as_path()
                    .to_str()
                    .unwrap()
                    .into(),
                task.resource_id().as_str().into(),
                task_observe_hash(task).as_str().into(),
            )
            .unwrap();
            let approvals = ApprovalSet::new(&[approval]);
            let request = crate::application::queries::DeclarationRequest {
                context: context.clone(),
                root: None,
            };
            let plan = crate::application::queries::plan_task_request(
                &request,
                &approvals,
                &mut |_, _, _| {},
            )
            .unwrap()
            .plan;
            assert!(plan.is_executable());
            assert_eq!(plan.graph().unwrap().schedule.len(), 2);
            if stale_known {
                let mut locked =
                    TaskLockedDocument::open(context.state_directory().clone()).unwrap();
                let file_id = plan.graph().unwrap().schedule[0].clone();
                let files = locked
                    .build_file_records(&[(file_id.clone(), plan.resource_actions()[0].clone())])
                    .unwrap();
                let mut graph = plan.graph().unwrap().clone();
                graph.actions.truncate(1);
                graph.direct_edges.clear();
                graph.barriers.clear();
                graph.schedule.truncate(1);
                let operation = TaskOperationDocument::new_mixed(
                    "intervening-file-operation".into(),
                    format!("sha256:{}", "0".repeat(64)),
                    files,
                    BTreeMap::new(),
                    graph,
                )
                .unwrap();
                locked
                    .transition(|document| document.set_operation(operation))
                    .unwrap();
                locked
                    .transition(|document| document.mark_file_running(&file_id))
                    .unwrap();
                std::os::unix::fs::symlink(root.join("store/source"), root.join("home/.item"))
                    .unwrap();
                locked
                    .transition(|document| document.commit_file_success(&file_id))
                    .unwrap();
                locked
                    .transition(|document| document.close_operation())
                    .unwrap();
                drop(locked);
                assert!(
                    execute_mixed_plan(&context, &resolved, &plan, approvals, || true, |_, _| {},)
                        .is_err()
                );
                let state = TaskStateDocument::load(context.state_directory()).unwrap();
                assert!(state.operation().is_none());
                assert_eq!(state.file_known().unwrap().resources().count(), 1);
                assert!(!root.join("marker").exists());
                continue;
            }
            let outcome =
                execute_mixed_plan(&context, &resolved, &plan, approvals, || true, |_, _| {})
                    .unwrap();
            assert_eq!(
                outcome,
                if succeeds {
                    MixedApplyOutcome::Applied(vec!["base/item".into(), "base/job".into()])
                } else {
                    MixedApplyOutcome::Uncertain(vec!["base/item".into()])
                }
            );
            assert!(root.join("home/.item").is_symlink());
            assert_eq!(root.join("marker").exists(), succeeds);
            let state = TaskStateDocument::load(context.state_directory()).unwrap();
            assert_eq!(state.operation().is_none(), succeeds);
            assert_eq!(state.file_known().unwrap().resources().count(), 1);
            if succeeds {
                assert_eq!(
                    state
                        .file_known()
                        .unwrap()
                        .topology()
                        .current_direct()
                        .len(),
                    1
                );
            }
            assert_eq!(state.task_known("base/job").is_some(), succeeds);
        }
    }
    use crate::application::task::TaskCoordinatorError;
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
    use crate::state::task_document::TaskStateDocument;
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
                executable: "/usr/bin/true".into(),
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
            update_artifact: None,
            update_prerequisites: None,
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
                executable: "/usr/bin/true".into(),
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
    fn first_run_manual_forget_closes_without_external_command_or_known() {
        use crate::state::task_document::{
            ResolutionChoice, ResolutionObservation, TaskStateDocument,
        };
        let root = Fixture::new();
        let (mut action, graph, marker) = fixture(root.path());
        action.mark_running().unwrap();
        let state = ResolvedPath::new(root.path().join("state")).unwrap();
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        locked
            .transition(|document| {
                document.set_operation(TaskOperationDocument::new(
                    "operation-1".into(),
                    format!("sha256:{}", "0".repeat(64)),
                    BTreeMap::from([("base/job".into(), action)]),
                    graph,
                ))
            })
            .unwrap();
        drop(locked);
        let preview =
            TaskStateDocument::read_for_resolution(&state, "operation-1", "base/job").unwrap();
        let expected = preview.snapshot_bytes().unwrap();
        let audit = preview
            .preview_resolution(
                "operation-1",
                "base/job",
                ResolutionChoice::ForgetKnown,
                ResolutionObservation::Unobserved,
            )
            .unwrap();
        assert_eq!(audit["known_delta"]["before"], serde_json::Value::Null);
        assert_eq!(audit["known_delta"]["after"], serde_json::Value::Null);
        let mut locked =
            TaskLockedDocument::open_for_resolution(state.clone(), "operation-1", "base/job")
                .unwrap();
        locked
            .resolve(
                "operation-1",
                "base/job",
                ResolutionChoice::ForgetKnown,
                ResolutionObservation::Unobserved,
                &expected,
                (
                    preview
                        .artifact_state_for_resolution(&state, "base/job", true)
                        .unwrap(),
                    preview
                        .artifact_state_for_resolution(&state, "base/job", false)
                        .unwrap(),
                ),
            )
            .unwrap();
        assert!(locked.document().operation().is_none());
        assert!(locked.document().task_known("base/job").is_none());
        assert!(!marker.exists());
        let state_bytes = std::fs::read(state.as_path().join("state.json")).unwrap();
        assert!(serde_json::from_slice::<serde_json::Value>(&state_bytes).unwrap()["manual_resolutions"].as_array().is_some_and(|items| items.len() == 1));
    }

    #[test]
    fn manual_resolution_publication_failure_keeps_operation_and_audit_unchanged() {
        use crate::state::task_document::{
            ResolutionChoice, ResolutionObservation, TaskStateDocument,
        };
        let root = Fixture::new();
        let (mut action, graph, marker) = fixture(root.path());
        action.mark_running().unwrap();
        let state = ResolvedPath::new(root.path().join("state")).unwrap();
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        locked
            .transition(|document| {
                document.set_operation(TaskOperationDocument::new(
                    "operation-fault".into(),
                    format!("sha256:{}", "0".repeat(64)),
                    BTreeMap::from([("base/job".into(), action)]),
                    graph,
                ))
            })
            .unwrap();
        drop(locked);
        let preview =
            TaskStateDocument::read_for_resolution(&state, "operation-fault", "base/job").unwrap();
        let snapshot = preview.snapshot_bytes().unwrap();
        let states = (
            preview
                .artifact_state_for_resolution(&state, "base/job", true)
                .unwrap(),
            preview
                .artifact_state_for_resolution(&state, "base/job", false)
                .unwrap(),
        );
        let mut locked =
            TaskLockedDocument::open_for_resolution(state.clone(), "operation-fault", "base/job")
                .unwrap();
        let _fault = fail_migration_publication_at_for_test(MigrationPublicationFault::Replace);
        assert!(
            locked
                .resolve(
                    "operation-fault",
                    "base/job",
                    ResolutionChoice::ForgetKnown,
                    ResolutionObservation::Unobserved,
                    &snapshot,
                    states
                )
                .is_err()
        );
        assert_eq!(
            std::fs::read(state.as_path().join("state.json")).unwrap(),
            snapshot
        );
        assert!(locked.document().operation().is_some());
        assert!(
            serde_json::from_slice::<serde_json::Value>(&snapshot).unwrap()["manual_resolutions"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(!marker.exists());
    }

    #[test]
    fn missing_artifact_reader_rejects_malformed_capture_and_applied_choice() {
        use crate::state::task_document::{
            ResolutionChoice, ResolutionObservation, ResolutionUnavailableReason, TaskStateDocument,
        };
        let root = Fixture::new();
        let (mut action, graph, marker) = fixture(root.path());
        let artifact = action.artifact.path.clone();
        action.mark_running().unwrap();
        let state = ResolvedPath::new(root.path().join("state")).unwrap();
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        locked
            .transition(|document| {
                document.set_operation(TaskOperationDocument::new(
                    "operation-missing".into(),
                    format!("sha256:{}", "0".repeat(64)),
                    BTreeMap::from([("base/job".into(), action)]),
                    graph,
                ))
            })
            .unwrap();
        drop(locked);
        std::fs::remove_dir_all(state.as_path().join(artifact)).unwrap();
        let preview =
            TaskStateDocument::read_for_resolution(&state, "operation-missing", "base/job")
                .unwrap();
        assert_eq!(
            preview.observation_unavailable_reason(&state, "base/job"),
            Some(ResolutionUnavailableReason::MissingArtifact)
        );
        let expected = preview.snapshot_bytes().unwrap();
        let states = (
            preview
                .artifact_state_for_resolution(&state, "base/job", true)
                .unwrap(),
            preview
                .artifact_state_for_resolution(&state, "base/job", false)
                .unwrap(),
        );
        let mut locked =
            TaskLockedDocument::open_for_resolution(state.clone(), "operation-missing", "base/job")
                .unwrap();
        assert!(
            locked
                .resolve(
                    "operation-missing",
                    "base/job",
                    ResolutionChoice::Applied,
                    ResolutionObservation::Unavailable {
                        reason: ResolutionUnavailableReason::MissingArtifact
                    },
                    &expected,
                    states
                )
                .is_err()
        );
        assert_eq!(
            std::fs::read(state.as_path().join("state.json")).unwrap(),
            expected
        );
        assert!(!marker.exists());
        drop(locked);
        let path = state.as_path().join("state.json");
        let mut wire: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        wire["active_operation"]["actions"]["base/job"]["capture"] = serde_json::json!({
            "token": {"source":"stdout_json", "pointer":"/token", "type":"string", "secret":true, "max_bytes":64}
        });
        std::fs::write(&path, serde_json::to_vec(&wire).unwrap()).unwrap();
        assert!(
            TaskStateDocument::read_for_resolution(&state, "operation-missing", "base/job")
                .is_err()
        );
    }

    #[test]
    fn manual_removed_releases_old_known_without_running_remove_command() {
        use crate::state::task_document::{
            ResolutionChoice, ResolutionObservation, TaskStateDocument,
        };
        let root = Fixture::new();
        let id = FullyQualifiedResourceId::parse("base/job").unwrap();
        let marker = root.path().join("remove-command-ran");
        let observe = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "/usr/bin/true".into(),
                arguments: vec![],
            }),
            working_directory: root.path().to_str().unwrap().into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let apply = observe.clone();
        let remove = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "/bin/sh".into(),
                arguments: vec![
                    TaskArgument::Literal("-c".into()),
                    TaskArgument::Literal(format!("touch '{}'", marker.display())),
                ],
            }),
            working_directory: root.path().to_str().unwrap().into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: None,
        };
        let desired = ResolvedTask::new(
            id.clone(),
            None,
            observe.clone(),
            TaskApply {
                execution: apply,
                capture: None,
            },
            TaskRemoval::Remove {
                execution: Box::new(remove.clone()),
            },
        );
        let state = ResolvedPath::new(root.path().join("state")).unwrap();
        std::fs::create_dir_all(state.as_path()).unwrap();
        let environment = root.path().join("config.yaml").to_str().unwrap().to_owned();
        let run_plan = PlannedTaskAction::Run {
            desired: desired.clone(),
            previous: None,
            precondition: crate::domain::task::TaskActual::Unsatisfied,
        };
        let mut run =
            build_task_action(&run_plan, None, &environment, state.as_path(), &[]).unwrap();
        run.mark_running().unwrap();
        let (_, graph, _) = fixture(root.path());
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        locked
            .transition(|document| {
                document.set_operation(TaskOperationDocument::new(
                    "operation-manual-run".into(),
                    format!("sha256:{}", "0".repeat(64)),
                    BTreeMap::from([("base/job".into(), run)]),
                    graph.clone(),
                ))
            })
            .unwrap();
        drop(locked);
        let preview =
            TaskStateDocument::read_for_resolution(&state, "operation-manual-run", "base/job")
                .unwrap();
        let mut locked = TaskLockedDocument::open_for_resolution(
            state.clone(),
            "operation-manual-run",
            "base/job",
        )
        .unwrap();
        locked
            .resolve(
                "operation-manual-run",
                "base/job",
                ResolutionChoice::Applied,
                ResolutionObservation::Satisfied,
                &preview.snapshot_bytes().unwrap(),
                (
                    preview
                        .artifact_state_for_resolution(&state, "base/job", true)
                        .unwrap(),
                    preview
                        .artifact_state_for_resolution(&state, "base/job", false)
                        .unwrap(),
                ),
            )
            .unwrap();
        let old = locked.document().task_known("base/job").unwrap().clone();
        drop(locked);
        let previous = KnownTask {
            resource_id: id,
            definition_hash: DefinitionHash::parse(&old.definition_hash).unwrap(),
            effect_key: None,
            observe,
            removal: TaskRemoval::Remove {
                execution: Box::new(remove),
            },
        };
        let remove_plan = PlannedTaskAction::Remove {
            previous,
            precondition: crate::domain::task::TaskActual::Satisfied,
        };
        let mut removal =
            build_task_action(&remove_plan, Some(&old), &environment, state.as_path(), &[])
                .unwrap();
        removal.mark_running().unwrap();
        let mut stale_graph = graph;
        stale_graph.actions[0].role = ActionRole::StaleRemove;
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        locked
            .transition(|document| {
                document.set_operation(TaskOperationDocument::new(
                    "operation-manual-remove".into(),
                    format!("sha256:{}", "0".repeat(64)),
                    BTreeMap::from([("base/job".into(), removal)]),
                    stale_graph,
                ))
            })
            .unwrap();
        drop(locked);
        let preview =
            TaskStateDocument::read_for_resolution(&state, "operation-manual-remove", "base/job")
                .unwrap();
        let mut locked = TaskLockedDocument::open_for_resolution(
            state.clone(),
            "operation-manual-remove",
            "base/job",
        )
        .unwrap();
        locked
            .resolve(
                "operation-manual-remove",
                "base/job",
                ResolutionChoice::Removed,
                ResolutionObservation::Unsatisfied,
                &preview.snapshot_bytes().unwrap(),
                (
                    preview
                        .artifact_state_for_resolution(&state, "base/job", true)
                        .unwrap(),
                    preview
                        .artifact_state_for_resolution(&state, "base/job", false)
                        .unwrap(),
                ),
            )
            .unwrap();
        assert!(locked.document().task_known("base/job").is_none());
        assert!(locked.document().operation().is_none());
        assert!(!marker.exists());
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(state.as_path().join("state.json")).unwrap())
                .unwrap();
        assert_eq!(value["manual_resolutions"].as_array().unwrap().len(), 2);
        assert_eq!(value["manual_resolutions"][1]["choice"], "removed");
    }

    #[test]
    fn manual_applied_records_known_and_rejects_a_tampered_audit() {
        use crate::state::task_document::{
            ResolutionChoice, ResolutionObservation, TaskStateDocument,
        };
        let root = Fixture::new();
        let (mut action, graph, marker) = fixture(root.path());
        action.mark_running().unwrap();
        let state = ResolvedPath::new(root.path().join("state")).unwrap();
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        locked
            .transition(|document| {
                document.set_operation(TaskOperationDocument::new(
                    "operation-applied".into(),
                    format!("sha256:{}", "0".repeat(64)),
                    BTreeMap::from([("base/job".into(), action)]),
                    graph,
                ))
            })
            .unwrap();
        drop(locked);
        let preview =
            TaskStateDocument::read_for_resolution(&state, "operation-applied", "base/job")
                .unwrap();
        let expected = preview.snapshot_bytes().unwrap();
        let shown = preview
            .preview_resolution(
                "operation-applied",
                "base/job",
                ResolutionChoice::Applied,
                ResolutionObservation::Satisfied,
            )
            .unwrap();
        let mut locked =
            TaskLockedDocument::open_for_resolution(state.clone(), "operation-applied", "base/job")
                .unwrap();
        locked
            .resolve(
                "operation-applied",
                "base/job",
                ResolutionChoice::Applied,
                ResolutionObservation::Satisfied,
                &expected,
                (
                    preview
                        .artifact_state_for_resolution(&state, "base/job", true)
                        .unwrap(),
                    preview
                        .artifact_state_for_resolution(&state, "base/job", false)
                        .unwrap(),
                ),
            )
            .unwrap();
        let member = locked.document().task_known("base/job").unwrap();
        assert_eq!(
            member.effect.origin,
            crate::state::task_record::TaskKnownOrigin::ManualResolution
        );
        assert_eq!(
            shown["known_delta"]["after"]["effect"]["resolution_id"],
            member.effect.resolution_id.as_deref().unwrap()
        );
        assert!(!marker.exists());
        drop(locked);
        let path = state.as_path().join("state.json");
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        value["manual_resolutions"][0]["known_delta"]["after"]["effect"]["resolution_id"] =
            serde_json::json!("wrong");
        assert!(
            TaskStateDocument::decode(&serde_json::to_vec(&value).unwrap(), state.as_path())
                .is_err()
        );
    }

    #[test]
    fn manual_forget_skips_transitive_dependents_and_independent_actions() {
        use crate::state::task_document::{
            ResolutionChoice, ResolutionObservation, TaskStateDocument,
        };
        let root = Fixture::new();
        let ids = ["base/a", "base/b", "base/c", "base/d", "base/e", "base/f"];
        let mut actions = BTreeMap::new();
        let mut nodes = Vec::new();
        for id in ids {
            let (mut action, graph, _) =
                fixture_with_id(root.path(), id, id.split('/').next_back().unwrap());
            if id == "base/a" || id == "base/d" {
                action.mark_running().unwrap();
            }
            actions.insert(id.to_owned(), action);
            nodes.push(graph.actions[0].clone());
        }
        let graph = PlannedActionGraph {
            actions: nodes,
            direct_edges: vec![
                GraphDirectEdge {
                    from: "base/a".into(),
                    to: "base/b".into(),
                    origin: "depends_on",
                },
                GraphDirectEdge {
                    from: "base/b".into(),
                    to: "base/c".into(),
                    origin: "depends_on",
                },
            ],
            barriers: vec![
                crate::domain::plan::GraphBarrier {
                    id: "stage/base/one".into(),
                    after: vec![],
                    input: vec!["base/a".into()],
                    output: vec![],
                    provenance: vec!["base/a".into()],
                },
                crate::domain::plan::GraphBarrier {
                    id: "stage/base/two".into(),
                    after: vec!["stage/base/one".into()],
                    input: vec![],
                    output: vec!["base/f".into()],
                    provenance: vec!["base/f".into()],
                },
            ],
            schedule: ids.iter().map(|id| (*id).to_owned()).collect(),
            stale_topology_snapshot: StaleTopologySnapshot::default(),
        };
        let state = ResolvedPath::new(root.path().join("state")).unwrap();
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        locked
            .transition(|document| {
                document.set_operation(TaskOperationDocument::new(
                    "operation-graph".into(),
                    format!("sha256:{}", "0".repeat(64)),
                    actions,
                    graph,
                ))
            })
            .unwrap();
        drop(locked);
        let preview =
            TaskStateDocument::read_for_resolution(&state, "operation-graph", "base/a").unwrap();
        let mut locked =
            TaskLockedDocument::open_for_resolution(state.clone(), "operation-graph", "base/a")
                .unwrap();
        locked
            .resolve(
                "operation-graph",
                "base/a",
                ResolutionChoice::ForgetKnown,
                ResolutionObservation::Unobserved,
                &preview.snapshot_bytes().unwrap(),
                (
                    preview
                        .artifact_state_for_resolution(&state, "base/a", true)
                        .unwrap(),
                    preview
                        .artifact_state_for_resolution(&state, "base/a", false)
                        .unwrap(),
                ),
            )
            .unwrap();
        let operation = locked.document().operation().unwrap();
        assert_eq!(
            operation.task_action("base/a").unwrap().status,
            TaskActionStatusRecord::Resolved
        );
        assert_eq!(
            operation.task_action("base/d").unwrap().status,
            TaskActionStatusRecord::Running
        );
        for id in ["base/b", "base/c", "base/e", "base/f"] {
            assert_eq!(
                operation.task_action(id).unwrap().status,
                TaskActionStatusRecord::Skipped
            );
        }
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(state.as_path().join("state.json")).unwrap())
                .unwrap();
        assert_eq!(
            value["active_operation"]["skip_reasons"]["base/b"]["kind"],
            "dependency"
        );
        assert_eq!(
            value["active_operation"]["skip_reasons"]["base/c"]["kind"],
            "dependency"
        );
        assert_eq!(
            value["active_operation"]["skip_reasons"]["base/e"]["kind"],
            "global_abort"
        );
        assert_eq!(
            value["active_operation"]["skip_reasons"]["base/f"]["kind"],
            "dependency"
        );
        assert_eq!(value["manual_resolutions"].as_array().unwrap().len(), 1);
        assert!(!root.path().join("a").exists());
        assert!(!root.path().join("b").exists());
        assert!(!root.path().join("c").exists());
        assert!(!root.path().join("d").exists());
        assert!(!root.path().join("e").exists());
        assert!(!root.path().join("f").exists());
        drop(locked);
        let preview =
            TaskStateDocument::read_for_resolution(&state, "operation-graph", "base/d").unwrap();
        let artifacts = (
            preview
                .artifact_state_for_resolution(&state, "base/d", true)
                .unwrap(),
            preview
                .artifact_state_for_resolution(&state, "base/d", false)
                .unwrap(),
        );
        let mut locked =
            TaskLockedDocument::open_for_resolution(state.clone(), "operation-graph", "base/d")
                .unwrap();
        locked
            .resolve(
                "operation-graph",
                "base/d",
                ResolutionChoice::ForgetKnown,
                ResolutionObservation::Unobserved,
                &preview.snapshot_bytes().unwrap(),
                artifacts,
            )
            .unwrap();
        assert!(locked.document().operation().is_none());
        let raw = std::fs::read(state.as_path().join("state.json")).unwrap();
        let closed: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(closed["manual_resolutions"].as_array().unwrap().len(), 2);
        let mut altered = closed;
        altered["manual_resolutions"][1]["resolution_context"]["operation_before"]["skip_reasons"]
            ["base/f"] =
            serde_json::json!({"kind":"global_abort", "initiating_action_id":"base/a"});
        assert!(
            TaskStateDocument::decode(&serde_json::to_vec(&altered).unwrap(), state.as_path())
                .is_err()
        );
    }

    #[test]
    fn manual_forgets_shrink_shared_barrier_in_resolution_order() {
        use crate::state::task_document::{ResolutionChoice, ResolutionObservation};
        let root = Fixture::new();
        let state = ResolvedPath::new(root.path().join("state")).unwrap();
        let mut records = BTreeMap::new();
        let mut known = BTreeMap::new();
        let mut nodes = Vec::new();
        for (id, marker) in [("base/a", "a"), ("base/b", "b"), ("base/c", "c")] {
            let (mut action, graph, _) = fixture_with_id(root.path(), id, marker);
            action.mark_running().unwrap();
            action.mark_launch_attempted().unwrap();
            let mut previous = action.clone();
            previous.status = TaskActionStatusRecord::Succeeded;
            previous.verified_outcome = Some(TaskVerifiedOutcome {
                exit_code: 0,
                post_observation: TaskPostObservation::Satisfied,
                managed_data: BTreeMap::new(),
            });
            let member = previous.expected_success_known().unwrap().unwrap();
            action.old_definition_hash = Some(member.definition_hash.clone());
            action.old_effect = Some(member.effect.clone());
            action.mark_uncertain().unwrap();
            records.insert(id.to_owned(), action);
            known.insert(id, member);
            let mut node = graph.actions[0].clone();
            node.role = ActionRole::CurrentChange;
            nodes.push(node);
        }
        let graph = PlannedActionGraph {
            schedule: nodes.iter().map(|node| node.id.clone()).collect(),
            actions: nodes,
            direct_edges: vec![],
            barriers: vec![],
            stale_topology_snapshot: StaleTopologySnapshot::default(),
        };
        let operation = TaskOperationDocument::new(
            "shared-barrier".into(),
            format!("sha256:{}", "0".repeat(64)),
            records,
            graph,
        );
        let wire = serde_json::json!({
            "schema_version": 10, "resources": known, "active_operation": operation,
            "manual_resolutions": [],
            "applied_lifecycle_topology": {
                "current": [{"id": "stage/base/group", "members": ["base/a", "base/b", "base/c"], "origin": "stage", "after": []}],
                "historical": []
            }
        });
        std::fs::write(
            state.as_path().join("state.json"),
            serde_json::to_vec(&wire).unwrap(),
        )
        .unwrap();
        for id in ["base/b", "base/a", "base/c"] {
            let mut locked =
                TaskLockedDocument::open_for_resolution(state.clone(), "shared-barrier", id)
                    .unwrap();
            let document = locked.document();
            let snapshot = document.snapshot_bytes().unwrap();
            let artifacts = (
                document
                    .artifact_state_for_resolution(&state, id, true)
                    .unwrap(),
                document
                    .artifact_state_for_resolution(&state, id, false)
                    .unwrap(),
            );
            locked
                .resolve(
                    "shared-barrier",
                    id,
                    ResolutionChoice::ForgetKnown,
                    ResolutionObservation::Unobserved,
                    &snapshot,
                    artifacts,
                )
                .unwrap();
        }
        let closed = TaskStateDocument::load(&state).unwrap();
        assert!(closed.operation().is_none());
        assert!(closed.topology().unwrap().current_barriers().is_empty());
    }

    #[test]
    fn mixed_ownership_success_commits_identity_topology_and_status_together() {
        use crate::domain::{
            file_link::ResolvedFileLink,
            hashes::definition_hash,
            known::{AppliedBarrier, KnownFileLink, TopologyBarrierReplacement},
            plan::{GraphBarrier, PlannedAction},
        };
        use std::os::unix::fs::MetadataExt;

        let root = Fixture::new();
        let source = root.path().join("source");
        std::fs::write(&source, "fixture").unwrap();
        let resolved = |id: &str, name: &str| {
            ResolvedFileLink::new(
                FullyQualifiedResourceId::parse(id).unwrap(),
                ResolvedPath::new(&source).unwrap(),
                ResolvedPath::new(root.path().join(name)).unwrap(),
            )
            .unwrap()
        };
        let old_a = resolved("base/old-a", "a");
        let old_b = resolved("base/old-b", "b");
        let stays = resolved("base/stays", "stays");
        let new_a = resolved("base/new-a", "a");
        let new_b = resolved("base/new-b", "b");
        let mut resources = serde_json::Map::new();
        let mut inodes = Vec::new();
        for old in [&old_a, &old_b, &stays] {
            let target = old.target_path().as_path();
            std::os::unix::fs::symlink(&source, target).unwrap();
            inodes.push(std::fs::symlink_metadata(target).unwrap().ino());
            resources.insert(
                old.resource_id().as_str().into(),
                serde_json::json!({
                    "definition_hash": definition_hash(old).unwrap().as_str(),
                    "effect": {
                        "kind": "file_link",
                        "source_path": source,
                        "target_path": target,
                        "link_target": source
                    }
                }),
            );
        }
        let stage = "stage/base/shared";
        let state = ResolvedPath::new(root.path().join("state")).unwrap();
        std::fs::create_dir(state.as_path()).unwrap();
        let state_file = state.as_path().join("state.json");
        std::fs::write(
            &state_file,
            serde_json::to_vec(&serde_json::json!({
                "schema_version": crate::schema_generation::CURRENT_MANAGED_GENERATION,
                "resources": resources,
                "applied_lifecycle_topology": {
                    "current": [{
                        "id": stage,
                        "members": ["base/old-a", "base/old-b", "base/stays"],
                        "origin": "stage",
                        "after": []
                    }],
                    "historical": []
                },
                "active_operation": null,
                "manual_resolutions": []
            }))
            .unwrap(),
        )
        .unwrap();

        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        let topology = locked.document().topology().unwrap();
        let before = topology.current_barriers()[0].clone();
        let record = |old: &ResolvedFileLink, new: &ResolvedFileLink, before: AppliedBarrier| {
            let id = new.resource_id().as_str().to_owned();
            let replacement = TopologyBarrierReplacement::substitute(
                before.clone(),
                old.resource_id(),
                new.resource_id(),
            )
            .unwrap();
            let next = replacement.after.clone();
            let action = RecordedAction::replace_ownership(
                &PlannedAction::replace_ownership(new.clone(), KnownFileLink::from_resolved(old))
                    .unwrap(),
                None,
            )
            .unwrap();
            let node = GraphAction {
                id: id.clone(),
                resource_id: new.resource_id().clone(),
                role: ActionRole::CurrentHandoff,
                topology_authority: TopologyAuthority {
                    current_barriers: vec![before],
                    ..Default::default()
                },
                topology_delta: TopologyDelta {
                    replace_current_barriers: vec![replacement],
                    ..Default::default()
                },
            };
            ((id, action), node, next)
        };
        let (first_file, first, after_first) = record(&old_a, &new_a, before);
        let (second_file, second, after_second) = record(&old_b, &new_b, after_first.clone());
        let ids = vec![first.id.clone(), second.id.clone()];
        let operation = TaskOperationDocument::new_mixed(
            "atomic-handoffs".into(),
            format!("sha256:{}", "0".repeat(64)),
            BTreeMap::from([first_file, second_file]),
            BTreeMap::new(),
            PlannedActionGraph {
                actions: vec![first, second],
                barriers: vec![GraphBarrier {
                    id: stage.into(),
                    after: vec![],
                    input: vec![],
                    output: ids.clone(),
                    provenance: vec![stage.into()],
                }],
                schedule: ids,
                ..Default::default()
            },
        )
        .unwrap();
        locked
            .transition(|doc| doc.set_operation(operation))
            .unwrap();
        locked
            .transition(|doc| doc.mark_file_running("base/new-a"))
            .unwrap();
        locked
            .transition(|doc| doc.commit_file_success("base/new-a"))
            .unwrap();
        locked
            .transition(|doc| doc.mark_file_running("base/new-b"))
            .unwrap();
        let running_bytes = std::fs::read(&state_file).unwrap();

        let tampered_state = ResolvedPath::new(root.path().join("tampered")).unwrap();
        std::fs::create_dir(tampered_state.as_path()).unwrap();
        let mut tampered: serde_json::Value = serde_json::from_slice(&running_bytes).unwrap();
        tampered["active_operation"]["graph"]["actions"][1]["topology_delta"]["replace_current_barriers"]
            [0]["after"]["members"] = serde_json::json!(["base/new-a", "base/new-b", "base/old-b"]);
        std::fs::write(
            tampered_state.as_path().join("state.json"),
            serde_json::to_vec(&tampered).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            TaskStateDocument::load(&tampered_state),
            Err(TaskDocumentError::Invalid(
                "task graph topology authority is invalid"
            ))
        ));

        let fault = fail_migration_publication_at_for_test(MigrationPublicationFault::Replace);
        assert!(
            locked
                .transition(|doc| doc.commit_file_success("base/new-b"))
                .is_err()
        );
        drop(fault);
        assert_eq!(std::fs::read(&state_file).unwrap(), running_bytes);
        let reopened = TaskStateDocument::load(&state).unwrap();
        assert_eq!(
            reopened.topology().unwrap().current_barriers(),
            &[after_first]
        );
        assert_eq!(
            reopened
                .operation()
                .unwrap()
                .action_summaries()
                .unwrap()
                .iter()
                .map(|action| action.status)
                .collect::<Vec<_>>(),
            [
                TaskActionStatusRecord::Succeeded,
                TaskActionStatusRecord::Running
            ],
        );
        let known = reopened.file_known().unwrap();
        let known_ids = || [&old_a, &old_b, &new_a, &new_b, &stays];
        assert_eq!(
            known_ids().map(|effect| known.get_variant(effect.resource_id()).is_some()),
            [false, true, true, false, true]
        );

        let fault =
            fail_migration_publication_at_for_test(MigrationPublicationFault::TaskDirectoryFlush);
        assert!(
            locked
                .transition(|doc| doc.commit_file_success("base/new-b"))
                .is_err()
        );
        drop(fault);
        let reopened = TaskStateDocument::load(&state).unwrap();
        assert_eq!(
            reopened.topology().unwrap().current_barriers(),
            &[after_second]
        );
        let known = reopened.file_known().unwrap();
        assert_eq!(
            known_ids().map(|effect| known.get_variant(effect.resource_id()).is_some()),
            [false, false, true, true, true]
        );
        assert!(reopened.operation().unwrap().all_actions_terminal());
        locked.transition(|doc| doc.close_operation()).unwrap();
        assert!(
            TaskStateDocument::load(&state)
                .unwrap()
                .operation()
                .is_none()
        );
        for (effect, inode) in [&new_a, &new_b, &stays].into_iter().zip(inodes) {
            let target = effect.target_path().as_path();
            assert_eq!(std::fs::symlink_metadata(target).unwrap().ino(), inode);
            assert_eq!(std::fs::read_link(target).unwrap(), source);
        }
    }

    #[test]
    fn mixed_recovery_closes_legacy_ownership_with_pending_barrier_premise() {
        use crate::domain::{
            file_link::ResolvedFileLink,
            known::{AppliedBarrier, KnownFileLink, TopologyBarrierAdvance},
            plan::{GraphBarrier, PlannedAction},
        };
        use std::os::unix::fs::MetadataExt;

        let root = Fixture::new();
        let source = root.path().join("source");
        let target = root.path().join("target");
        std::fs::write(&source, "fixture").unwrap();
        std::os::unix::fs::symlink(&source, &target).unwrap();
        let resolved = |id: &str, target: &Path| {
            ResolvedFileLink::new(
                FullyQualifiedResourceId::parse(id).unwrap(),
                ResolvedPath::new(&source).unwrap(),
                ResolvedPath::new(target).unwrap(),
            )
            .unwrap()
        };
        let old = resolved("base/old", &target);
        let new = resolved("base/new", &target);
        let later = resolved("base/later", &root.path().join("later"));
        let independent = resolved("base/independent", &root.path().join("independent"));
        let earlier = resolved("base/earlier", &root.path().join("earlier"));
        std::os::unix::fs::symlink(&source, earlier.target_path().as_path()).unwrap();
        let stage_id = "stage/base/config";
        let barrier = |outputs: Vec<String>| GraphBarrier {
            id: stage_id.into(),
            after: vec![],
            input: vec![],
            output: outputs,
            provenance: vec![stage_id.into()],
        };
        let before = AppliedBarrier {
            id: stage_id.into(),
            after: vec![],
            members: vec![old.resource_id().clone()],
            origin: "stage",
        };
        let node = |effect: &ResolvedFileLink, role, authority, delta| GraphAction {
            id: effect.resource_id().as_str().into(),
            resource_id: effect.resource_id().clone(),
            role,
            topology_authority: authority,
            topology_delta: delta,
        };
        let seed = TaskOperationDocument::new_mixed(
            "seed".into(),
            format!("sha256:{}", "0".repeat(64)),
            BTreeMap::from([(
                "base/old".into(),
                RecordedAction::from_action(&PlannedAction::create_link(old.clone())).unwrap(),
            )]),
            BTreeMap::new(),
            PlannedActionGraph {
                actions: vec![node(
                    &old,
                    ActionRole::CurrentCreate,
                    TopologyAuthority {
                        current_barriers: vec![before.clone()],
                        ..Default::default()
                    },
                    TopologyDelta {
                        add_current_barriers: vec![before.clone()],
                        ..Default::default()
                    },
                )],
                barriers: vec![barrier(vec!["base/old".into()])],
                schedule: vec!["base/old".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let state = ResolvedPath::new(root.path().join("state")).unwrap();
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        locked.transition(|doc| doc.set_operation(seed)).unwrap();
        locked
            .transition(|doc| doc.mark_file_running("base/old"))
            .unwrap();
        locked
            .transition(|doc| doc.commit_file_success("base/old"))
            .unwrap();
        locked.transition(|doc| doc.close_operation()).unwrap();

        let mut appended = before.clone();
        appended.members.insert(0, new.resource_id().clone());
        let mut after_later = appended.clone();
        after_later.members.insert(0, later.resource_id().clone());
        let advance = |effect: &ResolvedFileLink, role, before: AppliedBarrier, after| {
            node(
                effect,
                role,
                TopologyAuthority {
                    current_barriers: vec![before.clone()],
                    ..Default::default()
                },
                TopologyDelta {
                    advance_current_barriers: vec![
                        TopologyBarrierAdvance::new(before, after).unwrap(),
                    ],
                    ..Default::default()
                },
            )
        };
        let legacy = TaskOperationDocument::new_mixed(
            "legacy".into(),
            format!("sha256:{}", "0".repeat(64)),
            BTreeMap::from([
                (
                    "base/new".into(),
                    RecordedAction::replace_ownership(
                        &PlannedAction::replace_ownership(
                            new.clone(),
                            KnownFileLink::from_resolved(&old),
                        )
                        .unwrap(),
                        None,
                    )
                    .unwrap(),
                ),
                (
                    "base/later".into(),
                    RecordedAction::from_action(&PlannedAction::create_link(later.clone()))
                        .unwrap(),
                ),
                (
                    "base/independent".into(),
                    RecordedAction::from_action(&PlannedAction::create_link(independent.clone()))
                        .unwrap(),
                ),
                (
                    "base/earlier".into(),
                    RecordedAction::from_action(&PlannedAction::create_link(earlier.clone()))
                        .unwrap(),
                ),
            ]),
            BTreeMap::new(),
            PlannedActionGraph {
                actions: vec![
                    node(
                        &earlier,
                        ActionRole::CurrentCreate,
                        Default::default(),
                        Default::default(),
                    ),
                    node(
                        &independent,
                        ActionRole::CurrentCreate,
                        Default::default(),
                        Default::default(),
                    ),
                    advance(
                        &later,
                        ActionRole::CurrentCreate,
                        appended.clone(),
                        after_later,
                    ),
                    advance(&new, ActionRole::CurrentHandoff, before, appended),
                ],
                barriers: vec![barrier(vec!["base/later".into(), "base/new".into()])],
                schedule: vec![
                    "base/earlier".into(),
                    "base/new".into(),
                    "base/later".into(),
                    "base/independent".into(),
                ],
                ..Default::default()
            },
        )
        .unwrap();
        locked.transition(|doc| doc.set_operation(legacy)).unwrap();
        locked
            .transition(|doc| doc.mark_file_running("base/earlier"))
            .unwrap();
        locked
            .transition(|doc| doc.commit_file_success("base/earlier"))
            .unwrap();
        locked
            .transition(|doc| doc.mark_file_running("base/new"))
            .unwrap();
        drop(locked);

        let state_file = state.as_path().join("state.json");
        let state_before = std::fs::read(&state_file).unwrap();
        let inode = std::fs::symlink_metadata(&target).unwrap().ino();
        for reason in [
            "topology references absent Known",
            "planned topology delta lacks its exact premise",
        ] {
            let mut broken: serde_json::Value = serde_json::from_slice(&state_before).unwrap();
            if reason == "topology references absent Known" {
                broken["resources"]
                    .as_object_mut()
                    .unwrap()
                    .remove("base/old");
            } else {
                broken["applied_lifecycle_topology"]["current"][0]["members"] =
                    serde_json::json!(["base/earlier", "base/old"]);
            }
            let bytes = serde_json::to_vec(&broken).unwrap();
            std::fs::write(&state_file, &bytes).unwrap();
            let Err(TaskRecoveryError::State(error)) =
                recover_active_mixed_operation(state.clone(), root.path(), ApprovalSet::new(&[]))
            else {
                panic!("expected state validation to reject {reason}");
            };
            let message = error.to_string();
            assert!(message.contains(reason), "{message}");
            assert!(
                message.contains("operation legacy, action base/new"),
                "{message}"
            );
            assert!(message.contains("base/old -> base/new"), "{message}");
            assert!(
                message.contains("Preserve the state and target"),
                "{message}"
            );
            assert_eq!(std::fs::read(&state_file).unwrap(), bytes);
            assert_eq!(std::fs::symlink_metadata(&target).unwrap().ino(), inode);
            assert_eq!(std::fs::read_link(&target).unwrap(), source);
        }
        std::fs::write(&state_file, &state_before).unwrap();
        std::fs::remove_file(&target).unwrap();
        let result =
            recover_active_mixed_operation(state.clone(), root.path(), ApprovalSet::new(&[]));
        assert!(
            matches!(result, Err(TaskRecoveryError::OwnershipBlocked(message))
            if message.contains("legacy") && message.contains("base/old -> base/new"))
        );
        assert_eq!(
            std::fs::read(state.as_path().join("state.json")).unwrap(),
            state_before
        );
        assert!(std::fs::symlink_metadata(&target).is_err());

        std::os::unix::fs::symlink(&source, &target).unwrap();
        let inode = std::fs::symlink_metadata(&target).unwrap().ino();
        let fault = fail_migration_publication_at_for_test(MigrationPublicationFault::Replace);
        assert!(matches!(
            recover_active_mixed_operation(state.clone(), root.path(), ApprovalSet::new(&[])),
            Err(TaskRecoveryError::State(_))
        ));
        drop(fault);
        assert_eq!(
            std::fs::read(state.as_path().join("state.json")).unwrap(),
            state_before
        );
        let mut report = None;
        let (locked, unresolved) = recover_locked_mixed_operation(
            TaskLockedDocument::open(state.clone()).unwrap(),
            state.as_path(),
            root.path(),
            ApprovalSet::new(&[]),
            super::super::directory_copy::RecoveryCleanup::Legacy,
            &mut |recovery| {
                report = Some(
                    recovery
                        .effects
                        .iter()
                        .map(|effect| (effect.action_id.clone(), effect.to))
                        .collect::<Vec<_>>(),
                );
            },
            &mut |_, _, _| {},
            &mut |_| {},
            &mut |_| {},
        )
        .unwrap();
        assert!(!unresolved);
        assert_eq!(
            report.unwrap(),
            [
                ("base/new".into(), TaskActionStatusRecord::Succeeded),
                ("base/later".into(), TaskActionStatusRecord::Skipped),
                ("base/independent".into(), TaskActionStatusRecord::Skipped),
            ]
        );
        drop(locked);
        let closed = TaskStateDocument::load(&state).unwrap();
        assert!(closed.operation().is_none());
        let known = closed.file_known().unwrap();
        assert!(known.get_variant(old.resource_id()).is_none());
        assert!(known.get_variant(new.resource_id()).is_some());
        assert!(known.get_variant(earlier.resource_id()).is_some());
        assert_eq!(
            closed.topology().unwrap().current_barriers()[0].members,
            [new.resource_id().clone()],
        );
        assert_eq!(std::fs::symlink_metadata(&target).unwrap().ino(), inode);
        assert_eq!(std::fs::read_link(&target).unwrap(), source);
        assert!(std::fs::symlink_metadata(later.target_path().as_path()).is_err());
        assert!(std::fs::symlink_metadata(independent.target_path().as_path()).is_err());
        assert!(
            !recover_active_mixed_operation(state.clone(), root.path(), ApprovalSet::new(&[]))
                .unwrap()
        );

        let retry_state = ResolvedPath::new(root.path().join("state-with-skips")).unwrap();
        std::fs::create_dir(retry_state.as_path()).unwrap();
        std::fs::write(retry_state.as_path().join("state.json"), state_before).unwrap();
        let mut locked = TaskLockedDocument::open(retry_state.clone()).unwrap();
        locked
            .transition(|document| {
                document.mark_file_without_known("base/new", ActionStatus::Uncertain)?;
                document
                    .operation_mut()
                    .unwrap()
                    .skip_pending_after_action("base/new")
            })
            .unwrap();
        let summaries = locked
            .document()
            .operation()
            .unwrap()
            .action_summaries()
            .unwrap();
        assert_eq!(
            summaries
                .iter()
                .filter(|summary| summary.skip_reason.is_some())
                .count(),
            2
        );
        drop(locked);
        let fault =
            fail_migration_publication_at_for_test(MigrationPublicationFault::TaskDirectoryFlush);
        let mut report = None;
        let result = recover_locked_mixed_operation(
            TaskLockedDocument::open(retry_state.clone()).unwrap(),
            retry_state.as_path(),
            root.path(),
            ApprovalSet::new(&[]),
            super::super::directory_copy::RecoveryCleanup::Legacy,
            &mut |recovery| {
                assert_eq!(recovery.effects.len(), 1);
                let effect = &recovery.effects[0];
                report = Some((effect.action_id.clone(), effect.from, effect.to));
            },
            &mut |_, _, _| {},
            &mut |_| {},
            &mut |_| {},
        );
        assert!(
            matches!(result, Err(TaskRecoveryError::State(error)) if error.to_string().contains("flush"))
        );
        assert_eq!(
            report,
            Some((
                "base/new".into(),
                TaskActionStatusRecord::Uncertain,
                TaskActionStatusRecord::Succeeded
            )),
        );
        drop(fault);
        let closed = TaskStateDocument::load(&retry_state).unwrap();
        assert!(closed.operation().is_none());
        assert!(
            closed
                .file_known()
                .unwrap()
                .get_variant(new.resource_id())
                .is_some()
        );
        assert!(
            !recover_active_mixed_operation(retry_state, root.path(), ApprovalSet::new(&[]))
                .unwrap()
        );
    }

    #[test]
    fn mixed_recovery_preserves_skips_after_uncertain_remove_succeeds() {
        use crate::domain::{
            file_link::ResolvedFileLink, known::KnownFileLink, plan::PlannedAction,
        };
        let root = Fixture::new();
        let (task, mut graph, marker) = fixture(root.path());
        let id = FullyQualifiedResourceId::parse("base/config").unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        std::fs::write(&source, "fixture").unwrap();
        std::os::unix::fs::symlink(&source, &target).unwrap();
        let resolved = ResolvedFileLink::new(
            id.clone(),
            ResolvedPath::new(source).unwrap(),
            ResolvedPath::new(&target).unwrap(),
        )
        .unwrap();
        let old = KnownFileLink::from_resolved(&resolved);
        let state = ResolvedPath::new(root.path().join("state")).unwrap();
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        let mut initial_graph = graph.clone();
        initial_graph.actions[0].id = "seed".into();
        initial_graph.actions[0].resource_id = id.clone();
        initial_graph.schedule = vec!["seed".into()];
        let create = RecordedAction::from_action(&PlannedAction::create_link(resolved)).unwrap();
        let seed = TaskOperationDocument::new_mixed(
            "seed".into(),
            format!("sha256:{}", "0".repeat(64)),
            BTreeMap::from([("seed".into(), create)]),
            BTreeMap::new(),
            initial_graph,
        )
        .unwrap();
        locked
            .transition(|document| document.set_operation(seed))
            .unwrap();
        locked
            .transition(|document| document.mark_file_running("seed"))
            .unwrap();
        locked
            .transition(|document| document.commit_file_success("seed"))
            .unwrap();
        locked
            .transition(|document| document.close_operation())
            .unwrap();
        graph.actions.insert(
            0,
            GraphAction {
                id: "a0".into(),
                resource_id: id.clone(),
                role: ActionRole::StaleRemove,
                topology_authority: TopologyAuthority::default(),
                topology_delta: TopologyDelta::default(),
            },
        );
        graph.schedule.insert(0, "a0".into());
        let file = RecordedAction::from_action(&PlannedAction::remove_link(old)).unwrap();
        let operation = TaskOperationDocument::new_mixed(
            "recover-remove".into(),
            format!("sha256:{}", "0".repeat(64)),
            BTreeMap::from([("a0".into(), file)]),
            BTreeMap::from([("base/job".into(), task)]),
            graph,
        )
        .unwrap();
        locked
            .transition(|document| document.set_operation(operation))
            .unwrap();
        locked
            .transition(|document| document.mark_file_running("a0"))
            .unwrap();
        locked
            .transition(|document| {
                document.mark_file_without_known("a0", ActionStatus::Uncertain)?;
                document
                    .operation_mut()
                    .unwrap()
                    .skip_pending_after_action("a0")
            })
            .unwrap();
        drop(locked);
        std::fs::remove_file(target).unwrap();
        assert!(
            !recover_active_mixed_operation(state.clone(), root.path(), ApprovalSet::new(&[]))
                .unwrap()
        );
        let closed = TaskStateDocument::load(&state).unwrap();
        assert!(closed.operation().is_none());
        assert!(closed.file_known().unwrap().get_variant(&id).is_none());
        assert!(closed.task_known("base/job").is_none());
        assert!(!marker.exists());
    }

    #[test]
    fn selected_missing_old_observe_can_be_forgotten_without_current_definition_substitution() {
        check_selected_missing_old_observe(false);
        check_selected_missing_old_observe(true);
    }

    fn check_selected_missing_old_observe(manual_origin: bool) {
        use crate::state::task_document::{
            ResolutionChoice, ResolutionObservation, ResolutionUnavailableReason, TaskStateDocument,
        };
        use crate::state::task_record::TaskKnownOrigin;
        let root = Fixture::new();
        let (run, mut graph, _) = fixture(root.path());
        let state = ResolvedPath::new(root.path().join("state")).unwrap();
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        let mut running = run.clone();
        running.mark_running().unwrap();
        if !manual_origin {
            running.mark_launch_attempted().unwrap();
            running.verified_outcome = Some(TaskVerifiedOutcome {
                exit_code: 0,
                post_observation: TaskPostObservation::Satisfied,
                managed_data: BTreeMap::new(),
            });
        }
        locked
            .transition(|document| {
                document.set_operation(TaskOperationDocument::new(
                    "operation-first".into(),
                    format!("sha256:{}", "0".repeat(64)),
                    BTreeMap::from([("base/job".into(), running)]),
                    graph.clone(),
                ))
            })
            .unwrap();
        if manual_origin {
            let snapshot = locked.document().snapshot_bytes().unwrap();
            locked
                .resolve(
                    "operation-first",
                    "base/job",
                    ResolutionChoice::Applied,
                    ResolutionObservation::Satisfied,
                    &snapshot,
                    ("not-recorded", "valid"),
                )
                .unwrap();
        } else {
            locked
                .transition(|document| document.commit_task_success("base/job"))
                .unwrap();
            locked
                .transition(|document| document.close_operation())
                .unwrap();
        }
        let old = locked.document().task_known("base/job").unwrap().clone();
        assert_eq!(
            old.effect.origin,
            if manual_origin {
                TaskKnownOrigin::ManualResolution
            } else {
                TaskKnownOrigin::Execution
            }
        );
        drop(locked);
        let mut repeated = run;
        repeated.old_definition_hash = Some(old.definition_hash.clone());
        repeated.old_effect = Some(old.effect);
        repeated.mark_running().unwrap();
        graph.actions[0].role = ActionRole::CurrentChange;
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        locked
            .transition(|document| {
                document.set_operation(TaskOperationDocument::new(
                    "operation-repeat".into(),
                    format!("sha256:{}", "0".repeat(64)),
                    BTreeMap::from([("base/job".into(), repeated)]),
                    graph,
                ))
            })
            .unwrap();
        drop(locked);
        let path = state.as_path().join("state.json");
        let mut wire: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        wire["resources"]["base/job"]["effect"]
            .as_object_mut()
            .unwrap()
            .remove("observe");
        wire["active_operation"]["actions"]["base/job"]["old_effect"]
            .as_object_mut()
            .unwrap()
            .remove("observe");
        std::fs::write(&path, serde_json::to_vec(&wire).unwrap()).unwrap();
        assert!(
            TaskStateDocument::decode(&std::fs::read(&path).unwrap(), state.as_path()).is_err()
        );
        let mut tampered = wire.clone();
        tampered["active_operation"]["actions"]["base/job"]["final_effect"]["observe_hash"] =
            serde_json::json!(format!("sha256:{}", "f".repeat(64)));
        std::fs::write(&path, serde_json::to_vec(&tampered).unwrap()).unwrap();
        assert!(
            TaskStateDocument::read_for_resolution(&state, "operation-repeat", "base/job").is_err()
        );
        tampered = wire.clone();
        tampered["resources"]["base/job"]["definition_hash"] =
            serde_json::json!(format!("sha256:{}", "f".repeat(64)));
        std::fs::write(&path, serde_json::to_vec(&tampered).unwrap()).unwrap();
        assert!(
            TaskStateDocument::read_for_resolution(&state, "operation-repeat", "base/job").is_err()
        );
        std::fs::write(&path, serde_json::to_vec(&wire).unwrap()).unwrap();
        let preview =
            TaskStateDocument::read_for_resolution(&state, "operation-repeat", "base/job").unwrap();
        assert_eq!(
            preview.observation_unavailable_reason(&state, "base/job"),
            Some(ResolutionUnavailableReason::MissingOldObserve)
        );
        let mut locked =
            TaskLockedDocument::open_for_resolution(state.clone(), "operation-repeat", "base/job")
                .unwrap();
        locked
            .resolve(
                "operation-repeat",
                "base/job",
                ResolutionChoice::ForgetKnown,
                ResolutionObservation::Unavailable {
                    reason: ResolutionUnavailableReason::MissingOldObserve,
                },
                &preview.snapshot_bytes().unwrap(),
                (
                    preview
                        .artifact_state_for_resolution(&state, "base/job", true)
                        .unwrap(),
                    preview
                        .artifact_state_for_resolution(&state, "base/job", false)
                        .unwrap(),
                ),
            )
            .unwrap();
        assert!(locked.document().task_known("base/job").is_none());
        assert!(TaskStateDocument::decode(&std::fs::read(&path).unwrap(), state.as_path()).is_ok());
        if manual_origin {
            let mut closed: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert!(closed["active_operation"].is_null());
            let later = &mut closed["manual_resolutions"][1];
            later["known_delta"]["before"]["effect"]["resolution_id"] =
                serde_json::json!("missing-origin");
            for snapshot in ["operation_before", "operation_after"] {
                later["resolution_context"][snapshot]["actions"]["base/job"]["old_effect"]["resolution_id"] =
                    serde_json::json!("missing-origin");
            }
            let error =
                TaskStateDocument::decode(&serde_json::to_vec(&closed).unwrap(), state.as_path())
                    .unwrap_err();
            assert!(
                error.to_string().contains("earlier applied audit"),
                "{error}"
            );
        }
    }

    #[test]
    fn durable_task_run_commits_known_only_after_verified_outcome() {
        let root = Fixture::new();
        let (action, graph, marker) = fixture(root.path());
        let state = ResolvedPath::new(root.path().join("state")).unwrap();
        let state_path = state.as_path().to_path_buf();
        let orphan_id = FullyQualifiedResourceId::parse("base/orphan").unwrap();
        let command = TaskRun::Process(TaskProcess {
            executable: "/usr/bin/true".into(),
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
                executable: "/usr/bin/true".into(),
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
                &ApprovalSet::new(std::slice::from_ref(&desired_approval)),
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
        let observed = std::sync::Arc::new(AtomicU64::new(0));
        let observed_for_callback = std::sync::Arc::clone(&observed);
        let mut unapproved = TaskRepositoryBackend::new(
            ResolvedPath::new(&state_path).unwrap(),
            "repeated-run-unapproved".into(),
            format!("sha256:{}", "0".repeat(64)),
            graph.clone(),
            move |_, _, _| {
                observed_for_callback.fetch_add(1, Ordering::Relaxed);
                Ok(TaskObservationResultRecord::Unsatisfied)
            },
        )
        .unwrap()
        .with_approvals(ApprovalSet::new(&[desired_approval]));
        assert!(
            unapproved
                .preflight_mixed_tasks(std::slice::from_ref(&action))
                .is_err()
        );
        assert_eq!(observed.load(Ordering::Relaxed), 0);
        assert!(unapproved.locked().document().operation().is_none());
        drop(unapproved);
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
            update_artifact: None,
            update_prerequisites: None,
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
            update_artifact: None,
            update_prerequisites: None,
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
        let state_directory = ResolvedPath::new(&state_path).unwrap();
        let approvals = approved_observation(&release, TaskObservationSourceRecord::Old);
        {
            let _fault = fail_migration_publication_at_for_test(MigrationPublicationFault::Replace);
            let locked = TaskLockedDocument::open(state_directory.clone()).unwrap();
            let result = recover_locked_mixed_operation(
                locked,
                &state_path,
                root.path(),
                approvals.clone(),
                super::super::directory_copy::RecoveryCleanup::Legacy,
                &mut |_| {},
                &mut |_, _, _| panic!("publication failure must take precedence over diagnostics"),
                &mut |_| {},
                &mut |_| {},
            );
            assert!(matches!(
                result,
                Err(TaskRecoveryError::Execute(TaskCoordinatorError::Backend(
                    TaskDocumentError::Repository(ref error)
                ))) if error.contains("injected migration publication failure at Replace")
            ));
            assert_eq!(std::fs::read(&file).unwrap(), before);
        }
        let locked = TaskLockedDocument::open(state_directory).unwrap();
        let mut reported = Vec::new();
        let (reopened, unresolved) = recover_locked_mixed_operation(
            locked,
            &state_path,
            root.path(),
            approvals,
            super::super::directory_copy::RecoveryCleanup::Legacy,
            &mut |_| {},
            &mut |id, _, observation| reported.push((id.to_owned(), observation.actual)),
            &mut |_| {},
            &mut |_| {},
        )
        .unwrap();
        assert!(!unresolved);
        assert_eq!(
            reported,
            vec![(
                "base/job".into(),
                crate::domain::task::TaskActual::Satisfied
            )]
        );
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
    fn mixed_apply_defers_file_sources_until_approved_recovery_closes() {
        for allow_tasks in [false, true] {
            check_apply_defers_file_sources_until_recovery_closes(allow_tasks);
        }
    }

    fn check_apply_defers_file_sources_until_recovery_closes(allow_tasks: bool) {
        use crate::application::queries::{DeclarationRequest, QueryError};
        use crate::domain::file_link::ResolvedFileLink;
        use crate::domain::plan::PlannedAction;
        use crate::inspection::task_approval::ApprovalChoice;
        use crate::resolver::{ResolverContext, ResolverError};
        use std::fs;
        let workspace = Fixture::new();
        let root = workspace.path();
        let state = ResolvedPath::new(root.join("state")).unwrap();
        let home = root.join("home");
        let profiles = root.join("profiles");
        let config = root.join("config.yaml");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&profiles).unwrap();
        fs::write(&config,
            "schema_version: 2\ndefault_profile: base\nprofile_discovery: { paths: [profiles] }\nstores: { main: { type: local, properties: { path: missing-store } } }\n").unwrap();
        fs::write(profiles.join("base.yaml"), r#"
schema_version: 10
id: base
resources:
  copy:
    type: file
    properties: { kind: file, operation: copy, source: { store: main, path: missing }, target: ~/new-copy }
  job:
    type: task
    properties:
      persistent: true
      observe:
        working_directory: '~/'
        run: { process: { executable: /bin/sh, arguments: ['-c', 'touch observe-marker; exit 1'] } }
      apply:
        working_directory: '~/'
        run: { process: { executable: /bin/sh, arguments: ['-c', 'touch apply-marker'] } }
"#).unwrap();
        if !allow_tasks {
            let profile = profiles.join("base.yaml");
            let declarations = fs::read_to_string(&profile).unwrap();
            let (files, _) = declarations.split_once("  job:").unwrap();
            fs::write(profile, files).unwrap();
        }
        let file_id = FullyQualifiedResourceId::parse("base/prior-file").unwrap();
        let file = RecordedAction::from_action(&PlannedAction::create_link(
            ResolvedFileLink::new(
                file_id.clone(),
                ResolvedPath::new(root.join("old-source")).unwrap(),
                ResolvedPath::new(home.join("old-target")).unwrap(),
            )
            .unwrap(),
        ))
        .unwrap();
        let graph = PlannedActionGraph {
            actions: vec![GraphAction {
                id: "prior".into(),
                resource_id: file_id,
                role: ActionRole::CurrentCreate,
                topology_authority: TopologyAuthority::default(),
                topology_delta: TopologyDelta::default(),
            }],
            schedule: vec!["prior".into()],
            ..PlannedActionGraph::default()
        };
        let operation = TaskOperationDocument::new_mixed(
            "prior-operation".into(),
            format!("sha256:{}", "0".repeat(64)),
            BTreeMap::from([("prior".into(), file)]),
            BTreeMap::new(),
            graph,
        )
        .unwrap();
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        locked
            .transition(|document| document.set_operation(operation))
            .unwrap();
        locked
            .transition(|document| document.mark_file_running("prior"))
            .unwrap();
        drop(locked);

        let request = DeclarationRequest {
            context: ResolverContext::new(
                home.clone(),
                root.join("runtime/loadout.yaml"),
                config,
                state.as_path().to_path_buf(),
            )
            .unwrap(),
            root: None,
        };
        if !allow_tasks {
            let mut changes = Vec::new();
            assert!(matches!(
                super::super::apply::apply_directory_copy_candidate(
                    &request,
                    |_, _| panic!("fresh confirmation requested without a valid file Source"),
                    &mut |report| changes.extend(report.effects.iter().map(|effect| effect.to)),
                    &mut |issue| panic!("{issue:?}"),
                    &mut |issue| panic!("{issue}"),
                ),
                Err(super::super::apply::CandidateFileApplyError::Input(
                    QueryError::Resolution(ResolverError::StoreVerification { .. })
                ))
            ));
            assert_eq!(changes, [TaskActionStatusRecord::Failed]);
            assert!(
                TaskStateDocument::load(&state)
                    .unwrap()
                    .operation()
                    .is_none()
            );
            assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
            return;
        }
        let locked = TaskLockedDocument::open(state.clone()).unwrap();
        let prepared = prepare_candidate_mixed_recovery(&request, locked, true).unwrap();
        assert!(
            prepared
                .required
                .iter()
                .any(|entry| entry.approval.resource_id() == "base/job")
        );
        let mut approvals = ApprovalSet::new(&[]);
        assert!(matches!(
            recover_candidate_mixed_operation(
                &request,
                prepared,
                &approvals,
                &mut |_| {},
                &mut |_, _, _| panic!("preparation launched observe"),
                &mut |_| panic!("unapproved recovery ran"),
                &mut |_| panic!("unapproved tree recovery ran"),
            ),
            Err(TaskApplyPreparationError::Unapproved)
        ));
        assert!(
            TaskStateDocument::load(&state)
                .unwrap()
                .operation()
                .is_some()
        );

        let locked = TaskLockedDocument::open(state.clone()).unwrap();
        let prepared = prepare_candidate_mixed_recovery(&request, locked, true).unwrap();
        let required = prepared
            .required
            .iter()
            .map(|entry| entry.approval.clone())
            .collect::<Vec<_>>();
        approvals.grant(&required, ApprovalChoice::Once);
        let locked = recover_candidate_mixed_operation(
            &request,
            prepared,
            &approvals,
            &mut |_| {},
            &mut |_, _, _| panic!("no recorded task called for observe"),
            &mut |_| panic!("missing recorded target requires no cleanup"),
            &mut |_| panic!("no recorded tree called for recovery"),
        )
        .unwrap();
        assert!(locked.document().operation().is_none());
        assert!(matches!(
            plan_candidate_mixed_apply(&request, &locked, &approvals, &mut |_, _, _| panic!(
                "fresh observation ran without a valid file Source"
            ),),
            Err(TaskApplyPreparationError::Query(QueryError::Resolution(
                ResolverError::StoreVerification { .. }
            )))
        ));
        drop(locked);
        assert!(
            TaskStateDocument::load(&state)
                .unwrap()
                .operation()
                .is_none()
        );
        assert!(!home.join("observe-marker").exists());
        assert!(!home.join("apply-marker").exists());
    }

    #[test]
    fn candidate_task_only_recovery_requires_current_file_sources_before_state_changes() {
        use crate::application::queries::{DeclarationRequest, QueryError};
        use crate::resolver::{ResolverContext, ResolverError};
        use std::fs;

        let workspace = Fixture::new();
        let root = workspace.path();
        let (mut action, graph, prior_marker) = fixture(root);
        let state = ResolvedPath::new(root.join("state")).unwrap();
        let manifest = manifest_for(state.as_path(), &action).unwrap();
        action.mark_running().unwrap();
        action.mark_launch_attempted().unwrap();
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
        let operation = TaskOperationDocument::new(
            "task-only".into(),
            format!("sha256:{}", "0".repeat(64)),
            BTreeMap::from([(action.resource_id.clone(), action)]),
            graph,
        );
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        locked
            .transition(|document| document.set_operation(operation))
            .unwrap();
        let snapshot = locked.document().snapshot_bytes().unwrap();

        for dir in ["home", "profiles", "store"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let config = root.join("config.yaml");
        fs::write(
            &config,
            r#"
schema_version: 2
default_profile: base
profile_discovery: { paths: [profiles] }
stores: { main: { type: local, properties: { path: store } } }
"#,
        )
        .unwrap();
        fs::write(root.join("profiles/base.yaml"), r#"
schema_version: 10
id: base
resources:
  current:
    type: file
    properties: { kind: file, operation: link, source: { store: main, path: missing }, target: ~/current }
"#).unwrap();
        let request = DeclarationRequest {
            context: ResolverContext::new(
                root.join("home"),
                root.join("runtime/loadout.yaml"),
                config,
                state.as_path().to_path_buf(),
            )
            .unwrap(),
            root: None,
        };

        let result = prepare_candidate_mixed_recovery(&request, locked, true);
        assert!(matches!(result,
            Err(QueryError::Resolution(ResolverError::SourceVerification { resource_id, .. }))
                if resource_id.as_str() == "base/current"
        ));
        let stored = TaskStateDocument::load(&state).unwrap();
        assert_eq!(stored.snapshot_bytes().unwrap(), snapshot);
        assert!(stored.task_known("base/job").is_none());
        assert!(!prior_marker.exists());
    }

    #[cfg(target_os = "linux")]
    fn candidate_tree_task_request(root: &Path) -> super::super::queries::DeclarationRequest {
        use std::fs;

        for dir in ["home", "profiles", "store"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let config = root.join("config.yaml");
        fs::write(
            &config,
            "schema_version: 2\ndefault_profile: base\nprofile_discovery: { paths: [profiles] }\nstores: { main: { type: local, properties: { path: store } } }\n",
        )
        .unwrap();
        fs::write(
            root.join("profiles/base.yaml"),
            r#"
schema_version: 10
id: base
resources:
  tree:
    type: file
    properties: { kind: directory, operation: copy, source: { store: main, path: tree }, target: ~/tree }
  job:
    type: task
    depends_on: [tree]
    properties:
      persistent: true
      observe:
        working_directory: '~/'
        run: { process: { executable: /bin/sh, arguments: ['-c', 'test -f marker'] } }
      apply:
        working_directory: '~/'
        run: { process: { executable: /bin/sh, arguments: ['-c', 'test -f tree/item && touch marker'] } }
"#,
        )
        .unwrap();
        super::super::queries::DeclarationRequest {
            context: crate::resolver::ResolverContext::new(
                root.join("home"),
                root.join("runtime/loadout.yaml"),
                config,
                root.join("state"),
            )
            .unwrap(),
            root: None,
        }
    }

    #[cfg(target_os = "linux")]
    fn candidate_tree_fixture_supported(
        request: &super::super::queries::DeclarationRequest,
    ) -> bool {
        use crate::inspection::directory_copy::{TreeObservation, observe_target};

        let home = request.context.home_directory();
        let target = ResolvedPath::new(home.as_path().join("tree")).unwrap();
        let canonical = ResolvedPath::new(home.as_path().canonicalize().unwrap()).unwrap();
        match observe_target(home, &canonical, &target) {
            TreeObservation::Missing => true,
            TreeObservation::Unavailable { source, .. }
                if source.kind() == std::io::ErrorKind::Unsupported =>
            {
                false
            }
            other => panic!("unexpected tree fixture observation: {other}"),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn candidate_mixed_apply_confirms_before_directory_copy_and_task_execution() {
        use crate::inspection::task_approval::ApprovalChoice;
        use std::fs;

        let workspace = Fixture::new();
        let root = workspace.path();
        let request = candidate_tree_task_request(root);
        if !candidate_tree_fixture_supported(&request) {
            return;
        }
        fs::create_dir(root.join("store/tree")).unwrap();
        fs::write(root.join("store/tree/item"), b"source bytes").unwrap();
        for (confirmed, change_noop_source) in [(false, false), (true, false), (true, true)] {
            let prepared = begin_candidate_task_apply(&request, &mut |_| {}).unwrap();
            let mut approvals = ApprovalSet::new(&[]);
            let required = prepared
                .required
                .iter()
                .map(|request| request.approval.clone())
                .collect::<Vec<_>>();
            assert_eq!(required.len(), 1);
            approvals.grant(&required, ApprovalChoice::Once);
            let locked = recover_candidate_mixed_operation(
                &request,
                prepared,
                &approvals,
                &mut |_| {},
                &mut |_, _, _| panic!("fixture has no prior operation"),
                &mut |_| panic!("fixture has no file cleanup"),
                &mut |_| panic!("fixture has no tree cleanup"),
            )
            .unwrap();
            let (candidate, plan) =
                plan_candidate_mixed_apply(&request, &locked, &approvals, &mut |_, _, _| {})
                    .unwrap();
            if change_noop_source {
                assert!(plan.plan.graph().unwrap().schedule.is_empty());
                fs::write(root.join("store/tree/item"), b"changed after planning").unwrap();
            }
            let outcome = execute_candidate_mixed_plan(
                &request.context,
                locked,
                &candidate,
                plan,
                approvals,
                || {
                    assert!(!change_noop_source, "stale no-op should fail preflight");
                    assert!(!root.join("home/tree").exists());
                    assert!(!root.join("home/marker").exists());
                    assert!(!root.join("state/state.json").exists());
                    confirmed
                },
                &mut |_, _, _| {},
                |_, _| {},
                &mut |issue| panic!("{issue}"),
            );
            if change_noop_source {
                assert!(
                    matches!(outcome, Err(MixedApplyError::Preflight(ref message))
                    if message.contains("whole-tree fingerprint changed"))
                );
                assert_eq!(
                    fs::read(root.join("home/tree/item")).unwrap(),
                    b"source bytes"
                );
                let state = TaskStateDocument::load(request.context.state_directory()).unwrap();
                assert!(state.operation().is_none());
                continue;
            }
            let outcome = outcome.unwrap();
            if !confirmed {
                assert_eq!(outcome, MixedApplyOutcome::Declined);
                assert_eq!(fs::read_dir(root.join("home")).unwrap().count(), 0);
                assert!(!root.join("state/state.json").exists());
                continue;
            }
            assert_eq!(
                outcome,
                MixedApplyOutcome::Applied(vec!["base/tree".into(), "base/job".into()])
            );
            assert_eq!(
                fs::read(root.join("home/tree/item")).unwrap(),
                b"source bytes"
            );
            assert!(root.join("home/marker").is_file());
            let state = TaskStateDocument::load(request.context.state_directory()).unwrap();
            assert!(state.operation().is_none());
            assert!(state.task_known("base/job").is_some());
            assert_eq!(
                state.directory_copy_known().unwrap()[0].applied_tree,
                candidate.directory_copies[0].source_tree
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn candidate_tree_recovery_blocks_fresh_planning_and_preserves_task_skip() {
        use super::super::queries::QueryError;
        use crate::domain::directory_copy::{
            DirectoryCopyAction, DirectoryCopyDefinition, DirectoryCopyTemporary,
            KnownDirectoryCopy, TreeEntry, TreeEntryKind, TreeManifest,
        };
        use crate::domain::hashes::directory_copy_definition_hash;
        use crate::domain::plan::GraphDirectEdge;
        use crate::inspection::task_approval::ApprovalChoice;
        use crate::state::directory_copy::{
            DirectoryCopyTransition as Progress, PersistedDirectoryCopyAction,
        };
        use std::fs;

        let workspace = Fixture::new();
        let root = workspace.path();
        let request = candidate_tree_task_request(root);
        if !candidate_tree_fixture_supported(&request) {
            return;
        }
        let (task, mut graph, marker) = fixture(root);
        let task_action_id = graph.schedule[0].clone();
        let target = ResolvedPath::new(root.join("home/tree")).unwrap();
        let definition = DirectoryCopyDefinition::new(
            ResolvedPath::new(root.join("store/tree")).unwrap(),
            target,
        )
        .unwrap();
        let id = FullyQualifiedResourceId::parse("base/tree").unwrap();
        let tree = KnownDirectoryCopy {
            resource_id: id.clone(),
            definition_hash: directory_copy_definition_hash(&definition).unwrap(),
            definition,
            applied_tree: TreeManifest::from_observed_entries(vec![TreeEntry {
                path: vec![],
                kind: TreeEntryKind::Directory,
            }])
            .unwrap(),
        };
        let temporary = DirectoryCopyTemporary {
            path: ResolvedPath::new(root.join("home/.temporary")).unwrap(),
            fingerprint: tree.applied_tree.fingerprint().clone(),
        };
        graph.actions.push(GraphAction {
            id: "tree".into(),
            resource_id: id,
            role: ActionRole::CurrentCreate,
            topology_authority: TopologyAuthority::default(),
            topology_delta: TopologyDelta::default(),
        });
        graph.schedule.insert(0, "tree".into());
        graph.direct_edges.push(GraphDirectEdge {
            from: "tree".into(),
            to: task_action_id.clone(),
            origin: "depends_on",
        });
        let wire = PersistedDirectoryCopyAction::new(
            &DirectoryCopyAction::Create {
                old: None,
                final_effect: tree,
            },
            Some(&temporary),
        )
        .unwrap();
        let operation = TaskOperationDocument::new_directory_copy(
            "directory-copy-recovery".into(),
            format!("sha256:{}", "0".repeat(64)),
            BTreeMap::from([("tree".into(), wire)]),
            BTreeMap::from([(task_action_id.clone(), task)]),
            BTreeMap::new(),
            &graph,
        )
        .unwrap();
        let state = request.context.state_directory();
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        locked.begin_directory_copy_operation(operation).unwrap();
        for progress in [
            Progress::Running,
            Progress::Staged,
            Progress::PublicationAttempted,
            Progress::ArmGuard,
        ] {
            locked
                .record_directory_copy_progress("tree", progress)
                .unwrap();
        }
        fs::create_dir(root.join("home/tree")).unwrap();
        drop(locked);

        let mut approvals = ApprovalSet::new(&[]);
        let prepared = begin_candidate_task_apply(&request, &mut |_| {}).unwrap();
        let required = prepared
            .required
            .iter()
            .map(|entry| entry.approval.clone())
            .collect::<Vec<_>>();
        approvals.grant(&required, ApprovalChoice::Once);
        let mut issues = Vec::new();
        let result = recover_candidate_mixed_operation(
            &request,
            prepared,
            &approvals,
            &mut |_| {},
            &mut |_, _, _| panic!("pending task observe launched during recovery"),
            &mut |issue| panic!("{issue:?}"),
            &mut |issue| issues.push(issue.to_owned()),
        );
        assert!(matches!(
            result,
            Err(TaskApplyPreparationError::Unresolved(ref id)) if id == "directory-copy-recovery"
        ));
        let stored = TaskStateDocument::load(state).unwrap();
        let operation = stored.operation().unwrap();
        assert_eq!(
            operation
                .directory_copy_action("tree")
                .unwrap()
                .unwrap()
                .status(),
            ActionStatus::Uncertain
        );
        assert_eq!(
            operation.task_action(&task_action_id).unwrap().status,
            TaskActionStatusRecord::Skipped
        );
        assert_eq!(
            operation
                .action_summaries()
                .unwrap()
                .into_iter()
                .find(|action| action.id == task_action_id)
                .unwrap()
                .skip_reason,
            Some(crate::state::task_document::TaskSkipReason::Dependency {
                blocking_action_id: "tree".into(),
            })
        );
        assert!(stored.directory_copy_known().unwrap().is_empty());
        assert!(!marker.exists());
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("base/tree"));

        fs::rename(root.join("home/tree"), root.join("preserved-tree")).unwrap();
        let prepared = begin_candidate_task_apply(&request, &mut |_| {}).unwrap();
        let locked = recover_candidate_mixed_operation(
            &request,
            prepared,
            &approvals,
            &mut |_| {},
            &mut |_, _, _| panic!("skipped task observe launched during recovery"),
            &mut |issue| panic!("{issue:?}"),
            &mut |_| {},
        )
        .unwrap();
        assert!(locked.document().operation().is_none());
        assert!(!marker.exists());
        assert!(root.join("preserved-tree").is_dir());
        assert!(matches!(
            plan_candidate_mixed_apply(&request, &locked, &approvals, &mut |_, _, _| panic!(
                "current Source is missing"
            )),
            Err(TaskApplyPreparationError::Query(QueryError::Resolution(_)))
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn candidate_mixed_recovery_guards_legacy_temporary_with_current_or_known_tree_claim() {
        for from_known in [false, true] {
            check_candidate_mixed_recovery_with_tree_claim(from_known);
        }
    }

    #[cfg(target_os = "linux")]
    fn check_candidate_mixed_recovery_with_tree_claim(from_known: bool) {
        use crate::domain::file_link::ResolvedFileLink;
        use crate::domain::plan::PlannedAction;
        use crate::inspection::task_approval::ApprovalChoice;
        use std::{fs, os::unix::fs::symlink};

        let workspace = Fixture::new();
        let root = workspace.path();
        let request = candidate_tree_task_request(root);
        let state = request.context.state_directory();
        let known_target = root.join("home/known-parent/tree");
        let profile = root.join("profiles/base.yaml");
        if from_known {
            let declarations = fs::read_to_string(&profile).unwrap();
            let (tree_only, _) = declarations.split_once("  job:").unwrap();
            fs::create_dir(root.join("store/tree")).unwrap();
            fs::write(root.join("store/tree/item"), b"managed tree").unwrap();
            fs::create_dir(known_target.parent().unwrap()).unwrap();
            fs::write(
                &profile,
                tree_only.replace("target: ~/tree", "target: ~/known-parent/tree"),
            )
            .unwrap();
            let first = super::super::apply::apply_directory_copy_candidate(
                &request,
                |_, _| true,
                &mut |_| {},
                &mut |issue| panic!("{issue:?}"),
                &mut |issue| panic!("{issue}"),
            )
            .unwrap();
            assert!(matches!(first.outcome, Some(MixedApplyOutcome::Applied(_))));
            let old_parent = known_target.parent().unwrap();
            fs::rename(old_parent, root.join("held-parent")).unwrap();
            symlink(root.join("home"), old_parent).unwrap();
            fs::write(
                &profile,
                declarations.replace("target: ~/tree", "target: ~/other-tree"),
            )
            .unwrap();
        }
        let id = FullyQualifiedResourceId::parse("base/legacy").unwrap();
        let old_source = ResolvedPath::new(root.join("store/old")).unwrap();
        let new_source = ResolvedPath::new(root.join("store/new")).unwrap();
        let target = ResolvedPath::new(root.join("home/legacy")).unwrap();
        let temporary = ResolvedPath::new(root.join("home/tree")).unwrap();
        fs::write(old_source.as_path(), b"old").unwrap();
        let old = ResolvedFileLink::new(id.clone(), old_source.clone(), target.clone()).unwrap();
        let replacement =
            ResolvedFileLink::new(id.clone(), new_source.clone(), target.clone()).unwrap();
        let companion = |name: &str| {
            let id = FullyQualifiedResourceId::parse(&format!("base/{name}")).unwrap();
            let target = ResolvedPath::new(root.join("home").join(name)).unwrap();
            let graph = GraphAction {
                id: name.into(),
                resource_id: id.clone(),
                role: ActionRole::CurrentCreate,
                topology_authority: TopologyAuthority::default(),
                topology_delta: TopologyDelta::default(),
            };
            let action = RecordedAction::from_action(&PlannedAction::create_link(
                ResolvedFileLink::new(id, old_source.clone(), target).unwrap(),
            ))
            .unwrap();
            (graph, action)
        };
        let operation = |name: &str, role, record| {
            let mut actions = vec![GraphAction {
                id: "legacy".into(),
                resource_id: id.clone(),
                role,
                topology_authority: TopologyAuthority::default(),
                topology_delta: TopologyDelta::default(),
            }];
            let mut files = BTreeMap::from([("legacy".into(), record)]);
            if name == "replace" {
                let (prior, record) = companion("earlier");
                files.insert(prior.id.clone(), record);
                actions.insert(0, prior);
                let (pending, record) = companion("pending");
                files.insert(pending.id.clone(), record);
                actions.push(pending);
            }
            TaskOperationDocument::new_directory_copy(
                name.into(),
                format!("sha256:{}", "0".repeat(64)),
                BTreeMap::new(),
                BTreeMap::new(),
                files,
                &PlannedActionGraph {
                    schedule: actions.iter().map(|action| action.id.clone()).collect(),
                    actions,
                    ..PlannedActionGraph::default()
                },
            )
            .unwrap()
        };
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        let create = RecordedAction::from_action(&PlannedAction::create_link(old)).unwrap();
        locked
            .begin_directory_copy_operation(operation("create", ActionRole::CurrentCreate, create))
            .unwrap();
        locked
            .transition(|document| document.mark_file_running("legacy"))
            .unwrap();
        symlink(old_source.as_path(), target.as_path()).unwrap();
        locked
            .transition(|document| document.commit_file_success("legacy"))
            .unwrap();
        locked
            .transition(|document| document.close_operation())
            .unwrap();

        let known = locked.document().file_known().unwrap();
        let known_trees = locked.document().directory_copy_known().unwrap();
        assert_eq!(known_trees.len(), usize::from(from_known));
        let replace = RecordedAction::replace_link(
            &PlannedAction::replace_link(replacement, known.get(&id).unwrap().clone()).unwrap(),
            temporary.clone(),
        )
        .unwrap();
        locked
            .begin_directory_copy_operation(operation(
                "replace",
                ActionRole::CurrentChange,
                replace,
            ))
            .unwrap();
        locked
            .transition(|document| document.mark_file_running("earlier"))
            .unwrap();
        let earlier_path = root.join("home/earlier");
        symlink(old_source.as_path(), &earlier_path).unwrap();
        locked
            .transition(|document| document.commit_file_success("earlier"))
            .unwrap();
        let known = locked.document().file_known().unwrap();
        locked
            .transition(|document| document.mark_file_running("legacy"))
            .unwrap();
        symlink(new_source.as_path(), temporary.as_path()).unwrap();
        drop(locked);

        let mut approvals = ApprovalSet::new(&[]);
        let prepared = begin_candidate_task_apply(&request, &mut |_| {}).unwrap();
        let required = prepared
            .required
            .iter()
            .map(|entry| entry.approval.clone())
            .collect::<Vec<_>>();
        approvals.grant(&required, ApprovalChoice::Once);
        use crate::inspection::path_claims::ClaimIssueKind;
        drop(prepared);
        for unavailable_context in [true, false] {
            let mut prepared = begin_candidate_task_apply(&request, &mut |_| {}).unwrap();
            if unavailable_context {
                assert!(prepared.claims.take().is_some());
            }
            let mut conflicts = Vec::new();
            let result = recover_candidate_mixed_operation(
                &request,
                prepared,
                &approvals,
                &mut |_| {},
                &mut |_, _, _| panic!("recovery launched a current Task observe"),
                &mut |issue| {
                    conflicts.push((issue.file.path.clone(), issue.other.clone(), issue.kind))
                },
                &mut |issue| panic!("{issue}"),
            );
            assert!(matches!(
                result,
                Err(TaskApplyPreparationError::Unresolved(_))
            ));
            let (other, kind) = if unavailable_context {
                (
                    temporary.as_path().to_path_buf(),
                    ClaimIssueKind::Unavailable,
                )
            } else if from_known {
                (known_target.clone(), ClaimIssueKind::Unavailable)
            } else {
                (temporary.as_path().to_path_buf(), ClaimIssueKind::Overlap)
            };
            assert_eq!(conflicts, vec![(temporary.clone(), other, kind)]);
            let stored = TaskStateDocument::load(state).unwrap();
            assert_eq!(stored.file_known().unwrap(), known);
            let operation = stored.operation().unwrap();
            assert_eq!(
                operation.file_action("earlier").unwrap().unwrap().status(),
                ActionStatus::Succeeded
            );
            assert_eq!(
                operation
                    .action_summaries()
                    .unwrap()
                    .into_iter()
                    .find(|action| action.id == "pending")
                    .unwrap()
                    .skip_reason,
                Some(crate::state::task_document::TaskSkipReason::GlobalAbort {
                    initiating_action_id: "legacy".into(),
                })
            );
            assert!(!root.join("home/pending").exists());
            assert_eq!(fs::read_link(&earlier_path).unwrap(), old_source.as_path());
        }
        assert_eq!(
            fs::read_link(temporary.as_path()).unwrap(),
            new_source.as_path()
        );
        assert_eq!(
            fs::read_link(target.as_path()).unwrap(),
            old_source.as_path()
        );

        if from_known {
            // An operator can preserve the blocked entry and safely vacate the recorded name.
            fs::rename(temporary.as_path(), root.join("held-link")).unwrap();
        } else {
            let text = fs::read_to_string(&profile)
                .unwrap()
                .replace("target: ~/tree", "target: ~/other-tree");
            fs::write(&profile, text).unwrap();
        }
        let mut next = begin_candidate_task_apply(&request, &mut |_| {}).unwrap();
        if from_known {
            assert!(next.claims.take().is_some());
        }
        let mut cleaned = Vec::new();
        let locked = recover_candidate_mixed_operation(
            &request,
            next,
            &approvals,
            &mut |report| {
                cleaned.extend(report.effects.iter().map(|effect| effect.temporary_cleaned))
            },
            &mut |_, _, _| panic!("recovery launched a current Task observe"),
            &mut |issue| panic!("{issue:?}"),
            &mut |issue| panic!("{issue}"),
        )
        .unwrap();
        assert!(locked.document().operation().is_none());
        assert_eq!(cleaned, vec![!from_known]);
        assert!(fs::symlink_metadata(temporary.as_path()).is_err());
        assert_eq!(
            fs::read_link(target.as_path()).unwrap(),
            old_source.as_path()
        );
        assert_eq!(locked.document().file_known().unwrap(), known);
        assert_eq!(
            locked.document().directory_copy_known().unwrap(),
            known_trees
        );
        if from_known {
            assert_eq!(
                fs::read(root.join("held-parent/tree/item")).unwrap(),
                b"managed tree"
            );
            assert_eq!(
                fs::read_link(root.join("held-link")).unwrap(),
                new_source.as_path()
            );
        }
    }

    #[test]
    fn task_apply_keeps_recovered_known_when_parameter_resolution_fails() {
        use crate::application::queries::{DeclarationRequest, QueryError};
        use crate::inspection::task_approval::ApprovalChoice;
        use crate::resolver::{ResolverContext, ResolverError};
        use std::fs;

        let workspace = Fixture::new();
        let root = workspace.path();
        let (mut action, graph, old_launch_marker) = fixture(root);
        let state = ResolvedPath::new(root.join("state")).unwrap();
        let manifest = manifest_for(state.as_path(), &action).unwrap();
        action.mark_running().unwrap();
        action.mark_launch_attempted().unwrap();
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
        let expected_known = action.clone().commit_success().unwrap().unwrap();
        let operation = TaskOperationDocument::new(
            "verified-prior-run".into(),
            format!("sha256:{}", "0".repeat(64)),
            BTreeMap::from([(action.resource_id.clone(), action)]),
            graph,
        );
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        locked
            .transition(|document| document.set_operation(operation))
            .unwrap();
        assert!(locked.document().task_known("base/job").is_none());
        drop(locked);

        let home = root.join("home");
        let profiles = root.join("profiles");
        let config = root.join("config.yaml");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&profiles).unwrap();
        fs::write(
            &config,
            "schema_version: 2\ndefault_profile: base\nprofile_discovery: { paths: [profiles] }\nstores: {}\n",
        )
        .unwrap();
        let root_profile = profiles.join("base.yaml");
        let profile = |value| {
            format!(
                "schema_version: 10\nid: base\nincludes: [{{ id: tool, with: {{ value: {value} }} }}]\nresources: {{}}\n"
            )
        };
        fs::write(&root_profile, profile("valid")).unwrap();
        fs::write(
            profiles.join("tool.yaml"),
            "\
schema_version: 10
id: tool
parameters: { value: string }
resources:
  job:
    type: task
    properties:
      persistent: true
      observe:
        working_directory: '~/'
        run:
          process:
            executable: /bin/sh
            arguments: ['-c', 'printf observed > observe-marker; exit 1', observe, { parameter: value }]
      apply:
        working_directory: '~/'
        run:
          process:
            executable: /bin/sh
            arguments: ['-c', 'printf applied > apply-marker']
",
        )
        .unwrap();
        let request = DeclarationRequest {
            context: ResolverContext::new(
                home.clone(),
                root.join("runtime/loadout.yaml"),
                config,
                state.as_path().to_path_buf(),
            )
            .unwrap(),
            root: None,
        };
        let (locked, prepared) = begin_task_apply(&request, &mut |_| {}).unwrap();
        let mut approvals = ApprovalSet::new(&[]);
        let required = prepared
            .required
            .iter()
            .map(|entry| entry.approval.clone())
            .collect::<Vec<_>>();
        assert!(
            required
                .iter()
                .any(|approval| approval.resource_id() == "base/tool/job")
        );
        approvals.grant(&required, ApprovalChoice::Once);
        let mut recovered_snapshot = None;
        let result = recover_and_plan_task_apply(
            &request,
            locked,
            prepared,
            &approvals,
            |id| {
                assert_eq!(id, "verified-prior-run");
                assert!(recovered_snapshot.is_none());
                let recovered = TaskStateDocument::load(&state).unwrap();
                assert!(recovered.operation().is_none());
                assert_eq!(recovered.task_known("base/job"), Some(&expected_known));
                recovered_snapshot = Some(recovered.snapshot_bytes().unwrap());
                fs::write(&root_profile, profile("true")).unwrap();
            },
            &mut |_, _, _| panic!("unexpected observation for invalid fresh plan"),
        );
        assert!(matches!(
            result,
            Err(TaskApplyPreparationError::Query(QueryError::Resolution(
                ResolverError::InvalidParameterBinding {
                    defining_profile, instance, parameter, ..
                }
            ))) if defining_profile == "tool" && instance == "base/tool" && parameter == "value"
        ));
        let after = TaskStateDocument::load(&state).unwrap();
        assert_eq!(after.snapshot_bytes().unwrap(), recovered_snapshot.unwrap());
        assert!(!old_launch_marker.exists());
        assert!(!home.join("observe-marker").exists());
        assert!(!home.join("apply-marker").exists());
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
        use crate::executor::task::{TaskOutput, TaskOutputPrefix, TaskRunOutcome};

        for timeout in [false, true] {
            let root = Fixture::new();
            let state_path = root.path().join("state");
            let log = root.path().join("launches");
            let (action, graph) = command_action(
                root.path(),
                format!("printf 'x\\n' >> '{}'; exit 7", log.display()),
                15,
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
            if timeout {
                let empty = TaskOutputPrefix {
                    bytes: Vec::new(),
                    truncated: false,
                };
                backend.process_outcome_for_test = Some(TaskRunOutcome::Timeout {
                    output: TaskOutput {
                        stdout: empty.clone(),
                        stderr: empty,
                    },
                });
            }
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
            if timeout {
                assert!(!log.exists());
            } else {
                assert_eq!(std::fs::read_to_string(&log).unwrap(), "x\n");
            }
            let reopened =
                TaskLockedDocument::open(ResolvedPath::new(&state_path).unwrap()).unwrap();
            let action = reopened
                .document()
                .operation()
                .unwrap()
                .task_action("base/job")
                .unwrap();
            assert_eq!(action.status, TaskActionStatusRecord::Uncertain);
            assert!(action.launch_attempted);
            assert!(action.verified_outcome.is_none());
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
                executable: "/usr/bin/true".into(),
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
        assert_eq!(reopened.document().operation().unwrap().schedule().len(), 2);
        drop(reopened);
        state["active_operation"]["actions"]["base/job"]["status"] = serde_json::json!("running");
        std::fs::write(&file, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(TaskLockedDocument::open(ResolvedPath::new(&state_path).unwrap()).is_err());
        state["active_operation"]["actions"]["base/job"]["status"] = serde_json::json!("pending");
        state["active_operation"]["graph"]["direct_edges"] = serde_json::json!([]);
        state["active_operation"]["graph"]["barriers"] = serde_json::json!([{
            "id": "stage/base/one", "after": [], "input": ["a0"],
            "output": ["base/job"], "provenance": ["base/job"]
        }]);
        std::fs::write(&file, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(TaskLockedDocument::open(ResolvedPath::new(&state_path).unwrap()).is_ok());
        state["active_operation"]["actions"]["base/job"]["status"] = serde_json::json!("running");
        std::fs::write(&file, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(TaskLockedDocument::open(ResolvedPath::new(&state_path).unwrap()).is_err());
        state["active_operation"]["actions"]["base/job"]["status"] = serde_json::json!("pending");
        state["active_operation"]["graph"]["barriers"] = serde_json::json!([]);
        state["active_operation"]["graph"]["direct_edges"] =
            serde_json::json!([{"from":"a0","to":"base/job","origin":"depends_on"}]);
        state["active_operation"]["actions"]["a0"]["status"] = serde_json::json!("succeeded");
        std::fs::write(&file, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(TaskLockedDocument::open(ResolvedPath::new(&state_path).unwrap()).is_err());
        state["active_operation"]["actions"]["a0"]["status"] = serde_json::json!("running");
        std::fs::write(&file, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(
            !recover_active_mixed_operation(
                ResolvedPath::new(&state_path).unwrap(),
                root.path(),
                ApprovalSet::new(&[]),
            )
            .unwrap()
        );
        let recovered = TaskStateDocument::load(&ResolvedPath::new(&state_path).unwrap()).unwrap();
        assert!(recovered.operation().is_none());
        assert!(recovered.file_known().unwrap().resources().next().is_none());
        assert!(recovered.task_known("base/job").is_none());
        assert!(!target.exists());
    }

    #[test]
    fn mixed_recovery_commits_file_and_a_durable_task_outcome() {
        use crate::domain::file_link::ResolvedFileLink;
        use crate::domain::plan::PlannedAction;
        use crate::state::operation::{ActionStatus, RecordedAction};
        let root = Fixture::new();
        let (task, mut graph, marker) = fixture(root.path());
        let file_id = FullyQualifiedResourceId::parse("base/config").unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        let file = RecordedAction::from_action(&PlannedAction::create_link(
            ResolvedFileLink::new(
                file_id.clone(),
                ResolvedPath::new(&source).unwrap(),
                ResolvedPath::new(&target).unwrap(),
            )
            .unwrap(),
        ))
        .unwrap();
        graph.actions.insert(
            0,
            GraphAction {
                id: "a0".into(),
                resource_id: file_id.clone(),
                role: ActionRole::CurrentCreate,
                topology_authority: TopologyAuthority::default(),
                topology_delta: TopologyDelta::default(),
            },
        );
        graph.schedule.insert(0, "a0".into());
        let operation = TaskOperationDocument::new_mixed(
            "mixed-file-success".into(),
            format!("sha256:{}", "0".repeat(64)),
            BTreeMap::from([("a0".into(), file)]),
            BTreeMap::from([("base/job".into(), task)]),
            graph,
        )
        .unwrap();
        let state = ResolvedPath::new(root.path().join("state")).unwrap();
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        locked
            .transition(|document| document.set_operation(operation))
            .unwrap();
        locked
            .transition(|document| document.mark_file_running("a0"))
            .unwrap();
        assert_eq!(
            locked
                .document()
                .operation()
                .unwrap()
                .file_action("a0")
                .unwrap()
                .unwrap()
                .status(),
            ActionStatus::Running
        );
        std::fs::write(&source, "fixture").unwrap();
        std::os::unix::fs::symlink(&source, &target).unwrap();
        drop(locked);
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        assert_eq!(
            locked
                .document()
                .operation()
                .unwrap()
                .file_action("a0")
                .unwrap()
                .unwrap()
                .status(),
            ActionStatus::Running
        );
        locked
            .transition(|document| document.commit_file_success("a0"))
            .unwrap();
        assert!(
            locked
                .document()
                .file_known()
                .unwrap()
                .get_variant(&file_id)
                .is_some()
        );
        assert_eq!(
            locked
                .document()
                .operation()
                .unwrap()
                .file_action("a0")
                .unwrap()
                .unwrap()
                .status(),
            ActionStatus::Succeeded
        );
        assert_eq!(
            locked
                .document()
                .operation()
                .unwrap()
                .task_action("base/job")
                .unwrap()
                .status,
            TaskActionStatusRecord::Pending
        );
        drop(locked);
        let mut reopened = TaskLockedDocument::open(state.clone()).unwrap();
        assert!(
            reopened
                .document()
                .file_known()
                .unwrap()
                .get_variant(&file_id)
                .is_some()
        );
        let action = reopened
            .document()
            .operation()
            .unwrap()
            .task_action("base/job")
            .unwrap();
        let manifest = manifest_for(state.as_path(), action).unwrap();
        reopened
            .transition(|document| {
                let action = document
                    .operation_mut()
                    .unwrap()
                    .task_action_mut("base/job")
                    .unwrap();
                action.mark_running().unwrap();
                action.mark_launch_attempted().unwrap();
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
                Ok(())
            })
            .unwrap();
        drop(reopened);
        assert!(
            !recover_active_mixed_operation(state.clone(), root.path(), ApprovalSet::new(&[]))
                .unwrap()
        );
        let final_state = TaskStateDocument::load(&state).unwrap();
        assert!(final_state.operation().is_none());
        assert!(
            final_state
                .file_known()
                .unwrap()
                .get_variant(&file_id)
                .is_some()
        );
        assert!(final_state.task_known("base/job").is_some());
        assert!(!marker.exists());
    }

    #[test]
    fn mixed_state_writer_file_failure_skips_pending_task_and_closes() {
        use crate::domain::file_link::ResolvedFileLink;
        use crate::domain::plan::PlannedAction;
        use crate::state::operation::{ActionStatus, RecordedAction};
        let root = Fixture::new();
        let (task, mut graph, marker) = fixture(root.path());
        let file_id = FullyQualifiedResourceId::parse("base/config").unwrap();
        let file = RecordedAction::from_action(&PlannedAction::create_link(
            ResolvedFileLink::new(
                file_id,
                ResolvedPath::new(root.path().join("source")).unwrap(),
                ResolvedPath::new(root.path().join("target")).unwrap(),
            )
            .unwrap(),
        ))
        .unwrap();
        graph.actions.insert(
            0,
            GraphAction {
                id: "a0".into(),
                resource_id: FullyQualifiedResourceId::parse("base/config").unwrap(),
                role: ActionRole::CurrentCreate,
                topology_authority: TopologyAuthority::default(),
                topology_delta: TopologyDelta::default(),
            },
        );
        graph.schedule.insert(0, "a0".into());
        graph.direct_edges.push(GraphDirectEdge {
            from: "a0".into(),
            to: "base/job".into(),
            origin: "depends_on",
        });
        let operation = TaskOperationDocument::new_mixed(
            "mixed-file-failure".into(),
            format!("sha256:{}", "0".repeat(64)),
            BTreeMap::from([("a0".into(), file)]),
            BTreeMap::from([("base/job".into(), task)]),
            graph,
        )
        .unwrap();
        let state = ResolvedPath::new(root.path().join("state")).unwrap();
        let mut locked = TaskLockedDocument::open(state.clone()).unwrap();
        locked
            .transition(|document| document.set_operation(operation))
            .unwrap();
        locked
            .transition(|document| document.mark_file_running("a0"))
            .unwrap();
        locked
            .transition(|document| document.mark_file_without_known("a0", ActionStatus::Failed))
            .unwrap();
        locked
            .transition(|document| {
                document
                    .operation_mut()
                    .unwrap()
                    .skip_pending_after_action("a0")
            })
            .unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(state.as_path().join("state.json")).unwrap())
                .unwrap();
        assert_eq!(
            value["active_operation"]["skip_reasons"]["base/job"]["kind"],
            "dependency"
        );
        assert_eq!(
            locked
                .document()
                .operation()
                .unwrap()
                .task_action("base/job")
                .unwrap()
                .status,
            TaskActionStatusRecord::Skipped
        );
        assert!(!marker.exists());
        locked
            .transition(|document| document.close_operation())
            .unwrap();
        assert!(locked.document().operation().is_none());
        assert!(
            locked
                .document()
                .file_known()
                .unwrap()
                .resources()
                .next()
                .is_none()
        );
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
                executable: "/usr/bin/true".into(),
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
