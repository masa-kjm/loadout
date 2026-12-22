//! Coordinates explicit batch adoption while holding the lifecycle lock.

use std::collections::{BTreeMap, BTreeSet};

use crate::application::queries::{self, QueryError, TaskObserveRequest};
use crate::declaration::runtime_config::TaskObserveApproval;
use crate::domain::desired::{ResolvedDesired, ResolvedResource};
use crate::domain::directory_copy::DirectoryCopyTarget;
use crate::domain::hashes::{task_definition_hash, task_observe_hash};
use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::known::KnownState;
use crate::domain::task::{TaskActualState, TaskObservationSource};
use crate::inspection::directory_copy::{TreeObservation, observe_target};
use crate::inspection::path_claims::ClaimIssue;
use crate::inspection::task::{self, ObservationReporter};
use crate::inspection::task_approval::ApprovalSet;
use crate::loader::LoadError;
use crate::planner::adoption::{
    self, AdoptionObservations, AdoptionProposal, AdoptionRequirements,
};
use crate::resolver::ResolverContext;
use crate::resolver::directory_copy::{DirectoryCopyCandidate, resolve_candidate_for_apply};
use crate::state::task_artifact::{
    PreparedTaskArtifact, TaskArtifactError, prepare_task_artifact, verify_task_artifact,
};
use crate::state::task_document::{AdoptionStateError, LockedAdoption, TaskStateDocument};
use crate::state::task_record::{
    TaskArtifactManifestRecord, TaskEffectKind, TaskKnownEffect, TaskKnownMember, TaskKnownOrigin,
    TaskRemovalModeRecord, TaskRemovalRecord,
};

#[derive(Debug)]
pub(crate) enum AdoptionError {
    State(AdoptionStateError),
    Input(QueryError),
    Claim(ClaimIssue),
    Rejected(String),
    Changed,
    SelectionChanged,
    SelectionUnavailable(LoadError),
    ArtifactPublication(TaskArtifactError),
}

impl From<AdoptionStateError> for AdoptionError {
    fn from(error: AdoptionStateError) -> Self {
        Self::State(error)
    }
}

struct PlannedInputs {
    candidate: DirectoryCopyCandidate,
    known: KnownState,
    requirements: AdoptionRequirements,
    requests: Vec<TaskObserveRequest>,
    tasks: BTreeMap<FullyQualifiedResourceId, TaskKnownMember>,
    artifacts: BTreeMap<FullyQualifiedResourceId, PreparedTaskArtifact>,
}

pub(crate) struct AdoptionSession<'a> {
    context: &'a ResolverContext,
    ids: &'a [FullyQualifiedResourceId],
    state: LockedAdoption,
    inputs: PlannedInputs,
}

pub(crate) struct ConfirmableAdoption<'a> {
    session: AdoptionSession<'a>,
    proposal: AdoptionProposal,
}

impl<'a> AdoptionSession<'a> {
    pub(crate) fn prepare(
        context: &'a ResolverContext,
        ids: &'a [FullyQualifiedResourceId],
    ) -> Result<Self, AdoptionError> {
        let state = LockedAdoption::open(context.state_directory().clone())?;
        let inputs = prepare(context, ids, state.document())?;
        Ok(Self {
            context,
            ids,
            state,
            inputs,
        })
    }

    pub(crate) fn required_observes(&self) -> &[TaskObserveRequest] {
        &self.inputs.requests
    }

    pub(crate) fn propose(
        self,
        approvals: &ApprovalSet,
        report: &mut ObservationReporter<'_>,
    ) -> Result<ConfirmableAdoption<'a>, AdoptionError> {
        // Ensure no observer runs if any member of the combined approval set was denied.
        ensure_approved(&self.inputs.requests, approvals)?;
        let document = self.state.recheck()?;
        if !self.inputs.requests.is_empty() {
            let refreshed = prepare(self.context, self.ids, &document)?;
            if !self.inputs.same_premises(&refreshed) {
                return Err(AdoptionError::Changed);
            }
        }
        let proposal = self
            .inputs
            .observe(self.context, &document, approvals, report)?;
        Ok(ConfirmableAdoption {
            session: self,
            proposal,
        })
    }
}

impl ConfirmableAdoption<'_> {
    pub(crate) fn proposal(&self) -> &AdoptionProposal {
        &self.proposal
    }

    pub(crate) fn tasks(&self) -> &BTreeMap<FullyQualifiedResourceId, TaskKnownMember> {
        &self.session.inputs.tasks
    }

    pub(crate) fn commit(
        self,
        approvals: &ApprovalSet,
        select_context: impl Fn() -> Result<ResolverContext, LoadError>,
        report: &mut ObservationReporter<'_>,
    ) -> Result<usize, AdoptionError> {
        let Self { session, proposal } = self;
        let AdoptionSession {
            context,
            ids,
            state,
            inputs,
        } = session;
        let recheck_selection = || {
            let selected = select_context().map_err(AdoptionError::SelectionUnavailable)?;
            if &selected != context {
                return Err(AdoptionError::SelectionChanged);
            }
            Ok(())
        };
        recheck_selection()?;
        let directory = context.state_directory().as_path();
        for artifact in inputs.artifacts.values() {
            artifact
                .publish(directory)
                .map_err(AdoptionError::ArtifactPublication)?;
        }
        let document = state.recheck()?;
        let refreshed = prepare(context, ids, &document)?;
        if !inputs.same_premises(&refreshed) {
            return Err(AdoptionError::Changed);
        }
        ensure_approved(&refreshed.requests, approvals)?;
        let checked = refreshed.observe(context, &document, approvals, report)?;
        if checked != proposal {
            return Err(AdoptionError::Changed);
        }
        // An author-controlled observe could have changed declaration inputs while it ran.
        if !refreshed.requests.is_empty() {
            let latest = prepare(context, ids, &state.recheck()?)?;
            if !refreshed.same_premises(&latest) {
                return Err(AdoptionError::Changed);
            }
        }
        let count = checked.additions().len();
        recheck_selection()?;
        state.publish(&checked, refreshed.tasks)?;
        Ok(count)
    }
}

fn ensure_approved(
    requests: &[TaskObserveRequest],
    approvals: &ApprovalSet,
) -> Result<(), AdoptionError> {
    if let Some(request) = requests
        .iter()
        .find(|request| !approvals.is_allowed(&request.approval))
    {
        return Err(rejected(format!(
            "observation permission is required for {}",
            request.approval.resource_id()
        )));
    }
    Ok(())
}

fn prepare(
    context: &ResolverContext,
    ids: &[FullyQualifiedResourceId],
    document: &TaskStateDocument,
) -> Result<PlannedInputs, AdoptionError> {
    let environment = queries::load_environment(context).map_err(AdoptionError::Input)?;
    let mut candidate = resolve_candidate_for_apply(context, &environment, None, true)
        .map_err(|error| AdoptionError::Input(QueryError::Resolution(error)))?;
    let state_directory = context.state_directory().as_path();
    let known = document.file_known().map_err(AdoptionStateError::Invalid)?;
    let known_trees = document
        .directory_copy_known()
        .map_err(AdoptionStateError::Invalid)?;
    let known_tasks = queries::planner_known_tasks(document, state_directory)
        .map_err(AdoptionStateError::Invalid)?;
    candidate
        .claims
        .add_known(&known, &known_trees)
        .map_err(|error| AdoptionError::Input(QueryError::Resolution(error)))?;
    candidate.existing.extend_task_artifact_exclusions(
        known_trees
            .iter()
            .map(|tree| tree.definition.target_path.clone()),
    );
    let desired = candidate.existing.desired();
    let requirements = adoption::prepare(
        ids,
        desired,
        &candidate.directory_copies,
        &known,
        &known_tasks,
        &known_trees,
    )
    .map_err(AdoptionError::Rejected)?;
    let environment_path = context.environment_config_path().as_path().to_str();
    let mut requests = Vec::new();
    let mut tasks = BTreeMap::new();
    let mut artifacts = BTreeMap::new();
    for resource in selected_effects(desired, &requirements.selected) {
        let ResolvedResource::Task(task) = resource else {
            continue;
        };
        let id = task.resource_id();
        let environment_path =
            environment_path.ok_or_else(|| rejected("task configuration path is not UTF-8"))?;
        let proofs = candidate
            .existing
            .verified_task_sources()
            .get(id)
            .map_or(&[][..], Vec::as_slice);
        let artifact =
            prepare_task_artifact(task, proofs).map_err(|error| rejected(error.to_string()))?;
        let manifest: TaskArtifactManifestRecord =
            serde_json::from_slice(artifact.manifest_bytes())
                .map_err(|error| rejected(error.to_string()))?;
        let member = TaskKnownMember {
            definition_hash: task_definition_hash(task).as_str().to_owned(),
            effect: TaskKnownEffect {
                kind: TaskEffectKind::Task,
                environment_config: environment_path.to_owned(),
                observe_hash: task_observe_hash(task).as_str().to_owned(),
                observe: Some(manifest.observe.clone()),
                effect_key: task.effect_key().map(str::to_owned),
                artifact: artifact.reference().clone(),
                removal: match manifest.removal {
                    TaskRemovalRecord::Persistent => TaskRemovalModeRecord::Persistent,
                    TaskRemovalRecord::Remove { .. } => TaskRemovalModeRecord::Remove,
                },
                managed_data: BTreeMap::new(),
                origin: TaskKnownOrigin::Adoption,
                resolution_id: None,
            },
        };
        member
            .validate(id.as_str(), &manifest)
            .map_err(|error| rejected(format!("invalid adopted task Known: {error:?}")))?;
        requests.push(observe_request(id, &member, task.observe())?);
        tasks.insert(id.clone(), member);
        artifacts.insert(id.clone(), artifact);
    }
    for id in &requirements.prerequisites {
        if let Some(member) = document.task_known(id.as_str()) {
            let observe = member
                .effect
                .observe
                .as_ref()
                .ok_or_else(|| rejected(format!("{id} lacks its recorded observe")))?;
            requests.push(observe_request(id, member, observe)?);
        }
    }
    Ok(PlannedInputs {
        candidate,
        known,
        requirements,
        requests,
        tasks,
        artifacts,
    })
}

fn observe_request(
    id: &FullyQualifiedResourceId,
    member: &TaskKnownMember,
    execution: &impl serde::Serialize,
) -> Result<TaskObserveRequest, AdoptionError> {
    Ok(TaskObserveRequest {
        approval: TaskObserveApproval::new(
            member.effect.environment_config.clone(),
            id.as_str().to_owned(),
            member.effect.observe_hash.clone(),
        )
        .map_err(AdoptionError::Rejected)?,
        execution_json: serde_json::to_string(execution)
            .map_err(|error| rejected(error.to_string()))?,
    })
}

fn selected_effects<'a>(
    desired: &'a ResolvedDesired,
    ids: &'a BTreeSet<FullyQualifiedResourceId>,
) -> impl Iterator<Item = &'a ResolvedResource> {
    desired
        .variants()
        .iter()
        .filter(|resource| ids.contains(resource.resource_id()))
}

impl PlannedInputs {
    fn same_premises(&self, other: &Self) -> bool {
        self.candidate == other.candidate
            && self.requests == other.requests
            && self.tasks == other.tasks
    }

    fn observe(
        &self,
        context: &ResolverContext,
        document: &TaskStateDocument,
        approvals: &ApprovalSet,
        report: &mut ObservationReporter<'_>,
    ) -> Result<AdoptionProposal, AdoptionError> {
        let resolved = &self.candidate.existing;
        let selection = &self.requirements.selected;
        let prerequisites = &self.requirements.prerequisites;
        let mut task_actual = TaskActualState::default();
        for resource in selected_effects(resolved.desired(), selection) {
            let ResolvedResource::Task(task) = resource else {
                continue;
            };
            let observation =
                queries::observe_desired_task(task, Some(resolved), true, &self.known);
            let source = TaskObservationSource::Desired;
            task_actual
                .insert(task.resource_id().clone(), source, observation.actual)
                .map_err(|error| rejected(format!("{error:?}")))?;
            report(task.resource_id().as_str(), source, observation);
        }
        for id in prerequisites {
            let Some(member) = document.task_known(id.as_str()) else {
                continue;
            };
            let observe = member
                .effect
                .observe
                .as_ref()
                .ok_or_else(|| rejected(format!("{id} lacks its recorded observe")))?;
            let request = observe_request(id, member, observe)?;
            ensure_approved(&[request], approvals)?;
            let artifact = verify_task_artifact(
                context.state_directory().as_path(),
                id,
                &member.effect.artifact,
            )
            .map_err(|error| rejected(error.to_string()))?;
            let root = artifact.root().join("files").join("observe");
            let observation =
                task::observe(&super::task::domain_execution(observe), true, Some(&root));
            let source = TaskObservationSource::Old;
            task_actual
                .insert(id.clone(), source, observation.actual)
                .map_err(|error| rejected(format!("{error:?}")))?;
            report(id.as_str(), source, observation);
        }
        let mut disjoint = BTreeSet::new();
        let claims = &self.candidate.claims;
        for claim in claims.files.iter().filter(|claim| {
            selection.contains(&claim.resource_id) || prerequisites.contains(&claim.resource_id)
        }) {
            claims
                .verify_adoption_claim(claim)
                .map_err(AdoptionError::Claim)?;
            disjoint.insert(claim.resource_id.clone());
        }
        let desired = ResolvedDesired::new(
            resolved.desired().root_profile().clone(),
            selected_effects(resolved.desired(), selection).cloned(),
        )
        .map_err(|error| rejected(error.to_string()))?;
        let known = KnownState::new(
            self.known
                .variants()
                .filter(|resource| prerequisites.contains(resource.resource_id()))
                .cloned(),
        )
        .map_err(|error| rejected(error.to_string()))?;
        let (files, directory_links) = super::directory_copy::observe_existing_files(
            &desired,
            &known,
            context.home_directory().as_path(),
        )
        .map_err(AdoptionError::Input)?;

        let mut trees = BTreeMap::new();
        for tree in self.candidate.directory_copies.iter().filter(|tree| {
            selection.contains(&tree.resource_id) || prerequisites.contains(&tree.resource_id)
        }) {
            let path = &tree.definition.target_path;
            match observe_target(&claims.declared_home, &claims.canonical_home, path) {
                TreeObservation::Complete(observed) if observed.manifest == tree.source_tree => {
                    trees.insert(
                        path.clone(),
                        DirectoryCopyTarget::Complete(observed.manifest.fingerprint().clone()),
                    );
                }
                observation => {
                    return Err(rejected(format!(
                        "{} does not exactly match its source tree at {path} ({observation})",
                        tree.resource_id
                    )));
                }
            }
        }
        self.requirements
            .propose(AdoptionObservations {
                files: &files,
                directory_links: &directory_links,
                trees: &trees,
                tasks: &task_actual,
                disjoint: &disjoint,
            })
            .map_err(AdoptionError::Rejected)
    }
}

fn rejected(message: impl Into<String>) -> AdoptionError {
    AdoptionError::Rejected(message.into())
}
