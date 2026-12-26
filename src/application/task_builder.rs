//! Converts planned task transitions into closed recorded facts before execution.

use std::path::Path;

use crate::domain::hashes::{task_definition_hash, task_observe_hash};
use crate::domain::plan::PlannedTaskAction;
use crate::domain::task::{TaskActual, TaskRemoval};
use crate::resolver::TaskSourceProof;
use crate::state::task_artifact::{publish_task_artifact, verify_task_artifact};
use crate::state::task_record::{
    TaskActionKindRecord, TaskActionRecord, TaskActionStatusRecord, TaskArtifactManifestRecord,
    TaskConditionRecord, TaskEffectKind, TaskEffectTemplate, TaskKnownMember,
    TaskObservationResultRecord, TaskObservationSourceRecord, TaskRemovalModeRecord,
};

#[derive(Debug)]
pub(crate) enum TaskBuildError {
    Noop,
    MissingOldKnown,
    OldKnownMismatch,
    InvalidPrecondition,
    Artifact(String),
    InvalidRecord(String),
}

impl std::fmt::Display for TaskBuildError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Noop => formatter.write_str("a task no-op has no operation record"),
            Self::MissingOldKnown => formatter.write_str("old task Known is missing"),
            Self::OldKnownMismatch => {
                formatter.write_str("old task Known differs from planned facts")
            }
            Self::InvalidPrecondition => formatter.write_str("task precondition is not proven"),
            Self::Artifact(message) | Self::InvalidRecord(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for TaskBuildError {}

/// The caller holds the state lock and supplies the validated old Known member from that state.
pub(crate) fn build_task_action(
    action: &PlannedTaskAction,
    old_known: Option<&TaskKnownMember>,
    environment_config: &str,
    state_directory: &Path,
    source_proofs: &[TaskSourceProof],
) -> Result<TaskActionRecord, TaskBuildError> {
    build_task_action_with_run_root(
        action,
        old_known,
        environment_config,
        state_directory,
        state_directory,
        source_proofs,
    )
}

pub(crate) fn build_task_action_with_run_root(
    action: &PlannedTaskAction,
    old_known: Option<&TaskKnownMember>,
    environment_config: &str,
    state_directory: &Path,
    run_root: &Path,
    source_proofs: &[TaskSourceProof],
) -> Result<TaskActionRecord, TaskBuildError> {
    let (
        kind,
        resource_id,
        definition_hash,
        old_effect,
        final_effect,
        artifact,
        execution,
        capture,
        precondition,
        postcondition,
    ) = match action {
        PlannedTaskAction::Run {
            desired,
            previous,
            precondition,
        } => {
            if *precondition != TaskActual::Unsatisfied {
                return Err(TaskBuildError::InvalidPrecondition);
            }
            verify_old(previous.as_ref(), old_known)?;
            let artifact = publish_task_artifact(run_root, desired, source_proofs)
                .map_err(|error| TaskBuildError::Artifact(error.to_string()))?;
            let manifest = manifest_for(run_root, desired.resource_id(), &artifact)?;
            let final_effect = TaskEffectTemplate {
                kind: TaskEffectKind::Task,
                environment_config: environment_config.to_owned(),
                observe_hash: task_observe_hash(desired).as_str().to_owned(),
                observe: manifest.observe.clone(),
                effect_key: desired.effect_key().map(str::to_owned),
                artifact: artifact.clone(),
                removal: removal_mode(desired.removal()),
            };
            (
                TaskActionKindRecord::Run,
                desired.resource_id().as_str().to_owned(),
                task_definition_hash(desired).as_str().to_owned(),
                old_known.map(|known| known.effect.clone()),
                Some(final_effect),
                artifact,
                Some(manifest.apply.execution.clone()),
                manifest.apply.capture.clone(),
                observation(
                    TaskObservationSourceRecord::Desired,
                    TaskObservationResultRecord::Unsatisfied,
                ),
                observation(
                    TaskObservationSourceRecord::Desired,
                    TaskObservationResultRecord::Satisfied,
                ),
            )
        }
        PlannedTaskAction::Remove {
            previous,
            precondition,
        } => {
            if *precondition != TaskActual::Satisfied {
                return Err(TaskBuildError::InvalidPrecondition);
            }
            verify_old(Some(previous), old_known)?;
            let old = old_known.ok_or(TaskBuildError::MissingOldKnown)?;
            let artifact = old.effect.artifact.clone();
            let id =
                crate::domain::ids::FullyQualifiedResourceId::parse(previous.resource_id.as_str())
                    .map_err(|_| TaskBuildError::OldKnownMismatch)?;
            let manifest = manifest_for(state_directory, &id, &artifact)?;
            let crate::state::task_record::TaskRemovalRecord::Remove { execution } =
                manifest.removal
            else {
                return Err(TaskBuildError::OldKnownMismatch);
            };
            (
                TaskActionKindRecord::Remove,
                previous.resource_id.as_str().to_owned(),
                old.definition_hash.clone(),
                Some(old.effect.clone()),
                None,
                artifact,
                Some(*execution),
                None,
                observation(
                    TaskObservationSourceRecord::Old,
                    TaskObservationResultRecord::Satisfied,
                ),
                observation(
                    TaskObservationSourceRecord::Old,
                    TaskObservationResultRecord::Unsatisfied,
                ),
            )
        }
        PlannedTaskAction::Release {
            previous,
            precondition,
        } => {
            verify_old(Some(previous), old_known)?;
            let old = old_known.ok_or(TaskBuildError::MissingOldKnown)?;
            if old.effect.removal != TaskRemovalModeRecord::Persistent {
                return Err(TaskBuildError::OldKnownMismatch);
            }
            let result = match precondition {
                TaskActual::Satisfied => TaskObservationResultRecord::Satisfied,
                TaskActual::Unsatisfied => TaskObservationResultRecord::Unsatisfied,
                _ => return Err(TaskBuildError::InvalidPrecondition),
            };
            (
                TaskActionKindRecord::Release,
                previous.resource_id.as_str().to_owned(),
                old.definition_hash.clone(),
                Some(old.effect.clone()),
                None,
                old.effect.artifact.clone(),
                None,
                None,
                observation(TaskObservationSourceRecord::Old, result),
                TaskConditionRecord::KnownAbsent,
            )
        }
        PlannedTaskAction::Noop { .. } => return Err(TaskBuildError::Noop),
    };
    let recorded_environment_config = if kind == TaskActionKindRecord::Run {
        environment_config.to_owned()
    } else {
        old_known
            .ok_or(TaskBuildError::MissingOldKnown)?
            .effect
            .environment_config
            .clone()
    };
    let record = TaskActionRecord {
        kind,
        resource_id,
        environment_config: recorded_environment_config,
        definition_hash,
        old_definition_hash: old_known.map(|known| known.definition_hash.clone()),
        old_effect,
        final_effect,
        artifact: artifact.clone(),
        update_artifact: None,
        update_prerequisites: None,
        execution,
        capture,
        precondition,
        postcondition,
        launch_attempted: false,
        verified_outcome: None,
        status: TaskActionStatusRecord::Pending,
    };
    let id = crate::domain::ids::FullyQualifiedResourceId::parse(&record.resource_id)
        .map_err(|_| TaskBuildError::InvalidRecord("invalid task ID".into()))?;
    let artifact_root = if kind == TaskActionKindRecord::Run {
        run_root
    } else {
        state_directory
    };
    let manifest = manifest_for(artifact_root, &id, &artifact)?;
    record.validate(&manifest).map_err(|error| {
        TaskBuildError::InvalidRecord(format!("invalid built task record: {error:?}"))
    })?;
    Ok(record)
}

fn verify_old(
    planned: Option<&crate::domain::task::KnownTask>,
    actual: Option<&TaskKnownMember>,
) -> Result<(), TaskBuildError> {
    match (planned, actual) {
        (None, None) => Ok(()),
        (Some(planned), Some(actual))
            if planned.definition_hash.as_str() == actual.definition_hash
                && planned.effect_key == actual.effect.effect_key
                && serde_json::to_value(&planned.observe).ok()
                    == serde_json::to_value(&actual.effect.observe).ok()
                && matches!(
                    (&planned.removal, &actual.effect.removal),
                    (TaskRemoval::Persistent, TaskRemovalModeRecord::Persistent)
                        | (TaskRemoval::Remove { .. }, TaskRemovalModeRecord::Remove)
                ) =>
        {
            Ok(())
        }
        (Some(_), None) => Err(TaskBuildError::MissingOldKnown),
        _ => Err(TaskBuildError::OldKnownMismatch),
    }
}

fn manifest_for(
    state_directory: &Path,
    id: &crate::domain::ids::FullyQualifiedResourceId,
    artifact: &crate::state::task_artifact::ArtifactReference,
) -> Result<TaskArtifactManifestRecord, TaskBuildError> {
    let verified = verify_task_artifact(state_directory, id, artifact)
        .map_err(|error| TaskBuildError::Artifact(error.to_string()))?;
    serde_json::from_value(verified.manifest().clone())
        .map_err(|error| TaskBuildError::Artifact(error.to_string()))
}

fn removal_mode(removal: &TaskRemoval) -> TaskRemovalModeRecord {
    match removal {
        TaskRemoval::Persistent => TaskRemovalModeRecord::Persistent,
        TaskRemoval::Remove { .. } => TaskRemovalModeRecord::Remove,
    }
}

fn observation(
    source: TaskObservationSourceRecord,
    result: TaskObservationResultRecord,
) -> TaskConditionRecord {
    TaskConditionRecord::TaskObservation { source, result }
}
