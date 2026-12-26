//! Internal task action sequencing across the executor and durable state boundary.

use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
};

use crate::{
    declaration::runtime_config::TaskObserveApproval,
    domain::{
        ids::FullyQualifiedResourceId,
        task::{
            PinnedTaskFile, TaskArgument, TaskCaptureField, TaskCaptureSource, TaskCaptureType,
            TaskExecution, TaskInterpreter, TaskProcess, TaskRun, TaskScript, TaskShell, TaskStdin,
        },
    },
    executor::task::{self, PreparedTask, RecheckedTask, TaskRole, TaskRunOutcome},
    inspection::task_approval::ApprovalSet,
    state::{
        task_artifact::{verify_task_artifact, verify_task_update_artifact},
        task_record::{
            TaskActionKindRecord, TaskActionRecord, TaskActionStatusRecord, TaskArgumentRecord,
            TaskArtifactManifestRecord, TaskCaptureRecord, TaskCaptureSourceRecord,
            TaskCaptureTypeRecord, TaskConditionRecord, TaskExecutionRecord,
            TaskObservationResultRecord, TaskObservationSourceRecord, TaskPinnedFileRecord,
            TaskPostObservation, TaskRunRecord, TaskStdinRecord, TaskVerifiedOutcome,
        },
    },
};

/// The repository implementation makes every progress update durable before returning.
pub(crate) trait TaskActionBackend {
    type Error;

    /// Checks approvals and write readiness without creating an operation.
    fn preflight(&mut self, actions: &[TaskActionRecord]) -> Result<(), Self::Error>;
    fn begin(&mut self, actions: &[TaskActionRecord]) -> Result<(), Self::Error>;
    fn mark_running(&mut self, action: &TaskActionRecord) -> Result<(), Self::Error>;
    /// Rechecks ephemeral Desired source proofs immediately before task launch.
    fn recheck_inputs(&mut self, action: &TaskActionRecord) -> Result<(), Self::Error>;
    fn observe(
        &mut self,
        action: &TaskActionRecord,
        source: TaskObservationSourceRecord,
        artifact_root: &Path,
    ) -> Result<TaskObservationResultRecord, TaskObserveError>;
    fn mark_launch_attempted(&mut self, action: &TaskActionRecord) -> Result<(), Self::Error>;
    fn run_process(&mut self, task: RecheckedTask) -> TaskRunOutcome {
        task.launch()
    }
    fn process_output(&mut self, _outcome: &TaskRunOutcome) {}
    fn record_verified_outcome(
        &mut self,
        action: &TaskActionRecord,
        outcome: &TaskVerifiedOutcome,
    ) -> Result<(), Self::Error>;
    /// Commits progress, Known, and recorded topology delta atomically.
    fn commit_success(&mut self, action: &TaskActionRecord) -> Result<(), Self::Error>;
    fn mark_failed(&mut self, action: &TaskActionRecord) -> Result<(), Self::Error>;
    fn mark_uncertain(&mut self, action: &TaskActionRecord) -> Result<(), Self::Error>;
    /// Removes persistent Known and its recorded topology delta atomically without a process.
    fn release(&mut self, action: &TaskActionRecord) -> Result<(), Self::Error>;
    /// Records skipped pending actions after a failure or uncertain outcome.
    fn abort_after(&mut self, action: &TaskActionRecord) -> Result<(), Self::Error>;
    /// Closes an operation after every action has a terminal durable status.
    fn finish(&mut self) -> Result<(), Self::Error>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TaskObserveError {
    Unapproved,
    Unavailable,
    Timeout,
    Conflict,
    CommandError,
}

#[derive(Debug)]
pub(crate) enum TaskCoordinatorError<E> {
    UnapprovedObservation,
    InvalidAction(String),
    Artifact(String),
    Runner(task::TaskPreflightError),
    Backend(E),
}

impl<E: fmt::Display> fmt::Display for TaskCoordinatorError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnapprovedObservation => formatter.write_str("task observation is unapproved"),
            Self::InvalidAction(message) => write!(formatter, "invalid task action: {message}"),
            Self::Artifact(message) => write!(formatter, "invalid task artifact: {message}"),
            Self::Runner(error) => write!(formatter, "task runner preflight failed: {error:?}"),
            Self::Backend(error) => write!(formatter, "task state publication failed: {error}"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TaskActionResult {
    Succeeded,
    FailedBeforeLaunch,
    Uncertain,
}

pub(crate) struct PreparedAction {
    record: TaskActionRecord,
    manifest: TaskArtifactManifestRecord,
    runner: Option<PreparedTask>,
}

/// Executes only the supplied recorded schedule after whole-operation preflight.
pub(crate) fn execute_actions<B: TaskActionBackend>(
    state_directory: &Path,
    actions: &[TaskActionRecord],
    backend: &mut B,
) -> Result<Vec<TaskActionResult>, TaskCoordinatorError<B::Error>> {
    let prepared = actions
        .iter()
        .map(|action| prepare_action(state_directory, action))
        .collect::<Result<Vec<_>, _>>()?;
    backend
        .preflight(actions)
        .map_err(TaskCoordinatorError::Backend)?;
    backend
        .begin(actions)
        .map_err(TaskCoordinatorError::Backend)?;
    let mut results = Vec::new();
    for action in prepared {
        let recorded = action.record.clone();
        let result = execute_recorded_action(state_directory, &recorded, action, backend)?;
        let stop = result != TaskActionResult::Succeeded;
        results.push(result);
        if stop {
            backend
                .abort_after(&recorded)
                .map_err(TaskCoordinatorError::Backend)?;
            break;
        }
    }
    if results.last() != Some(&TaskActionResult::Uncertain) {
        backend.finish().map_err(TaskCoordinatorError::Backend)?;
    }
    Ok(results)
}

/// Preflights one recorded task before a mixed operation is created.
pub(crate) fn preflight_recorded_action<E>(
    state_directory: &Path,
    action: &TaskActionRecord,
) -> Result<PreparedAction, TaskCoordinatorError<E>> {
    prepare_action(state_directory, action)
}

/// Executes one scheduled task using the preparation captured before operation creation.
pub(crate) fn execute_recorded_action<B: TaskActionBackend>(
    state_directory: &Path,
    recorded: &TaskActionRecord,
    prepared: PreparedAction,
    backend: &mut B,
) -> Result<TaskActionResult, TaskCoordinatorError<B::Error>> {
    execute_recorded_action_checked(state_directory, recorded, prepared, backend, |_| Ok(()))
}

pub(super) enum TaskPrelaunchCheck {
    Prerequisites,
    Inputs,
}

pub(super) fn execute_recorded_action_checked<B: TaskActionBackend>(
    state_directory: &Path,
    recorded: &TaskActionRecord,
    prepared: PreparedAction,
    backend: &mut B,
    mut check: impl FnMut(TaskPrelaunchCheck) -> Result<(), B::Error>,
) -> Result<TaskActionResult, TaskCoordinatorError<B::Error>> {
    if recorded != &prepared.record {
        return Err(TaskCoordinatorError::InvalidAction(
            "recorded task differs from the preflight action".into(),
        ));
    }
    let mut action = prepared.record;
    backend
        .mark_running(&action)
        .map_err(TaskCoordinatorError::Backend)?;
    action
        .mark_running()
        .map_err(|error| TaskCoordinatorError::InvalidAction(format!("{error:?}")))?;
    if check(TaskPrelaunchCheck::Prerequisites).is_err() {
        return fail_before_launch(&mut action, backend);
    }
    let artifact_root = match validate_action_artifact::<B::Error>(state_directory, &action) {
        Ok((manifest, root)) if manifest == prepared.manifest => root,
        _ => return fail_before_launch(&mut action, backend),
    };
    let TaskConditionRecord::TaskObservation { source, result } = action.precondition else {
        return Err(TaskCoordinatorError::InvalidAction(
            "missing observation precondition".into(),
        ));
    };
    if backend.observe(&action, source, &artifact_root) != Ok(result) {
        return fail_before_launch(&mut action, backend);
    }
    if action.kind == TaskActionKindRecord::Release {
        backend
            .release(&action)
            .map_err(TaskCoordinatorError::Backend)?;
        return Ok(TaskActionResult::Succeeded);
    }
    let runner = prepared
        .runner
        .ok_or_else(|| TaskCoordinatorError::InvalidAction("missing process execution".into()))?;
    let execution = domain_execution(
        action
            .execution
            .as_ref()
            .ok_or_else(|| TaskCoordinatorError::InvalidAction("missing execution".into()))?,
    );
    let capture = action.capture.as_ref().map(domain_capture);
    let managed_data = action
        .old_effect
        .as_ref()
        .map(|effect| &effect.managed_data);
    if check(TaskPrelaunchCheck::Inputs).is_err() || backend.recheck_inputs(&action).is_err() {
        return fail_before_launch(&mut action, backend);
    }
    let root = match execution_root::<B::Error>(state_directory, &action, &artifact_root) {
        Ok(root) => root,
        Err(_) => return fail_before_launch(&mut action, backend),
    };
    let rechecked = match runner.recheck_published_artifact(
        &execution,
        &root,
        managed_data,
        capture.as_ref(),
    ) {
        Ok(rechecked) => rechecked,
        Err(_) => return fail_before_launch(&mut action, backend),
    };
    backend
        .mark_launch_attempted(&action)
        .map_err(TaskCoordinatorError::Backend)?;
    action
        .mark_launch_attempted()
        .map_err(|error| TaskCoordinatorError::InvalidAction(format!("{error:?}")))?;
    let result = backend.run_process(rechecked);
    backend.process_output(&result);
    let TaskRunOutcome::Success { managed_data, .. } = result else {
        return mark_uncertain(&mut action, backend);
    };
    let TaskConditionRecord::TaskObservation { source, result } = action.postcondition else {
        return Err(TaskCoordinatorError::InvalidAction(
            "missing observation postcondition".into(),
        ));
    };
    if backend.observe(&action, source, &artifact_root) != Ok(result) {
        return mark_uncertain(&mut action, backend);
    }
    let outcome = TaskVerifiedOutcome {
        exit_code: 0,
        post_observation: match action.kind {
            TaskActionKindRecord::Run | TaskActionKindRecord::Update => {
                TaskPostObservation::Satisfied
            }
            TaskActionKindRecord::Remove => TaskPostObservation::Unsatisfied,
            TaskActionKindRecord::Release => unreachable!("release has no process"),
        },
        managed_data,
    };
    let mut candidate = action.clone();
    candidate
        .record_verified_outcome(outcome.clone(), &prepared.manifest)
        .map_err(|error| TaskCoordinatorError::InvalidAction(format!("{error:?}")))?;
    backend
        .record_verified_outcome(&action, &outcome)
        .map_err(TaskCoordinatorError::Backend)?;
    action = candidate;
    backend
        .commit_success(&action)
        .map_err(TaskCoordinatorError::Backend)?;
    Ok(TaskActionResult::Succeeded)
}

fn fail_before_launch<B: TaskActionBackend>(
    action: &mut TaskActionRecord,
    backend: &mut B,
) -> Result<TaskActionResult, TaskCoordinatorError<B::Error>> {
    backend
        .mark_failed(action)
        .map_err(TaskCoordinatorError::Backend)?;
    action
        .mark_failed_before_launch()
        .map_err(|error| TaskCoordinatorError::InvalidAction(format!("{error:?}")))?;
    Ok(TaskActionResult::FailedBeforeLaunch)
}

fn mark_uncertain<B: TaskActionBackend>(
    action: &mut TaskActionRecord,
    backend: &mut B,
) -> Result<TaskActionResult, TaskCoordinatorError<B::Error>> {
    backend
        .mark_uncertain(action)
        .map_err(TaskCoordinatorError::Backend)?;
    action
        .mark_uncertain()
        .map_err(|error| TaskCoordinatorError::InvalidAction(format!("{error:?}")))?;
    Ok(TaskActionResult::Uncertain)
}

/// Resolves an interrupted action only from recorded durable progress.
pub(crate) fn recover_action<B: TaskActionBackend>(
    state_directory: &Path,
    action: &TaskActionRecord,
    backend: &mut B,
) -> Result<TaskActionResult, TaskCoordinatorError<B::Error>> {
    if action.status != TaskActionStatusRecord::Running {
        return Err(TaskCoordinatorError::InvalidAction(
            "recovery requires a running action".into(),
        ));
    }
    let (manifest, artifact_root) = validate_action_artifact(state_directory, action)?;
    if action.kind == TaskActionKindRecord::Release {
        let TaskConditionRecord::TaskObservation { source, result } = action.precondition else {
            return Err(TaskCoordinatorError::InvalidAction(
                "missing release precondition".into(),
            ));
        };
        match backend.observe(action, source, &artifact_root) {
            Ok(observed) if observed == result => {}
            Err(TaskObserveError::Unapproved) => {
                return Err(TaskCoordinatorError::UnapprovedObservation);
            }
            _ => {
                let mut unresolved = action.clone();
                return mark_uncertain(&mut unresolved, backend);
            }
        }
        backend
            .release(action)
            .map_err(TaskCoordinatorError::Backend)?;
        return Ok(TaskActionResult::Succeeded);
    }
    if action.verified_outcome.is_some() {
        action
            .validate(&manifest)
            .map_err(|error| TaskCoordinatorError::InvalidAction(format!("{error:?}")))?;
        backend
            .commit_success(action)
            .map_err(TaskCoordinatorError::Backend)?;
        return Ok(TaskActionResult::Succeeded);
    }
    let mut action = action.clone();
    if action.launch_attempted {
        mark_uncertain(&mut action, backend)
    } else {
        fail_before_launch(&mut action, backend)
    }
}

fn prepare_action<E>(
    state_directory: &Path,
    action: &TaskActionRecord,
) -> Result<PreparedAction, TaskCoordinatorError<E>> {
    let (manifest, artifact_root) = validate_action_artifact(state_directory, action)?;
    let runner =
        if action.kind == TaskActionKindRecord::Release {
            None
        } else {
            let execution =
                domain_execution(action.execution.as_ref().ok_or_else(|| {
                    TaskCoordinatorError::InvalidAction("missing execution".into())
                })?);
            let role = role(action.kind);
            let root = execution_root::<E>(state_directory, action, &artifact_root)?;
            let capture = action.capture.as_ref().map(domain_capture);
            Some(
                task::preflight(
                    &execution,
                    role,
                    Some(&root),
                    action
                        .old_effect
                        .as_ref()
                        .map(|effect| &effect.managed_data),
                    capture.as_ref(),
                )
                .map_err(TaskCoordinatorError::Runner)?,
            )
        };
    Ok(PreparedAction {
        record: action.clone(),
        manifest,
        runner,
    })
}

fn validate_action_artifact<E>(
    state_directory: &Path,
    action: &TaskActionRecord,
) -> Result<(TaskArtifactManifestRecord, PathBuf), TaskCoordinatorError<E>> {
    let id = FullyQualifiedResourceId::parse(&action.resource_id)
        .map_err(|error| TaskCoordinatorError::InvalidAction(format!("{error:?}")))?;
    let artifact = verify_task_artifact(state_directory, &id, &action.artifact)
        .map_err(|error| TaskCoordinatorError::Artifact(error.to_string()))?;
    let manifest: TaskArtifactManifestRecord = serde_json::from_value(artifact.manifest().clone())
        .map_err(|error| TaskCoordinatorError::Artifact(error.to_string()))?;
    action
        .validate(&manifest)
        .map_err(|error| TaskCoordinatorError::InvalidAction(format!("{error:?}")))?;
    Ok((manifest, artifact.root().to_owned()))
}

fn execution_root<E>(
    state_directory: &Path,
    action: &TaskActionRecord,
    ordinary_artifact: &Path,
) -> Result<PathBuf, TaskCoordinatorError<E>> {
    if action.kind != TaskActionKindRecord::Update {
        return Ok(ordinary_artifact
            .join("files")
            .join(role_name(role(action.kind))));
    }
    let id = FullyQualifiedResourceId::parse(&action.resource_id)
        .map_err(|error| TaskCoordinatorError::InvalidAction(error.to_string()))?;
    let reference = action.update_artifact.as_ref().ok_or_else(|| {
        TaskCoordinatorError::InvalidAction("update action has no execution bundle".into())
    })?;
    let artifact = verify_task_update_artifact(state_directory, &id, reference)
        .map_err(|error| TaskCoordinatorError::Artifact(error.to_string()))?;
    Ok(artifact.root().join("files").join("update"))
}

fn role(kind: TaskActionKindRecord) -> TaskRole {
    match kind {
        TaskActionKindRecord::Run | TaskActionKindRecord::Update => TaskRole::Apply,
        TaskActionKindRecord::Remove => TaskRole::Remove,
        TaskActionKindRecord::Release => unreachable!("release has no process"),
    }
}

fn role_name(role: TaskRole) -> &'static str {
    match role {
        TaskRole::Observe => "observe",
        TaskRole::Apply => "apply",
        TaskRole::Remove => "remove",
    }
}

/// Builds the exact approval identity for one recorded old or desired observation.
pub(crate) fn recorded_observe_approval(
    action: &TaskActionRecord,
    source: TaskObservationSourceRecord,
) -> Result<TaskObserveApproval, TaskObserveError> {
    let (environment_config, observe_hash) = match source {
        TaskObservationSourceRecord::Old => action.old_effect.as_ref().map(|effect| {
            let config = if action.kind == TaskActionKindRecord::Update {
                &action.environment_config
            } else {
                &effect.environment_config
            };
            (config, &effect.observe_hash)
        }),
        TaskObservationSourceRecord::Desired => action
            .final_effect
            .as_ref()
            .map(|effect| (&effect.environment_config, &effect.observe_hash)),
    }
    .ok_or(TaskObserveError::Unavailable)?;
    TaskObserveApproval::new(
        environment_config.clone(),
        action.resource_id.clone(),
        observe_hash.clone(),
    )
    .map_err(|_| TaskObserveError::Unavailable)
}

/// Runs a recorded observation only when its exact triple is approved.
#[cfg(test)]
pub(crate) fn observe_recorded_task(
    state_directory: &Path,
    action: &TaskActionRecord,
    source: TaskObservationSourceRecord,
    approvals: &ApprovalSet,
) -> Result<TaskObservationResultRecord, TaskObserveError> {
    observe_recorded_task_with(
        state_directory,
        action,
        source,
        approvals,
        &mut |_, _, _| {},
    )
}

pub(crate) fn observe_recorded_task_with(
    state_directory: &Path,
    action: &TaskActionRecord,
    source: TaskObservationSourceRecord,
    approvals: &ApprovalSet,
    report_observation: &mut crate::inspection::task::ObservationReporter<'_>,
) -> Result<TaskObservationResultRecord, TaskObserveError> {
    let approval = recorded_observe_approval(action, source)?;
    if !approvals.is_allowed(&approval) {
        return Err(TaskObserveError::Unapproved);
    }
    let effect = match source {
        TaskObservationSourceRecord::Old => action.old_effect.as_ref().map(|old| &old.artifact),
        TaskObservationSourceRecord::Desired => action
            .final_effect
            .as_ref()
            .map(|final_effect| &final_effect.artifact),
    }
    .ok_or(TaskObserveError::Unavailable)?;
    let id = FullyQualifiedResourceId::parse(&action.resource_id)
        .map_err(|_| TaskObserveError::Unavailable)?;
    let artifact = verify_task_artifact(state_directory, &id, effect)
        .map_err(|_| TaskObserveError::Unavailable)?;
    let manifest: TaskArtifactManifestRecord = serde_json::from_value(artifact.manifest().clone())
        .map_err(|_| TaskObserveError::Unavailable)?;
    action
        .validate_observe_source(source, &manifest)
        .map_err(|_| TaskObserveError::Unavailable)?;
    let execution = domain_execution(&manifest.observe);
    let root = artifact.root().join("files").join("observe");
    let prepared = task::preflight(&execution, TaskRole::Observe, Some(&root), None, None)
        .map_err(|_| TaskObserveError::Unavailable)?;
    let rechecked = prepared
        .recheck(&execution, Some(&root), None, None)
        .map_err(|_| TaskObserveError::Unavailable)?;
    use crate::domain::task::{TaskActual, TaskInspectionError, TaskObservationSource};
    use crate::inspection::task::{OutputPrefix, TaskObservation};

    let (result, exit_code, output) = match rechecked.launch() {
        TaskRunOutcome::Success { output, .. } => {
            (Ok(TaskObservationResultRecord::Satisfied), Some(0), output)
        }
        TaskRunOutcome::Nonzero { exit_code, output } => {
            let result = match exit_code {
                Some(1) => Ok(TaskObservationResultRecord::Unsatisfied),
                Some(2) => Err(TaskObserveError::Conflict),
                _ => Err(TaskObserveError::CommandError),
            };
            (result, exit_code, output)
        }
        TaskRunOutcome::InvalidCapture { output, .. } => {
            (Err(TaskObserveError::CommandError), Some(0), output)
        }
        TaskRunOutcome::Timeout { output } => (Err(TaskObserveError::Timeout), None, output),
        TaskRunOutcome::Unavailable { output } => {
            (Err(TaskObserveError::Unavailable), None, output)
        }
    };
    let actual = match result {
        Ok(TaskObservationResultRecord::Satisfied) => TaskActual::Satisfied,
        Ok(TaskObservationResultRecord::Unsatisfied) => TaskActual::Unsatisfied,
        Err(error) => TaskActual::InspectionError(match error {
            TaskObserveError::Unavailable | TaskObserveError::Unapproved => {
                TaskInspectionError::Unavailable
            }
            TaskObserveError::Conflict => TaskInspectionError::Conflict,
            TaskObserveError::CommandError => TaskInspectionError::CommandError,
            TaskObserveError::Timeout => TaskInspectionError::Timeout,
        }),
    };
    let prefix = |prefix: crate::executor::task::TaskOutputPrefix| OutputPrefix {
        bytes: prefix.bytes,
        truncated: prefix.truncated,
    };
    report_observation(
        &action.resource_id,
        match source {
            TaskObservationSourceRecord::Desired => TaskObservationSource::Desired,
            TaskObservationSourceRecord::Old => TaskObservationSource::Old,
        },
        TaskObservation {
            actual,
            exit_code,
            stdout: prefix(output.stdout),
            stderr: prefix(output.stderr),
        },
    );
    result
}

pub(crate) fn domain_execution(record: &TaskExecutionRecord) -> TaskExecution {
    let run = match &record.run {
        TaskRunRecord::Process(process) => TaskRun::Process(TaskProcess {
            executable: process.executable.clone(),
            arguments: process.arguments.iter().map(domain_argument).collect(),
        }),
        TaskRunRecord::Shell(shell) => TaskRun::Shell(TaskShell {
            executable: shell.executable.clone(),
            arguments: shell.arguments.clone(),
            command: shell.command.clone(),
        }),
        TaskRunRecord::Script(script) => TaskRun::Script(TaskScript {
            source: domain_pinned(&script.source),
            helpers: script.helpers.iter().map(domain_pinned).collect(),
            interpreter: TaskInterpreter {
                executable: script.interpreter.executable.clone(),
                arguments: script.interpreter.arguments.clone(),
            },
            arguments: script.arguments.iter().map(domain_argument).collect(),
        }),
    };
    TaskExecution {
        run,
        working_directory: record.working_directory.clone(),
        inherit_env: record.inherit_env.clone(),
        stdin: match record.stdin {
            TaskStdinRecord::Closed => TaskStdin::Closed,
            TaskStdinRecord::Inherit => TaskStdin::Inherit,
        },
        timeout_seconds: record.timeout_seconds,
    }
}

fn domain_argument(argument: &TaskArgumentRecord) -> TaskArgument {
    match argument {
        TaskArgumentRecord::Literal(value) => TaskArgument::Literal(value.clone()),
        TaskArgumentRecord::ManagedData(reference) => TaskArgument::ManagedData {
            managed_data: reference.managed_data.clone(),
        },
    }
}

fn domain_pinned(record: &TaskPinnedFileRecord) -> PinnedTaskFile {
    PinnedTaskFile {
        path: record.path.clone(),
        hash: record.hash.clone(),
    }
}

fn domain_capture(
    record: &BTreeMap<String, TaskCaptureRecord>,
) -> BTreeMap<String, TaskCaptureField> {
    record
        .iter()
        .map(|(name, field)| {
            (
                name.clone(),
                TaskCaptureField {
                    source: match field.source {
                        TaskCaptureSourceRecord::StdoutJson => TaskCaptureSource::StdoutJson,
                    },
                    pointer: field.pointer.clone(),
                    value_type: match field.value_type {
                        TaskCaptureTypeRecord::String => TaskCaptureType::String,
                        TaskCaptureTypeRecord::Integer => TaskCaptureType::Integer,
                        TaskCaptureTypeRecord::Boolean => TaskCaptureType::Boolean,
                    },
                    secret: field.secret,
                    max_bytes: field.max_bytes,
                },
            )
        })
        .collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        domain::task::{ResolvedTask, TaskApply, TaskRemoval},
        state::{
            task_artifact::publish_task_artifact,
            task_record::{
                TaskEffectKind, TaskEffectTemplate, TaskKnownEffect, TaskKnownOrigin,
                TaskRemovalModeRecord,
            },
        },
    };
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
        state: PathBuf,
        marker: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "loadout-task-coordinator-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let state = root.join("state");
            fs::create_dir_all(&state).unwrap();
            let marker = root.join("effect");
            Self {
                root,
                state,
                marker,
            }
        }

        fn action(&self, executable: &str, kind: TaskActionKindRecord) -> TaskActionRecord {
            let id = FullyQualifiedResourceId::parse("root/item").unwrap();
            let observe = TaskExecution {
                run: TaskRun::Process(TaskProcess {
                    executable: "/usr/bin/true".into(),
                    arguments: Vec::new(),
                }),
                working_directory: self.root.to_str().unwrap().into(),
                inherit_env: Vec::new(),
                stdin: TaskStdin::Closed,
                timeout_seconds: Some(15),
            };
            let apply = TaskExecution {
                run: TaskRun::Process(TaskProcess {
                    executable: executable.into(),
                    arguments: vec![
                        TaskArgument::Literal("-c".into()),
                        TaskArgument::Literal(format!(
                            "printf applied > {}",
                            self.marker.display()
                        )),
                    ],
                }),
                timeout_seconds: None,
                ..observe.clone()
            };
            let task = ResolvedTask::new(
                id,
                None,
                observe,
                TaskApply {
                    execution: apply,
                    capture: None,
                },
                TaskRemoval::Persistent,
            );
            let artifact = publish_task_artifact(&self.state, &task, &[]).unwrap();
            let verified =
                verify_task_artifact(&self.state, task.resource_id(), &artifact).unwrap();
            let manifest: TaskArtifactManifestRecord =
                serde_json::from_value(verified.manifest().clone()).unwrap();
            let observe_hash =
                digest(&json!({"format":"loadout.task-observe.v1", "observe":manifest.observe}));
            let definition_hash = digest(&json!({
                "format":"loadout.resolved-task.v1", "type":"task", "observe":manifest.observe,
                "apply":manifest.apply, "removal":manifest.removal,
            }));
            let effect = TaskEffectTemplate {
                kind: TaskEffectKind::Task,
                environment_config: self.root.to_str().unwrap().into(),
                observe_hash,
                observe: manifest.observe.clone(),
                effect_key: None,
                artifact: artifact.clone(),
                removal: TaskRemovalModeRecord::Persistent,
            };
            let old_effect = TaskKnownEffect {
                kind: effect.kind,
                environment_config: effect.environment_config.clone(),
                observe_hash: effect.observe_hash.clone(),
                observe: Some(effect.observe.clone()),
                effect_key: None,
                artifact: artifact.clone(),
                removal: TaskRemovalModeRecord::Persistent,
                managed_data: BTreeMap::new(),
                origin: TaskKnownOrigin::Execution,
                resolution_id: None,
            };
            let action = TaskActionRecord {
                kind,
                resource_id: "root/item".into(),
                environment_config: self.root.to_str().unwrap().into(),
                old_definition_hash: (kind == TaskActionKindRecord::Release)
                    .then_some(definition_hash.clone()),
                definition_hash,
                old_effect: (kind == TaskActionKindRecord::Release).then_some(old_effect),
                final_effect: (kind == TaskActionKindRecord::Run).then_some(effect),
                artifact,
                update_artifact: None,
                update_prerequisites: None,
                execution: (kind == TaskActionKindRecord::Run)
                    .then_some(manifest.apply.execution.clone()),
                capture: None,
                precondition: TaskConditionRecord::TaskObservation {
                    source: if kind == TaskActionKindRecord::Run {
                        TaskObservationSourceRecord::Desired
                    } else {
                        TaskObservationSourceRecord::Old
                    },
                    result: if kind == TaskActionKindRecord::Run {
                        TaskObservationResultRecord::Unsatisfied
                    } else {
                        TaskObservationResultRecord::Satisfied
                    },
                },
                postcondition: if kind == TaskActionKindRecord::Run {
                    TaskConditionRecord::TaskObservation {
                        source: TaskObservationSourceRecord::Desired,
                        result: TaskObservationResultRecord::Satisfied,
                    }
                } else {
                    TaskConditionRecord::KnownAbsent
                },
                launch_attempted: false,
                verified_outcome: None,
                status: TaskActionStatusRecord::Pending,
            };
            action.validate(&manifest).unwrap();
            action
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.root).unwrap();
        }
    }

    fn digest(value: &Value) -> String {
        format!(
            "sha256:{:x}",
            Sha256::digest(serde_json_canonicalizer::to_vec(value).unwrap())
        )
    }

    struct Backend {
        marker: PathBuf,
        events: Vec<&'static str>,
        force_observation: Option<TaskObservationResultRecord>,
    }
    impl Backend {
        fn new(marker: PathBuf) -> Self {
            Self {
                marker,
                events: Vec::new(),
                force_observation: None,
            }
        }
    }

    impl TaskActionBackend for Backend {
        type Error = &'static str;
        fn preflight(&mut self, _: &[TaskActionRecord]) -> Result<(), Self::Error> {
            self.events.push("preflight");
            Ok(())
        }
        fn begin(&mut self, _: &[TaskActionRecord]) -> Result<(), Self::Error> {
            self.events.push("begin");
            Ok(())
        }
        fn mark_running(&mut self, _: &TaskActionRecord) -> Result<(), Self::Error> {
            self.events.push("running");
            Ok(())
        }
        fn recheck_inputs(&mut self, _: &TaskActionRecord) -> Result<(), Self::Error> {
            Ok(())
        }
        fn observe(
            &mut self,
            _: &TaskActionRecord,
            _: TaskObservationSourceRecord,
            _: &Path,
        ) -> Result<TaskObservationResultRecord, TaskObserveError> {
            self.events.push("observe");
            Ok(self.force_observation.unwrap_or(if self.marker.exists() {
                TaskObservationResultRecord::Satisfied
            } else {
                TaskObservationResultRecord::Unsatisfied
            }))
        }
        fn mark_launch_attempted(&mut self, _: &TaskActionRecord) -> Result<(), Self::Error> {
            assert!(!self.marker.exists());
            self.events.push("attempted");
            Ok(())
        }
        fn record_verified_outcome(
            &mut self,
            _: &TaskActionRecord,
            outcome: &TaskVerifiedOutcome,
        ) -> Result<(), Self::Error> {
            assert!(self.marker.exists());
            assert_eq!(outcome.exit_code, 0);
            self.events.push("outcome");
            Ok(())
        }
        fn commit_success(&mut self, _: &TaskActionRecord) -> Result<(), Self::Error> {
            self.events.push("commit");
            Ok(())
        }
        fn mark_failed(&mut self, _: &TaskActionRecord) -> Result<(), Self::Error> {
            self.events.push("failed");
            Ok(())
        }
        fn mark_uncertain(&mut self, _: &TaskActionRecord) -> Result<(), Self::Error> {
            self.events.push("uncertain");
            Ok(())
        }
        fn release(&mut self, _: &TaskActionRecord) -> Result<(), Self::Error> {
            self.events.push("release");
            Ok(())
        }
        fn abort_after(&mut self, _: &TaskActionRecord) -> Result<(), Self::Error> {
            Ok(())
        }
        fn finish(&mut self) -> Result<(), Self::Error> {
            self.events.push("finish");
            Ok(())
        }
    }

    #[test]
    fn durable_attempt_and_outcome_precede_execution_commit() {
        let fixture = Fixture::new();
        let action = fixture.action("/bin/sh", TaskActionKindRecord::Run);
        let mut backend = Backend::new(fixture.marker.clone());
        assert_eq!(
            execute_actions(&fixture.state, &[action], &mut backend).unwrap(),
            vec![TaskActionResult::Succeeded]
        );
        assert_eq!(
            backend.events,
            [
                "preflight",
                "begin",
                "running",
                "observe",
                "attempted",
                "observe",
                "outcome",
                "commit",
                "finish"
            ]
        );
        assert!(fixture.marker.exists());
    }

    #[test]
    fn whole_operation_preflight_rejects_before_begin_or_process() {
        let fixture = Fixture::new();
        let good = fixture.action("/bin/sh", TaskActionKindRecord::Run);
        let bad = fixture.action("/no-such-task-executable", TaskActionKindRecord::Run);
        let mut backend = Backend::new(fixture.marker.clone());
        assert!(matches!(
            execute_actions(&fixture.state, &[good, bad], &mut backend),
            Err(TaskCoordinatorError::Runner(_))
        ));
        assert!(backend.events.is_empty());
        assert!(!fixture.marker.exists());
    }

    #[test]
    fn uncertain_recovery_never_launches_again_and_durable_outcome_commits() {
        let fixture = Fixture::new();
        let mut action = fixture.action("/no-such-task-executable", TaskActionKindRecord::Run);
        action.mark_running().unwrap();
        action.mark_launch_attempted().unwrap();
        let mut backend = Backend::new(fixture.marker.clone());
        assert_eq!(
            recover_action(&fixture.state, &action, &mut backend).unwrap(),
            TaskActionResult::Uncertain
        );
        assert_eq!(backend.events, ["uncertain"]);
        assert!(!fixture.marker.exists());
        action.verified_outcome = Some(TaskVerifiedOutcome {
            exit_code: 0,
            post_observation: TaskPostObservation::Satisfied,
            managed_data: BTreeMap::new(),
        });
        let mut backend = Backend::new(fixture.marker.clone());
        assert_eq!(
            recover_action(&fixture.state, &action, &mut backend).unwrap(),
            TaskActionResult::Succeeded
        );
        assert_eq!(backend.events, ["commit"]);
        assert!(!fixture.marker.exists());
    }

    #[test]
    fn persistent_release_commits_without_process_launch() {
        let fixture = Fixture::new();
        let action = fixture.action("/no-such-task-executable", TaskActionKindRecord::Release);
        let mut backend = Backend::new(fixture.marker.clone());
        backend.force_observation = Some(TaskObservationResultRecord::Satisfied);
        assert_eq!(
            execute_actions(&fixture.state, &[action], &mut backend).unwrap(),
            vec![TaskActionResult::Succeeded]
        );
        assert_eq!(
            backend.events,
            [
                "preflight",
                "begin",
                "running",
                "observe",
                "release",
                "finish"
            ]
        );
        assert!(!fixture.marker.exists());
    }

    #[test]
    fn changed_precondition_fails_before_launch() {
        let fixture = Fixture::new();
        let action = fixture.action("/bin/sh", TaskActionKindRecord::Run);
        let mut backend = Backend::new(fixture.marker.clone());
        backend.force_observation = Some(TaskObservationResultRecord::Satisfied);
        assert_eq!(
            execute_actions(&fixture.state, &[action], &mut backend).unwrap(),
            vec![TaskActionResult::FailedBeforeLaunch]
        );
        assert_eq!(
            backend.events,
            [
                "preflight",
                "begin",
                "running",
                "observe",
                "failed",
                "finish"
            ]
        );
        assert!(!fixture.marker.exists());
    }

    #[test]
    fn nonzero_and_failed_postcondition_are_uncertain() {
        let fixture = Fixture::new();
        let action = fixture.action("/usr/bin/false", TaskActionKindRecord::Run);
        let mut backend = Backend::new(fixture.marker.clone());
        assert_eq!(
            execute_actions(&fixture.state, &[action], &mut backend).unwrap(),
            vec![TaskActionResult::Uncertain]
        );
        assert_eq!(
            backend.events,
            [
                "preflight",
                "begin",
                "running",
                "observe",
                "attempted",
                "uncertain"
            ]
        );
        assert!(!fixture.marker.exists());

        let action = fixture.action("/bin/sh", TaskActionKindRecord::Run);
        let mut backend = Backend::new(fixture.marker.clone());
        backend.force_observation = Some(TaskObservationResultRecord::Unsatisfied);
        assert_eq!(
            execute_actions(&fixture.state, &[action], &mut backend).unwrap(),
            vec![TaskActionResult::Uncertain]
        );
        assert_eq!(
            backend.events,
            [
                "preflight",
                "begin",
                "running",
                "observe",
                "attempted",
                "observe",
                "uncertain"
            ]
        );
        assert!(fixture.marker.exists());
    }
}
