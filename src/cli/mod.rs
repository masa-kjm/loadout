//! Terminal adapter. Selection, resolution, observation and planning stay in core layers.

mod adoption;
mod apply;
mod args;
mod render;
mod resolve;
#[allow(dead_code)]
mod task_observe;
mod update;
use crate::application::queries::{
    self, DeclarationRequest, QueryError, StatusDesired, ValidationRequest, ValidationSelection,
    directory_copy as tree_queries,
};
use crate::authoring::{config_set, config_use, init};
use crate::domain::ids::{FullyQualifiedResourceId, ProfileId};
use crate::loader::{LoadError, MachinePaths, StatePaths};
use crate::migration::{MigrationFacade, MigrationRequest};
use crate::state::repository::StateRepository;
use args::Command;
use clap::error::ErrorKind;
use std::{
    io::{self, BufRead, IsTerminal, Write},
    process::ExitCode,
};

const MIXED_STATE: bool = crate::schema_generation::CURRENT_MANAGED_GENERATION >= 8;

pub(crate) fn run() -> ExitCode {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    match run_with(std::env::args_os().skip(1), &mut stdout, &mut stderr) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            let _ = writeln!(stderr, "CLI I/O error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run_with(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    let command = match args::parse(args) {
        Ok(command) => command,
        Err(error) => {
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                write!(out, "{error}")?;
                return Ok(0);
            }
            writeln!(err, "input error: {error}")?;
            return Ok(error.exit_code() as u8);
        }
    };
    if matches!(&command, Command::Adopt(_))
        && !(io::stdin().is_terminal() && io::stderr().is_terminal())
    {
        return adoption::nonterminal(err);
    }
    if let Command::Init { dry_run } = command {
        let current_directory = match std::env::current_dir() {
            Ok(path) => path,
            Err(error) => {
                writeln!(err, "error: cannot determine current directory: {error}")?;
                return Ok(1);
            }
        };
        return match init::initialize(&current_directory, dry_run) {
            Ok(report) => {
                if report.dry_run() {
                    writeln!(out, "would create {}", report.root().display())?;
                } else {
                    writeln!(out, "initialized {}", report.root().display())?;
                }
                Ok(0)
            }
            Err(error) => {
                writeln!(err, "error: {error}")?;
                Ok(error.exit_code())
            }
        };
    }
    if let Command::Diff {
        allow_observe,
        output,
    } = command
    {
        let paths = match StatePaths::from_environment() {
            Ok(paths) => paths,
            Err(error) => return load_error(err, error),
        };
        if MIXED_STATE {
            match tree_queries::prepare_diff(&paths.state_directory) {
                Ok(required) if required.is_empty() => {
                    return render_result(
                        tree_queries::diff(
                            &paths.home,
                            &paths.state_directory,
                            &crate::inspection::task_approval::ApprovalSet::new(&[]),
                            &mut |_, _, _| {},
                        )
                        .map(|report| {
                            render::candidate_inspection(out, &report, true, output, &[])
                        }),
                        err,
                    );
                }
                Ok(_) => {}
                Err(error) => return render_result(Err(error), err),
            }
        }
        if MIXED_STATE || queries::task_state_present(&paths.state_directory) {
            let machine = match MachinePaths::from_environment() {
                Ok(machine) => machine,
                Err(error) => return load_error(err, error),
            };
            return run_task_diff(
                &machine,
                allow_observe,
                output,
                &mut io::stdin().lock(),
                io::stdin().is_terminal() && io::stderr().is_terminal(),
                out,
                err,
            );
        }
        return render_result(
            queries::diff(&paths.home, &StateRepository::new(paths.state_directory))
                .map(|report| render::diff(out, &report, output)),
            err,
        );
    }
    let machine = match MachinePaths::from_environment() {
        Ok(machine) => machine,
        Err(error) => return load_error(err, error),
    };
    run_command(command, &machine, out, err)
}

fn run_command(
    command: Command,
    machine: &MachinePaths,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    let result = match command {
        Command::Init { .. } => unreachable!("init returns before machine path selection"),
        Command::Update(command) => {
            return update::run(
                &command,
                machine,
                &mut io::stdin().lock(),
                io::stdin().is_terminal() && io::stderr().is_terminal(),
                out,
                err,
            );
        }
        Command::Adopt(command) => {
            return adoption::run(
                &command,
                machine,
                &mut io::stdin().lock(),
                io::stdin().is_terminal() && io::stderr().is_terminal(),
                out,
                err,
            );
        }
        Command::Migrate(command) => return run_migration(command, machine, out, err),
        Command::Diff { output, .. } => queries::diff(
            &machine.home,
            &StateRepository::new(machine.state_directory.clone()),
        )
        .map(|report| render::diff(out, &report, output)),
        Command::Validate { config, root } => {
            let context = match machine.select(config.as_deref()) {
                Ok(context) => context,
                Err(error) => return load_error(err, error),
            };
            let request = ValidationRequest {
                context,
                selection: ValidationSelection::Root(root),
            };
            let validation = if MIXED_STATE {
                tree_queries::validate(&request)
            } else {
                queries::validate_with_tasks(&request)
            };
            validation.map(|report| render::validation(out, err, &report))
        }
        Command::Apply {
            config,
            root,
            yes,
            dry_run,
            allow_observe,
            show_task_output,
            verbose,
        } => {
            let context = match machine.select(config.as_deref()) {
                Ok(context) => context,
                Err(error) => return load_error(err, error),
            };
            let request = DeclarationRequest { context, root };
            let uses_tasks = queries::task_command_required(&request);
            if uses_tasks || (MIXED_STATE && dry_run) {
                let mut input = io::stdin().lock();
                let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
                return if dry_run {
                    run_task_plan(
                        &request,
                        machine,
                        allow_observe,
                        TaskPlanOutput::DryRun {
                            show_task_output,
                            verbose,
                        },
                        &mut input,
                        interactive,
                        out,
                        err,
                    )
                } else {
                    apply::run_tasks(
                        &request,
                        machine,
                        apply::TaskOptions {
                            yes,
                            allow_observe,
                            interactive,
                            show_task_output,
                            verbose,
                        },
                        &mut input,
                        out,
                        err,
                    )
                };
            }
            let run = if MIXED_STATE {
                apply::run_schema_eight_file
            } else {
                apply::run
            };
            return run(
                &request,
                apply::ApplyOptions {
                    yes,
                    dry_run,
                    interactive: io::stdin().is_terminal() && io::stderr().is_terminal(),
                    verbose,
                },
                &mut io::stdin().lock(),
                out,
                err,
            );
        }
        Command::Plan {
            config,
            root,
            allow_observe,
            verbose,
            format,
        } => {
            let context = match machine.select(config.as_deref()) {
                Ok(context) => context,
                Err(error) => return load_error(err, error),
            };
            let request = DeclarationRequest { context, root };
            if MIXED_STATE || queries::task_command_required(&request) {
                return run_task_plan(
                    &request,
                    machine,
                    allow_observe,
                    TaskPlanOutput::Plan { format, verbose },
                    &mut io::stdin().lock(),
                    io::stdin().is_terminal() && io::stderr().is_terminal(),
                    out,
                    err,
                );
            }
            queries::plan_request(&request).map(|report| match format {
                args::OutputFormat::Text => render::plan(out, err, &report, verbose),
                args::OutputFormat::Json => render::plan_json(out, &report, &[]),
            })
        }
        Command::Status {
            config,
            root,
            allow_observe,
            output,
        } => {
            let context = match machine.select(config.as_deref()) {
                Ok(context) => context,
                Err(error) => return load_error(err, error),
            };
            let request = DeclarationRequest { context, root };
            let repository = StateRepository::new(machine.state_directory.clone());
            let uses_tasks = if MIXED_STATE {
                true
            } else {
                match queries::status_task_command_required(&request, &repository) {
                    Ok(uses_tasks) => uses_tasks,
                    Err(error) => return render_result(Err(error), err),
                }
            };
            if uses_tasks {
                return run_task_status(
                    &request,
                    machine,
                    allow_observe,
                    output,
                    &mut io::stdin().lock(),
                    io::stdin().is_terminal() && io::stderr().is_terminal(),
                    out,
                    err,
                );
            }
            queries::status(&request, &repository).map(|report| {
                let code = status_exit_code(&report);
                render::status(out, &report, output).map(|()| code)
            })
        }
        Command::Resolve(command) => {
            return resolve::run(
                &command,
                machine,
                &mut io::stdin().lock(),
                io::stdin().is_terminal() && io::stderr().is_terminal(),
                out,
                err,
            );
        }
        Command::Profile(command) => return run_profile(command, machine, out, err),
        Command::Resource(command) => return run_resource(command, machine, out, err),
        Command::Config(command) => return run_config(command, machine, out, err),
    };
    render_result(result, err)
}

enum TaskPlanOutput {
    Plan {
        format: args::OutputFormat,
        verbose: bool,
    },
    DryRun {
        show_task_output: bool,
        verbose: bool,
    },
}

/// Presents the task plan and obtains any required observation permission.
#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
fn run_task_plan(
    request: &DeclarationRequest,
    machine: &MachinePaths,
    allow_observe: bool,
    output: TaskPlanOutput,
    input: &mut impl BufRead,
    interactive: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    let (format, verbose, show_task_output) = match output {
        TaskPlanOutput::Plan { format, verbose } => (format, verbose, false),
        TaskPlanOutput::DryRun {
            show_task_output,
            verbose,
        } => (args::OutputFormat::Text, verbose, show_task_output),
    };
    let prepare: fn(&DeclarationRequest) -> _ = if MIXED_STATE {
        tree_queries::prepare_plan
    } else {
        queries::prepare_task_plan_request
    };
    let plan: fn(
        &DeclarationRequest,
        &crate::inspection::task_approval::ApprovalSet,
        &mut crate::inspection::task::ObservationReporter<'_>,
    ) -> _ = if MIXED_STATE {
        tree_queries::plan
    } else {
        queries::plan_task_request
    };
    let required = match prepare(request) {
        Ok(required) => required,
        Err(error) => {
            writeln!(err, "error: {}", render::query_error(&error))?;
            return Ok(query_exit_code(&error));
        }
    };
    let runtime = machine.runtime_directory.as_path().join("loadout.yaml");
    let approvals = match task_observe::authorize_requests(
        &runtime,
        &required,
        allow_observe,
        interactive,
        if show_task_output {
            task_observe::ScopeNotice::PromptOnly
        } else {
            task_observe::ScopeNotice::ForAllRequests
        },
        input,
        err,
    ) {
        Ok(approvals) => approvals,
        Err(error) => {
            writeln!(err, "task observation approval failed: {error}")?;
            return Ok(1);
        }
    };
    if show_task_output {
        if !required.is_empty() {
            task_observe::warn_raw_output(out)?;
        }
        let report = task_observe::with_observation_output(out, true, |observe| {
            plan(request, &approvals, observe)
        })?;
        return render_result(
            report.map(|report| render::plan(out, err, &report, verbose)),
            err,
        );
    }

    let mut observations = Vec::new();
    let report = plan(request, &approvals, &mut |id, source, observed| {
        observations.push(task_observe::ObservationSummary::new(id, source, &observed));
    });
    let diagnostics = observations.iter().filter(|item| item.has_diagnostic());
    let report = match report {
        Ok(report) => report,
        Err(error) => {
            for observation in diagnostics {
                observation.render_text(err)?;
            }
            return render_result(Err(error), err);
        }
    };
    match format {
        args::OutputFormat::Text => {
            for observation in diagnostics {
                observation.render_text(out)?;
            }
            render::plan(out, err, &report, verbose)
        }
        args::OutputFormat::Json => render::plan_json(out, &report, &observations),
    }
}

/// Presents task and file status with any permitted observations.
#[allow(clippy::too_many_arguments)]
fn run_task_status(
    request: &DeclarationRequest,
    machine: &MachinePaths,
    allow_observe: bool,
    output: args::InspectionOutput,
    input: &mut impl BufRead,
    interactive: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    let required = match if MIXED_STATE {
        tree_queries::prepare_status(request)
    } else {
        queries::prepare_task_status_request(request)
    } {
        Ok(required) => required,
        Err(error) => {
            writeln!(err, "error: {}", render::query_error(&error))?;
            return Ok(query_exit_code(&error));
        }
    };
    let runtime = machine.runtime_directory.as_path().join("loadout.yaml");
    let approvals = match task_observe::authorize_requests(
        &runtime,
        &required,
        allow_observe,
        interactive,
        task_observe::ScopeNotice::ForAllRequests,
        input,
        err,
    ) {
        Ok(approvals) => approvals,
        Err(error) => {
            writeln!(err, "task observation approval failed: {error}")?;
            return Ok(1);
        }
    };
    let mut observations = Vec::new();
    let mut observe = |id: &str, source, observed| {
        observations.push(task_observe::ObservationSummary::new(id, source, &observed));
    };
    let report = if MIXED_STATE {
        tree_queries::status(request, &approvals, &mut observe)
            .map(|report| render::candidate_inspection(out, &report, false, output, &observations))
    } else {
        queries::task_status(request, &approvals, &mut observe)
            .map(|report| render::task_inspection(out, &report, false, output, &observations))
    };
    render_result(report, err)
}

/// Read-only task diff adapter; never reads the portable environment configuration.
fn run_task_diff(
    machine: &MachinePaths,
    allow_observe: bool,
    output: args::InspectionOutput,
    input: &mut impl BufRead,
    interactive: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    let required = match if MIXED_STATE {
        tree_queries::prepare_diff(&machine.state_directory)
    } else {
        queries::prepare_task_diff_request(&machine.state_directory)
    } {
        Ok(required) => required,
        Err(error) => {
            writeln!(err, "error: {}", render::query_error(&error))?;
            return Ok(query_exit_code(&error));
        }
    };
    let runtime = machine.runtime_directory.as_path().join("loadout.yaml");
    let approvals = match task_observe::authorize_requests(
        &runtime,
        &required,
        allow_observe,
        interactive,
        task_observe::ScopeNotice::ForAllRequests,
        input,
        err,
    ) {
        Ok(approvals) => approvals,
        Err(error) => {
            writeln!(err, "task observation approval failed: {error}")?;
            return Ok(1);
        }
    };
    let mut observations = Vec::new();
    let mut observe = |id: &str, source, observed| {
        observations.push(task_observe::ObservationSummary::new(id, source, &observed));
    };
    let report = if MIXED_STATE {
        tree_queries::diff(
            &machine.home,
            &machine.state_directory,
            &approvals,
            &mut observe,
        )
        .map(|report| render::candidate_inspection(out, &report, true, output, &observations))
    } else {
        queries::task_diff(
            &machine.home,
            &machine.state_directory,
            &approvals,
            &mut observe,
        )
        .map(|report| render::task_inspection(out, &report, true, output, &observations))
    };
    render_result(report, err)
}

fn run_migration(
    command: args::MigrationCommand,
    machine: &MachinePaths,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    run_migration_with_confirmation(
        command,
        machine,
        &mut io::stdin().lock(),
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        out,
        err,
    )
}

fn run_migration_with_confirmation(
    command: args::MigrationCommand,
    machine: &MachinePaths,
    input: &mut impl BufRead,
    interactive: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    let context = match machine.select(Some(&command.config)) {
        Ok(context) => context,
        Err(error) => return load_error(err, error),
    };
    let request = MigrationRequest::new(context, command.target_schema);
    let presentation = match MigrationFacade::present(&request) {
        Ok(presentation) => presentation,
        Err(error) => {
            writeln!(err, "migration failed: {error}")?;
            return Ok(1);
        }
    };
    let documents = presentation
        .documents
        .iter()
        .map(|document| render::MigrationRenderDocument {
            path: document.path.clone(),
            source_generation: document.source_generation,
            target_generation: document.target_generation,
            route: document.route.clone(),
            will_publish: document.will_publish,
        })
        .collect::<Vec<_>>();
    render::migration_presentation(
        out,
        &presentation.configuration_path,
        &documents,
        presentation.normal_commands_available,
        presentation.ownership_invariant,
        &presentation.broadened_ordering,
    )?;
    out.flush()?;
    if !command.yes {
        if !interactive {
            writeln!(
                err,
                "confirmation unavailable: non-interactive migration requires --yes"
            )?;
            return Ok(2);
        }
        write!(err, "Migrate the listed documents? [y/N] ")?;
        err.flush()?;
        let mut response = String::new();
        input.read_line(&mut response)?;
        if !matches!(response.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            writeln!(err, "migration cancelled: confirmation not granted")?;
            return Ok(2);
        }
    }
    match MigrationFacade::execute(request, &presentation) {
        Ok(outcome) => {
            render::migration_outcome(
                out,
                outcome.target_generation,
                outcome.published_documents,
                outcome.normal_commands_available,
            )?;
            Ok(0)
        }
        Err(error) => {
            writeln!(err, "migration failed: {error}")?;
            Ok(1)
        }
    }
}

fn run_profile(
    command: args::ProfileCommand,
    machine: &MachinePaths,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    match command {
        args::ProfileCommand::List { config, format } => {
            let context = match machine.select(config.as_deref()) {
                Ok(context) => context,
                Err(error) => return load_error(err, error),
            };
            render_result(
                (if MIXED_STATE {
                    tree_queries::profiles(&context)
                } else {
                    queries::profiles(&context)
                })
                .map(|report| render::profile_list(out, &report, format).map(|()| 0)),
                err,
            )
        }
        args::ProfileCommand::Show { config, profile_id } => {
            let profile_id = match ProfileId::parse(profile_id) {
                Ok(profile_id) => profile_id,
                Err(error) => return input_error(err, error),
            };
            let context = match machine.select(config.as_deref()) {
                Ok(context) => context,
                Err(error) => return load_error(err, error),
            };
            match if MIXED_STATE {
                tree_queries::profile(&context, &profile_id)
            } else {
                queries::profile(&context, &profile_id)
            } {
                Ok(Some(report)) => render::profile_show(out, &report).map(|()| 0),
                Ok(None) => input_error(err, format!("unknown profile ID: {profile_id}")),
                Err(error) => render_result(Err(error), err),
            }
        }
    }
}

fn run_resource(
    command: args::ResourceCommand,
    machine: &MachinePaths,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    match command {
        args::ResourceCommand::KnownList { format } if MIXED_STATE => render_result(
            tree_queries::known_resources(&machine.state_directory)
                .map(|report| render::candidate_known_resources(out, &report, format).map(|()| 0)),
            err,
        ),
        args::ResourceCommand::KnownList { format } => render_result(
            queries::known_resources(&StateRepository::new(machine.state_directory.clone()))
                .map(|report| render::known_resources(out, &report, format).map(|()| 0)),
            err,
        ),
        args::ResourceCommand::KnownShow { resource_id } => {
            let resource_id = match FullyQualifiedResourceId::parse(&resource_id) {
                Ok(resource_id) => resource_id,
                Err(error) => return input_error(err, error),
            };
            let report = if MIXED_STATE {
                tree_queries::known_resources(&machine.state_directory)
                    .map(|report| (report.existing, report.directory_copies))
            } else {
                queries::known_resources(&StateRepository::new(machine.state_directory.clone()))
                    .map(|report| (report, Vec::new()))
            };
            match report {
                Ok((report, trees)) => {
                    if let Some((id, task)) = report
                        .tasks
                        .iter()
                        .find(|(id, _)| id == resource_id.as_str())
                    {
                        return render::known_task(out, id, task).map(|()| 0);
                    }
                    if let Some(tree) = trees.iter().find(|tree| tree.resource_id == resource_id) {
                        return render::known_directory_copy(out, tree).map(|()| 0);
                    }
                    match report
                        .resources
                        .iter()
                        .find(|resource| resource.resource_id() == &resource_id)
                    {
                        Some(resource) => render::known_resource(out, resource).map(|()| 0),
                        None => input_error(err, format!("unknown resource ID: {resource_id}")),
                    }
                }
                Err(error) => render_result(Err(error), err),
            }
        }
        args::ResourceCommand::DesiredList {
            config,
            root,
            format,
        } => {
            let context = match machine.select(config.as_deref()) {
                Ok(context) => context,
                Err(error) => return load_error(err, error),
            };
            let request = DeclarationRequest { context, root };
            let report = if MIXED_STATE {
                tree_queries::desired_resources(&request).map(|report| {
                    render::candidate_desired_resources(out, &report, format).map(|()| 0)
                })
            } else {
                queries::desired_resources(&request)
                    .map(|report| render::desired_resources(out, &report, format).map(|()| 0))
            };
            render_result(report, err)
        }
        args::ResourceCommand::DesiredShow {
            config,
            root,
            resource_id,
        } => {
            let resource_id = match FullyQualifiedResourceId::parse(&resource_id) {
                Ok(resource_id) => resource_id,
                Err(error) => return input_error(err, error),
            };
            let context = match machine.select(config.as_deref()) {
                Ok(context) => context,
                Err(error) => return load_error(err, error),
            };
            let request = DeclarationRequest { context, root };
            let report = if MIXED_STATE {
                tree_queries::desired_resources(&request)
                    .map(|report| (report.existing, report.directory_copies))
            } else {
                queries::desired_resources(&request).map(|report| (report, Vec::new()))
            };
            match report {
                Ok((report, trees)) => {
                    let facts = report
                        .orchestration
                        .iter()
                        .find(|facts| facts.resource_id() == &resource_id);
                    if let Some(tree) = trees.iter().find(|tree| tree.resource_id == resource_id) {
                        return render::desired_directory_copy(
                            out,
                            &report.root_profile,
                            tree,
                            facts,
                        )
                        .map(|()| 0);
                    }
                    match report
                        .resources
                        .iter()
                        .find(|resource| resource.resource_id() == &resource_id)
                    {
                        Some(resource) => {
                            render::desired_resource(out, &report.root_profile, resource, facts)
                                .map(|()| 0)
                        }
                        None => input_error(err, format!("unknown resource ID: {resource_id}")),
                    }
                }
                Err(error) => render_result(Err(error), err),
            }
        }
    }
}

fn status_exit_code(report: &queries::StatusReport) -> u8 {
    match &report.desired {
        StatusDesired::Unavailable(error) => query_exit_code(error),
        StatusDesired::Available { .. } if report.has_unavailable_observation => 1,
        StatusDesired::Available { .. } => 0,
    }
}

fn input_error(err: &mut impl Write, error: impl std::fmt::Display) -> io::Result<u8> {
    writeln!(err, "input error: {error}")?;
    Ok(2)
}

fn run_config(
    command: args::ConfigCommand,
    machine: &MachinePaths,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    let result = match command {
        args::ConfigCommand::Path { config, system } => {
            if system {
                return render::config_path(
                    out,
                    &machine.runtime_directory.as_ref().join("loadout.yaml"),
                );
            }
            let context = match machine.select(config.as_deref()) {
                Ok(context) => context,
                Err(error) => return load_error(err, error),
            };
            Ok(render::config_path(
                out,
                context.environment_config_path().as_ref(),
            ))
        }
        args::ConfigCommand::List { config, format } => {
            let context = match machine.select(config.as_deref()) {
                Ok(context) => context,
                Err(error) => return load_error(err, error),
            };
            let report = queries::configuration_report(&context);
            if let Err(error @ QueryError::ConfigurationRead { source, .. }) = &report
                && source.kind() == io::ErrorKind::NotFound
            {
                return input_error(err, render::query_error(error));
            }
            report.map(|report| render::config_list(out, &report, format))
        }
        args::ConfigCommand::Get { config, field } => {
            let context = match machine.select(config.as_deref()) {
                Ok(context) => context,
                Err(error) => return load_error(err, error),
            };
            queries::configuration_value(&context, &field)
                .map(|value| render::config_get(out, value, &field))
        }
        args::ConfigCommand::Use { path, yes } => {
            return run_config_use(machine, path, yes, out, err);
        }
        args::ConfigCommand::Set {
            config,
            field,
            value,
            yes,
        } => return run_config_set(machine, config, field, value, yes, out, err),
    };
    render_result(result, err)
}

fn run_config_use(
    machine: &MachinePaths,
    path: std::ffi::OsString,
    yes: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    let context = match machine.select(Some(&path)) {
        Ok(context) => context,
        Err(error) => return load_error(err, error),
    };
    if let Err(error) = queries::configuration(&context) {
        return render_result(Err(error), err);
    }
    let destination = machine.runtime_directory.as_ref().join("loadout.yaml");
    let preparation = match config_use::prepare(destination, context.environment_config_path()) {
        Ok(preparation) => preparation,
        Err(error) => return config_use_error(err, error),
    };
    writeln!(
        out,
        "runtime configuration: {}",
        preparation.destination().display()
    )?;
    match preparation.prior() {
        Some(prior) => writeln!(out, "prior config_path: {prior}")?,
        None => writeln!(out, "prior config_path: <absent>")?,
    }
    writeln!(
        out,
        "resulting config_path: {}",
        preparation.selected_path()
    )?;
    out.flush()?;
    if !yes {
        if !(io::stdin().is_terminal() && io::stderr().is_terminal()) {
            writeln!(
                err,
                "confirmation unavailable: non-interactive config use requires --yes"
            )?;
            return Ok(2);
        }
        write!(err, "Use this portable configuration? [y/N] ")?;
        err.flush()?;
        let mut response = String::new();
        io::stdin().lock().read_line(&mut response)?;
        if !matches!(response.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            writeln!(err, "config use cancelled: confirmation not granted")?;
            return Ok(2);
        }
    }
    match config_use::publish(&preparation) {
        Ok(()) => {
            writeln!(
                out,
                "selected portable configuration: {}",
                preparation.selected_path()
            )?;
            Ok(0)
        }
        Err(error) => config_use_error(err, error),
    }
}

fn config_use_error(err: &mut impl Write, error: config_use::ConfigUseError) -> io::Result<u8> {
    writeln!(err, "error: {error}")?;
    Ok(error.exit_code())
}

fn run_config_set(
    machine: &MachinePaths,
    config: Option<std::ffi::OsString>,
    field: String,
    value: String,
    yes: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    let context = match machine.select(config.as_deref()) {
        Ok(context) => context,
        Err(error) => return load_error(err, error),
    };
    let preparation =
        match config_set::prepare(context.environment_config_path().clone(), &field, &value) {
            Ok(preparation) => preparation,
            Err(error) => return config_set_error(err, error),
        };
    if let Err(error) = queries::configuration_candidate(&context, preparation.candidate()) {
        return render_result(Err(error), err);
    }
    writeln!(
        out,
        "configuration: {}",
        preparation.destination().display()
    )?;
    writeln!(out, "field: {}", preparation.field())?;
    writeln!(out, "prior value: {}", preparation.prior())?;
    writeln!(out, "resulting value: {}", preparation.result())?;
    out.flush()?;
    if !yes {
        if !(io::stdin().is_terminal() && io::stderr().is_terminal()) {
            writeln!(
                err,
                "confirmation unavailable: non-interactive config set requires --yes"
            )?;
            return Ok(2);
        }
        write!(err, "Set this configuration value? [y/N] ")?;
        err.flush()?;
        let mut response = String::new();
        io::stdin().lock().read_line(&mut response)?;
        if !matches!(response.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            writeln!(err, "config set cancelled: confirmation not granted")?;
            return Ok(2);
        }
    }
    match config_set::publish(&preparation) {
        Ok(()) => {
            writeln!(out, "updated {}", preparation.field())?;
            Ok(0)
        }
        Err(error) => config_set_error(err, error),
    }
}

fn config_set_error(err: &mut impl Write, error: config_set::ConfigSetError) -> io::Result<u8> {
    writeln!(err, "error: {error}")?;
    Ok(error.exit_code())
}

fn render_result(
    result: Result<io::Result<u8>, QueryError>,
    err: &mut impl Write,
) -> io::Result<u8> {
    match result {
        Ok(rendered) => rendered,
        Err(error) => {
            let code = query_exit_code(&error);
            writeln!(err, "error: {}", render::query_error(&error))?;
            Ok(code)
        }
    }
}

fn load_error(err: &mut impl Write, error: LoadError) -> io::Result<u8> {
    let code = match &error {
        LoadError::Read { .. } | LoadError::CurrentDirectory(_) => 1,
        _ => 2,
    };
    writeln!(err, "error: {error}")?;
    Ok(code)
}

fn query_exit_code(error: &QueryError) -> u8 {
    match error {
        QueryError::ConfigurationRead { .. } | QueryError::Inspection(_) => 1,
        QueryError::State(error) => state_exit_code(error),
        QueryError::TaskState(error) => task_state_exit_code(error),
        QueryError::Resolution(error) => resolver_exit_code(error),
        QueryError::Configuration(_)
        | QueryError::ConfigField(_)
        | QueryError::TaskRequest(_)
        | QueryError::TaskOperationActive(_) => 2,
        QueryError::DirectoryLinkPlanningNotImplemented { .. } => 2,
    }
}

fn state_exit_code(error: &crate::state::repository::StateRepositoryError) -> u8 {
    use crate::state::repository::{StateDecodeError, StateRepositoryError};
    match error {
        StateRepositoryError::InvalidState {
            source: StateDecodeError::UnsupportedSchemaVersion { .. },
            ..
        } => 2,
        _ => 1,
    }
}

fn task_state_exit_code(error: &crate::state::task_document::TaskDocumentError) -> u8 {
    use crate::state::task_document::TaskDocumentError;
    match error {
        TaskDocumentError::UnsupportedSchema { .. } => 2,
        _ => 1,
    }
}

fn resolver_exit_code(error: &crate::resolver::ResolverError) -> u8 {
    use crate::inspection::directory_copy::TreeObservation;
    use crate::resolver::ResolverError;
    match error {
        ResolverError::ReadProfile { .. } | ResolverError::HomeDirectoryIo { .. } => 1,
        ResolverError::ProfileDiscoveryIo { source, .. }
            if source.kind() != io::ErrorKind::NotFound =>
        {
            1
        }
        ResolverError::DirectoryCopySource { source, .. }
            if matches!(source.as_ref(), TreeObservation::Unavailable { source, .. }
                if source.kind() != io::ErrorKind::NotFound) =>
        {
            1
        }
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use crate::schema_generation::CURRENT_MANAGED_GENERATION;
    use crate::schema_generation::current_profile;

    #[test]
    fn directory_copy_source_io_failure_preserves_inspection_exit_status() {
        use crate::inspection::directory_copy::TreeObservation;
        use crate::resolver::ResolverError;

        let fixture = Fixture::new();
        let path = crate::domain::paths::ResolvedPath::new(fixture.root.join("source")).unwrap();
        for (kind, expected) in [
            (io::ErrorKind::PermissionDenied, 1),
            (io::ErrorKind::NotFound, 2),
        ] {
            let error = QueryError::Resolution(ResolverError::DirectoryCopySource {
                path: path.clone(),
                source: Box::new(TreeObservation::Unavailable {
                    path: path.as_path().join("entry"),
                    source: kind.into(),
                }),
            });
            assert_eq!(query_exit_code(&error), expected);
        }
    }

    #[test]
    fn task_state_schema_gate_has_distinct_exit_status() {
        assert_eq!(
            query_exit_code(&QueryError::TaskState(
                crate::state::task_document::TaskDocumentError::UnsupportedSchema { actual: 6 }
            )),
            2
        );
        assert_eq!(
            query_exit_code(&QueryError::TaskState(
                crate::state::task_document::TaskDocumentError::Invalid("invalid task state")
            )),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn internal_task_plan_requires_observe_permission_without_state_write() {
        let fixture = Fixture::new();
        fs::write(
            fixture.root.join("profiles/base.yaml"),
            format!(
                "schema_version: {CURRENT_MANAGED_GENERATION}\nid: base\nresources:\n  job:\n    type: task\n    properties:\n      observe:\n        run: {{ process: {{ executable: /usr/bin/false, arguments: [] }} }}\n        working_directory: {}\n      apply:\n        run: {{ process: {{ executable: /usr/bin/true, arguments: [] }} }}\n        working_directory: {}\n      persistent: true\n",
                fixture.root.display(),
                fixture.root.display(),
            ),
        )
        .unwrap();
        let machine = fixture.machine();
        let request = DeclarationRequest {
            context: machine
                .select(Some(fixture.root.join("config.yaml").as_os_str()))
                .unwrap(),
            root: None,
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run_task_plan(
                &request,
                &machine,
                false,
                TaskPlanOutput::Plan {
                    format: args::OutputFormat::Text,
                    verbose: false
                },
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut out,
                &mut err,
            )
            .unwrap(),
            2
        );
        assert!(!machine.state_directory.as_path().exists());
        assert!(!machine.runtime_directory.as_path().exists());
        out.clear();
        err.clear();
        assert_eq!(
            run_task_plan(
                &request,
                &machine,
                true,
                TaskPlanOutput::Plan {
                    format: args::OutputFormat::Text,
                    verbose: false
                },
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut out,
                &mut err,
            )
            .unwrap(),
            0
        );
        assert!(String::from_utf8(out).unwrap().contains("run_task"));
        assert!(!machine.state_directory.as_path().exists());
        assert!(!machine.runtime_directory.as_path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn internal_task_validate_is_static_even_with_invalid_state() {
        let fixture = Fixture::new();
        let marker = fixture.root.join("validate-observe-ran");
        fs::write(
            fixture.root.join("profiles/base.yaml"),
            format!(
                "schema_version: {CURRENT_MANAGED_GENERATION}\nid: base\nresources:\n  job:\n    type: task\n    properties:\n      observe:\n        run: {{ process: {{ executable: /bin/sh, arguments: ['-c', \"touch '{}'\"] }} }}\n        working_directory: {}\n      apply:\n        run: {{ process: {{ executable: /usr/bin/true, arguments: [] }} }}\n        working_directory: {}\n      persistent: true\n",
                marker.display(),
                fixture.root.display(),
                fixture.root.display(),
            ),
        )
        .unwrap();
        let machine = fixture.machine();
        fs::create_dir(machine.state_directory.as_path()).unwrap();
        fs::write(
            machine.state_directory.as_path().join("state.json"),
            "invalid",
        )
        .unwrap();
        let request = ValidationRequest {
            context: machine
                .select(Some(fixture.root.join("config.yaml").as_os_str()))
                .unwrap(),
            selection: ValidationSelection::Root(None),
        };
        let report = queries::validate_with_tasks(&request).unwrap();
        assert_eq!(report.profiles.len(), 1);
        assert!(report.profiles[0].1.is_ok());
        assert!(!marker.exists());
        assert_eq!(
            fs::read(machine.state_directory.as_path().join("state.json")).unwrap(),
            b"invalid"
        );
        assert!(!machine.runtime_directory.as_path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn internal_task_status_reports_active_operation_without_recovery() {
        let fixture = Fixture::new();
        let action_id = fixture.uncertain_task();
        let machine = fixture.machine();
        let request = DeclarationRequest {
            context: machine
                .select(Some(fixture.root.join("config.yaml").as_os_str()))
                .unwrap(),
            root: None,
        };
        let before = fs::read(machine.state_directory.as_path().join("state.json")).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run_task_status(
                &request,
                &machine,
                false,
                args::InspectionOutput::default(),
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut out,
                &mut err,
            )
            .unwrap(),
            0
        );
        let output = String::from_utf8(out).unwrap();
        assert!(output.contains("active_operation:"));
        assert!(output.contains(&action_id));
        assert!(output.contains("uncertain"));
        assert!(output.contains("base/item: desired-to-known: desired_only"));
        assert!(output.contains("desired-to-actual"));
        assert_eq!(
            fs::read(machine.state_directory.as_path().join("state.json")).unwrap(),
            before
        );
        assert!(!fixture.root.join("apply-ran").exists());
    }

    #[cfg(unix)]
    #[test]
    fn internal_task_status_reports_file_fact_when_task_observe_is_unapproved() {
        let fixture = Fixture::new();
        let marker = fixture.root.join("status-observe-ran");
        fs::write(
            fixture.root.join("profiles/base.yaml"),
            format!(
                "schema_version: {CURRENT_MANAGED_GENERATION}\nid: base\nresources:\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source:\n        store: files\n        path: source\n      target: ~/absent-parent/target\n  job:\n    type: task\n    properties:\n      observe:\n        run: {{ process: {{ executable: /bin/sh, arguments: ['-c', \"touch '{}'\"] }} }}\n        working_directory: {}\n      apply:\n        run: {{ process: {{ executable: /usr/bin/true, arguments: [] }} }}\n        working_directory: {}\n      persistent: true\n",
                marker.display(),
                fixture.root.display(),
                fixture.root.display(),
            ),
        )
        .unwrap();
        let machine = fixture.machine();
        let request = DeclarationRequest {
            context: machine
                .select(Some(fixture.root.join("config.yaml").as_os_str()))
                .unwrap(),
            root: None,
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run_task_status(
                &request,
                &machine,
                false,
                args::InspectionOutput::default(),
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut out,
                &mut err,
            )
            .unwrap(),
            1
        );
        let output = String::from_utf8(out).unwrap();
        assert!(output.contains("base/item: desired-to-known: desired_only"));
        assert!(output.contains("desired-to-actual"));
        assert!(output.contains("base/job: desired-to-known: desired_only"));
        assert!(output.contains("task desired-to-actual: unavailable: unobserved"));
        assert!(!marker.exists());
        assert!(!machine.state_directory.as_path().exists());
        assert!(!machine.runtime_directory.as_path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn internal_task_status_reports_active_operation_when_desired_is_invalid() {
        let fixture = Fixture::new();
        let action_id = fixture.uncertain_task();
        let machine = fixture.machine();
        fs::write(fixture.root.join("profiles/base.yaml"), "invalid yaml: [").unwrap();
        let request = DeclarationRequest {
            context: machine
                .select(Some(fixture.root.join("config.yaml").as_os_str()))
                .unwrap(),
            root: None,
        };
        let before = fs::read(machine.state_directory.as_path().join("state.json")).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run_task_status(
                &request,
                &machine,
                false,
                args::InspectionOutput::default(),
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut out,
                &mut err,
            )
            .unwrap(),
            2
        );
        let output = String::from_utf8(out).unwrap();
        assert!(output.contains("desired_unavailable"));
        assert!(output.contains("active_operation:"));
        assert!(output.contains(&action_id));
        assert!(!output.contains("desired-to-actual"));
        assert_eq!(
            fs::read(machine.state_directory.as_path().join("state.json")).unwrap(),
            before
        );
        assert!(!machine.runtime_directory.as_path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn internal_task_diff_reads_active_state_without_portable_config() {
        let fixture = Fixture::new();
        let action_id = fixture.uncertain_task();
        let machine = fixture.machine();
        fs::remove_file(fixture.root.join("config.yaml")).unwrap();
        fs::remove_file(fixture.root.join("profiles/base.yaml")).unwrap();
        let before = fs::read(machine.state_directory.as_path().join("state.json")).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run_task_diff(
                &machine,
                false,
                args::InspectionOutput::default(),
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut out,
                &mut err,
            )
            .unwrap(),
            0
        );
        let output = String::from_utf8(out).unwrap();
        assert!(output.contains("active operation:"));
        assert!(output.contains(&action_id));
        assert_eq!(
            fs::read(machine.state_directory.as_path().join("state.json")).unwrap(),
            before
        );
        assert!(!machine.runtime_directory.as_path().exists());
        assert!(!fixture.root.join("apply-ran").exists());
    }

    #[cfg(unix)]
    #[test]
    fn internal_task_diff_reports_known_task_without_portable_config_or_observe_permission() {
        let fixture = Fixture::new();
        let marker = fixture.known_task();
        let machine = fixture.machine();
        fs::remove_file(fixture.root.join("config.yaml")).unwrap();
        fs::remove_file(fixture.root.join("profiles/base.yaml")).unwrap();
        let before = fs::read(machine.state_directory.as_path().join("state.json")).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            run_task_diff(
                &machine,
                false,
                args::InspectionOutput::default(),
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut out,
                &mut err,
            )
            .unwrap(),
            1
        );
        let output = String::from_utf8(out).unwrap();
        assert!(output.contains("base/job:"));
        assert!(output.contains("task known-to-actual"));
        assert!(output.contains("unobserved"));
        assert!(!marker.exists());
        assert_eq!(
            fs::read(machine.state_directory.as_path().join("state.json")).unwrap(),
            before
        );
        assert!(!machine.runtime_directory.as_path().exists());
        let mut allowed_out = Vec::new();
        err.clear();
        assert_eq!(
            run_task_diff(
                &machine,
                true,
                args::InspectionOutput::default(),
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut allowed_out,
                &mut err,
            )
            .unwrap(),
            0
        );
        assert!(
            String::from_utf8(allowed_out)
                .unwrap()
                .contains("Expected observations: 1.")
        );
        assert!(marker.exists());
        assert_eq!(
            fs::read(machine.state_directory.as_path().join("state.json")).unwrap(),
            before
        );
        assert!(!machine.runtime_directory.as_path().exists());
    }
    use crate::{domain::paths::ResolvedPath, test_support};
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Fixture {
        root: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "loadout-cli-boundary-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            for dir in ["home", "profiles", "store"] {
                fs::create_dir(root.join(dir)).unwrap();
            }
            fs::write(root.join("store/source"), "source").unwrap();
            fs::write(root.join("config.yaml"), "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [profiles]\nstores:\n  files:\n    type: local\n    properties:\n      path: store\n").unwrap();
            fs::write(root.join("profiles/base.yaml"), current_profile!("\nid: base\nresources:\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source:\n        store: files\n        path: source\n      target: ~/absent-parent/target\n")).unwrap();
            Self { root }
        }
        fn machine(&self) -> MachinePaths {
            MachinePaths {
                home: ResolvedPath::new(self.root.join("home")).unwrap(),
                runtime_directory: ResolvedPath::new(self.root.join("runtime")).unwrap(),
                state_directory: ResolvedPath::new(self.root.join("state")).unwrap(),
            }
        }

        #[cfg(unix)]
        fn known_task(&self) -> std::path::PathBuf {
            use crate::domain::hashes::{task_definition_hash, task_observe_hash};
            use crate::domain::ids::FullyQualifiedResourceId;
            use crate::domain::task::{
                ResolvedTask, TaskApply, TaskArgument, TaskExecution, TaskProcess, TaskRemoval,
                TaskRun, TaskStdin,
            };
            use crate::state::task_artifact::{publish_task_artifact, verify_task_artifact};
            use crate::state::task_document::TaskLockedDocument;
            use crate::state::task_record::{
                TaskArtifactManifestRecord, TaskEffectKind, TaskKnownEffect, TaskKnownMember,
                TaskKnownOrigin, TaskRemovalModeRecord,
            };
            let marker = self.root.join("known-observe-ran");
            let execution = |executable: &str, arguments: Vec<TaskArgument>| TaskExecution {
                run: TaskRun::Process(TaskProcess {
                    executable: executable.into(),
                    arguments,
                }),
                working_directory: self.root.to_string_lossy().into_owned(),
                inherit_env: vec![],
                stdin: TaskStdin::Closed,
                timeout_seconds: Some(15),
            };
            let id = FullyQualifiedResourceId::parse("base/job").unwrap();
            let task = ResolvedTask::new(
                id.clone(),
                None,
                execution(
                    "/bin/sh",
                    vec![
                        TaskArgument::Literal("-c".into()),
                        TaskArgument::Literal(format!("touch '{}'", marker.display())),
                    ],
                ),
                TaskApply {
                    execution: execution("/usr/bin/true", vec![]),
                    capture: None,
                },
                TaskRemoval::Persistent,
            );
            let machine = self.machine();
            fs::create_dir_all(machine.state_directory.as_path()).unwrap();
            let reference =
                publish_task_artifact(machine.state_directory.as_path(), &task, &[]).unwrap();
            let manifest: TaskArtifactManifestRecord = serde_json::from_value(
                verify_task_artifact(machine.state_directory.as_path(), &id, &reference)
                    .unwrap()
                    .manifest()
                    .clone(),
            )
            .unwrap();
            let known = TaskKnownMember {
                definition_hash: task_definition_hash(&task).as_str().into(),
                effect: TaskKnownEffect {
                    kind: TaskEffectKind::Task,
                    environment_config: self
                        .root
                        .join("config.yaml")
                        .to_string_lossy()
                        .into_owned(),
                    observe_hash: task_observe_hash(&task).as_str().into(),
                    observe: Some(manifest.observe),
                    effect_key: None,
                    artifact: reference,
                    removal: TaskRemovalModeRecord::Persistent,
                    managed_data: std::collections::BTreeMap::new(),
                    origin: TaskKnownOrigin::Execution,
                    resolution_id: None,
                },
            };
            let mut locked = TaskLockedDocument::open(machine.state_directory.clone()).unwrap();
            locked
                .transition(|document| document.set_task_known(id.as_str(), Some(known)))
                .unwrap();
            marker
        }

        #[cfg(unix)]
        fn uncertain_task(&self) -> String {
            self.uncertain_task_with_observe_marker(None)
        }

        #[cfg(unix)]
        fn uncertain_task_with_observe_marker(&self, marker: Option<&std::path::Path>) -> String {
            use crate::application::task_builder::build_task_action;
            use crate::domain::ids::FullyQualifiedResourceId;
            use crate::domain::known::{StaleTopologySnapshot, TopologyAuthority, TopologyDelta};
            use crate::domain::plan::{
                ActionRole, GraphAction, PlannedActionGraph, PlannedTaskAction,
            };
            use crate::domain::task::{
                ResolvedTask, TaskActual, TaskApply, TaskArgument, TaskExecution, TaskProcess,
                TaskRemoval, TaskRun, TaskStdin,
            };
            use crate::state::task_document::{TaskLockedDocument, TaskOperationDocument};

            let id = FullyQualifiedResourceId::parse("base/job").unwrap();
            let observe = TaskExecution {
                run: TaskRun::Process(match marker {
                    Some(marker) => TaskProcess {
                        executable: "/bin/sh".into(),
                        arguments: vec![
                            TaskArgument::Literal("-c".into()),
                            TaskArgument::Literal(format!("test -e '{}'", marker.display())),
                        ],
                    },
                    None => TaskProcess {
                        executable: "/usr/bin/true".into(),
                        arguments: vec![],
                    },
                }),
                working_directory: self.root.to_string_lossy().into_owned(),
                inherit_env: vec![],
                stdin: TaskStdin::Closed,
                timeout_seconds: Some(15),
            };
            let apply = TaskExecution {
                run: TaskRun::Process(TaskProcess {
                    executable: "/bin/sh".into(),
                    arguments: vec![
                        TaskArgument::Literal("-c".into()),
                        TaskArgument::Literal(format!(
                            "touch '{}'",
                            self.root.join("apply-ran").display()
                        )),
                    ],
                }),
                working_directory: self.root.to_string_lossy().into_owned(),
                inherit_env: vec![],
                stdin: TaskStdin::Closed,
                timeout_seconds: None,
            };
            let task = ResolvedTask::new(
                id.clone(),
                None,
                observe,
                TaskApply {
                    execution: apply,
                    capture: None,
                },
                TaskRemoval::Persistent,
            );
            let plan = PlannedTaskAction::Run {
                desired: task,
                previous: None,
                precondition: TaskActual::Unsatisfied,
            };
            let state_dir = self.root.join("state");
            fs::create_dir(&state_dir).unwrap();
            let action = build_task_action(
                &plan,
                None,
                self.root.join("config.yaml").to_str().unwrap(),
                &state_dir,
                &[],
            )
            .unwrap();
            let graph = PlannedActionGraph {
                actions: vec![GraphAction {
                    id: id.as_str().into(),
                    resource_id: id.clone(),
                    role: ActionRole::CurrentCreate,
                    topology_authority: TopologyAuthority::default(),
                    topology_delta: TopologyDelta::default(),
                }],
                direct_edges: vec![],
                barriers: vec![],
                schedule: vec![id.as_str().into()],
                stale_topology_snapshot: StaleTopologySnapshot::default(),
            };
            let mut locked = TaskLockedDocument::open(self.machine().state_directory).unwrap();
            locked
                .transition(|document| {
                    document.set_operation(TaskOperationDocument::new(
                        "operation-1".into(),
                        format!("sha256:{}", "0".repeat(64)),
                        std::collections::BTreeMap::from([(id.as_str().to_owned(), action)]),
                        graph,
                    ))
                })
                .unwrap();
            locked
                .transition(|document| {
                    let action = document
                        .operation_mut()
                        .unwrap()
                        .task_action_mut(id.as_str())
                        .unwrap();
                    action.mark_running().unwrap();
                    action.mark_launch_attempted().unwrap();
                    action.mark_uncertain().unwrap();
                    Ok(())
                })
                .unwrap();
            drop(locked);
            id.as_str().to_owned()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn resolve_preview_invalid_target_does_not_create_lock_state_or_runtime() {
        let fixture = Fixture::new();
        let machine = fixture.machine();
        let _read_only = test_support::forbid_mutation();
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            resolve::run(
                &args::ResolveCommand {
                    operation_id: "missing-operation".into(),
                    action_id: "missing-action".into(),
                    choice: None,
                    allow_observe: false,
                    yes: false,
                },
                &machine,
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut out,
                &mut err,
            )
            .unwrap(),
            2
        );
        assert!(out.is_empty());
        assert!(
            String::from_utf8(err)
                .unwrap()
                .contains("invalid resolution target")
        );
        assert!(!fixture.root.join("state").exists());
        assert!(!fixture.root.join("runtime").exists());
    }

    #[test]
    fn resolve_rejects_invalid_state_before_observation_or_lock() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.root.join("state")).unwrap();
        fs::write(fixture.root.join("state/state.json"), b"invalid-json").unwrap();
        let before = fs::read(fixture.root.join("state/state.json")).unwrap();
        let _read_only = test_support::forbid_mutation();
        let mut errors = Vec::new();
        assert_eq!(
            resolve::run(
                &args::ResolveCommand {
                    operation_id: "op".into(),
                    action_id: "action".into(),
                    choice: Some(args::ResolutionChoice::ForgetKnown),
                    allow_observe: true,
                    yes: true,
                },
                &fixture.machine(),
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut Vec::new(),
                &mut errors,
            )
            .unwrap(),
            2
        );
        assert_eq!(
            fs::read(fixture.root.join("state/state.json")).unwrap(),
            before
        );
        assert!(!fixture.root.join("state/state.lock").exists());
        assert!(!fixture.root.join("runtime").exists());
        assert!(
            String::from_utf8(errors)
                .unwrap()
                .contains("invalid resolution target")
        );
    }

    #[test]
    fn resolve_state_read_failure_returns_one_without_lock() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.root.join("state")).unwrap();
        fs::create_dir(fixture.root.join("state/state.json")).unwrap();
        let mut err = Vec::new();
        assert_eq!(
            resolve::run(
                &args::ResolveCommand {
                    operation_id: "op".into(),
                    action_id: "action".into(),
                    choice: None,
                    allow_observe: false,
                    yes: false,
                },
                &fixture.machine(),
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut Vec::new(),
                &mut err,
            )
            .unwrap(),
            1
        );
        assert!(!fixture.root.join("state/state.lock").exists());
        assert!(!fixture.root.join("runtime").exists());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_preview_reads_uncertain_task_without_lock_or_task_launch() {
        let fixture = Fixture::new();
        let action_id = fixture.uncertain_task();
        let state = fixture.root.join("state/state.json");
        let lock = fixture.root.join("state/state.lock");
        fs::remove_file(&lock).unwrap();
        let before = fs::read(&state).unwrap();
        let mut out = Vec::new();
        assert_eq!(
            resolve::run(
                &args::ResolveCommand {
                    operation_id: "operation-1".into(),
                    action_id,
                    choice: None,
                    allow_observe: false,
                    yes: false,
                },
                &fixture.machine(),
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut out,
                &mut Vec::new(),
            )
            .unwrap(),
            0
        );
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("observation: Unobserved")
        );
        assert_eq!(fs::read(&state).unwrap(), before);
        assert!(!lock.exists());
        assert!(!fixture.root.join("runtime").exists());
        assert!(!fixture.root.join("apply-ran").exists());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_forget_known_closes_operation_without_task_launch_or_approval_save() {
        let fixture = Fixture::new();
        let action_id = fixture.uncertain_task();
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            resolve::run(
                &args::ResolveCommand {
                    operation_id: "operation-1".into(),
                    action_id,
                    choice: Some(args::ResolutionChoice::ForgetKnown),
                    allow_observe: false,
                    yes: true,
                },
                &fixture.machine(),
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut out,
                &mut err,
            )
            .unwrap(),
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("planned state delta")
        );
        let state: serde_json::Value =
            serde_json::from_slice(&fs::read(fixture.root.join("state/state.json")).unwrap())
                .unwrap();
        assert!(state["active_operation"].is_null());
        assert_eq!(state["manual_resolutions"].as_array().unwrap().len(), 1);
        assert_eq!(state["manual_resolutions"][0]["choice"], "forget-known");
        assert!(!fixture.root.join("apply-ran").exists());
        assert!(!fixture.root.join("runtime").exists());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_rejects_choice_incompatible_with_record_without_state_change() {
        let fixture = Fixture::new();
        let action_id = fixture.uncertain_task();
        let state = fixture.root.join("state/state.json");
        let before = fs::read(&state).unwrap();
        let mut err = Vec::new();
        assert_eq!(
            resolve::run(
                &args::ResolveCommand {
                    operation_id: "operation-1".into(),
                    action_id,
                    choice: Some(args::ResolutionChoice::Removed),
                    allow_observe: false,
                    yes: true,
                },
                &fixture.machine(),
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut Vec::new(),
                &mut err,
            )
            .unwrap(),
            2
        );
        assert!(
            String::from_utf8(err)
                .unwrap()
                .contains("invalid resolution choice")
        );
        assert_eq!(fs::read(state).unwrap(), before);
        assert!(!fixture.root.join("apply-ran").exists());
        assert!(!fixture.root.join("runtime").exists());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_state_publication_failure_returns_one_and_retains_operation() {
        use crate::state::repository::{
            MigrationPublicationFault, fail_migration_publication_at_for_test,
        };
        let fixture = Fixture::new();
        let action_id = fixture.uncertain_task();
        let state = fixture.root.join("state/state.json");
        let before = fs::read(&state).unwrap();
        let _fault = fail_migration_publication_at_for_test(MigrationPublicationFault::Replace);
        let mut err = Vec::new();
        assert_eq!(
            resolve::run(
                &args::ResolveCommand {
                    operation_id: "operation-1".into(),
                    action_id,
                    choice: Some(args::ResolutionChoice::ForgetKnown),
                    allow_observe: false,
                    yes: true,
                },
                &fixture.machine(),
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut Vec::new(),
                &mut err,
            )
            .unwrap(),
            1,
            "{}",
            String::from_utf8_lossy(&err)
        );
        assert_eq!(fs::read(state).unwrap(), before);
        assert!(!fixture.root.join("apply-ran").exists());
        assert!(!fixture.root.join("runtime").exists());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_applied_records_manual_known_without_running_apply() {
        let fixture = Fixture::new();
        let action_id = fixture.uncertain_task();
        let mut err = Vec::new();
        assert_eq!(
            resolve::run(
                &args::ResolveCommand {
                    operation_id: "operation-1".into(),
                    action_id,
                    choice: Some(args::ResolutionChoice::Applied),
                    allow_observe: true,
                    yes: true,
                },
                &fixture.machine(),
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut Vec::new(),
                &mut err,
            )
            .unwrap(),
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let state: serde_json::Value =
            serde_json::from_slice(&fs::read(fixture.root.join("state/state.json")).unwrap())
                .unwrap();
        assert!(state["active_operation"].is_null());
        let known = &state["resources"]["base/job"]["effect"];
        assert_eq!(known["origin"], "manual_resolution");
        assert_eq!(known["resolution_id"], state["manual_resolutions"][0]["id"]);
        assert_eq!(
            state["manual_resolutions"][0]["observation"]["kind"],
            "satisfied"
        );
        let mut output = Vec::new();
        let mut errors = Vec::new();
        assert_eq!(
            run_command(
                Command::Resource(args::ResourceCommand::KnownList {
                    format: args::OutputFormat::Json,
                }),
                &fixture.machine(),
                &mut output,
                &mut errors,
            )
            .unwrap(),
            0,
            "{}",
            String::from_utf8_lossy(&errors)
        );
        let report: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            report["resources"],
            serde_json::json!([{
                "resource_id": "base/job",
                "kind": "task",
                "definition_hash": state["resources"]["base/job"]["definition_hash"],
                "origin": "manual_resolution",
                "resolution_id": known["resolution_id"],
            }])
        );
        assert!(!fixture.root.join("apply-ran").exists());
        assert!(!fixture.root.join("runtime").exists());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_without_confirmation_returns_two_and_preserves_state() {
        let fixture = Fixture::new();
        let action_id = fixture.uncertain_task();
        let state = fixture.root.join("state/state.json");
        let before = fs::read(&state).unwrap();
        let mut err = Vec::new();
        assert_eq!(
            resolve::run(
                &args::ResolveCommand {
                    operation_id: "operation-1".into(),
                    action_id,
                    choice: Some(args::ResolutionChoice::ForgetKnown),
                    allow_observe: false,
                    yes: false,
                },
                &fixture.machine(),
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut Vec::new(),
                &mut err,
            )
            .unwrap(),
            2
        );
        assert!(String::from_utf8(err).unwrap().contains("requires --yes"));
        assert_eq!(fs::read(state).unwrap(), before);
        assert!(!fixture.root.join("apply-ran").exists());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_rejects_artifact_removed_during_confirmation() {
        use std::io::{BufRead, Read};

        struct RemovingInput {
            answer: io::Cursor<Vec<u8>>,
            artifact: PathBuf,
            removed: bool,
        }
        impl Read for RemovingInput {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.answer.read(buf)
            }
        }
        impl BufRead for RemovingInput {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                if !self.removed {
                    fs::remove_dir_all(&self.artifact)?;
                    self.removed = true;
                }
                self.answer.fill_buf()
            }
            fn consume(&mut self, amount: usize) {
                self.answer.consume(amount);
            }
        }

        let fixture = Fixture::new();
        let action_id = fixture.uncertain_task();
        let state = fixture.root.join("state/state.json");
        let before = fs::read(&state).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&before).unwrap();
        let artifact = fixture.root.join("state").join(
            json["active_operation"]["actions"]["base/job"]["artifact"]["path"]
                .as_str()
                .unwrap(),
        );
        let mut input = RemovingInput {
            answer: io::Cursor::new(b"yes\n".to_vec()),
            artifact,
            removed: false,
        };
        let mut err = Vec::new();
        assert_eq!(
            resolve::run(
                &args::ResolveCommand {
                    operation_id: "operation-1".into(),
                    action_id,
                    choice: Some(args::ResolutionChoice::ForgetKnown),
                    allow_observe: true,
                    yes: false,
                },
                &fixture.machine(),
                &mut input,
                true,
                &mut Vec::new(),
                &mut err,
            )
            .unwrap(),
            2,
            "{}",
            String::from_utf8_lossy(&err)
        );
        assert!(input.removed);
        assert_eq!(fs::read(state).unwrap(), before);
        assert!(!fixture.root.join("apply-ran").exists());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_rejects_observation_changed_during_confirmation() {
        use std::io::{BufRead, Read};

        struct RemovingInput {
            answer: io::Cursor<Vec<u8>>,
            marker: PathBuf,
            removed: bool,
        }
        impl Read for RemovingInput {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.answer.read(buf)
            }
        }
        impl BufRead for RemovingInput {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                if !self.removed {
                    fs::remove_file(&self.marker)?;
                    self.removed = true;
                }
                self.answer.fill_buf()
            }
            fn consume(&mut self, amount: usize) {
                self.answer.consume(amount);
            }
        }

        let fixture = Fixture::new();
        let marker = fixture.root.join("observed-effect");
        fs::write(&marker, b"present").unwrap();
        let action_id = fixture.uncertain_task_with_observe_marker(Some(&marker));
        let state = fixture.root.join("state/state.json");
        let before = fs::read(&state).unwrap();
        let mut input = RemovingInput {
            answer: io::Cursor::new(b"yes\n".to_vec()),
            marker,
            removed: false,
        };
        let mut err = Vec::new();
        assert_eq!(
            resolve::run(
                &args::ResolveCommand {
                    operation_id: "operation-1".into(),
                    action_id,
                    choice: Some(args::ResolutionChoice::ForgetKnown),
                    allow_observe: true,
                    yes: false,
                },
                &fixture.machine(),
                &mut input,
                true,
                &mut Vec::new(),
                &mut err,
            )
            .unwrap(),
            2,
            "{}",
            String::from_utf8_lossy(&err)
        );
        assert!(input.removed);
        assert!(
            String::from_utf8(err)
                .unwrap()
                .contains("observation changed")
        );
        assert_eq!(fs::read(state).unwrap(), before);
        assert!(!fixture.root.join("apply-ran").exists());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_preview_reports_missing_old_and_valid_final_artifacts_separately() {
        use crate::application::task_builder::build_task_action;
        use crate::domain::hashes::DefinitionHash;
        use crate::domain::ids::FullyQualifiedResourceId;
        use crate::domain::known::{StaleTopologySnapshot, TopologyAuthority, TopologyDelta};
        use crate::domain::plan::{ActionRole, GraphAction, PlannedActionGraph, PlannedTaskAction};
        use crate::domain::task::{
            KnownTask, ResolvedTask, TaskActual, TaskApply, TaskArgument, TaskExecution,
            TaskProcess, TaskRemoval, TaskRun, TaskStdin,
        };
        use crate::state::task_document::{TaskLockedDocument, TaskOperationDocument};
        use crate::state::task_record::{
            TaskActionStatusRecord, TaskPostObservation, TaskVerifiedOutcome,
        };

        let fixture = Fixture::new();
        let action_id = fixture.uncertain_task();
        let state_directory = fixture.machine().state_directory;
        let mut locked = TaskLockedDocument::open(state_directory.clone()).unwrap();
        locked
            .transition(|document| {
                let action = document
                    .operation_mut()
                    .unwrap()
                    .task_action_mut(&action_id)
                    .unwrap();
                action.status = TaskActionStatusRecord::Running;
                action.verified_outcome = Some(TaskVerifiedOutcome {
                    exit_code: 0,
                    post_observation: TaskPostObservation::Satisfied,
                    managed_data: Default::default(),
                });
                document.commit_task_success(&action_id)?;
                document.close_operation()
            })
            .unwrap();
        let old = locked.document().task_known(&action_id).unwrap().clone();
        let old_artifact_path = fixture.root.join("state").join(&old.effect.artifact.path);
        drop(locked);

        let id = FullyQualifiedResourceId::parse(&action_id).unwrap();
        let observe = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "/usr/bin/true".into(),
                arguments: vec![],
            }),
            working_directory: fixture.root.to_string_lossy().into_owned(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        let new_task = ResolvedTask::new(
            id.clone(),
            None,
            observe.clone(),
            TaskApply {
                execution: TaskExecution {
                    run: TaskRun::Process(TaskProcess {
                        executable: "/bin/sh".into(),
                        arguments: vec![
                            TaskArgument::Literal("-c".into()),
                            TaskArgument::Literal(format!(
                                "touch '{}'",
                                fixture.root.join("second-apply-ran").display()
                            )),
                        ],
                    }),
                    working_directory: fixture.root.to_string_lossy().into_owned(),
                    inherit_env: vec![],
                    stdin: TaskStdin::Closed,
                    timeout_seconds: None,
                },
                capture: None,
            },
            TaskRemoval::Persistent,
        );
        let plan = PlannedTaskAction::Run {
            desired: new_task,
            previous: Some(KnownTask {
                resource_id: id.clone(),
                definition_hash: DefinitionHash::parse(old.definition_hash.clone()).unwrap(),
                effect_key: None,
                observe,
                removal: TaskRemoval::Persistent,
            }),
            precondition: TaskActual::Unsatisfied,
        };
        let next = build_task_action(
            &plan,
            Some(&old),
            fixture.root.join("config.yaml").to_str().unwrap(),
            &fixture.root.join("state"),
            &[],
        )
        .unwrap();
        let graph = PlannedActionGraph {
            actions: vec![GraphAction {
                id: action_id.clone(),
                resource_id: id,
                role: ActionRole::CurrentChange,
                topology_authority: TopologyAuthority::default(),
                topology_delta: TopologyDelta::default(),
            }],
            direct_edges: vec![],
            barriers: vec![],
            schedule: vec![action_id.clone()],
            stale_topology_snapshot: StaleTopologySnapshot::default(),
        };
        let mut locked = TaskLockedDocument::open(state_directory).unwrap();
        locked
            .transition(|document| {
                document.set_operation(TaskOperationDocument::new(
                    "operation-2".into(),
                    format!("sha256:{}", "0".repeat(64)),
                    std::collections::BTreeMap::from([(action_id.clone(), next)]),
                    graph,
                ))
            })
            .unwrap();
        locked
            .transition(|document| {
                let action = document
                    .operation_mut()
                    .unwrap()
                    .task_action_mut(&action_id)
                    .unwrap();
                action.mark_running().unwrap();
                action.mark_launch_attempted().unwrap();
                action.mark_uncertain().unwrap();
                Ok(())
            })
            .unwrap();
        drop(locked);
        fs::remove_dir_all(old_artifact_path).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            resolve::run(
                &args::ResolveCommand {
                    operation_id: "operation-2".into(),
                    action_id,
                    choice: None,
                    allow_observe: true,
                    yes: false,
                },
                &fixture.machine(),
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut out,
                &mut err,
            )
            .unwrap(),
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let output = String::from_utf8(out).unwrap();
        assert!(
            output
                .lines()
                .any(|line| line.contains("old artifact:") && line.contains("(missing)"))
        );
        assert!(
            output
                .lines()
                .any(|line| line.contains("final artifact:") && line.contains("(valid)"))
        );
        assert!(output.contains("observation: Satisfied"));
        assert!(!fixture.root.join("second-apply-ran").exists());
    }

    #[test]
    fn dry_run_adapter_cannot_enter_any_mutating_boundary() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.root.join("home/absent-parent")).unwrap();
        let _read_only = test_support::forbid_mutation();
        for yes in [false, true] {
            assert_eq!(
                run_command(
                    Command::Apply {
                        config: Some(fixture.root.join("config.yaml").into_os_string()),
                        root: None,
                        yes,
                        dry_run: true,
                        allow_observe: false,
                        show_task_output: false,
                        verbose: false,
                    },
                    &fixture.machine(),
                    &mut Vec::new(),
                    &mut Vec::new()
                )
                .unwrap(),
                0
            );
        }
        assert!(!fixture.root.join("state").exists());
    }

    #[test]
    fn contended_apply_adapter_never_inspects_a_managed_target_or_writes_state() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.root.join("home/absent-parent")).unwrap();
        let machine = fixture.machine();
        let repository = StateRepository::new(machine.state_directory.clone());
        let _locked = repository.acquire_exclusive().unwrap();
        let _no_targets = test_support::forbid_target_inspection();
        let mut err = Vec::new();
        let code = run_command(
            Command::Apply {
                config: Some(fixture.root.join("config.yaml").into_os_string()),
                root: None,
                yes: true,
                dry_run: false,
                allow_observe: false,
                show_task_output: false,
                verbose: false,
            },
            &machine,
            &mut Vec::new(),
            &mut err,
        )
        .unwrap();
        let err = String::from_utf8(err).unwrap();
        assert_eq!(code, 1, "{err}");
        assert!(err.contains("state lock is already held"), "{err}");
        assert!(!fixture.root.join("home/absent-parent/target").exists());
        assert!(!fixture.root.join("state/state.json").exists());
    }

    #[test]
    fn declined_migration_confirmation_does_not_publish_a_document() {
        let fixture = Fixture::new();
        fs::write(
            fixture.root.join("profiles/base.yaml"),
            "schema_version: 4\nid: base\nresources: {}\n",
        )
        .unwrap();
        let profile_path = fixture.root.join("profiles/base.yaml");
        let before = fs::read(&profile_path).unwrap();
        let mut output = Vec::new();
        let mut errors = Vec::new();
        let code = run_migration_with_confirmation(
            args::MigrationCommand {
                config: fixture.root.join("config.yaml").into_os_string(),
                target_schema: 5,
                yes: false,
            },
            &fixture.machine(),
            &mut io::Cursor::new(b"n\n"),
            true,
            &mut output,
            &mut errors,
        )
        .unwrap();
        assert_eq!(code, 2);
        assert!(
            String::from_utf8(errors)
                .unwrap()
                .contains("confirmation not granted")
        );
        assert_eq!(fs::read(&profile_path).unwrap(), before);
        assert!(!fixture.root.join("state").exists());
    }

    #[cfg(unix)]
    #[test]
    fn failed_permanent_approval_sync_is_reported_and_does_not_authorize_later_observe() {
        assert_failed_permanent_approval(
            crate::authoring::config_use::fail_next_approval_sync_for_test,
            "injected approval sync EIO",
            false,
        );
    }

    #[cfg(unix)]
    #[test]
    fn failed_publication_marker_removal_restores_previous_runtime_before_retry() {
        for (attempts, marker_remains) in [(1, false), (2, true)] {
            assert_failed_permanent_approval(
                || crate::filesystem::runtime::fail_marker_removals_for_test(attempts),
                "finish runtime publication",
                marker_remains,
            );
        }
    }

    #[cfg(unix)]
    fn permanent_approval_fixture() -> (Fixture, MachinePaths, DeclarationRequest, PathBuf) {
        let fixture = Fixture::new();
        fs::write(
            fixture.root.join("profiles/base.yaml"),
            current_profile!(r#"
id: base
resources:
  job:
    type: task
    properties:
      observe:
        run: { process: { executable: /bin/sh, arguments: [-c, "printf observed > observed; exit 1"] } }
        working_directory: ~/
      apply:
        run: { process: { executable: /usr/bin/true, arguments: [] } }
        working_directory: ~/
      persistent: true
"#),
        )
        .unwrap();
        let machine = fixture.machine();
        let runtime = machine.runtime_directory.as_path().join("loadout.yaml");
        fs::create_dir_all(runtime.parent().unwrap()).unwrap();
        let original =
            "# preserve the previous selection\nschema_version: 1\nconfig_path: old.yaml\n";
        fs::write(&runtime, original).unwrap();
        let request = DeclarationRequest {
            context: machine
                .select(Some(fixture.root.join("config.yaml").as_os_str()))
                .unwrap(),
            root: None,
        };
        (fixture, machine, request, runtime)
    }

    #[cfg(unix)]
    fn assert_failed_permanent_approval(
        inject_fault: impl FnOnce(),
        expected_error: &str,
        marker_remains: bool,
    ) {
        let (fixture, machine, request, runtime) = permanent_approval_fixture();
        let original = fs::read(&runtime).unwrap();
        inject_fault();
        let (code, err) = attempt_permanent_approval(&machine, &request);
        assert_eq!(code, 1);
        assert!(err.contains(expected_error), "{err}");
        assert_eq!(fs::read(&runtime).unwrap(), original);
        let marker = runtime.with_file_name(".loadout-runtime-publication");
        let pending = runtime.with_file_name(".loadout-runtime-publication-pending");
        assert_eq!(marker.exists(), marker_remains);
        assert_eq!(pending.exists(), marker_remains);
        if marker_remains {
            assert_eq!(
                crate::filesystem::runtime::read(&runtime)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::WouldBlock
            );
            fs::remove_file(marker).unwrap();
            fs::remove_file(pending).unwrap();
        }
        assert_eq!(fs::read_dir(runtime.parent().unwrap()).unwrap().count(), 1);
        assert!(!fixture.root.join("home/observed").exists());
        assert!(!fixture.root.join("state").exists());

        let mut out = Vec::new();
        assert_eq!(
            run_task_plan(
                &request,
                &machine,
                false,
                TaskPlanOutput::Plan {
                    format: args::OutputFormat::Text,
                    verbose: false
                },
                &mut io::empty(),
                false,
                &mut out,
                &mut Vec::new()
            )
            .unwrap(),
            2
        );
        assert!(String::from_utf8(out).unwrap().contains("Unobserved"));
        assert!(!fixture.root.join("home/observed").exists());
    }

    #[cfg(unix)]
    fn attempt_permanent_approval(
        machine: &MachinePaths,
        request: &DeclarationRequest,
    ) -> (u8, String) {
        let mut err = Vec::new();
        let code = run_task_plan(
            request,
            machine,
            false,
            TaskPlanOutput::Plan {
                format: args::OutputFormat::Text,
                verbose: false,
            },
            &mut io::Cursor::new(b"always\n"),
            true,
            &mut Vec::new(),
            &mut err,
        )
        .unwrap();
        (code, String::from_utf8(err).unwrap())
    }

    #[cfg(unix)]
    #[test]
    fn failed_final_marker_sync_never_authorizes_concurrent_or_later_plans() {
        for has_original in [false, true] {
            let (fixture, machine, request, runtime) = permanent_approval_fixture();
            let original = has_original.then(|| fs::read(&runtime).unwrap());
            if !has_original {
                fs::remove_file(&runtime).unwrap();
            }
            let competing_machine = fixture.machine();
            let competing_request = DeclarationRequest {
                context: request.context.clone(),
                root: None,
            };
            let pending_runtime = runtime.clone();
            crate::authoring::config_use::fail_next_marker_sync_for_test(move || {
                let marker = pending_runtime.with_file_name(".loadout-runtime-publication");
                assert!(!marker.exists());
                assert!(
                    pending_runtime
                        .with_file_name(".loadout-runtime-publication-pending")
                        .is_file()
                );
                assert!(
                    fs::read_to_string(&pending_runtime)
                        .unwrap()
                        .contains("base/job")
                );
                assert_eq!(
                    crate::filesystem::runtime::Publication::begin(&pending_runtime)
                        .err()
                        .unwrap()
                        .kind(),
                    io::ErrorKind::WouldBlock
                );
                let (code, _, err) = std::thread::spawn(move || {
                    plan_without_approval(&competing_machine, &competing_request)
                })
                .join()
                .unwrap();
                assert_eq!(code, 1);
                assert!(err.contains("runtime publication is in progress"), "{err}");
            });
            let (code, err) = attempt_permanent_approval(&machine, &request);
            assert_eq!(code, 1);
            assert!(
                err.contains("synchronize runtime publication marker removal"),
                "{err}"
            );
            assert!(!fixture.root.join("home/observed").exists());
            assert!(!fixture.root.join("state").exists());
            if let Some(original) = original {
                assert_eq!(fs::read(&runtime).unwrap(), original);
            } else {
                assert!(!runtime.exists());
            }
            assert_eq!(
                fs::read_dir(runtime.parent().unwrap()).unwrap().count(),
                usize::from(has_original)
            );
            let (code, out, _) = plan_without_approval(&machine, &request);
            assert_eq!(code, 2);
            assert!(out.contains("Unobserved"), "{out}");
            assert!(!fixture.root.join("home/observed").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn failed_final_marker_sync_blocks_access_if_restoration_is_unsafe() {
        let (fixture, machine, request, runtime) = permanent_approval_fixture();
        let original = fs::read(&runtime).unwrap();
        let changed_runtime = runtime.clone();
        let external = "schema_version: 1\nconfig_path: external.yaml\n";
        crate::authoring::config_use::fail_next_marker_sync_for_test(move || {
            fs::write(changed_runtime, external).unwrap();
        });
        let (code, err) = attempt_permanent_approval(&machine, &request);
        assert_eq!(code, 1);
        assert!(err.contains("approval rollback failed"), "{err}");
        assert_eq!(fs::read_to_string(&runtime).unwrap(), external);
        let marker = runtime.with_file_name(".loadout-runtime-publication-pending");
        assert!(marker.is_file());
        let backup = fs::read_dir(runtime.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path != &runtime && path != &marker)
            .unwrap();
        assert_eq!(fs::read(&backup).unwrap(), original);
        assert!(err.contains(backup.to_str().unwrap()), "{err}");
        let (code, _, err) = plan_without_approval(&machine, &request);
        assert_eq!(code, 1);
        assert!(err.contains("runtime publication is in progress"), "{err}");
        assert!(!fixture.root.join("home/observed").exists());
    }

    #[cfg(unix)]
    fn plan_without_approval(
        machine: &MachinePaths,
        request: &DeclarationRequest,
    ) -> (u8, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_task_plan(
            request,
            machine,
            false,
            TaskPlanOutput::Plan {
                format: args::OutputFormat::Text,
                verbose: false,
            },
            &mut io::empty(),
            false,
            &mut out,
            &mut err,
        )
        .unwrap();
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn update_publication_error_discards_only_the_uncommitted_action_diagnostics() {
        use crate::state::repository::{
            MigrationPublicationFault, fail_migration_publication_after_for_test,
        };

        for (fault, writes, verified, status) in [
            (MigrationPublicationFault::Replace, 7, false, "running"),
            (MigrationPublicationFault::Replace, 8, true, "running"),
            (
                MigrationPublicationFault::TaskDirectoryFlush,
                8,
                true,
                "succeeded",
            ),
        ] {
            let fixture = Fixture::new();
            let machine = fixture.machine();
            let config = fixture.root.join("config.yaml").into_os_string();
            let declaration = |with_update| {
                let execution = |command: String| {
                    serde_json::json!({
                        "run": {"process": {"executable": "/bin/sh", "arguments": ["-c", command]}},
                        "working_directory": "~/"
                    })
                };
                let mut resources = serde_json::Map::new();
                for id in ["first", "second"] {
                    let mut properties = serde_json::json!({
                        "observe": execution(format!("test -e {id}")),
                        "apply": execution(format!("touch {id}")),
                        "persistent": true
                    });
                    if with_update {
                        properties["update"] = execution(format!("touch {id}-updated"));
                    }
                    resources.insert(
                        id.to_owned(),
                        serde_json::json!({
                            "type": "task", "properties": properties
                        }),
                    );
                }
                serde_json::json!({
                    "schema_version": crate::schema_generation::CURRENT_MANAGED_GENERATION,
                    "id": "base",
                    "resources": resources
                })
                .to_string()
            };
            let profile = fixture.root.join("profiles/base.yaml");
            fs::write(&profile, declaration(false)).unwrap();
            let code = apply::run_tasks(
                &DeclarationRequest {
                    context: machine.select(Some(&config)).unwrap(),
                    root: None,
                },
                &machine,
                apply::TaskOptions {
                    yes: true,
                    allow_observe: true,
                    interactive: false,
                    show_task_output: false,
                    verbose: false,
                },
                &mut io::empty(),
                &mut Vec::new(),
                &mut Vec::new(),
            )
            .unwrap();
            assert_eq!(code, 0);
            let path = fixture.root.join("state/state.json");
            let before: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            fs::write(profile, declaration(true)).unwrap();
            let _fault = fail_migration_publication_after_for_test(fault, writes);
            let mut err = Vec::new();
            let code = update::run(
                &args::UpdateArgs {
                    config: Some(config),
                    allow_observe: true,
                    yes: true,
                    dry_run: false,
                },
                &machine,
                &mut io::empty(),
                false,
                &mut Vec::new(),
                &mut err,
            )
            .unwrap();
            let err = String::from_utf8(err).unwrap();
            assert_eq!(code, 1, "{err}");
            assert!(err.contains("task execution base/first: success"), "{err}");
            assert!(
                err.contains("task observe base/first (known-to-actual)"),
                "{err}"
            );
            assert!(!err.contains("task execution base/second:"), "{err}");
            assert!(
                !err.contains("task observe base/second (known-to-actual)"),
                "{err}"
            );
            assert!(err.contains("state publication failed"), "{err}");
            assert!(fixture.root.join("home/second-updated").is_file());
            let after: serde_json::Value =
                serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert_eq!(before["resources"], after["resources"]);
            let actions = &after["active_operation"]["actions"];
            assert_eq!(actions["base/first"]["status"], "succeeded");
            assert_eq!(actions["base/second"]["status"], status);
            assert_eq!(
                !actions["base/second"]["verified_outcome"].is_null(),
                verified
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn task_outcome_publication_error_reaches_stderr_without_buffered_output() {
        use crate::state::repository::{
            MigrationPublicationFault, fail_migration_publication_after_for_test,
        };

        let fixture = Fixture::new();
        fs::write(
            fixture.root.join("profiles/base.yaml"),
            current_profile!(r#"
id: base
resources:
  job:
    type: task
    properties:
      observe:
        run: { process: { executable: /bin/sh, arguments: [-c, "test -f effect || exit 1; printf 'post-observe'; printf '%065536d' 0"] } }
        working_directory: ~/
      apply:
        run: { process: { executable: /bin/sh, arguments: [-c, "printf effect > effect; printf 'apply-output'"] } }
        working_directory: ~/
      persistent: true
"#),
        )
        .unwrap();
        let machine = fixture.machine();
        let context = machine
            .select(Some(fixture.root.join("config.yaml").as_os_str()))
            .unwrap();
        // Operation creation, running and launch attempt must persist before the fault.
        let _fault =
            fail_migration_publication_after_for_test(MigrationPublicationFault::Replace, 3);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = apply::run_tasks(
            &DeclarationRequest {
                context,
                root: None,
            },
            &machine,
            apply::TaskOptions {
                yes: true,
                allow_observe: true,
                interactive: false,
                show_task_output: true,
                verbose: false,
            },
            &mut io::empty(),
            &mut out,
            &mut err,
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        let err = String::from_utf8(err).unwrap();
        assert_eq!(code, 1, "{err}");
        assert!(err.contains("task state publication failed"), "{err}");
        assert!(
            err.contains("injected migration publication failure at Replace"),
            "{err}"
        );
        assert!(!out.contains("stdout: post-observe"));
        assert!(!out.contains("task execution base/job"));
        assert_eq!(
            fs::read(fixture.root.join("home/effect")).unwrap(),
            b"effect"
        );
        let state: serde_json::Value =
            serde_json::from_slice(&fs::read(fixture.root.join("state/state.json")).unwrap())
                .unwrap();
        let action = &state["active_operation"]["actions"]["base/job"];
        assert_eq!(action["status"], "running");
        assert_eq!(action["launch_attempted"], true);
        assert!(action["verified_outcome"].is_null());
        assert!(state["resources"].get("base/job").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn failed_plan_output_cannot_authorize_execution_even_with_yes() {
        struct Unwritable;
        impl Write for Unwritable {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("injected output failure"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let fixture = Fixture::new();
        fs::create_dir(fixture.root.join("home/absent-parent")).unwrap();
        let request = DeclarationRequest {
            context: fixture
                .machine()
                .select(Some(fixture.root.join("config.yaml").as_os_str()))
                .unwrap(),
            root: None,
        };
        let error = apply::run(
            &request,
            apply::ApplyOptions {
                yes: true,
                dry_run: false,
                interactive: false,
                verbose: false,
            },
            &mut io::empty(),
            &mut Unwritable,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("injected output failure"));
        assert!(!fixture.root.join("state/state.json").exists());
        assert!(!fixture.root.join("home/absent-parent/target").exists());
    }

    #[test]
    fn validate_adapter_cannot_observe_targets_or_access_state() {
        let fixture = Fixture::new();
        fs::write(fixture.root.join("state"), "not a directory").unwrap();
        let _read_only = test_support::forbid_mutation();
        let _no_targets = test_support::forbid_target_inspection();
        let code = run_command(
            Command::Validate {
                config: Some(fixture.root.join("config.yaml").into_os_string()),
                root: None,
            },
            &fixture.machine(),
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(code, 0);
    }

    #[test]
    fn diff_adapter_cannot_use_desired_dependencies_or_effect_boundaries() {
        let fixture = Fixture::new();
        let _read_only = test_support::forbid_mutation();
        let _no_desired = test_support::forbid_desired_dependencies();
        assert_eq!(
            run_command(
                Command::Diff {
                    output: args::InspectionOutput::default(),
                    allow_observe: false
                },
                &fixture.machine(),
                &mut Vec::new(),
                &mut Vec::new()
            )
            .unwrap(),
            0
        );
        assert!(!fixture.root.join("state").exists());
    }

    #[test]
    fn inspection_adapters_preserve_their_declared_read_boundaries() {
        let fixture = Fixture::new();
        let config = Some(fixture.root.join("config.yaml").into_os_string());
        fs::write(fixture.root.join("state"), "not a directory").unwrap();
        let _read_only = test_support::forbid_mutation();
        let _no_targets = test_support::forbid_target_inspection();
        for command in [
            Command::Profile(args::ProfileCommand::List {
                config: config.clone(),
                format: args::OutputFormat::Json,
            }),
            Command::Profile(args::ProfileCommand::Show {
                config: config.clone(),
                profile_id: "base".into(),
            }),
            Command::Resource(args::ResourceCommand::DesiredList {
                config: config.clone(),
                root: None,
                format: args::OutputFormat::Json,
            }),
            Command::Resource(args::ResourceCommand::DesiredShow {
                config,
                root: None,
                resource_id: "base/item".into(),
            }),
        ] {
            assert_eq!(
                run_command(
                    command,
                    &fixture.machine(),
                    &mut Vec::new(),
                    &mut Vec::new()
                )
                .unwrap(),
                0
            );
        }
    }

    #[test]
    fn known_resource_adapters_do_not_read_declarations_or_targets() {
        let fixture = Fixture::new();
        let _read_only = test_support::forbid_mutation();
        let _no_desired = test_support::forbid_desired_dependencies();
        let _no_targets = test_support::forbid_target_inspection();
        assert_eq!(
            run_command(
                Command::Resource(args::ResourceCommand::KnownList {
                    format: args::OutputFormat::Json
                }),
                &fixture.machine(),
                &mut Vec::new(),
                &mut Vec::new()
            )
            .unwrap(),
            0
        );
        assert_eq!(
            run_command(
                Command::Resource(args::ResourceCommand::KnownShow {
                    resource_id: "base/item".into(),
                }),
                &fixture.machine(),
                &mut Vec::new(),
                &mut Vec::new()
            )
            .unwrap(),
            2
        );
        assert!(!fixture.root.join("state").exists());
    }

    #[test]
    fn state_dependent_adapters_reject_invalid_state_before_target_observation() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.root.join("state")).unwrap();
        let _read_only = test_support::forbid_mutation();
        let _no_targets = test_support::forbid_target_inspection();
        for (state, exit_code) in [
            ("corrupt", 1),
            (
                "{\"schema_version\":99,\"resources\":{},\"active_operation\":null}",
                2,
            ),
        ] {
            fs::write(fixture.root.join("state/state.json"), state).unwrap();
            for command in [
                Command::Diff {
                    output: args::InspectionOutput::default(),
                    allow_observe: false,
                },
                Command::Plan {
                    config: Some(fixture.root.join("config.yaml").into_os_string()),
                    root: None,
                    allow_observe: false,
                    verbose: false,
                    format: args::OutputFormat::Text,
                },
                Command::Status {
                    output: args::InspectionOutput::default(),
                    config: Some(fixture.root.join("config.yaml").into_os_string()),
                    root: None,
                    allow_observe: false,
                },
            ] {
                assert_eq!(
                    run_command(
                        command,
                        &fixture.machine(),
                        &mut Vec::new(),
                        &mut Vec::new()
                    )
                    .unwrap(),
                    exit_code
                );
            }
        }
    }

    #[test]
    fn status_validates_state_before_reading_selected_declarations() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.root.join("state")).unwrap();
        fs::write(fixture.root.join("state/state.json"), "invalid").unwrap();
        let _no_declarations = test_support::forbid_desired_dependencies();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_command(
            Command::Status {
                output: args::InspectionOutput {
                    format: args::OutputFormat::Json,
                    verbose: false,
                },
                config: Some(fixture.root.join("config.yaml").into_os_string()),
                root: None,
                allow_observe: false,
            },
            &fixture.machine(),
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(!err.is_empty());
    }

    #[test]
    fn help_and_version_are_successful_stdout_only_requests() {
        let mut output = Vec::new();
        let mut errors = Vec::new();
        assert_eq!(
            run_with(
                ["--help"].into_iter().map(std::ffi::OsString::from),
                &mut output,
                &mut errors,
            )
            .unwrap(),
            0
        );
        let help = String::from_utf8(output).unwrap();
        assert!(help.contains("validate"));
        assert!(help.contains("plan"));
        assert!(help.contains("apply"));
        assert!(help.contains("diff"));
        assert!(errors.is_empty());

        for (arguments, expected_usage) in [
            (vec!["help", "plan"], "Usage: loadout plan"),
            (vec!["validate", "--help"], "Usage: loadout validate"),
        ] {
            let mut output = Vec::new();
            assert_eq!(
                run_with(
                    arguments.into_iter().map(std::ffi::OsString::from),
                    &mut output,
                    &mut errors,
                )
                .unwrap(),
                0
            );
            assert!(String::from_utf8(output).unwrap().contains(expected_usage));
            assert!(errors.is_empty());
        }

        let mut output = Vec::new();
        assert_eq!(
            run_with(
                ["--version"].into_iter().map(std::ffi::OsString::from),
                &mut output,
                &mut errors,
            )
            .unwrap(),
            0
        );
        assert_eq!(
            String::from_utf8(output).unwrap(),
            format!("loadout {}\n", env!("CARGO_PKG_VERSION"))
        );
        assert!(errors.is_empty());
    }
}

#[cfg(test)]
mod migration_candidate_tests;
