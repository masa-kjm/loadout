//! Coordinates update plans, approved observations, and durable task execution.

use std::collections::{BTreeMap, BTreeSet};

use super::queries::{self, TaskObserveRequest};
use super::task::{self, TaskActionBackend, TaskActionResult, TaskPrelaunchCheck};
use super::task_backend::TaskRepositoryBackend;
use crate::declaration::runtime_config::TaskObserveApproval;
use crate::domain::desired::ResolvedDesired;
use crate::domain::directory_copy::DirectoryCopyTarget;
use crate::domain::hashes::DesiredHash;
use crate::domain::ids::FullyQualifiedResourceId as ResourceId;
use crate::domain::known::KnownState;
use crate::domain::task::{TaskActualState, TaskObservationSource};
use crate::executor::task::{PreparedTask, preview_update};
use crate::inspection::directory_copy::{TreeObservation, observe_target};
use crate::inspection::task::{ObservationReporter, observe};
use crate::inspection::task_approval::ApprovalSet;
use crate::planner::{adoption::AdoptionObservations, update as planner};
use crate::resolver::{
    ResolverContext,
    directory_copy::{DirectoryCopyCandidate, bind_update_inputs},
};
use crate::state::repository::new_operation_id;
use crate::state::task_artifact::{
    PreparedTaskArtifact, prepare_task_update_artifact, verify_task_artifact,
};
use crate::state::task_document::{TaskDocumentError, TaskLockedDocument, TaskStateDocument};
use crate::state::task_record::{
    TaskActionKindRecord, TaskActionRecord, TaskActionStatusRecord, TaskConditionRecord,
    TaskObservationResultRecord, TaskObservationSourceRecord,
};

#[derive(Debug)]
pub(crate) enum UpdateError {
    Blocked(String),
    Execution(String),
}

impl UpdateError {
    fn blocked(error: impl ToString) -> Self {
        Self::Blocked(error.to_string())
    }

    fn execution(error: impl ToString) -> Self {
        Self::Execution(error.to_string())
    }
}

struct UpdateAction {
    record: TaskActionRecord,
    artifact: PreparedTaskArtifact,
    preview: PreparedTask,
}

struct Inputs {
    candidate: DirectoryCopyCandidate,
    desired_hash: DesiredHash,
    known: KnownState,
    plan: planner::UpdateRequirements,
    requests: BTreeMap<ResourceId, TaskObserveRequest>,
    actions: BTreeMap<ResourceId, UpdateAction>,
}

pub(crate) struct UpdateSession<'a> {
    context: &'a ResolverContext,
    locked: Option<TaskLockedDocument>,
    initial: TaskStateDocument,
    inputs: Inputs,
}

impl<'a> UpdateSession<'a> {
    pub(crate) fn prepare(
        context: &'a ResolverContext,
        dry_run: bool,
    ) -> Result<Self, UpdateError> {
        let directory = context.state_directory();
        let locked = if dry_run {
            None
        } else {
            Some(TaskLockedDocument::open(directory.clone()).map_err(UpdateError::blocked)?)
        };
        let initial = match &locked {
            Some(locked) => locked.document().clone(),
            None => TaskStateDocument::load(directory).map_err(UpdateError::blocked)?,
        };
        if let Some(operation) = initial.operation() {
            return Err(UpdateError::Blocked(format!(
                "active operation {} blocks update. Inspect it with loadout status or diff, then recover with loadout apply or inspect manual options with loadout resolve",
                operation.id()
            )));
        }
        let inputs = Inputs::prepare(context, &initial, None)?;
        Ok(Self {
            context,
            locked,
            initial,
            inputs,
        })
    }

    pub(crate) fn requests(&self) -> Vec<TaskObserveRequest> {
        self.inputs.requests.values().cloned().collect()
    }

    pub(crate) fn preflight(
        &self,
        approvals: &ApprovalSet,
        report: &mut ObservationReporter<'_>,
    ) -> Result<Vec<(&str, String)>, UpdateError> {
        let required = self.inputs.plan.resources().cloned().collect();
        self.inputs
            .observe(self.context, &self.initial, &required, approvals, report)?;
        if let Some(locked) = &self.locked
            && !self.inputs.actions.is_empty()
        {
            locked
                .preflight_update_writable()
                .map_err(UpdateError::blocked)?;
        }
        self.inputs
            .plan
            .graph
            .schedule
            .iter()
            .map(|id| {
                let parsed = ResourceId::parse(id).map_err(UpdateError::blocked)?;
                let command = self.inputs.actions[&parsed]
                    .preview
                    .command()
                    .map_err(UpdateError::blocked)?;
                Ok((id.as_str(), command))
            })
            .collect()
    }
}

impl UpdateSession<'_> {
    pub(crate) fn execute(
        self,
        approvals: &ApprovalSet,
        select: impl Fn() -> Result<ResolverContext, crate::loader::LoadError>,
        refresh_approvals: impl Fn() -> std::io::Result<ApprovalSet>,
        report: &mut ObservationReporter<'_>,
        mut report_process: impl FnMut(&str, &crate::executor::task::TaskRunOutcome),
    ) -> Result<usize, UpdateError> {
        let Some(locked) = self.locked else {
            return Err(UpdateError::Blocked("update session is read-only".into()));
        };
        let directory = self.context.state_directory();
        let path = directory.as_path();
        let check_inputs = |action: Option<&ResourceId>| -> Result<TaskStateDocument, UpdateError> {
            if &select().map_err(UpdateError::blocked)? != self.context {
                return Err(UpdateError::Blocked(
                    "selected configuration changed after preview".into(),
                ));
            }
            let current = TaskStateDocument::load(directory).map_err(UpdateError::blocked)?;
            let fresh = Inputs::prepare(self.context, &current, action)?;
            if !self.inputs.same_inputs(&fresh, action) {
                return Err(UpdateError::Blocked(
                    "update inputs changed after preview".into(),
                ));
            }
            Ok(current)
        };
        let initial_snapshot = self
            .initial
            .snapshot_bytes()
            .map_err(UpdateError::blocked)?;
        let check_initial = || -> Result<TaskStateDocument, UpdateError> {
            let current = check_inputs(None)?;
            if current.snapshot_bytes().map_err(UpdateError::blocked)? != initial_snapshot {
                return Err(UpdateError::Blocked(
                    "state changed after update preview".into(),
                ));
            }
            Ok(current)
        };
        let current = check_initial()?;
        let required = self.inputs.plan.resources().cloned().collect();
        self.inputs.observe(
            self.context,
            &current,
            &required,
            &refresh_approvals().map_err(UpdateError::blocked)?,
            report,
        )?;
        check_initial()?;
        let schedule = &self.inputs.plan.graph.schedule;
        let mut actions = Vec::with_capacity(schedule.len());
        for id in schedule {
            let parsed = ResourceId::parse(id).map_err(UpdateError::blocked)?;
            let action = &self.inputs.actions[&parsed];
            let artifact = action
                .artifact
                .publish(path)
                .map_err(UpdateError::execution)?;
            let execution =
                task::domain_execution(action.record.execution.as_ref().expect("update execution"));
            action
                .preview
                .recheck_published_artifact(
                    &execution,
                    &path.join(artifact.path).join("files/update"),
                    None,
                    None,
                )
                .map_err(|error| UpdateError::Blocked(format!("{id} runner changed: {error:?}")))?;
            let prepared =
                task::preflight_recorded_action::<TaskDocumentError>(path, &action.record)
                    .map_err(UpdateError::blocked)?;
            actions.push((parsed, action.record.clone(), prepared));
        }
        check_initial()?;
        self.inputs.require_approvals(
            &required,
            &refresh_approvals().map_err(UpdateError::blocked)?,
        )?;
        let observations = std::cell::RefCell::new(Vec::new());
        let buffer_observation = |id: &str, source, observation| {
            observations
                .borrow_mut()
                .push((id.to_owned(), source, observation));
        };
        let mut backend = TaskRepositoryBackend::from_lock(
            directory.clone(),
            locked,
            new_operation_id().as_str().to_owned(),
            self.inputs.desired_hash.as_str().to_owned(),
            self.inputs.plan.graph.clone(),
            |action, source, _: &std::path::Path| {
                let current =
                    refresh_approvals().map_err(|_| task::TaskObserveError::Unavailable)?;
                let mut observe = buffer_observation;
                task::observe_recorded_task_with(path, action, source, &current, &mut observe)
            },
        )
        .with_approvals(approvals.clone());
        let records = actions
            .iter()
            .map(|(_, record, _)| record.clone())
            .collect::<Vec<_>>();
        backend.begin(&records).map_err(UpdateError::execution)?;
        for (id, record, prepared) in actions {
            let mut recheck_issue = None;
            let result = task::execute_recorded_action_checked(
                path,
                &record,
                prepared,
                &mut backend,
                |check| {
                    let recheck = || -> Result<(), UpdateError> {
                        let state = check_inputs(Some(&id))?;
                        let prerequisites = &self.inputs.plan.prerequisites[&id];
                        let current = refresh_approvals().map_err(UpdateError::blocked)?;
                        let mut observe = buffer_observation;
                        match check {
                            TaskPrelaunchCheck::Prerequisites => self.inputs.observe(
                                self.context,
                                &state,
                                prerequisites,
                                &current,
                                &mut observe,
                            ),
                            TaskPrelaunchCheck::Inputs => {
                                self.inputs.require_approvals(prerequisites, &current)?;
                                self.inputs.require_approval(&id, &current)?;
                                let files = prerequisites
                                    .iter()
                                    .filter(|id| !self.inputs.requests.contains_key(*id))
                                    .cloned()
                                    .collect();
                                self.inputs.verify_observations(
                                    self.context,
                                    &files,
                                    &TaskActualState::default(),
                                )
                            }
                        }
                    };
                    recheck().map_err(|error| {
                        recheck_issue = Some(error);
                        TaskDocumentError::Invalid("update prerequisite changed")
                    })
                },
            )
            .map_err(UpdateError::execution)?;
            if result != TaskActionResult::Succeeded {
                backend
                    .abort_after(&record)
                    .map_err(UpdateError::execution)?;
            }
            for (id, source, observation) in observations.take() {
                report(&id, source, observation);
            }
            if let Some(outcome) = backend.take_process_output() {
                report_process(id.as_str(), &outcome);
            }
            if result != TaskActionResult::Succeeded {
                if result == TaskActionResult::FailedBeforeLaunch {
                    backend.finish().map_err(UpdateError::execution)?;
                    let message = match recheck_issue {
                        Some(UpdateError::Blocked(message) | UpdateError::Execution(message)) => {
                            message
                        }
                        None => "precondition or runner changed".to_owned(),
                    };
                    return Err(UpdateError::Execution(format!(
                        "{id} failed its immediate recheck. {message}"
                    )));
                }
                return Err(UpdateError::Execution(format!(
                    "{id} is uncertain. Inspect the active operation with loadout status or diff"
                )));
            }
        }
        backend.finish().map_err(UpdateError::execution)?;
        Ok(records.len())
    }
}

impl Inputs {
    fn prepare(
        context: &ResolverContext,
        state: &TaskStateDocument,
        action: Option<&ResourceId>,
    ) -> Result<Self, UpdateError> {
        let environment = queries::load_environment(context)
            .map_err(|error| UpdateError::Blocked(format!("{error:?}")))?;
        let bound = bind_update_inputs(context, &environment).map_err(UpdateError::blocked)?;
        let known = state.file_known().map_err(UpdateError::blocked)?;
        let known_trees = state.directory_copy_known().map_err(UpdateError::blocked)?;
        let directory = context.state_directory().as_path();
        let known_tasks =
            queries::planner_known_tasks(state, directory).map_err(UpdateError::blocked)?;
        let selected =
            planner::select_prerequisites(bound.candidate_ids(), bound.orchestration(), &known)
                .map_err(UpdateError::blocked)?;
        let required = selected.values().flatten().cloned().collect();
        let desired_hash = bound.desired_hash().map_err(UpdateError::blocked)?;
        let mut candidate = bound
            .resolve_required_files(&required)
            .map_err(UpdateError::blocked)?;
        candidate
            .claims
            .add_known(&known, &known_trees)
            .map_err(UpdateError::blocked)?;
        let resolved = &candidate.existing;
        let plan = planner::prepare(
            selected,
            resolved.desired(),
            &candidate.directory_copies,
            &known,
            &known_tasks,
            &known_trees,
        )
        .map_err(UpdateError::blocked)?;
        let environment_path = context
            .environment_config_path()
            .as_path()
            .to_str()
            .ok_or_else(|| UpdateError::Blocked("configuration path is not UTF-8".into()))?;
        let mut requests = BTreeMap::new();
        for id in plan.resources() {
            let Some(member) = state.task_known(id.as_str()) else {
                continue;
            };
            let approval_environment = if plan.prerequisites.contains_key(id) {
                environment_path
            } else {
                &member.effect.environment_config
            };
            let old_observe =
                member.effect.observe.as_ref().ok_or_else(|| {
                    UpdateError::Blocked(format!("{id} lacks a recorded observe"))
                })?;
            let approval = TaskObserveApproval::new(
                approval_environment.to_owned(),
                id.as_str().to_owned(),
                member.effect.observe_hash.clone(),
            )
            .map_err(UpdateError::blocked)?;
            let execution_json =
                serde_json::to_string(old_observe).map_err(UpdateError::blocked)?;
            requests.insert(
                id.clone(),
                TaskObserveRequest {
                    approval,
                    execution_json,
                },
            );
        }
        let mut actions = BTreeMap::new();
        for (id, predecessors) in plan
            .prerequisites
            .iter()
            .filter(|(id, _)| action.is_none_or(|current| current == *id))
        {
            let pinned = resolved
                .pin_task_update(id)
                .map_err(UpdateError::blocked)?
                .ok_or_else(|| UpdateError::Blocked(format!("{id} lacks update inputs")))?;
            let preview = preview_update(&pinned.execution).map_err(|error| {
                UpdateError::Blocked(format!("{id} runner preflight failed: {error:?}"))
            })?;
            let artifact = prepare_task_update_artifact(id, &pinned.execution, &pinned.proofs)
                .map_err(UpdateError::blocked)?;
            let member = state
                .task_known(id.as_str())
                .expect("planner requires matching Known");
            let predicate = TaskConditionRecord::TaskObservation {
                source: TaskObservationSourceRecord::Old,
                result: TaskObservationResultRecord::Satisfied,
            };
            let execution = serde_json::to_value(&pinned.execution)
                .and_then(serde_json::from_value)
                .map_err(UpdateError::blocked)?;
            let record = TaskActionRecord {
                kind: TaskActionKindRecord::Update,
                resource_id: id.as_str().to_owned(),
                environment_config: environment_path.to_owned(),
                definition_hash: member.definition_hash.clone(),
                old_definition_hash: Some(member.definition_hash.clone()),
                old_effect: Some(member.effect.clone()),
                final_effect: None,
                artifact: member.effect.artifact.clone(),
                update_artifact: Some(artifact.reference().clone()),
                update_prerequisites: Some(
                    predecessors
                        .iter()
                        .map(|id| id.as_str().to_owned())
                        .collect(),
                ),
                execution: Some(execution),
                capture: None,
                precondition: predicate,
                postcondition: predicate,
                launch_attempted: false,
                verified_outcome: None,
                status: TaskActionStatusRecord::Pending,
            };
            actions.insert(
                id.clone(),
                UpdateAction {
                    record,
                    artifact,
                    preview,
                },
            );
        }
        Ok(Self {
            candidate,
            desired_hash,
            known,
            plan,
            requests,
            actions,
        })
    }

    fn same_inputs(&self, fresh: &Self, action: Option<&ResourceId>) -> bool {
        let desired = self.candidate.existing.desired();
        let current = fresh.candidate.existing.desired();
        self.desired_hash == fresh.desired_hash
            && desired.root_profile() == current.root_profile()
            && desired.orchestration() == current.orchestration()
            && self.candidate.claims == fresh.candidate.claims
            && self.known == fresh.known
            && self.plan == fresh.plan
            && self.requests == fresh.requests
            && fresh.actions.len() == action.map_or(self.actions.len(), |_| 1)
            && fresh.actions.iter().all(|(id, current)| {
                self.actions.get(id).is_some_and(|action| {
                    action.record == current.record && action.preview == current.preview
                })
            })
    }

    fn require_approval(
        &self,
        id: &ResourceId,
        approvals: &ApprovalSet,
    ) -> Result<(), UpdateError> {
        if self
            .requests
            .get(id)
            .is_some_and(|request| !approvals.is_allowed(&request.approval))
        {
            return Err(UpdateError::Blocked(format!(
                "observation permission is required for {id}"
            )));
        }
        Ok(())
    }

    fn require_approvals(
        &self,
        ids: &BTreeSet<ResourceId>,
        approvals: &ApprovalSet,
    ) -> Result<(), UpdateError> {
        ids.iter()
            .try_for_each(|id| self.require_approval(id, approvals))
    }

    fn observe(
        &self,
        context: &ResolverContext,
        state: &TaskStateDocument,
        required: &BTreeSet<ResourceId>,
        approvals: &ApprovalSet,
        report: &mut ObservationReporter<'_>,
    ) -> Result<(), UpdateError> {
        self.require_approvals(required, approvals)?;
        let mut tasks = TaskActualState::default();
        for id in required {
            if !self.requests.contains_key(id) {
                continue;
            }
            let member = state
                .task_known(id.as_str())
                .ok_or_else(|| UpdateError::Blocked(format!("{id} lacks Known")))?;
            let artifact = verify_task_artifact(
                context.state_directory().as_path(),
                id,
                &member.effect.artifact,
            )
            .map_err(UpdateError::blocked)?;
            let old_observe =
                member.effect.observe.as_ref().ok_or_else(|| {
                    UpdateError::Blocked(format!("{id} lacks a recorded observe"))
                })?;
            let observation = observe(
                &task::domain_execution(old_observe),
                true,
                Some(&artifact.root().join("files/observe")),
            );
            let source = if self.plan.prerequisites.contains_key(id) {
                TaskObservationSource::Desired
            } else {
                TaskObservationSource::Old
            };
            tasks
                .insert(id.clone(), source, observation.actual)
                .map_err(|error| UpdateError::Blocked(format!("{error:?}")))?;
            report(id.as_str(), source, observation);
        }

        self.verify_observations(context, required, &tasks)
    }

    fn verify_observations(
        &self,
        context: &ResolverContext,
        required: &BTreeSet<ResourceId>,
        tasks: &TaskActualState,
    ) -> Result<(), UpdateError> {
        if required.is_empty() {
            return Ok(());
        }
        let mut disjoint = BTreeSet::new();
        let claims = &self.candidate.claims;
        for claim in claims
            .files
            .iter()
            .filter(|claim| required.contains(&claim.resource_id))
        {
            claims
                .verify_update_prerequisite_claim(claim, required)
                .map_err(|error| UpdateError::Blocked(format!("{error:?}")))?;
            disjoint.insert(claim.resource_id.clone());
        }
        let desired = ResolvedDesired::new(
            self.candidate.existing.desired().root_profile().clone(),
            std::iter::empty::<crate::domain::desired::ResolvedResource>(),
        )
        .map_err(UpdateError::blocked)?;
        let known = KnownState::new(
            self.known
                .variants()
                .filter(|effect| required.contains(effect.resource_id()))
                .cloned(),
        )
        .map_err(UpdateError::blocked)?;
        let (files, directory_links) = super::directory_copy::observe_existing_files(
            &desired,
            &known,
            context.home_directory().as_path(),
        )
        .map_err(|error| UpdateError::Blocked(format!("{error:?}")))?;
        let mut trees = BTreeMap::new();
        for tree in self
            .candidate
            .directory_copies
            .iter()
            .filter(|tree| required.contains(&tree.resource_id))
        {
            let path = &tree.definition.target_path;
            let observed = observe_target(&claims.declared_home, &claims.canonical_home, path);
            let TreeObservation::Complete(observed) = observed else {
                return Err(UpdateError::Blocked(format!(
                    "{} prerequisite is unavailable at {path}",
                    tree.resource_id
                )));
            };
            trees.insert(
                path.clone(),
                DirectoryCopyTarget::Complete(observed.manifest.fingerprint().clone()),
            );
        }
        self.plan
            .verify(
                required,
                &AdoptionObservations {
                    files: &files,
                    directory_links: &directory_links,
                    trees: &trees,
                    tasks,
                    disjoint: &disjoint,
                },
            )
            .map_err(UpdateError::blocked)
    }
}
