use serde::Serialize;
use std::{
    borrow::Cow,
    io::{self, Write},
};

use super::{
    ReportPath, ResourceFacts, TaskFacts,
    observations::{FileResult, TaskObservation, comparison_name},
    write_report,
};
use crate::{
    application::queries::{QueryError, StatusActual, StatusUnavailable},
    cli::render::{
        KnownListEntry, action_name,
        inspection::{FileObservation, Inspection, Operation, Row, Skipped, relationship_name},
        query_error,
    },
    domain::actual::ActualResource,
    inspection::file_link::TargetInspectionError,
};

#[derive(Serialize)]
struct StatusOutput<'a> {
    profile_id: Option<&'a str>,
    resources: Vec<StatusRow<'a>>,
    active_operation: Option<ActiveOperation<'a>>,
    diagnostics: Vec<DesiredUnavailable>,
}

#[derive(Serialize)]
struct DiffOutput<'a> {
    resources: Vec<DiffRow<'a>>,
    active_operation: Option<ActiveOperation<'a>>,
}

#[derive(Serialize)]
struct StatusRow<'a> {
    resource_id: &'a str,
    relationship: &'static str,
    desired: Option<ResourceFacts<'a>>,
    known: Option<ResourceFacts<'a>>,
    observations: Vec<Observation<'a>>,
}

#[derive(Serialize)]
struct DiffRow<'a> {
    resource_id: &'a str,
    kind: &'static str,
    observations: Vec<Observation<'a>>,
}

#[derive(Serialize)]
struct DesiredUnavailable {
    kind: &'static str,
    reason: &'static str,
    message: String,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Observation<'a> {
    File(File<'a>),
    Task(TaskObservation<'a>),
}

impl Observation<'_> {
    fn comparison(&self) -> &'static str {
        match self {
            Self::File(file) => file.comparison,
            Self::Task(task) => task.comparison,
        }
    }
}

#[derive(Serialize)]
struct File<'a> {
    resource_id: &'a str,
    comparison: &'static str,
    kind: &'static str,
    target_path: ReportPath<'a>,
    result: FileResult<'a>,
}

#[derive(Serialize)]
struct ActiveOperation<'a> {
    operation_id: &'a str,
    actions: Vec<Action<'a>>,
}

#[derive(Serialize)]
struct Action<'a> {
    action_id: &'a str,
    resource_id: &'a str,
    kind: &'static str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_path: Option<ReportPath<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_reason: Option<SkipReason<'a>>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SkipReason<'a> {
    Dependency { blocking_action_id: &'a str },
    GlobalAbort { initiating_action_id: &'a str },
}

impl<'a> From<&'a Operation<'_>> for ActiveOperation<'a> {
    fn from(operation: &'a Operation<'_>) -> Self {
        Self {
            operation_id: operation.id,
            actions: operation
                .actions
                .iter()
                .map(|action| Action {
                    action_id: &action.action_id,
                    resource_id: &action.resource_id,
                    kind: action_name(action.kind),
                    status: action.status,
                    target_path: action
                        .target_path
                        .as_ref()
                        .map(|path| ReportPath::new(path.as_path())),
                    skip_reason: action.skip_reason.as_ref().map(|reason| match reason {
                        Skipped::Dependency(id) => SkipReason::Dependency {
                            blocking_action_id: id,
                        },
                        Skipped::GlobalAbort(id) => SkipReason::GlobalAbort {
                            initiating_action_id: id,
                        },
                    }),
                })
                .collect(),
        }
    }
}

fn file_result<'a>(
    actual: &'a StatusActual,
    initialization_error: Option<&TargetInspectionError>,
) -> FileResult<'a> {
    match actual {
        StatusActual::Available(ActualResource::FileLink(actual)) => actual.observation().into(),
        StatusActual::Available(ActualResource::FileCopy(actual)) => actual.observation().into(),
        StatusActual::Available(ActualResource::DirectoryLink(actual)) => {
            FileResult::directory(actual.observation())
        }
        StatusActual::Unavailable(StatusUnavailable::InspectorInitialization) => {
            FileResult::Unavailable {
                reason: "inspector_initialization",
                message: initialization_error.map(ToString::to_string),
            }
        }
        StatusActual::Unavailable(StatusUnavailable::Observation(error)) => {
            FileResult::Unavailable {
                reason: "observation_failed",
                message: Some(error.to_string()),
            }
        }
    }
}

fn observations<'a>(
    id: &'a str,
    row: &'a Row<'_>,
    file: Option<FileObservation<'a>>,
    initialization_error: Option<&TargetInspectionError>,
) -> Vec<Observation<'a>> {
    let mut observations = row
        .task_observations
        .iter()
        .map(|task| Observation::Task(task.into()))
        .collect::<Vec<_>>();
    if let Some(file) = file {
        observations.push(Observation::File(File {
            resource_id: id,
            comparison: comparison_name(file.source),
            kind: file.kind,
            target_path: ReportPath::new(file.target.as_path()),
            result: file_result(file.actual, initialization_error),
        }));
    }
    observations.sort_by_key(Observation::comparison);
    observations
}

fn desired<'a>(row: &'a Row<'_>) -> Option<ResourceFacts<'a>> {
    if let Some(task) = row.task.and_then(|task| task.desired.as_ref()) {
        return Some(ResourceFacts::Task(TaskFacts {
            definition_hash: Cow::Borrowed(&task.definition_hash),
            effect_key: task.effect_key.as_deref(),
            origin: None,
            resolution_id: None,
        }));
    }
    row.file
        .and_then(|file| file.desired.as_ref())
        .map(ResourceFacts::from)
}

fn known<'a>(row: &'a Row<'_>) -> Option<ResourceFacts<'a>> {
    if let Some(task) = row.task.and_then(|task| task.known.as_ref()) {
        return Some(ResourceFacts::Task(TaskFacts {
            definition_hash: Cow::Borrowed(&task.definition.definition_hash),
            effect_key: task.definition.effect_key.as_deref(),
            origin: Some(task.origin.into()),
            resolution_id: task.resolution_id.as_deref(),
        }));
    }
    row.file
        .and_then(|file| file.known.as_ref())
        .map(|file| ResourceFacts::from(&KnownListEntry::File(file)))
}

pub(in crate::cli::render) fn render(
    out: &mut impl Write,
    report: &Inspection<'_>,
    diff: bool,
) -> io::Result<()> {
    let active_operation = report.operation.as_ref().map(ActiveOperation::from);
    if diff {
        let resources = report
            .rows
            .iter()
            .map(|(&id, row)| {
                let file = row.file_observation();
                DiffRow {
                    resource_id: id,
                    kind: file.as_ref().map_or("task", |file| file.kind),
                    observations: observations(id, row, file, report.initialization_error),
                }
            })
            .collect();
        return write_report(
            out,
            DiffOutput {
                resources,
                active_operation,
            },
        );
    }
    let resources = report
        .rows
        .iter()
        .map(|(&id, row)| StatusRow {
            resource_id: id,
            relationship: relationship_name(row.relationship()),
            desired: desired(row),
            known: known(row),
            observations: observations(
                id,
                row,
                row.file_observation(),
                report.initialization_error,
            ),
        })
        .collect();
    let diagnostics = report
        .desired_error
        .iter()
        .map(|error| DesiredUnavailable {
            kind: "desired_unavailable",
            reason: match error {
                QueryError::ConfigurationRead { .. } => "configuration_read",
                QueryError::Configuration(_) => "configuration_invalid",
                _ => "resolution_failed",
            },
            message: query_error(error),
        })
        .collect();
    write_report(
        out,
        StatusOutput {
            profile_id: report.profile_id,
            resources,
            active_operation,
            diagnostics,
        },
    )
}
