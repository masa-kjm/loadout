use std::cell::RefCell;
use std::io::{self, BufRead, Write};

use super::args::UpdateArgs;
use super::task_observe::{ObservationSummary, ScopeNotice, authorize_requests};
use crate::application::update::{UpdateError, UpdateSession};
use crate::inspection::task::ObservationReporter;
use crate::loader::MachinePaths;

pub(super) fn run(
    command: &UpdateArgs,
    machine: &MachinePaths,
    input: &mut impl BufRead,
    interactive: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    if crate::schema_generation::CURRENT_MANAGED_GENERATION < 10 {
        return render_error(
            err,
            UpdateError::Blocked("update requires managed schema 10".into()),
        );
    }
    if !command.dry_run && !command.yes && !interactive {
        return render_error(
            err,
            UpdateError::Blocked("non-interactive update requires --yes".into()),
        );
    }
    let context = match machine.select(command.config.as_deref()) {
        Ok(context) => context,
        Err(error) => return super::load_error(err, error),
    };
    let session = match UpdateSession::prepare(&context, command.dry_run) {
        Ok(session) => session,
        Err(error) => return render_error(err, error),
    };
    let scope = if command.dry_run {
        ScopeNotice::OnceOnly
    } else {
        ScopeNotice::ForAllRequests
    };
    let runtime = machine.runtime_directory.as_path().join("loadout.yaml");
    let approvals = match authorize_requests(
        &runtime,
        &session.requests(),
        command.allow_observe,
        interactive,
        scope,
        input,
        err,
    ) {
        Ok(approvals) => approvals,
        Err(error) => return render_error(err, UpdateError::Execution(error.to_string())),
    };
    let rows = match with_observations(err, |report| session.preflight(&approvals, report))? {
        Ok(rows) => rows,
        Err(error) => return render_error(err, error),
    };
    if rows.is_empty() {
        writeln!(out, "No declared updates in the selected profile.")?;
        return Ok(0);
    }
    writeln!(out, "Planned task updates:")?;
    for (id, argv) in rows {
        writeln!(out, "  {id} | {argv}")?;
    }
    out.flush()?;
    if command.dry_run {
        return Ok(0);
    }
    if !command.yes {
        write!(err, "Apply this update? [y/N] ")?;
        err.flush()?;
        let mut response = String::new();
        input.read_line(&mut response)?;
        if !matches!(response.trim().to_ascii_lowercase().as_str(), "yes" | "y") {
            return render_error(err, UpdateError::Blocked("confirmation declined".into()));
        }
    }
    let errors = RefCell::new(err);
    let output_result = RefCell::new(Ok(()));
    let write_diagnostic = |render: &mut dyn FnMut(&mut _) -> io::Result<()>| {
        let mut result = output_result.borrow_mut();
        if result.is_ok() {
            *result = render(&mut **errors.borrow_mut());
        }
    };
    let outcome = session.execute(
        &approvals,
        || machine.select(command.config.as_deref()),
        || {
            super::task_observe::read_saved_approvals(&runtime)
                .map(|saved| approvals.recheck_saved(&saved))
        },
        &mut |id, source, observation| {
            let summary = ObservationSummary::new(id, source, &observation);
            write_diagnostic(&mut |err| summary.render_text(err));
        },
        |id, outcome| {
            write_diagnostic(&mut |err| super::apply::render_task_process(err, id, outcome, false));
        },
    );
    output_result.into_inner()?;
    let err = errors.into_inner();
    match outcome {
        Ok(count) => {
            writeln!(out, "Updated {count} task(s).")?;
            Ok(0)
        }
        Err(error) => render_error(err, error),
    }
}

fn with_observations<T>(
    err: &mut impl Write,
    run: impl FnOnce(&mut ObservationReporter<'_>) -> T,
) -> io::Result<T> {
    let mut summaries = Vec::new();
    let result = run(&mut |id, source, observation| {
        summaries.push(ObservationSummary::new(id, source, &observation));
    });
    for summary in summaries {
        summary.render_text(err)?;
    }
    Ok(result)
}

fn render_error(err: &mut impl Write, error: UpdateError) -> io::Result<u8> {
    match error {
        UpdateError::Blocked(message) => {
            writeln!(err, "update blocked: {message}")?;
            Ok(2)
        }
        UpdateError::Execution(message) => {
            writeln!(err, "update failed: {message}")?;
            Ok(1)
        }
    }
}
