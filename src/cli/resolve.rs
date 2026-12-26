//! Manual task resolution presentation and confirmation.

use std::io::{self, BufRead, Write};

use crate::application::task::{
    TaskObserveError, observe_recorded_task_with, recorded_observe_approval,
};
use crate::inspection::task_approval::{ApprovalChoice, ApprovalSet};
use crate::loader::MachinePaths;
use crate::state::task_document::{
    ResolutionChoice, ResolutionInspectionError, ResolutionObservation, TaskDocumentError,
    TaskLockedDocument, TaskStateDocument,
};
use crate::state::task_record::{
    TaskActionKindRecord, TaskActionRecord, TaskActionStatusRecord, TaskObservationResultRecord,
    TaskObservationSourceRecord,
};

use super::args::{ResolutionChoice as CliChoice, ResolveCommand};
use super::render;

pub(super) fn run(
    command: &ResolveCommand,
    machine: &MachinePaths,
    input: &mut impl BufRead,
    interactive: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    let state_directory = &machine.state_directory;
    let document = match TaskStateDocument::read_for_resolution(
        state_directory,
        &command.operation_id,
        &command.action_id,
    ) {
        Ok(document) => document,
        Err(error) => {
            writeln!(
                err,
                "invalid resolution target: {}",
                render::task_state_error(&error)
            )?;
            return Ok(error_exit_code(&error));
        }
    };
    let Some(action) = document
        .operation()
        .filter(|operation| operation.id() == command.operation_id)
        .and_then(|operation| operation.task_action(&command.action_id))
    else {
        writeln!(err, "invalid resolution target: action is absent")?;
        return Ok(2);
    };
    if !matches!(
        action.status,
        TaskActionStatusRecord::Running | TaskActionStatusRecord::Uncertain
    ) {
        writeln!(err, "invalid resolution target: action is not unresolved")?;
        return Ok(2);
    }
    if let Some(choice) = command.choice {
        if action.kind == TaskActionKindRecord::Update && choice != CliChoice::KeepKnown {
            writeln!(
                err,
                "invalid resolution choice: update_task requires keep-known"
            )?;
            return Ok(2);
        }
        if choice == CliChoice::KeepKnown
            && (action.kind != TaskActionKindRecord::Update
                || !action.launch_attempted
                || action.verified_outcome.is_some())
        {
            writeln!(
                err,
                "invalid resolution choice: keep-known requires an attempted update without a verified outcome"
            )?;
            return Ok(2);
        }
    }
    let snapshot = match document.snapshot_bytes() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            writeln!(err, "invalid resolution state: {error}")?;
            return Ok(2);
        }
    };
    let runtime_path = machine.runtime_directory.as_path().join("loadout.yaml");
    let mut approvals = match saved_approvals(&runtime_path) {
        Ok(approvals) => approvals,
        Err(error) => {
            writeln!(err, "invalid runtime approval file: {error}")?;
            return Ok(2);
        }
    };
    let unavailable = document.observation_unavailable_reason(state_directory, &command.action_id);
    let initial_artifact_states =
        match artifact_states(&document, state_directory, &command.action_id) {
            Ok(states) => states,
            Err(error) => {
                writeln!(err, "invalid resolution artifact: {error}")?;
                return Ok(error_exit_code(&error));
            }
        };
    if unavailable.is_none() {
        authorize_once(
            action,
            command.allow_observe,
            interactive,
            input,
            err,
            &mut approvals,
        )?;
    }
    let observation = observe(
        state_directory.as_path(),
        action,
        unavailable,
        &approvals,
        out,
    )?;
    present(
        out,
        &command.operation_id,
        &command.action_id,
        action,
        &observation,
        initial_artifact_states,
        command.choice,
    )?;
    out.flush()?;
    let Some(choice) = command.choice else {
        return Ok(0);
    };
    let choice = match choice {
        CliChoice::Applied => ResolutionChoice::Applied,
        CliChoice::Removed => ResolutionChoice::Removed,
        CliChoice::ForgetKnown => ResolutionChoice::ForgetKnown,
        CliChoice::KeepKnown => ResolutionChoice::KeepKnown,
    };
    let mut locked = match TaskLockedDocument::open_for_resolution(
        state_directory.clone(),
        &command.operation_id,
        &command.action_id,
    ) {
        Ok(locked) => locked,
        Err(error) => {
            writeln!(
                err,
                "resolution state changed or cannot be locked: {}",
                render::task_state_error(&error)
            )?;
            return Ok(error_exit_code(&error));
        }
    };
    let rechecked_snapshot = match locked.document().snapshot_bytes() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            writeln!(err, "resolution state cannot be rechecked: {error}")?;
            return Ok(error_exit_code(&error));
        }
    };
    if rechecked_snapshot != snapshot {
        writeln!(err, "resolution state changed; review the action again")?;
        return Ok(2);
    }
    let rechecked_artifact_states =
        match artifact_states(locked.document(), state_directory, &command.action_id) {
            Ok(states) => states,
            Err(error) => {
                writeln!(err, "resolution artifact cannot be rechecked: {error}")?;
                return Ok(error_exit_code(&error));
            }
        };
    if rechecked_artifact_states != initial_artifact_states {
        writeln!(err, "resolution artifact changed; review the action again")?;
        return Ok(2);
    }
    let Some(rechecked_action) = locked
        .document()
        .operation()
        .filter(|operation| operation.id() == command.operation_id)
        .and_then(|operation| operation.task_action(&command.action_id))
    else {
        writeln!(err, "resolution target changed")?;
        return Ok(2);
    };
    let rechecked_unavailable = locked
        .document()
        .observation_unavailable_reason(state_directory, &command.action_id);
    let rechecked_observation = observe(
        state_directory.as_path(),
        rechecked_action,
        rechecked_unavailable,
        &approvals,
        out,
    )?;
    if observation != rechecked_observation {
        writeln!(
            err,
            "resolution observation changed; review the action again"
        )?;
        return Ok(2);
    }
    let audit_preview = match locked.document().preview_resolution(
        &command.operation_id,
        &command.action_id,
        choice,
        rechecked_observation,
    ) {
        Ok(preview) => preview,
        Err(error) => {
            writeln!(err, "invalid resolution choice or state: {error}")?;
            return Ok(2);
        }
    };
    writeln!(out, "planned state delta: {}", audit_preview["known_delta"])?;
    writeln!(
        out,
        "planned topology delta: {}",
        audit_preview["topology_delta"]
    )?;
    out.flush()?;
    if !command.yes {
        if !interactive {
            writeln!(
                err,
                "confirmation unavailable: non-interactive resolve requires --yes"
            )?;
            return Ok(2);
        }
        write!(err, "Apply this manual resolution? [y/N] ")?;
        err.flush()?;
        let mut response = String::new();
        input.read_line(&mut response)?;
        if !matches!(response.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            writeln!(err, "resolution cancelled: confirmation not granted")?;
            return Ok(2);
        }
    }
    let approvals = if choice == ResolutionChoice::KeepKnown {
        let runtime_path = machine.runtime_directory.as_path().join("loadout.yaml");
        match super::task_observe::read_saved_approvals(&runtime_path) {
            Ok(saved) => approvals.recheck_saved(&saved),
            Err(error) => {
                writeln!(err, "cannot recheck observation approval: {error}")?;
                return Ok(1);
            }
        }
    } else {
        approvals
    };
    let final_unavailable = locked
        .document()
        .observation_unavailable_reason(state_directory, &command.action_id);
    let final_observation = observe(
        state_directory.as_path(),
        rechecked_action,
        final_unavailable,
        &approvals,
        out,
    )?;
    if final_observation != rechecked_observation {
        writeln!(
            err,
            "resolution observation changed; review the action again"
        )?;
        return Ok(2);
    }
    match locked.resolve(
        &command.operation_id,
        &command.action_id,
        choice,
        final_observation,
        &snapshot,
        rechecked_artifact_states,
    ) {
        Ok(()) => {
            writeln!(
                out,
                "resolved {} in {}",
                command.action_id, command.operation_id
            )?;
            Ok(0)
        }
        Err(error) => {
            writeln!(err, "resolution failed: {error}")?;
            Ok(error_exit_code(&error))
        }
    }
}

fn artifact_states(
    document: &TaskStateDocument,
    state_directory: &crate::domain::paths::ResolvedPath,
    action_id: &str,
) -> Result<(&'static str, &'static str), TaskDocumentError> {
    Ok((
        document.artifact_state_for_resolution(state_directory, action_id, true)?,
        document.artifact_state_for_resolution(state_directory, action_id, false)?,
    ))
}

fn error_exit_code(error: &TaskDocumentError) -> u8 {
    if matches!(error, TaskDocumentError::Repository(_)) {
        1
    } else {
        2
    }
}

fn saved_approvals(path: &std::path::Path) -> io::Result<ApprovalSet> {
    Ok(ApprovalSet::new(
        &super::task_observe::read_saved_approvals(path)?,
    ))
}

fn authorize_once(
    action: &TaskActionRecord,
    allow_observe: bool,
    interactive: bool,
    input: &mut impl BufRead,
    prompt: &mut impl Write,
    approvals: &mut ApprovalSet,
) -> io::Result<()> {
    let source = observation_source(action);
    let Ok(approval) = recorded_observe_approval(action, source) else {
        return Ok(());
    };
    if approvals.is_allowed(&approval) {
        return Ok(());
    }
    if !allow_observe && !interactive {
        return Ok(());
    }
    let execution = match source {
        TaskObservationSourceRecord::Old => action
            .old_effect
            .as_ref()
            .and_then(|effect| effect.observe.as_ref()),
        TaskObservationSourceRecord::Desired => {
            action.final_effect.as_ref().map(|effect| &effect.observe)
        }
    };
    writeln!(prompt, "Task observation requesting one-time permission:")?;
    writeln!(
        prompt,
        "  {} | {} | {} | {}",
        approval.resource_id(),
        approval.environment_config(),
        approval.observe_hash(),
        execution
            .map(serde_json::to_string)
            .transpose()
            .map_err(io::Error::other)?
            .unwrap_or_else(|| "unavailable".into())
    )?;
    writeln!(
        prompt,
        "The author must make observe side-effect-free and accurate; Loadout cannot isolate external effects or detect secrets."
    )?;
    super::task_observe::describe_observation_scope(prompt)?;
    if allow_observe {
        approvals.grant(&[approval], ApprovalChoice::Once);
        return Ok(());
    }
    write!(prompt, "Allow this observation once? [y/N] ")?;
    prompt.flush()?;
    let mut response = String::new();
    input.read_line(&mut response)?;
    if matches!(response.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        approvals.grant(&[approval], ApprovalChoice::Once);
    }
    Ok(())
}

fn observation_source(action: &TaskActionRecord) -> TaskObservationSourceRecord {
    match action.kind {
        TaskActionKindRecord::Run => TaskObservationSourceRecord::Desired,
        TaskActionKindRecord::Remove
        | TaskActionKindRecord::Release
        | TaskActionKindRecord::Update => TaskObservationSourceRecord::Old,
    }
}

fn observe(
    state_directory: &std::path::Path,
    action: &TaskActionRecord,
    unavailable: Option<crate::state::task_document::ResolutionUnavailableReason>,
    approvals: &ApprovalSet,
    out: &mut impl Write,
) -> io::Result<ResolutionObservation> {
    if let Some(reason) = unavailable {
        return Ok(ResolutionObservation::Unavailable { reason });
    }
    let observed = super::task_observe::with_observation_output(out, false, |report| {
        observe_recorded_task_with(
            state_directory,
            action,
            observation_source(action),
            approvals,
            report,
        )
    })?;
    Ok(match observed {
        Ok(TaskObservationResultRecord::Satisfied) => ResolutionObservation::Satisfied,
        Ok(TaskObservationResultRecord::Unsatisfied) => ResolutionObservation::Unsatisfied,
        Err(TaskObserveError::Unapproved) => ResolutionObservation::Unobserved,
        Err(error) => ResolutionObservation::InspectionError {
            reason: match error {
                TaskObserveError::CommandError => ResolutionInspectionError::CommandError,
                TaskObserveError::Timeout => ResolutionInspectionError::Timeout,
                TaskObserveError::Conflict => ResolutionInspectionError::Conflict,
                TaskObserveError::Unavailable | TaskObserveError::Unapproved => {
                    ResolutionInspectionError::Unavailable
                }
            },
        },
    })
}

fn present(
    out: &mut impl Write,
    operation_id: &str,
    action_id: &str,
    action: &TaskActionRecord,
    observation: &ResolutionObservation,
    artifact_states: (&str, &str),
    choice: Option<CliChoice>,
) -> io::Result<()> {
    writeln!(out, "manual resolution: {operation_id}/{action_id}")?;
    writeln!(out, "  resource: {}", action.resource_id)?;
    if action.kind == TaskActionKindRecord::Update {
        writeln!(out, "  action: update_task, status: {:?}", action.status)?;
    } else {
        writeln!(
            out,
            "  action: {:?}, status: {:?}",
            action.kind, action.status
        )?;
    }
    writeln!(out, "  precondition: {:?}", action.precondition)?;
    writeln!(out, "  postcondition: {:?}", action.postcondition)?;
    if let Some(old) = &action.old_effect {
        writeln!(
            out,
            "  old Known: definition {}, observe {}, removal {:?}, managed fields {:?}",
            action
                .old_definition_hash
                .as_deref()
                .unwrap_or("unavailable"),
            old.observe_hash,
            old.removal,
            old.managed_data.keys().collect::<Vec<_>>()
        )?;
        writeln!(
            out,
            "  old artifact: {} ({})",
            old.artifact.path, artifact_states.0
        )?;
    } else {
        writeln!(out, "  old Known: absent")?;
    }
    if let Some(update) = &action.update_artifact {
        writeln!(
            out,
            "  update artifact: {} ({})",
            update.path, artifact_states.1
        )?;
    } else if let Some(final_effect) = &action.final_effect {
        writeln!(
            out,
            "  final artifact: {} ({})",
            final_effect.artifact.path, artifact_states.1
        )?;
    } else {
        writeln!(out, "  final artifact: not-recorded")?;
    }
    writeln!(out, "  observation: {observation:?}")?;
    if action.kind == TaskActionKindRecord::Update
        && action.launch_attempted
        && action.verified_outcome.is_none()
    {
        writeln!(
            out,
            "  keep-known preserves the recorded Known and applied dependencies. Confirm that the existing management and removal contracts still hold."
        )?;
    }
    if let Some(choice) = choice {
        if choice == CliChoice::KeepKnown {
            writeln!(out, "  choice: keep-known")?;
        } else {
            writeln!(out, "  choice: {choice:?}")?;
        }
        writeln!(
            out,
            "The choice records your judgment. Loadout cannot verify or roll back external task effects."
        )?;
    }
    Ok(())
}
