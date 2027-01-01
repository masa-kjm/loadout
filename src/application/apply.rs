//! Whole-Plan application coordination and recorded-fact recovery.

use std::fmt;

use crate::domain::actual::TargetObservation;
use crate::domain::file_link::LinkTarget;
use crate::domain::hashes::{CanonicalHashError, desired_hash};
use crate::domain::ids::FullyQualifiedResourceId;
#[cfg(test)]
use crate::domain::paths::ResolvedPath;
use crate::domain::plan::{
    ActionKind, Plan, PlannedAction, PlannedResourceAction, TargetCondition,
};
use crate::executor::file_copy::{CopyPreflightError, FileCopyExecutor};
use crate::executor::file_link::{
    CreateLinkExecutionError, FileLinkExecutor, ForgetMissingExecutionError,
    RelocateLinkExecutionError, RemoveLinkExecutionError, ReplaceLinkExecutionError,
};
use crate::inspection::file_link::{FileLinkInspector, TargetInspectionError};
#[allow(unused_imports)]
use crate::planner::plan;
#[cfg(test)]
use crate::resolver::ResolvedApplyInput;
use crate::state::operation::{ActionId, ActionStatus, RecordedAction};
use crate::state::repository::{
    CommitFailureEffect, LockedStateRepository, OperationOutcome, StateRepository,
    StateRepositoryError,
};

use super::queries::PlanReport;

/// Failure stage is independent of error type (notably recovery vs execution uncertainty).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ApplyStage {
    LockAndState,
    Recovery,
    Resolution,
    Planning,
    Preflight,
    OperationCreation,
    Execution,
    Closure,
}

#[derive(Debug)]
pub(crate) enum ApplyFailureCause {
    Lifecycle(ApplyError),
    Input(super::queries::QueryError),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ApplyAction {
    pub(crate) action_id: Option<ActionId>,
    pub(crate) resource_id: FullyQualifiedResourceId,
    pub(crate) kind: ActionKind,
}

#[derive(Debug)]
pub(crate) struct ApplyFailure {
    pub(crate) stage: ApplyStage,
    pub(crate) cause: ApplyFailureCause,
    pub(crate) affected_action: Option<ApplyAction>,
    /// None means locking/loading failed, not that no operation exists.
    pub(crate) operation: Option<OperationOutcome>,
    /// Qualifies the recorded statuses; replacement alone is not durable success.
    pub(crate) commit_failure: Option<CommitFailureEffect>,
    /// Only actions whose success commit returned successfully.
    pub(crate) committed: Vec<FullyQualifiedResourceId>,
    pub(crate) plan: Option<PlanReport>,
    pub(crate) recovery: Option<RecoveryReport>,
}

#[derive(Clone, Debug)]
pub(crate) struct RecoveryReport {
    pub(crate) operation_id: String,
    pub(crate) effects: Vec<RecoveryEffect>,
}

#[derive(Clone, Debug)]
pub(crate) struct RecoveryEffect {
    pub(crate) action_id: ActionId,
    pub(crate) resource_id: FullyQualifiedResourceId,
    pub(crate) from: ActionStatus,
    pub(crate) to: ActionStatus,
    pub(crate) temporary_cleaned: bool,
    pub(crate) cleanup_issue: Option<crate::inspection::path_claims::ClaimIssue>,
}

#[derive(Debug)]
pub(crate) enum ApplyReport {
    Applied {
        plan: Plan,
        committed: Vec<FullyQualifiedResourceId>,
        recovery: Option<RecoveryReport>,
    },
    Blocked {
        plan: Plan,
        resources: Vec<crate::domain::desired::ResolvedResourceOrchestration>,
        recovery: Option<RecoveryReport>,
    },
    Declined {
        plan: Plan,
        recovery: Option<RecoveryReport>,
    },
}

/// Accepts declaration selection; no portable declaration is read before recovery.
pub(crate) fn apply_request(
    request: &super::queries::DeclarationRequest,
    confirm: impl FnOnce(&Plan) -> bool,
) -> Result<ApplyReport, Box<ApplyFailure>> {
    apply_request_with_hooks(request, confirm, |_, _| {})
}

/// File-only entry point for the coordinated schema-8 cutover.
#[allow(dead_code)]
pub(crate) fn apply_directory_copy_candidate(
    request: &super::queries::DeclarationRequest,
    confirm: impl FnOnce(&Plan, &[crate::domain::desired::ResolvedResourceOrchestration]) -> bool,
    report_recovery: &mut dyn FnMut(&super::task_backend::MixedRecoveryReport),
    report_cleanup_issue: &mut dyn FnMut(&crate::inspection::path_claims::ClaimIssue),
    report_tree_issue: &mut dyn FnMut(&str),
) -> Result<CandidateFileApply, CandidateFileApplyError> {
    use super::{directory_copy, task_backend};
    use crate::inspection::task_approval::ApprovalSet;

    let locked = directory_copy::lock_candidate_apply(request, false)
        .map_err(CandidateFileApplyError::Preparation)?;
    if locked.document().contains_task_history() {
        return Err(CandidateFileApplyError::Preparation(
            task_backend::TaskApplyPreparationError::Lock(
                crate::state::task_document::TaskDocumentError::Invalid(
                    "recorded Task state requires Task-aware apply",
                ),
            ),
        ));
    }
    let prepared = task_backend::prepare_candidate_mixed_recovery(request, locked, false)
        .map_err(CandidateFileApplyError::Input)?;
    let approvals = ApprovalSet::new(&[]);
    let locked = task_backend::recover_candidate_mixed_operation(
        request,
        prepared,
        &approvals,
        report_recovery,
        &mut |_, _, _| {},
        report_cleanup_issue,
        report_tree_issue,
    )
    .map_err(CandidateFileApplyError::Preparation)?;
    let candidate = directory_copy::resolve_fresh_candidate(request, false)
        .map_err(CandidateFileApplyError::Input)?;
    let known = locked
        .document()
        .file_known()
        .map_err(super::queries::QueryError::TaskState)
        .map_err(CandidateFileApplyError::Input)?;
    let known_trees = locked
        .document()
        .directory_copy_known()
        .map_err(super::queries::QueryError::TaskState)
        .map_err(CandidateFileApplyError::Input)?;
    let candidate_plan =
        directory_copy::plan_candidate(&candidate, &known, &known_trees, &[], || {
            let (actual, directory_actual) = directory_copy::observe_existing_files(
                candidate.existing.desired(),
                &known,
                request.context.home_directory().as_path(),
            )?;
            Ok((
                actual,
                directory_actual,
                crate::domain::task::TaskActualState::default(),
            ))
        })
        .map_err(CandidateFileApplyError::Input)?;
    let plan = candidate_plan.plan.clone();
    let resources = candidate.existing.desired().orchestration().resources();
    let outcome = if plan.is_executable() {
        Some(
            task_backend::execute_candidate_mixed_plan(
                &request.context,
                locked,
                &candidate,
                candidate_plan,
                approvals,
                || confirm(&plan, resources),
                &mut |_, _, _| {},
                |_, _| {},
                report_tree_issue,
            )
            .map_err(|error| {
                CandidateFileApplyError::Execution(Box::new(CandidateExecutionFailure {
                    error,
                    plan: plan.clone(),
                    resources: resources.to_vec(),
                }))
            })?,
        )
    } else {
        None
    };
    Ok(CandidateFileApply {
        plan,
        resources: resources.to_vec(),
        outcome,
    })
}

#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct CandidateFileApply {
    pub(crate) plan: Plan,
    pub(crate) resources: Vec<crate::domain::desired::ResolvedResourceOrchestration>,
    /// A blocked plan has no execution outcome.
    pub(crate) outcome: Option<super::task_backend::MixedApplyOutcome>,
}

#[allow(dead_code)]
#[derive(Debug)]
pub(crate) enum CandidateFileApplyError {
    Input(super::queries::QueryError),
    Preparation(super::task_backend::TaskApplyPreparationError),
    Execution(Box<CandidateExecutionFailure>),
}

#[derive(Debug)]
pub(crate) struct CandidateExecutionFailure {
    pub(crate) error: super::task_backend::MixedApplyError,
    pub(crate) plan: Plan,
    pub(crate) resources: Vec<crate::domain::desired::ResolvedResourceOrchestration>,
}

/// Presents the exact resolved ordering facts belonging to the confirmed Plan.
pub(crate) fn apply_request_with_desired(
    request: &super::queries::DeclarationRequest,
    confirm: impl FnOnce(&Plan, &crate::domain::desired::ResolvedDesired) -> bool,
) -> Result<ApplyReport, Box<ApplyFailure>> {
    apply_request_with_hooks_and_after_planning(request, confirm, |_| {}, |_, _| {})
}

#[allow(clippy::result_large_err)] // The closure error is immediately converted into the public boxed ApplyFailure.
fn apply_request_with_hooks(
    request: &super::queries::DeclarationRequest,
    confirm: impl FnOnce(&Plan) -> bool,
    after_running: impl FnMut(usize, &mut LockedStateRepository),
) -> Result<ApplyReport, Box<ApplyFailure>> {
    apply_request_with_hooks_and_after_planning(
        request,
        |plan, _| confirm(plan),
        |_| {},
        after_running,
    )
}

#[cfg(test)]
fn apply_request_with_after_planning_hook(
    request: &super::queries::DeclarationRequest,
    confirm: impl FnOnce(&Plan) -> bool,
    after_planning: impl FnOnce(&Plan),
) -> Result<ApplyReport, Box<ApplyFailure>> {
    apply_request_with_hooks_and_after_planning(
        request,
        |plan, _| confirm(plan),
        after_planning,
        |_, _| {},
    )
}

#[allow(clippy::result_large_err)] // The closure error is immediately converted into the public boxed ApplyFailure.
fn apply_request_with_hooks_and_after_planning(
    request: &super::queries::DeclarationRequest,
    confirm: impl FnOnce(&Plan, &crate::domain::desired::ResolvedDesired) -> bool,
    after_planning: impl FnOnce(&Plan),
    after_running: impl FnMut(usize, &mut LockedStateRepository),
) -> Result<ApplyReport, Box<ApplyFailure>> {
    let mut stage = ApplyStage::LockAndState;
    let mut visible_plan = None;
    let mut committed = Vec::new();
    let mut affected_action = None;
    let mut locked_session = None;
    let mut recovery = None;
    let result = (|| -> Result<ApplyReport, ApplyFailureCause> {
        let lifecycle = ApplyFailureCause::Lifecycle;
        let state_error = |error| lifecycle(ApplyError::State(error));
        // This is deliberately narrower than full resolution: it reads only the profile inventory and rejects non-current declarations before state creation, locking, recovery, or resource access.
        if let Err(error) = super::queries::validate_current_profile_schemas(request)
            && matches!(
                error,
                super::queries::QueryError::Resolution(
                    crate::resolver::ResolverError::InvalidProfileSchema { .. }
                        | crate::resolver::ResolverError::TaskNotEnabled { .. }
                )
            )
        {
            return Err(ApplyFailureCause::Input(error));
        }
        let repository = StateRepository::new(request.context.state_directory().clone());
        // A normal lifecycle path must reject an incompatible state before it can create or contend on the exclusive lock.
        // The locked acquisition revalidates the snapshot after locking.
        repository.load().map_err(state_error)?;
        locked_session = Some(repository.acquire_exclusive().map_err(state_error)?);
        let locked = locked_session
            .as_mut()
            .expect("exclusive session was acquired");
        stage = ApplyStage::Recovery;
        recovery = locked
            .state()
            .active_operation()
            .map(|operation| RecoveryReport {
                operation_id: operation.id().as_str().to_owned(),
                effects: Vec::new(),
            });
        if reconcile_active_operation_with_report(
            locked,
            request.context.home_directory().as_ref(),
            &mut affected_action,
            recovery.as_mut().map(|report| &mut report.effects),
        )
        .map_err(lifecycle)?
        {
            return Err(lifecycle(ApplyError::RecoveryRequired));
        }
        stage = ApplyStage::Resolution;
        let resolved =
            super::queries::resolve_request(request).map_err(ApplyFailureCause::Input)?;
        stage = ApplyStage::Planning;
        let inspector = FileLinkInspector::new(request.context.home_directory().as_ref())
            .map_err(|error| lifecycle(ApplyError::InitialInspection(error)))?;
        let actual = inspector
            .inspect(resolved.desired(), locked.state().known())
            .map_err(|error| lifecycle(ApplyError::InitialInspection(error)))?;
        let directory_actual = inspector
            .inspect_directory_links(resolved.desired(), locked.state().known())
            .map_err(|error| lifecycle(ApplyError::InitialInspection(error)))?;
        let fresh_plan = crate::planner::plan_with_directory_links(
            resolved.desired(),
            locked.state().known(),
            &actual,
            &directory_actual,
        );
        after_planning(&fresh_plan);
        if !fresh_plan.is_executable() {
            return Ok(ApplyReport::Blocked {
                plan: fresh_plan,
                resources: resolved.desired().orchestration().resources().to_vec(),
                recovery: recovery.clone(),
            });
        }
        visible_plan = Some(PlanReport {
            profile: resolved.desired().root_profile().clone(),
            plan: fresh_plan.clone(),
            phases: resolved.desired().orchestration().stages().to_vec(),
            resources: resolved.desired().orchestration().resources().to_vec(),
        });
        stage = ApplyStage::Preflight;
        let executor = FileLinkExecutor::new(request.context.home_directory().as_ref())
            .map_err(|error| lifecycle(ApplyError::InitialInspection(error)))?;
        let copy_executor = FileCopyExecutor::new(request.context.home_directory().as_ref())
            .map_err(|error| lifecycle(ApplyError::InitialInspection(error)))?;
        let directory_executor = crate::executor::directory_link::DirectoryLinkExecutor::new(
            request.context.home_directory().as_ref(),
        )
        .map_err(|error| lifecycle(ApplyError::InitialInspection(error)))?;
        for action in fresh_plan.resource_actions() {
            affected_action = Some(ApplyAction {
                action_id: None,
                resource_id: action.resource_id().clone(),
                kind: action.kind(),
            });
            super::dispatch::preflight(
                &executor,
                &copy_executor,
                &directory_executor,
                action,
                &resolved,
            )
            .map_err(lifecycle)?;
        }
        affected_action = None;
        locked
            .preflight_writable()
            .map_err(|error| lifecycle(ApplyError::StatePreflight(error)))?;
        let hash = desired_hash(resolved.desired())
            .map_err(|error| lifecycle(ApplyError::DesiredHash(error)))?;
        if !confirm(&fresh_plan, resolved.desired()) {
            return Ok(ApplyReport::Declined {
                plan: fresh_plan,
                recovery: recovery.clone(),
            });
        }
        // Noop is a report, without an executor phase or a Known transition.
        let resource_actions = fresh_plan
            .resource_actions()
            .iter()
            .filter(|action| action.kind() != ActionKind::Noop)
            .cloned()
            .collect::<Vec<_>>();
        if !resource_actions.is_empty() {
            stage = ApplyStage::OperationCreation;
            let ids = if let Some(graph) = fresh_plan.graph() {
                locked
                    .begin_resource_actions_with_graph(hash, &resource_actions, graph.clone())
                    .map_err(state_error)?
            } else {
                locked
                    .begin_resource_actions(hash, &resource_actions)
                    .map_err(state_error)?
            };
            stage = ApplyStage::Execution;
            execute_resource_actions(
                locked,
                request.context.home_directory().as_ref(),
                &resource_actions,
                &ids,
                &mut committed,
                &mut affected_action,
                after_running,
                |action, recorded, locked, action_id| {
                    super::dispatch::execute(
                        &executor,
                        &copy_executor, &directory_executor,
                        action,
                        recorded,
                        &resolved,
                        &mut |progress| match progress {
                            crate::executor::file_copy::CopyExecutionProgress::TemporaryStaged => locked
                                .mark_temporary_staged(action_id)
                                .map_err(std::io::Error::other),
                            crate::executor::file_copy::CopyExecutionProgress::PublicationAttempted => locked
                                .mark_publication_attempted(action_id)
                                .map_err(std::io::Error::other),
                        },
                    )
                },
            )
            .map_err(lifecycle)?;
            stage = ApplyStage::Closure;
            locked.close_finished_operation().map_err(state_error)?;
        }
        Ok(ApplyReport::Applied {
            plan: fresh_plan,
            committed: committed.clone(),
            recovery: recovery.clone(),
        })
    })();
    result.map_err(|cause| {
        // Capture repository-owned facts while the exclusive session still lives.
        let operation = locked_session
            .as_ref()
            .map(LockedStateRepository::operation_outcome);
        let commit_failure = match &cause {
            ApplyFailureCause::Lifecycle(ApplyError::State(StateRepositoryError::Commit(
                error,
            ))) => Some(error.effect()),
            _ => None,
        };
        Box::new(ApplyFailure {
            stage,
            cause,
            affected_action,
            operation,
            commit_failure,
            committed,
            plan: visible_plan,
            recovery,
        })
    })
}

/// Dry run deliberately shares only the read-only planning path.
pub(crate) fn dry_run(
    request: &super::queries::DeclarationRequest,
) -> Result<super::queries::PlanReport, super::queries::QueryError> {
    super::queries::plan_request(request)
}

#[allow(clippy::too_many_arguments)] // The shared coordinator owns the complete recorded-action lifecycle boundary.
fn execute_resource_actions(
    locked: &mut LockedStateRepository,
    home_directory: &std::path::Path,
    actions: &[PlannedResourceAction],
    ids: &[crate::state::operation::ActionId],
    committed: &mut Vec<FullyQualifiedResourceId>,
    affected_action: &mut Option<ApplyAction>,
    mut after_running: impl FnMut(usize, &mut LockedStateRepository),
    mut execute: impl FnMut(
        &PlannedResourceAction,
        &RecordedAction,
        &mut LockedStateRepository,
        &crate::state::operation::ActionId,
    ) -> Result<(), super::dispatch::ResourceExecutionError>,
) -> Result<(), ApplyError> {
    let schedule = locked
        .state()
        .active_operation()
        .expect("complete operation was persisted before execution")
        .schedule()
        .to_vec();
    let scheduled_indexes = schedule
        .iter()
        .map(|scheduled| {
            ids.iter()
                .position(|id| id == scheduled)
                .expect("operation schedule is a validated action-ID permutation")
        })
        .collect::<Vec<_>>();
    for (index, action_index) in scheduled_indexes.into_iter().enumerate() {
        let action = &actions[action_index];
        let id = &ids[action_index];
        *affected_action = Some(ApplyAction {
            action_id: Some(id.clone()),
            resource_id: action.resource_id().clone(),
            kind: action.kind(),
        });
        locked.mark_running(id).map_err(ApplyError::State)?;
        after_running(index, locked);
        let recorded = locked
            .state()
            .active_operation()
            .and_then(|op| op.action(id))
            .expect("complete operation was persisted before execution")
            .clone();
        let execution = execute(action, &recorded, locked, id);
        let classification = match &execution {
            Ok(()) => ExecutionClassification::Succeeded,
            Err(error) => classify_resource_execution_error(home_directory, &recorded, error),
        };
        match classification {
            ExecutionClassification::Succeeded => {
                // A commit error stops immediately: the durable record, not an in-memory guess, determines recovery on the next invocation.
                locked.commit_succeeded(id).map_err(ApplyError::State)?;
                committed.push(action.resource_id().clone());
            }
            ExecutionClassification::Failed | ExecutionClassification::Uncertain => {
                let status = if classification == ExecutionClassification::Failed {
                    ActionStatus::Failed
                } else {
                    ActionStatus::Uncertain
                };
                locked
                    .mark_without_known(id, status)
                    .map_err(ApplyError::State)?;
                let failed_action = affected_action.clone();
                for pending_index in schedule[index + 1..].iter().map(|scheduled| {
                    ids.iter()
                        .position(|id| id == scheduled)
                        .expect("validated schedule")
                }) {
                    let pending = &ids[pending_index];
                    let action = &actions[pending_index];
                    *affected_action = Some(ApplyAction {
                        action_id: Some(pending.clone()),
                        resource_id: action.resource_id().clone(),
                        kind: action.kind(),
                    });
                    let reason = locked
                        .state()
                        .active_operation()
                        .expect("complete operation was persisted before execution")
                        .abort_skip_reason(id, pending)
                        .map_err(|error| {
                            ApplyError::State(StateRepositoryError::Operation(error))
                        })?;
                    locked
                        .mark_skipped(pending, reason)
                        .map_err(ApplyError::State)?;
                }
                *affected_action = failed_action;
                if classification == ExecutionClassification::Failed {
                    locked
                        .close_finished_operation()
                        .map_err(ApplyError::State)?;
                }
                return execution.map_err(ApplyError::ResourceExecution);
            }
        }
    }
    *affected_action = None;
    Ok(())
}

/// Coordinates a confirmed non-dry-run apply for one home and state directory.
#[cfg(test)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ApplyCoordinator {
    home_directory: ResolvedPath,
    state_repository: StateRepository,
    #[cfg(test)]
    force_capability_failure: bool,
    #[cfg(test)]
    force_capability_success: bool,
}

#[cfg(test)]
impl ApplyCoordinator {
    /// Binds resolved machine paths without inspecting targets or writing state.
    pub(crate) fn new(home_directory: ResolvedPath, state_directory: ResolvedPath) -> Self {
        Self {
            home_directory,
            state_repository: StateRepository::new(state_directory),
            #[cfg(test)]
            force_capability_failure: false,
            #[cfg(test)]
            force_capability_success: false,
        }
    }

    /// Executes one Slice 4 create plan from fresh state.
    ///
    /// The caller supplies the resolver's canonical Desired and source proofs.
    /// This coordinator neither parses declarations nor chooses a resource action: it asks the pure planner for a fresh plan and invokes only the selected `create_link` action. It invokes `confirm` only after successful preflight and before it writes an operation record.
    pub(crate) fn apply_create_link<F>(
        &self,
        resolved: &ResolvedApplyInput,
        confirm: F,
    ) -> Result<CreateLinkApplyResult, ApplyError>
    where
        F: FnOnce(&Plan) -> bool,
    {
        self.apply_with_hooks(resolved, confirm, |_| {})
    }

    /// Executes one Slice 5 stale-resource plan from fresh state.
    ///
    /// The planner decides whether the stale record requires a link-entry removal or a state-only forget. This coordinator only preflights and executes that selected single action.
    pub(crate) fn apply_stale_link<F>(
        &self,
        resolved: &ResolvedApplyInput,
        confirm: F,
    ) -> Result<StaleLinkApplyResult, ApplyError>
    where
        F: FnOnce(&Plan) -> bool,
    {
        self.apply_stale_with_hooks(resolved, confirm, |_| {})
    }

    /// Executes one same-target, source-changing managed replacement.
    pub(crate) fn apply_replace_link<F>(
        &self,
        resolved: &ResolvedApplyInput,
        confirm: F,
    ) -> Result<ReplaceLinkApplyResult, ApplyError>
    where
        F: FnOnce(&Plan) -> bool,
    {
        self.apply_replace_link_with_hooks(resolved, confirm, |_| {})
    }

    fn apply_replace_link_with_hooks<F, H>(
        &self,
        resolved: &ResolvedApplyInput,
        confirm: F,
        after_running: H,
    ) -> Result<ReplaceLinkApplyResult, ApplyError>
    where
        F: FnOnce(&Plan) -> bool,
        H: FnOnce(&mut LockedStateRepository),
    {
        let result = self.apply_single_action(resolved, confirm, after_running, |plan| {
            let action = require_single_replace_action(plan)?.clone();
            let source = resolved
                .verified_sources()
                .get(action.resource_id())
                .ok_or_else(|| ApplyError::MissingVerifiedSource {
                    resource_id: action.resource_id().clone(),
                })?
                .clone();
            let executor = self.test_executor(
                FileLinkExecutor::new(self.home_directory.as_ref())
                    .map_err(ApplyError::InitialInspection)?,
            );
            executor
                .preflight_replace(&action, &source)
                .map_err(ApplyError::ReplacePreflight)?;
            Ok((
                action,
                move |action: &PlannedAction, recorded: RecordedAction| {
                    classify_execution(
                        executor.execute_replace(action, &recorded, &source),
                        classify_replace_execution_error,
                    )
                },
            ))
        })?;
        Ok(match result {
            SingleActionApplyResult::Applied { resource_id, .. } => {
                ReplaceLinkApplyResult::Applied { resource_id }
            }
            SingleActionApplyResult::Blocked { plan } => ReplaceLinkApplyResult::Blocked { plan },
            SingleActionApplyResult::Declined { plan } => ReplaceLinkApplyResult::Declined { plan },
            SingleActionApplyResult::Failed { error } => ReplaceLinkApplyResult::Failed { error },
            SingleActionApplyResult::Uncertain { error } => {
                ReplaceLinkApplyResult::Uncertain { error }
            }
        })
    }

    /// Executes an internal managed identity handoff at one target.
    pub(crate) fn apply_replace_ownership<F>(
        &self,
        resolved: &ResolvedApplyInput,
        confirm: F,
    ) -> Result<ReplaceOwnershipApplyResult, ApplyError>
    where
        F: FnOnce(&Plan) -> bool,
    {
        self.apply_replace_ownership_with_hooks(resolved, confirm, |_| {})
    }

    /// Executes one managed file-link relocation selected by the planner.
    pub(crate) fn apply_relocate_link<F>(
        &self,
        resolved: &ResolvedApplyInput,
        confirm: F,
    ) -> Result<RelocateLinkApplyResult, ApplyError>
    where
        F: FnOnce(&Plan) -> bool,
    {
        let result = self.apply_single_action(
            resolved,
            confirm,
            |_| {},
            |plan| {
                let action = require_single_relocate_action(plan)?.clone();
                let source = resolved
                    .verified_sources()
                    .get(action.resource_id())
                    .ok_or_else(|| ApplyError::MissingVerifiedSource {
                        resource_id: action.resource_id().clone(),
                    })?
                    .clone();
                let executor = self.test_executor(
                    FileLinkExecutor::new(self.home_directory.as_ref())
                        .map_err(ApplyError::InitialInspection)?,
                );
                executor
                    .preflight_relocate(&action, &source)
                    .map_err(ApplyError::RelocatePreflight)?;
                Ok((
                    action,
                    move |action: &PlannedAction, recorded: RecordedAction| {
                        classify_execution(
                            executor.execute_relocate(action, &recorded, &source),
                            classify_relocate_execution_error,
                        )
                    },
                ))
            },
        )?;
        Ok(match result {
            SingleActionApplyResult::Applied { resource_id, .. } => {
                RelocateLinkApplyResult::Applied { resource_id }
            }
            SingleActionApplyResult::Blocked { plan } => RelocateLinkApplyResult::Blocked { plan },
            SingleActionApplyResult::Declined { plan } => {
                RelocateLinkApplyResult::Declined { plan }
            }
            SingleActionApplyResult::Failed { error } => RelocateLinkApplyResult::Failed { error },
            SingleActionApplyResult::Uncertain { error } => {
                RelocateLinkApplyResult::Uncertain { error }
            }
        })
    }

    fn apply_replace_ownership_with_hooks<F, H>(
        &self,
        resolved: &ResolvedApplyInput,
        confirm: F,
        after_running: H,
    ) -> Result<ReplaceOwnershipApplyResult, ApplyError>
    where
        F: FnOnce(&Plan) -> bool,
        H: FnOnce(&mut LockedStateRepository),
    {
        let result = self.apply_single_action(resolved, confirm, after_running, |plan| {
            let action = require_single_replace_ownership_action(plan)?.clone();
            let source = resolved
                .verified_sources()
                .get(action.resource_id())
                .ok_or_else(|| ApplyError::MissingVerifiedSource {
                    resource_id: action.resource_id().clone(),
                })?
                .clone();
            let executor = self.test_executor(
                FileLinkExecutor::new(self.home_directory.as_ref())
                    .map_err(ApplyError::InitialInspection)?,
            );
            let changed_source = action.preconditions()[0] != action.postconditions()[0];
            if changed_source {
                executor
                    .preflight_replace(&action, &source)
                    .map_err(ApplyError::ReplacePreflight)?;
            } else {
                executor
                    .preflight_same_source_ownership_handoff(&action, &source)
                    .map_err(ApplyError::ReplacePreflight)?;
            }
            Ok((
                action,
                move |action: &PlannedAction, recorded: RecordedAction| {
                    if recorded.replacement_facts().is_some() {
                        classify_execution(
                            executor.execute_replace(action, &recorded, &source),
                            classify_replace_execution_error,
                        )
                    } else {
                        classify_execution(
                            executor
                                .execute_same_source_ownership_handoff(action, &recorded, &source),
                            classify_replace_execution_error,
                        )
                    }
                },
            ))
        })?;
        Ok(match result {
            SingleActionApplyResult::Applied { resource_id, .. } => {
                ReplaceOwnershipApplyResult::Applied { resource_id }
            }
            SingleActionApplyResult::Blocked { plan } => {
                ReplaceOwnershipApplyResult::Blocked { plan }
            }
            SingleActionApplyResult::Declined { plan } => {
                ReplaceOwnershipApplyResult::Declined { plan }
            }
            SingleActionApplyResult::Failed { error } => {
                ReplaceOwnershipApplyResult::Failed { error }
            }
            SingleActionApplyResult::Uncertain { error } => {
                ReplaceOwnershipApplyResult::Uncertain { error }
            }
        })
    }

    fn apply_stale_with_hooks<F, H>(
        &self,
        resolved: &ResolvedApplyInput,
        confirm: F,
        after_running: H,
    ) -> Result<StaleLinkApplyResult, ApplyError>
    where
        F: FnOnce(&Plan) -> bool,
        H: FnOnce(&mut LockedStateRepository),
    {
        let result = self.apply_single_action(resolved, confirm, after_running, |plan| {
            let action = require_single_stale_action(plan)?.clone();
            let executor = self.test_executor(
                FileLinkExecutor::new(self.home_directory.as_ref())
                    .map_err(ApplyError::InitialInspection)?,
            );
            preflight_stale_action(&executor, &action).map_err(ApplyError::StalePreflight)?;
            Ok((action, move |action: &PlannedAction, _: RecordedAction| {
                let result = match action.kind() {
                    ActionKind::RemoveLink => executor
                        .execute_remove(action)
                        .map_err(StaleLinkExecutionError::Remove),
                    ActionKind::ForgetMissing => executor
                        .execute_forget_missing(action)
                        .map_err(StaleLinkExecutionError::ForgetMissing),
                    kind => Err(StaleLinkExecutionError::UnsupportedAction { kind }),
                };
                classify_execution(result, classify_stale_execution_error)
            }))
        })?;
        Ok(match result {
            SingleActionApplyResult::Applied { resource_id, kind } => {
                StaleLinkApplyResult::Applied { resource_id, kind }
            }
            SingleActionApplyResult::Blocked { plan } => StaleLinkApplyResult::Blocked { plan },
            SingleActionApplyResult::Declined { plan } => StaleLinkApplyResult::Declined { plan },
            SingleActionApplyResult::Failed { error } => StaleLinkApplyResult::Failed { error },
            SingleActionApplyResult::Uncertain { error } => {
                StaleLinkApplyResult::Uncertain { error }
            }
        })
    }

    fn apply_with_hooks<F, H>(
        &self,
        resolved: &ResolvedApplyInput,
        confirm: F,
        after_running: H,
    ) -> Result<CreateLinkApplyResult, ApplyError>
    where
        F: FnOnce(&Plan) -> bool,
        H: FnOnce(&mut LockedStateRepository),
    {
        let result = self.apply_single_action(resolved, confirm, after_running, |plan| {
            let action = require_single_create_action(plan)?.clone();
            let source = resolved
                .verified_sources()
                .get(action.resource_id())
                .ok_or_else(|| ApplyError::MissingVerifiedSource {
                    resource_id: action.resource_id().clone(),
                })?
                .clone();
            let executor = self.test_executor(
                FileLinkExecutor::new(self.home_directory.as_ref())
                    .map_err(ApplyError::InitialInspection)?,
            );
            executor
                .preflight_create(&action, &source)
                .map_err(ApplyError::Preflight)?;
            Ok((action, move |action: &PlannedAction, _: RecordedAction| {
                classify_execution(
                    executor.execute_create(action, &source),
                    classify_execution_error,
                )
            }))
        })?;
        Ok(match result {
            SingleActionApplyResult::Applied { resource_id, .. } => {
                CreateLinkApplyResult::Applied { resource_id }
            }
            SingleActionApplyResult::Blocked { plan } => CreateLinkApplyResult::Blocked { plan },
            SingleActionApplyResult::Declined { plan } => CreateLinkApplyResult::Declined { plan },
            SingleActionApplyResult::Failed { error } => CreateLinkApplyResult::Failed { error },
            SingleActionApplyResult::Uncertain { error } => {
                CreateLinkApplyResult::Uncertain { error }
            }
        })
    }

    /// Owns the shared lifecycle while retaining each entry point's action restriction.
    /// `prepare` binds and preflights a planner-selected action; the returned execution runs only after `running` is durable and must repeat safety checks.
    /// Neither callback receives the repository or advances durable state.
    fn apply_single_action<E, X>(
        &self,
        resolved: &ResolvedApplyInput,
        confirm: impl FnOnce(&Plan) -> bool,
        after_running: impl FnOnce(&mut LockedStateRepository),
        prepare: impl FnOnce(&Plan) -> Result<(PlannedAction, X), ApplyError>,
    ) -> Result<SingleActionApplyResult<E>, ApplyError>
    where
        X: for<'a> FnOnce(&'a PlannedAction, RecordedAction) -> ExecutionOutcome<E>,
    {
        // Locking precedes every state-for-execution read and target inspection.
        let mut locked = self
            .state_repository
            .acquire_exclusive()
            .map_err(ApplyError::State)?;
        if reconcile_active_operation(&mut locked, self.home_directory.as_ref())? {
            return Err(ApplyError::RecoveryRequired);
        }
        let desired = resolved.desired();
        let inspector = FileLinkInspector::new(self.home_directory.as_ref())
            .map_err(ApplyError::InitialInspection)?;
        let actual = inspector
            .inspect(desired, locked.state().known())
            .map_err(ApplyError::InitialInspection)?;
        let plan = plan(desired, locked.state().known(), &actual);
        if !plan.is_executable() {
            return Ok(SingleActionApplyResult::Blocked { plan });
        }

        let (action, execute) = prepare(&plan)?;
        locked
            .preflight_writable()
            .map_err(ApplyError::StatePreflight)?;
        let desired_hash = desired_hash(desired).map_err(ApplyError::DesiredHash)?;
        if !confirm(&plan) {
            return Ok(SingleActionApplyResult::Declined { plan });
        }

        let action_id = locked
            .begin_operation(desired_hash, &action)
            .map_err(ApplyError::State)?;
        locked.mark_running(&action_id).map_err(ApplyError::State)?;
        after_running(&mut locked);

        let recorded = locked
            .state()
            .active_operation()
            .and_then(|operation| operation.action(&action_id))
            .expect("begin_operation records the action before marking it running");
        let result = match execute(&action, recorded.clone()) {
            ExecutionOutcome::Succeeded => {
                locked
                    .commit_succeeded(&action_id)
                    .map_err(ApplyError::State)?;
                SingleActionApplyResult::Applied {
                    resource_id: action.resource_id().clone(),
                    kind: action.kind(),
                }
            }
            ExecutionOutcome::Failed(error) => {
                locked
                    .mark_without_known(&action_id, ActionStatus::Failed)
                    .map_err(ApplyError::State)?;
                SingleActionApplyResult::Failed { error }
            }
            ExecutionOutcome::Uncertain(error) => {
                locked
                    .mark_without_known(&action_id, ActionStatus::Uncertain)
                    .map_err(ApplyError::State)?;
                return Ok(SingleActionApplyResult::Uncertain { error });
            }
        };
        locked
            .close_finished_operation()
            .map_err(ApplyError::State)?;
        Ok(result)
    }

    #[cfg(test)]
    fn apply_create_link_with_after_running<H>(
        &self,
        resolved: &ResolvedApplyInput,
        after_running: H,
    ) -> Result<CreateLinkApplyResult, ApplyError>
    where
        H: FnOnce(&mut LockedStateRepository),
    {
        self.apply_with_hooks(resolved, |_| true, after_running)
    }

    #[cfg(test)]
    fn apply_stale_link_with_after_running<H>(
        &self,
        resolved: &ResolvedApplyInput,
        after_running: H,
    ) -> Result<StaleLinkApplyResult, ApplyError>
    where
        H: FnOnce(&mut LockedStateRepository),
    {
        self.apply_stale_with_hooks(resolved, |_| true, after_running)
    }

    #[cfg(test)]
    fn apply_replace_ownership_with_after_running<H>(
        &self,
        resolved: &ResolvedApplyInput,
        after_running: H,
    ) -> Result<ReplaceOwnershipApplyResult, ApplyError>
    where
        H: FnOnce(&mut LockedStateRepository),
    {
        self.apply_replace_ownership_with_hooks(resolved, |_| true, after_running)
    }

    #[cfg(test)]
    fn fail_next_state_write_preflight(&mut self) {
        self.state_repository.fail_next_state_write_preflight();
    }

    #[cfg(test)]
    fn force_capability_failure_for_test(&mut self) {
        assert!(!self.force_capability_success);
        self.force_capability_failure = true;
    }

    fn force_capability_success_for_test(&mut self) {
        assert!(!self.force_capability_failure);
        self.force_capability_success = true;
    }

    fn test_executor(&self, executor: FileLinkExecutor) -> FileLinkExecutor {
        if self.force_capability_failure {
            executor.with_forced_capability_failure_for_test()
        } else if self.force_capability_success {
            executor.with_forced_capability_success_for_test()
        } else {
            executor
        }
    }
}

fn require_single_create_action(plan: &Plan) -> Result<&PlannedAction, ApplyError> {
    let [action] = plan.actions() else {
        return Err(ApplyError::SliceFourRequiresSingleCreateAction {
            action_kinds: plan.actions().iter().map(PlannedAction::kind).collect(),
        });
    };
    if action.kind() != ActionKind::CreateLink {
        return Err(ApplyError::SliceFourRequiresSingleCreateAction {
            action_kinds: vec![action.kind()],
        });
    }
    Ok(action)
}

fn require_single_stale_action(plan: &Plan) -> Result<&PlannedAction, ApplyError> {
    let [action] = plan.actions() else {
        return Err(ApplyError::SliceFiveRequiresSingleStaleAction {
            action_kinds: plan.actions().iter().map(PlannedAction::kind).collect(),
        });
    };
    if !matches!(
        action.kind(),
        ActionKind::RemoveLink | ActionKind::ForgetMissing
    ) {
        return Err(ApplyError::SliceFiveRequiresSingleStaleAction {
            action_kinds: vec![action.kind()],
        });
    }
    Ok(action)
}

fn require_single_replace_action(plan: &Plan) -> Result<&PlannedAction, ApplyError> {
    let [action] = plan.actions() else {
        return Err(ApplyError::SliceSixRequiresSingleReplaceAction {
            action_kinds: plan.actions().iter().map(PlannedAction::kind).collect(),
        });
    };
    if action.kind() != ActionKind::ReplaceLink {
        return Err(ApplyError::SliceSixRequiresSingleReplaceAction {
            action_kinds: vec![action.kind()],
        });
    }
    Ok(action)
}

fn require_single_replace_ownership_action(plan: &Plan) -> Result<&PlannedAction, ApplyError> {
    let [action] = plan.actions() else {
        return Err(ApplyError::SliceSixRequiresSingleReplaceOwnershipAction {
            action_kinds: plan.actions().iter().map(PlannedAction::kind).collect(),
        });
    };
    if action.kind() != ActionKind::ReplaceOwnership {
        return Err(ApplyError::SliceSixRequiresSingleReplaceOwnershipAction {
            action_kinds: vec![action.kind()],
        });
    }
    Ok(action)
}

fn require_single_relocate_action(plan: &Plan) -> Result<&PlannedAction, ApplyError> {
    let [action] = plan.actions() else {
        return Err(ApplyError::SliceSixRequiresSingleRelocateAction {
            action_kinds: plan.actions().iter().map(PlannedAction::kind).collect(),
        });
    };
    if action.kind() != ActionKind::RelocateLink {
        return Err(ApplyError::SliceSixRequiresSingleRelocateAction {
            action_kinds: vec![action.kind()],
        });
    }
    Ok(action)
}

fn preflight_stale_action(
    executor: &FileLinkExecutor,
    action: &PlannedAction,
) -> Result<(), StaleLinkExecutionError> {
    match action.kind() {
        ActionKind::RemoveLink => executor
            .preflight_remove(action)
            .map_err(StaleLinkExecutionError::Remove),
        ActionKind::ForgetMissing => executor
            .preflight_forget_missing(action)
            .map_err(StaleLinkExecutionError::ForgetMissing),
        kind => Err(StaleLinkExecutionError::UnsupportedAction { kind }),
    }
}

/// Shared progress outcomes keep each entry point's execution error type intact.
enum SingleActionApplyResult<E> {
    Applied {
        resource_id: FullyQualifiedResourceId,
        kind: ActionKind,
    },
    Blocked {
        plan: Plan,
    },
    Declined {
        plan: Plan,
    },
    Failed {
        error: E,
    },
    Uncertain {
        error: E,
    },
}

enum ExecutionOutcome<E> {
    Succeeded,
    Failed(E),
    Uncertain(E),
}

fn classify_execution<E>(
    result: Result<(), E>,
    classify_error: impl FnOnce(&E) -> ExecutionClassification,
) -> ExecutionOutcome<E> {
    match result {
        Ok(()) => ExecutionOutcome::Succeeded,
        Err(error) => match classify_error(&error) {
            // A verified post-condition may prove success despite an OS error.
            ExecutionClassification::Succeeded => ExecutionOutcome::Succeeded,
            ExecutionClassification::Failed => ExecutionOutcome::Failed(error),
            ExecutionClassification::Uncertain => ExecutionOutcome::Uncertain(error),
        },
    }
}

pub(super) fn classify_resource_execution_error(
    home_directory: &std::path::Path,
    recorded: &RecordedAction,
    error: &super::dispatch::ResourceExecutionError,
) -> ExecutionClassification {
    match error {
        super::dispatch::ResourceExecutionError::CreateLink(error) => {
            classify_execution_error(error)
        }
        super::dispatch::ResourceExecutionError::ReplaceLink(error) => {
            classify_replace_execution_error(error)
        }
        super::dispatch::ResourceExecutionError::RelocateLink(error) => {
            classify_relocate_execution_error(error)
        }
        super::dispatch::ResourceExecutionError::StaleLink(error) => {
            classify_stale_execution_error(error)
        }
        super::dispatch::ResourceExecutionError::CreateCopy(_)
        | super::dispatch::ResourceExecutionError::ReplaceCopy(_)
        | super::dispatch::ResourceExecutionError::RelocateCopy(_)
        | super::dispatch::ResourceExecutionError::RemoveCopy(_)
        | super::dispatch::ResourceExecutionError::CopyStateOnly(_)
        | super::dispatch::ResourceExecutionError::LinkToCopyHandoff(_)
        | super::dispatch::ResourceExecutionError::CopyToLinkHandoff(_) => {
            FileLinkInspector::new(home_directory)
                .and_then(|inspector| recovery_decision(&inspector, recorded))
                .map(recovery_decision_as_execution_classification)
                .unwrap_or(ExecutionClassification::Uncertain)
        }
        super::dispatch::ResourceExecutionError::DirectoryLink(_) => {
            FileLinkInspector::new(home_directory)
                .and_then(|inspector| recovery_decision(&inspector, recorded))
                .map(recovery_decision_as_execution_classification)
                .unwrap_or(ExecutionClassification::Uncertain)
        }
        super::dispatch::ResourceExecutionError::InvalidEffectHandoff => {
            ExecutionClassification::Uncertain
        }
    }
}

fn classify_stale_execution_error(error: &StaleLinkExecutionError) -> ExecutionClassification {
    match error {
        StaleLinkExecutionError::Remove(error) => classify_remove_execution_error(error),
        StaleLinkExecutionError::ForgetMissing(error) => {
            classify_forget_missing_execution_error(error)
        }
        StaleLinkExecutionError::UnsupportedAction { .. } => ExecutionClassification::Uncertain,
    }
}

fn recovery_decision_as_execution_classification(
    decision: RecoveryDecision,
) -> ExecutionClassification {
    match decision {
        RecoveryDecision::Succeeded => ExecutionClassification::Succeeded,
        RecoveryDecision::Failed => ExecutionClassification::Failed,
        RecoveryDecision::Uncertain => ExecutionClassification::Uncertain,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ExecutionClassification {
    Succeeded,
    Failed,
    Uncertain,
}

fn classify_execution_error(error: &CreateLinkExecutionError) -> ExecutionClassification {
    match error {
        // Matching bytes after a failed create do not establish who created the link. In particular EEXIST must never turn an external link into
        // Known state, even when it appeared after the final recheck.
        CreateLinkExecutionError::CreateAttemptFailed {
            aftermath: TargetObservation::ExpectedLink { .. },
            ..
        } => ExecutionClassification::Uncertain,
        CreateLinkExecutionError::CreateAttemptFailed { aftermath, .. }
        | CreateLinkExecutionError::PostconditionNotMet {
            observation: aftermath,
            ..
        } => classify_observation(aftermath),
        // A failed immediate recheck did not attempt the action. It must not turn an externally created matching link into managed state.
        CreateLinkExecutionError::PreconditionNoLongerHolds { .. }
        | CreateLinkExecutionError::UnsupportedAction { .. }
        | CreateLinkExecutionError::InvalidCreateConditions
        | CreateLinkExecutionError::SourceRecheck(_)
        | CreateLinkExecutionError::SourceDoesNotMatchAction { .. }
        | CreateLinkExecutionError::TargetInspection(_)
        | CreateLinkExecutionError::PlatformCapability { .. }
        | CreateLinkExecutionError::CreateAftermathUnproven { .. }
        | CreateLinkExecutionError::PostconditionInspection(_) => {
            ExecutionClassification::Uncertain
        }
    }
}

fn classify_replace_execution_error(error: &ReplaceLinkExecutionError) -> ExecutionClassification {
    match error {
        ReplaceLinkExecutionError::MutationAttempt { aftermath, .. }
        | ReplaceLinkExecutionError::Aftermath { aftermath }
            if aftermath.postcondition_holds() =>
        {
            ExecutionClassification::Succeeded
        }
        ReplaceLinkExecutionError::MutationAttempt { aftermath, .. }
        | ReplaceLinkExecutionError::Aftermath { aftermath }
            if aftermath.precondition_holds() =>
        {
            ExecutionClassification::Failed
        }
        ReplaceLinkExecutionError::PreconditionNoLongerHolds { .. } => {
            ExecutionClassification::Uncertain
        }
        _ => ExecutionClassification::Uncertain,
    }
}

fn classify_relocate_execution_error(
    error: &RelocateLinkExecutionError,
) -> ExecutionClassification {
    match error {
        RelocateLinkExecutionError::PreconditionNoLongerHolds { .. } => {
            ExecutionClassification::Uncertain
        }
        RelocateLinkExecutionError::Aftermath {
            old_observation: TargetObservation::Missing,
            new_observation: TargetObservation::ExpectedLink { .. },
        } => ExecutionClassification::Succeeded,
        RelocateLinkExecutionError::Aftermath {
            old_observation: TargetObservation::ExpectedLink { .. },
            new_observation: TargetObservation::Missing,
        } => ExecutionClassification::Failed,
        _ => ExecutionClassification::Uncertain,
    }
}

fn classify_observation(observation: &TargetObservation) -> ExecutionClassification {
    match observation {
        TargetObservation::ExpectedLink { .. } => ExecutionClassification::Succeeded,
        TargetObservation::Missing => ExecutionClassification::Failed,
        TargetObservation::MatchingUnmanagedLink { .. }
        | TargetObservation::OtherLink { .. }
        | TargetObservation::OtherEntry { .. }
        | TargetObservation::UnsafePath { .. } => ExecutionClassification::Uncertain,
    }
}

fn classify_remove_execution_error(error: &RemoveLinkExecutionError) -> ExecutionClassification {
    match error {
        RemoveLinkExecutionError::RemoveAttemptFailed { aftermath, .. }
        | RemoveLinkExecutionError::PostconditionNotMet {
            observation: aftermath,
            ..
        } => match aftermath {
            TargetObservation::Missing => ExecutionClassification::Succeeded,
            TargetObservation::ExpectedLink { .. } => ExecutionClassification::Failed,
            TargetObservation::MatchingUnmanagedLink { .. }
            | TargetObservation::OtherLink { .. }
            | TargetObservation::OtherEntry { .. }
            | TargetObservation::UnsafePath { .. } => ExecutionClassification::Uncertain,
        },
        // The executor did not attempt a removal after these errors. Keep the historical fact unchanged and let a later fresh plan classify any externally changed target instead of adopting that new state here.
        RemoveLinkExecutionError::PreconditionNoLongerHolds { .. } => {
            ExecutionClassification::Failed
        }
        RemoveLinkExecutionError::UnsupportedAction { .. }
        | RemoveLinkExecutionError::InvalidRemoveConditions
        | RemoveLinkExecutionError::TargetInspection(_)
        | RemoveLinkExecutionError::PlatformCapability { .. }
        | RemoveLinkExecutionError::RemoveAftermathUnproven { .. }
        | RemoveLinkExecutionError::PostconditionInspection(_) => {
            ExecutionClassification::Uncertain
        }
    }
}

fn classify_forget_missing_execution_error(
    error: &ForgetMissingExecutionError,
) -> ExecutionClassification {
    match error {
        // A target appeared after planning. This action never mutated it and must retain Known state; a future fresh plan will report its current conflict rather than deleting it.
        ForgetMissingExecutionError::PostconditionNotMet { .. } => ExecutionClassification::Failed,
        ForgetMissingExecutionError::UnsupportedAction { .. }
        | ForgetMissingExecutionError::InvalidForgetMissingConditions
        | ForgetMissingExecutionError::TargetInspection(_) => ExecutionClassification::Uncertain,
    }
}

/// The complete visible outcome of this internal create-only coordinator.
#[derive(Debug)]
pub(crate) enum CreateLinkApplyResult {
    Applied {
        resource_id: FullyQualifiedResourceId,
    },
    Blocked {
        plan: Plan,
    },
    Declined {
        plan: Plan,
    },
    Failed {
        error: CreateLinkExecutionError,
    },
    Uncertain {
        error: CreateLinkExecutionError,
    },
}

/// The complete outcome of Slice 6's single managed replacement coordinator.
#[derive(Debug)]
pub(crate) enum ReplaceLinkApplyResult {
    Applied {
        resource_id: FullyQualifiedResourceId,
    },
    Blocked {
        plan: Plan,
    },
    Declined {
        plan: Plan,
    },
    Failed {
        error: ReplaceLinkExecutionError,
    },
    Uncertain {
        error: ReplaceLinkExecutionError,
    },
}

#[derive(Debug)]
pub(crate) enum ReplaceOwnershipApplyResult {
    Applied {
        resource_id: FullyQualifiedResourceId,
    },
    Blocked {
        plan: Plan,
    },
    Declined {
        plan: Plan,
    },
    Failed {
        error: ReplaceLinkExecutionError,
    },
    Uncertain {
        error: ReplaceLinkExecutionError,
    },
}

#[derive(Debug)]
pub(crate) enum RelocateLinkApplyResult {
    Applied {
        resource_id: FullyQualifiedResourceId,
    },
    Blocked {
        plan: Plan,
    },
    Declined {
        plan: Plan,
    },
    Failed {
        error: RelocateLinkExecutionError,
    },
    Uncertain {
        error: RelocateLinkExecutionError,
    },
}

/// The complete visible outcome of Slice 5's single stale-resource coordinator.
#[derive(Debug)]
pub(crate) enum StaleLinkApplyResult {
    Applied {
        resource_id: FullyQualifiedResourceId,
        kind: ActionKind,
    },
    Blocked {
        plan: Plan,
    },
    Declined {
        plan: Plan,
    },
    Failed {
        error: StaleLinkExecutionError,
    },
    Uncertain {
        error: StaleLinkExecutionError,
    },
}

/// The execution error retained by one stale-resource action outcome.
#[derive(Debug)]
pub(crate) enum StaleLinkExecutionError {
    Remove(RemoveLinkExecutionError),
    ForgetMissing(ForgetMissingExecutionError),
    UnsupportedAction { kind: ActionKind },
}

impl fmt::Display for StaleLinkExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Remove(error) => error.fmt(formatter),
            Self::ForgetMissing(error) => error.fmt(formatter),
            Self::UnsupportedAction { kind } => {
                write!(
                    formatter,
                    "stale-resource executor cannot execute action kind {kind:?}"
                )
            }
        }
    }
}

impl std::error::Error for StaleLinkExecutionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Remove(error) => Some(error),
            Self::ForgetMissing(error) => Some(error),
            Self::UnsupportedAction { .. } => None,
        }
    }
}

/// The reason an apply attempt could not reach an executable create action.
#[derive(Debug)]
pub(crate) enum ApplyError {
    State(StateRepositoryError),
    StatePreflight(StateRepositoryError),
    RecoveryRequired,
    InitialInspection(TargetInspectionError),
    MissingVerifiedSource {
        resource_id: FullyQualifiedResourceId,
    },
    SliceFourRequiresSingleCreateAction {
        action_kinds: Vec<ActionKind>,
    },
    Preflight(CreateLinkExecutionError),
    CopyPreflight(CopyPreflightError),
    DirectoryLinkPreflight(crate::executor::directory_link::DirectoryLinkExecutionError),
    ResourceExecution(super::dispatch::ResourceExecutionError),
    SliceSixRequiresSingleReplaceAction {
        action_kinds: Vec<ActionKind>,
    },
    ReplacePreflight(ReplaceLinkExecutionError),
    SliceSixRequiresSingleReplaceOwnershipAction {
        action_kinds: Vec<ActionKind>,
    },
    SliceSixRequiresSingleRelocateAction {
        action_kinds: Vec<ActionKind>,
    },
    RelocatePreflight(RelocateLinkExecutionError),
    SliceFiveRequiresSingleStaleAction {
        action_kinds: Vec<ActionKind>,
    },
    StalePreflight(StaleLinkExecutionError),
    DesiredHash(CanonicalHashError),
}

impl fmt::Display for ApplyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::State(error) => error.fmt(formatter),
            Self::StatePreflight(error) => error.fmt(formatter),
            Self::RecoveryRequired => formatter.write_str(
                "an active operation must be recovered before a fresh plan can be created",
            ),
            Self::InitialInspection(error) => error.fmt(formatter),
            Self::MissingVerifiedSource { resource_id } => {
                write!(
                    formatter,
                    "no verified source is available for {resource_id}"
                )
            }
            Self::SliceFourRequiresSingleCreateAction { action_kinds } => write!(
                formatter,
                "Slice 4 apply supports exactly one create_link action, not {action_kinds:?}"
            ),
            Self::Preflight(error) => error.fmt(formatter),
            Self::CopyPreflight(error) => error.fmt(formatter),
            Self::DirectoryLinkPreflight(error) => error.fmt(formatter),
            Self::ResourceExecution(error) => error.fmt(formatter),
            Self::SliceSixRequiresSingleReplaceAction { action_kinds } => write!(
                formatter,
                "Slice 6 apply supports exactly one replace_link action, not {action_kinds:?}"
            ),
            Self::ReplacePreflight(error) => error.fmt(formatter),
            Self::SliceSixRequiresSingleReplaceOwnershipAction { action_kinds } => write!(
                formatter,
                "Slice 6 apply supports exactly one replace_ownership action, not {action_kinds:?}"
            ),
            Self::SliceSixRequiresSingleRelocateAction { action_kinds } => write!(
                formatter,
                "Slice 6 apply supports exactly one relocate_link action, not {action_kinds:?}"
            ),
            Self::RelocatePreflight(error) => error.fmt(formatter),
            Self::SliceFiveRequiresSingleStaleAction { action_kinds } => write!(
                formatter,
                "Slice 5 apply supports exactly one remove_link or forget_missing action, not {action_kinds:?}"
            ),
            Self::StalePreflight(error) => error.fmt(formatter),
            Self::DesiredHash(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ApplyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::State(error) => Some(error),
            Self::StatePreflight(error) => Some(error),
            Self::InitialInspection(error) => Some(error),
            Self::Preflight(error) => Some(error),
            Self::CopyPreflight(error) => Some(error),
            Self::DirectoryLinkPreflight(error) => Some(error),
            Self::ResourceExecution(error) => Some(error),
            Self::ReplacePreflight(error) => Some(error),
            Self::RelocatePreflight(error) => Some(error),
            Self::StalePreflight(error) => Some(error),
            Self::DesiredHash(error) => Some(error),
            Self::RecoveryRequired
            | Self::MissingVerifiedSource { .. }
            | Self::SliceFourRequiresSingleCreateAction { .. }
            | Self::SliceFiveRequiresSingleStaleAction { .. } => None,
            Self::SliceSixRequiresSingleReplaceAction { .. }
            | Self::SliceSixRequiresSingleReplaceOwnershipAction { .. }
            | Self::SliceSixRequiresSingleRelocateAction { .. } => None,
        }
    }
}

/// Reconciles recorded facts only; it never executes an old plan or mutates a declared target except for the expressly authorized exact replacement-temporary cleanup. `true` means an uncertain record remains open.
fn reconcile_active_operation(
    locked: &mut LockedStateRepository,
    home_directory: &std::path::Path,
) -> Result<bool, ApplyError> {
    reconcile_active_operation_with_action(locked, home_directory, &mut None)
}

fn reconcile_active_operation_with_action(
    locked: &mut LockedStateRepository,
    home_directory: &std::path::Path,
    affected_action: &mut Option<ApplyAction>,
) -> Result<bool, ApplyError> {
    reconcile_active_operation_with_report(locked, home_directory, affected_action, None)
}

fn reconcile_active_operation_with_report(
    locked: &mut LockedStateRepository,
    home_directory: &std::path::Path,
    affected_action: &mut Option<ApplyAction>,
    effects: Option<&mut Vec<RecoveryEffect>>,
) -> Result<bool, ApplyError> {
    reconcile_active_operation_with_action_and_cleanup(
        locked,
        home_directory,
        affected_action,
        effects,
        super::directory_copy::RecoveryCleanup::Legacy,
        || FileLinkExecutor::new(home_directory).ok(),
    )
}

/// Prepares and reconciles existing file effects while the caller holds the schema-8 state lock.
#[cfg(test)]
pub(super) fn reconcile_candidate_file_operation(
    request: &super::queries::DeclarationRequest,
    locked: &mut LockedStateRepository,
    known_trees: &[crate::domain::directory_copy::KnownDirectoryCopy],
    recorded_trees: Vec<super::directory_copy::RecordedTreePaths<'_>>,
    affected_action: &mut Option<ApplyAction>,
    effects: Option<&mut Vec<RecoveryEffect>>,
) -> Result<bool, Box<ApplyFailureCause>> {
    let snapshot = super::directory_copy::RecoverySnapshot {
        known: locked.state().known(),
        known_trees,
        recorded: locked
            .state()
            .active_operation()
            .into_iter()
            .flat_map(|operation| operation.actions().map(|(_, action)| action))
            .collect(),
        recorded_trees,
    };
    let prepared = super::directory_copy::prepare_recovery(request, snapshot, false)
        .map_err(|error| Box::new(ApplyFailureCause::Input(error)))?;
    let home = request.context.home_directory().as_path();
    reconcile_active_operation_with_action_and_cleanup(
        locked,
        home,
        affected_action,
        effects,
        super::directory_copy::RecoveryCleanup::Guarded(prepared.claims.as_ref()),
        || FileLinkExecutor::new(home).ok(),
    )
    .map_err(|error| Box::new(ApplyFailureCause::Lifecycle(error)))
}

/// Resolves Sources and builds a new plan only after the locked recovery pass closes.
#[cfg(test)]
pub(super) fn plan_candidate_file_apply(
    request: &super::queries::DeclarationRequest,
    locked: &LockedStateRepository,
    known_trees: &[crate::domain::directory_copy::KnownDirectoryCopy],
) -> Result<
    (
        crate::resolver::directory_copy::DirectoryCopyCandidate,
        super::directory_copy::CandidatePlan,
    ),
    Box<ApplyFailureCause>,
> {
    if locked.state().active_operation().is_some() {
        return Err(Box::new(ApplyFailureCause::Lifecycle(
            ApplyError::RecoveryRequired,
        )));
    }
    let candidate = super::directory_copy::resolve_fresh_candidate(request, false)
        .map_err(|error| Box::new(ApplyFailureCause::Input(error)))?;
    let known = locked.state().known();
    let plan = super::directory_copy::plan_candidate(&candidate, known, known_trees, &[], || {
        let (actual, directory_actual) = super::directory_copy::observe_existing_files(
            candidate.existing.desired(),
            known,
            request.context.home_directory().as_path(),
        )?;
        Ok((
            actual,
            directory_actual,
            crate::domain::task::TaskActualState::default(),
        ))
    })
    .map_err(|error| Box::new(ApplyFailureCause::Input(error)))?;
    Ok((candidate, plan))
}

/// Reconciles recorded facts with an internal cleanup executor factory.
/// The factory exists only to keep production capability gating and test-only retained-token evidence separate.
fn reconcile_active_operation_with_action_and_cleanup<F>(
    locked: &mut LockedStateRepository,
    home_directory: &std::path::Path,
    affected_action: &mut Option<ApplyAction>,
    mut effects: Option<&mut Vec<RecoveryEffect>>,
    cleanup: super::directory_copy::RecoveryCleanup<'_>,
    cleanup_executor: F,
) -> Result<bool, ApplyError>
where
    F: Fn() -> Option<FileLinkExecutor>,
{
    #[cfg(test)]
    crate::test_support::assert_mutation_allowed();
    let Some(operation) = locked.state().active_operation() else {
        return Ok(false);
    };
    let actions = operation
        .actions()
        .map(|(action_id, action)| (action_id.clone(), action.clone()))
        .collect::<Vec<_>>();
    let inspector = actions
        .iter()
        .any(|(_, action)| {
            matches!(
                action.status(),
                ActionStatus::Running | ActionStatus::Uncertain
            )
        })
        .then(|| FileLinkInspector::new(home_directory))
        .transpose()
        .ok()
        .flatten();

    for (action_id, action) in actions {
        let mut temporary_cleaned = false;
        let mut cleanup_issue = None;
        if !action.status().closes_operation() {
            *affected_action = Some(ApplyAction {
                action_id: Some(action_id.clone()),
                resource_id: action.resource_id().clone(),
                kind: action.kind(),
            });
        }
        match action.status() {
            ActionStatus::Pending => {
                let aborting_action = locked.state().active_operation().and_then(|operation| {
                    operation.schedule().iter().find(|candidate| {
                        operation.action(candidate).is_some_and(|candidate| {
                            matches!(
                                candidate.status(),
                                ActionStatus::Failed | ActionStatus::Uncertain
                            )
                        })
                    })
                });
                if let Some(initiator) = aborting_action {
                    let reason = locked
                        .state()
                        .active_operation()
                        .expect("active operation remains present during recovery")
                        .abort_skip_reason(initiator, &action_id)
                        .map_err(|error| {
                            ApplyError::State(StateRepositoryError::Operation(error))
                        })?;
                    locked
                        .mark_skipped(&action_id, reason)
                        .map_err(ApplyError::State)?;
                } else {
                    // A crash before any action result has no prior abort cause; close the unstarted action as failed rather than manufacture a skip cause.
                    locked
                        .mark_without_known(&action_id, ActionStatus::Failed)
                        .map_err(ApplyError::State)?;
                }
            }
            ActionStatus::Running | ActionStatus::Uncertain => {
                let mut decision = inspector
                    .as_ref()
                    .and_then(|inspector| recovery_decision(inspector, &action).ok())
                    .unwrap_or(RecoveryDecision::Uncertain);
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
                    // Cleanup is permitted only after the old effect or a missing final target is proven; a final or unprovable effect retains its temporary and remains uncertain.
                    let allowed = cleanup.check(
                        &action,
                        inspector.as_ref().expect("cleanup requires an inspector"),
                    );
                    let cleaned = if let Err(issue) = allowed {
                        cleanup_issue = Some(issue);
                        false
                    } else if allowed == Ok(false) {
                        false
                    } else if action.directory_link_facts().is_some() {
                        cleanup_executor().is_some_and(|executor| {
                            let executor = cleanup.mutation_guard(&action).map_or_else(
                                || executor.clone(),
                                |guard| executor.clone().with_mutation_guard(guard),
                            );
                            executor
                                .cleanup_recorded_directory_link_temporary(&action)
                                .is_ok()
                        })
                    } else if action.replacement_facts().is_some() {
                        cleanup_executor().is_some_and(|executor| {
                            let executor = cleanup.mutation_guard(&action).map_or_else(
                                || executor.clone(),
                                |guard| executor.clone().with_mutation_guard(guard),
                            );
                            executor
                                .cleanup_recorded_replacement_temporary(&action)
                                .is_ok()
                        })
                    } else {
                        FileCopyExecutor::new(home_directory).is_ok_and(|executor| {
                            let executor = cleanup.mutation_guard(&action).map_or_else(
                                || executor.clone(),
                                |guard| executor.clone().with_mutation_guard(guard),
                            );
                            executor.cleanup_recorded_temporary(&action).is_ok()
                        })
                    };
                    temporary_cleaned = cleaned;
                    decision = if cleaned {
                        inspector
                            .as_ref()
                            .and_then(|inspector| recovery_decision(inspector, &action).ok())
                            .unwrap_or(RecoveryDecision::Uncertain)
                    } else {
                        RecoveryDecision::Uncertain
                    };
                }
                match decision {
                    RecoveryDecision::Succeeded => locked
                        .commit_succeeded(&action_id)
                        .map_err(ApplyError::State)?,
                    RecoveryDecision::Failed => locked
                        .mark_without_known(&action_id, ActionStatus::Failed)
                        .map_err(ApplyError::State)?,
                    RecoveryDecision::Uncertain if action.status() == ActionStatus::Running => {
                        locked
                            .mark_without_known(&action_id, ActionStatus::Uncertain)
                            .map_err(ApplyError::State)?
                    }
                    RecoveryDecision::Uncertain => {}
                }
            }
            ActionStatus::Succeeded | ActionStatus::Failed | ActionStatus::Skipped => {}
        }
        let next_status = locked
            .state()
            .active_operation()
            .and_then(|operation| operation.action(&action_id))
            .expect("recovery retains the operation until every action is classified")
            .status();
        if (next_status != action.status() || temporary_cleaned || cleanup_issue.is_some())
            && let Some(effects) = effects.as_deref_mut()
        {
            effects.push(RecoveryEffect {
                action_id,
                resource_id: action.resource_id().clone(),
                from: action.status(),
                to: next_status,
                temporary_cleaned,
                cleanup_issue,
            });
        }
    }

    if locked
        .state()
        .active_operation()
        .is_some_and(|operation| operation.can_close())
    {
        *affected_action = None;
        locked
            .close_finished_operation()
            .map_err(ApplyError::State)?;
        *affected_action = None;
        Ok(false)
    } else {
        *affected_action = locked.state().active_operation().and_then(|operation| {
            operation
                .actions()
                .find(|(_, action)| action.status() == ActionStatus::Uncertain)
                .map(|(id, action)| ApplyAction {
                    action_id: Some(id.clone()),
                    resource_id: action.resource_id().clone(),
                    kind: action.kind(),
                })
        });
        Ok(true)
    }
}

#[cfg(test)]
fn reconcile_active_operation_with_retained_token_capability_for_test(
    locked: &mut LockedStateRepository,
    home_directory: &std::path::Path,
) -> Result<bool, ApplyError> {
    reconcile_active_operation_with_action_and_cleanup(
        locked,
        home_directory,
        &mut None,
        None,
        super::directory_copy::RecoveryCleanup::Legacy,
        || {
            FileLinkExecutor::new(home_directory)
                .ok()
                .map(FileLinkExecutor::with_forced_capability_success_for_test)
        },
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RecoveryDecision {
    Succeeded,
    Failed,
    Uncertain,
}

pub(super) fn recovery_decision(
    inspector: &FileLinkInspector,
    action: &RecordedAction,
) -> Result<RecoveryDecision, TargetInspectionError> {
    let temporary_missing = action
        .temporary_path()
        .map(|temporary_path| {
            condition_holds(
                inspector,
                &TargetCondition::Missing {
                    target_path: temporary_path.clone(),
                },
            )
        })
        .transpose()?
        .unwrap_or(true);
    if matches!(
        action.kind(),
        ActionKind::CreateLink | ActionKind::CreateCopy | ActionKind::CreateDirectoryLink
    ) {
        // A matching effect does not prove that this create created it.
        if condition_holds(inspector, &action.precondition())? && temporary_missing {
            return Ok(RecoveryDecision::Failed);
        }
        return Ok(RecoveryDecision::Uncertain);
    }

    if action.kind() == ActionKind::ForgetMissing
        && let Some(facts) = action.directory_link_facts()
    {
        let Some(previous) = facts.old_effect() else {
            return Ok(RecoveryDecision::Uncertain);
        };
        return Ok(
            match inspector
                .inspect_target_for_expected_directory_link(
                    previous.target_path(),
                    previous.link_target(),
                )?
                .observation()
            {
                TargetObservation::Missing => RecoveryDecision::Succeeded,
                TargetObservation::UnsafePath { .. } => RecoveryDecision::Uncertain,
                TargetObservation::ExpectedLink { .. }
                | TargetObservation::MatchingUnmanagedLink { .. }
                | TargetObservation::OtherLink { .. }
                | TargetObservation::OtherEntry { .. } => RecoveryDecision::Failed,
            },
        );
    }

    if action.kind() == ActionKind::RelocateLink {
        let facts = action
            .relocation_facts()
            .expect("validated relocation record has facts");
        let old_missing = condition_holds(
            inspector,
            &TargetCondition::Missing {
                target_path: facts.old_target_path().clone(),
            },
        )?;
        let new_expected = condition_holds(
            inspector,
            &TargetCondition::ExpectedLink {
                target_path: facts.new_target_path().clone(),
                link_target: facts.new_link_target().clone(),
            },
        )?;
        if old_missing && new_expected && temporary_missing {
            return Ok(RecoveryDecision::Succeeded);
        }
        let old_expected = condition_holds(
            inspector,
            &TargetCondition::ExpectedLink {
                target_path: facts.old_target_path().clone(),
                link_target: facts.old_link_target().clone(),
            },
        )?;
        let new_missing = condition_holds(
            inspector,
            &TargetCondition::Missing {
                target_path: facts.new_target_path().clone(),
            },
        )?;
        return Ok(if old_expected && new_missing && temporary_missing {
            RecoveryDecision::Failed
        } else {
            RecoveryDecision::Uncertain
        });
    }

    if action.kind() == ActionKind::RelocateDirectoryLink {
        let Some(facts) = action.directory_link_facts() else {
            return Ok(RecoveryDecision::Uncertain);
        };
        let (Some(old), Some(final_effect)) = (facts.old_effect(), facts.final_effect()) else {
            return Ok(RecoveryDecision::Uncertain);
        };
        let old_missing = condition_holds(
            inspector,
            &TargetCondition::Missing {
                target_path: old.target_path().clone(),
            },
        )?;
        let new_expected = condition_holds(
            inspector,
            &TargetCondition::ExpectedDirectoryLink {
                target_path: final_effect.target_path().clone(),
                link_target: final_effect.link_target().clone(),
            },
        )?;
        if old_missing && new_expected && temporary_missing {
            return Ok(RecoveryDecision::Succeeded);
        }
        let old_expected = condition_holds(
            inspector,
            &TargetCondition::ExpectedDirectoryLink {
                target_path: old.target_path().clone(),
                link_target: old.link_target().clone(),
            },
        )?;
        let new_missing = condition_holds(
            inspector,
            &TargetCondition::Missing {
                target_path: final_effect.target_path().clone(),
            },
        )?;
        return Ok(if old_expected && new_missing && temporary_missing {
            RecoveryDecision::Failed
        } else {
            RecoveryDecision::Uncertain
        });
    }

    if action.kind() == ActionKind::RelocateCopy {
        let facts = action
            .copy_facts()
            .expect("validated copy relocation record has facts");
        let Some(crate::domain::known::KnownResource::FileCopy(old_copy)) = facts.old_effect()
        else {
            return Ok(RecoveryDecision::Uncertain);
        };
        let old_missing = condition_holds(
            inspector,
            &TargetCondition::Missing {
                target_path: old_copy.target_path().clone(),
            },
        )?;
        let new_expected = condition_holds(inspector, &action.postcondition())?;
        if old_missing && new_expected && temporary_missing {
            return Ok(RecoveryDecision::Succeeded);
        }
        let old_expected = condition_holds(
            inspector,
            &TargetCondition::ExpectedCopy {
                target_path: old_copy.target_path().clone(),
                content_fingerprint: old_copy.content_fingerprint().clone(),
            },
        )?;
        let new_missing = condition_holds(
            inspector,
            &TargetCondition::Missing {
                target_path: facts.target_path().clone(),
            },
        )?;
        return Ok(if old_expected && new_missing && temporary_missing {
            RecoveryDecision::Failed
        } else {
            RecoveryDecision::Uncertain
        });
    }

    if action.kind() == ActionKind::ReplaceCopy {
        let facts = action
            .copy_facts()
            .expect("validated copy replacement record has facts");
        if !matches!(
            facts.old_effect(),
            Some(crate::domain::known::KnownResource::FileCopy(_))
        ) {
            return Ok(RecoveryDecision::Uncertain);
        }
        let postcondition = condition_holds(inspector, &action.postcondition())?;
        if postcondition && temporary_missing && action.publication_attempted() == Some(true) {
            return Ok(RecoveryDecision::Succeeded);
        }
        let cleanup_required = action.temporary_staged() == Some(true);
        let precondition = condition_holds(inspector, &action.precondition())?;
        if precondition && (!cleanup_required || temporary_missing) {
            return Ok(RecoveryDecision::Failed);
        }
        let final_missing = condition_holds(
            inspector,
            &TargetCondition::Missing {
                target_path: action.target_path().clone(),
            },
        )?;
        if final_missing && (!cleanup_required || temporary_missing) {
            return Ok(RecoveryDecision::Failed);
        }
        return Ok(
            if !precondition
                && !final_missing
                && safely_observed_different(inspector, &action.postcondition())?
            {
                RecoveryDecision::Failed
            } else {
                RecoveryDecision::Uncertain
            },
        );
    }

    if action.kind() == ActionKind::ReplaceEffect {
        let postcondition = condition_holds(inspector, &action.postcondition())?;
        if postcondition && temporary_missing && action.publication_attempted() == Some(true) {
            return Ok(RecoveryDecision::Succeeded);
        }
        let cleanup_required = action.temporary_staged() == Some(true);
        let precondition = condition_holds(inspector, &action.precondition())?;
        if precondition && (!cleanup_required || temporary_missing) {
            return Ok(RecoveryDecision::Failed);
        }
        let final_missing = condition_holds(
            inspector,
            &TargetCondition::Missing {
                target_path: action.target_path().clone(),
            },
        )?;
        if final_missing && (!cleanup_required || temporary_missing) {
            return Ok(RecoveryDecision::Failed);
        }
        return Ok(
            if !precondition
                && !final_missing
                && safely_observed_different(inspector, &action.postcondition())?
            {
                RecoveryDecision::Failed
            } else {
                RecoveryDecision::Uncertain
            },
        );
    }

    if action.replacement_facts().is_some() {
        let postcondition = condition_holds(inspector, &action.postcondition())?;
        if postcondition && temporary_missing {
            return Ok(RecoveryDecision::Succeeded);
        }
        let precondition = condition_holds(inspector, &action.precondition())?;
        return Ok(if precondition && temporary_missing {
            RecoveryDecision::Failed
        } else {
            RecoveryDecision::Uncertain
        });
    }

    // Same-source ownership handoff has identical predicates: a matching link proves its state-only postcondition rather than a failed mutation.
    if condition_holds(inspector, &action.postcondition())? && temporary_missing {
        return Ok(RecoveryDecision::Succeeded);
    }
    if condition_holds(inspector, &action.precondition())? && temporary_missing {
        return Ok(RecoveryDecision::Failed);
    }
    Ok(RecoveryDecision::Uncertain)
}

fn safely_observed_different(
    inspector: &FileLinkInspector,
    expected: &TargetCondition,
) -> Result<bool, TargetInspectionError> {
    match expected {
        TargetCondition::ExpectedCopy {
            target_path,
            content_fingerprint,
        } => Ok(matches!(
            inspector
                .inspect_target_for_expected_copy(target_path, content_fingerprint)?
                .observation(),
            crate::domain::actual::CopyTargetObservation::OtherRegularFile { .. }
                | crate::domain::actual::CopyTargetObservation::OtherEntry { .. }
        )),
        TargetCondition::ExpectedLink {
            target_path,
            link_target,
        } => Ok(matches!(
            inspector
                .inspect_target_for_expected_link(target_path, link_target)?
                .observation(),
            TargetObservation::MatchingUnmanagedLink { .. }
                | TargetObservation::OtherLink { .. }
                | TargetObservation::OtherEntry { .. }
        )),
        TargetCondition::ExpectedDirectoryLink {
            target_path,
            link_target,
        } => Ok(matches!(
            inspector
                .inspect_target_for_expected_directory_link(target_path, link_target)?
                .observation(),
            TargetObservation::ExpectedLink { .. }
        )),
        TargetCondition::Missing { .. } => Ok(false),
    }
}

pub(super) fn condition_holds(
    inspector: &FileLinkInspector,
    condition: &TargetCondition,
) -> Result<bool, TargetInspectionError> {
    match condition {
        TargetCondition::ExpectedCopy {
            target_path,
            content_fingerprint,
        } => Ok(matches!(
            inspector
                .inspect_target_for_expected_copy(target_path, content_fingerprint)?
                .observation(),
            crate::domain::actual::CopyTargetObservation::ExpectedCopy { .. }
        )),
        TargetCondition::ExpectedDirectoryLink {
            target_path,
            link_target,
        } => Ok(matches!(
            inspector
                .inspect_target_for_expected_directory_link(target_path, link_target)?
                .observation(),
            TargetObservation::ExpectedLink { .. }
        )),
        TargetCondition::ExpectedLink { .. } | TargetCondition::Missing { .. } => {
            let expected = match condition {
                TargetCondition::ExpectedLink { link_target, .. } => link_target.clone(),
                TargetCondition::Missing { target_path } => LinkTarget::new(target_path.clone()),
                TargetCondition::ExpectedCopy { .. } => unreachable!("copy handled above"),
                TargetCondition::ExpectedDirectoryLink { .. } => {
                    unreachable!("directory link handled above")
                }
            };
            let actual =
                inspector.inspect_target_for_expected_link(condition.target_path(), &expected)?;
            Ok(match condition {
                TargetCondition::ExpectedLink { .. } => {
                    matches!(actual.observation(), TargetObservation::ExpectedLink { .. })
                }
                TargetCondition::Missing { .. } => {
                    matches!(actual.observation(), TargetObservation::Missing)
                }
                TargetCondition::ExpectedCopy { .. } => unreachable!("copy handled above"),
                TargetCondition::ExpectedDirectoryLink { .. } => {
                    unreachable!("directory link handled above")
                }
            })
        }
    }
}

#[cfg(test)]
mod tests;
