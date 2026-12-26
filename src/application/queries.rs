//! Read-only application requests. Control-path discovery belongs to the loader.

#[allow(dead_code)]
pub(crate) mod directory_copy;

use std::{fs, io};

use crate::declaration::environment_config::{EnvironmentConfig, EnvironmentConfigError};
use crate::declaration::runtime_config::TaskObserveApproval;
use crate::domain::actual::ActualResource;
use crate::domain::desired::{
    ResolvedDesired, ResolvedResource, ResolvedResourceOrchestration, ResolvedStage,
};
use crate::domain::hashes::{DefinitionHash, task_definition_hash, task_observe_hash};
use crate::domain::ids::{FullyQualifiedResourceId, ProfileId};
use crate::domain::known::KnownResource;
use crate::domain::known::KnownState;
use crate::domain::plan::Plan;
use crate::domain::task::{
    KnownTask, TaskActual, TaskActualState, TaskInspectionError, TaskObservationSource, TaskRemoval,
};
use crate::inspection::file_link::{FileLinkInspector, TargetInspectionError};
use crate::inspection::task::{self as task_inspection, ObservationReporter, TaskObservation};
use crate::inspection::task_approval::ApprovalSet;
use crate::resolver::{self, ResolvedApplyInput, ResolverContext, ResolverError};
use crate::state::operation::OperationRecord;
use crate::state::repository::{StateRepository, StateRepositoryError};
use crate::state::task_artifact::verify_task_artifact;
use crate::state::task_document::{TaskDocumentError, TaskOperationDocument, TaskStateDocument};
use crate::state::task_record::{
    TaskActionKindRecord, TaskActionStatusRecord, TaskArtifactManifestRecord, TaskRemovalRecord,
};

/// Selected control paths and an optional root; declarations remain unread.
pub(crate) struct DeclarationRequest {
    pub(crate) context: ResolverContext,
    pub(crate) root: Option<String>,
}

pub(crate) enum ValidationSelection {
    Root(Option<String>),
    All,
}

pub(crate) struct ValidationRequest {
    pub(crate) context: ResolverContext,
    pub(crate) selection: ValidationSelection,
}

#[derive(Debug)]
pub(crate) struct ValidationReport {
    pub(crate) profiles: Vec<(ProfileId, Result<(), ResolverError>)>,
    pub(crate) checked_instances: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct DiffReport {
    pub(crate) resources: Vec<StatusResource>,
    pub(crate) inspection_initialization_error: Option<TargetInspectionError>,
    pub(crate) active_operation: Option<OperationRecord>,
}

#[derive(Debug)]
pub(crate) struct PlanReport {
    pub(crate) profile: ProfileId,
    pub(crate) plan: Plan,
    pub(crate) phases: Vec<ResolvedStage>,
    pub(crate) resources: Vec<ResolvedResourceOrchestration>,
}

/// Strictly parsed profile declarations for read-only presentation.
#[derive(Debug)]
pub(crate) struct ProfileListReport {
    pub(crate) profiles: Vec<resolver::DeclaredProfile>,
}

/// One selected strictly parsed profile declaration.
#[derive(Debug)]
pub(crate) struct ProfileShowReport {
    pub(crate) profile: resolver::DeclaredProfile,
}

/// One selected root profile's canonical Desired resources.
#[derive(Debug)]
pub(crate) struct DesiredResourcesReport {
    pub(crate) root_profile: ProfileId,
    pub(crate) resources: Vec<ResolvedResource>,
    pub(crate) orchestration: Vec<ResolvedResourceOrchestration>,
}

/// Validated historical resource records without target observation.
#[derive(Debug)]
pub(crate) struct KnownResourcesReport {
    pub(crate) resources: Vec<KnownResource>,
    pub(crate) tasks: Vec<(String, crate::state::task_record::TaskKnownMember)>,
}

/// A status report that keeps Desired/Known association separate from Actual observation.
#[derive(Debug)]
pub(crate) struct StatusReport {
    pub(crate) active_operation: Option<OperationRecord>,
    pub(crate) desired: StatusDesired,
    pub(crate) has_unavailable_observation: bool,
    pub(crate) inspection_initialization_error: Option<TargetInspectionError>,
}

/// Read-only task-capable report; file and task observations remain independent.
#[derive(Debug)]
pub(crate) struct TaskInspectionReport {
    pub(crate) root_profile: Option<ProfileId>,
    pub(crate) desired_error: Option<QueryError>,
    pub(crate) file_resources: Vec<StatusResource>,
    pub(crate) task_resources: Vec<TaskStatusResource>,
    pub(crate) active_operation: Option<TaskOperationDocument>,
    pub(crate) has_unavailable_observation: bool,
    pub(crate) inspection_initialization_error: Option<TargetInspectionError>,
}

#[derive(Debug)]
pub(crate) struct TaskStatusResource {
    pub(crate) resource_id: FullyQualifiedResourceId,
    pub(crate) desired: Option<InspectionTaskDefinition>,
    pub(crate) known: Option<InspectionKnownTask>,
    pub(crate) definitions_match: Option<bool>,
    pub(crate) desired_actual: Option<TaskActual>,
    pub(crate) known_actual: Option<TaskActual>,
}

#[derive(Debug)]
pub(crate) struct InspectionTaskDefinition {
    pub(crate) definition_hash: String,
    pub(crate) effect_key: Option<String>,
}

#[derive(Debug)]
pub(crate) struct InspectionKnownTask {
    pub(crate) definition: InspectionTaskDefinition,
    pub(crate) origin: crate::state::task_record::TaskKnownOrigin,
    pub(crate) resolution_id: Option<String>,
}

/// The declaration portion of a status report.
#[derive(Debug)]
pub(crate) enum StatusDesired {
    Available {
        root_profile: ProfileId,
        resources: Vec<StatusResource>,
    },
    Unavailable(QueryError),
}

/// One identity in the Desired/Known union and its independent Actual observation.
#[derive(Debug)]
pub(crate) struct StatusResource {
    pub(crate) resource_id: FullyQualifiedResourceId,
    pub(crate) desired: Option<ResolvedResource>,
    pub(crate) known: Option<KnownResource>,
    pub(crate) actual: StatusActual,
}

/// One Actual observation or the error that prevented its establishment.
#[derive(Debug)]
pub(crate) enum StatusActual {
    Available(ActualResource),
    Unavailable(StatusUnavailable),
    NotObserved,
}

/// The typed reason an Actual observation is unavailable.
#[derive(Debug)]
pub(crate) enum StatusUnavailable {
    InspectorInitialization,
    Observation(TargetInspectionError),
}

/// The identity and definition relation before interpreting its Actual observation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StatusRelationship {
    DesiredOnly,
    KnownOnly,
    DefinitionChanged,
    DefinitionsMatch,
}

impl StatusResource {
    pub(crate) fn is_unavailable(&self) -> bool {
        matches!(self.actual, StatusActual::Unavailable(_))
    }

    /// Classifies Desired/Known association without deriving an action or ownership decision.
    pub(crate) fn relationship(&self) -> StatusRelationship {
        match (&self.desired, &self.known) {
            (Some(_), None) => StatusRelationship::DesiredOnly,
            (None, Some(_)) => StatusRelationship::KnownOnly,
            (Some(ResolvedResource::FileLink(desired)), Some(KnownResource::FileLink(known)))
                if desired.source_path() == known.source_path()
                    && desired.target_path() == known.target_path()
                    && desired.link_target() == known.link_target() =>
            {
                StatusRelationship::DefinitionsMatch
            }
            (Some(ResolvedResource::FileCopy(desired)), Some(KnownResource::FileCopy(known)))
                if desired.source_path() == known.source_path()
                    && desired.target_path() == known.target_path() =>
            {
                StatusRelationship::DefinitionsMatch
            }
            (
                Some(ResolvedResource::DirectoryLink(desired)),
                Some(KnownResource::DirectoryLink(known)),
            ) if desired.source_path() == known.source_path()
                && desired.target_path() == known.target_path()
                && desired.link_target() == known.link_target() =>
            {
                StatusRelationship::DefinitionsMatch
            }
            (Some(_), Some(_)) => StatusRelationship::DefinitionChanged,
            (None, None) => unreachable!("a status resource has Desired or Known facts"),
        }
    }
}

#[derive(Debug)]
pub(crate) struct ConfigurationReport {
    pub(crate) configuration_path: crate::domain::paths::ResolvedPath,
    pub(crate) default_profile: Option<String>,
    pub(crate) stores: Vec<(String, crate::domain::paths::ResolvedPath)>,
}

#[derive(Debug)]
pub(crate) enum ConfigurationValue {
    DefaultProfile(Option<String>),
    StorePath(crate::domain::paths::ResolvedPath),
}

#[derive(Debug)]
pub(crate) struct ConfigurationValueReport {
    pub(crate) configuration_path: crate::domain::paths::ResolvedPath,
    pub(crate) value: ConfigurationValue,
}

#[derive(Debug)]
pub(crate) enum QueryError {
    ConfigurationRead {
        path: crate::domain::paths::ResolvedPath,
        source: io::Error,
    },
    Configuration(EnvironmentConfigError),
    Resolution(ResolverError),
    State(StateRepositoryError),
    TaskState(TaskDocumentError),
    TaskRequest(TaskObserveRequestError),
    TaskOperationActive(String),
    Inspection(TargetInspectionError),
    DirectoryLinkPlanningNotImplemented {
        resource_id: FullyQualifiedResourceId,
    },
    ConfigField(String),
}

impl From<ResolverError> for QueryError {
    fn from(error: ResolverError) -> Self {
        Self::Resolution(error)
    }
}

/// Converts validated persisted task effects into the planner's historical facts.
#[allow(dead_code)]
pub(crate) fn planner_known_tasks(
    state: &TaskStateDocument,
    state_directory: &std::path::Path,
) -> Result<Vec<KnownTask>, TaskDocumentError> {
    state
        .task_known_entries()
        .map(|(raw_id, member)| {
            let id = FullyQualifiedResourceId::parse(raw_id)
                .map_err(|_| TaskDocumentError::Invalid("invalid task Known ID"))?;
            let definition_hash = DefinitionHash::parse(&member.definition_hash)
                .map_err(|_| TaskDocumentError::Invalid("invalid task definition hash"))?;
            let artifact = verify_task_artifact(state_directory, &id, &member.effect.artifact)
                .map_err(|_| TaskDocumentError::Invalid("invalid task Known artifact"))?;
            let manifest: TaskArtifactManifestRecord =
                serde_json::from_value(artifact.manifest().clone())
                    .map_err(|_| TaskDocumentError::Invalid("invalid task Known manifest"))?;
            let observe = member
                .effect
                .observe
                .as_ref()
                .ok_or(TaskDocumentError::Invalid(
                    "current task Known lacks observe",
                ))?;
            let removal = match manifest.removal {
                TaskRemovalRecord::Persistent => TaskRemoval::Persistent,
                TaskRemovalRecord::Remove { execution } => TaskRemoval::Remove {
                    execution: Box::new(crate::application::task::domain_execution(&execution)),
                },
            };
            Ok(KnownTask {
                resource_id: id,
                definition_hash,
                effect_key: member.effect.effect_key.clone(),
                observe: crate::application::task::domain_execution(observe),
                removal,
            })
        })
        .collect()
}

/// Keeps existing file-only command contracts while routing task state and declarations together.
pub(crate) fn task_command_required(request: &DeclarationRequest) -> bool {
    task_declarations_present(request) || task_state_present(request.context.state_directory())
}

fn task_declarations_present(request: &DeclarationRequest) -> bool {
    matches!(
        validate_current_profile_schemas(request),
        Err(QueryError::Resolution(ResolverError::TaskNotEnabled { .. }))
    )
}

/// Validates state before probing the selected declaration for task support.
pub(crate) fn status_task_command_required(
    request: &DeclarationRequest,
    repository: &StateRepository,
) -> Result<bool, QueryError> {
    match TaskStateDocument::load(repository.state_directory()) {
        Ok(state) if state.contains_task_history() => return Ok(true),
        Ok(_) => (),
        Err(_) => {
            repository.load().map_err(QueryError::State)?;
        }
    }
    Ok(task_declarations_present(request))
}

pub(crate) fn task_state_present(state_directory: &crate::domain::paths::ResolvedPath) -> bool {
    task_state_for_queries(&StateRepository::new(state_directory.clone())).is_some()
}

fn task_state_for_queries(repository: &StateRepository) -> Option<TaskStateDocument> {
    TaskStateDocument::load(repository.state_directory())
        .ok()
        .filter(TaskStateDocument::contains_task_history)
}

pub(crate) struct PreparedTaskApply {
    pub(crate) resolved: ResolvedApplyInput,
    pub(crate) required: Vec<TaskObserveRequest>,
}

pub(super) fn resolve_recovery_declarations(
    request: &DeclarationRequest,
    generation: crate::declaration::profile::ProfileGeneration,
    allow_tasks: bool,
) -> Result<resolver::claims::RecoveryDeclarations, QueryError> {
    let environment = load_environment(&request.context)?;
    resolver::claims::resolve_recovery_declarations(
        &request.context,
        &environment,
        request.root.as_deref(),
        generation,
        allow_tasks,
    )
    .map_err(QueryError::Resolution)
}

pub(crate) fn prepare_task_apply(
    request: &DeclarationRequest,
    state: &TaskStateDocument,
) -> Result<PreparedTaskApply, QueryError> {
    let environment = load_environment(&request.context)?;
    let resolved =
        resolver::resolve_with_tasks(&request.context, &environment, request.root.as_deref())
            .map_err(QueryError::Resolution)?;
    if state.operation().is_none() {
        let known = state.file_known().map_err(QueryError::TaskState)?;
        let known_tasks = planner_known_tasks(state, request.context.state_directory().as_path())
            .map_err(QueryError::TaskState)?;
        if !crate::planner::task::validate_task_identities(resolved.desired(), &known, &known_tasks)
            .is_empty()
        {
            return Ok(PreparedTaskApply {
                resolved,
                required: Vec::new(),
            });
        }
    }
    let required = task_apply_observe_requests(request, state, resolved.desired())?;
    Ok(PreparedTaskApply { resolved, required })
}

pub(super) fn task_apply_observe_requests(
    request: &DeclarationRequest,
    state: &TaskStateDocument,
    desired: &ResolvedDesired,
) -> Result<Vec<TaskObserveRequest>, QueryError> {
    let environment_config = request
        .context
        .environment_config_path()
        .as_path()
        .to_str()
        .ok_or(QueryError::TaskState(TaskDocumentError::Invalid(
            "task environment configuration path is not UTF-8",
        )))?;
    collect_task_observes(
        Some(desired),
        state,
        environment_config,
        TaskObserveScope::Apply,
    )
    .map_err(QueryError::TaskRequest)
}

/// Plans with task and file observations from one validated state snapshot.
#[allow(dead_code)]
pub(crate) fn plan_task_request(
    request: &DeclarationRequest,
    approvals: &ApprovalSet,
    report_observation: &mut ObservationReporter<'_>,
) -> Result<PlanReport, QueryError> {
    let environment = load_environment(&request.context)?;
    let resolved =
        resolver::resolve_with_tasks(&request.context, &environment, request.root.as_deref())
            .map_err(QueryError::Resolution)?;
    let state = TaskStateDocument::load(request.context.state_directory())
        .map_err(QueryError::TaskState)?;
    let plan = plan_task_with_state(
        &resolved,
        &state,
        &request.context,
        approvals,
        report_observation,
    )?;
    let desired = resolved.desired();
    Ok(PlanReport {
        profile: desired.root_profile().clone(),
        phases: desired.orchestration().stages().to_vec(),
        resources: desired.orchestration().resources().to_vec(),
        plan,
    })
}

/// Replans from a caller-held validated state snapshot before mixed preflight.
#[allow(dead_code)]
pub(crate) fn plan_task_with_state(
    resolved: &ResolvedApplyInput,
    state: &TaskStateDocument,
    context: &ResolverContext,
    approvals: &ApprovalSet,
    report_observation: &mut ObservationReporter<'_>,
) -> Result<Plan, QueryError> {
    if let Some(operation) = state.operation() {
        return Err(QueryError::TaskOperationActive(operation.id().to_owned()));
    }
    let known = state.file_known().map_err(QueryError::TaskState)?;
    let known_tasks = planner_known_tasks(state, context.state_directory().as_path())
        .map_err(QueryError::TaskState)?;
    let desired = resolved.desired();
    plan_with_task_facts(
        desired,
        &known,
        &known_tasks,
        context.home_directory().as_path(),
        || {
            observe_task_actual(
                desired,
                state,
                resolved,
                context.environment_config_path().as_path(),
                context.state_directory().as_path(),
                approvals,
                report_observation,
            )
        },
    )
}

/// Prepares the complete prompt set for a task plan without launching observe or taking a lock.
#[allow(dead_code)]
pub(crate) fn prepare_task_plan_request(
    request: &DeclarationRequest,
) -> Result<Vec<TaskObserveRequest>, QueryError> {
    let environment = load_environment(&request.context)?;
    let resolved =
        resolver::resolve_with_tasks(&request.context, &environment, request.root.as_deref())
            .map_err(QueryError::Resolution)?;
    let state = TaskStateDocument::load(request.context.state_directory())
        .map_err(QueryError::TaskState)?;
    if let Some(operation) = state.operation() {
        return Err(QueryError::TaskOperationActive(operation.id().to_owned()));
    }
    let known = state.file_known().map_err(QueryError::TaskState)?;
    let known_tasks = planner_known_tasks(&state, request.context.state_directory().as_path())
        .map_err(QueryError::TaskState)?;
    if !crate::planner::task::validate_task_identities(resolved.desired(), &known, &known_tasks)
        .is_empty()
    {
        return Ok(Vec::new());
    }
    let environment_config = request
        .context
        .environment_config_path()
        .as_path()
        .to_str()
        .ok_or(QueryError::TaskState(TaskDocumentError::Invalid(
            "task environment configuration path is not UTF-8",
        )))?;
    collect_task_observes(
        Some(resolved.desired()),
        &state,
        environment_config,
        TaskObserveScope::Plan,
    )
    .map_err(QueryError::TaskRequest)
}

pub(super) fn observe_desired_task(
    task: &crate::domain::task::ResolvedTask,
    resolved: Option<&ResolvedApplyInput>,
    allowed: bool,
    known: &KnownState,
) -> TaskObservation {
    use crate::domain::task::TaskRun;
    use crate::state::task_artifact::{DisposableTaskArtifacts, build_disposable_observe_artifact};

    if !allowed {
        return TaskObservation::simple(TaskActual::Unobserved);
    }
    if !matches!(task.observe().run, TaskRun::Script(_)) {
        return task_inspection::observe(task.observe(), true, None);
    }
    let unavailable = || {
        TaskObservation::simple(TaskActual::InspectionError(
            TaskInspectionError::Unavailable,
        ))
    };
    let Some(resolved) = resolved else {
        return unavailable();
    };
    let Some(proofs) = resolved.verified_task_sources().get(task.resource_id()) else {
        return unavailable();
    };
    let excluded = resolved.task_artifact_exclusions().chain(
        known
            .variants()
            .map(|resource| resource.target_path().as_path()),
    );
    let Ok(disposable) = DisposableTaskArtifacts::new(excluded) else {
        return unavailable();
    };
    let Ok(artifact) = build_disposable_observe_artifact(disposable.path(), task, proofs) else {
        return unavailable();
    };
    let root = artifact.root().join("files").join("observe");
    task_inspection::observe(task.observe(), true, Some(&root))
}

pub(super) fn observe_task_actual(
    desired: &ResolvedDesired,
    state: &TaskStateDocument,
    resolved: &ResolvedApplyInput,
    environment_config: &std::path::Path,
    state_directory: &std::path::Path,
    approvals: &ApprovalSet,
    report_observation: &mut ObservationReporter<'_>,
) -> Result<TaskActualState, QueryError> {
    let environment_config =
        environment_config
            .to_str()
            .ok_or(QueryError::TaskState(TaskDocumentError::Invalid(
                "task environment configuration path is not UTF-8",
            )))?;
    let known = state.file_known().map_err(QueryError::TaskState)?;
    let mut actual = TaskActualState::default();
    for resource in desired.variants() {
        let ResolvedResource::Task(task) = resource else {
            continue;
        };
        if state
            .task_known(task.resource_id().as_str())
            .is_some_and(|known| task_definition_changed(task, &known.definition_hash))
        {
            continue;
        }
        let approval = TaskObserveApproval::new(
            environment_config.to_owned(),
            task.resource_id().as_str().to_owned(),
            task_observe_hash(task).as_str().to_owned(),
        )
        .map_err(|_| {
            QueryError::TaskState(TaskDocumentError::Invalid("invalid task approval identity"))
        })?;
        let observation = observe_desired_task(
            task,
            Some(resolved),
            approvals.is_allowed(&approval),
            &known,
        );
        let observed = observation.actual;
        report_observation(
            task.resource_id().as_str(),
            TaskObservationSource::Desired,
            observation,
        );
        actual
            .insert(
                task.resource_id().clone(),
                TaskObservationSource::Desired,
                observed,
            )
            .expect("Desired task identities are unique");
    }
    for (raw_id, member) in state.task_known_entries() {
        let id = FullyQualifiedResourceId::parse(raw_id).map_err(|_| {
            QueryError::TaskState(TaskDocumentError::Invalid("invalid Known task identity"))
        })?;
        if desired.variants().iter().any(|resource| {
            resource.resource_id() == &id && matches!(resource, ResolvedResource::Task(_))
        }) {
            continue;
        }
        let approval = TaskObserveApproval::new(
            member.effect.environment_config.clone(),
            raw_id.to_owned(),
            member.effect.observe_hash.clone(),
        )
        .map_err(|_| {
            QueryError::TaskState(TaskDocumentError::Invalid(
                "invalid old task approval identity",
            ))
        })?;
        let observe = member.effect.observe.as_ref().ok_or(QueryError::TaskState(
            TaskDocumentError::Invalid("current task Known lacks old observe"),
        ))?;
        let artifact = verify_task_artifact(state_directory, &id, &member.effect.artifact)
            .map_err(|_| {
                QueryError::TaskState(TaskDocumentError::Invalid("invalid old task artifact"))
            })?;
        let root = artifact.root().join("files").join("observe");
        let observation = task_inspection::observe(
            &crate::application::task::domain_execution(observe),
            approvals.is_allowed(&approval),
            Some(&root),
        );
        let observed = observation.actual;
        report_observation(id.as_str(), TaskObservationSource::Old, observation);
        actual
            .insert(id, TaskObservationSource::Old, observed)
            .expect("Known task identities are unique");
    }
    Ok(actual)
}

pub(super) fn load_environment(context: &ResolverContext) -> Result<EnvironmentConfig, QueryError> {
    #[cfg(test)]
    crate::test_support::assert_desired_dependencies_allowed();
    let yaml =
        fs::read_to_string(context.environment_config_path().as_ref()).map_err(|source| {
            QueryError::ConfigurationRead {
                path: context.environment_config_path().clone(),
                source,
            }
        })?;
    EnvironmentConfig::parse(&yaml).map_err(QueryError::Configuration)
}

/// Reads and structurally validates the selected portable configuration without lifecycle access.
pub(crate) fn configuration(context: &ResolverContext) -> Result<EnvironmentConfig, QueryError> {
    let configuration = load_environment(context)?;
    validate_configuration(context, configuration)
}

/// Validates a complete candidate document without writing it.
pub(crate) fn configuration_candidate(
    context: &ResolverContext,
    yaml: &str,
) -> Result<EnvironmentConfig, QueryError> {
    let configuration = EnvironmentConfig::parse(yaml).map_err(QueryError::Configuration)?;
    validate_configuration(context, configuration)
}

fn validate_configuration(
    context: &ResolverContext,
    configuration: EnvironmentConfig,
) -> Result<EnvironmentConfig, QueryError> {
    if crate::schema_generation::CURRENT_MANAGED_GENERATION >= 8 {
        return directory_copy::validate_configuration(context, configuration);
    }
    if let Some(default_profile) = configuration.default_profile() {
        resolver::resolve_with_tasks(context, &configuration, Some(default_profile))
            .map_err(QueryError::Resolution)?;
    } else {
        resolver::discovered_roots(context, &configuration).map_err(QueryError::Resolution)?;
    }
    Ok(configuration)
}

pub(crate) fn configuration_report(
    context: &ResolverContext,
) -> Result<ConfigurationReport, QueryError> {
    let configuration = configuration(context)?;
    configuration_report_for(context, &configuration)
}

fn configuration_report_for(
    context: &ResolverContext,
    configuration: &EnvironmentConfig,
) -> Result<ConfigurationReport, QueryError> {
    Ok(ConfigurationReport {
        configuration_path: context.environment_config_path().clone(),
        default_profile: configuration.default_profile().map(str::to_owned),
        stores: resolver::resolved_store_paths(context, configuration)
            .map_err(QueryError::Resolution)?,
    })
}

pub(crate) fn configuration_value(
    context: &ResolverContext,
    field: &str,
) -> Result<ConfigurationValueReport, QueryError> {
    let configuration = configuration(context)?;
    configuration_value_for(context, &configuration, field)
}

fn configuration_value_for(
    context: &ResolverContext,
    configuration: &EnvironmentConfig,
    field: &str,
) -> Result<ConfigurationValueReport, QueryError> {
    if field == "default_profile" {
        return Ok(ConfigurationValueReport {
            configuration_path: context.environment_config_path().clone(),
            value: ConfigurationValue::DefaultProfile(
                configuration.default_profile().map(str::to_owned),
            ),
        });
    }
    let Some(store_id) = field
        .strip_prefix("stores.")
        .and_then(|tail| tail.strip_suffix(".properties.path"))
    else {
        return Err(QueryError::ConfigField(field.into()));
    };
    let Some((_, path)) = resolver::resolved_store_paths(context, configuration)
        .map_err(QueryError::Resolution)?
        .into_iter()
        .find(|(id, _)| id == store_id)
    else {
        return Err(QueryError::ConfigField(field.into()));
    };
    Ok(ConfigurationValueReport {
        configuration_path: context.environment_config_path().clone(),
        value: ConfigurationValue::StorePath(path),
    })
}

pub(super) fn resolve_request(
    request: &DeclarationRequest,
) -> Result<ResolvedApplyInput, QueryError> {
    let environment = load_environment(&request.context)?;
    resolver::resolve_for_apply(&request.context, &environment, request.root.as_deref())
        .map_err(QueryError::Resolution)
}

/// Proves that every discovered profile is a current-schema declaration before lifecycle state access.
pub(super) fn validate_current_profile_schemas(
    request: &DeclarationRequest,
) -> Result<(), QueryError> {
    let environment = load_environment(&request.context)?;
    resolver::validate_current_profile_schemas(&request.context, &environment)
        .map_err(QueryError::Resolution)
}

fn resolve_desired(request: &DeclarationRequest) -> Result<ResolvedDesired, QueryError> {
    let environment = load_environment(&request.context)?;
    resolver::resolve(&request.context, &environment, request.root.as_deref())
        .map_err(QueryError::Resolution)
}

/// Discovers strictly parsed profile declarations without lifecycle or state access.
pub(crate) fn profiles(context: &ResolverContext) -> Result<ProfileListReport, QueryError> {
    let environment = load_environment(context)?;
    Ok(ProfileListReport {
        profiles: resolver::declared_profiles(context, &environment)
            .map_err(QueryError::Resolution)?,
    })
}

/// Finds one strictly parsed profile declaration by its validated identity.
pub(crate) fn profile(
    context: &ResolverContext,
    profile_id: &ProfileId,
) -> Result<Option<ProfileShowReport>, QueryError> {
    Ok(profiles(context)?
        .profiles
        .into_iter()
        .find_map(|profile| (profile.id() == profile_id).then_some(ProfileShowReport { profile })))
}

/// Resolves Desired resources without state or managed-target observation.
pub(crate) fn desired_resources(
    request: &DeclarationRequest,
) -> Result<DesiredResourcesReport, QueryError> {
    let environment = load_environment(&request.context)?;
    let desired =
        resolver::resolve_for_inspection(&request.context, &environment, request.root.as_deref())
            .map_err(QueryError::Resolution)?;
    Ok(DesiredResourcesReport {
        root_profile: desired.root_profile().clone(),
        resources: desired.variants().to_vec(),
        orchestration: desired.orchestration().resources().to_vec(),
    })
}

/// Reads validated Known resources without declaration or target access.
pub(crate) fn known_resources(
    repository: &StateRepository,
) -> Result<KnownResourcesReport, QueryError> {
    if let Some(state) = task_state_for_queries(repository) {
        return Ok(KnownResourcesReport {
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
        });
    }
    let state = repository.load().map_err(QueryError::State)?;
    Ok(KnownResourcesReport {
        resources: state.known().variants().cloned().collect(),
        tasks: Vec::new(),
    })
}

/// Reports Desired, Known, and Actual facts without planning, recovery, or mutation.
pub(crate) fn status(
    request: &DeclarationRequest,
    repository: &StateRepository,
) -> Result<StatusReport, QueryError> {
    status_with_inspector(request, repository, FileLinkInspector::new)
}

/// Reports task and file observations without planning, locking, or recovery.
#[allow(dead_code)]
pub(crate) fn task_status(
    request: &DeclarationRequest,
    approvals: &ApprovalSet,
    report_observation: &mut ObservationReporter<'_>,
) -> Result<TaskInspectionReport, QueryError> {
    let state = TaskStateDocument::load(request.context.state_directory())
        .map_err(QueryError::TaskState)?;
    let active_operation = state.operation().cloned();
    let environment = match load_environment(&request.context) {
        Ok(environment) => environment,
        Err(error) => return Ok(unavailable_task_report(active_operation, error)),
    };
    let resolved =
        match resolver::resolve_with_tasks(&request.context, &environment, request.root.as_deref())
        {
            Ok(resolved) => resolved,
            Err(error) => {
                return Ok(unavailable_task_report(
                    active_operation,
                    QueryError::Resolution(error),
                ));
            }
        };
    let desired = resolved.desired();
    let known = state.file_known().map_err(QueryError::TaskState)?;
    let (file_resources, inspection_initialization_error) =
        file_status_resources(Some(desired), &known, || {
            FileLinkInspector::new(request.context.home_directory().as_path())
        });
    let environment_config = request
        .context
        .environment_config_path()
        .as_path()
        .to_str()
        .ok_or(QueryError::TaskState(TaskDocumentError::Invalid(
            "task environment configuration path is not UTF-8",
        )))?;
    let task_resources = task_status_resources(
        Some(desired),
        &state,
        &known,
        Some(&resolved),
        environment_config,
        request.context.state_directory().as_path(),
        approvals,
        report_observation,
    );
    let unavailable = file_resources.iter().any(StatusResource::is_unavailable)
        || task_resources.iter().any(|resource| {
            [resource.desired_actual, resource.known_actual]
                .into_iter()
                .flatten()
                .any(|actual| !matches!(actual, TaskActual::Satisfied | TaskActual::Unsatisfied))
        });
    Ok(TaskInspectionReport {
        root_profile: Some(desired.root_profile().clone()),
        desired_error: None,
        file_resources,
        task_resources,
        active_operation,
        has_unavailable_observation: unavailable,
        inspection_initialization_error,
    })
}

/// Lists task status permissions only after the normal state reader accepts the snapshot.
#[allow(dead_code)]
pub(crate) fn prepare_task_status_request(
    request: &DeclarationRequest,
) -> Result<Vec<TaskObserveRequest>, QueryError> {
    let state = TaskStateDocument::load(request.context.state_directory())
        .map_err(QueryError::TaskState)?;
    let Ok(environment) = load_environment(&request.context) else {
        return Ok(Vec::new());
    };
    let Ok(resolved) =
        resolver::resolve_with_tasks(&request.context, &environment, request.root.as_deref())
    else {
        return Ok(Vec::new());
    };
    let environment_config = request
        .context
        .environment_config_path()
        .as_path()
        .to_str()
        .ok_or(QueryError::TaskState(TaskDocumentError::Invalid(
            "task environment configuration path is not UTF-8",
        )))?;
    required_task_observes(Some(resolved.desired()), &state, environment_config)
        .map_err(QueryError::TaskRequest)
}

/// Reads only state and home; no portable configuration is needed for task diff.
#[allow(dead_code)]
pub(crate) fn task_diff(
    home: &crate::domain::paths::ResolvedPath,
    state_directory: &crate::domain::paths::ResolvedPath,
    approvals: &ApprovalSet,
    report_observation: &mut ObservationReporter<'_>,
) -> Result<TaskInspectionReport, QueryError> {
    let state = TaskStateDocument::load(state_directory).map_err(QueryError::TaskState)?;
    let known = state.file_known().map_err(QueryError::TaskState)?;
    let (file_resources, inspection_initialization_error) =
        file_status_resources(None, &known, || FileLinkInspector::new(home.as_path()));
    let task_resources = task_status_resources(
        None,
        &state,
        &known,
        None,
        "",
        state_directory.as_path(),
        approvals,
        report_observation,
    );
    let unavailable = file_resources.iter().any(StatusResource::is_unavailable)
        || task_resources.iter().any(|resource| {
            resource.known_actual.is_some_and(|actual| {
                !matches!(actual, TaskActual::Satisfied | TaskActual::Unsatisfied)
            })
        });
    Ok(TaskInspectionReport {
        root_profile: None,
        desired_error: None,
        file_resources,
        task_resources,
        active_operation: state.operation().cloned(),
        has_unavailable_observation: unavailable,
        inspection_initialization_error,
    })
}

/// Diff approval discovery has no portable declaration dependency.
#[allow(dead_code)]
pub(crate) fn prepare_task_diff_request(
    state_directory: &crate::domain::paths::ResolvedPath,
) -> Result<Vec<TaskObserveRequest>, QueryError> {
    let state = TaskStateDocument::load(state_directory).map_err(QueryError::TaskState)?;
    required_task_observes(None, &state, "").map_err(QueryError::TaskRequest)
}

fn unavailable_task_report(
    active_operation: Option<TaskOperationDocument>,
    error: QueryError,
) -> TaskInspectionReport {
    TaskInspectionReport {
        root_profile: None,
        desired_error: Some(error),
        file_resources: Vec::new(),
        task_resources: Vec::new(),
        active_operation,
        has_unavailable_observation: false,
        inspection_initialization_error: None,
    }
}

fn file_status_resources(
    desired: Option<&ResolvedDesired>,
    known: &KnownState,
    initialize_inspector: impl FnOnce() -> Result<FileLinkInspector, TargetInspectionError>,
) -> (Vec<StatusResource>, Option<TargetInspectionError>) {
    file_status_resources_for_status(desired, known, initialize_inspector, &Default::default())
}

fn file_status_resources_for_status(
    desired: Option<&ResolvedDesired>,
    known: &KnownState,
    initialize_inspector: impl FnOnce() -> Result<FileLinkInspector, TargetInspectionError>,
    known_tree_ids: &std::collections::BTreeSet<&FullyQualifiedResourceId>,
) -> (Vec<StatusResource>, Option<TargetInspectionError>) {
    let mut desired_by_id = desired
        .into_iter()
        .flat_map(ResolvedDesired::variants)
        .filter(|resource| !matches!(resource, ResolvedResource::Task(_)))
        .cloned()
        .map(|resource| (resource.resource_id().clone(), resource))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut known_by_id = known
        .variants()
        .cloned()
        .map(|resource| (resource.resource_id().clone(), resource))
        .collect::<std::collections::BTreeMap<_, _>>();
    let ids = desired_by_id
        .keys()
        .chain(known_by_id.keys())
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    if ids.is_empty() {
        return (Vec::new(), None);
    }
    let inspector = ids
        .iter()
        .any(|id| !known_tree_ids.contains(id))
        .then(initialize_inspector);
    let mut resources = Vec::new();
    for id in ids {
        let desired_resource = desired_by_id.remove(&id);
        let known_resource = known_by_id.remove(&id);
        let actual = match &inspector {
            _ if known_tree_ids.contains(&id) => StatusActual::NotObserved,
            Some(Ok(inspector)) => {
                let result = match (&known_resource, &desired_resource) {
                    (Some(KnownResource::FileLink(known)), _) => inspector
                        .inspect_target_for_expected_link(known.target_path(), known.link_target())
                        .map(ActualResource::from),
                    (Some(KnownResource::FileCopy(known)), _) => inspector
                        .inspect_target_for_expected_copy(
                            known.target_path(),
                            known.content_fingerprint(),
                        )
                        .map(ActualResource::from),
                    (Some(KnownResource::DirectoryLink(known)), _) => inspector
                        .inspect_target_for_expected_directory_link(
                            known.target_path(),
                            known.link_target(),
                        )
                        .map(ActualResource::from),
                    (None, Some(ResolvedResource::FileLink(desired))) => inspector
                        .inspect_target_for_desired_link(
                            desired.target_path(),
                            desired.link_target(),
                        )
                        .map(ActualResource::from),
                    (None, Some(ResolvedResource::FileCopy(desired))) => inspector
                        .inspect_target_for_desired_copy(desired.target_path())
                        .map(ActualResource::from),
                    (None, Some(ResolvedResource::DirectoryLink(desired))) => inspector
                        .inspect_target_for_desired_directory_link(
                            desired.target_path(),
                            desired.link_target(),
                        )
                        .map(ActualResource::from),
                    _ => unreachable!("file union contains a resource"),
                };
                match result {
                    Ok(actual) => StatusActual::Available(actual),
                    Err(error) => StatusActual::Unavailable(StatusUnavailable::Observation(error)),
                }
            }
            _ => StatusActual::Unavailable(StatusUnavailable::InspectorInitialization),
        };
        resources.push(StatusResource {
            resource_id: id,
            desired: desired_resource,
            known: known_resource,
            actual,
        });
    }
    (resources, inspector.and_then(Result::err))
}

#[allow(clippy::too_many_arguments)]
fn task_status_resources(
    desired: Option<&ResolvedDesired>,
    state: &TaskStateDocument,
    known: &KnownState,
    resolved: Option<&ResolvedApplyInput>,
    environment_config: &str,
    state_directory: &std::path::Path,
    approvals: &ApprovalSet,
    report_observation: &mut ObservationReporter<'_>,
) -> Vec<TaskStatusResource> {
    let desired_tasks = desired
        .into_iter()
        .flat_map(ResolvedDesired::variants)
        .filter_map(|resource| match resource {
            ResolvedResource::Task(task) => Some((task.resource_id().clone(), task.as_ref())),
            _ => None,
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let known_tasks = state
        .task_known_entries()
        .map(|(id, member)| {
            (
                FullyQualifiedResourceId::parse(id).expect("validated task Known ID"),
                member,
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let ids = desired_tasks
        .keys()
        .chain(known_tasks.keys())
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    ids.into_iter()
        .map(|resource_id| {
            let desired_task = desired_tasks.get(&resource_id).copied();
            let known_task = known_tasks.get(&resource_id).copied();
            let desired_actual = desired_task.map(|task| {
                let approval = TaskObserveApproval::new(
                    environment_config.to_owned(),
                    resource_id.as_str().to_owned(),
                    task_observe_hash(task).as_str().to_owned(),
                );
                let allowed = approval
                    .as_ref()
                    .is_ok_and(|approval| approvals.is_allowed(approval));
                let observation = observe_desired_task(task, resolved, allowed, known);
                let actual = observation.actual;
                report_observation(
                    resource_id.as_str(),
                    TaskObservationSource::Desired,
                    observation,
                );
                actual
            });
            let known_actual = known_task.map(|known| {
                let approval = TaskObserveApproval::new(
                    known.effect.environment_config.clone(),
                    resource_id.as_str().to_owned(),
                    known.effect.observe_hash.clone(),
                );
                let observe = known.effect.observe.as_ref();
                let artifact =
                    verify_task_artifact(state_directory, &resource_id, &known.effect.artifact);
                match (approval, observe, artifact) {
                    (Ok(approval), Some(observe), Ok(artifact)) => {
                        let root = artifact.root().join("files").join("observe");
                        let observation = task_inspection::observe(
                            &crate::application::task::domain_execution(observe),
                            approvals.is_allowed(&approval),
                            Some(&root),
                        );
                        let actual = observation.actual;
                        report_observation(
                            resource_id.as_str(),
                            TaskObservationSource::Old,
                            observation,
                        );
                        actual
                    }
                    _ => TaskActual::InspectionError(TaskInspectionError::Unavailable),
                }
            });
            let desired = desired_task.map(|task| InspectionTaskDefinition {
                definition_hash: task_definition_hash(task).as_str().to_owned(),
                effect_key: task.effect_key().map(str::to_owned),
            });
            let known = known_task.map(|task| InspectionKnownTask {
                definition: InspectionTaskDefinition {
                    definition_hash: task.definition_hash.clone(),
                    effect_key: task.effect.effect_key.clone(),
                },
                origin: task.effect.origin,
                resolution_id: task.effect.resolution_id.clone(),
            });
            TaskStatusResource {
                resource_id,
                definitions_match: desired
                    .as_ref()
                    .zip(known.as_ref())
                    .map(|(desired, known)| {
                        desired.definition_hash == known.definition.definition_hash
                    }),
                desired,
                known,
                desired_actual,
                known_actual,
            }
        })
        .collect()
}

fn status_with_inspector(
    request: &DeclarationRequest,
    repository: &StateRepository,
    initialize_inspector: impl FnOnce(
        &std::path::Path,
    ) -> Result<FileLinkInspector, TargetInspectionError>,
) -> Result<StatusReport, QueryError> {
    let state = repository.load().map_err(QueryError::State)?;
    let active_operation = state.active_operation().cloned();
    let desired = match resolve_desired(request) {
        Ok(desired) => desired,
        Err(error) => {
            return Ok(StatusReport {
                active_operation,
                desired: StatusDesired::Unavailable(error),
                has_unavailable_observation: false,
                inspection_initialization_error: None,
            });
        }
    };
    let (resources, inspection_initialization_error) =
        file_status_resources(Some(&desired), state.known(), || {
            initialize_inspector(request.context.home_directory().as_ref())
        });
    let has_unavailable_observation = resources.iter().any(StatusResource::is_unavailable);
    Ok(StatusReport {
        active_operation,
        desired: StatusDesired::Available {
            root_profile: desired.root_profile().clone(),
            resources,
        },
        has_unavailable_observation,
        inspection_initialization_error,
    })
}

pub(crate) fn validate(request: &ValidationRequest) -> Result<ValidationReport, QueryError> {
    let environment = load_environment(&request.context)?;
    let roots = match &request.selection {
        ValidationSelection::Root(root) => {
            let resolved =
                resolver::resolve_for_apply(&request.context, &environment, root.as_deref())
                    .map_err(QueryError::Resolution)?;
            return Ok(ValidationReport {
                profiles: vec![(resolved.desired().root_profile().clone(), Ok(()))],
                checked_instances: resolved.checked_instances().to_vec(),
            });
        }
        ValidationSelection::All => resolver::discovered_roots(&request.context, &environment)
            .map_err(QueryError::Resolution)?,
    };
    let profiles = roots
        .into_iter()
        .map(|root| {
            let result =
                resolver::resolve_for_apply(&request.context, &environment, Some(root.as_str()))
                    .map(|_| ());
            (root, result)
        })
        .collect();
    Ok(ValidationReport {
        profiles,
        checked_instances: Vec::new(),
    })
}

/// Validates task declarations and source proofs without state or target access.
#[allow(dead_code)]
pub(crate) fn validate_with_tasks(
    request: &ValidationRequest,
) -> Result<ValidationReport, QueryError> {
    let environment = load_environment(&request.context)?;
    let roots = match &request.selection {
        ValidationSelection::Root(root) => {
            let resolved =
                resolver::resolve_with_tasks(&request.context, &environment, root.as_deref())
                    .map_err(QueryError::Resolution)?;
            return Ok(ValidationReport {
                profiles: vec![(resolved.desired().root_profile().clone(), Ok(()))],
                checked_instances: resolved.checked_instances().to_vec(),
            });
        }
        ValidationSelection::All => resolver::discovered_roots(&request.context, &environment)
            .map_err(QueryError::Resolution)?,
    };
    let profiles = roots
        .into_iter()
        .map(|root| {
            let result =
                resolver::resolve_with_tasks(&request.context, &environment, Some(root.as_str()))
                    .map(|_| ());
            (root, result)
        })
        .collect();
    Ok(ValidationReport {
        profiles,
        checked_instances: Vec::new(),
    })
}

/// Has no declaration or source dependency and never reconciles operations.
pub(crate) fn diff(
    home: &crate::domain::paths::ResolvedPath,
    repository: &StateRepository,
) -> Result<DiffReport, QueryError> {
    let state = repository.load().map_err(QueryError::State)?;
    let (resources, inspection_initialization_error) =
        file_status_resources(None, state.known(), || {
            FileLinkInspector::new(home.as_ref())
        });
    Ok(DiffReport {
        resources,
        inspection_initialization_error,
        active_operation: state.active_operation().cloned(),
    })
}

/// Shared plan/dry-run path: no exclusive lock, recovery, or mutation preflight.
pub(crate) fn plan_request(request: &DeclarationRequest) -> Result<PlanReport, QueryError> {
    let desired = resolve_desired(request)?;
    let state = StateRepository::new(request.context.state_directory().clone())
        .load()
        .map_err(QueryError::State)?;
    let inspector = FileLinkInspector::new(request.context.home_directory().as_ref())
        .map_err(QueryError::Inspection)?;
    let actual = inspector
        .inspect(&desired, state.known())
        .map_err(QueryError::Inspection)?;
    let directory_actual = inspector
        .inspect_directory_links(&desired, state.known())
        .map_err(QueryError::Inspection)?;
    Ok(PlanReport {
        profile: desired.root_profile().clone(),
        phases: desired.orchestration().stages().to_vec(),
        resources: desired.orchestration().resources().to_vec(),
        plan: crate::planner::plan_with_directory_links(
            &desired,
            state.known(),
            &actual,
            &directory_actual,
        ),
    })
}

/// Plans supplied validated task facts after proving identity claims before any observation.
///
#[allow(dead_code)]
pub(crate) fn plan_with_task_facts(
    desired: &ResolvedDesired,
    known: &KnownState,
    known_tasks: &[KnownTask],
    home: &std::path::Path,
    observe_tasks: impl FnOnce() -> Result<TaskActualState, QueryError>,
) -> Result<Plan, QueryError> {
    let identity_errors =
        crate::planner::task::validate_task_identities(desired, known, known_tasks);
    if !identity_errors.is_empty() {
        return Ok(Plan::new_with_resource_actions([], identity_errors)
            .expect("task identity rejection contains no actions"));
    }
    let task_actual = observe_tasks()?;
    let inspector = FileLinkInspector::new(home).map_err(QueryError::Inspection)?;
    let actual = inspector
        .inspect(desired, known)
        .map_err(QueryError::Inspection)?;
    let directory_actual = inspector
        .inspect_directory_links(desired, known)
        .map_err(QueryError::Inspection)?;
    Ok(crate::planner::plan_with_tasks(
        desired,
        known,
        &actual,
        &directory_actual,
        known_tasks,
        &task_actual,
    ))
}

/// An owned prompt item assembled before recovering an old task operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TaskObserveRequest {
    pub(crate) approval: TaskObserveApproval,
    pub(crate) execution_json: String,
}

#[derive(Debug)]
pub(crate) enum TaskObserveRequestError {
    Invalid(String),
    Serialize(serde_json::Error),
}

impl std::fmt::Display for TaskObserveRequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(reason) => {
                write!(formatter, "invalid task observation request: {reason}")
            }
            Self::Serialize(error) => write!(formatter, "cannot render task observation: {error}"),
        }
    }
}

impl std::error::Error for TaskObserveRequestError {}

/// Collects Desired, Known, and required old-operation observations without launching them.
///
/// A running release may need its old observe during recovery. New planning uses the current
/// Desired observe for a retained task and the recorded old observe for Known task facts.
#[allow(dead_code)]
pub(crate) fn required_task_observes(
    desired: Option<&ResolvedDesired>,
    state: &TaskStateDocument,
    environment_config: &str,
) -> Result<Vec<TaskObserveRequest>, TaskObserveRequestError> {
    collect_task_observes(
        desired,
        state,
        environment_config,
        TaskObserveScope::Inspection,
    )
}

#[derive(Clone, Copy, PartialEq)]
enum TaskObserveScope {
    Inspection,
    Plan,
    Apply,
}

fn task_definition_changed(task: &crate::domain::task::ResolvedTask, known_hash: &str) -> bool {
    task_definition_hash(task).as_str() != known_hash
}

fn collect_task_observes(
    desired: Option<&ResolvedDesired>,
    state: &TaskStateDocument,
    environment_config: &str,
    scope: TaskObserveScope,
) -> Result<Vec<TaskObserveRequest>, TaskObserveRequestError> {
    // Project the Known effects needed if recovery completes and fresh planning can begin.
    let recovered = state
        .operation()
        .filter(|_| scope == TaskObserveScope::Apply)
        .into_iter()
        .flat_map(TaskOperationDocument::task_actions)
        .filter(|action| {
            action.kind != TaskActionKindRecord::Update
                && action.status == TaskActionStatusRecord::Running
                && (action.kind == TaskActionKindRecord::Release
                    || action.verified_outcome.is_some())
        })
        .map(|action| (action.resource_id.as_str(), action))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut requests = std::collections::BTreeMap::new();
    let mut changed = std::collections::BTreeSet::new();
    for task in desired
        .into_iter()
        .flat_map(ResolvedDesired::variants)
        .filter_map(|resource| match resource {
            ResolvedResource::Task(task) => Some(task),
            _ => None,
        })
    {
        let id = task.resource_id().as_str();
        let known_hash = match recovered.get(id) {
            Some(action) if action.kind == TaskActionKindRecord::Run => {
                Some(action.definition_hash.as_str())
            }
            Some(_) => None,
            None => state
                .task_known(id)
                .map(|known| known.definition_hash.as_str()),
        };
        if scope != TaskObserveScope::Inspection
            && known_hash.is_some_and(|hash| task_definition_changed(task, hash))
        {
            changed.insert(id);
            continue;
        }
        let approval = TaskObserveApproval::new(
            environment_config.to_owned(),
            task.resource_id().as_str().to_owned(),
            task_observe_hash(task).as_str().to_owned(),
        )
        .map_err(TaskObserveRequestError::Invalid)?;
        let execution_json =
            serde_json::to_string(task.observe()).map_err(TaskObserveRequestError::Serialize)?;
        requests.insert(approval, execution_json);
    }
    for (id, known) in state.task_known_entries() {
        if recovered.contains_key(id) || changed.contains(id) {
            continue;
        }
        let observe = known.effect.observe.as_ref().ok_or_else(|| {
            TaskObserveRequestError::Invalid("current Known lacks old observe".into())
        })?;
        insert_recorded_observe(
            &mut requests,
            id,
            &known.effect.environment_config,
            &known.effect.observe_hash,
            observe,
        )?;
    }
    for (id, action) in recovered {
        if action.kind == TaskActionKindRecord::Run && !changed.contains(id) {
            let effect = action.final_effect.as_ref().ok_or_else(|| {
                TaskObserveRequestError::Invalid("running task lacks final observe".into())
            })?;
            insert_recorded_observe(
                &mut requests,
                id,
                &effect.environment_config,
                &effect.observe_hash,
                &effect.observe,
            )?;
        }
    }
    if let Some(operation) = state.operation() {
        for action in operation.task_actions() {
            if action.kind != TaskActionKindRecord::Release
                || action.status != TaskActionStatusRecord::Running
            {
                continue;
            }
            let old = action.old_effect.as_ref().ok_or_else(|| {
                TaskObserveRequestError::Invalid("running release lacks old observe".into())
            })?;
            let observe = old.observe.as_ref().ok_or_else(|| {
                TaskObserveRequestError::Invalid("running release lacks old observe".into())
            })?;
            insert_recorded_observe(
                &mut requests,
                &action.resource_id,
                &old.environment_config,
                &old.observe_hash,
                observe,
            )?;
        }
    }
    Ok(requests
        .into_iter()
        .map(|(approval, execution_json)| TaskObserveRequest {
            approval,
            execution_json,
        })
        .collect())
}

fn insert_recorded_observe(
    requests: &mut std::collections::BTreeMap<TaskObserveApproval, String>,
    resource_id: &str,
    environment_config: &str,
    observe_hash: &str,
    observe: &crate::state::task_record::TaskExecutionRecord,
) -> Result<(), TaskObserveRequestError> {
    let approval = TaskObserveApproval::new(
        environment_config.to_owned(),
        resource_id.to_owned(),
        observe_hash.to_owned(),
    )
    .map_err(TaskObserveRequestError::Invalid)?;
    let execution_json =
        serde_json::to_string(observe).map_err(TaskObserveRequestError::Serialize)?;
    requests.insert(approval, execution_json);
    Ok(())
}

/// Returns the first resource that requires DirectoryLink lifecycle support.
pub(crate) fn directory_link_resource_id(
    desired: &ResolvedDesired,
    known: &crate::domain::known::KnownState,
) -> Option<FullyQualifiedResourceId> {
    desired
        .variants()
        .iter()
        .find(|resource| matches!(resource, ResolvedResource::DirectoryLink(_)))
        .map(|resource| resource.resource_id().clone())
        .or_else(|| {
            known
                .variants()
                .find(|resource| matches!(resource, KnownResource::DirectoryLink(_)))
                .map(|resource| resource.resource_id().clone())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::directory_link::ResolvedDirectoryLink;
    use crate::domain::file_link::ResolvedFileLink;
    use crate::domain::known::KnownDirectoryLink;
    use crate::schema_generation::{CURRENT_MANAGED_GENERATION, current_profile};
    use crate::test_support::{
        forbid_desired_dependencies, forbid_mutation, forbid_target_inspection,
    };
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_WORKSPACE: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn task_identity_collision_rejects_before_task_or_file_observation() {
        use crate::domain::task::{
            ResolvedTask, TaskApply, TaskExecution, TaskProcess, TaskRemoval, TaskRun, TaskStdin,
        };

        let execution = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "/usr/bin/true".into(),
                arguments: Vec::new(),
            }),
            working_directory: std::env::temp_dir().to_string_lossy().into_owned(),
            inherit_env: Vec::new(),
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let task = |name: &str| {
            ResolvedTask::new(
                FullyQualifiedResourceId::parse(name).unwrap(),
                Some("same-effect".into()),
                execution.clone(),
                TaskApply {
                    execution: execution.clone(),
                    capture: None,
                },
                TaskRemoval::Persistent,
            )
        };
        let desired = ResolvedDesired::new(
            ProfileId::parse("base").unwrap(),
            vec![task("base/a"), task("base/b")],
        )
        .unwrap();
        let _no_target_inspection = forbid_target_inspection();
        let plan = plan_with_task_facts(
            &desired,
            &KnownState::empty(),
            &[],
            std::path::Path::new("/missing-home"),
            || panic!("effect-key collision must prevent task observation"),
        )
        .unwrap();
        assert!(!plan.is_executable());
        assert!(plan.resource_actions().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn task_status_keeps_file_observation_when_task_observe_is_unapproved() {
        let workspace = Workspace::new();
        let marker = workspace.root.join("observe-ran");
        fs::write(
            workspace.root.join("portable/profiles/base.yaml"),
            format!(
                "schema_version: {CURRENT_MANAGED_GENERATION}\nid: base\nresources:\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source: {{ store: files, path: source }}\n      target: ~/.item\n  job:\n    type: task\n    properties:\n      observe:\n        run: {{ process: {{ executable: /bin/sh, arguments: ['-c', \"touch '{}'\"] }} }}\n        working_directory: {}\n      apply:\n        run: {{ process: {{ executable: /usr/bin/true, arguments: [] }} }}\n        working_directory: {}\n      persistent: true\n",
                marker.display(),
                workspace.root.display(),
                workspace.root.display(),
            ),
        )
        .unwrap();
        let request = DeclarationRequest {
            context: workspace.context(),
            root: None,
        };
        let _read_only = crate::test_support::forbid_mutation();
        let report = task_status(&request, &ApprovalSet::new(&[]), &mut |_, _, _| {}).unwrap();
        assert_eq!(report.file_resources.len(), 1);
        assert!(matches!(
            report.file_resources[0].actual,
            StatusActual::Available(_)
        ));
        assert_eq!(report.task_resources.len(), 1);
        assert_eq!(
            report.task_resources[0].desired_actual,
            Some(TaskActual::Unobserved)
        );
        assert!(report.has_unavailable_observation);
        assert!(!marker.exists());
    }

    #[test]
    fn task_plan_uses_typed_observation_after_identity_preflight() {
        use crate::domain::plan::ActionKind;
        use crate::domain::task::{
            ResolvedTask, TaskActual, TaskApply, TaskExecution, TaskObservationSource, TaskProcess,
            TaskRemoval, TaskRun, TaskStdin,
        };

        let workspace = Workspace::new();
        let id = FullyQualifiedResourceId::parse("base/job").unwrap();
        let execution = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "/usr/bin/true".into(),
                arguments: Vec::new(),
            }),
            working_directory: workspace.root.join("home").to_string_lossy().into_owned(),
            inherit_env: Vec::new(),
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let desired = ResolvedDesired::new(
            ProfileId::parse("base").unwrap(),
            vec![ResolvedTask::new(
                id.clone(),
                Some("job".into()),
                execution.clone(),
                TaskApply {
                    execution,
                    capture: None,
                },
                TaskRemoval::Persistent,
            )],
        )
        .unwrap();
        let state = TaskStateDocument::decode(
            &serde_json::to_vec(&serde_json::json!({
                "schema_version": CURRENT_MANAGED_GENERATION,
                "resources": {},
                "applied_lifecycle_topology": {"current": [], "historical": []},
                "active_operation": null,
                "manual_resolutions": [],
            }))
            .unwrap(),
            &workspace.root.join("state"),
        )
        .unwrap();
        let config = workspace.root.join("portable").join("config.yaml");
        let requests =
            required_task_observes(Some(&desired), &state, config.to_str().unwrap()).unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].approval.resource_id(), "base/job");
        assert!(requests[0].execution_json.contains("/usr/bin/true"));
        let _no_mutation = forbid_mutation();
        for (observation, expected) in [
            (TaskActual::Unsatisfied, vec![ActionKind::RunTask]),
            (
                TaskActual::InspectionError(crate::domain::task::TaskInspectionError::Timeout),
                Vec::new(),
            ),
        ] {
            let plan = plan_with_task_facts(
                &desired,
                &KnownState::empty(),
                &[],
                &workspace.root.join("home"),
                || {
                    let mut actual = TaskActualState::default();
                    actual
                        .insert(id.clone(), TaskObservationSource::Desired, observation)
                        .unwrap();
                    Ok(actual)
                },
            )
            .unwrap();
            assert_eq!(plan.is_executable(), !expected.is_empty());
            assert_eq!(
                plan.resource_actions()
                    .iter()
                    .map(|action| action.kind())
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }

    struct Workspace {
        root: std::path::PathBuf,
    }

    impl Workspace {
        fn new() -> Self {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time follows the Unix epoch")
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "loadout-queries-{}-{}-{nonce}",
                std::process::id(),
                NEXT_WORKSPACE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            for directory in ["home", "portable/profiles", "store", "state"] {
                fs::create_dir_all(root.join(directory)).unwrap();
            }
            fs::write(root.join("store/source"), "source\n").unwrap();
            fs::write(
                root.join("portable/config.yaml"),
                "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [profiles]\nstores:\n  files:\n    type: local\n    properties:\n      path: ../store\n",
            )
            .unwrap();
            fs::write(
                root.join("portable/profiles/base.yaml"),
                current_profile!("\nid: base\nresources:\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source:\n        store: files\n        path: source\n      target: ~/.item\n"),
            )
            .unwrap();
            let root = crate::domain::paths::ResolvedPath::from_platform_canonicalized(
                fs::canonicalize(root).unwrap(),
            )
            .unwrap()
            .into_path_buf();
            Self { root }
        }

        fn context(&self) -> ResolverContext {
            ResolverContext::new(
                self.root.join("home"),
                self.root.join("runtime/loadout.yaml"),
                self.root.join("portable/config.yaml"),
                self.root.join("state"),
            )
            .unwrap()
        }

        fn repository(&self) -> StateRepository {
            StateRepository::new(self.context().state_directory().clone())
        }
    }

    impl Drop for Workspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn persisted_known_file_link(resource: &ResolvedFileLink) -> serde_json::Value {
        serde_json::json!({
            "definition_hash": crate::domain::hashes::definition_hash(resource).unwrap().as_str(),
            "effect": {
                "kind": "file_link",
                "source_path": resource.source_path().as_ref(),
                "target_path": resource.target_path().as_ref(),
                "link_target": resource.link_target().as_path().as_ref(),
            },
        })
    }

    #[test]
    fn profile_and_desired_queries_do_not_inspect_targets_or_mutate() {
        let workspace = Workspace::new();
        let context = workspace.context();
        let _no_mutation = forbid_mutation();
        let _no_target_inspection = forbid_target_inspection();

        let profiles = profiles(&context).unwrap();
        assert_eq!(profiles.profiles.len(), 1);
        assert_eq!(profiles.profiles[0].id().as_str(), "base");
        assert_eq!(
            profiles.profiles[0].resources()[0].resource_id().as_str(),
            "item"
        );

        let desired = desired_resources(&DeclarationRequest {
            context,
            root: None,
        })
        .unwrap();
        assert_eq!(desired.root_profile.as_str(), "base");
        assert_eq!(desired.resources[0].resource_id().as_str(), "base/item");
    }

    #[test]
    fn old_profile_schema_is_rejected_before_status_inspects_a_target() {
        let workspace = Workspace::new();
        fs::write(
            workspace.root.join("portable/profiles/base.yaml"),
            "schema_version: 2\nid: base\nresources: {}\n",
        )
        .unwrap();
        let _no_target_inspection = forbid_target_inspection();

        let report = status(
            &DeclarationRequest {
                context: workspace.context(),
                root: None,
            },
            &workspace.repository(),
        )
        .unwrap();
        assert!(matches!(
            report.desired,
            StatusDesired::Unavailable(QueryError::Resolution(
                ResolverError::InvalidProfileSchema { .. }
            ))
        ));
    }

    #[test]
    fn known_only_directory_link_requires_fail_closed_planning() {
        let root = std::env::temp_dir().join("loadout-known-only-directory-link");
        let directory_link = ResolvedDirectoryLink::new(
            FullyQualifiedResourceId::parse("base/nvim").unwrap(),
            crate::domain::paths::ResolvedPath::new(root.join("store/nvim")).unwrap(),
            crate::domain::paths::ResolvedPath::new(root.join("home/.config/nvim")).unwrap(),
        )
        .unwrap();
        let desired = ResolvedDesired::new(
            ProfileId::parse("base").unwrap(),
            Vec::<ResolvedResource>::new(),
        )
        .unwrap();
        let known = crate::domain::known::KnownState::new([KnownDirectoryLink::from_resolved(
            &directory_link,
        )])
        .unwrap();

        assert_eq!(
            directory_link_resource_id(&desired, &known),
            Some(FullyQualifiedResourceId::parse("base/nvim").unwrap())
        );
    }

    #[cfg(windows)]
    #[test]
    fn workspace_root_uses_the_canonical_windows_spelling() {
        let workspace = Workspace::new();

        assert_eq!(
            crate::domain::paths::ResolvedPath::new(workspace.root.clone()).unwrap(),
            crate::domain::paths::ResolvedPath::from_platform_canonicalized(
                fs::canonicalize(&workspace.root).unwrap()
            )
            .unwrap()
        );
    }

    #[test]
    fn desired_query_keeps_a_missing_final_source_as_a_resolved_declaration() {
        let workspace = Workspace::new();
        fs::remove_file(workspace.root.join("store/source")).unwrap();

        let report = desired_resources(&DeclarationRequest {
            context: workspace.context(),
            root: None,
        })
        .unwrap();

        assert_eq!(report.resources.len(), 1);
        let ResolvedResource::FileLink(resource) = &report.resources[0] else {
            panic!("fixture resolves a file link");
        };
        assert_eq!(
            resource.source_path().as_ref(),
            workspace.root.join("store/source")
        );
    }

    #[test]
    fn validate_retains_final_source_verification() {
        let workspace = Workspace::new();
        fs::remove_file(workspace.root.join("store/source")).unwrap();

        assert!(matches!(
            validate(&ValidationRequest {
                context: workspace.context(),
                selection: ValidationSelection::Root(None),
            }),
            Err(QueryError::Resolution(
                ResolverError::SourceVerification { .. }
            ))
        ));
    }

    #[test]
    fn complete_configuration_validation_retains_final_source_verification() {
        let workspace = Workspace::new();
        fs::remove_file(workspace.root.join("store/source")).unwrap();

        assert!(matches!(
            configuration(&workspace.context()),
            Err(QueryError::Resolution(
                ResolverError::SourceVerification { .. }
            ))
        ));
    }

    #[test]
    fn known_query_has_no_declaration_or_target_dependency() {
        let workspace = Workspace::new();
        let _no_mutation = forbid_mutation();
        let _no_target_inspection = forbid_target_inspection();
        let _no_declaration = forbid_desired_dependencies();

        let report = known_resources(&workspace.repository()).unwrap();
        assert!(report.resources.is_empty());
        assert!(!workspace.root.join("state/state.lock").exists());
    }

    #[test]
    fn status_reports_desired_only_with_a_non_ownership_observation() {
        let workspace = Workspace::new();
        let _no_mutation = forbid_mutation();
        let report = status(
            &DeclarationRequest {
                context: workspace.context(),
                root: None,
            },
            &workspace.repository(),
        )
        .unwrap();

        let StatusDesired::Available {
            root_profile,
            resources,
        } = report.desired
        else {
            panic!("expected resolved Desired status report");
        };
        assert_eq!(root_profile.as_str(), "base");
        assert!(report.active_operation.is_none());
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0].relationship(), StatusRelationship::DesiredOnly);
        assert!(matches!(
            resources[0].actual,
            StatusActual::Available(crate::domain::actual::ActualResource::FileLink(ref actual))
                if matches!(actual.observation(), crate::domain::actual::TargetObservation::Missing)
        ));
        assert!(!workspace.root.join("state/state.lock").exists());
    }

    #[test]
    fn status_retains_active_operation_and_skips_target_observation_when_desired_is_unavailable() {
        let workspace = Workspace::new();
        fs::write(
            workspace.root.join("state/state.json"),
            serde_json::json!({
                "schema_version": CURRENT_MANAGED_GENERATION,
                "manual_resolutions": [],
                "resources": {},
                "applied_lifecycle_topology": { "current": [], "historical": [] },
                "active_operation": {
                    "id": "interrupted-operation",
                    "desired_hash": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
                    "actions": {
                        "a1": {
                            "kind": "create_link",
                            "resource_id": "base/pending",
                            "target_path": workspace.root.join("home/.pending"),
                            "precondition": { "target": "missing" },
                            "postcondition": {
                                "target": "expected_link",
                                "link_target": workspace.root.join("store/source"),
                            },
                            "status": "pending",
                        },
                    },
                    "schedule": ["a1"],
                    "skip_reasons": {},
                    "graph": {
                        "actions": [{
                            "id": "a1",
                            "resource_id": "base/pending",
                            "role": "current_create",
                            "topology_authority": { "current": [], "historical": [] },
                            "topology_delta": { "add_current_direct": [], "remove_current_direct": [], "add_historical_direct": [], "remove_historical_direct": [], "add_current_barriers": [], "remove_current_barriers": [], "add_historical_barriers": [], "remove_historical_barriers": [], "advance_current_barriers": [], "advance_historical_barriers": [], "replace_current_barriers": [], "replace_historical_barriers": [] },
                        }],
                        "direct_edges": [],
                        "barriers": [],
                        "schedule": ["a1"],
                        "stale_topology_snapshot": { "current": [], "historical": [] },
                    },
                },
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            workspace.root.join("portable/profiles/base.yaml"),
            "not: a valid profile declaration\n",
        )
        .unwrap();
        let _no_target_inspection = forbid_target_inspection();

        let report = status(
            &DeclarationRequest {
                context: workspace.context(),
                root: None,
            },
            &workspace.repository(),
        )
        .unwrap();

        assert!(report.active_operation.is_some());
        assert!(matches!(report.desired, StatusDesired::Unavailable(_)));
        assert!(!report.has_unavailable_observation);
    }

    #[test]
    fn status_classifies_matching_changed_and_known_only_definitions() {
        let workspace = Workspace::new();
        fs::write(
            workspace.root.join("portable/profiles/base.yaml"),
            current_profile!("\nid: base\nresources:\n  changed:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source:\n        store: files\n        path: source\n      target: ~/.changed\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source:\n        store: files\n        path: source\n      target: ~/.item\n"),
        )
        .unwrap();
        let desired_item = desired_resources(&DeclarationRequest {
            context: workspace.context(),
            root: None,
        })
        .unwrap()
        .resources
        .into_iter()
        .find(|resource| resource.resource_id().as_str() == "base/item")
        .unwrap();
        let ResolvedResource::FileLink(desired_item) = desired_item else {
            panic!("fixture resolves a file link");
        };
        let mut resources = serde_json::Map::new();
        resources.insert(
            "base/item".to_owned(),
            persisted_known_file_link(&desired_item),
        );
        resources.insert(
            "base/changed".to_owned(),
            persisted_known_file_link(
                &ResolvedFileLink::new(
                    FullyQualifiedResourceId::parse("base/changed").unwrap(),
                    crate::domain::paths::ResolvedPath::new(
                        workspace.root.join("store/previous-source"),
                    )
                    .unwrap(),
                    crate::domain::paths::ResolvedPath::new(workspace.root.join("home/.changed"))
                        .unwrap(),
                )
                .unwrap(),
            ),
        );
        resources.insert(
            "base/legacy".to_owned(),
            persisted_known_file_link(
                &ResolvedFileLink::new(
                    FullyQualifiedResourceId::parse("base/legacy").unwrap(),
                    crate::domain::paths::ResolvedPath::new(workspace.root.join("store/source"))
                        .unwrap(),
                    crate::domain::paths::ResolvedPath::new(workspace.root.join("home/.legacy"))
                        .unwrap(),
                )
                .unwrap(),
            ),
        );
        fs::write(
            workspace.root.join("state/state.json"),
            serde_json::json!({
                "schema_version": CURRENT_MANAGED_GENERATION,
                "manual_resolutions": [],
                "resources": resources,
                "applied_lifecycle_topology": { "current": [], "historical": [] },
                "active_operation": null,
            })
            .to_string(),
        )
        .unwrap();

        let report = status(
            &DeclarationRequest {
                context: workspace.context(),
                root: None,
            },
            &workspace.repository(),
        )
        .unwrap();

        let StatusDesired::Available { resources, .. } = report.desired else {
            panic!("expected resolved Desired status report");
        };
        assert_eq!(resources.len(), 3);
        assert_eq!(resources[0].resource_id.as_str(), "base/changed");
        assert_eq!(
            resources[0].relationship(),
            StatusRelationship::DefinitionChanged
        );
        assert!(resources[0].desired.is_some());
        assert!(resources[0].known.is_some());
        assert_eq!(resources[1].resource_id.as_str(), "base/item");
        assert_eq!(
            resources[1].relationship(),
            StatusRelationship::DefinitionsMatch
        );
        assert!(resources[1].desired.is_some());
        assert!(resources[1].known.is_some());
        assert_eq!(resources[2].resource_id.as_str(), "base/legacy");
        assert_eq!(resources[2].relationship(), StatusRelationship::KnownOnly);
        assert!(resources[2].desired.is_none());
        assert!(resources[2].known.is_some());
        assert!(resources.iter().all(|resource| {
            matches!(
                resource.actual,
                StatusActual::Available(crate::domain::actual::ActualResource::FileLink(ref actual))
                    if matches!(actual.observation(), crate::domain::actual::TargetObservation::Missing)
            )
        }));
    }

    #[test]
    fn status_retains_desired_known_and_active_operation_when_inspector_initialization_fails() {
        let workspace = Workspace::new();
        let desired = desired_resources(&DeclarationRequest {
            context: workspace.context(),
            root: None,
        })
        .unwrap()
        .resources
        .pop()
        .unwrap();
        let ResolvedResource::FileLink(desired) = desired else {
            panic!("fixture resolves a file link");
        };
        fs::write(
            workspace.root.join("state/state.json"),
            serde_json::json!({
                "schema_version": CURRENT_MANAGED_GENERATION,
                "manual_resolutions": [],
                "resources": {
                    "base/item": persisted_known_file_link(&desired),
                },
                "applied_lifecycle_topology": { "current": [], "historical": [] },
                "active_operation": {
                    "id": "interrupted-operation",
                    "desired_hash": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
                    "actions": {
                        "a1": {
                            "kind": "create_link",
                            "resource_id": "base/pending",
                            "target_path": workspace.root.join("home/.pending"),
                            "precondition": { "target": "missing" },
                            "postcondition": {
                                "target": "expected_link",
                                "link_target": workspace.root.join("store/source"),
                            },
                            "status": "pending",
                        },
                    },
                    "schedule": ["a1"],
                    "skip_reasons": {},
                    "graph": {
                        "actions": [{
                            "id": "a1",
                            "resource_id": "base/pending",
                            "role": "current_create",
                            "topology_authority": { "current": [], "historical": [] },
                            "topology_delta": { "add_current_direct": [], "remove_current_direct": [], "add_historical_direct": [], "remove_historical_direct": [], "add_current_barriers": [], "remove_current_barriers": [], "add_historical_barriers": [], "remove_historical_barriers": [], "advance_current_barriers": [], "advance_historical_barriers": [], "replace_current_barriers": [], "replace_historical_barriers": [] },
                        }],
                        "direct_edges": [],
                        "barriers": [],
                        "schedule": ["a1"],
                        "stale_topology_snapshot": { "current": [], "historical": [] },
                    },
                },
            })
            .to_string(),
        )
        .unwrap();

        let report = status_with_inspector(
            &DeclarationRequest {
                context: workspace.context(),
                root: None,
            },
            &workspace.repository(),
            |home_directory| {
                fs::remove_dir(home_directory).unwrap();
                fs::write(home_directory, "unavailable home directory\n").unwrap();
                FileLinkInspector::new(home_directory)
            },
        )
        .unwrap();

        assert!(report.active_operation.is_some());
        assert!(report.has_unavailable_observation);
        assert!(matches!(
            report.inspection_initialization_error,
            Some(TargetInspectionError::HomeDirectoryNotDirectory { .. })
        ));
        let StatusDesired::Available {
            root_profile,
            resources,
        } = report.desired
        else {
            panic!("expected resolved Desired status report");
        };
        assert_eq!(root_profile.as_str(), "base");
        assert_eq!(resources.len(), 1);
        assert!(resources[0].desired.is_some());
        assert!(resources[0].known.is_some());
        assert!(matches!(
            resources[0].actual,
            StatusActual::Unavailable(StatusUnavailable::InspectorInitialization)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn status_preserves_a_matching_desired_only_link_as_unmanaged() {
        use std::os::unix::fs::symlink;

        let workspace = Workspace::new();
        symlink(
            workspace.root.join("store/source"),
            workspace.root.join("home/.item"),
        )
        .unwrap();
        let report = status(
            &DeclarationRequest {
                context: workspace.context(),
                root: None,
            },
            &workspace.repository(),
        )
        .unwrap();

        let StatusDesired::Available { resources, .. } = report.desired else {
            panic!("expected resolved Desired status report");
        };
        assert!(matches!(
            resources[0].actual,
            StatusActual::Available(crate::domain::actual::ActualResource::FileLink(ref actual))
                if matches!(actual.observation(), crate::domain::actual::TargetObservation::MatchingUnmanagedLink { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn status_retains_completed_rows_when_an_observation_is_unavailable() {
        use std::os::unix::fs::PermissionsExt;

        let workspace = Workspace::new();
        fs::write(
            workspace.root.join("portable/profiles/base.yaml"),
            current_profile!("\nid: base\nresources:\n  another:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source:\n        store: files\n        path: source\n      target: ~/.another\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source:\n        store: files\n        path: source\n      target: ~/.blocked/item\n"),
        )
        .unwrap();
        let blocked = workspace.root.join("home/.blocked");
        fs::create_dir(&blocked).unwrap();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
        let report = status(
            &DeclarationRequest {
                context: workspace.context(),
                root: None,
            },
            &workspace.repository(),
        )
        .unwrap();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();

        let StatusDesired::Available { resources, .. } = report.desired else {
            panic!("expected resolved Desired status report");
        };
        assert!(report.has_unavailable_observation);
        assert!(matches!(
            resources[0].actual,
            StatusActual::Available(crate::domain::actual::ActualResource::FileLink(ref actual))
                if matches!(actual.observation(), crate::domain::actual::TargetObservation::Missing)
        ));
        assert!(matches!(
            resources[1].actual,
            StatusActual::Unavailable(StatusUnavailable::Observation(_))
        ));
        assert!(report.active_operation.is_none());
    }

    #[test]
    fn invalid_state_prevents_status_target_inspection() {
        let workspace = Workspace::new();
        fs::write(workspace.root.join("state/state.json"), "not json").unwrap();
        let _no_mutation = forbid_mutation();
        let _no_target_inspection = forbid_target_inspection();

        assert!(matches!(
            status(
                &DeclarationRequest {
                    context: workspace.context(),
                    root: None,
                },
                &workspace.repository(),
            ),
            Err(QueryError::State(_))
        ));
    }
}
