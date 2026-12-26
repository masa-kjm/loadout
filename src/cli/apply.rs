//! Confirmation and presentation only; all lifecycle decisions belong to application.
use super::render;
use crate::application::{
    apply::{self, ApplyError, ApplyFailure, ApplyFailureCause, ApplyReport, ApplyStage},
    queries::DeclarationRequest,
};
use crate::state::repository::{CommitFailureEffect, OperationOutcome};
use std::io::{self, BufRead, Write};

pub(super) struct ApplyOptions {
    pub(super) yes: bool,
    pub(super) dry_run: bool,
    pub(super) interactive: bool,
    pub(super) verbose: bool,
}

pub(super) fn run(
    request: &DeclarationRequest,
    options: ApplyOptions,
    input: &mut impl BufRead,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    if options.dry_run {
        return super::render_result(
            apply::dry_run(request).map(|report| render::plan(out, err, &report, options.verbose)),
            err,
        );
    }
    let mut confirmation_error = None;
    let result = apply::apply_request_with_desired(request, |plan, desired| {
        let confirmation = (|| -> io::Result<bool> {
            render::plan_with_resources(
                out,
                err,
                None,
                plan,
                desired.orchestration().resources(),
                options.verbose,
            )?;
            out.flush()?;
            if options.yes {
                return Ok(true);
            }
            if !options.interactive {
                writeln!(
                    err,
                    "confirmation unavailable: non-interactive apply requires --yes"
                )?;
                return Ok(false);
            }
            write!(err, "Apply this plan? [y/N] ")?;
            err.flush()?;
            let mut response = String::new();
            input.read_line(&mut response)?;
            Ok(matches!(
                response.trim().to_ascii_lowercase().as_str(),
                "y" | "yes"
            ))
        })();
        match confirmation {
            Ok(accepted) => accepted,
            Err(error) => {
                confirmation_error = Some(error);
                false
            }
        }
    });
    if let Some(error) = confirmation_error {
        return Err(error);
    }
    match result {
        Ok(ApplyReport::Applied {
            committed,
            recovery,
            ..
        }) => {
            render_recovery(out, recovery.as_ref())?;
            writeln!(
                out,
                "apply completed: {} committed actions",
                committed.len()
            )?;
            Ok(0)
        }
        Ok(ApplyReport::Blocked {
            plan,
            resources,
            recovery,
        }) => {
            render_recovery(out, recovery.as_ref())?;
            render::plan_with_resources(out, err, None, &plan, &resources, options.verbose)
        }
        Ok(ApplyReport::Declined { recovery, .. }) => {
            render_recovery(out, recovery.as_ref())?;
            writeln!(err, "apply cancelled: confirmation not granted")?;
            Ok(2)
        }
        Err(failure) => {
            render_recovery(err, failure.recovery.as_ref())?;
            failure_output(err, &failure, options.verbose)?;
            Ok(failure_exit_code(&failure))
        }
    }
}

pub(super) fn run_schema_eight_file(
    request: &DeclarationRequest,
    options: ApplyOptions,
    input: &mut impl BufRead,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    use apply::CandidateFileApplyError;

    let output = std::cell::RefCell::new(out);
    let reporting = std::cell::RefCell::new(Ok(()));
    let report = |message: &str| {
        let mut result = reporting.borrow_mut();
        if result.is_ok() {
            *result = writeln!(&mut **output.borrow_mut(), "{message}");
        }
    };
    let mut confirmation_error = None;
    let mut confirmed = false;
    let outcome = apply::apply_directory_copy_candidate(
        request,
        |plan, resources| {
            if reporting.borrow().is_err() {
                return false;
            }
            let result = (|| {
                let out = &mut **output.borrow_mut();
                render::plan_with_resources(out, err, None, plan, resources, options.verbose)?;
                confirmed = confirm_apply(options.yes, options.interactive, input, out, err)?;
                Ok(confirmed)
            })();
            result.unwrap_or_else(|error| {
                confirmation_error = Some(error);
                false
            })
        },
        &mut |recovery| {
            let mut result = reporting.borrow_mut();
            if result.is_ok() {
                *result = render_mixed_recovery(&mut **output.borrow_mut(), recovery);
            }
        },
        &mut |issue| {
            report(&format!(
                "temporary cleanup blocked at {} by {} ({:?})",
                issue.file.path.as_path().display(),
                issue.other.display(),
                issue.kind
            ))
        },
        &mut |issue| report(issue),
    );
    reporting.into_inner()?;
    if let Some(error) = confirmation_error {
        return Err(error);
    }
    let out = output.into_inner();
    match outcome {
        Ok(result) => match result.outcome {
            Some(outcome) => render_mixed_outcome(request, outcome, out, err),
            None => render::plan_with_resources(
                out,
                err,
                None,
                &result.plan,
                &result.resources,
                options.verbose,
            ),
        },
        Err(CandidateFileApplyError::Input(error)) => {
            writeln!(
                err,
                "apply failed during Resolution: {}",
                render::query_error(&error)
            )?;
            Ok(super::query_exit_code(&error))
        }
        Err(CandidateFileApplyError::Preparation(error)) => {
            use crate::application::task_backend::TaskApplyPreparationError;
            match &error {
                TaskApplyPreparationError::Query(error) => {
                    let stage =
                        if matches!(error, crate::application::queries::QueryError::TaskState(_)) {
                            "LockAndState"
                        } else {
                            "Resolution"
                        };
                    writeln!(
                        err,
                        "apply failed during {stage}: {}",
                        render::query_error(error)
                    )?;
                    return Ok(super::query_exit_code(error));
                }
                TaskApplyPreparationError::Lock(_) => {
                    writeln!(err, "apply failed during LockAndState")?
                }
                TaskApplyPreparationError::Unresolved(_)
                | TaskApplyPreparationError::Recovery(_) => {
                    writeln!(err, "apply failed during Recovery")?;
                }
                _ => {}
            }
            render_task_preparation_error(err, error)
        }
        Err(CandidateFileApplyError::Execution(failure)) => {
            use crate::application::task_backend::MixedApplyError;
            match failure.error {
                MixedApplyError::Preflight(error) => {
                    writeln!(err, "apply failed during Preflight: {error}")?;
                    writeln!(err, "plan: executable; actions at failure:")?;
                    let mut diagnostics = Vec::new();
                    render::planned(
                        err,
                        &mut diagnostics,
                        &failure.plan,
                        &failure.resources,
                        options.verbose,
                        false,
                    )?;
                    err.write_all(&diagnostics)?;
                    writeln!(err, "committed actions: 0")?;
                    writeln!(err, "operation: absent")?;
                    Ok(2)
                }
                MixedApplyError::OperationCreation(error) => {
                    writeln!(
                        err,
                        "apply failed during OperationCreation: {}",
                        render::task_state_error(&error)
                    )?;
                    writeln!(err, "committed actions: 0")?;
                    Ok(1)
                }
                MixedApplyError::State(error) if confirmed => {
                    writeln!(
                        err,
                        "apply failed after confirmation: {}",
                        render::task_state_error(&error)
                    )?;
                    Ok(1)
                }
                error => render_mixed_error(err, error),
            }
        }
    }
}

fn confirm_apply(
    yes: bool,
    interactive: bool,
    input: &mut impl BufRead,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<bool> {
    out.flush()?;
    if yes {
        return Ok(true);
    }
    if !interactive {
        writeln!(
            err,
            "confirmation unavailable: non-interactive apply requires --yes"
        )?;
        return Ok(false);
    }
    write!(err, "Apply this plan? [y/N] ")?;
    err.flush()?;
    let mut response = String::new();
    input.read_line(&mut response)?;
    Ok(matches!(
        response.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn render_recovery(
    out: &mut impl Write,
    recovery: Option<&apply::RecoveryReport>,
) -> io::Result<()> {
    let Some(recovery) = recovery else {
        return Ok(());
    };
    writeln!(out, "prior operation recovery: {}", recovery.operation_id)?;
    for effect in &recovery.effects {
        writeln!(
            out,
            "  {} {}: {:?} -> {:?}{}",
            effect.action_id.as_str(),
            effect.resource_id,
            effect.from,
            effect.to,
            if effect.temporary_cleaned {
                "; recorded temporary cleaned"
            } else {
                ""
            }
        )?;
        if let Some(issue) = &effect.cleanup_issue {
            writeln!(
                out,
                "    temporary cleanup blocked at {} by {} ({:?})",
                issue.file.path.as_path().display(),
                issue.other.display(),
                issue.kind
            )?;
        }
    }
    Ok(())
}

fn failure_exit_code(failure: &ApplyFailure) -> u8 {
    if !failure.committed.is_empty() || failure.commit_failure.is_some() {
        return 1;
    }
    match (&failure.stage, &failure.cause) {
        (_, ApplyFailureCause::Input(error)) => super::query_exit_code(error),
        (ApplyStage::LockAndState, ApplyFailureCause::Lifecycle(ApplyError::State(error))) => {
            super::state_exit_code(error)
        }
        (ApplyStage::Recovery, ApplyFailureCause::Lifecycle(ApplyError::RecoveryRequired)) => 2,
        (ApplyStage::Preflight, _) => 2,
        _ => 1,
    }
}

fn failure_output(err: &mut impl Write, failure: &ApplyFailure, verbose: bool) -> io::Result<()> {
    let cause = match &failure.cause {
        ApplyFailureCause::Input(error) => render::query_error(error),
        ApplyFailureCause::Lifecycle(ApplyError::State(error)) => render::state_error(error),
        ApplyFailureCause::Lifecycle(error) => error.to_string(),
    };
    writeln!(err, "apply failed during {:?}: {cause}", failure.stage)?;
    if let Some(action) = &failure.affected_action {
        writeln!(
            err,
            "affected action: {} {}{}",
            render::action_name(action.kind),
            action.resource_id,
            action
                .action_id
                .as_ref()
                .map(|id| format!(" ({})", id.as_str()))
                .unwrap_or_default()
        )?;
    }
    if let Some(report) = &failure.plan {
        writeln!(
            err,
            "plan: {}; actions at failure:",
            if report.plan.is_executable() {
                "executable"
            } else {
                "blocked"
            }
        )?;
        // Use a separate buffer so diagnostics and actions can share stderr in order.
        let mut diagnostics = Vec::new();
        render::planned(
            err,
            &mut diagnostics,
            &report.plan,
            &report.resources,
            verbose,
            false,
        )?;
        err.write_all(&diagnostics)?;
    }
    writeln!(err, "committed actions: {}", failure.committed.len())?;
    for resource in &failure.committed {
        writeln!(err, "  {resource}")?;
    }
    let operation = match &failure.operation {
        None => {
            writeln!(err, "operation: unavailable (lock or state load failed)")?;
            None
        }
        Some(OperationOutcome::Absent) => {
            writeln!(err, "operation: absent")?;
            None
        }
        Some(OperationOutcome::Retained(op)) => {
            writeln!(err, "operation retained: {}", op.id().as_str())?;
            Some(op)
        }
        Some(OperationOutcome::Closed(op)) => {
            writeln!(err, "operation closed: {}", op.id().as_str())?;
            Some(op)
        }
    };
    if let Some(operation) = operation {
        for (id, action) in operation.actions() {
            writeln!(
                err,
                "  {}: {} {}: {}: recorded status {:?}",
                id.as_str(),
                render::action_name(action.kind()),
                action.resource_id(),
                action.target_path(),
                action.status()
            )?;
        }
    }
    match failure.commit_failure {
        Some(CommitFailureEffect::PreviousStateRetained) => {
            writeln!(err, "commit failed: previous state retained")?
        }
        Some(CommitFailureEffect::ReplacedDurabilityUnconfirmed) => writeln!(
            err,
            "commit failed: state replaced; durability unconfirmed (recorded status is not confirmed durable)"
        )?,
        None => {}
    }
    Ok(())
}

pub(super) struct TaskOptions {
    pub(super) yes: bool,
    pub(super) allow_observe: bool,
    pub(super) interactive: bool,
    pub(super) show_task_output: bool,
    pub(super) verbose: bool,
}

pub(super) fn run_tasks(
    request: &DeclarationRequest,
    machine: &crate::loader::MachinePaths,
    options: TaskOptions,
    input: &mut impl BufRead,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    use crate::application::task_backend;
    use task_backend::MixedApplyError;

    if super::MIXED_STATE {
        return run_schema_eight_tasks(request, machine, options, input, out, err);
    }

    let mut recovery_output = Ok(());
    let preparation = task_backend::begin_task_apply(request, &mut |report| {
        if recovery_output.is_ok() {
            recovery_output = render_mixed_recovery(out, report).and_then(|()| out.flush());
        }
    });
    recovery_output?;
    let (locked, prepared) = match preparation {
        Ok(prepared) => prepared,
        Err(error) => return render_task_preparation_error(err, error),
    };
    let approvals = match super::task_observe::authorize_requests(
        &machine.runtime_directory.as_path().join("loadout.yaml"),
        &prepared.required,
        options.allow_observe,
        options.interactive,
        super::task_observe::ScopeNotice::PromptOnly,
        input,
        err,
    ) {
        Ok(approvals) => approvals,
        Err(error) => {
            writeln!(err, "task observation approval failed: {error}")?;
            return Ok(1);
        }
    };
    if options.show_task_output {
        super::task_observe::warn_raw_output(out)?;
    }
    let output = std::cell::RefCell::new(out);
    let mut recovery_output = Ok(());
    let mut observation_output_error = None;
    let preparation = task_backend::recover_and_plan_task_apply(
        request,
        locked,
        prepared,
        &approvals,
        |id| {
            recovery_output =
                writeln!(&mut **output.borrow_mut(), "prior operation recovery: {id}");
        },
        &mut |resource, source, observation| {
            if observation_output_error.is_none() {
                observation_output_error = super::task_observe::render_output(
                    &mut **output.borrow_mut(),
                    resource,
                    source,
                    &observation,
                    options.show_task_output,
                )
                .err();
            }
        },
    );
    let (locked, resolved, plan) = match preparation {
        Ok(planned) => planned,
        Err(error) => return render_task_preparation_error(err, error),
    };
    recovery_output?;
    if let Some(error) = observation_output_error {
        return Err(error);
    }
    let out = output.into_inner();
    let resources = resolved.desired().orchestration().resources();
    if !plan.is_executable() {
        return render::plan_with_resources(out, err, None, &plan, resources, options.verbose);
    }
    let mut confirmation_error = None;
    let mut process_output_error = None;
    let observation_output_error = std::cell::RefCell::new(None);
    let output = std::cell::RefCell::new(out);
    let outcome = task_backend::execute_locked_mixed_plan(
        &request.context,
        locked,
        &resolved,
        &plan,
        approvals,
        || {
            if observation_output_error.borrow().is_some() {
                return false;
            }
            let result = (|| -> io::Result<bool> {
                let out = &mut **output.borrow_mut();
                render::plan_with_resources(out, err, None, &plan, resources, options.verbose)?;
                writeln!(
                    out,
                    "Task authors are responsible for external effects. Loadout cannot isolate them or detect secrets."
                )?;
                out.flush()?;
                if options.yes {
                    return Ok(true);
                }
                if !options.interactive {
                    writeln!(
                        err,
                        "confirmation unavailable: non-interactive apply requires --yes"
                    )?;
                    return Ok(false);
                }
                write!(err, "Apply this plan? [y/N] ")?;
                err.flush()?;
                let mut response = String::new();
                input.read_line(&mut response)?;
                Ok(matches!(
                    response.trim().to_ascii_lowercase().as_str(),
                    "y" | "yes"
                ))
            })();
            match result {
                Ok(accepted) => accepted,
                Err(error) => {
                    confirmation_error = Some(error);
                    false
                }
            }
        },
        &mut |resource, source, observation| {
            let mut error = observation_output_error.borrow_mut();
            if error.is_none() {
                *error = super::task_observe::render_output(
                    &mut **output.borrow_mut(),
                    resource,
                    source,
                    &observation,
                    options.show_task_output,
                )
                .err();
            }
        },
        |resource, outcome| {
            if let Err(error) = render_task_process(
                &mut **output.borrow_mut(),
                resource,
                outcome,
                options.show_task_output,
            ) {
                process_output_error = Some(error);
            }
        },
    );
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            writeln!(err, "apply failed: {error:?}")?;
            return Ok(match error {
                MixedApplyError::Blocked
                | MixedApplyError::Preflight(_)
                | MixedApplyError::Build(_) => 2,
                _ => 1,
            });
        }
    };
    let out = output.into_inner();
    if let Some(error) = confirmation_error
        .or(observation_output_error.into_inner())
        .or(process_output_error)
    {
        return Err(error);
    }
    render_mixed_outcome(request, outcome, out, err)
}

fn run_schema_eight_tasks(
    request: &DeclarationRequest,
    machine: &crate::loader::MachinePaths,
    options: TaskOptions,
    input: &mut impl BufRead,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    use crate::application::task_backend;
    use crate::inspection::task::ObservationReporter;
    use std::cell::RefCell;

    let mut recovery_output = Ok(());
    let preparation = task_backend::begin_candidate_task_apply(request, &mut |report| {
        if recovery_output.is_ok() {
            recovery_output = render_mixed_recovery(out, report).and_then(|()| out.flush());
        }
    });
    recovery_output?;
    let prepared = match preparation {
        Ok(prepared) => prepared,
        Err(error) => return render_task_preparation_error(err, error),
    };
    let approvals = match super::task_observe::authorize_requests(
        &machine.runtime_directory.as_path().join("loadout.yaml"),
        &prepared.required,
        options.allow_observe,
        options.interactive,
        super::task_observe::ScopeNotice::PromptOnly,
        input,
        err,
    ) {
        Ok(approvals) => approvals,
        Err(error) => {
            writeln!(err, "task observation approval failed: {error}")?;
            return Ok(1);
        }
    };
    if options.show_task_output {
        super::task_observe::warn_raw_output(out)?;
    }
    let output = RefCell::new(out);
    let io_result = RefCell::new(Ok(()));
    let report = |write: &mut dyn FnMut(&mut _) -> io::Result<()>| {
        let mut result = io_result.borrow_mut();
        if result.is_ok() {
            *result = write(&mut **output.borrow_mut());
        }
    };
    let observe: &mut ObservationReporter<'_> = &mut |resource, source, observation| {
        report(&mut |out| {
            super::task_observe::render_output(
                out,
                resource,
                source,
                &observation,
                options.show_task_output,
            )
        })
    };
    let mut tree_issue = |issue: &str| report(&mut |out| writeln!(out, "{issue}"));
    let locked = task_backend::recover_candidate_mixed_operation(
        request,
        prepared,
        &approvals,
        &mut |recovery| report(&mut |out| render_mixed_recovery(out, recovery)),
        observe,
        &mut |issue| {
            report(&mut |out| {
                writeln!(
                    out,
                    "temporary cleanup blocked at {} by {} ({:?})",
                    issue.file.path.as_path().display(),
                    issue.other.display(),
                    issue.kind
                )
            });
        },
        &mut tree_issue,
    );
    let locked = match locked {
        Ok(locked) => locked,
        Err(error) => return render_task_preparation_error(err, error),
    };
    let (candidate, planned) =
        match task_backend::plan_candidate_mixed_apply(request, &locked, &approvals, observe) {
            Ok(planned) => planned,
            Err(error) => return render_task_preparation_error(err, error),
        };
    let resources = candidate.existing.desired().orchestration().resources();
    let plan = planned.plan.clone();
    if !plan.is_executable() {
        io_result.into_inner()?;
        return render::plan_with_resources(
            output.into_inner(),
            err,
            None,
            &plan,
            resources,
            options.verbose,
        );
    }
    let outcome = task_backend::execute_candidate_mixed_plan(
        &request.context,
        locked,
        &candidate,
        planned,
        approvals,
        || {
            let mut accepted = false;
            report(&mut |out| {
                render::plan_with_resources(out, err, None, &plan, resources, options.verbose)?;
                writeln!(
                    out,
                    "Task authors are responsible for external effects. Loadout cannot isolate them or detect secrets."
                )?;
                accepted = confirm_apply(options.yes, options.interactive, input, out, err)?;
                Ok(())
            });
            accepted
        },
        observe,
        |resource, outcome| {
            report(&mut |out| {
                render_task_process(out, resource, outcome, options.show_task_output)
            });
        },
        &mut tree_issue,
    );
    io_result.into_inner()?;
    let out = output.into_inner();
    match outcome {
        Ok(outcome) => render_mixed_outcome(request, outcome, out, err),
        Err(error) => render_mixed_error(err, error),
    }
}

fn render_mixed_recovery(
    out: &mut impl Write,
    report: &crate::application::task_backend::MixedRecoveryReport,
) -> io::Result<()> {
    writeln!(out, "prior operation recovery: {}", report.operation_id)?;
    for effect in &report.effects {
        writeln!(
            out,
            "  {} {}: {:?} -> {:?}{}",
            effect.action_id,
            effect.resource_id,
            effect.from,
            effect.to,
            if effect.temporary_cleaned {
                "; recorded temporary cleaned"
            } else {
                ""
            }
        )?;
    }
    Ok(())
}

fn render_mixed_error(
    err: &mut impl Write,
    error: crate::application::task_backend::MixedApplyError,
) -> io::Result<u8> {
    use crate::application::task_backend::MixedApplyError;
    writeln!(err, "apply failed: {error:?}")?;
    Ok(
        if matches!(
            error,
            MixedApplyError::Blocked | MixedApplyError::Preflight(_) | MixedApplyError::Build(_)
        ) {
            2
        } else {
            1
        },
    )
}

fn render_mixed_outcome(
    request: &DeclarationRequest,
    outcome: crate::application::task_backend::MixedApplyOutcome,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    use crate::application::task_backend::MixedApplyOutcome;
    match outcome {
        MixedApplyOutcome::Applied(committed) => {
            writeln!(
                out,
                "apply completed: {} committed actions",
                committed.len()
            )?;
            Ok(0)
        }
        MixedApplyOutcome::Declined => {
            writeln!(err, "apply cancelled: confirmation not granted")?;
            Ok(2)
        }
        outcome @ (MixedApplyOutcome::Failed(_) | MixedApplyOutcome::Uncertain(_)) => {
            let (status, committed) = match outcome {
                MixedApplyOutcome::Failed(committed) => ("failed", committed),
                MixedApplyOutcome::Uncertain(committed) => ("uncertain", committed),
                _ => unreachable!("matched a failed or uncertain outcome"),
            };
            writeln!(
                err,
                "apply {status} after committing: {}",
                committed.join(", ")
            )?;
            writeln!(err, "failure stage: Execution")?;
            writeln!(err, "committed actions: {}", committed.len())?;
            if let Ok(state) = crate::state::task_document::TaskStateDocument::load(
                request.context.state_directory(),
            ) && let Some(operation) = state.operation()
            {
                writeln!(err, "operation retained: {}", operation.id())?;
                if let Ok(actions) = operation.action_summaries() {
                    for action in actions {
                        writeln!(
                            err,
                            "  {} {}: recorded status {:?}",
                            action.id, action.resource_id, action.status
                        )?;
                    }
                }
                if status == "uncertain" {
                    writeln!(err, "recovery or manual resolution required")?;
                }
            }
            Ok(1)
        }
    }
}

pub(super) fn render_task_process(
    out: &mut impl Write,
    resource: &str,
    outcome: &crate::executor::task::TaskRunOutcome,
    show_output: bool,
) -> io::Result<()> {
    use crate::executor::task::TaskRunOutcome;
    let (status, exit, output) = match outcome {
        TaskRunOutcome::Success { output, .. } => ("success", Some(0), output),
        TaskRunOutcome::Nonzero { exit_code, output } => ("nonzero", *exit_code, output),
        TaskRunOutcome::Timeout { output } => ("timeout", None, output),
        TaskRunOutcome::Unavailable { output } => ("unavailable", None, output),
        TaskRunOutcome::InvalidCapture { output, .. } => ("invalid capture", Some(0), output),
    };
    writeln!(
        out,
        "task execution {resource}: {status}, exit: {exit:?}, stdout truncated: {}, stderr truncated: {}",
        output.stdout.truncated, output.stderr.truncated
    )?;
    if show_output {
        writeln!(
            out,
            "stdout: {}",
            String::from_utf8_lossy(&output.stdout.bytes)
        )?;
        writeln!(
            out,
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr.bytes)
        )?;
    }
    Ok(())
}

fn render_task_preparation_error(
    err: &mut impl Write,
    error: crate::application::task_backend::TaskApplyPreparationError,
) -> io::Result<u8> {
    use crate::application::task_backend::TaskApplyPreparationError;
    match error {
        TaskApplyPreparationError::Unapproved => {
            writeln!(
                err,
                "apply blocked: required task observations are unapproved"
            )?;
            Ok(2)
        }
        TaskApplyPreparationError::Unresolved(id) => {
            writeln!(err, "apply blocked: unresolved operation {id}")?;
            Ok(2)
        }
        TaskApplyPreparationError::Query(error) => super::render_result(Err(error), err),
        TaskApplyPreparationError::Lock(error) => {
            writeln!(
                err,
                "apply could not acquire state lock: {}",
                render::task_state_error(&error)
            )?;
            Ok(super::task_state_exit_code(&error))
        }
        TaskApplyPreparationError::Recovery(
            crate::application::task_backend::TaskRecoveryError::OwnershipBlocked(message),
        ) => {
            writeln!(err, "apply blocked during recovery: {message}")?;
            Ok(2)
        }
        TaskApplyPreparationError::Recovery(error) => {
            writeln!(err, "prior operation recovery failed: {error:?}")?;
            Ok(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::apply::ApplyAction,
        domain::{
            file_link::LinkTarget,
            hashes::DesiredHash,
            ids::FullyQualifiedResourceId,
            paths::ResolvedPath,
            plan::{ActionKind, TargetCondition},
        },
        state::{
            operation::{ActionId, ActionStatus, OperationId, OperationRecord, RecordedAction},
            repository::{CommitError, CommitStage, StateRepositoryError},
        },
    };

    #[test]
    fn commit_failure_reports_recorded_success_separately_from_confirmed_commits() {
        let target =
            ResolvedPath::new(std::env::temp_dir().join("loadout-render-only-target")).unwrap();
        let resource = FullyQualifiedResourceId::parse("base/item").unwrap();
        let action_id = ActionId::parse("a2").unwrap();
        let record = RecordedAction::from_persisted(
            ActionKind::CreateLink,
            resource.clone(),
            target.clone(),
            TargetCondition::Missing {
                target_path: target.clone(),
            },
            TargetCondition::ExpectedLink {
                target_path: target.clone(),
                link_target: LinkTarget::new(
                    ResolvedPath::new(std::env::temp_dir().join("loadout-render-only-source"))
                        .unwrap(),
                ),
            },
            ActionStatus::Succeeded,
        )
        .unwrap();
        let operation = OperationRecord::from_actions(
            OperationId::parse("operation-render-only").unwrap(),
            DesiredHash::parse(format!("sha256:{}", "a".repeat(64))).unwrap(),
            [(action_id.clone(), record)],
        )
        .unwrap();
        for (stage, effect, needle) in [
            (
                CommitStage::ReplaceState,
                CommitFailureEffect::PreviousStateRetained,
                "previous state retained",
            ),
            (
                CommitStage::FlushDirectory,
                CommitFailureEffect::ReplacedDurabilityUnconfirmed,
                "durability unconfirmed",
            ),
        ] {
            for closed in [false, true] {
                let failure = ApplyFailure {
                    stage: if closed {
                        ApplyStage::Closure
                    } else {
                        ApplyStage::Execution
                    },
                    cause: ApplyFailureCause::Lifecycle(ApplyError::State(
                        StateRepositoryError::Commit(CommitError::Injected { stage }),
                    )),
                    affected_action: Some(ApplyAction {
                        action_id: Some(action_id.clone()),
                        resource_id: resource.clone(),
                        kind: ActionKind::CreateLink,
                    }),
                    operation: Some(if closed {
                        OperationOutcome::Closed(operation.clone())
                    } else {
                        OperationOutcome::Retained(operation.clone())
                    }),
                    commit_failure: Some(effect),
                    committed: vec![FullyQualifiedResourceId::parse("base/earlier").unwrap()],
                    plan: None,
                    recovery: None,
                };
                assert_eq!(failure_exit_code(&failure), 1);
                let mut output = Vec::new();
                failure_output(&mut output, &failure, false).unwrap();
                let text = String::from_utf8(output).unwrap();
                for expected in [
                    needle,
                    "recorded status Succeeded",
                    "committed actions: 1",
                    "base/earlier",
                    "base/item",
                    "a2",
                    &target.to_string(),
                    if closed {
                        "operation closed"
                    } else {
                        "operation retained"
                    },
                ] {
                    assert!(text.contains(expected), "{text}");
                }
            }
        }
    }
}
