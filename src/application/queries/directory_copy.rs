//! Read-only query paths for the schema-8 candidate.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::application::directory_copy::{observe_existing_files, plan_candidate};
use crate::declaration::profile::ProfileGeneration;
use crate::domain::actual::ParentSafety;
use crate::domain::directory_copy::{
    KnownDirectoryCopy, ResolvedDirectoryCopy, TreeFingerprint, TreeManifest,
};
use crate::domain::paths::ResolvedPath;
use crate::inspection::directory_copy::{TreeObservation, observe_target, target_parent_safety};
use crate::resolver::directory_copy::{
    DirectoryCopyCandidate, resolve_candidate, resolve_candidate_for_apply,
};

use super::*;

const GENERATION: ProfileGeneration = ProfileGeneration::DirectoryCopyCandidate;

#[derive(Debug)]
pub(crate) struct CandidateDesiredResourcesReport {
    pub(crate) existing: DesiredResourcesReport,
    pub(crate) directory_copies: Vec<ResolvedDirectoryCopy>,
}

#[derive(Debug)]
pub(crate) struct CandidateKnownResourcesReport {
    pub(crate) existing: KnownResourcesReport,
    pub(crate) directory_copies: Vec<KnownDirectoryCopy>,
}

#[derive(Debug)]
pub(crate) struct CandidateInspectionReport {
    pub(crate) existing: TaskInspectionReport,
    pub(crate) directory_copies: Vec<DirectoryCopyInspectionRow>,
}

#[derive(Debug)]
pub(crate) struct DirectoryCopyInspectionRow {
    pub(crate) resource_id: FullyQualifiedResourceId,
    pub(crate) desired: Option<ResolvedDirectoryCopy>,
    pub(crate) known: Option<KnownDirectoryCopy>,
    pub(crate) target_path: ResolvedPath,
    pub(crate) actual: Option<DirectoryCopyObservation>,
    pub(crate) source_changes: Option<Vec<TreeChange>>,
    pub(crate) target_changes: Option<Vec<TreeChange>>,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum DirectoryCopyObservation {
    Missing,
    NonDirectory,
    Expected(TreeFingerprint),
    MatchingUnmanaged(TreeFingerprint),
    OtherTree(TreeFingerprint),
    UnsafeTree {
        path: PathBuf,
    },
    UnsafeParent {
        path: PathBuf,
        safety: ParentSafety,
    },
    Unavailable {
        reason: DirectoryCopyUnavailable,
        path: Option<PathBuf>,
        message: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DirectoryCopyUnavailable {
    InspectorInitialization,
    ObservationFailed,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct TreeChange {
    pub(crate) path: Vec<String>,
    pub(crate) change: TreeChangeKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TreeChangeKind {
    Added,
    Removed,
    Changed,
}

fn compare_trees(baseline: &TreeManifest, observed: &TreeManifest) -> Vec<TreeChange> {
    let old = baseline
        .entries()
        .iter()
        .map(|entry| (&entry.path, &entry.kind))
        .collect::<BTreeMap<_, _>>();
    let new = observed
        .entries()
        .iter()
        .map(|entry| (&entry.path, &entry.kind))
        .collect::<BTreeMap<_, _>>();
    old.keys()
        .chain(new.keys())
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|path| {
            let change = match (old.get(path), new.get(path)) {
                (None, Some(_)) => TreeChangeKind::Added,
                (Some(_), None) => TreeChangeKind::Removed,
                (Some(before), Some(after)) if before != after => TreeChangeKind::Changed,
                _ => return None,
            };
            Some(TreeChange {
                path: path.clone(),
                change,
            })
        })
        .collect()
}

fn resolve_desired(request: &DeclarationRequest) -> Result<DirectoryCopyCandidate, QueryError> {
    let environment = load_environment(&request.context)?;
    resolve_candidate(&request.context, &environment, request.root.as_deref())
        .map_err(QueryError::Resolution)
}

pub(crate) fn validate(request: &ValidationRequest) -> Result<ValidationReport, QueryError> {
    let environment = load_environment(&request.context)?;
    let resolve = |root: Option<&str>| {
        resolve_candidate_for_apply(&request.context, &environment, root, true)
    };
    match &request.selection {
        ValidationSelection::Root(root) => {
            let resolved = resolve(root.as_deref())?;
            Ok(ValidationReport {
                profiles: vec![(resolved.existing.desired().root_profile().clone(), Ok(()))],
                checked_instances: resolved.existing.checked_instances().to_vec(),
            })
        }
        ValidationSelection::All => {
            let roots = resolver::discovered_roots_for_generation(
                &request.context,
                &environment,
                GENERATION,
            )?;
            let profiles = roots
                .into_iter()
                .map(|root| {
                    let result = resolve(Some(root.as_str())).map(|_| ());
                    (root, result)
                })
                .collect();
            Ok(ValidationReport {
                profiles,
                checked_instances: Vec::new(),
            })
        }
    }
}

pub(crate) fn profiles(context: &ResolverContext) -> Result<ProfileListReport, QueryError> {
    let environment = load_environment(context)?;
    Ok(ProfileListReport {
        profiles: resolver::declared_profiles_for_generation(context, &environment, GENERATION)?,
    })
}

pub(crate) fn profile(
    context: &ResolverContext,
    id: &ProfileId,
) -> Result<Option<ProfileShowReport>, QueryError> {
    Ok(profiles(context)?
        .profiles
        .into_iter()
        .find(|profile| profile.id() == id)
        .map(|profile| ProfileShowReport { profile }))
}

fn configuration(context: &ResolverContext) -> Result<EnvironmentConfig, QueryError> {
    validate_configuration(context, load_environment(context)?)
}

pub(super) fn validate_configuration(
    context: &ResolverContext,
    environment: EnvironmentConfig,
) -> Result<EnvironmentConfig, QueryError> {
    resolver::resolved_store_paths(context, &environment)?;
    if let Some(default) = environment.default_profile() {
        resolve_candidate_for_apply(context, &environment, Some(default), true)?;
    } else {
        resolver::discovered_roots_for_generation(context, &environment, GENERATION)?;
    }
    Ok(environment)
}

pub(crate) fn configuration_report(
    context: &ResolverContext,
) -> Result<ConfigurationReport, QueryError> {
    configuration_report_for(context, &configuration(context)?)
}

pub(crate) fn configuration_value(
    context: &ResolverContext,
    field: &str,
) -> Result<ConfigurationValueReport, QueryError> {
    configuration_value_for(context, &configuration(context)?, field)
}

pub(crate) fn desired_resources(
    request: &DeclarationRequest,
) -> Result<CandidateDesiredResourcesReport, QueryError> {
    let candidate = resolve_desired(request)?;
    let desired = candidate.existing.desired();
    Ok(CandidateDesiredResourcesReport {
        existing: DesiredResourcesReport {
            root_profile: desired.root_profile().clone(),
            resources: desired.variants().to_vec(),
            orchestration: desired.orchestration().resources().to_vec(),
        },
        directory_copies: candidate.directory_copies,
    })
}

pub(crate) fn known_resources(
    state_directory: &ResolvedPath,
) -> Result<CandidateKnownResourcesReport, QueryError> {
    let state = load_state(state_directory)?;
    Ok(CandidateKnownResourcesReport {
        existing: KnownResourcesReport {
            resources: state
                .file_known()
                .map_err(QueryError::TaskState)?
                .variants()
                .cloned()
                .collect(),
            tasks: state
                .task_known_entries()
                .map(|(id, record)| (id.to_owned(), record.clone()))
                .collect(),
        },
        directory_copies: state
            .directory_copy_known()
            .map_err(QueryError::TaskState)?,
    })
}

fn load_state(path: &ResolvedPath) -> Result<TaskStateDocument, QueryError> {
    TaskStateDocument::load_directory_copy(path).map_err(QueryError::TaskState)
}

pub(crate) fn status(
    request: &DeclarationRequest,
    approvals: &ApprovalSet,
    reporter: &mut ObservationReporter<'_>,
) -> Result<CandidateInspectionReport, QueryError> {
    let context = &request.context;
    let state = load_state(context.state_directory())?;
    let mut candidate = match resolve_desired(request) {
        Ok(candidate) => candidate,
        Err(error) => {
            return Ok(CandidateInspectionReport {
                existing: unavailable_task_report(state.operation().cloned(), error),
                directory_copies: Vec::new(),
            });
        }
    };
    candidate.existing.extend_task_artifact_exclusions(
        state
            .directory_copy_known()
            .map_err(QueryError::TaskState)?
            .into_iter()
            .map(|tree| tree.definition.target_path),
    );
    let config = if has_task_observations(candidate.existing.desired(), &state) {
        environment_id(context)?
    } else {
        ""
    };
    inspection(
        context.home_directory(),
        context.state_directory(),
        &state,
        Some((&candidate, config)),
        approvals,
        reporter,
    )
}

pub(crate) fn diff(
    home: &ResolvedPath,
    state_directory: &ResolvedPath,
    approvals: &ApprovalSet,
    reporter: &mut ObservationReporter<'_>,
) -> Result<CandidateInspectionReport, QueryError> {
    let state = load_state(state_directory)?;
    inspection(home, state_directory, &state, None, approvals, reporter)
}

fn environment_id(context: &ResolverContext) -> Result<&str, QueryError> {
    context
        .environment_config_path()
        .as_path()
        .to_str()
        .ok_or(QueryError::TaskState(TaskDocumentError::Invalid(
            "task environment configuration path is not UTF-8",
        )))
}

fn has_task_observations(desired: &ResolvedDesired, state: &TaskStateDocument) -> bool {
    desired
        .variants()
        .iter()
        .any(|resource| matches!(resource, ResolvedResource::Task(_)))
        || state.task_known_entries().next().is_some()
}

fn inspection(
    home: &ResolvedPath,
    state_directory: &ResolvedPath,
    state: &TaskStateDocument,
    selected: Option<(&DirectoryCopyCandidate, &str)>,
    approvals: &ApprovalSet,
    reporter: &mut ObservationReporter<'_>,
) -> Result<CandidateInspectionReport, QueryError> {
    let known = state.file_known().map_err(QueryError::TaskState)?;
    let known_trees = state
        .directory_copy_known()
        .map_err(QueryError::TaskState)?;
    let known_tree_ids = known_trees
        .iter()
        .map(|tree| &tree.resource_id)
        .collect::<BTreeSet<_>>();
    let resolved = selected.map(|(candidate, _)| &candidate.existing);
    let desired = resolved.map(ResolvedApplyInput::desired);
    let (file_resources, inspection_initialization_error) = file_status_resources_for_status(
        desired,
        &known,
        || FileLinkInspector::new(home.as_path()),
        &known_tree_ids,
    );
    let task_resources = task_status_resources(
        desired,
        state,
        &known,
        resolved,
        selected.map_or("", |(_, config)| config),
        state_directory.as_path(),
        approvals,
        reporter,
    );

    let trees = selected.map_or(&[][..], |(candidate, _)| {
        candidate.directory_copies.as_slice()
    });
    let legacy_known = |id: &FullyQualifiedResourceId| known.get_variant(id).is_some();
    let directory_copies = tree_status_resources(home, trees, &known_trees, legacy_known);
    let has_unavailable_observation = file_resources.iter().any(StatusResource::is_unavailable)
        || directory_copies.iter().any(|row| {
            matches!(
                row.actual,
                Some(DirectoryCopyObservation::Unavailable { .. })
            )
        })
        || task_resources.iter().any(|row| {
            [row.desired_actual, row.known_actual]
                .into_iter()
                .flatten()
                .any(|actual| !matches!(actual, TaskActual::Satisfied | TaskActual::Unsatisfied))
        });
    Ok(CandidateInspectionReport {
        existing: TaskInspectionReport {
            root_profile: desired.map(|desired| desired.root_profile().clone()),
            desired_error: None,
            file_resources,
            task_resources,
            active_operation: state.operation().cloned(),
            has_unavailable_observation,
            inspection_initialization_error,
        },
        directory_copies,
    })
}

fn tree_status_resources(
    home: &ResolvedPath,
    desired: &[ResolvedDirectoryCopy],
    known: &[KnownDirectoryCopy],
    has_legacy_known: impl Fn(&FullyQualifiedResourceId) -> bool,
) -> Vec<DirectoryCopyInspectionRow> {
    let desired = desired
        .iter()
        .map(|tree| (&tree.resource_id, tree))
        .collect::<BTreeMap<_, _>>();
    let known = known
        .iter()
        .map(|tree| (&tree.resource_id, tree))
        .collect::<BTreeMap<_, _>>();
    let ids = desired
        .keys()
        .chain(known.keys())
        .copied()
        .collect::<BTreeSet<_>>();
    let canonical = ids
        .iter()
        .any(|id| !has_legacy_known(id))
        .then(|| resolver::canonical_home_directory(home));
    ids.into_iter()
        .map(|id| {
            let desired = desired.get(id).copied();
            let known = known.get(id).copied();
            let target_path = known
                .map(|tree| &tree.definition.target_path)
                .or_else(|| desired.map(|tree| &tree.definition.target_path))
                .expect("tree row has an effect");
            let baseline = known.map(|tree| &tree.applied_tree);
            let source = desired.map(|tree| &tree.source_tree);
            let source_changes = baseline
                .zip(source)
                .map(|(baseline, source)| compare_trees(baseline, source));
            let (actual, target_changes) = if has_legacy_known(id) {
                (None, None)
            } else {
                let (actual, changes) = match canonical
                    .as_ref()
                    .expect("observation requires a canonical home")
                {
                    Ok(canonical) => {
                        observe_tree_row(home, canonical, target_path, baseline, source)
                    }
                    Err(error) => (
                        DirectoryCopyObservation::Unavailable {
                            reason: DirectoryCopyUnavailable::InspectorInitialization,
                            path: Some(home.as_path().to_owned()),
                            message: error.to_string(),
                        },
                        None,
                    ),
                };
                (Some(actual), changes)
            };
            DirectoryCopyInspectionRow {
                resource_id: id.clone(),
                desired: desired.cloned(),
                known: known.cloned(),
                target_path: target_path.clone(),
                actual,
                source_changes,
                target_changes,
            }
        })
        .collect()
}

fn observe_tree_row(
    home: &ResolvedPath,
    canonical: &ResolvedPath,
    path: &ResolvedPath,
    baseline: Option<&TreeManifest>,
    source: Option<&TreeManifest>,
) -> (DirectoryCopyObservation, Option<Vec<TreeChange>>) {
    use DirectoryCopyObservation::*;
    let observation = observe_target(home, canonical, path);
    if let Some((path, safety)) = target_parent_safety(canonical, path, &observation) {
        return (UnsafeParent { path, safety }, None);
    }
    let actual = match observation {
        TreeObservation::Missing => Missing,
        TreeObservation::NonDirectory => NonDirectory,
        TreeObservation::Unsafe { path, .. } => UnsafeTree { path },
        TreeObservation::Unavailable { path, source } => Unavailable {
            reason: DirectoryCopyUnavailable::ObservationFailed,
            path: Some(path),
            message: source.to_string(),
        },
        TreeObservation::Complete(tree) => {
            let fingerprint = tree.manifest.fingerprint().clone();
            let actual = if baseline.is_some_and(|old| old.fingerprint() == &fingerprint) {
                Expected(fingerprint)
            } else if baseline.is_none()
                && source.is_some_and(|source| source.fingerprint() == &fingerprint)
            {
                MatchingUnmanaged(fingerprint)
            } else {
                OtherTree(fingerprint)
            };
            return (
                actual,
                baseline.map(|old| compare_trees(old, &tree.manifest)),
            );
        }
    };
    (actual, None)
}

pub(crate) fn prepare_status(
    request: &DeclarationRequest,
) -> Result<Vec<TaskObserveRequest>, QueryError> {
    let state = load_state(request.context.state_directory())?;
    let Ok(candidate) = resolve_desired(request) else {
        return Ok(Vec::new());
    };
    let desired = candidate.existing.desired();
    if !has_task_observations(desired, &state) {
        return Ok(Vec::new());
    }
    required_task_observes(Some(desired), &state, environment_id(&request.context)?)
        .map_err(QueryError::TaskRequest)
}

pub(crate) fn prepare_diff(
    state_directory: &ResolvedPath,
) -> Result<Vec<TaskObserveRequest>, QueryError> {
    let state = load_state(state_directory)?;
    required_task_observes(None, &state, "").map_err(QueryError::TaskRequest)
}

fn plan_state(request: &DeclarationRequest) -> Result<TaskStateDocument, QueryError> {
    let state = load_state(request.context.state_directory())?;
    if let Some(operation) = state.operation() {
        let mut has_tree_action = false;
        for action_id in operation.schedule() {
            if operation
                .directory_copy_action(action_id)
                .map_err(QueryError::TaskState)?
                .is_some()
            {
                has_tree_action = true;
                break;
            }
        }
        if state.contains_task_history() || has_tree_action {
            return Err(QueryError::TaskOperationActive(operation.id().to_owned()));
        }
    }
    Ok(state)
}

fn resolve_for_plan(
    request: &DeclarationRequest,
    state: &TaskStateDocument,
) -> Result<DirectoryCopyCandidate, QueryError> {
    let environment = load_environment(&request.context)?;
    let candidate = resolver::directory_copy::resolve_candidate_for_plan(
        &request.context,
        &environment,
        request.root.as_deref(),
        state.contains_task_history(),
    )
    .map_err(QueryError::Resolution)?;
    if let Some(operation) = state.operation()
        && has_task_observations(candidate.existing.desired(), state)
    {
        return Err(QueryError::TaskOperationActive(operation.id().to_owned()));
    }
    Ok(candidate)
}

pub(crate) fn prepare_plan(
    request: &DeclarationRequest,
) -> Result<Vec<TaskObserveRequest>, QueryError> {
    let state = plan_state(request)?;
    let candidate = resolve_for_plan(request, &state)?;
    let desired = candidate.existing.desired();
    if !has_task_observations(desired, &state) {
        return Ok(Vec::new());
    }
    let known = state.file_known().map_err(QueryError::TaskState)?;
    let known_trees = state
        .directory_copy_known()
        .map_err(QueryError::TaskState)?;
    let known_tasks = planner_known_tasks(&state, request.context.state_directory().as_path())
        .map_err(QueryError::TaskState)?;
    if !crate::planner::directory_copy::identity_conflicts(
        desired,
        &known,
        &known_tasks,
        &candidate.directory_copies,
        &known_trees,
    )
    .is_empty()
        || !crate::planner::task::validate_task_identities(desired, &known, &known_tasks).is_empty()
    {
        return Ok(Vec::new());
    }
    collect_task_observes(
        Some(desired),
        &state,
        environment_id(&request.context)?,
        TaskObserveScope::Plan,
    )
    .map_err(QueryError::TaskRequest)
}

/// Serves both candidate plan and candidate apply dry run without taking an apply lock.
pub(crate) fn plan(
    request: &DeclarationRequest,
    approvals: &ApprovalSet,
    reporter: &mut ObservationReporter<'_>,
) -> Result<PlanReport, QueryError> {
    let state = plan_state(request)?;
    let mut candidate = resolve_for_plan(request, &state)?;
    let context = &request.context;
    let known = state.file_known().map_err(QueryError::TaskState)?;
    let known_trees = state
        .directory_copy_known()
        .map_err(QueryError::TaskState)?;
    let known_tasks = planner_known_tasks(&state, context.state_directory().as_path())
        .map_err(QueryError::TaskState)?;
    candidate.existing.extend_task_artifact_exclusions(
        known_trees
            .iter()
            .map(|tree| tree.definition.target_path.clone()),
    );
    let desired = candidate.existing.desired();
    let planned =
        plan_candidate::<QueryError>(&candidate, &known, &known_trees, &known_tasks, || {
            let (actual, directories) =
                observe_existing_files(desired, &known, context.home_directory().as_path())?;
            let tasks = if has_task_observations(desired, &state) {
                observe_task_actual(
                    desired,
                    &state,
                    &candidate.existing,
                    context.environment_config_path().as_path(),
                    context.state_directory().as_path(),
                    approvals,
                    reporter,
                )?
            } else {
                TaskActualState::default()
            };
            Ok((actual, directories, tasks))
        })?;
    Ok(PlanReport {
        profile: desired.root_profile().clone(),
        phases: desired.orchestration().stages().to_vec(),
        resources: desired.orchestration().resources().to_vec(),
        plan: planned.plan,
    })
}
